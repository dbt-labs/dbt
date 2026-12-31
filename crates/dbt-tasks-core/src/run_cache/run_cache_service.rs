//! dbt State service shadow path for remote task execution.
//!
//! This module translates task-layer state into service requests before a node
//! executes, interprets the service decision, and confirms successful execution
//! back to the service when a request id was returned. The integration is
//! deliberately fail-open: unsupported nodes, missing metadata, service errors,
//! and confirmation failures all fall back to normal execution so service
//! availability does not change command success.
//!
//! The module owns task-specific concerns such as rendered SQL extraction,
//! adapter relation rendering, warehouse metadata lookups, and skip policy.
//! Stable service DTO construction lives in `dbt-state::request_builder`.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use arrow::array::{Array, BooleanArray, RecordBatch};
use tokio::sync::mpsc;

use crate::context::TaskRunnerCtx;
use crate::task::{TaskResult, run_blocking_task_operation};
use dbt_adapter::AdapterResult;
use dbt_adapter::cache::hydrate_relation_cache_if_not_already_cached;
use dbt_adapter::load_store::ResultStore;
use dbt_adapter::metadata::{
    FreshnessOverride, MetadataAdapter, MetadataFreshness, MetadataQueryOptions,
};
use dbt_adapter::relation::{RelationObject, create_relation, create_relation_from_node};
use dbt_adapter::sql_types::TypeOps;
use dbt_adapter_core::AdapterType;
use dbt_adapter_engine::error::{AdapterError, AdapterErrorKind, Cancellable, into_fs_error};
use dbt_adapter_engine::record_batch::RecordBatchExt;
use dbt_adbc::QueryCtx;
use dbt_common::adapter::dialect_of;
use dbt_common::cancellation::CancellationToken;
use dbt_common::io_args::RunCacheMode;
use dbt_common::sources_extractor::{ExtractedUpstreams, SourcesExtractor};
use dbt_common::stats::NodeStatus;
use dbt_common::tracing::dbt_emit::{
    emit_debug_log_message, emit_info_log_message, emit_trace_log_message, emit_warn_log_message,
};
use dbt_common::tracing::span_info::find_and_update_span_attrs;
use dbt_common::{ErrorCode, FsError, FsResult, fs_err};
use dbt_frontend_common::ident::FullyQualifiedName;
use dbt_frontend_common::named_reference::NamedReference;
use dbt_frontend_common::table_functions::TableFunctionReference;
use dbt_jinja_utils::jinja_environment::JinjaEnv;
use dbt_jinja_utils::phases::run::build_run_node_context;
use dbt_schemas::materialization_resolver::MaterializationResolver;
use dbt_schemas::schemas::common::{DbtMaterialization, ModelFreshnessRules, ResolvedQuoting};
use dbt_schemas::schemas::macros::DbtMacro;
use dbt_schemas::schemas::profiles::DbConfig;
use dbt_schemas::schemas::properties::{ModelState, SeedState};
use dbt_schemas::schemas::relations::base::BaseRelation;
use dbt_schemas::schemas::serde::OmissibleGrantConfig;
use dbt_schemas::schemas::{
    DbtModel, DbtSeed, DbtSnapshot, DbtSource, DbtTest, FreshnessNodeRef, InternalDbtNode,
    InternalDbtNodeAttributes,
};
use dbt_schemas_core::dbt_types::RelationType;
use dbt_state::column_aware::apply_dependency_kinds;
use dbt_state::explain::{
    StateExplainExecutionConfirmed, StateExplainLogRecord, StateExplainNode, StateExplainNodeInfo,
    append_state_explain_log_record,
};
use dbt_state::materialization;
use dbt_state::metadata_cache::{MetadataPrefetchGuard, RunCacheMetadataCache};
use dbt_state::node_session::ExecutionGuard;
use dbt_state::node_state_config::resolve_compare_unrendered_code;
use dbt_state::proto::query_cache::{
    ClientTelemetryEvent, ConfirmExecutionRequest, ExplainedDecision, NodeFuncMapping,
    QueryDependency, RecordExecutionsRequest, SkipExecutionResponse, Struct,
    SubmitEnrichedSqlRequest, SubmitSqlResponse, SubmitValuesRequest, TableModifiedInfo, Value,
    submit_sql_response, submit_sql_speculative_response, table_modified_info::DependencyKind,
    value::Kind,
};
use dbt_state::request_builder::{
    ExecutionOutcomeInput, SessionEndResult, enriched_sql_prepared_event, session_end_event,
    session_start_event, sql_execution_record_from_submit_request, telemetry_batch,
    values_execution_record_from_submit_request,
};
use dbt_state::service_client::RunCacheServiceError;
use dbt_state::stage::{StageDependency, stage_dependencies};
use dbt_state::table_function::resolve_table_functions;
use dbt_telemetry::{ExecutionPhase, NodeEvaluated, NodeType};

use crate::run_cache::column_aware::{
    ColumnAwareFields, collect_column_aware_fields, dependency_kinds_by_fqn,
};
use crate::run_cache::run_cache_on_run_end;
use crate::run_cache::run_cache_request::{
    DbtProjectInfo, SeedRunCacheRequestContext, SqlRunCacheRequestContext, build_model_sql_request,
    build_seed_values_request, build_snapshot_sql_request, build_test_sql_request,
    is_microbatch_model, model_is_custom_materialization, model_is_view, node_identity,
};
use chrono::{DateTime, Utc};

pub fn collect_upstream_hashes(ctx: &TaskRunnerCtx, unique_id: &str) -> HashMap<String, String> {
    ctx.inner
        .schedule
        .deps
        .get(unique_id)
        .map(|deps| {
            deps.iter()
                .filter_map(|dep| {
                    ctx.inner
                        .node_hashes
                        .read_sync(dep, |_, hash| hash.clone())
                        .map(|hash| (dep.clone(), hash))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub enum RunCacheServiceDecision {
    Execute {
        after_success: RunCacheAfterSuccess,
        sao_guard: Option<ExecutionGuard>,
    },
    Clone {
        clone: RunCacheCloneDecision,
    },
    Skip {
        status: NodeStatus,
        sao_stored_hash: Option<String>,
        /// Cached data-test result when the skipped node is a data test. The
        /// dispatcher in `runnable/mod.rs` uses it to replace the generic
        /// `ReusedNoChanges` status with a test-shaped status and a
        /// NO-OP-marked stat.
        cached_test_result: Option<CachedTestExecutionResult>,
        /// Service execution id of the reused record; `None` when the server
        /// omitted it (older servers), which disables post-hook metadata
        /// refresh.
        execution_id: Option<String>,
    },
    Disabled,
}

impl RunCacheServiceDecision {
    fn execute_without_confirmation() -> Self {
        Self::Execute {
            after_success: RunCacheAfterSuccess::None,
            sao_guard: None,
        }
    }

    /// Like [`Self::execute_without_confirmation`], but for a node that
    /// rebuilds its target relation untracked, invalidating its cached epoch.
    fn execute_and_invalidate_freshness() -> Self {
        Self::Execute {
            after_success: RunCacheAfterSuccess::InvalidateFreshness,
            sao_guard: None,
        }
    }

    fn execute_with_confirmation(request_id: String, failed_to_clone: bool) -> Self {
        Self::Execute {
            after_success: RunCacheExecutionConfirmation::new(request_id, failed_to_clone)
                .map(RunCacheAfterSuccess::Confirm)
                .unwrap_or(RunCacheAfterSuccess::None),
            sao_guard: None,
        }
    }

    fn execute_with_record(record: RunCachePendingExecutionRecord) -> Self {
        Self::Execute {
            after_success: RunCacheAfterSuccess::Record(Box::new(record)),
            sao_guard: None,
        }
    }

    /// The authoritative SAO node hash, if this decision carries one.
    ///
    /// `Skip` carries the stored hash from a prior successful run; `Execute`
    /// with an `sao_guard` carries the hash the guard will write on
    /// finalize. Service-only outcomes (no guard / no stored hash) return
    /// `None` because the service is the source of truth in that mode.
    pub fn node_hash(&self) -> Option<String> {
        match self {
            Self::Skip {
                sao_stored_hash, ..
            } => sao_stored_hash.clone(),
            Self::Execute {
                sao_guard: Some(guard),
                ..
            } => Some(guard.node_hash().to_string()),
            _ => None,
        }
    }

    pub async fn finalize(self, ctx: &TaskRunnerCtx) -> FsResult<()> {
        match self {
            RunCacheServiceDecision::Execute {
                sao_guard: Some(guard),
                ..
            } => {
                let upstreams = collect_upstream_hashes(ctx, guard.unique_id());
                guard
                    .finalize(upstreams)
                    .await
                    .map_err(|e| fs_err!(ErrorCode::Generic, "stop_task failed: {}", e))
            }
            _ => Ok(()),
        }
    }
}

impl PartialEq for RunCacheServiceDecision {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                RunCacheServiceDecision::Execute {
                    after_success: a1, ..
                },
                RunCacheServiceDecision::Execute {
                    after_success: a2, ..
                },
            ) => a1 == a2,
            (
                RunCacheServiceDecision::Clone { clone: c1 },
                RunCacheServiceDecision::Clone { clone: c2 },
            ) => c1 == c2,
            (
                RunCacheServiceDecision::Skip {
                    status: s1,
                    sao_stored_hash: h1,
                    cached_test_result: r1,
                    execution_id: e1,
                },
                RunCacheServiceDecision::Skip {
                    status: s2,
                    sao_stored_hash: h2,
                    cached_test_result: r2,
                    execution_id: e2,
                },
            ) => s1 == s2 && h1 == h2 && r1 == r2 && e1 == e2,
            (RunCacheServiceDecision::Disabled, RunCacheServiceDecision::Disabled) => true,
            _ => false,
        }
    }
}

impl std::fmt::Debug for RunCacheServiceDecision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunCacheServiceDecision::Execute { after_success, .. } => f
                .debug_struct("RunCacheServiceDecision::Execute")
                .field("after_success", after_success)
                .finish(),
            RunCacheServiceDecision::Clone { clone } => f
                .debug_struct("RunCacheServiceDecision::Clone")
                .field("clone", clone)
                .finish(),
            RunCacheServiceDecision::Skip {
                status,
                sao_stored_hash,
                cached_test_result,
                execution_id,
            } => f
                .debug_struct("RunCacheServiceDecision::Skip")
                .field("execution_id", execution_id)
                .field("status", status)
                .field("sao_stored_hash", sao_stored_hash)
                .field("cached_test_result", cached_test_result)
                .finish(),
            RunCacheServiceDecision::Disabled => write!(f, "RunCacheServiceDecision::Disabled"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum RunCacheAfterSuccess {
    None,
    /// The node rebuilt its target without the service observing it — no
    /// decision was sought and no execution will be recorded. Its cached
    /// warehouse metadata now describes pre-build state, so drop it once the
    /// node succeeds.
    InvalidateFreshness,
    Confirm(RunCacheExecutionConfirmation),
    Record(Box<RunCachePendingExecutionRecord>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct RunCacheExecutionConfirmation {
    request_id: String,
    failed_to_clone: bool,
    execution_results: Option<Struct>,
    execution_runtime_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RunCachePendingExecutionRecord {
    input: RunCachePendingExecutionInput,
    /// Set when the record originates from a speculative submit whose verdict
    /// was `ReadyToExecuteUntracked`. Such records were built from a partial
    /// (prefetch-in-flight) dependency snapshot, so their epochs are finalized
    /// against the warm cache before recording, and the `SqlExecution` carries
    /// `from_speculative_submit = true`.
    speculative: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum RunCachePendingExecutionInput {
    Sql(Box<SubmitEnrichedSqlRequest>),
    Values(Box<SubmitValuesRequest>),
}

impl RunCacheExecutionConfirmation {
    fn new(request_id: String, failed_to_clone: bool) -> Option<Self> {
        if request_id.is_empty() {
            None
        } else {
            Some(Self {
                request_id,
                failed_to_clone,
                execution_results: None,
                execution_runtime_ms: None,
            })
        }
    }

    fn with_execution_metadata(
        request_id: String,
        failed_to_clone: bool,
        execution_results: Option<Struct>,
        execution_runtime_ms: Option<i64>,
    ) -> Option<Self> {
        Self::new(request_id, failed_to_clone).map(|mut confirmation| {
            confirmation.execution_results = execution_results;
            confirmation.execution_runtime_ms = execution_runtime_ms;
            confirmation
        })
    }

    /// Attach a `{failures, should_warn, should_error}` payload to this
    /// confirmation. Used by the data-test Confirm path so subsequent runs
    /// can replay the cached verdict.
    pub fn set_test_execution_results(&mut self, result: CachedTestExecutionResult) {
        if self.execution_results.is_none() {
            self.execution_results = Some(build_test_execution_results_struct(result));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CachedTestExecutionResult {
    pub failures: i64,
    pub should_warn: bool,
    pub should_error: bool,
}

/// Build the data-test result payload sent in
/// `ConfirmExecutionRequest.execution_results` so subsequent runs can replay
/// the cached verdict.
pub fn build_test_execution_results_struct(result: CachedTestExecutionResult) -> Struct {
    let fail_value = Value {
        kind: Some(Kind::IntValue(result.failures)),
    };
    let mut fields = HashMap::new();
    fields.insert("failures".to_string(), fail_value);
    fields.insert(
        "should_warn".to_string(),
        Value {
            kind: Some(Kind::BoolValue(result.should_warn)),
        },
    );
    fields.insert(
        "should_error".to_string(),
        Value {
            kind: Some(Kind::BoolValue(result.should_error)),
        },
    );
    Struct { fields }
}

/// Decode the cached data-test result payload from a `SkipExecutionResponse`.
pub fn parse_cached_test_execution_result(
    response: &SkipExecutionResponse,
) -> Option<CachedTestExecutionResult> {
    let results = response.execution_results.as_ref()?;
    Some(CachedTestExecutionResult {
        failures: parse_execution_result_int(results.fields.get("failures")?)?,
        should_warn: parse_execution_result_bool(results.fields.get("should_warn")?)?,
        should_error: parse_execution_result_bool(results.fields.get("should_error")?)?,
    })
}

fn parse_execution_result_int(value: &Value) -> Option<i64> {
    match value.kind.as_ref()? {
        Kind::IntValue(i) => Some(*i),
        Kind::DoubleValue(d) => Some(*d as i64),
        _ => None,
    }
}

fn parse_execution_result_bool(value: &Value) -> Option<bool> {
    match value.kind.as_ref()? {
        Kind::BoolValue(value) => Some(*value),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RunCacheCloneDecision {
    request_id: String,
    clone_sqls: Vec<String>,
    clone_source: String,
    clone_target: String,
    required_source_epoch: Option<i64>,
    execution_results: Option<Struct>,
    execution_runtime_ms: Option<i64>,
    freshness_tolerance_seconds: u64,
    explained_decision: Option<ExplainedDecision>,
    transformed_nodes_by_query: HashMap<String, NodeFuncMapping>,
    execution_decision_id: Option<String>,
}

impl RunCacheCloneDecision {
    pub fn from_response(
        response: &dbt_state::proto::query_cache::ReadyToCloneResponse,
        freshness_tolerance_seconds: i64,
    ) -> Self {
        Self {
            request_id: response.request_id.clone(),
            clone_sqls: response.clone_sqls.clone(),
            clone_source: response.clone_source.clone(),
            clone_target: response.clone_target.clone(),
            required_source_epoch: response.clone_required_last_modified_epoch,
            execution_results: response.clone_execution_results.clone(),
            execution_runtime_ms: response.execution_runtime_ms,
            freshness_tolerance_seconds: freshness_tolerance_seconds.max(0) as u64,
            explained_decision: response.explained_decision.clone(),
            transformed_nodes_by_query: response.transformed_nodes_by_query.clone(),
            execution_decision_id: response.execution_decision_id.clone(),
        }
    }

    pub fn success_confirmation(&self) -> Option<RunCacheExecutionConfirmation> {
        RunCacheExecutionConfirmation::with_execution_metadata(
            self.request_id.clone(),
            false,
            self.execution_results.clone(),
            self.execution_runtime_ms,
        )
    }

    pub fn fallback_confirmation(&self) -> Option<RunCacheExecutionConfirmation> {
        RunCacheExecutionConfirmation::new(self.request_id.clone(), true)
    }

    pub fn clone_source(&self) -> &str {
        &self.clone_source
    }

    pub fn clone_target(&self) -> &str {
        &self.clone_target
    }

    /// Project this decision into a serializable form for time-machine recording.
    ///
    /// Only carries the fields that actually drive clone execution/confirmation
    /// (see `execute_run_cache_service_clone`, `success_status`, `success_confirmation`);
    /// the full protobuf `execution_results`/`transformed_nodes_by_query` are
    /// telemetry-only and dropped, and `explained_decision` is reduced to the
    /// single `is_stale` flag consumers actually read.
    pub fn to_recorded(&self) -> dbt_adapter::time_machine::RecordedRunCacheCloneDecision {
        dbt_adapter::time_machine::RecordedRunCacheCloneDecision {
            request_id: self.request_id.clone(),
            clone_sqls: self.clone_sqls.clone(),
            clone_source: self.clone_source.clone(),
            clone_target: self.clone_target.clone(),
            required_source_epoch: self.required_source_epoch,
            execution_runtime_ms: self.execution_runtime_ms,
            freshness_tolerance_seconds: self.freshness_tolerance_seconds,
            is_stale: self
                .explained_decision
                .as_ref()
                .is_some_and(|decision| decision.is_stale),
            execution_decision_id: self.execution_decision_id.clone(),
        }
    }

    /// Reconstruct a decision from a time-machine recording during replay.
    ///
    /// `execution_results` and `transformed_nodes_by_query` are reset to their
    /// empty defaults since replay never confirms back to the live service
    /// (see `confirm_run_cache_service_execution`'s client-absent early return).
    pub fn from_recorded(
        recorded: dbt_adapter::time_machine::RecordedRunCacheCloneDecision,
    ) -> Self {
        Self {
            request_id: recorded.request_id,
            clone_sqls: recorded.clone_sqls,
            clone_source: recorded.clone_source,
            clone_target: recorded.clone_target,
            required_source_epoch: recorded.required_source_epoch,
            execution_results: None,
            execution_runtime_ms: recorded.execution_runtime_ms,
            freshness_tolerance_seconds: recorded.freshness_tolerance_seconds,
            explained_decision: Some(ExplainedDecision {
                is_stale: recorded.is_stale,
                ..Default::default()
            }),
            transformed_nodes_by_query: HashMap::new(),
            execution_decision_id: recorded.execution_decision_id,
        }
    }

    pub fn replay_status(&self) -> NodeStatus {
        if self
            .explained_decision
            .as_ref()
            .is_some_and(|decision| decision.is_stale)
        {
            NodeStatus::ReusedCloned(Some(self.freshness_tolerance_seconds))
        } else {
            NodeStatus::ReusedCloned(None)
        }
    }

    fn success_status(&self) -> NodeStatus {
        self.replay_status()
    }
}

pub fn record_run_cache_clone_decision(node_id: &str, clone: &RunCacheCloneDecision) {
    let Some(recorder) = dbt_adapter::time_machine::global_recorder() else {
        return;
    };
    recorder.record_run_cache_clone(node_id, clone.to_recorded());
}

pub fn record_dev_clone_decision(node_id: &str, clone: &RunCacheCloneDecision) {
    let Some(recorder) = dbt_adapter::time_machine::global_recorder() else {
        return;
    };
    recorder.record_dev_clone(node_id, clone.to_recorded());
}

pub fn replay_run_cache_clone_decision(node_id: &str) -> Option<RunCacheCloneDecision> {
    let replayer = dbt_adapter::time_machine::global_replayer()?;
    let event = replayer.get_run_cache_clone_event_for_phase(node_id, false)?;
    Some(RunCacheCloneDecision::from_recorded(event.clone.clone()))
}

pub fn replay_dev_clone_decision(node_id: &str) -> Option<RunCacheCloneDecision> {
    let replayer = dbt_adapter::time_machine::global_replayer()?;
    let event = replayer.get_run_cache_clone_event_for_phase(node_id, true)?;
    Some(RunCacheCloneDecision::from_recorded(event.clone.clone()))
}

/// If the node is a selected (non-deferred) view model, insert its
/// compiled SQL into the run-scoped traverser cache so downstream
/// models do not remotely fetch the view's DDL.
///
/// Deferred view models are not inserted — they are resolved via the
/// remote fetch performed by [`run_cache_service_before_run`].
/// Non-view materializations are no-ops (their compiled SQL is not
/// view DDL). Redshift views are no-ops too: their definition is read from
/// the warehouse.
pub fn insert_compiled_view_definition(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    task_result: &TaskResult,
) {
    if !ctx.inner.run_cache_ctx.run_cache_service_requested {
        return;
    }
    let Some(traverser) = ctx.inner.run_cache_ctx.view_traverser.as_ref() else {
        return;
    };
    let Some(model) = node.as_any().downcast_ref::<DbtModel>() else {
        return;
    };
    if model.materialized() != DbtMaterialization::View {
        return;
    }
    let compiled_sql = task_result.sql_instruction.sql.as_str();
    if compiled_sql.is_empty() {
        return;
    }

    let adapter_type = node.node_adapter();
    // Redshift resolves the view body at `CREATE VIEW` and stores the resolved
    // form: `select id from "db"."s"."t"` reads back as `SELECT t.id FROM s.t;`.
    // A run that builds the view would send the compiled SQL, and a run that
    // does not select the view would send the stored form. The service would
    // see a changed view definition and rebuild a model behind the view. Every
    // run reads the definition from the warehouse instead, as v1 does.
    if adapter_type == AdapterType::Redshift {
        return;
    }
    let Ok(relation) = create_relation_from_node(adapter_type, node, None) else {
        return;
    };

    // Deferred nodes are resolved remotely by the start-of-run traversal.
    // Fail closed on canonical-fqn errors: without a cfqn we cannot rule
    // out that this node is deferred, and inserting a deferred view's
    // local compiled SQL would shadow the production definition for
    // downstream lookups keyed by `semantic_fqn`.
    let Ok(cfqn) = relation.get_canonical_fqn() else {
        emit_warn_log_message(
            ErrorCode::StateServiceWarn,
            format!(
                "Skipping compiled view definition insert for node {}: canonical FQN unavailable; cannot determine deferral status",
                node.unique_id()
            ),
        );
        return;
    };
    if ctx
        .inner
        .run_cache_ctx
        .run_cache_deferred_fqns
        .contains(&cfqn.to_string())
    {
        return;
    }

    let Some(dialect) = dialect_of(adapter_type) else {
        return;
    };
    // Derive default_catalog / default_schema by parsing the relation's
    // canonical FQN, mirroring what `fetch_view_definitions` does on the
    // adapter side. `node.database()` / `node.schema()` come from the
    // user's profile and may preserve lowercase, which on Snowflake then
    // produces quoted-lowercase synthetic relations downstream that don't
    // resolve in the warehouse — see `test_transitive_dependencies_tracked`.
    let fqn = relation.semantic_fqn();
    let (default_catalog, default_schema) = match FullyQualifiedName::parse(&fqn, dialect) {
        Ok(parsed) => (
            parsed.catalog().name().to_string(),
            parsed.schema().name().to_string(),
        ),
        Err(_) => (node.database().to_string(), node.schema().to_string()),
    };
    traverser.insert_view_definition(dbt_adapter::metadata::ViewDefinition {
        fqn,
        definition: compiled_sql.to_string(),
        dialect: adapter_type,
        default_catalog,
        default_schema,
    });
}

/// A clock bootstrapped once per run from a single warehouse SYSDATE() sample.
///
/// `now_ms` returns that sample plus local monotonic elapsed time, so every
/// call after the first is pure arithmetic — no additional warehouse queries.
/// Used in `confirm_run_cache_service_execution` to stamp freshly-executed
/// tables without re-querying `information_schema`.
///
/// `Instant::now()` is recorded *before* the warehouse query fires so that
/// the round-trip time (~50-100 ms) is baked into every subsequent `elapsed`
/// calculation, making `now_ms()` reliably land above `LAST_ALTERED` despite
/// small local-vs-warehouse clock skew on Snowflake/Redshift/BigQuery.
///
/// Databricks is intentionally excluded from the heuristic clock
/// (`heuristic_clock_enabled_for_adapter`).  DESCRIBE HISTORY timestamps have
/// millisecond precision and can land a few milliseconds above H due to clock
/// skew, causing the service to see a dependency as "changed" and fall back
/// to Execute.  For Databricks, confirms use the actual DESCRIBE HISTORY epoch
/// directly via `refresh_final_last_modified_epoch_for_node`, making the
/// stored and submitted epochs identical and the comparison exact.
#[derive(Debug)]
pub struct HeuristicClock {
    pub(crate) start_instant: Instant,
    pub(crate) start_ts_ms: i64,
}

impl HeuristicClock {
    /// Sample the warehouse clock and return a bootstrapped clock, or `None`
    /// if the adapter is not opted in or the query fails.
    pub async fn bootstrap(ctx: &TaskRunnerCtx) -> Option<Self> {
        if !heuristic_clock_enabled_for_adapter(ctx.default_adapter_type()) {
            return None;
        }
        let start_instant = Instant::now();
        let start_ts_ms = warehouse_now_ms(ctx).await?;
        Some(Self {
            start_instant,
            start_ts_ms,
        })
    }

    pub fn now_ms(&self) -> i64 {
        self.start_ts_ms + self.start_instant.elapsed().as_millis() as i64
    }
}

/// Query the warehouse for its current epoch-millisecond timestamp.
/// Returns `None` when the adapter is unsupported or the query fails.
async fn warehouse_now_ms(ctx: &TaskRunnerCtx) -> Option<i64> {
    let sql: &'static str = match ctx.default_adapter_type() {
        AdapterType::Snowflake => "SELECT DATE_PART('epoch_millisecond', SYSDATE())",
        AdapterType::Redshift => "SELECT (EXTRACT(EPOCH FROM GETDATE()) * 1000)::BIGINT",
        AdapterType::Databricks => "SELECT unix_millis(current_timestamp())",
        AdapterType::Bigquery => "SELECT UNIX_MILLIS(CURRENT_TIMESTAMP())",
        _ => return None,
    };
    let ctx_inner = ctx.clone();
    run_blocking_task_operation(move || -> Option<i64> {
        let adapter = ctx_inner.env.get_adapter_ref()?;
        let query_ctx = QueryCtx::default().with_desc("dbt State run clock");
        let (_, table) = adapter
            .execute_without_state(Some(&query_ctx), sql, true, None)
            .ok()?;
        table.original_record_batch().first_value_as_i64()
    })
    .await
    .ok()
    .flatten()
}

/// Return `true` for adapters that opt into the heuristic clock.
fn heuristic_clock_enabled_for_adapter(adapter_type: AdapterType) -> bool {
    matches!(
        adapter_type,
        // Databricks is intentionally excluded: DESCRIBE HISTORY timestamps have
        // millisecond precision and can exceed H by a few ms due to local-vs-warehouse
        // clock skew, causing the service to misidentify deps as "changed". Databricks
        // confirms use the actual DESCRIBE HISTORY epoch directly instead, making the
        // stored and submitted epochs consistent.
        AdapterType::Snowflake | AdapterType::Redshift | AdapterType::Bigquery
    )
}

fn has_non_empty_schema(relation: &dyn BaseRelation) -> bool {
    relation
        .schema()
        .is_some_and(|schema| !schema.trim().is_empty())
}

pub(crate) fn has_metadata_address(adapter_type: AdapterType, relation: &dyn BaseRelation) -> bool {
    has_non_empty_schema(relation)
        && (adapter_type != AdapterType::Bigquery
            || relation
                .database()
                .is_some_and(|database| !database.trim().is_empty()))
}

fn parse_case_sensitivity_result(batch: &RecordBatch) -> Option<bool> {
    let schema = batch.schema();
    let column_name = schema.fields().first()?.name();

    let col = batch.column_values::<BooleanArray>(column_name).ok()?;
    (col.len() == 1 && col.is_valid(0)).then(|| col.value(0))
}

async fn check_redshift_case_sensitivity(ctx: &TaskRunnerCtx) -> bool {
    let sql: &str =
        "SELECT CURRENT_SETTING('enable_case_sensitive_identifier')::boolean AS case_sensitive";
    let ctx_inner = ctx.clone();
    run_blocking_task_operation(move || -> Option<bool> {
        let adapter = ctx_inner.env.get_adapter_ref()?;

        let query_ctx = QueryCtx::default().with_desc("Redshift case-sensitivity setting check");
        let (_, table) = adapter
            .execute_without_state(Some(&query_ctx), sql, true, None)
            .ok()?;
        parse_case_sensitivity_result(&table.original_record_batch())
    })
    .await
    .ok()
    .flatten()
    .unwrap_or(false)
}
/// Collect every relation and source freshness override needed for the run's
/// metadata prefetch.
///
/// Returns a map of `semantic_fqn → relation` covering:
/// - the own target relation of every selected model, snapshot and seed. Other
///   node types (e.g. data tests, whose audit table only exists with
///   `store_failures`) are skipped, as are ephemeral and inline models
/// - the relations of every selected node's runtime dependencies (models,
///   snapshots, seeds, sources), resolved transitively through ephemeral and
///   inline models, which have no relation of their own
/// - for unselected dependencies that static analysis deferred, the deferred
///   relation in addition to the local one
///
/// Graph-only nodes with no warehouse relation are skipped (see
/// `has_metadata_address`).
///
/// Taking the individual components rather than a `&TaskRunnerCtx` keeps this
/// function unit-testable without a live adapter.
fn collect_global_prefetch_relations(
    adapter_type: AdapterType,
    runnable_set: &BTreeSet<String>,
    runtime_deps: &BTreeMap<String, BTreeSet<String>>,
    nodes: &dbt_schemas::schemas::Nodes,
    defer_nodes: Option<&dbt_schemas::schemas::Nodes>,
    deferred_fqns: &BTreeSet<String>,
) -> BTreeMap<String, Arc<dyn BaseRelation>> {
    let mut relations: BTreeMap<String, Arc<dyn BaseRelation>> = BTreeMap::new();
    let mut add = |node: &dyn InternalDbtNodeAttributes| {
        let Ok(relation) = create_relation_from_node(adapter_type, node, None) else {
            return;
        };
        if !has_metadata_address(adapter_type, relation.as_ref()) {
            return;
        }
        relations
            .entry(relation.semantic_fqn())
            .or_insert_with(|| relation.into());
    };

    for node_id in runnable_set {
        let Some(node) = nodes.get_node(node_id) else {
            continue;
        };
        let node_any = node.as_any();

        let should_prefetch_target = match node_any.downcast_ref::<DbtModel>() {
            Some(model) => !is_no_op_model_materialization(model.materialized()),
            None => node_any.is::<DbtSnapshot>() || node_any.is::<DbtSeed>(),
        };
        if should_prefetch_target {
            add(node);
        }

        let mut stack: Vec<&str> = runtime_deps
            .get(node_id)
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
        let mut visited: HashSet<&str> = HashSet::new();
        while let Some(dep_id) = stack.pop() {
            if !visited.insert(dep_id) {
                continue;
            }
            let Some(dep_node) = nodes.get_node(dep_id) else {
                continue;
            };
            let dep_any = dep_node.as_any();
            if let Some(model) = dep_any.downcast_ref::<DbtModel>()
                && is_no_op_model_materialization(model.materialized())
            {
                stack.extend(
                    model
                        .__base_attr__
                        .depends_on
                        .nodes
                        .iter()
                        .map(String::as_str),
                );
                continue;
            }
            if !dep_any.is::<DbtModel>()
                && !dep_any.is::<DbtSnapshot>()
                && !dep_any.is::<DbtSeed>()
                && !dep_any.is::<DbtSource>()
            {
                continue;
            }
            add(dep_node);
            if !runnable_set.contains(dep_id)
                && let Some(deferred_node) = defer_nodes.and_then(|d| d.get_node(dep_id))
                && let Ok(relation) = create_relation_from_node(adapter_type, deferred_node, None)
                && deferred_fqns.contains(&relation.semantic_fqn())
            {
                add(deferred_node);
            }
        }
    }

    relations
}

/// Render a `Query` override's `loaded_at_query` Jinja so macros / `{{ this }}`
/// expand before the SQL is sent; `Field` overrides pass through unchanged.
fn render_freshness_override(
    ovr: FreshnessOverride,
    relation: &Arc<dyn BaseRelation>,
    jinja_env: &JinjaEnv,
    base_context: &BTreeMap<String, minijinja::Value>,
) -> FsResult<FreshnessOverride> {
    let FreshnessOverride::Query(query) = ovr else {
        return Ok(ovr);
    };

    let mut render_context = base_context.clone();
    render_context.insert(
        "this".to_owned(),
        RelationObject::new(relation.clone()).into_value(),
    );
    let require = |part: Option<&str>, name: &str| -> FsResult<String> {
        part.map(str::to_owned).ok_or_else(|| {
            fs_err!(
                ErrorCode::Unexpected,
                "Cannot render loaded_at_query for source '{}': missing {name}",
                relation.semantic_fqn(),
            )
        })
    };
    // Database is optional because some adapters (e.g. BigQuery) render relations without one
    render_context.insert(
        "database".to_owned(),
        minijinja::Value::from(relation.database()),
    );
    render_context.insert(
        "schema".to_owned(),
        minijinja::Value::from(require(relation.schema(), "schema")?),
    );
    render_context.insert(
        "identifier".to_owned(),
        minijinja::Value::from(require(relation.identifier(), "identifier")?),
    );

    let rendered = jinja_env
        .render_named_str(&relation.semantic_fqn(), &query, &render_context, &[])
        .map_err(|e| FsError::from_jinja_err(e, "Failed to render source loaded_at_query"))?;
    Ok(FreshnessOverride::Query(rendered))
}

/// The runnable nodes dbt State makes a decision for: `runnable_set` minus the disabled ones.
/// A node that still gets a decision never depends on a disabled one.
pub(crate) fn state_decidable_set(ctx: &TaskRunnerCtx) -> BTreeSet<String> {
    ctx.inner
        .runnable_set
        .iter()
        .filter(|id| !ctx.inner.run_cache_ctx.state_disabled_by.contains_key(*id))
        .cloned()
        .collect()
}

/// Batch-prefetch `last_modified_epoch` for all selected nodes and their
/// runtime dependencies, warming `run_cache_metadata` before any per-node
/// submit fires.
///
/// After this call, `last_modified_epoch_for_relation` returns a cache hit
/// for every relation in the prefetch set, eliminating the per-node warehouse
/// round-trips that `collect_table_modified_infos` would otherwise incur.
///
/// This runs in the background (see `run_cache_service_before_run`); a failure
/// no longer aborts the run. The error is propagated to the caller, which logs
/// it and lets the per-node paths fall back to their own freshness lookups.
async fn prefetch_global_last_modified_epochs(ctx: &TaskRunnerCtx) -> FsResult<()> {
    let relations = collect_global_prefetch_relations(
        ctx.default_adapter_type(),
        &state_decidable_set(ctx),
        &ctx.inner.runtime_deps,
        ctx.nodes(),
        ctx.defer_nodes(),
        &ctx.inner.run_cache_ctx.run_cache_deferred_fqns,
    );
    if relations.is_empty() {
        return Ok(());
    }
    let overrides = source_freshness_overrides_for(ctx, relations.keys())?;
    let started_at = Instant::now();
    let result = bulk_prefetch_last_modified_by_schema(ctx, &relations, &overrides).await;
    maybe_warn_slow_metadata_prefetch(ctx, started_at.elapsed());
    result
}

/// Total freshness-prefetch time above which we hint that a dedicated metadata
/// warehouse would help. Mirrors the dbt-core run-cache plugin's threshold.
const SLOW_METADATA_PREFETCH_WARN_THRESHOLD: std::time::Duration =
    std::time::Duration::from_secs(15);

/// Whether the slow-metadata-prefetch hint should fire.
///
/// The `metadata_warehouse` config (and this INFORMATION_SCHEMA-based fetch) is
/// Snowflake-specific, so the hint only applies there. It is pointless once a
/// dedicated warehouse is already configured, since setting it is the fix.
fn should_warn_slow_metadata_prefetch(
    adapter_type: AdapterType,
    options: &MetadataQueryOptions,
    elapsed: std::time::Duration,
) -> bool {
    let has_metadata_warehouse = options
        .warehouse
        .as_deref()
        .is_some_and(|warehouse| !warehouse.is_empty());
    adapter_type == AdapterType::Snowflake
        && !has_metadata_warehouse
        && elapsed >= SLOW_METADATA_PREFETCH_WARN_THRESHOLD
}

/// Hint (at most once per run) that configuring a dedicated metadata warehouse
/// would route these introspection queries to an isolated warehouse and run
/// them with better parallelism, when the freshness prefetch spent a long time
/// in INFORMATION_SCHEMA without one configured.
fn maybe_warn_slow_metadata_prefetch(ctx: &TaskRunnerCtx, elapsed: std::time::Duration) {
    let metadata_options = run_cache_metadata_query_options(ctx);
    if !should_warn_slow_metadata_prefetch(ctx.default_adapter_type(), &metadata_options, elapsed) {
        return;
    }
    emit_warn_log_message(
        ErrorCode::StateServiceWarn,
        format!(
            "Fetching table metadata (e.g., last modified timestamps) from INFORMATION_SCHEMA \
             took {:.1}s. Set the `metadata_warehouse` config to route these introspection \
             queries to a dedicated warehouse. This will lead to better parallelism and reduced \
             contention, resulting in these queries being executed significantly faster.",
            elapsed.as_secs_f64()
        ),
    );
}

/// Prefetch last-modified epochs for the selected relations and warm
/// `run_cache_metadata`.
///
/// Relations with source overrides (`loaded_at_query` / `loaded_at_field`) are
/// handled separately via the per-table path so their custom freshness logic is
/// preserved. Everything else is handed to the metadata adapter's
/// `freshness_all_in_schemas`, which owns the engine-specific strategy (per-schema
/// dumps, metadata-warehouse fan-out, adaptive broad-vs-sequential). Failures are
/// fail-open: a relation whose freshness could not be determined is cached as
/// unknown (`None`), never aborting the run.
async fn cache_unknown_last_modified_epochs(
    cache: &RunCacheMetadataCache,
    relations: &BTreeMap<String, Arc<dyn BaseRelation>>,
) {
    let prefetch_guards = begin_last_modified_prefetches(cache, relations).await;
    for (name, guard) in prefetch_guards {
        guard.insert_last_modified_epoch(name, None);
    }
}

async fn begin_last_modified_prefetches<'a>(
    cache: &'a RunCacheMetadataCache,
    relations: &BTreeMap<String, Arc<dyn BaseRelation>>,
) -> BTreeMap<String, MetadataPrefetchGuard<'a>> {
    let mut guards = relations
        .keys()
        .map(|name| (name.clone(), cache.begin_last_modified_prefetch(name)))
        .collect::<BTreeMap<_, _>>();
    for guard in guards.values_mut() {
        guard.acquire().await;
    }
    guards
}

async fn bulk_prefetch_last_modified_by_schema(
    ctx: &TaskRunnerCtx,
    relations: &BTreeMap<String, Arc<dyn BaseRelation>>,
    overrides: &BTreeMap<String, FreshnessOverride>,
) -> FsResult<()> {
    let cache = &ctx.inner.run_cache_ctx.run_cache_metadata;
    let Some(adapter) = ctx.env.get_adapter_ref() else {
        cache_unknown_last_modified_epochs(cache, relations).await;
        return Ok(());
    };
    let Some(metadata_adapter) = adapter.metadata_adapter() else {
        cache_unknown_last_modified_epochs(cache, relations).await;
        return Ok(());
    };

    let metadata_options = run_cache_metadata_query_options(ctx);

    // Separate relations with overrides — they need the per-table path so
    // their custom freshness queries (loaded_at_query / loaded_at_field) fire.
    let (override_relations, bulk_relations) = split_relations_by_override(relations, overrides);

    // Handle overrides via the existing per-table path.
    if !override_relations.is_empty() {
        refresh_last_modified_epochs(ctx, &override_relations, overrides).await?;
    }

    if bulk_relations.is_empty() {
        return Ok(());
    }

    let prefetch_guards = begin_last_modified_prefetches(cache, &bulk_relations).await;

    // A concurrent caller may have already resolved some of these relations
    // while this call waited on the per-relation locks above (each lock is
    // held until its holder finishes writing). Re-check the cache now that
    // every lock is acquired so this call neither re-queries the warehouse
    // nor clobbers an already-cached value with `None` on its own failure.
    let bulk_relations: BTreeMap<String, Arc<dyn BaseRelation>> = bulk_relations
        .into_iter()
        .filter(|(name, _)| cache.last_modified_epoch(name).is_none())
        .collect();
    if bulk_relations.is_empty() {
        return Ok(());
    }

    // `freshness_all_in_schemas` keys its result by `semantic_fqn`; keep the
    // mapping back to each relation's cache name (rendered relation name).
    let semantic_to_name: BTreeMap<String, String> = bulk_relations
        .iter()
        .map(|(name, rel)| (rel.semantic_fqn(), name.clone()))
        .collect();
    let relation_values: Vec<Arc<dyn BaseRelation>> = bulk_relations.values().cloned().collect();

    // The adapter owns the strategy and is fail-open per group internally; treat
    // a top-level error the same way (unknown freshness for the whole batch) so a
    // metadata failure never aborts the run.
    let freshness = match metadata_adapter
        .freshness_all_in_schemas(
            &relation_values,
            &metadata_options,
            adapter.cancellation_token(),
        )
        .await
    {
        Ok(freshness) => freshness,
        Err(Cancellable::Error(err)) if err.kind() == AdapterErrorKind::ReplayDataMissing => {
            // Older recordings may not contain the new schema-bulk event, but
            // they can contain the existing per-table freshness event.
            legacy_freshness(
                metadata_adapter.as_ref(),
                &relation_values,
                None,
                &metadata_options,
                adapter.cancellation_token(),
            )
            .await
            .map_err(into_fs_error)?
        }
        Err(Cancellable::Cancelled) => return Err(into_fs_error(Cancellable::Cancelled)),
        // A cancelled join/query can surface as `Cancellable::Error` with kind
        // `Cancelled` instead of `Cancellable::Cancelled` — treat it the same
        // way so cancellation always stops the run instead of fail-opening.
        Err(Cancellable::Error(err)) if err.kind() == AdapterErrorKind::Cancelled => {
            return Err(into_fs_error(Cancellable::Error(err)));
        }
        Err(err) => {
            let err = into_fs_error(err);
            emit_warn_log_message(
                ErrorCode::StateServiceWarn,
                format!(
                    "dbt State freshness prefetch failed for {} relations: {err}; caching unknown \
                     freshness",
                    semantic_to_name.len()
                ),
            );
            BTreeMap::new()
        }
    };

    for (semantic_fqn, name) in &semantic_to_name {
        let epoch = freshness
            .get(semantic_fqn)
            .map(|m| m.last_altered.timestamp_millis());
        if let Some(guard) = prefetch_guards.get(name) {
            // Type first: a reader that sees the epoch must also see the type.
            if let Some(object_type) = freshness
                .get(semantic_fqn)
                .and_then(|m| m.object_type.as_ref())
            {
                guard.insert_object_type(name, object_type.clone());
            }
            guard.insert_last_modified_epoch(name, epoch);
        }
    }

    Ok(())
}

/// Start-of-run hook. Fires once before any model executes.
///
/// `runs_nodes` is whether the task graph has Run-phase tasks. Only those
/// tasks submit to the dbt State service. A command without them (for
/// example `compile` or `show`) uses the service only for auto-deferral, so
/// this hook then starts the session telemetry and does nothing else.
///
/// Otherwise it starts a background task that batch-prefetches `last_modified_epoch` for all
/// selected nodes and their runtime dependencies into `run_cache_metadata`, so
/// per-node submits resolve freshness from the in-process cache instead of
/// issuing individual warehouse queries.
///
/// The prefetch runs concurrently with node execution rather than blocking the
/// whole run: while it is in flight, a node issues a speculative submit using
/// only the dependency epochs already resolved (see `submit_model` and friends).
/// A failed prefetch no longer aborts the run — it is logged and the per-node
/// paths fall back to their own freshness lookups.
///
/// Note: the view-definition traversal that was previously run here as a
/// pre-warm has been removed. It used `collect_view_traversal_roots` (a
/// dep-graph-based approach) to approximate which relations the per-node
/// SQL parser would find. For deferred models with `generate_alias_name`
/// macros this produces incorrect FQNs (prod schema + dev alias) that do
/// not exist in the warehouse, causing hard TABLE_NOT_FOUND failures.
///
/// The per-node path in `collect_query_dependencies` already handles view
/// traversal correctly by parsing compiled SQL directly (matching the
/// plugin's approach), and the traverser's shared cache means each view is
/// fetched at most once per run. Total IO is identical — only the timing
/// changes from eager/pre-run to lazy/per-node.
pub async fn run_cache_service_before_run(
    ctx: &TaskRunnerCtx,
    runs_nodes: bool,
) -> AdapterResult<()> {
    run_cache_service_start_telemetry(ctx).await;

    // The prefetch, the run-start clock and the Redshift probe only feed
    // per-node submits. Skip their warehouse queries when no node submits.
    if !runs_nodes {
        return Ok(());
    }

    let prefetch = ctx.inner.run_cache_ctx.prefetch.clone();
    prefetch.mark_started();

    let prefetch_ctx = ctx.clone();
    let handle = dbt_common::tracing::spawn_traced(async move {
        if let Err(err) = prefetch_global_last_modified_epochs(&prefetch_ctx).await {
            emit_warn_log_message(
                ErrorCode::StateServiceWarn,
                format!(
                    "dbt State dependency last-modified prefetch failed: {err}; \
                     falling back to per-node freshness lookups"
                ),
            );
        }
        prefetch_ctx.inner.run_cache_ctx.prefetch.mark_done();
    });
    prefetch.set_handle(handle).await;

    // Column-aware reuse: start the schema prefetch. A no-op unless a node needs it.
    super::column_aware::start_prefetch_schemas(ctx).await;

    if let Some(clock) = HeuristicClock::bootstrap(ctx).await {
        let _ = ctx.inner.run_cache_ctx.heuristic_clock.set(clock);
    }

    if ctx.default_adapter_type() == AdapterType::Redshift {
        ctx.inner
            .run_cache_ctx
            .redshift_case_sensitivity_enabled
            .get_or_init(|| async { check_redshift_case_sensitivity(ctx).await })
            .await;
    }

    Ok(())
}

/// Whether the background dependency prefetch has completed.
///
/// Returns `false` before the prefetch is started and while it is in flight;
/// `true` once the background task has finished (or there was nothing to
/// prefetch). A node uses this to decide whether to issue a speculative submit
/// (prefetch still pending) or a regular one (prefetch already complete).
fn is_prefetch_ready(ctx: &TaskRunnerCtx) -> bool {
    let prefetch = &ctx.inner.run_cache_ctx.prefetch;
    prefetch.is_started() && prefetch.is_done()
}

/// Await the background dependency prefetch to completion.
///
/// Joins the background task once: the first call takes and awaits the handle,
/// and subsequent calls find no handle and return without waiting. When the
/// prefetch was never started (no handle was ever set) this also returns
/// immediately. In every case the call is fail-open — a join error or task
/// panic is logged and swallowed, and the prefetch is marked done so callers
/// can always proceed — so it never blocks the command from making progress.
async fn await_prefetch(ctx: &TaskRunnerCtx) {
    let prefetch = &ctx.inner.run_cache_ctx.prefetch;
    if let Err(err) = prefetch.join().await {
        emit_warn_log_message(
            ErrorCode::StateServiceWarn,
            format!(
                "dbt State dependency last-modified prefetch task did not complete cleanly: {err}; \
                 continuing"
            ),
        );
    }
    prefetch.mark_done();
}

pub async fn run_cache_service_start_telemetry(ctx: &TaskRunnerCtx) {
    submit_run_cache_session_start(ctx).await;
}

pub async fn run_cache_service_after_run(ctx: &TaskRunnerCtx, cancelled: bool) {
    let result = if cancelled {
        SessionEndResult::Cancelled
    } else if !ctx
        .inner
        .run_stats
        .iter_sync(|_, stat| stat.status != NodeStatus::Errored)
        || !ctx
            .inner
            .analyze_stats
            .iter_sync(|_, stat| stat.status != NodeStatus::Errored)
    {
        SessionEndResult::Failure
    } else {
        SessionEndResult::Success
    };
    submit_run_cache_session_end(ctx, result).await;
}

/// `cancelled` distinguishes a run aborted via the run's `CancellationToken`
/// (e.g. a user hitting Ctrl-C) from any other early-return failure, so the
/// dbt State service can tell the two apart in telemetry.
pub async fn run_cache_service_after_run_failed(ctx: &TaskRunnerCtx, cancelled: bool) {
    let result = if cancelled {
        SessionEndResult::Cancelled
    } else {
        SessionEndResult::Failure
    };
    submit_run_cache_session_end(ctx, result).await;
}

/// Number of telemetry events buffered before new events are dropped.
/// Matches the Python dbt State client's `TelemetryDispatcher` queue bound.
const TELEMETRY_QUEUE_CAPACITY: usize = 150;

/// Maximum number of events sent in a single `SubmitTelemetryBatch` RPC.
/// Matches the Python dbt State client's `TelemetryDispatcher` batch bound.
const TELEMETRY_MAX_BATCH_SIZE: usize = 50;

/// Longest a queued event waits before being flushed, absent a full batch.
/// Matches the Python dbt State client's `TelemetryDispatcher` emit interval.
const TELEMETRY_MAX_EMIT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Retries for a batch that failed with a retriable error before its events
/// are dropped. Matches the Python dbt State client's `TelemetryDispatcher`.
const TELEMETRY_MAX_RETRY_COUNT: u32 = 3;

type QueuedTelemetryEvent = (ClientTelemetryEvent, u32);

/// Background dispatcher that batches and submits dbt State telemetry events
/// without blocking node execution, mirroring the async batching design of
/// the Python dbt State client's telemetry dispatcher: events are pushed
/// onto a bounded channel (non-blocking, drop-on-full) and a single
/// background task flushes whatever is queued into one `SubmitTelemetryBatch`
/// RPC per batch, either once `TELEMETRY_MAX_BATCH_SIZE` events have
/// accumulated or `TELEMETRY_MAX_EMIT_INTERVAL` has elapsed, whichever comes
/// first. A batch that fails with a retriable error is re-queued (up to
/// `TELEMETRY_MAX_RETRY_COUNT` times per event); anything else is dropped.
///
/// `flush` closes the channel and awaits the worker so the run's final
/// events (in particular session-end) get a chance to be delivered before
/// the process exits.
pub struct TelemetryDispatcher {
    sender: tokio::sync::Mutex<Option<mpsc::Sender<QueuedTelemetryEvent>>>,
    worker: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl TelemetryDispatcher {
    fn spawn(client: dbt_state::service_client::SharedRunCacheServiceClient) -> Self {
        let (sender, receiver) = mpsc::channel(TELEMETRY_QUEUE_CAPACITY);
        let worker = dbt_common::tracing::spawn_traced(Self::run(client, receiver));
        Self {
            sender: tokio::sync::Mutex::new(Some(sender)),
            worker: tokio::sync::Mutex::new(Some(worker)),
        }
    }

    async fn run(
        client: dbt_state::service_client::SharedRunCacheServiceClient,
        mut receiver: mpsc::Receiver<QueuedTelemetryEvent>,
    ) {
        // Retries go straight back into `buffer`, not through the channel: a
        // `Sender` clone held by this task would stop `recv` from ever
        // returning `None`, hanging `flush()` forever.
        let mut buffer: Vec<QueuedTelemetryEvent> = Vec::new();
        let mut interval = tokio::time::interval(TELEMETRY_MAX_EMIT_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                event = receiver.recv() => {
                    let Some(event) = event else {
                        Self::flush_buffer(&client, &mut buffer).await;
                        break;
                    };
                    buffer.push(event);
                    // `==`, not `>=`: a requeued failure can leave `buffer`
                    // at the cap already, and `>=` would re-flush on every
                    // event after that with no gap between retries.
                    if buffer.len() == TELEMETRY_MAX_BATCH_SIZE {
                        Self::flush_buffer(&client, &mut buffer).await;
                    }
                }
                _ = interval.tick() => {
                    Self::flush_buffer(&client, &mut buffer).await;
                }
            }
        }
    }

    /// Drain `buffer` in chunks of at most `TELEMETRY_MAX_BATCH_SIZE`, one
    /// `SubmitTelemetryBatch` RPC per chunk, stopping at the first chunk that
    /// fails. Fail-open: a retriable failure re-queues that chunk (bounded by
    /// `TELEMETRY_MAX_RETRY_COUNT`); anything else drops it.
    async fn flush_buffer(
        client: &dbt_state::service_client::SharedRunCacheServiceClient,
        buffer: &mut Vec<QueuedTelemetryEvent>,
    ) {
        while !buffer.is_empty() {
            let chunk_size = buffer.len().min(TELEMETRY_MAX_BATCH_SIZE);
            let chunk: Vec<QueuedTelemetryEvent> = buffer.drain(..chunk_size).collect();
            let events = chunk.iter().map(|(event, _)| event.clone()).collect();
            let Err(err) = client.submit_telemetry_batch(telemetry_batch(events)).await else {
                continue;
            };
            if !err.is_retriable_telemetry_submission() {
                emit_trace_log_message(|| {
                    format!(
                        "dbt State service telemetry batch failed: {err}; dropping {} event(s)",
                        chunk.len()
                    )
                });
                return;
            }
            for (event, retry_count) in chunk {
                if retry_count >= TELEMETRY_MAX_RETRY_COUNT {
                    emit_trace_log_message(|| {
                        "dbt State telemetry event exceeded max retries; dropping".to_string()
                    });
                    continue;
                }
                buffer.push((event, retry_count + 1));
            }
            return;
        }
    }

    /// Enqueue an event without blocking on network I/O. Drops the event
    /// (fail-open) if the queue is full or the dispatcher has been flushed.
    async fn send(&self, event: ClientTelemetryEvent) {
        let guard = self.sender.lock().await;
        if let Some(sender) = guard.as_ref() {
            if sender.try_send((event, 0)).is_err() {
                emit_trace_log_message(|| {
                    "dbt State telemetry queue full; dropping event".to_string()
                });
            }
        }
    }

    /// Enqueue a critical event, waiting for capacity instead of dropping it.
    async fn send_critical(&self, event: ClientTelemetryEvent) {
        let sender = self.sender.lock().await.as_ref().cloned();
        if let Some(sender) = sender
            && sender.send((event, 0)).await.is_err()
        {
            emit_trace_log_message(|| {
                "dbt State telemetry dispatcher is closed; dropping critical event".to_string()
            });
        }
    }

    /// Close the queue and await the worker so already-queued events flush
    /// before the caller proceeds. Fail-open: a join error is swallowed.
    async fn flush(&self) {
        self.sender.lock().await.take();
        if let Some(handle) = self.worker.lock().await.take() {
            let _ = handle.await;
        }
    }
}

async fn submit_run_cache_session_end(ctx: &TaskRunnerCtx, result: SessionEndResult) {
    let run_cache_ctx = &ctx.inner.run_cache_ctx;
    if run_cache_ctx
        .telemetry_session_ended
        .swap(true, Ordering::Relaxed)
    {
        return;
    }

    let Some(start) = run_cache_ctx.telemetry_session_start.get() else {
        return;
    };
    let description = match result {
        SessionEndResult::Success => "completed",
        SessionEndResult::Failure => "completed with errors",
        SessionEndResult::Cancelled => "cancelled",
    };
    let event = session_end_event(
        start.elapsed(),
        result,
        description,
        next_telemetry_event_order(ctx),
    );
    submit_run_cache_critical_telemetry_event(ctx, event).await;
    flush_run_cache_telemetry(ctx).await;
}

async fn submit_run_cache_session_start(ctx: &TaskRunnerCtx) {
    let run_cache_ctx = &ctx.inner.run_cache_ctx;
    if run_cache_ctx
        .telemetry_session_start
        .set(Instant::now())
        .is_err()
    {
        return;
    }

    let Some(config) = run_cache_ctx.run_cache_service_config.as_ref() else {
        return;
    };
    let event = session_start_event(
        config.telemetry_config(ctx.dbt_profile()),
        next_telemetry_event_order(ctx),
    );
    submit_run_cache_telemetry_event(ctx, event).await;
}

async fn submit_run_cache_telemetry_event(ctx: &TaskRunnerCtx, event: ClientTelemetryEvent) {
    let Some(client) = ctx.inner.run_cache_ctx.run_cache_service_client.as_ref() else {
        return;
    };
    let dispatcher = ctx
        .inner
        .run_cache_ctx
        .telemetry_dispatcher
        .get_or_init(|| TelemetryDispatcher::spawn(client.clone()));
    dispatcher.send(event).await;
}

async fn submit_run_cache_critical_telemetry_event(
    ctx: &TaskRunnerCtx,
    event: ClientTelemetryEvent,
) {
    let Some(client) = ctx.inner.run_cache_ctx.run_cache_service_client.as_ref() else {
        return;
    };
    let dispatcher = ctx
        .inner
        .run_cache_ctx
        .telemetry_dispatcher
        .get_or_init(|| TelemetryDispatcher::spawn(client.clone()));
    dispatcher.send_critical(event).await;
}

/// Closes the run's telemetry dispatcher (if one was started) and awaits its
/// worker, giving already-queued events — in particular session-end — a
/// chance to reach the service before the command exits.
async fn flush_run_cache_telemetry(ctx: &TaskRunnerCtx) {
    if let Some(dispatcher) = ctx.inner.run_cache_ctx.telemetry_dispatcher.get() {
        dispatcher.flush().await;
    }
}

fn next_telemetry_event_order(ctx: &TaskRunnerCtx) -> i64 {
    ctx.inner.run_cache_ctx.shared_event_order.next()
}

/// Submits a runnable node to the dbt State service before local execution.
///
/// The returned decision tells the caller either to skip execution with a reused
/// status, or to execute normally with an optional confirmation token to report
/// the final warehouse state after a successful run. All service and request
/// assembly failures are fail-open and return `Execute { after_success: None }`.
pub async fn run_cache_service_before_execution(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    task_result: &TaskResult,
    microbatch_window: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> RunCacheServiceDecision {
    if !ctx.inner.run_cache_ctx.run_cache_service_requested {
        emit_warn_log_message(
            ErrorCode::StateServiceWarn,
            format!(
                "dbt State service hook reached while service mode is disabled for node {}; executing normally",
                node.unique_id()
            ),
        );
        write_state_explain_node(ctx, node, None);
        return RunCacheServiceDecision::execute_without_confirmation();
    }

    let Some(client) = ctx.inner.run_cache_ctx.run_cache_service_client.as_ref() else {
        emit_warn_log_message(
            ErrorCode::StateServiceWarn,
            format!(
                "dbt State service was requested but no validated client is available for node {}; executing normally",
                node.unique_id()
            ),
        );
        write_state_explain_node(ctx, node, None);
        return RunCacheServiceDecision::execute_without_confirmation();
    };
    if client.is_disabled() {
        write_state_explain_node(ctx, node, None);
        return RunCacheServiceDecision::execute_without_confirmation();
    }

    if let Some(disabled_by) = ctx
        .inner
        .run_cache_ctx
        .state_disabled_by
        .get(node.unique_id())
    {
        let unique_id = node.unique_id();
        emit_info_log_message(if disabled_by == unique_id {
            format!(
                "not submitting {unique_id} for a decision because state is explicitly disabled on this node"
            )
        } else {
            format!(
                "not submitting {unique_id} for a decision because {disabled_by} has disabled state for this whole subtree"
            )
        });
        write_state_explain_node(ctx, node, None);
        return RunCacheServiceDecision::execute_and_invalidate_freshness();
    }

    if !should_honor_service_skip(ctx) {
        let result =
            prepare_write_only_execution_record(ctx, node, task_result, microbatch_window).await;
        write_state_explain_node(ctx, node, None);
        return match result {
            Ok(Some(record)) => RunCacheServiceDecision::execute_with_record(record),
            Ok(None) => {
                let unique_id = node.unique_id();
                emit_trace_log_message(|| {
                    format!(
                        "dbt State service record skipped for node {unique_id}; executing normally"
                    )
                });
                RunCacheServiceDecision::execute_and_invalidate_freshness()
            }
            Err(err) => {
                emit_warn_log_message(
                    ErrorCode::StateServiceWarn,
                    format!(
                        "dbt State service record preparation failed for node {}: {err}; executing normally",
                        node.unique_id()
                    ),
                );
                RunCacheServiceDecision::execute_and_invalidate_freshness()
            }
        };
    }

    let result = if let Some(model) = node.as_any().downcast_ref::<DbtModel>() {
        if !is_submittable_model_materialization(&model.materialized()) {
            let unique_id = node.unique_id();
            let materialization = model.materialized().to_string();
            emit_trace_log_message(|| {
                format!(
                    "dbt State service submit skipped for non-submittable model materialization (node {unique_id}, materialization {materialization})"
                )
            });
            write_state_explain_node(ctx, node, None);
            return RunCacheServiceDecision::execute_without_confirmation();
        }
        if model.common().language.as_deref() != Some("sql") {
            record_unsupported_node(node, "non-SQL model");
            write_state_explain_node(ctx, node, None);
            return RunCacheServiceDecision::execute_and_invalidate_freshness();
        }
        submit_model(ctx, model, task_result, client, microbatch_window).await
    } else if let Some(snapshot) = node.as_any().downcast_ref::<DbtSnapshot>() {
        submit_snapshot(ctx, snapshot, task_result, client).await
    } else if let Some(seed) = node.as_any().downcast_ref::<DbtSeed>() {
        submit_seed(ctx, seed, task_result, client).await
    } else if let Some(test) = node.as_any().downcast_ref::<DbtTest>() {
        submit_test(ctx, test, task_result, client).await
    } else {
        record_unsupported_node(node, "unsupported node type");
        write_state_explain_node(ctx, node, None);
        return RunCacheServiceDecision::execute_and_invalidate_freshness();
    };

    match result {
        Ok(Some(RunCacheSubmitResult::Outcome(outcome))) => {
            let decision = record_service_decision(
                node.unique_id(),
                &outcome.response,
                outcome.freshness_tolerance_seconds,
                should_honor_service_skip(ctx),
            );
            // A node that completed a dev clone earlier in this invocation should
            // surface as "Cloned from other environment" when the service decides
            // Skip, matching the dbt-core plugin's `_dev_cloned_nodes` mapping.
            let is_dev_cloned = ctx
                .inner
                .run_cache_ctx
                .run_cache_dev_cloned_nodes
                .contains_sync(node.unique_id());
            let decision = relabel_skip_for_dev_cloned_node(is_dev_cloned, decision);
            let execution_decision_id =
                state_explain_execution_decision_id(Some(&outcome.response), &decision);
            // Surface the service-side execution decision id on the node's
            // run-phase evaluation span so successful executions can be
            // correlated with the dbt State decision that governed them.
            if let Some(id) = execution_decision_id.as_deref() {
                find_and_update_span_attrs(|attrs: &mut NodeEvaluated| {
                    attrs.state_decision_id = Some(id.to_string());
                });
            }
            write_state_explain_node(ctx, node, execution_decision_id);
            decision
        }
        Ok(Some(RunCacheSubmitResult::ExecuteUntracked(record))) => {
            // A speculative `ReadyToExecuteUntracked` verdict: execute now and
            // record the outcome after the fact. Never a Skip, so no dev-cloned
            // relabel applies. The verdict carries no execution decision id, so
            // the node only gets a local fallback explain record.
            write_state_explain_node(ctx, node, None);
            RunCacheServiceDecision::execute_with_record(record)
        }
        Ok(None) => {
            let unique_id = node.unique_id();
            emit_trace_log_message(|| {
                format!("dbt State service submit skipped for node {unique_id}; executing normally")
            });
            write_state_explain_node(ctx, node, None);
            // Reached by bails that cannot produce a sound record — an
            // unresolved microbatch window, incomplete dependency metadata, an
            // unsupported node type. The node still rebuilds its target, so the
            // prefetched epoch must not survive into downstream submissions.
            RunCacheServiceDecision::execute_and_invalidate_freshness()
        }
        Err(_) if client.is_disabled() => {
            write_state_explain_node(ctx, node, None);
            RunCacheServiceDecision::execute_without_confirmation()
        }
        Err(err) => {
            emit_warn_log_message(
                ErrorCode::StateServiceWarn,
                format!(
                    "dbt State service submit failed for node {}: {err}; executing normally",
                    node.unique_id()
                ),
            );
            write_state_explain_node(ctx, node, None);
            // The request failed, so the node rebuilds without tracking; its
            // cached epoch/existence (e.g. from the prefetch, already awaited by
            // the time a submit errors) is now stale. Evict it here so
            // downstream nodes in this run re-query fresh state instead of
            // reusing it — unlike the benign-skip path, which preserves a valid
            // prefetched epoch.
            evict_node_metadata_for_untracked_rebuild(ctx, node);
            RunCacheServiceDecision::execute_without_confirmation()
        }
    }
}

fn write_state_explain_node(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    execution_decision_id: Option<String>,
) {
    let Some(path) = ctx.inner.run_cache_ctx.state_explain_log_path.as_ref() else {
        return;
    };
    let record = StateExplainLogRecord::Node(StateExplainNode {
        node_unique_id: node.unique_id().to_string(),
        node_name: node.name().to_string(),
        node_info: state_explain_node_info(ctx, node),
        execution_decision_id,
        execution_id: None,
    });
    if let Err(err) = append_state_explain_log_record(path, &record) {
        emit_warn_log_message(
            ErrorCode::StateServiceWarn,
            format!("Failed to write dbt State explain node record: {err}"),
        );
    }
}

fn write_state_explain_execution_confirmed(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    execution_id: String,
) {
    let Some(path) = ctx.inner.run_cache_ctx.state_explain_log_path.as_ref() else {
        return;
    };
    let record = StateExplainLogRecord::ExecutionConfirmed(StateExplainExecutionConfirmed {
        node_unique_id: node.unique_id().to_string(),
        execution_id,
    });
    if let Err(err) = append_state_explain_log_record(path, &record) {
        emit_warn_log_message(
            ErrorCode::StateServiceWarn,
            format!("Failed to write dbt State explain execution record: {err}"),
        );
    }
}

fn state_explain_execution_decision_id(
    response: Option<&SubmitSqlResponse>,
    decision: &RunCacheServiceDecision,
) -> Option<String> {
    let response = response?;
    match decision {
        RunCacheServiceDecision::Execute {
            after_success: RunCacheAfterSuccess::Confirm(_),
            ..
        }
        | RunCacheServiceDecision::Clone { .. }
        | RunCacheServiceDecision::Skip { .. } => execution_decision_id_from_response(response),
        RunCacheServiceDecision::Execute { .. } | RunCacheServiceDecision::Disabled => None,
    }
}

fn state_explain_node_info(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
) -> StateExplainNodeInfo {
    let mut node_info =
        state_explain_node_info_for_parts(node.node_adapter(), ctx.inner.arg.full_refresh, node);
    node_info.dev_clone = ctx
        .inner
        .run_cache_ctx
        .run_cache_dev_cloned_nodes
        .read_sync(node.unique_id(), |_, dev_clone| dev_clone.clone());
    node_info.deferrals = state_explain_deferrals(ctx, node);
    node_info
}

fn state_explain_deferrals(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
) -> HashMap<String, String> {
    let Some(defer_nodes) = ctx.defer_nodes() else {
        return HashMap::new();
    };

    node.base()
        .depends_on
        .nodes
        .iter()
        .filter_map(|dependency_id| {
            let deferred_node = defer_nodes.get_node(dependency_id)?;
            let deferred_fqn =
                create_relation_from_node(deferred_node.node_adapter(), deferred_node, None)
                    .ok()?
                    .semantic_fqn();
            if !ctx
                .inner
                .run_cache_ctx
                .run_cache_deferred_fqns
                .contains(&deferred_fqn)
            {
                return None;
            }

            let local_node = ctx.nodes().get_node(dependency_id)?;
            let local_fqn = create_relation_from_node(ctx.default_adapter_type(), local_node, None)
                .ok()?
                .semantic_fqn();
            Some((local_fqn, deferred_fqn))
        })
        .collect()
}

fn state_explain_node_info_for_parts(
    adapter_type: AdapterType,
    full_refresh: bool,
    node: &dyn InternalDbtNodeAttributes,
) -> StateExplainNodeInfo {
    let materialized = node.base().materialized.clone();
    // No-op materializations are inlined into their consumers, so they never get
    // a warehouse relation. Reporting one would name a table that cannot exist.
    let is_ephemeral = is_no_op_model_materialization(materialized.clone());
    let fqn = if is_ephemeral {
        String::new()
    } else {
        create_relation_from_node(adapter_type, node, None)
            .map(|relation| relation.semantic_fqn())
            .unwrap_or_default()
    };
    let is_full_refresh = if let Some(model) = node.as_any().downcast_ref::<DbtModel>() {
        effective_full_refresh(full_refresh, model.deprecated_config.full_refresh)
    } else if let Some(snapshot) = node.as_any().downcast_ref::<DbtSnapshot>() {
        effective_full_refresh(full_refresh, snapshot.deprecated_config.full_refresh)
    } else {
        false
    };

    StateExplainNodeInfo {
        fqn,
        node_resource_type: node.resource_type().as_static_ref().to_string(),
        is_view: materialization::is_view(&materialized.to_string()),
        // `is_table` is exclusion-based, so it would otherwise report `inline`
        // — which has no warehouse relation at all — as a table.
        is_table: !is_ephemeral && materialization::is_table(&materialized.to_string()),
        is_ephemeral,
        is_incremental_or_snapshot: matches!(
            materialized,
            DbtMaterialization::Incremental | DbtMaterialization::Snapshot
        ),
        is_full_refresh,
        dev_clone: None,
        deferrals: HashMap::new(),
    }
}

/// Confirms a successful local execution back to the dbt State service.
///
/// Confirmation is best-effort: if no confirmation token was returned by the
/// pre-execution submit, final metadata is unavailable, or the service RPC
/// fails, the dbt command remains successful and the failure is only logged.
pub async fn confirm_run_cache_service_execution(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    confirmation: Option<RunCacheExecutionConfirmation>,
    execution_runtime_ms: Option<i64>,
) {
    // Without a confirmation token there is nothing to report, so avoid the
    // final metadata refresh.
    let Some(confirmation) = confirmation else {
        return;
    };

    let is_test = node.unique_id().starts_with("test.");
    // Data tests submit with `target_table=None`. The service's DB CHECK
    // `execution_last_modified_epoch_target_table_check` requires
    // `last_modified_epoch=NULL` whenever `target_table=NULL`, so never send
    // the audit relation's epoch on confirm — including when it does exist
    // (the `store_failures_as=table/view` case). Skipping the warehouse
    // lookup also avoids unnecessary work for `store_failures_as=None`
    // where there is no audit relation to query.
    let final_last_modified_epoch = if is_test {
        None
    } else {
        match final_last_modified_epoch_for_node(ctx, node).await {
            Ok(epoch) => epoch,
            Err(err) => {
                emit_warn_log_message(
                    ErrorCode::StateServiceWarn,
                    format!(
                        "dbt State service final metadata lookup failed for node {}: {err}; command remains successful",
                        node.unique_id()
                    ),
                );
                return;
            }
        }
    };

    // Replay must consume the recorded final freshness event and clear the
    // cached pre-build value, but it must not contact the live dbt State service.
    if dbt_adapter::time_machine::is_replaying() {
        return;
    }

    let Some(client) = ctx.inner.run_cache_ctx.run_cache_service_client.as_ref() else {
        emit_warn_log_message(
            ErrorCode::StateServiceWarn,
            format!(
                "dbt State service confirmation skipped because no validated client is available (node {}, request_id {})",
                node.unique_id(),
                confirmation.request_id
            ),
        );
        return;
    };
    let request = match confirmation
        .into_confirm_execution_request(node, final_last_modified_epoch, execution_runtime_ms)
        .await
    {
        Ok(Some(request)) => request,
        Ok(None) => return,
        Err(err) => {
            emit_warn_log_message(
                ErrorCode::StateServiceWarn,
                format!(
                    "dbt State service confirmation metadata lookup failed for node {}: {err}; command remains successful",
                    node.unique_id()
                ),
            );
            return;
        }
    };

    let request_id = request.request_id.clone();
    match client.confirm_execution(request).await {
        Err(err) => {
            let unique_id = node.unique_id();
            match err {
                RunCacheServiceError::Disabled => {}
                err if err.is_transient_transport_rpc() => {
                    emit_trace_log_message(|| {
                        format!(
                            "dbt State service confirmation transport failed for node {unique_id} (request_id {request_id}): {err}; command remains successful"
                        )
                    });
                }
                err => {
                    emit_warn_log_message(
                        ErrorCode::StateServiceWarn,
                        format!(
                            "dbt State service confirmation failed for node {unique_id} (request_id {request_id}): {err}; command remains successful"
                        ),
                    );
                }
            }
        }
        Ok(response) => {
            let unique_id = node.unique_id();
            if response.success {
                emit_trace_log_message(|| {
                    format!(
                        "dbt State service execution confirmed for node {unique_id} (request_id {request_id})"
                    )
                });
                // The response request_id is the execution id, which differs from request_id for clones.
                run_cache_on_run_end::track_confirmed_execution(ctx, node, &response.execution_id);
                write_state_explain_execution_confirmed(ctx, node, response.execution_id);
            } else {
                emit_trace_log_message(|| {
                    format!(
                        "dbt State service execution confirmation failed for node {unique_id} (request_id {request_id})"
                    )
                });
            }
        }
    }
}

/// Records a successful local execution directly through the dbt State service.
///
/// Recording is best-effort and only used by write-only mode, where dbt State
/// lookup must be bypassed entirely. Missing final metadata or RPC failures are
/// logged and do not change dbt command success.
pub async fn record_run_cache_service_execution(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    record: Option<RunCachePendingExecutionRecord>,
    execution_runtime_ms: Option<i64>,
) {
    let Some(record) = record else {
        return;
    };

    let Some(client) = ctx.inner.run_cache_ctx.run_cache_service_client.as_ref() else {
        emit_warn_log_message(
            ErrorCode::StateServiceWarn,
            format!(
                "dbt State service record skipped for node {} because no validated client is available",
                node.unique_id()
            ),
        );
        return;
    };
    let request = match record
        .into_record_executions_request(ctx, node, execution_runtime_ms)
        .await
    {
        Ok(Some(request)) => request,
        Ok(None) => return,
        Err(err) => {
            emit_warn_log_message(
                ErrorCode::StateServiceWarn,
                format!(
                    "dbt State service record metadata lookup failed for node {}: {err}; command remains successful",
                    node.unique_id()
                ),
            );
            return;
        }
    };

    match client.record_executions(request).await {
        Err(err) => {
            let unique_id = node.unique_id();
            match err {
                RunCacheServiceError::Disabled => {}
                err if err.is_transient_transport_rpc() => {
                    emit_trace_log_message(|| {
                        format!(
                            "dbt State service record transport failed for node {unique_id}: {err}; command remains successful"
                        )
                    });
                }
                err => {
                    emit_warn_log_message(
                        ErrorCode::StateServiceWarn,
                        format!(
                            "dbt State service record failed for node {unique_id}: {err}; command remains successful"
                        ),
                    );
                }
            }
        }
        Ok(response) => {
            let unique_id = node.unique_id();
            emit_trace_log_message(|| {
                format!("dbt State service execution recorded for node {unique_id}")
            });
            run_cache_on_run_end::track_recorded_execution(ctx, node, &response);
        }
    }
}

pub async fn execute_run_cache_service_clone(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    clone: &RunCacheCloneDecision,
    hook_executor: Option<RunCacheReuseHookExecutor>,
    pre_hooks_configured: bool,
    grants_order: RunCacheCloneGrantsOrder,
) -> FsResult<NodeStatus, RunCacheCloneError> {
    execute_clone_with_grants(
        ctx,
        node,
        clone,
        hook_executor,
        pre_hooks_configured,
        grants_order,
        CloneGrants::for_node,
    )
    .await
}

/// [`execute_run_cache_service_clone`] with the node's grants built by `clone_grants_for`.
async fn execute_clone_with_grants(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    clone: &RunCacheCloneDecision,
    hook_executor: Option<RunCacheReuseHookExecutor>,
    pre_hooks_configured: bool,
    grants_order: RunCacheCloneGrantsOrder,
    clone_grants_for: impl FnOnce(
        &TaskRunnerCtx,
        &dyn InternalDbtNodeAttributes,
    ) -> FsResult<Option<CloneGrants>>,
) -> FsResult<NodeStatus, RunCacheCloneError> {
    verify_clone_source_freshness(ctx, node, clone)
        .await
        .map_err(RunCacheCloneError::Recoverable)?;
    if clone.clone_sqls.is_empty() {
        return Err(RunCacheCloneError::Recoverable(fs_err!(
            ErrorCode::Generic,
            "dbt State service clone response did not include clone SQL"
        )));
    }

    let target_relation = create_relation_from_node(node.node_adapter(), node, None)
        .map_err(RunCacheCloneError::Fatal)?;
    let target_relation: Arc<dyn BaseRelation> = target_relation.into();

    let mut clone_sqls = clone.clone_sqls.clone();
    let target_is_view = target_relation_is_view(ctx, &target_relation).await;
    if let Some(drop_sql) = drop_stale_view_sql(
        node.materialized(),
        target_is_view,
        &target_relation.semantic_fqn(),
    ) {
        clone_sqls.insert(0, drop_sql);
    }
    let node_unique_id = node.unique_id().to_string();
    let node_adapter_type = node.node_adapter();
    let ctx_inner = ctx.clone();
    let target_relation: Arc<dyn BaseRelation> =
        relation_from_rendered_name(node, &clone.clone_target)
            .map_err(RunCacheCloneError::Fatal)?;
    let drop_target_relation = target_relation.clone();
    let clone_grants = clone_grants_for(ctx, node).map_err(RunCacheCloneError::Recoverable)?;
    let clone_result = run_blocking_task_operation(move || {
        if let Some(hook_executor) = &hook_executor {
            hook_executor(&ctx_inner, RunCacheReuseHookPhase::Pre)
                .map_err(RunCacheCloneError::Fatal)?;
        }

        // Once pre-hooks have run, falling back to normal execution would run
        // them twice, so a failure after this point is fatal.
        let clone_error = |err| {
            if pre_hooks_configured {
                RunCacheCloneError::Fatal(err)
            } else {
                RunCacheCloneError::Recoverable(err)
            }
        };

        // Drop any relation currently occupying the clone target before
        // running the clone SQL. `create ... clone` fails when the target
        // already exists as a different relation type (for example a table
        // cloned over a view)
        let existing_relation = drop_clone_target_before_clone(&ctx_inner, drop_target_relation);

        execute_clone_sqls_blocking(&ctx_inner, node_adapter_type, &node_unique_id, &clone_sqls)
            .map_err(clone_error)?;

        // From here on the target holds the clone. Falling back to normal
        // execution would rerun the materialization on top of it (an append
        // incremental would insert its rows again), so every failure is fatal.
        let run_post_hooks = |phase| match &hook_executor {
            Some(hook_executor) => hook_executor(&ctx_inner, phase)
                .map(|_| ())
                .map_err(RunCacheCloneError::Fatal),
            None => Ok(()),
        };
        let Some(clone_grants) = clone_grants else {
            return run_post_hooks(RunCacheReuseHookPhase::Post);
        };
        // The clone skipped the materialization, which is where dbt applies
        // grants. Apply them where the node's materialization would.
        let apply_grants = |commit| {
            clone_grants
                .apply(&ctx_inner.env, existing_relation, commit)
                .map_err(RunCacheCloneError::Fatal)
        };
        match grants_order {
            RunCacheCloneGrantsOrder::BeforePostHooks => {
                // The post-hook phase commits when the materialization does.
                apply_grants(hook_executor.is_none())?;
                run_post_hooks(RunCacheReuseHookPhase::Post)
            }
            RunCacheCloneGrantsOrder::AfterPostHooks => {
                run_post_hooks(RunCacheReuseHookPhase::Post)?;
                apply_grants(true)
            }
            RunCacheCloneGrantsOrder::BetweenPostHookTransactions => {
                run_post_hooks(RunCacheReuseHookPhase::PostInsideTransaction)?;
                apply_grants(true)?;
                run_post_hooks(RunCacheReuseHookPhase::PostOutsideTransaction)
            }
        }
    })
    .await
    .map_err(RunCacheCloneError::Recoverable)?;
    clone_result?;

    ctx.inner
        .run_cache_ctx
        .run_cache_metadata
        .invalidate_relation_metadata(&target_relation.semantic_fqn());
    cache_cloned_relation(ctx, node).map_err(RunCacheCloneError::Fatal)?;
    Ok(clone.success_status())
}

/// Clone DDL can't replace a relation of a different object kind, so a stale VIEW left at
/// the target by a prior materialization must be dropped first.
fn drop_stale_view_sql(
    materialized: DbtMaterialization,
    target_is_view: bool,
    target_relation: &str,
) -> Option<String> {
    (target_is_view && materialized != DbtMaterialization::View)
        .then(|| format!("drop view if exists {target_relation}"))
}

/// Whether `target_relation` exists as a view, so the caller knows to drop it before
/// cloning something else over it. Fails open to `false` on lookup errors; hydrates the
/// relation cache so repeat dev-clones into the same schema only hit the warehouse once.
async fn target_relation_is_view(
    ctx: &TaskRunnerCtx,
    target_relation: &Arc<dyn BaseRelation>,
) -> bool {
    let Some(adapter) = ctx.env.get_adapter() else {
        return false;
    };
    let _ = hydrate_relation_cache_if_not_already_cached(
        std::slice::from_ref(target_relation),
        &adapter,
        "checking dev-clone target for a stale view",
    )
    .await;
    adapter
        .engine()
        .relation_cache()
        .get_relation(target_relation.as_ref())
        .and_then(|entry| entry.relation().relation_type())
        == Some(RelationType::View)
}

pub enum RunCacheCloneError {
    Recoverable(Box<FsError>),
    Fatal(Box<FsError>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunCacheReuseHookPhase {
    Pre,
    Post,
    /// The post-hooks that run inside the transaction, without the commit
    /// that follows them.
    PostInsideTransaction,
    /// The post-hooks that run after the commit, without the commit itself.
    PostOutsideTransaction,
}

/// Where a node's materialization applies grants relative to its post-hooks.
///
/// A clone runs both outside the materialization, so it has to reproduce the
/// order: a post-hook can replace the target and drop the grants, or grant and
/// revoke privileges that `apply_grants` would then change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunCacheCloneGrantsOrder {
    /// Grants, then post-hooks, as in the dbt-adapters `incremental`, `seed`
    /// and `snapshot` materializations.
    BeforePostHooks,
    /// Post-hooks, then grants, as in the Snowflake and BigQuery `table` and
    /// `incremental` materializations.
    AfterPostHooks,
    /// Post-hooks inside the transaction, grants, the commit, then post-hooks
    /// outside the transaction, as in the dbt-adapters `table` materialization.
    BetweenPostHookTransactions,
}

pub type RunCacheReuseHookExecutor =
    Arc<dyn Fn(&TaskRunnerCtx, RunCacheReuseHookPhase) -> FsResult<Vec<String>> + Send + Sync>;

impl RunCacheCloneError {
    pub fn into_error(self) -> Box<FsError> {
        match self {
            Self::Recoverable(err) | Self::Fatal(err) => err,
        }
    }
}

impl std::fmt::Display for RunCacheCloneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Recoverable(err) | Self::Fatal(err) => err.fmt(f),
        }
    }
}

struct RunCacheSubmitOutcome {
    response: SubmitSqlResponse,
    /// Freshness tolerance window (seconds) that Fusion sent with the request.
    /// Used to format the "within lag tolerance of …" message when the
    /// service admits a candidate despite a stale upstream. Echoing the local
    /// value avoids a proto round-trip — the service already evaluates against
    /// the same number.
    freshness_tolerance_seconds: i64,
}

/// Outcome of a per-node submit helper.
///
/// Most submits produce a service `response` fed to `record_service_decision`.
/// The speculative `ReadyToExecuteUntracked` verdict has no counterpart there:
/// the node executes now and its outcome is recorded after the fact, so the
/// helper hands back the pending record directly. It is never a Skip/Clone, so
/// it bypasses both the decision translation and the dev-cloned relabel.
enum RunCacheSubmitResult {
    // Boxed: `RunCacheSubmitOutcome` carries a full `SubmitSqlResponse`, far
    // larger than the `ExecuteUntracked` variant, so box it to keep the enum small.
    Outcome(Box<RunCacheSubmitOutcome>),
    ExecuteUntracked(RunCachePendingExecutionRecord),
}

impl RunCacheSubmitResult {
    fn outcome(response: SubmitSqlResponse, freshness_tolerance_seconds: i64) -> Self {
        Self::Outcome(Box::new(RunCacheSubmitOutcome {
            response,
            freshness_tolerance_seconds,
        }))
    }
}

impl RunCacheExecutionConfirmation {
    async fn into_confirm_execution_request(
        self,
        node: &dyn InternalDbtNodeAttributes,
        last_modified_epoch: Option<i64>,
        execution_runtime_ms: Option<i64>,
    ) -> FsResult<Option<ConfirmExecutionRequest>> {
        // Data tests submit with `target_table=None` and the caller always
        // passes `last_modified_epoch=None` for them (the service's DB CHECK
        // `execution_last_modified_epoch_target_table_check` requires
        // `last_modified_epoch=NULL` whenever `target_table=NULL`), so let
        // test confirms through with `None` rather than skipping them — the
        // service still needs to record the execution to serve future Skips.
        let is_test = node.unique_id().starts_with("test.");
        if last_modified_epoch.is_none() && !is_test {
            let unique_id = node.unique_id();
            let request_id = self.request_id.clone();
            emit_trace_log_message(|| {
                format!(
                    "dbt State service confirmation skipped because final last-modified metadata is unavailable (node {unique_id}, request_id {request_id})"
                )
            });
            return Ok(None);
        }

        Ok(Some(ConfirmExecutionRequest {
            request_id: self.request_id,
            last_modified_epoch,
            failed_to_clone: self.failed_to_clone,
            table_type: table_type_for_node(node).await?,
            execution_results: self.execution_results,
            execution_runtime_ms: self.execution_runtime_ms.or(execution_runtime_ms),
            labels: node_identity(node).labels(),
        }))
    }
}

impl RunCachePendingExecutionRecord {
    fn sql(request: SubmitEnrichedSqlRequest) -> Self {
        Self {
            input: RunCachePendingExecutionInput::Sql(Box::new(request)),
            speculative: false,
        }
    }

    fn sql_speculative(request: SubmitEnrichedSqlRequest) -> Self {
        Self {
            input: RunCachePendingExecutionInput::Sql(Box::new(request)),
            speculative: true,
        }
    }

    fn values(request: SubmitValuesRequest) -> Self {
        Self {
            input: RunCachePendingExecutionInput::Values(Box::new(request)),
            speculative: false,
        }
    }

    async fn into_record_executions_request(
        self,
        ctx: &TaskRunnerCtx,
        node: &dyn InternalDbtNodeAttributes,
        execution_runtime_ms: Option<i64>,
    ) -> FsResult<Option<RecordExecutionsRequest>> {
        let speculative = self.speculative;

        // A speculative record was built from a partial dependency snapshot
        // while the prefetch was still in flight. Finalize the dependency epochs
        // against the now-warm cache before recording, so the persisted record
        // reflects the real upstream state rather than the speculative one.
        let input = match self.input {
            RunCachePendingExecutionInput::Sql(request) if speculative => {
                RunCachePendingExecutionInput::Sql(Box::new(
                    finalize_speculative_sql_request(ctx, node, *request).await,
                ))
            }
            other => other,
        };

        let last_modified_epoch = final_last_modified_epoch_for_node(ctx, node).await?;
        let Some(last_modified_epoch) = last_modified_epoch else {
            let unique_id = node.unique_id();
            emit_trace_log_message(|| {
                format!(
                    "dbt State service record skipped for node {unique_id} because final last-modified metadata is unavailable"
                )
            });
            return Ok(None);
        };

        let outcome = ExecutionOutcomeInput {
            last_modified_epoch: Some(last_modified_epoch),
            table_type: table_type_for_node(node).await?,
            execution_runtime_ms,
        };
        let record = match input {
            RunCachePendingExecutionInput::Sql(request) => {
                sql_execution_record_from_submit_request(*request, outcome, speculative)
            }
            RunCachePendingExecutionInput::Values(request) => {
                values_execution_record_from_submit_request(*request, outcome)
            }
        };

        Ok(Some(RecordExecutionsRequest {
            records: vec![record],
        }))
    }
}

/// Finalize the dependency last-modified epochs on a speculative SQL request.
///
/// A speculative request is built from cache reads only while the global
/// prefetch is still running, so some dependency epochs may be unset. Before the
/// outcome is recorded, this refreshes those epochs to their real values so the
/// persisted record reflects the true upstream state rather than the partial
/// speculative snapshot:
/// 1. await the global prefetch so the cache is fully warm;
/// 2. reconstruct a relation for each recorded table name and re-fetch any
///    epochs still missing from the cache, using the source-freshness
///    overrides so sources keep their custom freshness strategy;
/// 3. re-read the cache per table name, using the resolved entry whenever the
///    relation is present — including an explicit resolved-unknown, which clears
///    the epoch to unset — and falling back to the existing speculative epoch
///    only on a genuine cache miss.
///
/// Table names are canonical `semantic_fqn` strings, the same key the metadata
/// cache and the miss-refresh planner use.
async fn finalize_speculative_sql_request(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    mut request: SubmitEnrichedSqlRequest,
) -> SubmitEnrichedSqlRequest {
    await_prefetch(ctx).await;
    if request.tables.is_empty() {
        return request;
    }

    // Reconstruct a relation per recorded table name so the miss-refresh can
    // issue real warehouse lookups for anything the global prefetch didn't
    // resolve (e.g. parser-discovered raw references outside the DAG).
    let mut relations: BTreeMap<String, Arc<dyn BaseRelation>> = BTreeMap::new();
    for table in &request.tables {
        if let Ok(relation) = relation_from_rendered_name(node, &table.name) {
            relations.insert(table.name.clone(), relation);
        }
    }

    match source_freshness_overrides_for(ctx, relations.keys()) {
        Ok(overrides) => prefetch_last_modified_epochs(ctx, &relations, &overrides).await,
        // Not expected: the speculative build rendered the same overrides.
        // Skip the refresh, which would otherwise cache the default epoch of a
        // source that has an override.
        Err(err) => emit_trace_log_message(|| {
            format!(
                "dbt State could not render source freshness overrides for node {}: {err}; skipping the freshness refresh",
                node.unique_id()
            )
        }),
    }

    for table in &mut request.tables {
        // `last_modified_epoch` is `Some(resolved)` when the cache has an entry
        // for the relation (`resolved` may be `None` — a resolved-unknown that
        // must clear the speculative epoch to unset) and `None` on a genuine
        // miss. Only a genuine miss keeps the best-effort speculative value.
        if let Some(resolved) = ctx
            .inner
            .run_cache_ctx
            .run_cache_metadata
            .last_modified_epoch(&table.name)
        {
            table.last_modified_epoch = resolved;
        }
    }
    request
}

/// A source's freshness override (`loaded_at_query` / `loaded_at_field`) and
/// the source relation its query is rendered against.
pub struct SourceFreshnessOverride {
    relation: Arc<dyn BaseRelation>,
    kind: FreshnessOverride,
}

/// Freshness overrides of every source in the project, keyed by the source
/// relation's `semantic_fqn`: the key the metadata cache, the view traversal
/// and `freshness_with_overrides` use. Covers every source, not only the
/// direct sources of one node, so an override still applies when its source is
/// only reached through views. Built once per run.
fn source_freshness_overrides(ctx: &TaskRunnerCtx) -> &BTreeMap<String, SourceFreshnessOverride> {
    ctx.inner
        .run_cache_ctx
        .source_freshness_overrides
        .get_or_init(|| {
            ctx.nodes()
                .sources
                .values()
                .filter_map(|source| {
                    let kind = source_freshness_override(source)?;
                    let (fqn, relation) = relation_for_node(source.as_ref()).ok()?;
                    Some((fqn, SourceFreshnessOverride { relation, kind }))
                })
                .collect()
        })
}

/// The freshness overrides of the given relations, for those that are a source
/// with one. A `loaded_at_query` is rendered against its source relation.
fn source_freshness_overrides_for<'a>(
    ctx: &TaskRunnerCtx,
    fqns: impl IntoIterator<Item = &'a String>,
) -> FsResult<BTreeMap<String, FreshnessOverride>> {
    let overrides = source_freshness_overrides(ctx);
    fqns.into_iter()
        .filter_map(|fqn| overrides.get(fqn).map(|ovr| (fqn, ovr)))
        .map(|(fqn, ovr)| {
            let kind = render_freshness_override(
                ovr.kind.clone(),
                &ovr.relation,
                ctx.env.as_ref(),
                &ctx.inner.base_context,
            )?;
            Ok((fqn.clone(), kind))
        })
        .collect()
}

/// The source-freshness override a source declares via `loaded_at_query` /
/// `loaded_at_field`, if any. Query takes precedence over field (matching the
/// dbt-core plugin); empty strings from the deserializer are treated as unset.
/// `freshness.filter` is only meaningful for `Field` — `loaded_at_query` is
/// the user's own full SQL, same as `dbt-core`.
fn source_freshness_override(source: &DbtSource) -> Option<FreshnessOverride> {
    let trimmed_nonempty = |s: &str| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    };
    source
        .__source_attr__
        .loaded_at_query
        .as_deref()
        .and_then(trimmed_nonempty)
        .map(FreshnessOverride::Query)
        .or_else(|| {
            source
                .__source_attr__
                .loaded_at_field
                .as_deref()
                .and_then(trimmed_nonempty)
                .map(|field| FreshnessOverride::Field {
                    field,
                    filter: source.get_freshness_filter().and_then(trimmed_nonempty),
                })
        })
}

/// Guard against cloning from a source that was modified out-of-band since the
/// service issued its Clone decision.
///
/// Mirrors the plugin's check (run_cache.py lines 776-792): abort if the
/// source's current epoch is **greater than** the required epoch, meaning an
/// external write happened after the service recorded the state. Equality and
/// less-than are both fine — equal means nothing changed; less-than covers the
/// case where the confirmed epoch was a heuristic that landed slightly above the
/// true `LAST_ALTERED` value.
///
/// Skipped when `ignore_external_modifications` resolves to true for the node
/// (the default): out-of-band changes to the clone source are then accepted and
/// the clone goes ahead.
async fn verify_clone_source_freshness(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    clone: &RunCacheCloneDecision,
) -> FsResult<()> {
    let Some(required_epoch) = clone.required_source_epoch else {
        return Ok(());
    };
    let service_ignores_external_modifications = ctx
        .inner
        .run_cache_ctx
        .run_cache_service_config
        .as_ref()
        .is_none_or(|config| config.ignore_external_modifications);
    if resolve_ignore_external_modifications(node, service_ignores_external_modifications) {
        return Ok(());
    }
    if clone.clone_source.is_empty() {
        return Err(fs_err!(
            ErrorCode::Generic,
            "dbt State service clone response requires source freshness verification but clone_source is empty"
        ));
    }

    let source_relation = relation_from_rendered_name(node, &clone.clone_source)?;
    ctx.inner
        .run_cache_ctx
        .run_cache_metadata
        .remove_last_modified_epoch(&clone.clone_source);
    let actual_epoch =
        refresh_last_modified_epoch_for_relation(ctx, &clone.clone_source, source_relation).await?;
    match actual_epoch {
        Some(actual_epoch) if actual_epoch <= required_epoch => Ok(()),
        Some(actual_epoch) => Err(fs_err!(
            ErrorCode::Generic,
            "dbt State service clone source was modified since the cache decision for {}: \
             required epoch <= {}, found {}; falling back to execution",
            clone.clone_source,
            required_epoch,
            actual_epoch
        )),
        None => Err(fs_err!(
            ErrorCode::Generic,
            "dbt State service clone source freshness unavailable for {}",
            clone.clone_source
        )),
    }
}

/// Whether the clone source no longer exists (e.g. dropped outside dbt while the
/// state DB still lists it as latest). Any lookup failure counts as "not missing".
pub async fn clone_source_is_missing(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    clone: &RunCacheCloneDecision,
) -> bool {
    if clone.clone_source.is_empty() {
        return false;
    }
    let Ok(source_relation) = relation_from_rendered_name(node, &clone.clone_source) else {
        return false;
    };
    ctx.inner
        .run_cache_ctx
        .run_cache_metadata
        .remove_last_modified_epoch(&clone.clone_source);
    matches!(
        refresh_last_modified_epoch_for_relation(ctx, &clone.clone_source, source_relation).await,
        Ok(None)
    )
}

fn relation_from_rendered_name(
    node: &dyn InternalDbtNodeAttributes,
    rendered_name: &str,
) -> FsResult<Arc<dyn BaseRelation>> {
    let Some(dialect) = dialect_of(node.node_adapter()) else {
        return Err(fs_err!(
            ErrorCode::Generic,
            "dbt State service clone source parsing is unsupported for adapter {:?}",
            node.node_adapter()
        ));
    };
    let fqn = FullyQualifiedName::parse(rendered_name, dialect).map_err(|err| {
        fs_err!(
            ErrorCode::Generic,
            "Failed to parse dbt State clone relation {}: {}",
            rendered_name,
            err
        )
    })?;
    Ok(create_relation(
        node.node_adapter(),
        fqn.catalog().to_value(),
        fqn.schema().to_value(),
        Some(fqn.table().to_value()),
        None,
        node.quoting(),
    )?
    .into())
}

/// Drop any relation currently occupying the clone target before the clone SQL
/// runs. Mirrors the dbt State Python client (query-cache PR #1092): a
/// `create ... clone` fails when the target already exists as a different
/// relation type (for example a table cloned over a view). Reads the existing
/// relation (with its true type) from the adapter's relation cache — the same
/// source dbt's `adapter.get_relation` consults — and drops it via the adapter,
/// which also evicts the cascade cache entry.
///
/// Best-effort: if the target is absent, untyped, or the drop fails, this logs
/// and returns so the clone still runs and the existing recoverable/fatal
/// handling applies unchanged.
///
/// Returns the relation that occupied the target before the clone, whether or
/// not it was dropped, so grants can be applied as if the target were replaced.
fn drop_clone_target_before_clone(
    ctx: &TaskRunnerCtx,
    target_relation: Arc<dyn BaseRelation>,
) -> Option<Arc<dyn BaseRelation>> {
    let Ok(adapter) = ctx.adapter_store().get(target_relation.adapter_type()) else {
        return None;
    };

    let jinja_state = ctx.env.new_state_with_context(ctx.base_context_overlay());

    let (Some(database), Some(schema), Some(identifier)) = (
        target_relation.database(),
        target_relation.schema(),
        target_relation.identifier(),
    ) else {
        return None;
    };

    let maybe_existing = match adapter.get_relation(
        &jinja_state,
        database,
        schema,
        identifier,
        false,
    ) {
        Ok(value) => value.downcast_object::<RelationObject>().map(|r| r.inner()),
        Err(err) => {
            emit_warn_log_message(
                ErrorCode::StateServiceWarn,
                format!(
                    "dbt State clone could not inspect the existing relation at target {} before cloning: {err}; attempting the clone anyway",
                    target_relation.semantic_fqn()
                ),
            );
            return None;
        }
    };

    let existing = maybe_existing?;

    if matches!(existing.relation_type(), Some(rt) if rt == RelationType::Table) {
        // if the existing relation is already a table; dont drop it
        // the server clone_sql's already are the equivalent of `CREATE OR REPLACE TABLE.. CLONE..`
        // so we can avoid the overhead of an extra drop call
        return Some(existing);
    }

    let args = [RelationObject::new(Arc::clone(&existing)).into_value()];
    if let Err(err) = adapter.drop_relation(&jinja_state, &args) {
        let target = target_relation.semantic_fqn();
        emit_warn_log_message(
            ErrorCode::StateServiceWarn,
            format!(
                "dbt State clone could not drop the existing relation at target {target} before cloning: {err}; attempting the clone anyway"
            ),
        );
    }
    Some(existing)
}

/// Grants to apply to a clone target, with the node's run context to apply them in.
///
/// dbt applies grants inside each materialization by calling the `should_revoke`
/// and `apply_grants` macros. A clone skips the materialization, so without this
/// the cloned object keeps none of the grants configured for the node. Calling
/// the macros from the node's run context keeps adapter dispatch and project
/// overrides of those macros in effect.
struct CloneGrants {
    unique_id: String,
    context: minijinja::value::OverlayMap,
    _result_store: ResultStore,
}

/// The target counts as replaced (`full_refresh_mode=True`), as in the `table`
/// materialization.
const APPLY_GRANTS_AFTER_CLONE_EXPR: &str = "apply_grants(this.incorporate(type='table'), \
     config.get('grants'), \
     should_revoke=should_revoke(existing_relation, full_refresh_mode=True))";

impl CloneGrants {
    /// Returns `None` when the node configures no grants.
    fn for_node(
        ctx: &TaskRunnerCtx,
        node: &dyn InternalDbtNodeAttributes,
    ) -> FsResult<Option<Self>> {
        let any = node.as_any();
        if let Some(model) = any.downcast_ref::<DbtModel>() {
            Self::from_config(
                ctx,
                node,
                &model.deprecated_config,
                &model.deprecated_config.grants,
            )
        } else if let Some(snapshot) = any.downcast_ref::<DbtSnapshot>() {
            Self::from_config(
                ctx,
                node,
                &snapshot.deprecated_config,
                &snapshot.deprecated_config.grants,
            )
        } else if let Some(seed) = any.downcast_ref::<DbtSeed>() {
            Self::from_config(
                ctx,
                node,
                &seed.deprecated_config,
                &seed.deprecated_config.grants,
            )
        } else {
            Ok(None)
        }
    }

    fn from_config<S: serde::Serialize>(
        ctx: &TaskRunnerCtx,
        node: &dyn InternalDbtNodeAttributes,
        deprecated_config: &S,
        grants: &OmissibleGrantConfig,
    ) -> FsResult<Option<Self>> {
        if grants.0.as_ref().is_none_or(|grants| grants.0.is_empty()) {
            return Ok(None);
        }
        let base_context = ctx.run_base_context(node)?;
        let (context, result_store) = build_run_node_context(
            node,
            deprecated_config,
            ctx.adapter_type_for(node),
            None,
            &base_context,
            &ctx.inner.arg.io,
            ExecutionPhase::Run,
            None,
            ctx.runtime_config().dependencies.keys().cloned().collect(),
        );
        Ok(Some(Self {
            unique_id: node.unique_id().to_string(),
            context,
            _result_store: result_store,
        }))
    }

    /// Applies the grants to the freshly cloned target, then commits when
    /// `commit` is set. `existing_relation` is the relation that occupied the
    /// target before the clone, or `None` if there was none.
    fn apply(
        mut self,
        env: &JinjaEnv,
        existing_relation: Option<Arc<dyn BaseRelation>>,
        commit: bool,
    ) -> FsResult<()> {
        self.context.insert(
            "existing_relation".to_string(),
            existing_relation
                .map(|relation| RelationObject::new(relation).into_value())
                .unwrap_or_else(|| minijinja::Value::from(())),
        );
        let source = if commit {
            format!("{APPLY_GRANTS_AFTER_CLONE_EXPR} ~ adapter.commit()")
        } else {
            APPLY_GRANTS_AFTER_CLONE_EXPR.to_string()
        };
        let expr = env.compile_expression(&source)?;
        expr.eval(&self.context, &[]).map(|_| ()).map_err(|err| {
            let message = format!(
                "dbt State could not apply grants to the clone target of node {}: {}",
                self.unique_id, err.context
            );
            Box::new(err.with_context(message))
        })
    }
}

fn execute_clone_sqls_blocking(
    ctx: &TaskRunnerCtx,
    adapter_type: AdapterType,
    node_unique_id: &str,
    clone_sqls: &[String],
) -> FsResult<()> {
    let Ok(adapter) = ctx.adapter_store().get(adapter_type) else {
        return Err(fs_err!(
            ErrorCode::Generic,
            "dbt State service clone cannot execute because no adapter is available"
        ));
    };
    let query_ctx = QueryCtx::default()
        .with_node_id(node_unique_id.to_string())
        .with_desc("dbt State clone");
    for sql in clone_sqls {
        adapter
            .execute_without_state(Some(&query_ctx), sql, false, None)
            .map_err(|err| into_fs_error(Cancellable::Error(err)))?;
    }
    Ok(())
}

fn cache_cloned_relation(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
) -> FsResult<()> {
    if let Some(base_adapter) = ctx.env.get_base_adapter() {
        let relation = create_relation_from_node(ctx.default_adapter_type(), node, None)?;
        let _ = base_adapter.cache_added(&ctx.env.empty_state(), relation.into());
    }
    Ok(())
}

async fn submit_model(
    ctx: &TaskRunnerCtx,
    model: &DbtModel,
    task_result: &TaskResult,
    client: &dbt_state::service_client::SharedRunCacheServiceClient,
    microbatch_window: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> FsResult<Option<RunCacheSubmitResult>> {
    let full_refresh = effective_full_refresh(
        ctx.inner.arg.full_refresh,
        model.deprecated_config.full_refresh,
    );
    // A microbatch model's cache key is only sound with its event-time window
    // folded in (every batch shares one target table and query hash). If the
    // window could not be resolved there is nothing sound to write down either,
    // so make no decision *and* record nothing — the `Ok(None)` path only
    // invalidates the target's cached freshness. Checked ahead of full refresh
    // so that a full-refreshed microbatch model is never recorded on the
    // strength of a window we could not resolve. Mirrors the plugin's
    // `_resolve_microbatch_window` bypass.
    if is_microbatch_model(model) && microbatch_window.is_none() {
        record_submit_skipped(model, "unresolved microbatch window");
        return Ok(None);
    }

    if model_takes_full_refresh_bail(ctx.inner.arg.full_refresh, model) {
        // `--full-refresh` is an explicit instruction to rebuild, so this node
        // must never be skipped. The service cannot enforce that for us: the
        // request carries no full-refresh flag, only `execution_type=FULL`, so
        // a daily full-refresh job would match yesterday's FULL record whenever
        // the sources happened not to move and skip the rebuild the user asked
        // for. Hence the client-side bail.
        //
        // That is a reason not to seek a *decision*, not a reason to hide the
        // execution. The node still rewrites its target, so record it: going
        // dark leaves the service blind to the rebuild and leaves the cached
        // last-modified epoch describing pre-build state, which downstream
        // nodes in this run then report and are incorrectly skipped on.
        record_submit_skipped(model, "full refresh");
        return Ok(
            prepare_write_only_execution_record(ctx, model, task_result, microbatch_window)
                .await?
                .map(RunCacheSubmitResult::ExecuteUntracked),
        );
    }

    submit_sql_with_speculation(
        ctx,
        model,
        task_result.sql_instruction.sql.clone(),
        model_is_view(model, &ctx.inner.materialization_resolver),
        full_refresh,
        microbatch_window,
        client,
        |context| {
            build_model_sql_request(
                model,
                context,
                &ctx.inner.materialization_resolver,
                create_macro_resolver(ctx),
                create_node_resolver(ctx),
            )
        },
    )
    .await
}

/// Submit a SQL node, using the speculative fast-path while the global
/// dependency prefetch is still in flight.
///
/// When the prefetch is already complete this awaits it (a no-op) and submits
/// regularly. Otherwise it builds a speculative request from cache reads only
/// and branches on the verdict:
/// - `SkipExecution` / `ReadyToClone` — returned as a synthetic regular
///   response (identical inner types) so the caller's `record_service_decision`
///   handles it unchanged. Sound because a missing dependency epoch can only
///   make a candidate look staler, never fresher.
/// - `ReadyToExecuteUntracked` — the node must execute now; a speculative
///   pending record is returned so the outcome is recorded after the fact with
///   finalized epochs. The prefetch is intentionally not awaited here.
/// - `Undecided` / RPC error / empty — await the prefetch and resubmit a
///   regular (non-speculative) request.
#[allow(clippy::too_many_arguments)]
async fn submit_sql_with_speculation(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    sql: String,
    is_view: bool,
    full_refresh: bool,
    microbatch_window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    client: &dbt_state::service_client::SharedRunCacheServiceClient,
    build_request: impl Fn(SqlRunCacheRequestContext) -> FsResult<SubmitEnrichedSqlRequest>,
) -> FsResult<Option<RunCacheSubmitResult>> {
    // Client-generated so `EnrichedSqlPrepared` telemetry doesn't depend on
    // the server response carrying a request id (`SkipExecution` and
    // `ReadyToExecuteUntracked` don't).
    let request_id = dbt_state::service_client::new_request_id();

    if is_prefetch_ready(ctx) {
        return build_and_submit_non_speculative(
            ctx,
            node,
            sql,
            is_view,
            full_refresh,
            microbatch_window,
            client,
            &build_request,
            request_id,
            true,
        )
        .await;
    }

    let request_start = Instant::now();
    let Some((request, freshness_tolerance_seconds)) = build_sql_request(
        ctx,
        node,
        &sql,
        is_view,
        full_refresh,
        microbatch_window,
        true,
        &build_request,
    )
    .await?
    else {
        return Ok(None);
    };
    let telemetry = enriched_sql_prepared_telemetry_input(&request);
    let prepare_duration = request_start.elapsed();

    // Re-check readiness at the last responsible moment. `build_sql_request`
    // blocks on the view-definition traversal (fetching view DDL from the
    // warehouse) while the background prefetch runs concurrently, so the
    // prefetch often completes during that window. The decision above was made
    // against a now-stale snapshot: if the prefetch is ready, submit
    // non-speculatively with fully-resolved epochs instead of wasting a
    // speculative round-trip that would only come back `Undecided` and force a
    // resubmit. `is_prefetch_ready` is a cheap atomic read, and the rebuild
    // reuses the traverser's warm cache, so no view definition is re-fetched.
    if is_prefetch_ready(ctx) {
        return build_and_submit_non_speculative(
            ctx,
            node,
            sql,
            is_view,
            full_refresh,
            microbatch_window,
            client,
            &build_request,
            request_id,
            true,
        )
        .await;
    }

    // Report the speculative attempt once the final path is known. If the
    // prefetch completed while building the request, the regular path above
    // is the only submission and reports its own event.
    emit_enriched_sql_prepared_telemetry(
        ctx,
        request_id.clone(),
        prepare_duration,
        telemetry,
        None,
    )
    .await;

    let unique_id = node.unique_id();
    let verdict = client
        .submit_enriched_sql_speculative(request.clone())
        .await;
    match verdict {
        Ok(response) => match response.response {
            Some(submit_sql_speculative_response::Response::SkipExecution(skip)) => {
                emit_trace_log_message(|| {
                    format!("dbt State speculative decision: skip execution for node {unique_id}")
                });
                Ok(Some(RunCacheSubmitResult::outcome(
                    SubmitSqlResponse {
                        response: Some(submit_sql_response::Response::SkipExecution(skip)),
                    },
                    freshness_tolerance_seconds,
                )))
            }
            Some(submit_sql_speculative_response::Response::ReadyToClone(clone)) => {
                emit_trace_log_message(|| {
                    format!("dbt State speculative decision: ready to clone for node {unique_id}")
                });
                Ok(Some(RunCacheSubmitResult::outcome(
                    SubmitSqlResponse {
                        response: Some(submit_sql_response::Response::ReadyToClone(clone)),
                    },
                    freshness_tolerance_seconds,
                )))
            }
            Some(submit_sql_speculative_response::Response::ReadyToExecuteUntracked(_)) => {
                emit_trace_log_message(|| {
                    format!(
                        "dbt State speculative decision: ready to execute untracked for node {unique_id}; recording after execution"
                    )
                });
                Ok(Some(RunCacheSubmitResult::ExecuteUntracked(
                    RunCachePendingExecutionRecord::sql_speculative(request),
                )))
            }
            Some(submit_sql_speculative_response::Response::Undecided(_)) | None => {
                emit_trace_log_message(|| {
                    format!(
                        "dbt State speculative decision: undecided for node {unique_id}; awaiting prefetch and resubmitting"
                    )
                });
                await_prefetch(ctx).await;
                build_and_submit_non_speculative(
                    ctx,
                    node,
                    sql,
                    is_view,
                    full_refresh,
                    microbatch_window,
                    client,
                    &build_request,
                    request_id,
                    false,
                )
                .await
            }
        },
        Err(err) => {
            // Swallowed here rather than reported as a prepare-error: the
            // speculative RPC is a best-effort fast path, and the resubmit
            // below still reports its own failures.
            emit_trace_log_message(|| {
                format!(
                    "dbt State speculative submit failed for node {unique_id}: {err}; awaiting prefetch and resubmitting"
                )
            });
            await_prefetch(ctx).await;
            build_and_submit_non_speculative(
                ctx,
                node,
                sql,
                is_view,
                full_refresh,
                microbatch_window,
                client,
                &build_request,
                request_id,
                false,
            )
            .await
        }
    }
}

/// Build and issue a regular (non-speculative) SQL submit, awaiting the global
/// prefetch first so freshness resolves from the warm cache. Idempotent with
/// respect to the prefetch await, so it is safe to call after the speculative
/// path already awaited it.
///
/// `request_id` is the attempt's client-generated id (see
/// `submit_sql_with_speculation`). `report_prepared_success` is `false` when
/// this is a resubmit after a speculative attempt already reported success
/// telemetry for the same id — a failure here is still reported either way.
#[allow(clippy::too_many_arguments)]
async fn build_and_submit_non_speculative(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    sql: String,
    is_view: bool,
    full_refresh: bool,
    microbatch_window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    client: &dbt_state::service_client::SharedRunCacheServiceClient,
    build_request: &impl Fn(SqlRunCacheRequestContext) -> FsResult<SubmitEnrichedSqlRequest>,
    request_id: String,
    report_prepared_success: bool,
) -> FsResult<Option<RunCacheSubmitResult>> {
    await_prefetch(ctx).await;
    let request_start = Instant::now();
    let Some((request, freshness_tolerance_seconds)) = build_sql_request(
        ctx,
        node,
        &sql,
        is_view,
        full_refresh,
        microbatch_window,
        false,
        build_request,
    )
    .await?
    else {
        return Ok(None);
    };
    let telemetry = enriched_sql_prepared_telemetry_input(&request);
    let prepare_duration = request_start.elapsed();

    // Success only if `report_prepared_success` (the sole/first build for
    // this attempt); failure always, even on a resubmit.
    let response = match client.submit_enriched_sql(request).await {
        Ok(response) => {
            if report_prepared_success {
                emit_enriched_sql_prepared_telemetry(
                    ctx,
                    request_id,
                    prepare_duration,
                    telemetry,
                    None,
                )
                .await;
            }
            response
        }
        Err(err) => {
            emit_enriched_sql_prepared_telemetry(
                ctx,
                request_id,
                request_start.elapsed(),
                telemetry,
                Some(err.error_type_label().to_string()),
            )
            .await;
            return Err(fs_err!(
                ErrorCode::Generic,
                "dbt State service SubmitEnrichedSQL failed: {}",
                err
            ));
        }
    };
    Ok(Some(RunCacheSubmitResult::outcome(
        response,
        freshness_tolerance_seconds,
    )))
}

/// Build a SQL submit request, returning `None` when required metadata is
/// missing (the submit is then skipped and the node executes normally).
#[allow(clippy::too_many_arguments)]
async fn build_sql_request(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    sql: &str,
    is_view: bool,
    full_refresh: bool,
    microbatch_window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    speculative: bool,
    build_request: &impl Fn(SqlRunCacheRequestContext) -> FsResult<SubmitEnrichedSqlRequest>,
) -> FsResult<Option<(SubmitEnrichedSqlRequest, i64)>> {
    let mut context = build_sql_context(
        ctx,
        node,
        sql.to_string(),
        is_view,
        full_refresh,
        if speculative {
            SqlContextPurpose::Speculative
        } else {
            SqlContextPurpose::Decision
        },
    )
    .await?;
    if !context.metadata_complete {
        record_submit_skipped(node, "missing metadata");
        return Ok(None);
    }
    context.request.microbatch_window = microbatch_window;
    let freshness_tolerance_seconds = context.request.freshness_tolerance_seconds;
    let request = build_request(context.request)?;
    Ok(Some((request, freshness_tolerance_seconds)))
}

/// Builds the dbt State record input for write-only mode without contacting the
/// service.
///
/// Write-only must never ask the service for a dbt State decision. This prepares
/// the SQL or seed payload before execution, then the caller records it through
/// `RecordExecutions` only after the node succeeds and final metadata is
/// available.
async fn prepare_write_only_execution_record(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    task_result: &TaskResult,
    microbatch_window: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> FsResult<Option<RunCachePendingExecutionRecord>> {
    // Write-only makes no speculative decision: it only records executions and
    // needs fully resolved dependency freshness. Block on the background prefetch
    // so the record is built from the warm cache rather than racing it with
    // redundant per-node freshness queries.
    await_prefetch(ctx).await;

    if let Some(model) = node.as_any().downcast_ref::<DbtModel>() {
        if !is_submittable_model_materialization(&model.materialized()) {
            record_submit_skipped(model, "non-submittable model materialization");
            return Ok(None);
        }
        if model.common().language.as_deref() != Some("sql") {
            record_unsupported_node(node, "non-SQL model");
            return Ok(None);
        }
        // See `submit_model`: a microbatch model can only be recorded soundly with
        // its resolved window folded into the key (kept even under --full-refresh).
        if is_microbatch_model(model) && microbatch_window.is_none() {
            record_submit_skipped(model, "unresolved microbatch window");
            return Ok(None);
        }
        let full_refresh = effective_full_refresh(
            ctx.inner.arg.full_refresh,
            model.deprecated_config.full_refresh,
        );
        let mut context = build_sql_context(
            ctx,
            model,
            task_result.sql_instruction.sql.clone(),
            model_is_view(model, &ctx.inner.materialization_resolver),
            full_refresh,
            SqlContextPurpose::ExecutionRecord,
        )
        .await?;
        if !context.metadata_complete {
            record_submit_skipped(model, "missing metadata");
            return Ok(None);
        }
        context.request.microbatch_window = microbatch_window;
        remove_cache_decision_fields(&mut context.request);
        Ok(Some(RunCachePendingExecutionRecord::sql(
            build_model_sql_request(
                model,
                context.request,
                &ctx.inner.materialization_resolver,
                create_macro_resolver(ctx),
                create_node_resolver(ctx),
            )?,
        )))
    } else if let Some(snapshot) = node.as_any().downcast_ref::<DbtSnapshot>() {
        let mut context = build_sql_context(
            ctx,
            snapshot,
            task_result.sql_instruction.sql.clone(),
            false,
            effective_full_refresh(
                ctx.inner.arg.full_refresh,
                snapshot.deprecated_config.full_refresh,
            ),
            SqlContextPurpose::ExecutionRecord,
        )
        .await?;
        if !context.metadata_complete {
            record_submit_skipped(snapshot, "missing metadata");
            return Ok(None);
        }
        remove_cache_decision_fields(&mut context.request);
        Ok(Some(RunCachePendingExecutionRecord::sql(
            build_snapshot_sql_request(
                snapshot,
                context.request,
                create_macro_resolver(ctx),
                create_node_resolver(ctx),
            )?,
        )))
    } else if let Some(seed) = node.as_any().downcast_ref::<DbtSeed>() {
        let is_defer_to_profile = ctx
            .inner
            .run_cache_ctx
            .run_cache_service_config
            .as_ref()
            .is_some_and(|config| config.is_defer_to_target(ctx.dbt_profile()));
        let defer_enabled = ctx.inner.arg.defer;
        let request = build_seed_values_request(
            seed,
            SeedRunCacheRequestContext {
                adapter_type: seed.node_adapter(),
                dialect: run_cache_dialect(ctx),
                last_modified_epoch: None,
                clone_time_travel_limit: None,
                clone_table_properties: None,
                clone_chain_depth_limit: clone_chain_depth_limit_for_seed(
                    ctx,
                    seed,
                    is_defer_to_profile,
                    defer_enabled,
                ),
                allow_clones: Some(ctx.dbt_profile().allow_clones),
                is_defer_to_profile,
                defer_enabled,
                compare_unrendered_code: resolve_compare_unrendered_code(
                    seed,
                    ctx.inner
                        .run_cache_ctx
                        .run_cache_service_config
                        .as_ref()
                        .is_some_and(|config| config.compare_unrendered_code),
                ),
                ignore_external_modifications: resolve_ignore_external_modifications(
                    seed,
                    ctx.inner
                        .run_cache_ctx
                        .run_cache_service_config
                        .as_ref()
                        .is_none_or(|config| config.ignore_external_modifications),
                ),
                dbt_project_info: DbtProjectInfo::from(ctx),
            },
            create_macro_resolver(ctx),
        )?;
        Ok(Some(RunCachePendingExecutionRecord::values(request)))
    } else {
        record_unsupported_node(node, "unsupported node type");
        Ok(None)
    }
}

async fn submit_snapshot(
    ctx: &TaskRunnerCtx,
    snapshot: &DbtSnapshot,
    task_result: &TaskResult,
    client: &dbt_state::service_client::SharedRunCacheServiceClient,
) -> FsResult<Option<RunCacheSubmitResult>> {
    let full_refresh = effective_full_refresh(
        ctx.inner.arg.full_refresh,
        snapshot.deprecated_config.full_refresh,
    );
    submit_sql_with_speculation(
        ctx,
        snapshot,
        task_result.sql_instruction.sql.clone(),
        false,
        full_refresh,
        None,
        client,
        |context| {
            build_snapshot_sql_request(
                snapshot,
                context,
                create_macro_resolver(ctx),
                create_node_resolver(ctx),
            )
        },
    )
    .await
}

async fn submit_seed(
    ctx: &TaskRunnerCtx,
    seed: &DbtSeed,
    task_result: &TaskResult,
    client: &dbt_state::service_client::SharedRunCacheServiceClient,
) -> FsResult<Option<RunCacheSubmitResult>> {
    if effective_full_refresh(
        ctx.inner.arg.full_refresh,
        seed.deprecated_config.full_refresh,
    ) {
        // See `submit_model`: an explicit rebuild must not be skipped, but it
        // must still be observed, or downstream nodes report pre-reload state.
        record_submit_skipped(seed, "full refresh");
        return Ok(
            prepare_write_only_execution_record(ctx, seed, task_result, None)
                .await?
                .map(RunCacheSubmitResult::ExecuteUntracked),
        );
    }

    // Seeds never speculate; make sure the target's freshness has been resolved
    // by the background prefetch before reading it from the cache.
    await_prefetch(ctx).await;

    // Mirrors dbt-core's `_build_submit_values_request`: always submit, even
    // when the target table doesn't exist yet. The service treats a None
    // `last_modified_epoch` as `target_table_exists=false` and returns
    // ReadyToExecute, then ConfirmExecution registers the run after the seed
    // materializes. Bailing out on first run would delay registration by a
    // build and break the two-run dbt State cycle the dbt-core plugin implements.
    let last_modified_epoch = last_modified_epoch_for_node(ctx, seed).await?;
    let clone_time_travel_limit = ctx
        .inner
        .run_cache_ctx
        .run_cache_service_config
        .as_ref()
        .and_then(|config| config.clone_time_travel_limit_seconds);
    let is_defer_to_profile = ctx
        .inner
        .run_cache_ctx
        .run_cache_service_config
        .as_ref()
        .is_some_and(|config| config.is_defer_to_target(ctx.dbt_profile()));
    let defer_enabled = ctx.inner.arg.defer;
    let request = build_seed_values_request(
        seed,
        SeedRunCacheRequestContext {
            adapter_type: seed.node_adapter(),
            dialect: run_cache_dialect(ctx),
            last_modified_epoch,
            clone_time_travel_limit,
            clone_table_properties: None,
            clone_chain_depth_limit: clone_chain_depth_limit_for_seed(
                ctx,
                seed,
                is_defer_to_profile,
                defer_enabled,
            ),
            allow_clones: Some(ctx.dbt_profile().allow_clones),
            is_defer_to_profile,
            defer_enabled,
            compare_unrendered_code: resolve_compare_unrendered_code(
                seed,
                ctx.inner
                    .run_cache_ctx
                    .run_cache_service_config
                    .as_ref()
                    .is_some_and(|config| config.compare_unrendered_code),
            ),
            ignore_external_modifications: resolve_ignore_external_modifications(
                seed,
                ctx.inner
                    .run_cache_ctx
                    .run_cache_service_config
                    .as_ref()
                    .is_none_or(|config| config.ignore_external_modifications),
            ),
            dbt_project_info: DbtProjectInfo::from(ctx),
        },
        create_macro_resolver(ctx),
    )?;

    let response = client.submit_values(request).await.map_err(|e| {
        fs_err!(
            ErrorCode::Generic,
            "dbt State service SubmitValues failed: {}",
            e
        )
    })?;
    Ok(Some(RunCacheSubmitResult::outcome(response, 0)))
}

/// Mirrors dbt-core's `_DataTestAdapterProxy._on_data_test_query`: submit a
/// data test's count(*) SQL with `execution_type=DbtDataTest`. The cached
/// `{failures, should_warn, should_error}` payload flows back through
/// `SkipExecutionResponse.execution_results` and is decoded by
/// `parse_cached_test_execution_result`. On `ReadyToExecute`, the dispatcher
/// confirms after the test runs (see `set_test_execution_results`).
async fn submit_test(
    ctx: &TaskRunnerCtx,
    test: &DbtTest,
    task_result: &TaskResult,
    client: &dbt_state::service_client::SharedRunCacheServiceClient,
) -> FsResult<Option<RunCacheSubmitResult>> {
    submit_sql_with_speculation(
        ctx,
        test,
        task_result.sql_instruction.sql.clone(),
        false, // tests aren't views
        false, // full_refresh is meaningless for tests
        None,
        client,
        |context| build_test_sql_request(test, context, create_macro_resolver(ctx)),
    )
    .await
}

struct EnrichedSqlPreparedTelemetryInput {
    target_table_fqn: Option<String>,
    num_dependencies: Option<i64>,
    num_view_dependencies: Option<i64>,
    labels: HashMap<String, String>,
}

fn enriched_sql_prepared_telemetry_input(
    request: &SubmitEnrichedSqlRequest,
) -> EnrichedSqlPreparedTelemetryInput {
    EnrichedSqlPreparedTelemetryInput {
        target_table_fqn: request.target_table.clone(),
        num_dependencies: i64::try_from(
            request
                .tables
                .iter()
                .filter(|table| Some(table.name.as_str()) != request.target_table.as_deref())
                .count(),
        )
        .ok(),
        num_view_dependencies: i64::try_from(request.query_dependencies.len()).ok(),
        labels: request.labels.clone(),
    }
}

/// Emit an `EnrichedSqlPrepared` telemetry event for one submission attempt.
/// `request_id` is a client-generated id correlating this event with the
/// attempt, independent of whatever the server ends up deciding (or whether
/// it responds at all) — see `submit_sql_with_speculation`.
async fn emit_enriched_sql_prepared_telemetry(
    ctx: &TaskRunnerCtx,
    request_id: String,
    duration: std::time::Duration,
    input: EnrichedSqlPreparedTelemetryInput,
    error_type: Option<String>,
) {
    let event = enriched_sql_prepared_event(
        request_id,
        duration,
        input.target_table_fqn,
        input.num_dependencies,
        input.num_view_dependencies,
        error_type,
        input.labels,
        next_telemetry_event_order(ctx),
    );
    submit_run_cache_telemetry_event(ctx, event).await;
}

struct BuiltSqlRunCacheContext {
    request: SqlRunCacheRequestContext,
    metadata_complete: bool,
}

async fn build_sql_context(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    sql: String,
    is_view: bool,
    full_refresh: bool,
    purpose: SqlContextPurpose,
) -> FsResult<BuiltSqlRunCacheContext> {
    let Some(config) = ctx.inner.run_cache_ctx.run_cache_service_config.as_ref() else {
        return Err(fs_err!(
            ErrorCode::Generic,
            "dbt State service config is unavailable"
        ));
    };

    let query_dependencies = collect_query_dependencies(ctx, node, &sql, is_view).await?;
    let mut tables = collect_table_modified_infos(
        ctx,
        node,
        is_view,
        &query_dependencies.seen_tables,
        &query_dependencies.parser_seen_relations,
        &query_dependencies.unresolvable_tables,
        &query_dependencies.stages,
        purpose == SqlContextPurpose::Speculative,
    )
    .await?;
    let metadata_complete = tables.metadata_complete && query_dependencies.metadata_complete;
    // An incomplete context is never submitted, so don't fetch schemas for it.
    let column_aware = if metadata_complete {
        collect_column_aware_fields(
            ctx,
            node,
            is_view,
            purpose,
            &query_dependencies.seen_tables,
            &query_dependencies.parser_seen_relations,
        )
        .await
    } else {
        ColumnAwareFields::default()
    };
    if column_aware.compare_selected_columns {
        apply_dependency_kinds(&mut tables.tables, dependency_kinds_by_fqn(ctx));
    }
    let lenient_dependencies = build_lenient_dependencies(
        config.enable_lenient_dependencies,
        &ctx.inner.run_cache_ctx.run_cache_deferred_fqns,
        &tables.tables,
        &query_dependencies.dependencies,
    );

    let stale_upstream_policy = stale_upstream_policy_for_node(node);

    let active_profile = ctx.dbt_profile();
    let is_defer_to_profile = config.is_defer_to_target(active_profile);
    let defer_enabled = ctx.inner.arg.defer;
    let clone_chain_depth_limit = clone_chain_depth_limit_for_adapter(
        node.node_adapter(),
        is_defer_to_profile,
        defer_enabled,
        active_profile.allow_clones,
    );

    Ok(BuiltSqlRunCacheContext {
        request: SqlRunCacheRequestContext {
            adapter_type: node.node_adapter(),
            dialect: run_cache_dialect(ctx),
            sql,
            tables: tables.tables,
            query_dependencies: query_dependencies.dependencies,
            freshness_tolerance_seconds: request_freshness_tolerance_seconds_for_node(
                node,
                is_view,
                config.freshness_tolerance_seconds,
            ),
            lenient_dependencies,
            tolerate_nondeterminism: resolve_tolerate_nondeterminism(
                node,
                is_view && node.base().materialized == DbtMaterialization::View,
                config.tolerate_nondeterminism,
            ),
            compare_unrendered_code: resolve_compare_unrendered_code(
                node,
                config.compare_unrendered_code,
            ),
            ignore_external_modifications: resolve_ignore_external_modifications(
                node,
                config.ignore_external_modifications,
            ),
            full_refresh,
            clone_time_travel_limit: config.clone_time_travel_limit_seconds,
            clone_table_properties: None,
            clone_chain_depth_limit,
            allow_clones: Some(active_profile.allow_clones),
            is_defer_to_profile,
            defer_enabled,
            default_schema: node.schema().to_string(),
            stale_upstream_policy,
            // Populated by the model submit paths for microbatch models; other
            // node types never carry a window.
            microbatch_window: None,
            compare_selected_columns: column_aware.compare_selected_columns,
            table_schemas: column_aware.table_schemas,
            target_exists: column_aware.target_exists,
            dbt_project_info: DbtProjectInfo::from(ctx),
        },
        metadata_complete,
    })
}

/// The full `ModelState` (5 keys) for models and snapshots. Data tests carry the 2-key
/// `DataTestState` instead (see the field-level accessors below), so 5-key-only configs such as
/// `lag_tolerance`/`pre_clone`/`execute_hooks_on_any_reuse` correctly return nothing for tests.
fn model_state_for_node(node: &dyn InternalDbtNodeAttributes) -> Option<&ModelState> {
    let any = node.as_any();
    if let Some(model) = any.downcast_ref::<DbtModel>() {
        model.__model_attr__.state.as_ref()
    } else if let Some(snapshot) = any.downcast_ref::<DbtSnapshot>() {
        snapshot.__snapshot_attr__.state.as_ref()
    } else {
        None
    }
}

/// `require_fresh_data_from`, honored by models and snapshots (via `ModelState`) and data tests (via
/// `DataTestState`).
fn require_fresh_data_from_for_node(
    node: &dyn InternalDbtNodeAttributes,
) -> Option<&dbt_schemas::schemas::common::UpdatesOn> {
    if let Some(state) = model_state_for_node(node) {
        return state.require_fresh_data_from.as_ref();
    }
    node.as_any()
        .downcast_ref::<DbtTest>()
        .and_then(|test| test.__test_attr__.state.as_ref())
        .and_then(|state| state.require_fresh_data_from.as_ref())
}

/// `evaluate_volatile_sql`, honored by models and snapshots (via `ModelState`) and data tests (via
/// `DataTestState`).
fn evaluate_volatile_sql_for_node(node: &dyn InternalDbtNodeAttributes) -> Option<bool> {
    if let Some(state) = model_state_for_node(node) {
        return state.evaluate_volatile_sql;
    }
    node.as_any()
        .downcast_ref::<DbtTest>()
        .and_then(|test| test.__test_attr__.state.as_ref())
        .and_then(|state| state.evaluate_volatile_sql)
}

/// The `SeedState` (2 keys) for seeds.
fn seed_state_for_node(node: &dyn InternalDbtNodeAttributes) -> Option<&SeedState> {
    node.as_any()
        .downcast_ref::<DbtSeed>()
        .and_then(|seed| seed.__seed_attr__.state.as_ref())
}

/// Per-node override for ignoring external / out of band changes.
pub(crate) fn resolve_ignore_external_modifications(
    node: &dyn InternalDbtNodeAttributes,
    service_default: bool,
) -> bool {
    model_state_for_node(node)
        .and_then(|state| state.ignore_external_modifications)
        .or_else(|| seed_state_for_node(node).and_then(|state| state.ignore_external_modifications))
        .unwrap_or(service_default)
}

pub fn should_execute_hooks_for_skip_reuse(
    node: &dyn InternalDbtNodeAttributes,
    service_default: bool,
) -> bool {
    model_state_for_node(node)
        .and_then(|state| state.execute_hooks_on_any_reuse)
        .or_else(|| seed_state_for_node(node).and_then(|state| state.execute_hooks_on_any_reuse))
        .unwrap_or(service_default)
}

pub(crate) fn freshness_tolerance_seconds_for_node(
    node: &dyn InternalDbtNodeAttributes,
    service_default: i64,
) -> i64 {
    let state_lag_tolerance = model_state_for_node(node)
        .and_then(|state| state.lag_tolerance.as_ref())
        .and_then(freshness_rule_to_seconds);

    let legacy_build_after = node
        .as_any()
        .downcast_ref::<DbtModel>()
        .and_then(|model| model.__model_attr__.freshness.as_ref())
        .and_then(|freshness| freshness.build_after.as_ref())
        .and_then(freshness_rule_to_seconds);

    state_lag_tolerance
        .or(legacy_build_after)
        .unwrap_or(service_default)
}

fn request_freshness_tolerance_seconds_for_node(
    node: &dyn InternalDbtNodeAttributes,
    is_view: bool,
    service_default: i64,
) -> i64 {
    // Data tests never carry `lag_tolerance` (their `DataTestState` has only `require_fresh_data_from`
    // and `evaluate_volatile_sql`), so their freshness tolerance stays 0. `require_fresh_data_from`
    // for tests is honored separately via `stale_upstream_policy_for_node`.
    if node.resource_type() == NodeType::Test || is_view {
        0
    } else {
        freshness_tolerance_seconds_for_node(node, service_default)
    }
}

fn freshness_rule_to_seconds(rule: &ModelFreshnessRules) -> Option<i64> {
    (rule.count.is_some() && rule.period.is_some()).then(|| rule.to_seconds())
}

/// Per-node override for the dbt State service's `tolerate_nondeterminism`
/// wire flag. The aligned `state.evaluate_volatile_sql` config takes
/// precedence and maps inversely: evaluating volatile SQL means the service
/// should not tolerate nondeterminism for reuse. The legacy
/// `meta["run_cache_tolerate_nondeterminism"]` form is retained as a fallback
/// for compatibility.
///
/// Plain views (`is_plain_view`) always tolerate nondeterminism: a view stores
/// only its query, so volatile SQL cannot make its stored contents stale.
/// Callers must pass the dispatch-aware `is_view` combined with the enum
/// check, so a macro shadowing `view` (which may build a table) is excluded.
/// Materialized views store results, so they keep the configured policy.
fn resolve_tolerate_nondeterminism(
    node: &dyn InternalDbtNodeAttributes,
    is_plain_view: bool,
    service_default: bool,
) -> bool {
    if is_plain_view {
        return true;
    }
    if let Some(evaluate_volatile_sql) = evaluate_volatile_sql_for_node(node) {
        return !evaluate_volatile_sql;
    }

    const KEY: &str = "run_cache_tolerate_nondeterminism";
    let Some(value) = node.meta().get(KEY).cloned() else {
        return service_default;
    };
    if let Some(b) = value.as_bool() {
        return b;
    }
    if let Some(i) = value.as_i64() {
        return i != 0;
    }
    if let Some(s) = value.as_str() {
        match s.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" | "on" => return true,
            "false" | "no" | "0" | "off" => return false,
            _ => {}
        }
    }
    emit_warn_log_message(
        ErrorCode::StateServiceWarn,
        format!(
            "Ignoring meta.{KEY} on node {}: value is not a bool, int, or recognized string",
            node.unique_id()
        ),
    );
    service_default
}

/// Translate the node's freshness policy into the dbt State service's wire
/// enum. The aligned `state.require_fresh_data_from` config takes precedence.
/// Legacy `freshness.build_after.updates_on` remains as a fallback for
/// compatibility. ANY = every upstream must be within tolerance; ALL = at
/// least one upstream must be within tolerance.
fn stale_upstream_policy_for_node(
    node: &dyn InternalDbtNodeAttributes,
) -> dbt_state::proto::query_cache::StaleUpstreamPolicy {
    use dbt_schemas::schemas::common::UpdatesOn;
    use dbt_state::proto::query_cache::StaleUpstreamPolicy;

    let updates_on = require_fresh_data_from_for_node(node).or_else(|| {
        node.as_any()
            .downcast_ref::<DbtModel>()
            .and_then(|model| model.__model_attr__.freshness.as_ref())
            .and_then(|freshness| freshness.build_after.as_ref())
            .and_then(|build_after| build_after.updates_on.as_ref())
    });

    match updates_on {
        Some(UpdatesOn::All) => StaleUpstreamPolicy::All,
        Some(UpdatesOn::Any) | None => StaleUpstreamPolicy::Any,
    }
}

/// Seeds skip `build_sql_context`, so derive the limit the way it does.
fn clone_chain_depth_limit_for_seed(
    ctx: &TaskRunnerCtx,
    seed: &DbtSeed,
    is_defer_to_profile: bool,
    defer_enabled: bool,
) -> Option<i64> {
    clone_chain_depth_limit_for_adapter(
        seed.node_adapter(),
        is_defer_to_profile,
        defer_enabled,
        ctx.dbt_profile().allow_clones,
    )
}

pub(crate) fn clone_chain_depth_limit_for_adapter(
    adapter_type: AdapterType,
    is_defer_to_profile: bool,
    defer_enabled: bool,
    allow_clones: bool,
) -> Option<i64> {
    // if cloning is disabled by the active target's config, send a limit of 0 to
    // exclude clone candidates regardless of adapter
    if !allow_clones {
        return Some(0);
    }

    // the Python implementation hardcodes the default on each adapter
    // ref: https://github.com/fivetran/query-cache/blob/14dddc260082af4bc6a9800743ddbe5ccb03ba67/clients/dbt_state/src/dbt_state/run_cache.py#L1911
    match adapter_type {
        AdapterType::Databricks => Some(1), // ref: https://github.com/fivetran/query-cache/blob/14dddc260082af4bc6a9800743ddbe5ccb03ba67/clients/dbt_state/src/dbt_state/adapters/databricks.py#L37
        AdapterType::Bigquery => Some(3), // ref: https://github.com/fivetran/query-cache/blob/14dddc260082af4bc6a9800743ddbe5ccb03ba67/clients/dbt_state/src/dbt_state/adapters/bigquery.py#L21
        _ => None,
    }
    .map(|default_limit: i64| {
        if is_defer_to_profile && defer_enabled {
            // for prod, we send a limit of n-1 so there is always room for 1 more dev clone
            // note: if the default limits ever get adjusted (or new ones added)
            // make sure that this does not return a negative number
            default_limit.saturating_sub(1_i64)
        } else {
            default_limit
        }
    })
}

fn metadata_query_options_for_warehouses(
    profile_warehouse: Option<String>,
    legacy_service_warehouse: Option<String>,
) -> MetadataQueryOptions {
    MetadataQueryOptions {
        warehouse: profile_warehouse.or(legacy_service_warehouse),
        ..MetadataQueryOptions::default()
    }
}

pub(crate) fn run_cache_metadata_query_options(ctx: &TaskRunnerCtx) -> MetadataQueryOptions {
    let profile_warehouse = match &ctx.dbt_profile().default_db_config() {
        DbConfig::Snowflake(config) => config.metadata_warehouse.clone(),
        _ => None,
    };
    let legacy_service_warehouse = ctx
        .inner
        .run_cache_ctx
        .run_cache_service_config
        .as_ref()
        .and_then(|config| config.snowflake_metadata_warehouse.clone());

    // Adaptive broad-vs-sequential freshness fetch: read from the Snowflake
    // target config, defaulting to `true` (adaptive on). Only the Snowflake
    // no-metadata-warehouse strategy consults it; other adapters ignore it.
    let adaptive_metadata_fetch = match &ctx.dbt_profile().default_db_config() {
        DbConfig::Snowflake(config) => config.adaptive_metadata_fetch.unwrap_or(true),
        _ => true,
    };

    MetadataQueryOptions {
        adaptive_metadata_fetch,
        ..metadata_query_options_for_warehouses(profile_warehouse, legacy_service_warehouse)
    }
}

/// Returns deferred dependencies that should be treated leniently by the dbt
/// State service for this specific request.
///
/// Auto-deferral can rewrite unselected upstreams to the configured `defer_to`
/// target. When those upstreams appear in the submitted table freshness or view
/// query-dependency metadata, marking them lenient tells the service they were
/// intentionally deferred. The result is limited to dependencies present in the
/// request so unrelated deferred nodes do not affect the dbt State decision.
fn build_lenient_dependencies(
    enable_lenient_dependencies: bool,
    deferred_fqns: &BTreeSet<String>,
    tables: &[TableModifiedInfo],
    query_dependencies: &[QueryDependency],
) -> Vec<String> {
    if !enable_lenient_dependencies {
        return Vec::new();
    }

    let request_dependencies = tables
        .iter()
        .map(|table| table.name.as_str())
        .chain(
            query_dependencies
                .iter()
                .map(|dependency| dependency.name.as_str()),
        )
        .collect::<BTreeSet<_>>();

    deferred_fqns
        .iter()
        .filter(|fqn| request_dependencies.contains(fqn.as_str()))
        .cloned()
        .collect()
}

fn create_node_resolver<'a>(
    ctx: &'a TaskRunnerCtx,
) -> impl Fn(&str) -> Option<&'a dyn InternalDbtNodeAttributes> {
    |id| ctx.nodes().get_node(id)
}

fn create_macro_resolver<'a>(ctx: &'a TaskRunnerCtx) -> impl Fn(&str) -> Option<&'a DbtMacro> {
    |macro_id| ctx.resolver_state().macros.macros.get(macro_id)
}

struct CollectedTableModifiedInfos {
    tables: Vec<TableModifiedInfo>,
    metadata_complete: bool,
}

struct CollectedViewQueryDependencies {
    dependencies: Vec<QueryDependency>,
    /// Leaf-table closure produced by the view traversal. Empty when the
    /// model has no parseable upstream refs in its compiled SQL or its
    /// upstreams are all views. Failure paths use `incomplete()`, which
    /// trips `metadata_complete = false` and skips the cache submit
    /// entirely — so this field always reflects a real traversal result.
    seen_tables: BTreeSet<String>,
    /// Upstream relations to backfill into `collect_table_modified_infos`'s
    /// relation map. Two sources, both keyed by `semantic_fqn()` (the same
    /// canonical scheme the DAG-deps loop in `collect_table_modified_infos`
    /// uses):
    ///   1. The SQL parser's view of the model's own compiled SQL — picks up
    ///      raw `from <schema>.<table>` references with no `ref()`/`source()`
    ///      that have no DAG edge but were syntactically observed.
    ///   2. View-traversal leaves — the non-view base tables reached by
    ///      recursing through upstream view DDL. Without these,
    ///      `last_modified_epoch` for a transitive base table is never sent,
    ///      and the service's freshness check defaults to "fresh" on the
    ///      NULL/NULL match path (see `test_transitive_dependencies_tracked`).
    parser_seen_relations: BTreeMap<String, Arc<dyn BaseRelation>>,
    /// A subset of `seen_tables` whose view definition could not be fetched.
    unresolvable_tables: BTreeSet<String>,
    /// Snowflake named stages the SQL reads, directly or through views, keyed
    /// by dependency name. Each one is sent as a table, with the last modified
    /// time of the newest file it reads.
    stages: BTreeMap<String, StageDependency>,
    metadata_complete: bool,
}

impl CollectedViewQueryDependencies {
    fn complete(
        dependencies: Vec<QueryDependency>,
        seen_tables: BTreeSet<String>,
        parser_seen_relations: BTreeMap<String, Arc<dyn BaseRelation>>,
        unresolvable_tables: BTreeSet<String>,
        stages: BTreeMap<String, StageDependency>,
    ) -> Self {
        Self {
            dependencies,
            seen_tables,
            parser_seen_relations,
            unresolvable_tables,
            stages,
            metadata_complete: true,
        }
    }

    fn incomplete() -> Self {
        Self {
            dependencies: Vec::new(),
            seen_tables: BTreeSet::new(),
            parser_seen_relations: BTreeMap::new(),
            unresolvable_tables: BTreeSet::new(),
            stages: BTreeMap::new(),
            metadata_complete: false,
        }
    }

    /// Empty, completed result used for views.
    ///
    /// Views are re-evaluated on every read, so the dbt State service only
    /// checks the view's own `last_modified_epoch` and SQL hash to decide
    /// reuse — upstream view DDL and base-table freshness are irrelevant.
    /// Mirrors the dbt-state Python plugin's view path
    /// (clients/dbt_state/src/dbt_state/run_cache.py:1116-1146), which sends
    /// `query_dependencies=[]`. `metadata_complete` must stay `true` so the
    /// submit isn't silently skipped.
    fn for_view() -> Self {
        Self::complete(
            Vec::new(),
            BTreeSet::new(),
            BTreeMap::new(),
            BTreeSet::new(),
            BTreeMap::new(),
        )
    }
}

async fn collect_table_modified_infos(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    target_only: bool,
    leaf_tables: &BTreeSet<String>,
    parser_seen_relations: &BTreeMap<String, Arc<dyn BaseRelation>>,
    unresolvable_tables: &BTreeSet<String>,
    stages: &BTreeMap<String, StageDependency>,
    speculative: bool,
) -> FsResult<CollectedTableModifiedInfos> {
    let mut relations = BTreeMap::new();
    let mut metadata_complete = true;

    let (target_name, target_relation) = relation_for_node(node)?;
    // Data tests submit with `target_table=None`, so the freshness of their
    // audit relation is never used, and it usually doesn't exist (no
    // `store_failures`). Looking it up would cost a warehouse query per test.
    if !node.as_any().is::<DbtTest>() {
        relations.insert(target_name.clone(), target_relation);
    }

    if !target_only && let Some(deps) = ctx.inner.runtime_deps.get(node.unique_id()) {
        for dep_id in deps {
            let Some(dep_node) = ctx.nodes().get_node(dep_id) else {
                continue;
            };
            if dep_node.as_any().is::<DbtModel>()
                || dep_node.as_any().is::<DbtSnapshot>()
                || dep_node.as_any().is::<DbtSeed>()
                || dep_id.starts_with("source.")
            {
                if let Ok((name, relation)) = relation_for_node(dep_node) {
                    relations.insert(name, relation);
                } else {
                    metadata_complete = false;
                }
            }
        }
    }

    // Backfill any tables the SQL parser saw but the DAG didn't declare
    // (raw `from <schema>.<table>` references with no `ref()`/`source()`).
    // Without this, those upstreams' `last_modified_epoch` never reaches the
    // dbt State service, so the service can't detect drift and `is_stale` is
    // always false. Mirrors dbt-core's plugin, which sources `tables`
    // directly from sqlglot's `find_tables` rather than the manifest DAG.
    if !target_only {
        for (fqn, relation) in parser_seen_relations {
            relations
                .entry(fqn.clone())
                .or_insert_with(|| Arc::clone(relation));
        }
    }

    // Only leaf tables (plus the target) go into the request's `tables`
    // field. Upstream views are published via `query_dependencies`; if we
    // also emitted them here, the dbt State server would prefer the table
    // entry's stored `semantic_hash` over recursing into the view's DDL,
    // hiding transitive DDL changes (see test_run_upstream_view_model_changes).
    let leaf_table_relations: BTreeMap<String, Arc<dyn BaseRelation>> = relations
        .iter()
        .filter(|(fqn, rel)| {
            leaf_tables.contains(rel.semantic_fqn().as_str()) || *fqn == &target_name
        })
        .map(|(fqn, rel)| (fqn.clone(), Arc::clone(rel)))
        .collect();

    // A source keeps its freshness override (`loaded_at_query` /
    // `loaded_at_field`) wherever it is read from, including behind views.
    let freshness_overrides = source_freshness_overrides_for(ctx, leaf_tables)?;

    // Unresolvable relations are filtered by table type below, so make sure
    // the type is cached for any whose freshness the prefetch did not cover.
    // Relations with a freshness override are skipped: the override decides
    // their epoch. Speculative builds must not issue warehouse queries.
    if !speculative {
        let unknown_type = unresolvable_tables
            .iter()
            .filter(|name| {
                !freshness_overrides.contains_key(*name)
                    && ctx
                        .inner
                        .run_cache_ctx
                        .run_cache_metadata
                        .object_type(name)
                        .is_none()
            })
            .filter_map(|name| {
                relations
                    .get(name)
                    .map(|relation| (name.clone(), Arc::clone(relation)))
            })
            .collect::<BTreeMap<_, _>>();
        prefetch_last_modified_epochs(ctx, &unknown_type, &freshness_overrides).await;
    }

    let keeps_freshness = |object_type: &str| {
        ctx.env
            .get_adapter_ref()
            .and_then(|adapter| adapter.metadata_adapter())
            .is_some_and(|m| m.keeps_freshness_when_unresolvable(object_type))
    };
    // A speculative build must not touch the shared cache: its fallback epoch
    // would invalidate the in-flight prefetch and outlive it as a synthetic
    // "now". It instead sends no epoch for such relations (see below).
    if !speculative {
        apply_unresolvable_last_modified_overrides(
            &ctx.inner.run_cache_ctx.run_cache_metadata,
            ctx.inner.run_cache_ctx.heuristic_clock.get(),
            unresolvable_tables,
            &freshness_overrides,
            keeps_freshness,
        );
    }

    // Speculative builds run while the global prefetch is still in flight, so
    // they must not issue their own blocking per-node warehouse queries. They
    // read whatever the prefetch has already resolved and leave cache misses
    // unset; the service treats a missing epoch as "now", keeping any Skip/Clone
    // verdict sound (a missing dep can only look staler, never fresher). Missing
    // epochs must not mark the metadata incomplete here — a speculative submit
    // tolerates unresolved dependencies.
    if !speculative {
        prefetch_last_modified_epochs(ctx, &leaf_table_relations, &freshness_overrides).await;
    }

    let mut table_infos = Vec::new();
    for (name, _) in leaf_table_relations {
        let mut last_modified_epoch = last_modified_epoch_for_relation(ctx, &name).await?;
        // Request-local counterpart of the apply above: the service treats a
        // missing epoch as modified now.
        if speculative
            && unresolvable_tables.contains(&name)
            && !ctx
                .inner
                .run_cache_ctx
                .run_cache_metadata
                .object_type(&name)
                .is_some_and(|object_type| keeps_freshness(&object_type))
        {
            last_modified_epoch = None;
        }
        if last_modified_epoch.is_some() || name != target_name {
            table_infos.push(TableModifiedInfo {
                name,
                last_modified_epoch,
                kind: DependencyKind::Unknown as i32,
            });
        }
    }

    // A stage without a last modified time (no files, or `LIST` failed) is
    // sent without one, which the service treats as modified now.
    if !target_only {
        if !speculative {
            prefetch_stage_last_modified_epochs(ctx, stages).await;
        }
        for name in stages.keys() {
            table_infos.push(TableModifiedInfo {
                name: name.clone(),
                last_modified_epoch: last_modified_epoch_for_relation(ctx, name).await?,
                kind: DependencyKind::Unknown as i32,
            });
        }
    }

    Ok(CollectedTableModifiedInfos {
        tables: table_infos,
        metadata_complete,
    })
}

fn apply_unresolvable_last_modified_overrides(
    cache: &RunCacheMetadataCache,
    clock: Option<&HeuristicClock>,
    unresolvable_tables: &BTreeSet<String>,
    freshness_overrides: &BTreeMap<String, FreshnessOverride>,
    keeps_freshness: impl Fn(&str) -> bool,
) {
    let unresolvable_tables: Vec<&String> = unresolvable_tables
        .iter()
        .filter(|name| !cache.object_type(name).is_some_and(|t| keeps_freshness(&t)))
        .collect();
    let Some(clock) = clock else {
        for name in unresolvable_tables {
            cache.remove_last_modified_epoch(name);
        }
        return;
    };

    let mut unresolvable_without_override = Vec::new();
    for name in unresolvable_tables {
        cache.remove_last_modified_epoch(name);
        if !freshness_overrides.contains_key(name) {
            unresolvable_without_override.push(name.clone());
        }
    }

    if unresolvable_without_override.is_empty() {
        return;
    }

    emit_warn_log_message(
        ErrorCode::StateServiceWarn,
        format!(
            "Could not determine freshness for {}; treating as modified. Configure loaded_at_field or loaded_at_query to set freshness timestamp.",
            unresolvable_without_override.join(", ")
        ),
    );

    let now_ms = clock.now_ms();
    for name in unresolvable_without_override {
        cache.insert_last_modified_epoch(name, Some(now_ms));
    }
}

async fn last_modified_epoch_for_node(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
) -> FsResult<Option<i64>> {
    let (name, _) = relation_for_node(node)?;
    last_modified_epoch_for_relation(ctx, &name).await
}

/// Re-reads a node's target epoch from the warehouse, first dropping all of
/// the target's cached metadata, including existence and column schema. The
/// build may have created the table or changed its columns, and the metadata
/// cache outlives the invocation.
pub async fn refresh_final_last_modified_epoch_for_node(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
) -> FsResult<Option<i64>> {
    let (name, relation) = relation_for_node(node)?;
    ctx.inner
        .run_cache_ctx
        .run_cache_metadata
        .invalidate_relation_metadata(&name);
    refresh_last_modified_epoch_for_relation(ctx, &name, relation).await
}

/// Re-reads the epochs of the given relations from the warehouse in one
/// batched lookup, first dropping their cached metadata. Missing values are `None`.
pub(crate) async fn refresh_final_last_modified_epochs(
    ctx: &TaskRunnerCtx,
    relations: &BTreeMap<String, Arc<dyn BaseRelation>>,
) -> FsResult<BTreeMap<String, Option<i64>>> {
    if relations.is_empty() {
        return Ok(BTreeMap::new());
    }
    let cache = &ctx.inner.run_cache_ctx.run_cache_metadata;
    for name in relations.keys() {
        cache.invalidate_relation_metadata(name);
    }
    refresh_last_modified_epochs(ctx, relations, &BTreeMap::new()).await?;
    Ok(relations
        .keys()
        .map(|n| (n.clone(), cache.last_modified_epoch(n).flatten()))
        .collect())
}

pub fn clear_stale_missing_last_modified_epoch_for_node(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
) {
    if let Ok((name, _)) = relation_for_node(node) {
        let run_cache_metadata = &ctx.inner.run_cache_ctx.run_cache_metadata;
        // A cached "missing" is stale once the node has built the target, and the
        // cache outlives the invocation. Drop all of its metadata.
        if run_cache_metadata.relation_exists(&name) == Some(false) {
            run_cache_metadata.invalidate_relation_metadata(&name);
            return;
        }
        // Otherwise only clear a known-stale placeholder (`Some(None)`), cached
        // when the submit-time probe found no target table yet. A real cached
        // epoch (`Some(Some(_))`) is still valid and may be relied on by sibling
        // nodes later in this same run.
        if matches!(run_cache_metadata.last_modified_epoch(&name), Some(None)) {
            run_cache_metadata.remove_last_modified_epoch(&name);
        }
        // The build may have changed the target's columns.
        run_cache_metadata.remove_table_schema(&name);
    }
}

/// Evicts a node's cached warehouse metadata (last-modified epoch, existence
/// and column schema) when it rebuilds without the dbt State service observing
/// it.
///
/// An untracked rebuild makes the cached value stale; without eviction,
/// downstream nodes in the same invocation report the relation's pre-build
/// state to the service and are incorrectly skipped. The next submit that needs
/// the relation treats the gap as a prefetch miss and re-queries it. Mirrors
/// the plugin's `clear_cache([target_table])`.
///
/// Unlike [`clear_stale_missing_last_modified_epoch_for_node`] (the benign-skip
/// path), this clears a real cached epoch too. Prefer recording the execution
/// where a sound record can be built — see `submit_model` — which refreshes the
/// epoch instead of dropping it and keeps the service's view complete.
pub fn evict_node_metadata_for_untracked_rebuild(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
) {
    if let Ok((name, _)) = relation_for_node(node) {
        ctx.inner
            .run_cache_ctx
            .run_cache_metadata
            .invalidate_relation_metadata(&name);
    }
}

fn stamp_final_last_modified_epoch_for_node_heuristic(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
) -> Option<i64> {
    let clock = ctx.inner.run_cache_ctx.heuristic_clock.get()?;
    let epoch = clock.now_ms();
    // Mirror the plugin's `clear_cache` + `cache_last_modified_epoch(table, H)`:
    // replace the stale prefetch value (often None for newly-created tables) with H
    // so downstream submissions in the same run have metadata_complete=true. The
    // clear also drops cached existence and the column schema.
    let Ok((name, _)) = relation_for_node(node) else {
        return None;
    };
    ctx.inner
        .run_cache_ctx
        .run_cache_metadata
        .invalidate_relation_metadata(&name);
    ctx.inner
        .run_cache_ctx
        .run_cache_metadata
        .insert_last_modified_epoch(&name, Some(epoch));
    Some(epoch)
}

/// Resolves a node's post-execution last-modified epoch, updating the local
/// metadata cache to the same value it returns.
///
/// Callers persist the returned epoch to the dbt State service, so the cached
/// and persisted values must be identical. If they diverge, downstream nodes in
/// this run report a dependency epoch the service never recorded and the
/// dependency reads as changed, costing reuse for no correctness gain.
///
/// Prefers the heuristic clock, which costs no warehouse round-trip, and falls
/// back to a targeted refresh on adapters that opt out (see [`HeuristicClock`]).
pub(crate) async fn final_last_modified_epoch_for_node(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
) -> FsResult<Option<i64>> {
    if let Some(epoch) = stamp_final_last_modified_epoch_for_node_heuristic(ctx, node) {
        return Ok(Some(epoch));
    }
    refresh_final_last_modified_epoch_for_node(ctx, node).await
}

async fn last_modified_epoch_for_relation(
    ctx: &TaskRunnerCtx,
    name: &str,
) -> FsResult<Option<i64>> {
    Ok(ctx
        .inner
        .run_cache_ctx
        .run_cache_metadata
        .last_modified_epoch(name)
        .flatten())
}

async fn fetch_last_modified_epoch_for_relation(
    ctx: TaskRunnerCtx,
    relation: Arc<dyn BaseRelation>,
) -> FsResult<(Option<i64>, Option<String>)> {
    let Some(adapter) = ctx.env.get_adapter_ref() else {
        return Ok((None, None));
    };
    let Some(metadata_adapter) = adapter.metadata_adapter() else {
        return Ok((None, None));
    };
    if !has_metadata_address(ctx.default_adapter_type(), relation.as_ref()) {
        return Ok((None, None));
    }

    // This helper runs inside the cache's per-relation single-flight lock. Do
    // not route through the coordinated refresh planner here: its prefetch
    // guards use the same key and would wait on the lock held by the caller.
    let metadata_options = run_cache_metadata_query_options(&ctx);
    let relations = [relation];
    let freshness = legacy_freshness(
        metadata_adapter.as_ref(),
        &relations,
        None,
        &metadata_options,
        adapter.cancellation_token(),
    )
    .await
    .map_err(into_fs_error)?;
    let semantic_fqn = relations[0].semantic_fqn();
    let metadata = freshness.get(&semantic_fqn);
    Ok((
        metadata.map(|metadata| metadata.last_altered.timestamp_millis()),
        metadata.and_then(|metadata| metadata.object_type.clone()),
    ))
}

pub(crate) async fn legacy_freshness(
    metadata_adapter: &dyn MetadataAdapter,
    relations: &[Arc<dyn BaseRelation>],
    overrides: Option<&BTreeMap<String, FreshnessOverride>>,
    options: &MetadataQueryOptions,
    token: CancellationToken,
) -> Result<BTreeMap<String, MetadataFreshness>, Cancellable<AdapterError>> {
    let grouped = match overrides {
        Some(overrides) => {
            match metadata_adapter
                .freshness_with_overrides_and_options(relations, overrides, options, token.clone())
                .await
            {
                Err(Cancellable::Error(error))
                    if error.kind() == AdapterErrorKind::ReplayDataMissing =>
                {
                    metadata_adapter
                        .freshness_with_overrides(relations, overrides, token.clone())
                        .await
                }
                result => result,
            }
        }
        None => {
            match metadata_adapter
                .freshness_with_options(relations, options, token.clone())
                .await
            {
                Err(Cancellable::Error(error))
                    if error.kind() == AdapterErrorKind::ReplayDataMissing =>
                {
                    metadata_adapter.freshness(relations, token.clone()).await
                }
                result => result,
            }
        }
    };
    match grouped {
        Ok(freshness) => return Ok(freshness),
        Err(Cancellable::Error(error)) if error.kind() == AdapterErrorKind::ReplayDataMissing => {}
        Err(err) => return Err(err),
    }

    let mut freshness = BTreeMap::new();
    for relation in relations {
        let relation_fqn = relation.semantic_fqn();
        let relation_overrides = overrides.map(|overrides| {
            overrides
                .get(&relation_fqn)
                .cloned()
                .into_iter()
                .map(|override_| (relation_fqn.clone(), override_))
                .collect::<BTreeMap<_, _>>()
        });
        let result = match relation_overrides.as_ref() {
            Some(relation_overrides) => {
                match metadata_adapter
                    .freshness_with_overrides_and_options(
                        std::slice::from_ref(relation),
                        relation_overrides,
                        options,
                        token.clone(),
                    )
                    .await
                {
                    Ok(values) => Ok(values),
                    Err(Cancellable::Error(err))
                        if err.kind() == AdapterErrorKind::ReplayDataMissing =>
                    {
                        match metadata_adapter
                            .freshness_with_overrides(
                                std::slice::from_ref(relation),
                                relation_overrides,
                                token.clone(),
                            )
                            .await
                        {
                            Ok(values) => Ok(values),
                            Err(Cancellable::Error(err))
                                if err.kind() == AdapterErrorKind::ReplayDataMissing =>
                            {
                                match metadata_adapter
                                    .freshness_with_options(
                                        std::slice::from_ref(relation),
                                        options,
                                        token.clone(),
                                    )
                                    .await
                                {
                                    Ok(values) => Ok(values),
                                    Err(Cancellable::Error(err))
                                        if err.kind() == AdapterErrorKind::ReplayDataMissing =>
                                    {
                                        metadata_adapter
                                            .freshness(
                                                std::slice::from_ref(relation),
                                                token.clone(),
                                            )
                                            .await
                                    }
                                    Err(err) => Err(err),
                                }
                            }
                            Err(err) => Err(err),
                        }
                    }
                    Err(err) => Err(err),
                }
            }
            None => {
                match metadata_adapter
                    .freshness_with_options(std::slice::from_ref(relation), options, token.clone())
                    .await
                {
                    Err(Cancellable::Error(err))
                        if err.kind() == AdapterErrorKind::ReplayDataMissing =>
                    {
                        metadata_adapter
                            .freshness(std::slice::from_ref(relation), token.clone())
                            .await
                    }
                    result => result,
                }
            }
        };
        match result {
            Ok(values) => freshness.extend(values),
            Err(Cancellable::Error(err)) if err.kind() == AdapterErrorKind::ReplayDataMissing => {}
            Err(err) => return Err(err),
        }
    }
    Ok(freshness)
}

async fn refresh_last_modified_epoch_for_relation(
    ctx: &TaskRunnerCtx,
    name: &str,
    relation: Arc<dyn BaseRelation>,
) -> FsResult<Option<i64>> {
    let cache = &ctx.inner.run_cache_ctx.run_cache_metadata;
    let lookup_name = name.to_owned();
    let fetch_ctx = ctx.clone();
    let token = ctx
        .env
        .get_adapter_ref()
        .map(|adapter| adapter.cancellation_token());
    let result = cache
        .get_or_try_insert_last_modified_epoch_with_object_type(&lookup_name, move || {
            fetch_last_modified_epoch_for_relation(fetch_ctx.clone(), Arc::clone(&relation))
        })
        .await;
    if result.is_err() && token.is_some_and(|token| token.is_cancelled()) {
        // A cancelled run isn't a genuine lookup failure; don't leave it
        // poisoning the cache for other in-flight lookups of this relation.
        cache.remove_last_modified_epoch_error(&lookup_name);
    }
    result
}

/// Caches the last modified time of each stage not cached yet: that of the
/// newest file its `LIST` returns, or `None` when there is no file or `LIST`
/// fails. Like a table's, it is cached for the run, so a stage read by many
/// models is listed once.
async fn prefetch_stage_last_modified_epochs(
    ctx: &TaskRunnerCtx,
    stages: &BTreeMap<String, StageDependency>,
) {
    let cache = &ctx.inner.run_cache_ctx.run_cache_metadata;
    let misses = stages
        .values()
        .filter(|stage| cache.last_modified_epoch(&stage.name).is_none())
        .collect::<Vec<_>>();
    if misses.is_empty() {
        return;
    }
    let Some(adapter) = ctx.env.get_adapter_ref() else {
        return;
    };
    let Some(metadata_adapter) = adapter.metadata_adapter() else {
        return;
    };
    let token = adapter.cancellation_token();
    let metadata_adapter = metadata_adapter.as_ref();
    let lookups = misses.into_iter().map(|stage| {
        let listing = [stage.listing()];
        let token = token.clone();
        async move {
            let listing = &listing;
            let result = cache
                .get_or_try_insert_last_modified_epoch(&stage.name, || {
                    let token = token.clone();
                    async move {
                        metadata_adapter
                            .stage_last_modified(listing, token)
                            .await
                            .map(|epochs| epochs.get(&listing[0].name).copied().flatten())
                            .map_err(into_fs_error)
                    }
                })
                .await;
            if let Err(err) = result {
                if token.is_cancelled() {
                    // Not a real lookup failure; don't leave it cached
                    cache.remove_last_modified_epoch_error(&stage.name);
                }
                emit_trace_log_message(|| {
                    format!(
                        "dbt State stage last modified lookup failed for {}: {err}",
                        stage.name
                    )
                });
            }
        }
    });
    futures::future::join_all(lookups).await;
}

async fn prefetch_last_modified_epochs(
    ctx: &TaskRunnerCtx,
    relations: &BTreeMap<String, Arc<dyn BaseRelation>>,
    overrides: &BTreeMap<String, FreshnessOverride>,
) {
    let misses = relations
        .iter()
        .filter(|(name, _)| {
            ctx.inner
                .run_cache_ctx
                .run_cache_metadata
                .last_modified_epoch(name)
                .is_none()
        })
        .map(|(name, relation)| (name.clone(), Arc::clone(relation)))
        .collect::<BTreeMap<_, _>>();
    if misses.is_empty() {
        return;
    }
    // Cache misses at submit time indicate the global prefetch didn't cover
    // these relations (legitimate for post-clone invalidations and SQL-parser
    // discovered refs) or that the schema dump returned empty. Log so this
    // is visible when diagnosing unexpected per-node warehouse query volume.
    emit_debug_log_message(format!(
        "dbt State per-node freshness query for {} relation(s) not in prefetch cache: {}",
        misses.len(),
        misses.keys().cloned().collect::<Vec<_>>().join(", ")
    ));
    let refresh_result =
        refresh_planned_last_modified_misses(ctx, &misses, overrides, ctx.default_adapter_type())
            .await;
    if let Err(err) = refresh_result {
        emit_trace_log_message(|| format!("dbt State metadata prefetch failed: {err}"));
    }
}

async fn refresh_planned_last_modified_misses(
    ctx: &TaskRunnerCtx,
    misses: &BTreeMap<String, Arc<dyn BaseRelation>>,
    overrides: &BTreeMap<String, FreshnessOverride>,
    adapter_type: AdapterType,
) -> FsResult<()> {
    let plan = plan_last_modified_miss_refresh(adapter_type, misses);
    if !plan.unaddressable_relations.is_empty() {
        let cache = &ctx.inner.run_cache_ctx.run_cache_metadata;
        cache_unknown_last_modified_epochs(cache, &plan.unaddressable_relations).await;
    }
    if !plan.targeted_relations.is_empty() {
        refresh_last_modified_epochs(ctx, &plan.targeted_relations, overrides).await?;
    }
    Ok(())
}

/// Splits submit-time last-modified cache misses by the warehouse query path
/// they should use.
struct LastModifiedMissRefreshPlan {
    targeted_relations: BTreeMap<String, Arc<dyn BaseRelation>>,
    /// Relations with no valid metadata address; cached as unknown (`None`)
    /// rather than dropped, so they don't re-trigger a miss on every lookup.
    unaddressable_relations: BTreeMap<String, Arc<dyn BaseRelation>>,
}

/// Classifies addressable misses for targeted lookup; BigQuery requests are
/// coalesced by schema in `refresh_last_modified_epochs`.
fn plan_last_modified_miss_refresh(
    adapter_type: AdapterType,
    misses: &BTreeMap<String, Arc<dyn BaseRelation>>,
) -> LastModifiedMissRefreshPlan {
    let (targeted_relations, unaddressable_relations): (BTreeMap<_, _>, BTreeMap<_, _>) = misses
        .iter()
        .map(|(name, relation)| (name.clone(), Arc::clone(relation)))
        .partition(|(_, relation)| has_metadata_address(adapter_type, relation.as_ref()));

    LastModifiedMissRefreshPlan {
        targeted_relations,
        unaddressable_relations,
    }
}

/// Returns `(override_relations, bulk_relations)` so callers can keep source
/// freshness overrides out of schema-level metadata scans.
fn split_relations_by_override(
    relations: &BTreeMap<String, Arc<dyn BaseRelation>>,
    overrides: &BTreeMap<String, FreshnessOverride>,
) -> (
    BTreeMap<String, Arc<dyn BaseRelation>>,
    BTreeMap<String, Arc<dyn BaseRelation>>,
) {
    relations
        .iter()
        .map(|(k, v)| (k.clone(), Arc::clone(v)))
        .partition(|(name, _)| overrides.contains_key(name.as_str()))
}

async fn refresh_last_modified_epochs(
    ctx: &TaskRunnerCtx,
    relations: &BTreeMap<String, Arc<dyn BaseRelation>>,
    overrides: &BTreeMap<String, FreshnessOverride>,
) -> FsResult<()> {
    let cache = &ctx.inner.run_cache_ctx.run_cache_metadata;
    let Some(adapter) = ctx.env.get_adapter_ref() else {
        cache_unknown_last_modified_epochs(cache, relations).await;
        return Ok(());
    };
    let Some(metadata_adapter) = adapter.metadata_adapter() else {
        cache_unknown_last_modified_epochs(cache, relations).await;
        return Ok(());
    };

    for ((database, schema), grouped_relations) in group_relations_by_database_and_schema(relations)
    {
        let prefetch_guards = begin_last_modified_prefetches(cache, &grouped_relations).await;

        // Another caller may have filled the cache while we waited.
        let grouped_relations: BTreeMap<String, Arc<dyn BaseRelation>> = grouped_relations
            .into_iter()
            .filter(|(name, _)| cache.last_modified_epoch(name).is_none())
            .collect();
        if grouped_relations.is_empty() {
            continue;
        }

        // Keep caller-specific freshness overrides out of shared batches.
        if adapter.adapter_type() == AdapterType::Bigquery {
            let (override_relations, bulk_relations) =
                split_relations_by_override(&grouped_relations, overrides);

            if !override_relations.is_empty() {
                refresh_last_modified_epochs_group(
                    ctx,
                    metadata_adapter.as_ref(),
                    adapter.cancellation_token(),
                    &override_relations,
                    overrides,
                    &prefetch_guards,
                )
                .await?;
            }
            if !bulk_relations.is_empty() {
                refresh_last_modified_epochs_bigquery_coalesced(
                    ctx,
                    cache,
                    metadata_adapter.as_ref(),
                    adapter.cancellation_token(),
                    &database.unwrap_or_default(),
                    &schema.unwrap_or_default(),
                    &bulk_relations,
                )
                .await?;
            }
            continue;
        }

        refresh_last_modified_epochs_group(
            ctx,
            metadata_adapter.as_ref(),
            adapter.cancellation_token(),
            &grouped_relations,
            overrides,
            &prefetch_guards,
        )
        .await?;
    }
    Ok(())
}

/// Try current freshness APIs, then legacy replay events.
enum FreshnessQueryError {
    Cancelled(Box<FsError>),
    Error(Box<FsError>),
}

impl FreshnessQueryError {
    fn into_error(self) -> Box<FsError> {
        match self {
            Self::Cancelled(err) | Self::Error(err) => err,
        }
    }
}

async fn freshness_with_replay_fallback(
    metadata_adapter: &dyn MetadataAdapter,
    relation_values: &[Arc<dyn BaseRelation>],
    overrides: Option<&BTreeMap<String, FreshnessOverride>>,
    metadata_options: &MetadataQueryOptions,
    token: CancellationToken,
    fail_open: Option<(&str, &str, usize)>,
) -> Result<BTreeMap<String, MetadataFreshness>, FreshnessQueryError> {
    let empty_overrides = BTreeMap::new();
    let result = metadata_adapter
        .freshness_with_overrides_and_options(
            relation_values,
            overrides.unwrap_or(&empty_overrides),
            metadata_options,
            token.clone(),
        )
        .await;
    let result = match result {
        Err(Cancellable::Error(err)) if err.kind() == AdapterErrorKind::ReplayDataMissing => {
            legacy_freshness(
                metadata_adapter,
                relation_values,
                overrides,
                metadata_options,
                token,
            )
            .await
        }
        Err(Cancellable::Error(err))
            if fail_open.is_some()
                && dbt_adapter::time_machine::global_replayer().is_some()
                && err.kind() == AdapterErrorKind::ReplayMethodMismatch =>
        {
            let (database, schema, _) = fail_open.unwrap();
            match metadata_adapter
                .freshness_all_in_schema(
                    database,
                    schema,
                    relation_values,
                    metadata_options,
                    token.clone(),
                )
                .await
            {
                Err(Cancellable::Error(err))
                    if err.kind() == AdapterErrorKind::ReplayDataMissing =>
                {
                    legacy_freshness(
                        metadata_adapter,
                        relation_values,
                        overrides,
                        metadata_options,
                        token,
                    )
                    .await
                }
                result => result,
            }
        }
        other => other,
    };
    match result {
        Ok(freshness) => Ok(freshness),
        Err(Cancellable::Cancelled) => Err(FreshnessQueryError::Cancelled(into_fs_error(
            Cancellable::Cancelled,
        ))),
        Err(Cancellable::Error(err)) if err.kind() == AdapterErrorKind::Cancelled => Err(
            FreshnessQueryError::Cancelled(into_fs_error(Cancellable::Error(err))),
        ),
        Err(Cancellable::Error(err)) => match fail_open {
            Some((database, schema, relation_count)) => {
                emit_warn_log_message(
                    ErrorCode::StateServiceWarn,
                    format!(
                        "dbt State coalesced freshness query failed for {database}.{schema}: \
                         {err}; caching unknown freshness for {relation_count} relations"
                    ),
                );
                Ok(BTreeMap::new())
            }
            None => Err(FreshnessQueryError::Error(into_fs_error(
                Cancellable::Error(err),
            ))),
        },
    }
}

/// Run a non-coalesced freshness query for one schema group.
async fn refresh_last_modified_epochs_group<'g>(
    ctx: &TaskRunnerCtx,
    metadata_adapter: &dyn MetadataAdapter,
    token: CancellationToken,
    grouped_relations: &BTreeMap<String, Arc<dyn BaseRelation>>,
    overrides: &BTreeMap<String, FreshnessOverride>,
    prefetch_guards: &BTreeMap<String, MetadataPrefetchGuard<'g>>,
) -> FsResult<()> {
    let grouped_names = grouped_relations.keys().collect::<BTreeSet<_>>();
    let grouped_overrides = overrides
        .iter()
        .filter(|(name, _)| grouped_names.contains(name))
        .map(|(name, override_)| (name.clone(), override_.clone()))
        .collect::<BTreeMap<_, _>>();
    let semantic_to_name = grouped_relations
        .iter()
        .map(|(name, relation)| (relation.semantic_fqn(), name.clone()))
        .collect::<BTreeMap<_, _>>();
    let relation_values = grouped_relations.values().cloned().collect::<Vec<_>>();
    let metadata_options = run_cache_metadata_query_options(ctx);
    let freshness = freshness_with_replay_fallback(
        metadata_adapter,
        &relation_values,
        Some(&grouped_overrides),
        &metadata_options,
        token,
        None,
    )
    .await
    .map_err(FreshnessQueryError::into_error)?;

    for (semantic_fqn, name) in semantic_to_name {
        let epoch = freshness
            .get(&semantic_fqn)
            .map(|metadata| metadata.last_altered.timestamp_millis());
        if let Some(guard) = prefetch_guards.get(&name) {
            // Type first: a reader that sees the epoch must also see the type.
            if let Some(object_type) = freshness
                .get(&semantic_fqn)
                .and_then(|m| m.object_type.as_ref())
            {
                guard.insert_object_type(&name, object_type.clone());
            }
            guard.insert_last_modified_epoch(&name, epoch);
        }
    }
    Ok(())
}

/// Merge and query one BigQuery schema batch. Override relations are excluded.
async fn refresh_last_modified_epochs_bigquery_coalesced(
    ctx: &TaskRunnerCtx,
    cache: &RunCacheMetadataCache,
    metadata_adapter: &dyn MetadataAdapter,
    token: CancellationToken,
    database: &str,
    schema: &str,
    grouped_relations: &BTreeMap<String, Arc<dyn BaseRelation>>,
) -> FsResult<()> {
    let guard = cache
        .join_schema_fetch(database, schema, grouped_relations)
        .await;
    let drained = guard.drain().await;
    if drained.is_empty() {
        return Ok(());
    }

    let semantic_to_name = drained
        .iter()
        .map(|(name, (relation, version_at_join))| {
            (relation.semantic_fqn(), (name.clone(), *version_at_join))
        })
        .collect::<BTreeMap<_, _>>();
    let relation_values = drained
        .values()
        .map(|(relation, _)| Arc::clone(relation))
        .collect::<Vec<_>>();
    let metadata_options = run_cache_metadata_query_options(ctx);

    // Fail open for the full batch so merged callers aren't left uncached.
    let freshness = match freshness_with_replay_fallback(
        metadata_adapter,
        &relation_values,
        None,
        &metadata_options,
        token,
        Some((database, schema, drained.len())),
    )
    .await
    {
        Ok(freshness) => freshness,
        Err(FreshnessQueryError::Cancelled(err)) => {
            // Let a waiter retry with its own token.
            guard.restore(drained).await;
            return Err(err);
        }
        Err(FreshnessQueryError::Error(err)) => {
            // Cache unknowns for every relation in the batch.
            for (name, (_, version_at_join)) in &drained {
                guard.insert_last_modified_epoch_if_fresh(
                    cache,
                    name.clone(),
                    None,
                    *version_at_join,
                );
            }
            return Err(err);
        }
    };

    if guard.is_stale(cache) {
        return Ok(());
    }

    for (semantic_fqn, (name, version_at_join)) in semantic_to_name {
        let epoch = freshness
            .get(&semantic_fqn)
            .map(|metadata| metadata.last_altered.timestamp_millis());
        guard.insert_last_modified_epoch_if_fresh(cache, name, epoch, version_at_join);
    }
    Ok(())
}

/// Group relations by resolved database and schema names.
fn group_relations_by_database_and_schema(
    relations: &BTreeMap<String, Arc<dyn BaseRelation>>,
) -> BTreeMap<(Option<String>, Option<String>), BTreeMap<String, Arc<dyn BaseRelation>>> {
    let mut grouped = BTreeMap::new();
    for (name, relation) in relations {
        grouped
            .entry((
                relation
                    .database_as_resolved_str()
                    .ok()
                    .map(Cow::into_owned),
                relation.schema_as_resolved_str().ok().map(Cow::into_owned),
            ))
            .or_insert_with(BTreeMap::new)
            .insert(name.clone(), Arc::clone(relation));
    }
    grouped
}

/// Derives the SQL table-type keyword for a node (e.g. `"TRANSIENT TABLE"` /
/// `"TABLE"` / `"DYNAMIC TABLE"` / `"INTERACTIVE TABLE"` on Snowflake) that
/// downstream callers send to the dbt State service for clone-SQL composition.
///
/// We derive this from the dbt node config, not from warehouse
/// introspection, mirroring the dbt-core plugin's
/// `get_relation_table_type` (see
/// `run-cache/clients/dbt_run_cache/src/dbt_run_cache/adapters/snowflake.py`).
/// Two reasons we follow that design:
///
///   * On Snowflake the warehouse query Fusion uses for bulk relation
///     listing (`SHOW OBJECTS`) does not expose the transient/permanent
///     bit at all — `kind` is `'TABLE'` for both, and there is no
///     `is_transient` column in the result set. Reaching for the bit via
///     `INFORMATION_SCHEMA.TABLES.table_type` is possible but adds
///     round-trips.
///   * The config IS the source of truth: dbt-snowflake's materialization
///     macros read `config.transient` to decide between
///     `CREATE [OR REPLACE] TRANSIENT TABLE` and `CREATE [OR REPLACE]
///     TABLE`. Going to the warehouse just round-trips the same value
///     through a lossy serializer.
///
/// Returns `None` for adapters that don't need this keyword (everyone
/// except Snowflake today) and for node kinds whose materialization isn't
/// table-like (views, ephemerals, tests, sources, ...). In those cases the
/// dbt State service falls back to its default of `TABLE`.
fn config_derived_table_type(
    node: &dyn InternalDbtNodeAttributes,
    adapter_type: AdapterType,
) -> Option<String> {
    if adapter_type != AdapterType::Snowflake {
        return None;
    }
    let (materialized, transient) = if let Some(model) = node.as_any().downcast_ref::<DbtModel>() {
        (
            model.base().materialized.clone(),
            model
                .deprecated_config
                .__warehouse_specific_config__
                .transient,
        )
    } else if let Some(snapshot) = node.as_any().downcast_ref::<DbtSnapshot>() {
        (
            snapshot.base().materialized.clone(),
            snapshot
                .deprecated_config
                .__warehouse_specific_config__
                .transient,
        )
    } else if let Some(seed) = node.as_any().downcast_ref::<DbtSeed>() {
        (
            seed.base().materialized.clone(),
            seed.deprecated_config
                .__warehouse_specific_config__
                .transient,
        )
    } else {
        return None;
    };
    match materialized {
        DbtMaterialization::DynamicTable => Some(
            if transient == Some(true) {
                "TRANSIENT DYNAMIC TABLE"
            } else {
                "DYNAMIC TABLE"
            }
            .to_string(),
        ),
        // dbt-snowflake defaults table/incremental/snapshot to TRANSIENT
        // unless the user explicitly opts out via `transient: false`.
        DbtMaterialization::Table
        | DbtMaterialization::Incremental
        | DbtMaterialization::Snapshot => Some(
            if transient.unwrap_or(true) {
                "TRANSIENT TABLE"
            } else {
                "TABLE"
            }
            .to_string(),
        ),
        // `TRANSIENT INTERACTIVE TABLE` is not valid DDL, so `transient` is ignored here.
        DbtMaterialization::InteractiveTable => Some("INTERACTIVE TABLE".to_string()),
        _ => None,
    }
}

async fn table_type_for_node(node: &dyn InternalDbtNodeAttributes) -> FsResult<Option<String>> {
    Ok(config_derived_table_type(node, node.node_adapter()))
}

pub(crate) fn relation_for_node(
    node: &dyn InternalDbtNodeAttributes,
) -> FsResult<(String, Arc<dyn BaseRelation>)> {
    let relation = create_relation_from_node(node.node_adapter(), node, None)?;
    // Canonical (`semantic_fqn`) key so lenient-dependency matching, the
    // metadata cache, and the wire payload all agree regardless of how the
    // relation's database/schema/identifier were originally cased.
    let name = relation.semantic_fqn();
    Ok((name, relation.into()))
}

async fn collect_query_dependencies(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    sql: &str,
    is_view: bool,
) -> FsResult<CollectedViewQueryDependencies> {
    if is_view {
        return Ok(CollectedViewQueryDependencies::for_view());
    }
    let ParsedSqlRelations {
        relations,
        unsupported_references,
        table_functions,
        stages,
    } = match parse_sql_relations_for_run_cache(
        ctx,
        sql,
        node.database(),
        node.schema(),
        node.base().quoting_ignore_case,
    ) {
        Ok(parsed) => parsed,
        Err(err) => return query_dependencies_for_parse_error(ctx, node, sql, err).await,
    };
    if !unsupported_references.is_empty() {
        return Ok(unsupported_references_dependencies(
            node,
            &unsupported_references,
        ));
    }
    if relations.is_empty() && table_functions.is_empty() {
        // A custom materialization's compiled SQL isn't necessarily a query,
        // so an empty SQL-derived result isn't proof of no upstreams. Fall
        // back to the manifest's depends_on graph. Built-ins are exempt:
        // their compiled SQL is always a real query, so an empty result is
        // trustworthy.
        if stages.is_empty()
            && node_uses_custom_materialization(node, &ctx.inner.materialization_resolver)
        {
            let manifest_relations = cacheable_manifest_dependency_relations(ctx, node);
            if !manifest_relations.is_empty() {
                return collect_query_dependencies_from_relations(
                    ctx,
                    node,
                    manifest_relations,
                    BTreeMap::new(),
                    BTreeSet::new(),
                )
                .await;
            }
        }
        return Ok(CollectedViewQueryDependencies::complete(
            Vec::new(),
            BTreeSet::new(),
            BTreeMap::new(),
            BTreeSet::new(),
            stages,
        ));
    }

    collect_query_dependencies_from_relations(ctx, node, relations, stages, table_functions).await
}

/// `stages` and `table_functions` are the stages and table-valued function
/// calls the node's own SQL reads; those read by the views it reads are added
/// to them.
async fn collect_query_dependencies_from_relations(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    relations: BTreeMap<String, Arc<dyn BaseRelation>>,
    mut stages: BTreeMap<String, StageDependency>,
    mut table_functions: BTreeSet<TableFunctionReference>,
) -> FsResult<CollectedViewQueryDependencies> {
    let Some(traverser) = ctx.inner.run_cache_ctx.view_traverser.as_deref() else {
        return Ok(CollectedViewQueryDependencies::incomplete());
    };
    let Some(adapter) = ctx.env.get_adapter_ref() else {
        return Ok(CollectedViewQueryDependencies::incomplete());
    };

    let relation_values = relations.values().cloned().collect::<Vec<_>>();
    // A source with a freshness override (`loaded_at_field` / `loaded_at_query`)
    // determines its own last-modified time, so keep it as a dependency but
    // don't expand it into its underlying tables; otherwise the override, keyed
    // by the source's relation, would never be applied.
    let terminal_fqns: BTreeSet<String> = source_freshness_overrides(ctx).keys().cloned().collect();
    let traversal = match traverser
        .traverse(
            &relation_values,
            &terminal_fqns,
            adapter.cancellation_token(),
        )
        .await
    {
        Ok(traversal) => traversal,
        Err(err) => {
            let unique_id = node.unique_id();
            emit_trace_log_message(|| {
                format!(
                    "dbt State view dependency enrichment failed for node {unique_id}: {err}; continuing without query dependencies"
                )
            });
            return Ok(CollectedViewQueryDependencies::incomplete());
        }
    };

    if !traversal.unsupported_references.is_empty() {
        return Ok(unsupported_references_dependencies(
            node,
            &traversal.unsupported_references,
        ));
    }

    let seen_tables = traversal.seen_tables;
    table_functions.extend(traversal.table_functions);
    let unresolvable_tables = traversal.unresolvable_tables;
    stages.extend(traversal.stages);
    let dependencies = traversal
        .view_definitions
        .into_values()
        .map(|definition| QueryDependency {
            name: definition.fqn,
            query: definition.definition,
            default_catalog: definition.default_catalog,
            default_schema: definition.default_schema,
        })
        .collect();
    let mut parser_seen_relations = relations;
    for (fqn, leaf_relation) in traversal.leaf_relations {
        parser_seen_relations.entry(fqn).or_insert(leaf_relation);
    }
    let deps = CollectedViewQueryDependencies::complete(
        dependencies,
        seen_tables,
        parser_seen_relations,
        unresolvable_tables,
        stages,
    );
    let type_ops = adapter.engine().type_ops();
    with_table_function_sources(ctx, node, deps, table_functions, type_ops.as_ref()).await
}

/// Adds the tables that `calls` read to `deps` as leaf tables, or warns and
/// returns incomplete metadata if any call can't be resolved. `deps` is
/// returned as is when `calls` is empty.
async fn with_table_function_sources(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    mut deps: CollectedViewQueryDependencies,
    calls: BTreeSet<TableFunctionReference>,
    type_ops: &dyn TypeOps,
) -> FsResult<CollectedViewQueryDependencies> {
    if calls.is_empty() {
        return Ok(deps);
    }
    let run_cache_ctx = &ctx.inner.run_cache_ctx;
    let sources = match run_cache_ctx.run_cache_service_client.as_deref() {
        Some(client) => {
            resolve_table_functions(
                client,
                &run_cache_ctx.table_function_resolutions,
                &run_cache_dialect(ctx),
                node.database(),
                node.schema(),
                &calls,
            )
            .await
        }
        None => None,
    };
    let Some(sources) = sources else {
        let refs = calls
            .into_iter()
            .map(|call| call.sql.unwrap_or(call.name))
            .collect();
        return Ok(unsupported_references_dependencies(node, &refs));
    };
    // Each source is a leaf table: its freshness is checked like any other
    for source in sources {
        let quoting = ResolvedQuoting {
            database: type_ops.need_quotes_for_ident(&source.catalog),
            schema: type_ops.need_quotes_for_ident(&source.schema),
            identifier: type_ops.need_quotes_for_ident(&source.table),
        };
        let relation = create_relation(
            ctx.default_adapter_type(),
            source.catalog,
            source.schema,
            Some(source.table),
            None,
            quoting,
        )?;
        let name = relation.semantic_fqn();
        deps.seen_tables.insert(name.clone());
        deps.parser_seen_relations
            .entry(name)
            .or_insert_with(|| relation.into());
    }
    Ok(deps)
}

async fn query_dependencies_for_parse_error(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    sql: &str,
    err: Box<FsError>,
) -> FsResult<CollectedViewQueryDependencies> {
    if !node_uses_custom_materialization(node, &ctx.inner.materialization_resolver) {
        return Err(err);
    }

    let unique_id = node.unique_id();
    let upstreams = match extract_standalone_expression_upstreams_for_run_cache(
        node.node_adapter(),
        sql,
        node.database(),
        node.schema(),
        node.base().quoting_ignore_case,
        ctx.inner.sources_extractor.as_ref(),
    ) {
        Ok(upstreams) => upstreams,
        Err(standalone_err) => {
            emit_trace_log_message(|| {
                format!(
                    "dbt State dependency extraction incomplete for custom materialization {unique_id}: {err}; standalone expression extraction also failed: {standalone_err}"
                )
            });
            return Ok(CollectedViewQueryDependencies::incomplete());
        }
    };
    let ParsedSqlRelations {
        relations,
        unsupported_references,
        table_functions,
        stages,
    } = if upstreams.tables.is_empty() && upstreams.table_functions.is_empty() {
        ParsedSqlRelations::default()
    } else {
        let Some(adapter) = ctx.env.get_adapter_ref() else {
            return Ok(CollectedViewQueryDependencies::incomplete());
        };
        relations_from_upstreams(
            node.node_adapter(),
            upstreams,
            node.database(),
            node.schema(),
            adapter.engine().type_ops().as_ref(),
        )?
    };
    if !unsupported_references.is_empty() {
        return Ok(unsupported_references_dependencies(
            node,
            &unsupported_references,
        ));
    }

    if relations.is_empty() && table_functions.is_empty() {
        // Same fallback as in `collect_query_dependencies`: an empty
        // expression-parse result isn't proof of no upstreams.
        if stages.is_empty() {
            let manifest_relations = cacheable_manifest_dependency_relations(ctx, node);
            if !manifest_relations.is_empty() {
                return collect_query_dependencies_from_relations(
                    ctx,
                    node,
                    manifest_relations,
                    BTreeMap::new(),
                    BTreeSet::new(),
                )
                .await;
            }
        }

        emit_trace_log_message(|| {
            format!(
                "dbt State dependency extraction accepted standalone SQL expression for custom materialization {unique_id}"
            )
        });
        return Ok(CollectedViewQueryDependencies::complete(
            Vec::new(),
            BTreeSet::new(),
            BTreeMap::new(),
            BTreeSet::new(),
            stages,
        ));
    }
    collect_query_dependencies_from_relations(ctx, node, relations, stages, table_functions).await
}

/// Resolves a node's manifest depends_on graph into relations, restricted
/// to cacheable node kinds. Fallback dependency source when SQL-derived
/// extraction finds none.
fn cacheable_manifest_dependency_relations(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
) -> BTreeMap<String, Arc<dyn BaseRelation>> {
    let mut relations = BTreeMap::new();
    for dep_id in &node.base().depends_on.nodes {
        let Some(dep_node) = ctx.nodes().get_node(dep_id) else {
            continue;
        };
        if !is_cacheable_resource_type(dep_node.resource_type()) {
            continue;
        }
        let Ok((name, relation)) = relation_for_node(dep_node) else {
            continue;
        };
        relations.insert(name, relation);
    }
    relations
}

/// Mirrors the `is_cacheable` filter used elsewhere in the run-cache path:
/// only these node kinds participate in dependency freshness checks.
fn is_cacheable_resource_type(resource_type: NodeType) -> bool {
    matches!(
        resource_type,
        NodeType::Source | NodeType::Model | NodeType::Snapshot | NodeType::Seed
    )
}

/// Whether a node's compiled SQL may not be a plain query.
///
/// Uses the same name-plus-dispatch union as the submitted execution type, so
/// the dependency fallbacks and the wire classification agree on what "custom"
/// means. A dispatch-only check would miss adapter-specific materializations
/// such as `metric_view`, whose macro is adapter-internal but whose compiled
/// code is not necessarily SQL at all.
fn node_uses_custom_materialization(
    node: &dyn InternalDbtNodeAttributes,
    materialization_resolver: &MaterializationResolver,
) -> bool {
    node.as_any()
        .downcast_ref::<DbtModel>()
        .is_some_and(|model| model_is_custom_materialization(model, materialization_resolver))
}

/// Relations, Snowflake named stages and table-valued function calls parsed
/// from SQL, plus references dbt State cannot check (user and table stages).
#[derive(Default)]
struct ParsedSqlRelations {
    relations: BTreeMap<String, Arc<dyn BaseRelation>>,
    unsupported_references: BTreeSet<String>,
    table_functions: BTreeSet<TableFunctionReference>,
    stages: BTreeMap<String, StageDependency>,
}

/// Warns that the node reads unsupported references and returns incomplete
/// metadata, so the node runs without state.
fn unsupported_references_dependencies(
    node: &dyn InternalDbtNodeAttributes,
    refs: &BTreeSet<String>,
) -> CollectedViewQueryDependencies {
    let unique_id = node.unique_id();
    let refs = refs
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    emit_warn_log_message(
        ErrorCode::StateServiceWarn,
        format!(
            "Model {unique_id} reads from {refs}, stage(s) or table-valued function(s) that dbt State does not currently support, so they cannot be checked for updates. To let dbt State check for updates, read them through a view declared as a dbt source with loaded_at_field or loaded_at_query. See https://docs.getdbt.com/reference/resource-configs/freshness?version=2#using-loaded_at_query"
        ),
    );
    record_submit_skipped(node, "unsupported references");
    CollectedViewQueryDependencies::incomplete()
}

fn parse_sql_relations_for_run_cache(
    ctx: &TaskRunnerCtx,
    sql: &str,
    default_catalog: &str,
    default_schema: &str,
    quoted_name_ignore_case: bool,
) -> FsResult<ParsedSqlRelations> {
    let Some(adapter) = ctx.env.get_adapter_ref() else {
        return Ok(ParsedSqlRelations::default());
    };
    let type_ops = adapter.engine().type_ops().as_ref();
    let sources_extractor = ctx.inner.sources_extractor.as_ref();
    parse_sql_relations_for_adapter(
        ctx.default_adapter_type(),
        sql,
        default_catalog,
        default_schema,
        quoted_name_ignore_case,
        sources_extractor,
        type_ops,
    )
}

fn parse_sql_relations_for_adapter(
    adapter_type: AdapterType,
    sql: &str,
    default_catalog: &str,
    default_schema: &str,
    quoted_name_ignore_case: bool,
    sources_extractor: &dyn SourcesExtractor,
    type_ops: &dyn TypeOps,
) -> FsResult<ParsedSqlRelations> {
    let upstreams = match sources_extractor.extract_upstreams(
        adapter_type,
        sql,
        default_catalog,
        default_schema,
        quoted_name_ignore_case,
    ) {
        Ok(upstreams) => upstreams,
        Err(statement_err) => sources_extractor
            .extract_standalone_expression_upstreams(
                adapter_type,
                sql,
                default_catalog,
                default_schema,
                quoted_name_ignore_case,
            )
            .map_err(|expression_err| {
                fs_err!(
                    ErrorCode::Generic,
                    "failed to extract upstreams from SQL as statement or expression: statement parse failed: {statement_err}; expression parse failed: {expression_err}"
                )
            })?,
    };

    relations_from_upstreams(
        adapter_type,
        upstreams,
        default_catalog,
        default_schema,
        type_ops,
    )
}

fn extract_standalone_expression_upstreams_for_run_cache(
    adapter_type: AdapterType,
    sql: &str,
    default_catalog: &str,
    default_schema: &str,
    quoted_name_ignore_case: bool,
    sources_extractor: &dyn SourcesExtractor,
) -> FsResult<ExtractedUpstreams> {
    sources_extractor
        .extract_standalone_expression_upstreams(
            adapter_type,
            sql,
            default_catalog,
            default_schema,
            quoted_name_ignore_case,
        )
        .map_err(|e| {
            fs_err!(
                ErrorCode::Generic,
                "failed to extract upstreams from SQL: {e}"
            )
        })
}

/// Unqualified stage names are qualified with `default_catalog` and
/// `default_schema`, the defaults the request sends, so they match the ones
/// the dbt State service extracts from the SQL.
fn relations_from_upstreams(
    adapter_type: AdapterType,
    upstreams: ExtractedUpstreams,
    default_catalog: &str,
    default_schema: &str,
    type_ops: &dyn TypeOps,
) -> FsResult<ParsedSqlRelations> {
    let mut relations = BTreeMap::new();
    let table_functions = upstreams.table_functions.clone();
    let mut unsupported_references = BTreeSet::new();
    let stages = stage_dependencies(
        adapter_type,
        &upstreams,
        default_catalog,
        default_schema,
        &mut unsupported_references,
    );
    for upstream in upstreams.tables.into_iter() {
        if dbt_state::view_traversal::is_snowflake_stage_reference(adapter_type, &upstream) {
            continue;
        }
        let relation = create_relation(
            adapter_type,
            upstream.catalog().to_string(),
            upstream.schema().to_string(),
            Some(upstream.table().to_string()),
            None,
            quoting_for_upstream(&upstream, type_ops),
        )?;
        // Canonical key so a parser-seen relation collapses against the same
        // upstream surfaced via DAG dependencies (`relation_for_node`) and the
        // deferred-FQN set, regardless of the casing in the compiled SQL.
        let name = relation.semantic_fqn();
        relations.insert(name, relation.into());
    }

    Ok(ParsedSqlRelations {
        relations,
        unsupported_references,
        table_functions,
        stages,
    })
}

fn quoting_for_upstream(
    upstream: &NamedReference<FullyQualifiedName>,
    type_ops: &dyn TypeOps,
) -> ResolvedQuoting {
    ResolvedQuoting {
        database: type_ops.need_quotes_for_ident(upstream.catalog().as_str()),
        schema: type_ops.need_quotes_for_ident(upstream.schema().as_str()),
        identifier: type_ops.need_quotes_for_ident(upstream.table().as_str()) || upstream.is_prefix,
    }
}
// Dialect used when Redshift has enable_case_sensitive_identifier = on. When enabled, Redshift
// folds unquoted identifiers to lowercase and preserves case only when identifiers are quoted,
// which matches sqlglot 'lowercase' strategy.
// https://docs.aws.amazon.com/redshift/latest/dg/r_enable_case_sensitive_identifier.html
const REDSHIFT_CASE_SENSITIVE_NORMALIZATION_DIALECT: &str =
    "redshift, normalization_strategy = lowercase";

pub fn run_cache_dialect(ctx: &TaskRunnerCtx) -> String {
    let adapter_type = ctx.default_adapter_type();
    let redshift_case_sensitivity_enabled = ctx
        .inner
        .run_cache_ctx
        .redshift_case_sensitivity_enabled
        .get()
        .copied()
        .unwrap_or(false);
    if adapter_type == AdapterType::Redshift && redshift_case_sensitivity_enabled {
        REDSHIFT_CASE_SENSITIVE_NORMALIZATION_DIALECT.to_string()
    } else {
        adapter_type.to_string()
    }
}

pub(crate) fn should_honor_service_skip(ctx: &TaskRunnerCtx) -> bool {
    effective_run_cache_service_use_cache(
        &ctx.inner.arg.run_cache_mode,
        ctx.inner.run_cache_ctx.run_cache_service_requested,
    )
}

fn remove_cache_decision_fields(context: &mut SqlRunCacheRequestContext) {
    context.freshness_tolerance_seconds = 0;
    context.lenient_dependencies.clear();
    context.tolerate_nondeterminism = false;
    context.ignore_external_modifications = false;
    context.clone_time_travel_limit = None;
    context.clone_table_properties = None;
}

pub(crate) fn effective_full_refresh(
    cli_full_refresh: bool,
    config_full_refresh: Option<bool>,
) -> bool {
    config_full_refresh.unwrap_or(cli_full_refresh)
}

/// Why a SQL context is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SqlContextPurpose {
    /// A submit asking the service for a decision.
    Decision,
    /// A speculative submit, built from cache reads only.
    Speculative,
    /// Reports an execution afterwards (`RecordExecutions`); asks for no decision.
    ExecutionRecord,
}

/// Whether `model` is rebuilt under full refresh without asking the service.
pub(crate) fn model_takes_full_refresh_bail(cli_full_refresh: bool, model: &DbtModel) -> bool {
    effective_full_refresh(cli_full_refresh, model.deprecated_config.full_refresh)
        && full_refresh_blocks_model_submit(model.materialized())
}

fn full_refresh_blocks_model_submit(materialization: DbtMaterialization) -> bool {
    matches!(
        materialization,
        DbtMaterialization::Incremental
            | DbtMaterialization::MaterializedView
            | DbtMaterialization::MetricView
            | DbtMaterialization::DynamicTable
            | DbtMaterialization::StreamingTable
            | DbtMaterialization::InteractiveTable
    )
}

fn effective_run_cache_service_use_cache(
    run_cache_mode: &RunCacheMode,
    service_requested: bool,
) -> bool {
    run_cache_mode.use_cache()
        || (service_requested && matches!(run_cache_mode, RunCacheMode::Noop))
}

/// Materializations that are inlined into their consumers and therefore never
/// get a warehouse relation of their own.
pub(crate) fn is_no_op_model_materialization(materialization: DbtMaterialization) -> bool {
    matches!(
        materialization,
        DbtMaterialization::Ephemeral | DbtMaterialization::Inline
    )
}

/// Whether a model is submitted to the dbt State service at all.
///
/// A node is submitted iff its materialization is table-like or view-like,
/// which rejects exactly `ephemeral` and `semantic_view`. The `inline`
/// materialization (inline SQL compilation) is likewise never submitted.
fn is_submittable_model_materialization(materialization: &DbtMaterialization) -> bool {
    !matches!(materialization, DbtMaterialization::Inline)
        && materialization::is_submittable(&materialization.to_string())
}

fn record_service_decision(
    unique_id: &str,
    response: &SubmitSqlResponse,
    freshness_tolerance_seconds: i64,
    honor_skip: bool,
) -> RunCacheServiceDecision {
    match response.response.as_ref() {
        Some(submit_sql_response::Response::ReadyToExecute(response)) => {
            let request_id = response.request_id.clone();
            emit_trace_log_message(|| {
                format!(
                    "dbt State service decision: ready to execute (node {unique_id}, request_id {request_id})"
                )
            });
            RunCacheServiceDecision::execute_with_confirmation(response.request_id.clone(), false)
        }
        Some(submit_sql_response::Response::SkipExecution(response)) => {
            if !honor_skip {
                emit_trace_log_message(|| {
                    format!(
                        "dbt State service decision: skip ignored in write-only mode for node {unique_id}; executing normally"
                    )
                });
                return RunCacheServiceDecision::execute_without_confirmation();
            }

            emit_trace_log_message(|| {
                format!("dbt State service decision: skip execution for node {unique_id}")
            });
            // For data tests, parse the cached result out of the service's
            // `execution_results` so the dispatcher in `runnable/mod.rs` can
            // replace the generic `ReusedNoChanges` status with a test-shaped
            // verdict and a NO-OP-marked stat.
            let is_test = unique_id.starts_with("test.");
            let cached_test_result = if is_test {
                parse_cached_test_execution_result(response)
            } else {
                None
            };
            if is_test && cached_test_result.is_none() {
                emit_trace_log_message(|| {
                    format!(
                        "dbt State service data test skip ignored because no cached test result was returned for node {unique_id}; executing normally"
                    )
                });
                return RunCacheServiceDecision::execute_without_confirmation();
            }
            let status = if is_test {
                NodeStatus::ReusedNoChanges("No new changes on any upstreams".to_string())
            } else {
                skip_node_status_from_response(response, freshness_tolerance_seconds)
            };
            RunCacheServiceDecision::Skip {
                status,
                sao_stored_hash: None,
                cached_test_result,
                execution_id: (!response.execution_id.is_empty())
                    .then(|| response.execution_id.clone()),
            }
        }
        Some(submit_sql_response::Response::ReadyToClone(response)) => {
            if honor_skip {
                let request_id = response.request_id.clone();
                let clone_source = response.clone_source.clone();
                let clone_target = response.clone_target.clone();
                emit_trace_log_message(|| {
                    format!(
                        "dbt State service decision: ready to clone (node {unique_id}, request_id {request_id}, clone_source {clone_source}, clone_target {clone_target})"
                    )
                });
                RunCacheServiceDecision::Clone {
                    clone: RunCacheCloneDecision::from_response(
                        response,
                        freshness_tolerance_seconds,
                    ),
                }
            } else {
                let request_id = response.request_id.clone();
                emit_trace_log_message(|| {
                    format!(
                        "dbt State service decision: clone ignored in write-only mode (node {unique_id}, request_id {request_id}); executing normally"
                    )
                });
                RunCacheServiceDecision::execute_with_confirmation(
                    response.request_id.clone(),
                    true,
                )
            }
        }
        None => {
            emit_trace_log_message(|| {
                format!(
                    "dbt State service decision: empty response ignored for node {unique_id}; executing normally"
                )
            });
            RunCacheServiceDecision::execute_without_confirmation()
        }
    }
}

/// Extract the service-side explain decision id from a submit response.
pub(crate) fn execution_decision_id_from_response(response: &SubmitSqlResponse) -> Option<String> {
    match response.response.as_ref()? {
        submit_sql_response::Response::ReadyToExecute(response) => {
            response.execution_decision_id.clone()
        }
        submit_sql_response::Response::SkipExecution(response) => {
            response.execution_decision_id.clone()
        }
        submit_sql_response::Response::ReadyToClone(response) => {
            response.execution_decision_id.clone()
        }
    }
}

/// Map a `SkipExecutionResponse` to the [`NodeStatus`] used for downstream
/// reporting. When the service admitted a candidate despite at least one
/// upstream having changed (`explained_decision.is_stale == true`), emit
/// [`NodeStatus::ReusedStillFresh`] so the terminal/run_results message
/// reads "New changes detected..." instead of "No new changes on any
/// upstreams".
///
/// `freshness_tolerance_seconds` is the same value Fusion sent in the request,
/// echoed locally to fill the formatter's `lag_tolerance` slot. The "last updated"
/// magnitude is not visible to Fusion (only the service sees the cached-side
/// per-dep timestamps), so it is reported as 0.
fn skip_node_status_from_response(
    response: &SkipExecutionResponse,
    freshness_tolerance_seconds: i64,
) -> NodeStatus {
    let is_stale = response
        .explained_decision
        .as_ref()
        .map(|d| d.is_stale)
        .unwrap_or(false);
    if !is_stale {
        return NodeStatus::ReusedNoChanges("No new changes on any upstreams".to_string());
    }

    let tolerance_secs = freshness_tolerance_seconds.max(0) as u64;
    let message = format!(
        "New changes detected within lag tolerance of {}",
        humantime::format_duration(std::time::Duration::from_secs(tolerance_secs)),
    );
    NodeStatus::ReusedStillFresh(message, tolerance_secs, 0)
}

/// If `is_dev_cloned` and the service decided Skip, rewrite the status to a
/// structured clone-from-cache cache reason so run_results matches the dbt-core
/// plugin (`run_cache.py:_process_query_cache_response`).
fn relabel_skip_for_dev_cloned_node(
    is_dev_cloned: bool,
    decision: RunCacheServiceDecision,
) -> RunCacheServiceDecision {
    let RunCacheServiceDecision::Skip {
        status,
        sao_stored_hash,
        cached_test_result,
        execution_id,
    } = decision
    else {
        return decision;
    };
    if !is_dev_cloned {
        return RunCacheServiceDecision::Skip {
            status,
            sao_stored_hash,
            cached_test_result,
            execution_id,
        };
    }
    let relabelled = match status {
        NodeStatus::ReusedNoChanges(_) => NodeStatus::ReusedCloned(None),
        NodeStatus::ReusedStillFresh(_, tolerance_secs, _) => {
            NodeStatus::ReusedCloned(Some(tolerance_secs))
        }
        other => other,
    };
    RunCacheServiceDecision::Skip {
        status: relabelled,
        sao_stored_hash,
        cached_test_result,
        execution_id,
    }
}

fn record_unsupported_node(node: &dyn InternalDbtNodeAttributes, reason: &'static str) {
    let unique_id = node.unique_id();
    emit_trace_log_message(|| {
        format!("dbt State service submit skipped for node {unique_id}: {reason}")
    });
}

fn record_submit_skipped(node: &dyn InternalDbtNodeAttributes, reason: &'static str) {
    let unique_id = node.unique_id();
    emit_trace_log_message(|| {
        format!("dbt State service submit skipped for node {unique_id}: {reason}")
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use dbt_adapter::metadata::CatalogAndSchema;
    use dbt_adapter::time_machine::{
        EventReplayer, args_freshness_with_overrides, get_or_init_recording, get_or_init_replayer,
        reset_time_machine_globals, with_time_machine_metadata_wrapper,
    };
    use dbt_adapter::{Adapter, AdapterStore};
    use dbt_common::path::DbtPath;
    use dbt_schemas::schemas::common::FreshnessDefinition;
    use dbt_schemas::state::ProfileAdapter;
    use dbt_state::telemetry::SharedEventOrder;
    use indexmap::IndexMap;
    use std::any::Any;
    use std::collections::VecDeque;
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::Mutex;

    use crate::RunTasksArgs;
    use crate::context::{ExtendedCtx, RunCacheCtx, TaskRunnerCtxInner};
    use arrow::array::RecordBatch;
    use arrow_schema::{DataType, Field, Schema, SchemaRef};
    use chrono::TimeZone;
    use dbt_adapter::metadata::{RelationSchemaPair, RelationVec, ViewDefinitionFetchResult};

    static TIME_MACHINE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    use dbt_adapter::sql_types::DefaultTypeOps;
    use dbt_adapter_core::ExecutionPhase;
    use dbt_common::AsyncAdapterResult;
    use dbt_common::cancellation::never_cancels;
    use dbt_common::collections::SccHashMap;
    use dbt_common::io_args::RunCacheMode;
    use dbt_common::sources_extractor::SourcesExtractor;
    use dbt_common::{CompiledSpans, MacroSpan};
    use dbt_dag::schedule::Schedule;
    use dbt_frontend_common::FullyQualifiedName;
    use dbt_frontend_common::error::{
        CodeLocation, ErrorCode as FrontendErrorCode, FrontendError, FrontendResult,
    };
    use dbt_frontend_common::named_reference::NamedReference;
    use dbt_frontend_common::span::ReclassifySpan;
    use dbt_frontend_common::stage_ref::StageReference;
    use dbt_jinja_utils::jinja_environment::JinjaEnv;
    use dbt_jinja_utils::listener::DefaultRenderingEventListenerFactory;
    use dbt_jinja_utils::phases::NodeAdapterGlobals;
    use dbt_schema_store::mock_store::{MockDataStore, MockSchemaStore};
    use dbt_schemas::schemas::Nodes;
    use dbt_schemas::schemas::common::{FreshnessPeriod, ResolvedQuoting, UpdatesOn};
    use dbt_schemas::schemas::legacy_catalog::{CatalogTable, ColumnMetadata};
    use dbt_schemas::schemas::macros::DbtMacro;
    use dbt_schemas::schemas::profiles::{Execute, SnowflakeDbConfig};
    use dbt_schemas::schemas::properties::{DataTestState, ModelFreshness, ModelState};
    use dbt_schemas::schemas::relations::DEFAULT_RESOLVED_QUOTING;
    use dbt_schemas::schemas::relations::base::RelationPattern;
    use dbt_schemas::state::{
        DbtProfile, DbtRuntimeConfig, DummyNodeResolverTracker, Macros, Operations, ResolverState,
    };
    use dbt_state::metadata_cache::RunCacheMetadataCache;
    use dbt_state::proto::query_cache::{
        ConfirmExecutionResponse, ExtractTableReferencesRequest, ExtractTableReferencesResponse,
        ReadyToCloneResponse, ReadyToExecuteResponse, ReadyToExecuteUntrackedResponse,
        RecordExecutionsRequest, RecordExecutionsResponse, SqlTableReferences,
        SubmitSqlSpeculativeResponse, TableReference, UndecidedResponse, execution_record,
    };
    use dbt_state::service_client::{
        ClientVersionStatus, RunCacheServiceClient, RunCacheServiceError,
    };
    use dbt_state::service_config::RunCacheServiceConfig;
    use dbt_state::view_traversal::ViewDefinitionTraverser;

    fn model_with_state(state: ModelState) -> DbtModel {
        let mut model = DbtModel::default();
        model.__common_attr__.unique_id = "model.test.orders".to_string();
        model.__model_attr__.state = Some(state);
        model
    }

    /// A model in `db.analytics` whose `state:` config sets `compare_selected_columns`
    /// to `flag`.
    fn model_comparing_selected_columns(
        unique_id: &str,
        materialized: DbtMaterialization,
        flag: bool,
    ) -> DbtModel {
        let mut model = model_with_state(ModelState {
            lag_tolerance: None,
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns: Some(flag),
            enabled: None,
        });
        model.__common_attr__.unique_id = unique_id.to_string();
        model.__common_attr__.language = Some("sql".to_string());
        model.__base_attr__.database = "db".to_string();
        model.__base_attr__.schema = "analytics".to_string();
        model.__base_attr__.alias = unique_id
            .rsplit('.')
            .next()
            .unwrap_or(unique_id)
            .to_string();
        model.__base_attr__.materialized = materialized;
        model
    }

    #[dbt_runtime::test]
    async fn tables_carry_dependency_kinds_when_flag_on() {
        let cases = [
            ("model.test.flag_on", DbtMaterialization::Table, true, false),
            (
                "model.test.flag_off",
                DbtMaterialization::Table,
                false,
                false,
            ),
            (
                "model.test.view_flag_on",
                DbtMaterialization::View,
                true,
                true,
            ),
        ];
        let mut nodes = Nodes::default();
        for (unique_id, materialized, flag, _) in &cases {
            nodes.models.insert(
                unique_id.to_string(),
                Arc::new(model_comparing_selected_columns(
                    unique_id,
                    materialized.clone(),
                    *flag,
                )),
            );
        }
        let ctx = test_task_runner_ctx_with_nodes(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(EmptySourcesExtractor),
            nodes,
            cases.iter().map(|(id, ..)| id.to_string()).collect(),
        );
        let kinds = dependency_kinds_by_fqn(&ctx).clone();

        for (unique_id, _, flag, is_view) in cases {
            let node = ctx.nodes().get_node(unique_id).expect("node");
            let (target, _) = relation_for_node(node).expect("relation");
            ctx.inner
                .run_cache_ctx
                .run_cache_metadata
                .insert_last_modified_epoch(target.clone(), Some(1));
            for purpose in [
                SqlContextPurpose::Decision,
                SqlContextPurpose::ExecutionRecord,
            ] {
                let built =
                    build_sql_context(&ctx, node, "select 1".to_string(), is_view, false, purpose)
                        .await
                        .expect("context");
                let request = built.request;
                assert_eq!(
                    request.compare_selected_columns,
                    flag && !is_view,
                    "{unique_id}"
                );
                assert_eq!(request.tables.len(), 1, "{unique_id}: the target only");
                for table in &request.tables {
                    let expected = if flag && !is_view {
                        kinds
                            .get(&table.name)
                            .copied()
                            .unwrap_or(DependencyKind::Unknown)
                    } else {
                        DependencyKind::Unknown
                    };
                    assert_eq!(table.kind, expected as i32, "{unique_id}: {}", table.name);
                }
                if flag && !is_view {
                    assert_eq!(
                        request.tables[0].kind,
                        DependencyKind::Model as i32,
                        "the flagged model's own target is a model"
                    );
                }
            }
        }
    }

    /// Seeds resolve with materialized: Table (see resolve_seeds.rs).
    fn make_seed() -> DbtSeed {
        let mut seed = DbtSeed::default();
        seed.__base_attr__.materialized = DbtMaterialization::Table;
        seed
    }

    #[test]
    fn state_explain_node_info_identifies_incremental_model() {
        let model = state_explain_model(DbtMaterialization::Incremental);

        let info = state_explain_node_info_for_parts(AdapterType::Postgres, true, &model);

        assert_eq!(info.node_resource_type, "model");
        assert_eq!(info.fqn, "\"analytics\".\"marts\".\"orders\"");
        assert!(!info.is_view);
        assert!(info.is_table);
        assert!(info.is_incremental_or_snapshot);
        assert!(info.is_full_refresh);
    }

    #[test]
    fn state_explain_node_info_reports_ephemeral_without_a_relation() {
        let model = state_explain_model(DbtMaterialization::Ephemeral);

        let info = state_explain_node_info_for_parts(AdapterType::Postgres, false, &model);

        assert!(info.is_ephemeral);
        assert!(!info.is_table);
        assert!(!info.is_view);
        // Ephemeral models are inlined into their consumers, so naming a
        // warehouse relation for them would name a table that cannot exist.
        assert!(info.fqn.is_empty());
    }

    #[test]
    fn adapter_specific_materializations_get_the_custom_dependency_fallbacks() {
        // These dispatch to adapter-internal macros, so a dispatch-only check
        // reports them as built-in. Their compiled code is not necessarily a
        // plain query though, so they must still get the manifest and
        // parse-error fallbacks that guard dependency collection — otherwise
        // an empty or unparseable body silently yields no upstreams.
        let resolver = MaterializationResolver::new(&BTreeMap::new(), "jaffle_shop");

        for materialization in [
            DbtMaterialization::DynamicTable,
            DbtMaterialization::MetricView,
            DbtMaterialization::StreamingTable,
        ] {
            let model = make_model(
                "model.test.orders",
                "db",
                "dbt_test",
                "orders",
                materialization.clone(),
            );
            assert!(
                node_uses_custom_materialization(model.as_ref(), &resolver),
                "{materialization} should take the custom-materialization fallbacks"
            );
        }

        for materialization in [DbtMaterialization::Table, DbtMaterialization::Incremental] {
            let model = make_model(
                "model.test.orders",
                "db",
                "dbt_test",
                "orders",
                materialization.clone(),
            );
            assert!(
                !node_uses_custom_materialization(model.as_ref(), &resolver),
                "{materialization} compiles to a real query and needs no fallback"
            );
        }
    }

    #[test]
    fn state_explain_node_info_reports_inline_without_a_relation() {
        // `inline` is not one of the names the table/view classification knows,
        // and that classification is exclusion-based, so it must not fall
        // through and report an inline model as a table.
        let model = state_explain_model(DbtMaterialization::Inline);

        let info = state_explain_node_info_for_parts(AdapterType::Postgres, false, &model);

        assert!(info.is_ephemeral);
        assert!(!info.is_table);
        assert!(!info.is_view);
        assert!(info.fqn.is_empty());
    }

    #[test]
    fn state_explain_node_info_identifies_seed_and_snapshot() {
        let seed = state_explain_seed();
        let snapshot = state_explain_snapshot();

        let seed_info = state_explain_node_info_for_parts(AdapterType::Postgres, true, &seed);
        let snapshot_info =
            state_explain_node_info_for_parts(AdapterType::Postgres, false, &snapshot);

        assert_eq!(seed_info.node_resource_type, "seed");
        assert!(seed_info.is_table);
        assert!(!seed_info.is_incremental_or_snapshot);
        assert!(!seed_info.is_full_refresh);
        assert_eq!(snapshot_info.node_resource_type, "snapshot");
        assert!(snapshot_info.is_incremental_or_snapshot);
    }

    #[test]
    fn ready_to_execute_confirms_after_execution() {
        assert_eq!(
            record_service_decision("model.test.orders", &ready_to_execute_response(), 0, true),
            RunCacheServiceDecision::Execute {
                after_success: RunCacheAfterSuccess::Confirm(RunCacheExecutionConfirmation {
                    request_id: "execute-request".to_string(),
                    failed_to_clone: false,
                    execution_results: None,
                    execution_runtime_ms: None,
                }),
                sao_guard: None
            }
        );
    }

    #[test]
    fn groups_snowflake_relations_by_resolved_case_not_raw_case() {
        // Two relations that dbt_project.yml would produce with different casing for
        // the *same* physical Snowflake schema/database (unquoted identifiers, so
        // Snowflake itself stores/reports them uppercase in INFORMATION_SCHEMA.TABLES).
        // They must land in the same (database, schema) bucket, otherwise the
        // schema-level freshness dump built from these groups uses a schema string
        // that can't match INFORMATION_SCHEMA's stored casing (see
        // dbt-state-snowflake-schema-case-bug.md).
        let unquoted = ResolvedQuoting {
            database: false,
            schema: false,
            identifier: false,
        };

        let relation_lower = create_relation(
            AdapterType::Snowflake,
            "analytics_dev".to_string(),
            "c24_data_quality_prod".to_string(),
            Some("orders".to_string()),
            None,
            unquoted,
        )
        .unwrap();
        let relation_upper = create_relation(
            AdapterType::Snowflake,
            "ANALYTICS_DEV".to_string(),
            "C24_DATA_QUALITY_PROD".to_string(),
            Some("customers".to_string()),
            None,
            unquoted,
        )
        .unwrap();

        let mut relations: BTreeMap<String, Arc<dyn BaseRelation>> = BTreeMap::new();
        relations.insert("model.test.orders".to_string(), relation_lower.into());
        relations.insert("model.test.customers".to_string(), relation_upper.into());

        let grouped = group_relations_by_database_and_schema(&relations);

        assert_eq!(
            grouped.len(),
            1,
            "relations differing only by unquoted-identifier casing must be grouped \
             together, since Snowflake resolves them to the same physical schema; \
             mirrors the dbt-core plugin's prefetch_last_modified_epochs, which \
             normalizes each raw_fqn via self._to_fqn() (sqlglot normalize_identifiers \
             + quote_identifiers) before adding its schema to schemas_by_catalog"
        );
        let ((db, schema), group) = grouped.iter().next().unwrap();
        assert_eq!(db.as_deref(), Some("ANALYTICS_DEV"));
        assert_eq!(schema.as_deref(), Some("C24_DATA_QUALITY_PROD"));
        assert_eq!(group.len(), 2);
    }

    #[test]
    fn skip_response_carries_execution_id() {
        let mut response = skip_execution_response();
        let Some(submit_sql_response::Response::SkipExecution(skip)) = response.response.as_mut()
        else {
            panic!("expected skip response");
        };
        skip.execution_id = "exec-1".to_string();
        let decision = record_service_decision("model.test.orders", &response, 0, true);
        let RunCacheServiceDecision::Skip { execution_id, .. } = &decision else {
            panic!("expected skip, got {decision:?}");
        };
        assert_eq!(execution_id.as_deref(), Some("exec-1"));
        let RunCacheServiceDecision::Skip { execution_id, .. } =
            relabel_skip_for_dev_cloned_node(true, decision)
        else {
            panic!("expected skip");
        };
        assert_eq!(execution_id.as_deref(), Some("exec-1"));
    }

    #[test]
    fn skip_response_is_honored_in_read_write_mode() {
        assert!(matches!(
            record_service_decision("model.test.orders", &skip_execution_response(), 0, true),
            RunCacheServiceDecision::Skip {
                status: NodeStatus::ReusedNoChanges(_),
                sao_stored_hash: None,
                cached_test_result: None,
                execution_id: None,
            }
        ));
    }

    #[test]
    fn data_test_skip_without_cached_result_executes() {
        assert_eq!(
            record_service_decision(
                "test.test.not_null_orders_order_date.abc123",
                &skip_execution_response(),
                0,
                true,
            ),
            RunCacheServiceDecision::Execute {
                after_success: RunCacheAfterSuccess::None,
                sao_guard: None,
            }
        );
    }

    #[test]
    fn data_test_skip_with_cached_result_is_honored() {
        match record_service_decision(
            "test.test.not_null_orders_order_date.abc123",
            &skip_execution_response_with_test_result(CachedTestExecutionResult {
                failures: 2,
                should_warn: true,
                should_error: false,
            }),
            0,
            true,
        ) {
            RunCacheServiceDecision::Skip {
                status: NodeStatus::ReusedNoChanges(_),
                sao_stored_hash: None,
                cached_test_result: Some(result),
                execution_id: None,
            } => {
                assert_eq!(result.failures, 2);
                assert!(result.should_warn);
                assert!(!result.should_error);
            }
            other => panic!("expected cached data-test skip, got {other:?}"),
        }
    }

    #[test]
    fn data_test_skip_with_incomplete_cached_result_executes() {
        let response = SubmitSqlResponse {
            response: Some(submit_sql_response::Response::SkipExecution(
                SkipExecutionResponse {
                    execution_results: Some(test_execution_results_with_failures_only(0)),
                    ..Default::default()
                },
            )),
        };

        assert_eq!(
            record_service_decision(
                "test.test.not_null_orders_order_date.abc123",
                &response,
                0,
                true,
            ),
            RunCacheServiceDecision::Execute {
                after_success: RunCacheAfterSuccess::None,
                sao_guard: None,
            }
        );
    }

    #[test]
    fn stale_data_test_skip_with_cached_result_reports_no_changes() {
        let response = SubmitSqlResponse {
            response: Some(submit_sql_response::Response::SkipExecution(
                SkipExecutionResponse {
                    explained_decision: Some(ExplainedDecision {
                        is_stale: true,
                        ..Default::default()
                    }),
                    execution_results: Some(build_test_execution_results_struct(
                        CachedTestExecutionResult {
                            failures: 0,
                            should_warn: false,
                            should_error: false,
                        },
                    )),
                    ..Default::default()
                },
            )),
        };

        assert!(matches!(
            record_service_decision(
                "test.test.not_null_orders_order_date.abc123",
                &response,
                3600,
                true,
            ),
            RunCacheServiceDecision::Skip {
                status: NodeStatus::ReusedNoChanges(_),
                sao_stored_hash: None,
                cached_test_result: Some(CachedTestExecutionResult {
                    failures: 0,
                    should_warn: false,
                    should_error: false,
                }),

                execution_id: None,
            }
        ));
    }

    #[test]
    fn stale_skip_response_emits_still_fresh_with_message() {
        let response = SubmitSqlResponse {
            response: Some(submit_sql_response::Response::SkipExecution(
                SkipExecutionResponse {
                    explained_decision: Some(ExplainedDecision {
                        is_stale: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )),
        };
        match record_service_decision("model.test.orders", &response, 3600, true) {
            RunCacheServiceDecision::Skip {
                status: NodeStatus::ReusedStillFresh(message, tolerance, _),
                sao_stored_hash: None,
                cached_test_result: None,
                execution_id: None,
            } => {
                assert!(
                    message.contains("New changes detected"),
                    "message did not advertise stale-skip: {message}"
                );
                assert_eq!(tolerance, 3600);
            }
            other => panic!("expected ReusedStillFresh, got {other:?}"),
        }
    }

    #[test]
    fn relabel_skip_for_dev_cloned_node_rewrites_still_fresh_to_clone_still_fresh() {
        let original = RunCacheServiceDecision::Skip {
            status: NodeStatus::ReusedStillFresh(
                "New changes detected within lag tolerance of 1h".to_string(),
                3600,
                42,
            ),
            sao_stored_hash: None,
            cached_test_result: None,
            execution_id: None,
        };

        match relabel_skip_for_dev_cloned_node(true, original) {
            RunCacheServiceDecision::Skip {
                status: NodeStatus::ReusedCloned(Some(tolerance)),
                ..
            } => {
                assert_eq!(tolerance, 3600);
            }
            other => panic!("expected ReusedCloned(Some(_)), got {other:?}"),
        }
    }

    #[test]
    fn relabel_skip_for_dev_cloned_node_rewrites_reused_no_changes_to_clone() {
        let original = RunCacheServiceDecision::Skip {
            status: NodeStatus::ReusedNoChanges("No new changes on any upstreams".to_string()),
            sao_stored_hash: None,
            cached_test_result: None,
            execution_id: None,
        };

        match relabel_skip_for_dev_cloned_node(true, original) {
            RunCacheServiceDecision::Skip {
                status: NodeStatus::ReusedCloned(None),
                ..
            } => {}
            other => panic!("expected ReusedCloned(None), got {other:?}"),
        }
    }

    #[test]
    fn relabel_skip_for_dev_cloned_node_passes_through_when_not_dev_cloned() {
        let make = || RunCacheServiceDecision::Skip {
            status: NodeStatus::ReusedNoChanges("No new changes on any upstreams".to_string()),
            sao_stored_hash: None,
            cached_test_result: None,
            execution_id: None,
        };
        let relabelled = relabel_skip_for_dev_cloned_node(false, make());
        assert_eq!(relabelled, make());
    }

    #[test]
    fn relabel_skip_for_dev_cloned_node_passes_through_non_skip_decision() {
        let make = || RunCacheServiceDecision::Execute {
            after_success: RunCacheAfterSuccess::None,
            sao_guard: None,
        };
        let relabelled = relabel_skip_for_dev_cloned_node(true, make());
        assert_eq!(relabelled, make());
    }

    #[test]
    fn skip_response_is_ignored_in_write_only_mode() {
        assert_eq!(
            record_service_decision("model.test.orders", &skip_execution_response(), 0, false),
            RunCacheServiceDecision::Execute {
                after_success: RunCacheAfterSuccess::None,
                sao_guard: None,
            }
        );
    }

    #[test]
    fn full_refresh_blocks_only_affected_model_materializations() {
        assert!(full_refresh_blocks_model_submit(
            DbtMaterialization::Incremental
        ));
        assert!(full_refresh_blocks_model_submit(
            DbtMaterialization::InteractiveTable
        ));
        assert!(full_refresh_blocks_model_submit(
            DbtMaterialization::MetricView
        ));
        assert!(!full_refresh_blocks_model_submit(DbtMaterialization::View));
        assert!(!full_refresh_blocks_model_submit(DbtMaterialization::Table));
        assert!(!full_refresh_blocks_model_submit(
            DbtMaterialization::Unknown("custom_table".to_string())
        ));
    }

    #[test]
    fn config_derived_table_type_treats_interactive_table_as_never_transient() {
        let mut model = make_model(
            "model.test.orders",
            "db",
            "dbt_test",
            "orders",
            DbtMaterialization::InteractiveTable,
        );
        assert_eq!(
            config_derived_table_type(model.as_ref(), AdapterType::Snowflake),
            Some("INTERACTIVE TABLE".to_string())
        );

        Arc::get_mut(&mut model)
            .unwrap()
            .deprecated_config
            .__warehouse_specific_config__
            .transient = Some(true);
        assert_eq!(
            config_derived_table_type(model.as_ref(), AdapterType::Snowflake),
            Some("INTERACTIVE TABLE".to_string())
        );
    }

    #[test]
    fn config_derived_table_type_seed_defaults_to_transient_on_snowflake() {
        let seed = make_seed();
        assert_eq!(
            config_derived_table_type(&seed, AdapterType::Snowflake),
            Some("TRANSIENT TABLE".to_string())
        );
    }

    #[test]
    fn config_derived_table_type_seed_honors_transient_false() {
        let mut seed = make_seed();
        seed.deprecated_config
            .__warehouse_specific_config__
            .transient = Some(false);
        assert_eq!(
            config_derived_table_type(&seed, AdapterType::Snowflake),
            Some("TABLE".to_string())
        );
    }

    #[test]
    fn no_op_model_materializations_have_no_relation() {
        assert!(is_no_op_model_materialization(
            DbtMaterialization::Ephemeral
        ));
        assert!(is_no_op_model_materialization(DbtMaterialization::Inline));
        assert!(!is_no_op_model_materialization(DbtMaterialization::View));
        assert!(!is_no_op_model_materialization(DbtMaterialization::Table));
    }

    #[test]
    fn only_virtual_materializations_are_not_submitted() {
        // A node is submitted iff it is table-like or view-like, which rejects
        // exactly `ephemeral` and `semantic_view`. `inline` is never submitted
        // either.
        assert!(!is_submittable_model_materialization(
            &DbtMaterialization::Ephemeral
        ));
        assert!(!is_submittable_model_materialization(
            &DbtMaterialization::Inline
        ));
        // There is no `semantic_view` variant; it parses as `Unknown`, which is
        // why the predicate classifies by name rather than by enum variant.
        assert!(!is_submittable_model_materialization(
            &DbtMaterialization::Unknown("semantic_view".to_string())
        ));

        for materialization in [
            DbtMaterialization::View,
            DbtMaterialization::MaterializedView,
            DbtMaterialization::Table,
            DbtMaterialization::Incremental,
            DbtMaterialization::Snapshot,
            DbtMaterialization::DynamicTable,
            DbtMaterialization::MetricView,
            DbtMaterialization::StreamingTable,
            DbtMaterialization::Unknown("custom_table".to_string()),
        ] {
            assert!(
                is_submittable_model_materialization(&materialization),
                "{materialization} should be submitted"
            );
        }
    }

    #[dbt_runtime::test]
    async fn custom_materialization_submits_compiled_sql_as_custom_execution_type() {
        let client = Arc::new(RecordingRunCacheClient::default());
        let ctx = test_task_runner_ctx(Some(
            client.clone() as dbt_state::service_client::SharedRunCacheServiceClient
        ));
        let model = make_model(
            "model.test.user_name_only_model",
            "db",
            "dbt_test",
            "user_name_only_model",
            DbtMaterialization::Unknown("custom_table".to_string()),
        );

        let decision = run_cache_service_before_execution(
            &ctx,
            model.as_ref(),
            &task_result_with_sql("'alice'"),
            None,
        )
        .await;

        assert_eq!(
            client.submitted_sql(),
            vec!["'alice'".to_string()],
            "custom materializations should mirror dbt-core/query-cache by submitting compiled model SQL"
        );
        assert_eq!(
            client.submitted_execution_types(),
            vec![dbt_state::proto::query_cache::ModelExecutionType::DbtCustom as i32],
            "custom materializations should be marked DBT_CUSTOM"
        );
        assert!(matches!(
            decision,
            RunCacheServiceDecision::Execute {
                after_success: RunCacheAfterSuccess::Confirm(_),
                sao_guard: None,
            }
        ));
    }

    #[dbt_runtime::test]
    async fn custom_materialization_submits_compiled_sql_during_full_refresh() {
        let client = Arc::new(RecordingRunCacheClient::default());
        let ctx = test_task_runner_ctx_with_mode_and_full_refresh(
            Some(client.clone() as dbt_state::service_client::SharedRunCacheServiceClient),
            RunCacheMode::ReadWrite,
            true,
        );
        let model = make_model(
            "model.test.user_name_only_model",
            "db",
            "dbt_test",
            "user_name_only_model",
            DbtMaterialization::Unknown("custom_table".to_string()),
        );

        let decision = run_cache_service_before_execution(
            &ctx,
            model.as_ref(),
            &task_result_with_sql("'alice'"),
            None,
        )
        .await;

        assert_eq!(client.submitted_sql(), vec!["'alice'".to_string()]);
        assert!(matches!(
            decision,
            RunCacheServiceDecision::Execute {
                after_success: RunCacheAfterSuccess::Confirm(_),
                sao_guard: None,
            }
        ));
    }

    #[dbt_runtime::test]
    async fn state_disabled_node_and_downstream_are_not_submitted() {
        let client = Arc::new(RecordingRunCacheClient::default());
        let mut upstream = DbtModel::clone(&make_model(
            "model.test.up",
            "db",
            "analytics",
            "up",
            DbtMaterialization::Table,
        ));
        upstream.__model_attr__.state = Some(dbt_yaml::from_str("enabled: false").unwrap());
        let mut downstream = DbtModel::clone(&make_model(
            "model.test.down",
            "db",
            "analytics",
            "down",
            DbtMaterialization::Table,
        ));
        downstream.__base_attr__.depends_on.nodes = vec!["model.test.up".to_string()];
        downstream.__model_attr__.state = Some(dbt_yaml::from_str("enabled: true").unwrap());
        let mut nodes = Nodes::default();
        nodes
            .models
            .insert("model.test.up".to_string(), Arc::new(upstream.clone()));
        nodes
            .models
            .insert("model.test.down".to_string(), Arc::new(downstream.clone()));
        let ctx = test_task_runner_ctx_with_nodes(
            Some(client.clone() as dbt_state::service_client::SharedRunCacheServiceClient),
            RunCacheMode::ReadWrite,
            false,
            Arc::new(EmptySourcesExtractor),
            nodes,
            ["model.test.up", "model.test.down"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        );
        assert_eq!(ctx.inner.run_cache_ctx.state_disabled_by.len(), 2);

        for model in [&upstream, &downstream] {
            let decision = run_cache_service_before_execution(
                &ctx,
                model,
                &task_result_with_sql("select 1"),
                None,
            )
            .await;
            assert!(
                matches!(
                    decision,
                    RunCacheServiceDecision::Execute {
                        after_success: RunCacheAfterSuccess::InvalidateFreshness,
                        sao_guard: None,
                    }
                ),
                "expected execute-and-invalidate decision, got {decision:?}"
            );
        }
        assert_eq!(client.submitted_count(), 0);
    }

    #[dbt_runtime::test]
    async fn full_refresh_microbatch_without_window_invalidates_instead_of_recording() {
        let client = Arc::new(RecordingRunCacheClient::default());
        let ctx = test_task_runner_ctx_with_mode_and_full_refresh(
            Some(client.clone() as dbt_state::service_client::SharedRunCacheServiceClient),
            RunCacheMode::ReadWrite,
            true,
        );
        let mut model = DbtModel::default();
        model.__common_attr__.unique_id = "model.test.user_name_model".to_string();
        model.__common_attr__.language = Some("sql".to_string());
        model.__base_attr__.database = "db".to_string();
        model.__base_attr__.schema = "dbt_test".to_string();
        model.__base_attr__.alias = "user_name_model".to_string();
        model.__base_attr__.materialized = DbtMaterialization::Incremental;
        model.__model_attr__.incremental_strategy =
            Some(dbt_schemas::schemas::common::DbtIncrementalStrategy::Microbatch);
        let model = Arc::new(model);

        let decision = run_cache_service_before_execution(
            &ctx,
            model.as_ref(),
            &task_result_with_sql("select 'alice' as first_name"),
            None,
        )
        .await;

        // Full refresh alone would be recorded, but an unresolved window leaves
        // nothing sound to write down: invalidate only, never record.
        assert!(
            matches!(
                decision,
                RunCacheServiceDecision::Execute {
                    after_success: RunCacheAfterSuccess::InvalidateFreshness,
                    sao_guard: None,
                }
            ),
            "expected execute-and-invalidate decision, got {decision:?}"
        );
        assert_eq!(client.submitted_count(), 0);
    }

    #[dbt_runtime::test]
    async fn full_refresh_incremental_model_records_execution_without_a_decision() {
        let client = Arc::new(RecordingRunCacheClient::default());
        let ctx = test_task_runner_ctx_with_mode_and_full_refresh(
            Some(client.clone() as dbt_state::service_client::SharedRunCacheServiceClient),
            RunCacheMode::ReadWrite,
            true,
        );
        let model = make_model(
            "model.test.user_name_model",
            "db",
            "dbt_test",
            "user_name_model",
            DbtMaterialization::Incremental,
        );

        let decision = run_cache_service_before_execution(
            &ctx,
            model.as_ref(),
            &task_result_with_sql("select 'alice' as first_name"),
            None,
        )
        .await;

        match decision {
            RunCacheServiceDecision::Execute {
                after_success: RunCacheAfterSuccess::Record(record),
                sao_guard: None,
            } => assert!(
                !record.speculative,
                "the record is built from a full snapshot, not a speculative one"
            ),
            other => panic!("expected execute-with-record decision, got {other:?}"),
        }
        assert_eq!(
            client.submitted_count(),
            0,
            "the full-refresh CTAS must never seed a skip or clone decision"
        );
        assert_eq!(client.speculative_submitted_count(), 0);
    }

    #[dbt_runtime::test]
    async fn unresolved_microbatch_window_invalidates_freshness_after_execution() {
        let client = Arc::new(RecordingRunCacheClient::default());
        let ctx = test_task_runner_ctx(Some(
            client.clone() as dbt_state::service_client::SharedRunCacheServiceClient
        ));
        let mut model = DbtModel::default();
        model.__common_attr__.unique_id = "model.test.user_name_model".to_string();
        model.__common_attr__.language = Some("sql".to_string());
        model.__base_attr__.database = "db".to_string();
        model.__base_attr__.schema = "dbt_test".to_string();
        model.__base_attr__.alias = "user_name_model".to_string();
        model.__base_attr__.materialized = DbtMaterialization::Incremental;
        model.__model_attr__.incremental_strategy =
            Some(dbt_schemas::schemas::common::DbtIncrementalStrategy::Microbatch);
        let model = Arc::new(model);

        let decision = run_cache_service_before_execution(
            &ctx,
            model.as_ref(),
            &task_result_with_sql("select 'alice' as first_name"),
            None,
        )
        .await;

        // No sound record is possible without the event-time window, so the
        // rebuild goes unobserved and the cached epoch must not survive it.
        assert!(
            matches!(
                decision,
                RunCacheServiceDecision::Execute {
                    after_success: RunCacheAfterSuccess::InvalidateFreshness,
                    sao_guard: None,
                }
            ),
            "expected execute-and-invalidate decision, got {decision:?}"
        );
        assert_eq!(client.submitted_count(), 0);
    }

    #[dbt_runtime::test]
    async fn custom_materialization_parse_failure_without_manifest_deps_is_incomplete() {
        let ctx = test_task_runner_ctx_with_mode_and_sources_extractor(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(FailingSourcesExtractor),
        );
        let model = make_model(
            "model.test.user_name_only_model",
            "db",
            "dbt_test",
            "user_name_only_model",
            DbtMaterialization::Unknown("custom_table".to_string()),
        );

        let deps = query_dependencies_for_parse_error(
            &ctx,
            model.as_ref(),
            "'alice' from raw.users",
            synthetic_extraction_error(),
        )
        .await
        .expect("custom materialization parse failures should fail open");

        assert!(!deps.metadata_complete);
        assert!(deps.dependencies.is_empty());
        assert!(deps.seen_tables.is_empty());
        assert!(deps.parser_seen_relations.is_empty());
    }

    #[dbt_runtime::test]
    async fn custom_materialization_standalone_expression_parse_failure_is_complete() {
        let ctx = test_task_runner_ctx_with_mode_and_sources_extractor(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(ExpressionOnlySourcesExtractor),
        );
        let model = make_model(
            "model.test.user_name_only_model",
            "db",
            "dbt_test",
            "user_name_only_model",
            DbtMaterialization::Unknown("custom_table".to_string()),
        );

        let deps = query_dependencies_for_parse_error(
            &ctx,
            model.as_ref(),
            "'alice'",
            synthetic_extraction_error(),
        )
        .await
        .expect("expression-only custom materialization SQL should be cacheable");

        assert!(deps.metadata_complete);
        assert!(deps.dependencies.is_empty());
        assert!(deps.seen_tables.is_empty());
        assert!(deps.parser_seen_relations.is_empty());
    }

    #[test]
    fn parse_sql_relations_for_adapter_accepts_standalone_expression() {
        let type_ops = DefaultTypeOps::new(AdapterType::Snowflake);
        let relations = parse_sql_relations_for_adapter(
            AdapterType::Snowflake,
            "(select max(id) from raw.users)",
            "db",
            "dbt_test",
            false,
            &ExpressionOnlySourcesExtractor,
            &type_ops,
        )
        .expect("expression-only SQL should produce run-cache relations")
        .relations;

        assert!(relations.contains_key(&fqn_of("db", "raw", "users")));
    }

    #[dbt_runtime::test]
    async fn custom_materialization_standalone_expression_with_no_upstreams_is_complete() {
        let ctx = test_task_runner_ctx_with_mode_and_sources_extractor(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(EmptySourcesExtractor),
        );
        let model = make_model(
            "model.test.user_name_only_model",
            "db",
            "dbt_test",
            "user_name_only_model",
            DbtMaterialization::Unknown("custom_table".to_string()),
        );

        let deps = query_dependencies_for_parse_error(
            &ctx,
            model.as_ref(),
            "'alice'",
            synthetic_extraction_error(),
        )
        .await
        .expect("expression-only SQL without upstreams should be cacheable");

        assert!(deps.metadata_complete);
        assert!(deps.dependencies.is_empty());
        assert!(deps.seen_tables.is_empty());
        assert!(deps.parser_seen_relations.is_empty());
    }

    #[dbt_runtime::test]
    async fn custom_materialization_bare_relation_reference_falls_back_to_manifest_deps() {
        let mut model = make_model(
            "model.test.copy_target",
            "db",
            "analytics",
            "copy_target",
            DbtMaterialization::Unknown("custom_table".to_string()),
        );
        Arc::make_mut(&mut model)
            .__base_attr__
            .depends_on
            .nodes
            .push("model.test.copy_source".to_string());
        let upstream = make_model(
            "model.test.copy_source",
            "db",
            "analytics",
            "copy_source",
            DbtMaterialization::Table,
        );
        let ctx = test_task_runner_ctx_with_nodes(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(EmptySourcesExtractor),
            nodes_from(vec![model.clone(), upstream], vec![]),
            ["model.test.copy_target".to_string()].into_iter().collect(),
        );

        let deps =
            collect_query_dependencies(&ctx, model.as_ref(), "db.analytics.copy_source", false)
                .await
                .expect("bare relation reference for a custom materialization should be cacheable");

        assert!(
            !deps.metadata_complete || !deps.seen_tables.is_empty(),
            "must not silently report zero dependencies when depends_on.nodes has a real upstream"
        );
        assert!(deps.dependencies.is_empty());
    }

    #[test]
    fn cacheable_manifest_dependency_relations_resolves_only_cacheable_deps() {
        let mut model = make_model(
            "model.test.copy_target",
            "db",
            "analytics",
            "copy_target",
            DbtMaterialization::Unknown("custom_table".to_string()),
        );
        Arc::make_mut(&mut model)
            .__base_attr__
            .depends_on
            .nodes
            .push("model.test.copy_source".to_string());
        Arc::make_mut(&mut model)
            .__base_attr__
            .depends_on
            .nodes
            .push("exposure.test.some_dashboard".to_string());
        let upstream = make_model(
            "model.test.copy_source",
            "db",
            "analytics",
            "copy_source",
            DbtMaterialization::Table,
        );
        let ctx = test_task_runner_ctx_with_nodes(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(EmptySourcesExtractor),
            nodes_from(vec![model.clone(), upstream], vec![]),
            ["model.test.copy_target".to_string()].into_iter().collect(),
        );

        let relations = cacheable_manifest_dependency_relations(&ctx, model.as_ref());

        assert_eq!(relations.len(), 1);
        assert!(relations.contains_key(&fqn_of("db", "analytics", "copy_source")));
    }

    #[dbt_runtime::test]
    async fn custom_materialization_parse_error_expression_empty_falls_back_to_manifest_deps() {
        let mut model = make_model(
            "model.test.copy_target",
            "db",
            "analytics",
            "copy_target",
            DbtMaterialization::Unknown("custom_table".to_string()),
        );
        Arc::make_mut(&mut model)
            .__base_attr__
            .depends_on
            .nodes
            .push("model.test.copy_source".to_string());
        let upstream = make_model(
            "model.test.copy_source",
            "db",
            "analytics",
            "copy_source",
            DbtMaterialization::Table,
        );
        let ctx = test_task_runner_ctx_with_nodes(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(EmptySourcesExtractor),
            nodes_from(vec![model.clone(), upstream], vec![]),
            ["model.test.copy_target".to_string()].into_iter().collect(),
        );

        let deps = query_dependencies_for_parse_error(
            &ctx,
            model.as_ref(),
            "db.analytics.copy_source",
            synthetic_extraction_error(),
        )
        .await
        .expect("bare relation reference for a custom materialization should be cacheable");

        assert!(
            !deps.metadata_complete || !deps.seen_tables.is_empty(),
            "must not silently report zero dependencies when depends_on.nodes has a real upstream"
        );
        assert!(deps.dependencies.is_empty());
    }

    #[dbt_runtime::test]
    async fn custom_materialization_parse_failure_with_manifest_deps_is_incomplete() {
        let mut model = make_model(
            "model.test.user_name_model",
            "db",
            "dbt_test",
            "user_name_model",
            DbtMaterialization::Unknown("custom_table".to_string()),
        );
        Arc::make_mut(&mut model)
            .__base_attr__
            .depends_on
            .nodes
            .push("source.test.raw.users".to_string());
        let source = make_source("source.test.raw.users", "db", "raw", "users");
        let ctx = test_task_runner_ctx_with_nodes(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(FailingSourcesExtractor),
            nodes_from(vec![model.clone()], vec![source]),
            ["model.test.user_name_model".to_string()]
                .into_iter()
                .collect(),
        );

        let deps = query_dependencies_for_parse_error(
            &ctx,
            model.as_ref(),
            "'alice' from raw.users",
            synthetic_extraction_error(),
        )
        .await
        .expect("custom materialization parse failures should fail open");

        assert!(!deps.metadata_complete);
        assert!(deps.dependencies.is_empty());
        assert!(deps.seen_tables.is_empty());
        assert!(deps.parser_seen_relations.is_empty());
    }

    #[dbt_runtime::test]
    async fn built_in_materialization_parse_failure_returns_error() {
        let ctx = test_task_runner_ctx(None);
        let model = make_model(
            "model.test.user_name_model",
            "db",
            "dbt_test",
            "user_name_model",
            DbtMaterialization::Table,
        );

        assert!(
            query_dependencies_for_parse_error(
                &ctx,
                model.as_ref(),
                "'alice'",
                synthetic_extraction_error(),
            )
            .await
            .is_err()
        );
    }

    #[dbt_runtime::test]
    async fn custom_materialization_compiled_sql_honors_dbt_state_skip() {
        let client = Arc::new(RecordingRunCacheClient::with_response(
            skip_execution_response(),
        ));
        let ctx = test_task_runner_ctx(Some(
            client.clone() as dbt_state::service_client::SharedRunCacheServiceClient
        ));
        let model = make_model(
            "model.test.user_name_only_model",
            "db",
            "dbt_test",
            "user_name_only_model",
            DbtMaterialization::Unknown("custom_table".to_string()),
        );

        let decision = run_cache_service_before_execution(
            &ctx,
            model.as_ref(),
            &task_result_with_sql("'alice'"),
            None,
        )
        .await;

        assert_eq!(client.submitted_sql(), vec!["'alice'".to_string()]);
        assert!(matches!(
            decision,
            RunCacheServiceDecision::Skip {
                status: NodeStatus::ReusedNoChanges(_),
                ..
            }
        ));
    }

    #[dbt_runtime::test]
    async fn custom_materialization_compiled_sql_records_in_write_only_mode() {
        let client = Arc::new(RecordingRunCacheClient::default());
        let ctx = test_task_runner_ctx_with_mode(
            Some(client.clone() as dbt_state::service_client::SharedRunCacheServiceClient),
            RunCacheMode::WriteOnly,
        );
        let model = make_model(
            "model.test.user_name_only_model",
            "db",
            "dbt_test",
            "user_name_only_model",
            DbtMaterialization::Unknown("custom_table".to_string()),
        );

        let decision = run_cache_service_before_execution(
            &ctx,
            model.as_ref(),
            &task_result_with_sql("'alice'"),
            None,
        )
        .await;

        assert_eq!(
            client.submitted_sql(),
            Vec::<String>::new(),
            "write-only custom materializations must prepare a record without asking for a service decision"
        );
        assert!(matches!(
            decision,
            RunCacheServiceDecision::Execute {
                after_success: RunCacheAfterSuccess::Record(_),
                sao_guard: None,
            }
        ));
    }

    #[dbt_runtime::test]
    async fn confirm_without_confirmation_does_not_refresh_final_metadata() {
        let ctx = test_task_runner_ctx(None);
        let model = make_model(
            "model.test.user_name_model",
            "db",
            "dbt_test",
            "user_name_model",
            DbtMaterialization::Table,
        );
        let target_fqn = fqn_of("db", "dbt_test", "user_name_model");
        ctx.inner
            .run_cache_ctx
            .run_cache_metadata
            .insert_last_modified_epoch(&target_fqn, Some(7));
        ctx.inner
            .run_cache_ctx
            .heuristic_clock
            .set(HeuristicClock {
                start_ts_ms: 1_700_000_000_000,
                start_instant: Instant::now(),
            })
            .unwrap();

        confirm_run_cache_service_execution(&ctx, model.as_ref(), None, None).await;

        assert_eq!(
            ctx.inner
                .run_cache_ctx
                .run_cache_metadata
                .last_modified_epoch(&target_fqn),
            Some(Some(7))
        );
    }

    #[dbt_runtime::test]
    async fn final_last_modified_epoch_caches_the_value_it_returns() {
        let ctx = test_task_runner_ctx(None);
        let model = make_model(
            "model.test.user_name_model",
            "db",
            "dbt_test",
            "user_name_model",
            DbtMaterialization::Incremental,
        );
        let target_fqn = fqn_of("db", "dbt_test", "user_name_model");
        ctx.inner
            .run_cache_ctx
            .run_cache_metadata
            .insert_last_modified_epoch(&target_fqn, Some(7));
        ctx.inner
            .run_cache_ctx
            .heuristic_clock
            .set(HeuristicClock {
                start_ts_ms: 1_700_000_000_000,
                start_instant: Instant::now(),
            })
            .unwrap();

        let epoch = final_last_modified_epoch_for_node(&ctx, model.as_ref())
            .await
            .expect("resolving the final epoch must not fail");

        // Callers persist the returned epoch while downstream nodes read the
        // cached one; a divergence makes the dependency read as changed.
        assert!(epoch.is_some_and(|epoch| epoch >= 1_700_000_000_000));
        assert_eq!(
            ctx.inner
                .run_cache_ctx
                .run_cache_metadata
                .last_modified_epoch(&target_fqn),
            Some(epoch)
        );
    }

    #[test]
    fn heuristic_stamp_replaces_stale_final_metadata() {
        let ctx = test_task_runner_ctx(None);
        let model = make_model(
            "model.test.user_name_model",
            "db",
            "dbt_test",
            "user_name_model",
            DbtMaterialization::Table,
        );
        let target_fqn = fqn_of("db", "dbt_test", "user_name_model");
        ctx.inner
            .run_cache_ctx
            .run_cache_metadata
            .insert_last_modified_epoch(&target_fqn, None);
        ctx.inner
            .run_cache_ctx
            .heuristic_clock
            .set(HeuristicClock {
                start_ts_ms: 1_700_000_000_000,
                start_instant: Instant::now(),
            })
            .unwrap();

        let epoch = stamp_final_last_modified_epoch_for_node_heuristic(&ctx, model.as_ref());

        assert!(epoch.is_some());
        assert_eq!(
            ctx.inner
                .run_cache_ctx
                .run_cache_metadata
                .last_modified_epoch(&target_fqn),
            epoch.map(Some)
        );
    }

    #[test]
    fn clear_stale_missing_epoch_removes_stale_missing_value() {
        let ctx = test_task_runner_ctx(None);
        let model = make_model(
            "model.test.user_name_model",
            "db",
            "dbt_test",
            "user_name_model",
            DbtMaterialization::Table,
        );
        let target_fqn = fqn_of("db", "dbt_test", "user_name_model");
        ctx.inner
            .run_cache_ctx
            .run_cache_metadata
            .insert_last_modified_epoch(&target_fqn, None);

        clear_stale_missing_last_modified_epoch_for_node(&ctx, model.as_ref());

        assert_eq!(
            ctx.inner
                .run_cache_ctx
                .run_cache_metadata
                .last_modified_epoch(&target_fqn),
            None
        );
    }

    #[test]
    fn clear_stale_missing_epoch_preserves_valid_cached_epoch() {
        let ctx = test_task_runner_ctx(None);
        let model = make_model(
            "model.test.user_name_model",
            "db",
            "dbt_test",
            "user_name_model",
            DbtMaterialization::Table,
        );
        let target_fqn = fqn_of("db", "dbt_test", "user_name_model");
        ctx.inner
            .run_cache_ctx
            .run_cache_metadata
            .insert_last_modified_epoch(&target_fqn, Some(1_700_000_000_000));

        clear_stale_missing_last_modified_epoch_for_node(&ctx, model.as_ref());

        assert_eq!(
            ctx.inner
                .run_cache_ctx
                .run_cache_metadata
                .last_modified_epoch(&target_fqn),
            Some(Some(1_700_000_000_000))
        );
    }

    /// Unlike `clear_stale_missing_last_modified_epoch_for_node` (which leaves a
    /// valid cached epoch alone), `refresh_final_last_modified_epoch_for_node`
    /// must not trust any previously cached value — it re-queries regardless of
    /// what's cached. With no adapter wired into the test ctx, the re-query
    /// fails open to `None`, so the previously cached epoch is overwritten
    /// rather than preserved.
    #[dbt_runtime::test]
    async fn refresh_overwrites_a_previously_cached_epoch() {
        let ctx = test_task_runner_ctx(None);
        let model = make_model(
            "model.test.user_name_model",
            "db",
            "dbt_test",
            "user_name_model",
            DbtMaterialization::Table,
        );
        let target_fqn = fqn_of("db", "dbt_test", "user_name_model");
        ctx.inner
            .run_cache_ctx
            .run_cache_metadata
            .insert_last_modified_epoch(&target_fqn, Some(1_700_000_000_000));

        let refreshed = refresh_final_last_modified_epoch_for_node(&ctx, model.as_ref())
            .await
            .unwrap();

        assert_eq!(refreshed, None);
        assert_eq!(
            ctx.inner
                .run_cache_ctx
                .run_cache_metadata
                .last_modified_epoch(&target_fqn),
            Some(None)
        );
    }

    /// Caches "target missing" as a first build's submit-time probe would.
    fn cache_target_as_missing(ctx: &TaskRunnerCtx, target_fqn: &str) {
        let cache = &ctx.inner.run_cache_ctx.run_cache_metadata;
        cache.insert_relation_exists(target_fqn, false);
        cache.insert_last_modified_epoch(target_fqn, None);
    }

    /// After the post-execution refresh, the run's relation lookup must not
    /// still answer "missing" for the target the node just built: the cache
    /// outlives the invocation, and a stale `Some(false)` would send
    /// `target_table_missing=true` on a later submit.
    async fn assert_target_not_cached_missing(
        ctx: &TaskRunnerCtx,
        model: &dyn InternalDbtNodeAttributes,
    ) {
        let (target_fqn, relation) = relation_for_node(model).expect("relation");
        assert_eq!(
            ctx.inner
                .run_cache_ctx
                .run_cache_metadata
                .relation_exists(&target_fqn),
            None
        );
        // With no adapter in the test ctx, a re-query fails open to `None`.
        assert_ne!(
            crate::run_cache::run_cache_dev_clone::relation_exists(ctx, &target_fqn, relation)
                .await,
            Some(false)
        );
    }

    /// Tracked and write-only executions resolve the final epoch through
    /// `refresh_final_last_modified_epoch_for_node` when there is no heuristic
    /// clock.
    #[dbt_runtime::test]
    async fn refresh_final_epoch_drops_cached_missing_target_existence() {
        let ctx = test_task_runner_ctx(None);
        let model = make_model(
            "model.test.user_name_model",
            "db",
            "dbt_test",
            "user_name_model",
            DbtMaterialization::Incremental,
        );
        cache_target_as_missing(&ctx, &fqn_of("db", "dbt_test", "user_name_model"));

        refresh_final_last_modified_epoch_for_node(&ctx, model.as_ref())
            .await
            .unwrap();

        assert_target_not_cached_missing(&ctx, model.as_ref()).await;
    }

    /// ...and through the heuristic stamp when the clock is set.
    #[dbt_runtime::test]
    async fn final_epoch_heuristic_stamp_drops_cached_missing_target_existence() {
        let ctx = test_task_runner_ctx(None);
        let model = make_model(
            "model.test.user_name_model",
            "db",
            "dbt_test",
            "user_name_model",
            DbtMaterialization::Incremental,
        );
        let target_fqn = fqn_of("db", "dbt_test", "user_name_model");
        cache_target_as_missing(&ctx, &target_fqn);
        ctx.inner
            .run_cache_ctx
            .heuristic_clock
            .set(HeuristicClock {
                start_ts_ms: 1_700_000_000_000,
                start_instant: Instant::now(),
            })
            .unwrap();

        let epoch = final_last_modified_epoch_for_node(&ctx, model.as_ref())
            .await
            .unwrap();

        assert!(epoch.is_some());
        assert_eq!(
            ctx.inner
                .run_cache_ctx
                .run_cache_metadata
                .last_modified_epoch(&target_fqn),
            Some(epoch)
        );
        assert_target_not_cached_missing(&ctx, model.as_ref()).await;
    }

    /// Executions without a confirmation or record (`RunCacheAfterSuccess::None`)
    /// go through `clear_stale_missing_last_modified_epoch_for_node`.
    #[dbt_runtime::test]
    async fn clear_stale_missing_epoch_drops_cached_missing_target_existence() {
        let ctx = test_task_runner_ctx(None);
        let model = make_model(
            "model.test.user_name_model",
            "db",
            "dbt_test",
            "user_name_model",
            DbtMaterialization::Incremental,
        );
        let target_fqn = fqn_of("db", "dbt_test", "user_name_model");
        cache_target_as_missing(&ctx, &target_fqn);

        clear_stale_missing_last_modified_epoch_for_node(&ctx, model.as_ref());

        assert_eq!(
            ctx.inner
                .run_cache_ctx
                .run_cache_metadata
                .last_modified_epoch(&target_fqn),
            None
        );
        assert_target_not_cached_missing(&ctx, model.as_ref()).await;
    }

    #[test]
    fn clear_stale_missing_epoch_preserves_cached_existing_target() {
        let ctx = test_task_runner_ctx(None);
        let model = make_model(
            "model.test.user_name_model",
            "db",
            "dbt_test",
            "user_name_model",
            DbtMaterialization::Table,
        );
        let target_fqn = fqn_of("db", "dbt_test", "user_name_model");
        let cache = &ctx.inner.run_cache_ctx.run_cache_metadata;
        cache.insert_relation_exists(&target_fqn, true);
        cache.insert_last_modified_epoch(&target_fqn, Some(1_700_000_000_000));

        clear_stale_missing_last_modified_epoch_for_node(&ctx, model.as_ref());

        assert_eq!(cache.relation_exists(&target_fqn), Some(true));
        assert_eq!(
            cache.last_modified_epoch(&target_fqn),
            Some(Some(1_700_000_000_000))
        );
    }

    /// Every post-build path drops the target's cached column schema, so a table
    /// rebuilt in the run (e.g. a seed under `--full-refresh`) isn't sent stale
    /// downstream.
    #[dbt_runtime::test]
    async fn post_build_paths_drop_cached_target_schema() {
        use dbt_state::proto::query_cache::ColumnInfo;

        let model = make_model(
            "model.test.user_name_model",
            "db",
            "dbt_test",
            "user_name_model",
            DbtMaterialization::Table,
        );
        let target_fqn = fqn_of("db", "dbt_test", "user_name_model");
        let fresh_ctx_with_cached_schema = || {
            let ctx = test_task_runner_ctx(None);
            ctx.inner
                .run_cache_ctx
                .run_cache_metadata
                .insert_table_schema(
                    target_fqn.clone(),
                    Some(Arc::from(vec![ColumnInfo {
                        name: "ID".to_string(),
                        r#type: "NUMBER(38,0)".to_string(),
                    }])),
                );
            assert!(
                ctx.inner
                    .run_cache_ctx
                    .run_cache_metadata
                    .table_schema(&target_fqn)
                    .is_some()
            );
            ctx
        };
        let assert_schema_dropped = |ctx: &TaskRunnerCtx, path: &str| {
            assert!(
                ctx.inner
                    .run_cache_ctx
                    .run_cache_metadata
                    .table_schema(&target_fqn)
                    .is_none(),
                "{path} left the target's schema cached"
            );
        };

        let ctx = fresh_ctx_with_cached_schema();
        refresh_final_last_modified_epoch_for_node(&ctx, model.as_ref())
            .await
            .unwrap();
        assert_schema_dropped(&ctx, "refresh_final_last_modified_epoch_for_node");

        let ctx = fresh_ctx_with_cached_schema();
        ctx.inner
            .run_cache_ctx
            .heuristic_clock
            .set(HeuristicClock {
                start_ts_ms: 1_700_000_000_000,
                start_instant: Instant::now(),
            })
            .unwrap();
        final_last_modified_epoch_for_node(&ctx, model.as_ref())
            .await
            .unwrap();
        assert_schema_dropped(&ctx, "the heuristic stamp");

        let ctx = fresh_ctx_with_cached_schema();
        clear_stale_missing_last_modified_epoch_for_node(&ctx, model.as_ref());
        assert_schema_dropped(&ctx, "clear_stale_missing_last_modified_epoch_for_node");

        let ctx = fresh_ctx_with_cached_schema();
        evict_node_metadata_for_untracked_rebuild(&ctx, model.as_ref());
        assert_schema_dropped(&ctx, "evict_node_metadata_for_untracked_rebuild");
    }

    #[test]
    fn evict_node_metadata_for_untracked_rebuild_clears_valid_epoch_and_existence() {
        let ctx = test_task_runner_ctx(None);
        let model = make_model(
            "model.test.user_name_model",
            "db",
            "dbt_test",
            "user_name_model",
            DbtMaterialization::Table,
        );
        let target_fqn = fqn_of("db", "dbt_test", "user_name_model");
        // A real (valid-looking) cached epoch and existence, which the benign
        // skip path would preserve — but a failed request means the rebuild was
        // unobserved, so both must be evicted here.
        ctx.inner
            .run_cache_ctx
            .run_cache_metadata
            .insert_last_modified_epoch(&target_fqn, Some(1_700_000_000_000));
        ctx.inner
            .run_cache_ctx
            .run_cache_metadata
            .insert_relation_exists(&target_fqn, true);

        evict_node_metadata_for_untracked_rebuild(&ctx, model.as_ref());

        assert_eq!(
            ctx.inner
                .run_cache_ctx
                .run_cache_metadata
                .last_modified_epoch(&target_fqn),
            None
        );
        assert_eq!(
            ctx.inner
                .run_cache_ctx
                .run_cache_metadata
                .relation_exists(&target_fqn),
            None
        );
    }

    #[dbt_runtime::test]
    async fn table_materialization_submits_rendered_sql_before_materialization() {
        let client = Arc::new(RecordingRunCacheClient::default());
        let ctx = test_task_runner_ctx(Some(
            client.clone() as dbt_state::service_client::SharedRunCacheServiceClient
        ));
        let model = make_model(
            "model.test.user_name_model",
            "db",
            "dbt_test",
            "user_name_model",
            DbtMaterialization::Table,
        );

        assert!(matches!(
            run_cache_service_before_execution(
                &ctx,
                model.as_ref(),
                &task_result_with_sql("select 'alice' as first_name"),
                None,
            )
            .await,
            RunCacheServiceDecision::Execute {
                after_success: RunCacheAfterSuccess::Confirm(_),
                sao_guard: None,
            }
        ));
        assert_eq!(
            client.submitted_sql(),
            vec!["select 'alice' as first_name".to_string()]
        );
    }

    #[dbt_runtime::test]
    async fn unresolved_upstream_last_modified_keeps_metadata_complete() {
        let mut model = make_model(
            "model.test.fact_orders",
            "db",
            "analytics",
            "fact_orders",
            DbtMaterialization::Table,
        );
        Arc::make_mut(&mut model)
            .__base_attr__
            .depends_on
            .nodes
            .push("source.test.raw.orders".to_string());
        let source = make_source("source.test.raw.orders", "db", "raw", "orders");
        let ctx = test_task_runner_ctx_with_nodes(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(EmptySourcesExtractor),
            nodes_from(vec![model.clone()], vec![source]),
            ["model.test.fact_orders".to_string()].into_iter().collect(),
        );
        let target_fqn = fqn_of("db", "analytics", "fact_orders");
        let upstream_fqn = fqn_of("db", "raw", "orders");
        ctx.inner
            .run_cache_ctx
            .run_cache_metadata
            .insert_last_modified_epoch(&target_fqn, Some(123));
        ctx.inner
            .run_cache_ctx
            .run_cache_metadata
            .insert_last_modified_epoch(&upstream_fqn, None);

        let tables = collect_table_modified_infos(
            &ctx,
            model.as_ref(),
            false,
            &BTreeSet::from([upstream_fqn.clone()]),
            &BTreeMap::new(),
            &BTreeSet::new(),
            &BTreeMap::new(),
            false,
        )
        .await
        .unwrap();

        assert!(tables.metadata_complete);
        assert!(tables.tables.contains(&TableModifiedInfo {
            name: target_fqn,
            last_modified_epoch: Some(123),
            kind: DependencyKind::Unknown as i32,
        }));
        assert!(tables.tables.contains(&TableModifiedInfo {
            name: upstream_fqn,
            last_modified_epoch: None,
            kind: DependencyKind::Unknown as i32,
        }));
    }

    #[dbt_runtime::test]
    async fn data_test_submit_does_not_look_up_its_audit_relation() {
        let model = make_model(
            "model.test.orders",
            "db",
            "analytics",
            "orders",
            DbtMaterialization::Table,
        );
        let mut test = DbtTest::default();
        test.__common_attr__.unique_id = "test.test.not_null_orders_id".to_string();
        test.__base_attr__.database = "db".to_string();
        test.__base_attr__.schema = "analytics_dbt_test__audit".to_string();
        test.__base_attr__.alias = "not_null_orders_id".to_string();
        test.__base_attr__.materialized = DbtMaterialization::Test;
        test.__base_attr__.depends_on.nodes = vec!["model.test.orders".to_string()];
        let test = Arc::new(test);
        let mut nodes = nodes_from(vec![model], vec![]);
        nodes
            .tests
            .insert("test.test.not_null_orders_id".to_string(), test.clone());
        let ctx = test_task_runner_ctx_with_nodes(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(EmptySourcesExtractor),
            nodes,
            BTreeSet::from(["test.test.not_null_orders_id".to_string()]),
        );
        let audit_fqn = fqn_of("db", "analytics_dbt_test__audit", "not_null_orders_id");
        let upstream_fqn = fqn_of("db", "analytics", "orders");
        // The global prefetch resolved the upstream but not the audit relation.
        ctx.inner
            .run_cache_ctx
            .run_cache_metadata
            .insert_last_modified_epoch(&upstream_fqn, Some(123));

        let tables = collect_table_modified_infos(
            &ctx,
            test.as_ref(),
            false,
            &BTreeSet::from([upstream_fqn.clone()]),
            &BTreeMap::new(),
            &BTreeSet::new(),
            &BTreeMap::new(),
            false,
        )
        .await
        .unwrap();

        assert_eq!(
            tables.tables,
            vec![TableModifiedInfo {
                name: upstream_fqn,
                last_modified_epoch: Some(123),
                kind: DependencyKind::Unknown as i32,
            }]
        );
        assert_eq!(
            ctx.inner
                .run_cache_ctx
                .run_cache_metadata
                .last_modified_epoch(&audit_fqn),
            None,
            "the audit relation must not be looked up"
        );
    }

    // ── speculative submit tests ─────────────────────────────────────────────

    /// A model with a single upstream dependency whose last-modified epoch is
    /// deliberately left unresolved (a genuine cache miss). The target's epoch
    /// is pre-resolved so only the upstream exercises the miss path.
    fn ctx_model_with_unresolved_upstream() -> (TaskRunnerCtx, Arc<DbtModel>, String) {
        let mut model = make_model(
            "model.test.fact_orders",
            "db",
            "analytics",
            "fact_orders",
            DbtMaterialization::Table,
        );
        Arc::make_mut(&mut model)
            .__base_attr__
            .depends_on
            .nodes
            .push("source.test.raw.orders".to_string());
        let source = make_source("source.test.raw.orders", "db", "raw", "orders");
        let ctx = test_task_runner_ctx_with_nodes(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(EmptySourcesExtractor),
            nodes_from(vec![model.clone()], vec![source]),
            ["model.test.fact_orders".to_string()].into_iter().collect(),
        );
        let target_fqn = fqn_of("db", "analytics", "fact_orders");
        let upstream_fqn = fqn_of("db", "raw", "orders");
        ctx.inner
            .run_cache_ctx
            .run_cache_metadata
            .insert_last_modified_epoch(&target_fqn, Some(123));
        (ctx, model, upstream_fqn)
    }

    #[dbt_runtime::test]
    async fn speculative_build_leaves_unresolved_upstream_unrefreshed() {
        let (ctx, model, upstream_fqn) = ctx_model_with_unresolved_upstream();

        let tables = collect_table_modified_infos(
            &ctx,
            model.as_ref(),
            false,
            &BTreeSet::from([upstream_fqn.clone()]),
            &BTreeMap::new(),
            &BTreeSet::new(),
            &BTreeMap::new(),
            true,
        )
        .await
        .unwrap();

        assert!(tables.metadata_complete);
        assert!(tables.tables.contains(&TableModifiedInfo {
            name: upstream_fqn.clone(),
            last_modified_epoch: None,
            kind: DependencyKind::Unknown as i32,
        }));
        // A speculative build issues no blocking per-node freshness query, so an
        // unresolved upstream stays a genuine cache miss (never inserted).
        assert_eq!(
            ctx.inner
                .run_cache_ctx
                .run_cache_metadata
                .last_modified_epoch(&upstream_fqn),
            None,
        );
    }

    #[dbt_runtime::test]
    async fn speculative_build_sends_no_epoch_for_unresolvable_without_touching_cache() {
        let (ctx, model, upstream_fqn) = ctx_model_with_unresolved_upstream();
        let cache = &ctx.inner.run_cache_ctx.run_cache_metadata;
        cache.insert_last_modified_epoch(&upstream_fqn, Some(5));

        let tables = collect_table_modified_infos(
            &ctx,
            model.as_ref(),
            false,
            &BTreeSet::from([upstream_fqn.clone()]),
            &BTreeMap::new(),
            &BTreeSet::from([upstream_fqn.clone()]),
            &BTreeMap::new(),
            true,
        )
        .await
        .unwrap();

        assert!(tables.tables.contains(&TableModifiedInfo {
            name: upstream_fqn.clone(),
            last_modified_epoch: None,
            kind: DependencyKind::Unknown as i32,
        }));
        // The shared cache keeps the prefetched epoch for the regular build.
        assert_eq!(cache.last_modified_epoch(&upstream_fqn), Some(Some(5)));
    }

    #[dbt_runtime::test]
    async fn non_speculative_build_refreshes_unresolved_upstream() {
        let (ctx, model, upstream_fqn) = ctx_model_with_unresolved_upstream();

        let tables = collect_table_modified_infos(
            &ctx,
            model.as_ref(),
            false,
            &BTreeSet::from([upstream_fqn.clone()]),
            &BTreeMap::new(),
            &BTreeSet::new(),
            &BTreeMap::new(),
            false,
        )
        .await
        .unwrap();

        assert!(tables.metadata_complete);
        assert!(tables.tables.contains(&TableModifiedInfo {
            name: upstream_fqn.clone(),
            last_modified_epoch: None,
            kind: DependencyKind::Unknown as i32,
        }));
        // A non-speculative build resolves the miss with a blocking freshness
        // lookup; with no adapter wired in the test env it records an explicit
        // unresolved entry, distinguishing it from the speculative peek above.
        assert_eq!(
            ctx.inner
                .run_cache_ctx
                .run_cache_metadata
                .last_modified_epoch(&upstream_fqn),
            Some(None),
        );
    }

    fn speculative_test_model() -> Arc<DbtModel> {
        make_model(
            "model.test.user_name_model",
            "db",
            "dbt_test",
            "user_name_model",
            DbtMaterialization::Table,
        )
    }

    #[dbt_runtime::test]
    async fn speculative_skip_verdict_returns_skip_without_regular_submit() {
        let client = Arc::new(RecordingRunCacheClient::with_speculative_response(
            speculative_skip_response(),
        ));
        let ctx = test_task_runner_ctx(Some(
            client.clone() as dbt_state::service_client::SharedRunCacheServiceClient
        ));
        let model = speculative_test_model();

        let decision = run_cache_service_before_execution(
            &ctx,
            model.as_ref(),
            &task_result_with_sql("select 'alice' as first_name"),
            None,
        )
        .await;

        assert!(matches!(
            decision,
            RunCacheServiceDecision::Skip {
                status: NodeStatus::ReusedNoChanges(_),
                ..
            }
        ));
        assert_eq!(client.speculative_submitted_count(), 1);
        assert_eq!(
            client.submitted_count(),
            0,
            "a speculative skip verdict must not fall through to a regular submit"
        );
    }

    #[dbt_runtime::test]
    async fn speculative_clone_verdict_returns_clone_without_regular_submit() {
        let client = Arc::new(RecordingRunCacheClient::with_speculative_response(
            speculative_clone_response(),
        ));
        let ctx = test_task_runner_ctx(Some(
            client.clone() as dbt_state::service_client::SharedRunCacheServiceClient
        ));
        let model = speculative_test_model();

        let decision = run_cache_service_before_execution(
            &ctx,
            model.as_ref(),
            &task_result_with_sql("select 'alice' as first_name"),
            None,
        )
        .await;

        let RunCacheServiceDecision::Clone { clone } = decision else {
            panic!("expected clone decision from speculative verdict");
        };
        assert_eq!(clone.request_id, "clone-request");
        assert_eq!(client.speculative_submitted_count(), 1);
        assert_eq!(
            client.submitted_count(),
            0,
            "a speculative clone verdict must not fall through to a regular submit"
        );
    }

    #[dbt_runtime::test]
    async fn speculative_untracked_verdict_executes_and_records_speculatively() {
        let client = Arc::new(RecordingRunCacheClient::with_speculative_response(
            speculative_untracked_response(),
        ));
        let ctx = test_task_runner_ctx(Some(
            client.clone() as dbt_state::service_client::SharedRunCacheServiceClient
        ));
        let model = speculative_test_model();

        let decision = run_cache_service_before_execution(
            &ctx,
            model.as_ref(),
            &task_result_with_sql("select 'alice' as first_name"),
            None,
        )
        .await;

        match decision {
            RunCacheServiceDecision::Execute {
                after_success: RunCacheAfterSuccess::Record(record),
                sao_guard: None,
            } => {
                assert!(
                    record.speculative,
                    "an untracked-execute verdict must record after the fact from the speculative request"
                );
            }
            other => panic!("expected execute-with-record decision, got {other:?}"),
        }
        assert_eq!(client.speculative_submitted_count(), 1);
        assert_eq!(
            client.submitted_count(),
            0,
            "the untracked-execute path executes now and does not issue a regular submit"
        );
        // The untracked-execute path intentionally does not await the prefetch.
        assert!(
            !ctx.inner.run_cache_ctx.prefetch.is_done(),
            "the untracked-execute path must not block on the prefetch"
        );
    }

    #[dbt_runtime::test]
    async fn speculative_undecided_verdict_falls_back_to_regular_submit() {
        let client = Arc::new(RecordingRunCacheClient::with_speculative_response(
            speculative_undecided_response(),
        ));
        let ctx = test_task_runner_ctx(Some(
            client.clone() as dbt_state::service_client::SharedRunCacheServiceClient
        ));
        let model = speculative_test_model();

        let decision = run_cache_service_before_execution(
            &ctx,
            model.as_ref(),
            &task_result_with_sql("select 'alice' as first_name"),
            None,
        )
        .await;

        assert!(matches!(
            decision,
            RunCacheServiceDecision::Execute {
                after_success: RunCacheAfterSuccess::Confirm(_),
                sao_guard: None,
            }
        ));
        assert_eq!(client.speculative_submitted_count(), 1);
        assert_eq!(
            client.submitted_count(),
            1,
            "an undecided verdict must fall back to a regular submit"
        );
        assert!(
            ctx.inner.run_cache_ctx.prefetch.is_done(),
            "the fallback path awaits the prefetch before resubmitting"
        );
    }

    #[dbt_runtime::test]
    async fn speculative_rpc_error_falls_back_to_regular_submit() {
        // A default client answers the speculative RPC with `Disabled`.
        let client = Arc::new(RecordingRunCacheClient::default());
        let ctx = test_task_runner_ctx(Some(
            client.clone() as dbt_state::service_client::SharedRunCacheServiceClient
        ));
        let model = speculative_test_model();

        let decision = run_cache_service_before_execution(
            &ctx,
            model.as_ref(),
            &task_result_with_sql("select 'alice' as first_name"),
            None,
        )
        .await;

        assert!(matches!(
            decision,
            RunCacheServiceDecision::Execute {
                after_success: RunCacheAfterSuccess::Confirm(_),
                sao_guard: None,
            }
        ));
        assert_eq!(client.speculative_submitted_count(), 1);
        assert_eq!(
            client.submitted_count(),
            1,
            "a speculative RPC error must gracefully fall back to a regular submit"
        );
    }

    #[dbt_runtime::test]
    async fn prefetch_ready_skips_speculation_and_uses_regular_submit() {
        // Canned speculative skip verdict that must never be consulted because
        // the prefetch is already complete.
        let client = Arc::new(RecordingRunCacheClient::with_speculative_response(
            speculative_skip_response(),
        ));
        let ctx = test_task_runner_ctx(Some(
            client.clone() as dbt_state::service_client::SharedRunCacheServiceClient
        ));
        ctx.inner.run_cache_ctx.prefetch.mark_started();
        ctx.inner.run_cache_ctx.prefetch.mark_done();
        let model = speculative_test_model();

        let decision = run_cache_service_before_execution(
            &ctx,
            model.as_ref(),
            &task_result_with_sql("select 'alice' as first_name"),
            None,
        )
        .await;

        assert!(matches!(
            decision,
            RunCacheServiceDecision::Execute {
                after_success: RunCacheAfterSuccess::Confirm(_),
                sao_guard: None,
            }
        ));
        assert_eq!(
            client.speculative_submitted_count(),
            0,
            "a ready prefetch must skip the speculative RPC entirely"
        );
        assert_eq!(client.submitted_count(), 1);
    }

    #[dbt_runtime::test]
    async fn prefetch_completing_during_request_build_skips_speculation() {
        // Regression test for the last-responsible-moment re-check. The
        // speculative-vs-regular decision is taken at entry, before
        // `build_sql_request` runs. In production `build_sql_request` blocks on
        // the view-definition traversal (inside `build_sql_context`), during
        // which the background prefetch frequently completes. This test drives
        // the same observable condition deterministically: the prefetch is in
        // flight at entry but becomes ready before `build_sql_request` returns.
        // The node must then re-check and submit non-speculatively, leaving the
        // canned skip verdict below unconsulted.
        let client = Arc::new(RecordingRunCacheClient::with_speculative_response(
            speculative_skip_response(),
        ));
        let shared: dbt_state::service_client::SharedRunCacheServiceClient = client.clone();
        let ctx = test_task_runner_ctx(Some(shared.clone()));
        // Started but not yet done: the entry-point readiness check sees the
        // prefetch in flight and enters the speculative branch.
        ctx.inner.run_cache_ctx.prefetch.mark_started();
        let model = speculative_test_model();

        // The `build_request` closure is invoked at the end of
        // `build_sql_request`, after `build_sql_context` returns (that is where
        // the view traversal runs in production). Marking the prefetch done here
        // models it completing by the time the request build finishes — exactly
        // the state the re-check inspects. `build_and_submit_non_speculative`
        // invokes the closure a second time; `mark_done` is idempotent.
        let build = |context| {
            ctx.inner.run_cache_ctx.prefetch.mark_done();
            build_model_sql_request(
                model.as_ref(),
                context,
                &ctx.inner.materialization_resolver,
                |_| None,
                |_| None,
            )
        };

        let result = submit_sql_with_speculation(
            &ctx,
            model.as_ref(),
            "select 'alice' as first_name".to_string(),
            false,
            false,
            None,
            &shared,
            build,
        )
        .await
        .unwrap();

        assert!(result.is_some());
        assert_eq!(
            client.speculative_submitted_count(),
            0,
            "a prefetch that completes during the build must skip the speculative RPC"
        );
        assert_eq!(
            client.submitted_count(),
            1,
            "the node must fall through to a single non-speculative submit"
        );
    }

    #[dbt_runtime::test]
    async fn write_only_mode_skips_speculation_and_produces_record() {
        let client = Arc::new(RecordingRunCacheClient::with_speculative_response(
            speculative_skip_response(),
        ));
        let ctx = test_task_runner_ctx_with_mode(
            Some(client.clone() as dbt_state::service_client::SharedRunCacheServiceClient),
            RunCacheMode::WriteOnly,
        );
        let model = speculative_test_model();

        let decision = run_cache_service_before_execution(
            &ctx,
            model.as_ref(),
            &task_result_with_sql("select 'alice' as first_name"),
            None,
        )
        .await;

        match decision {
            RunCacheServiceDecision::Execute {
                after_success: RunCacheAfterSuccess::Record(record),
                sao_guard: None,
            } => {
                assert!(
                    !record.speculative,
                    "a write-only record is built from a full snapshot, not a speculative one"
                );
            }
            other => panic!("expected execute-with-record decision, got {other:?}"),
        }
        assert_eq!(
            client.speculative_submitted_count(),
            0,
            "write-only mode never asks the service for a decision"
        );
        assert_eq!(client.submitted_count(), 0);
    }

    #[test]
    fn is_prefetch_ready_requires_started_and_done() {
        let ctx = test_task_runner_ctx(None);
        assert!(
            !is_prefetch_ready(&ctx),
            "not ready before the prefetch is started"
        );
        ctx.inner.run_cache_ctx.prefetch.mark_started();
        assert!(
            !is_prefetch_ready(&ctx),
            "not ready while the prefetch is in flight"
        );
        ctx.inner.run_cache_ctx.prefetch.mark_done();
        assert!(
            is_prefetch_ready(&ctx),
            "ready once the prefetch is both started and done"
        );
    }

    #[dbt_runtime::test]
    async fn finalize_speculative_request_fills_real_epochs_and_marks_flag() {
        let ctx = test_task_runner_ctx(None);
        let model = speculative_test_model();

        // One dependency the warm cache has resolved to a real epoch, and one
        // the post-prefetch refresh resolves as unknown (the test env has no
        // adapter, so the miss refresh caches an explicit `Some(None)`).
        let warm_fqn = fqn_of("db", "analytics", "warm_dep");
        let cold_fqn = fqn_of("db", "raw", "cold_dep");
        ctx.inner
            .run_cache_ctx
            .run_cache_metadata
            .insert_last_modified_epoch(&warm_fqn, Some(999));

        // The speculative request carries partial epochs: a stale placeholder for
        // the warm dep and a best-effort value for the cold dep.
        let request = SubmitEnrichedSqlRequest {
            tables: vec![
                TableModifiedInfo {
                    name: warm_fqn.clone(),
                    last_modified_epoch: Some(111),
                    kind: DependencyKind::Unknown as i32,
                },
                TableModifiedInfo {
                    name: cold_fqn.clone(),
                    last_modified_epoch: Some(222),
                    kind: DependencyKind::Unknown as i32,
                },
            ],
            ..Default::default()
        };

        let finalized = finalize_speculative_sql_request(&ctx, model.as_ref(), request).await;

        assert_eq!(
            finalized.tables,
            vec![
                // Refreshed to the real epoch the warm cache now holds.
                TableModifiedInfo {
                    name: warm_fqn.clone(),
                    last_modified_epoch: Some(999),
                    kind: DependencyKind::Unknown as i32,
                },
                // The post-prefetch refresh resolved this as unknown, so the
                // stale speculative value is cleared to unset rather than kept.
                TableModifiedInfo {
                    name: cold_fqn.clone(),
                    last_modified_epoch: None,
                    kind: DependencyKind::Unknown as i32,
                },
            ],
        );

        // The recorded execution built from a finalized speculative request must
        // carry `from_speculative_submit = true`.
        let outcome = ExecutionOutcomeInput {
            last_modified_epoch: Some(123),
            table_type: None,
            execution_runtime_ms: None,
        };
        let record = sql_execution_record_from_submit_request(finalized, outcome, true);
        let Some(execution_record::Input::EnrichedSql(sql)) = record.input else {
            panic!("expected an enriched-SQL execution record");
        };
        assert!(sql.from_speculative_submit);
    }

    #[dbt_runtime::test]
    async fn finalize_speculative_request_still_reads_the_cache_when_an_override_fails_to_render() {
        let source = make_source_with_override("users", None, Some("{{ undefined_macro() }}"));
        let ctx = ctx_with_sources(vec![source.clone()]);
        let model = speculative_test_model();
        let source_fqn = source_fqn(&source);
        let warm_fqn = fqn_of("db", "analytics", "warm_dep");
        ctx.inner
            .run_cache_ctx
            .run_cache_metadata
            .insert_last_modified_epoch(&warm_fqn, Some(999));
        let table = |name: &String, epoch| TableModifiedInfo {
            name: name.clone(),
            last_modified_epoch: Some(epoch),
            kind: DependencyKind::Unknown as i32,
        };
        let request = SubmitEnrichedSqlRequest {
            tables: vec![table(&warm_fqn, 111), table(&source_fqn, 222)],
            ..Default::default()
        };

        let finalized = finalize_speculative_sql_request(&ctx, model.as_ref(), request).await;

        assert_eq!(
            finalized.tables,
            // The source was not refreshed without its override, so it keeps
            // the speculative epoch; the warm dependency is still refreshed.
            vec![table(&warm_fqn, 999), table(&source_fqn, 222)],
        );
    }

    #[test]
    fn env_requested_service_uses_read_write_when_cli_mode_is_noop() {
        assert!(effective_run_cache_service_use_cache(
            &RunCacheMode::Noop,
            true
        ));
        assert!(!effective_run_cache_service_use_cache(
            &RunCacheMode::Noop,
            false
        ));
        assert!(!effective_run_cache_service_use_cache(
            &RunCacheMode::WriteOnly,
            true
        ));
        assert!(effective_run_cache_service_use_cache(
            &RunCacheMode::ReadWrite,
            false
        ));
    }

    #[test]
    fn metadata_query_options_prefers_profile_metadata_warehouse() {
        let options = metadata_query_options_for_warehouses(
            Some("profile_wh".to_string()),
            Some("legacy_wh".to_string()),
        );

        assert_eq!(options.warehouse.as_deref(), Some("profile_wh"));
    }

    #[test]
    fn metadata_query_options_falls_back_to_legacy_service_warehouse() {
        let options = metadata_query_options_for_warehouses(None, Some("legacy_wh".to_string()));

        assert_eq!(options.warehouse.as_deref(), Some("legacy_wh"));
    }

    #[test]
    fn warns_on_slow_snowflake_prefetch_without_metadata_warehouse() {
        let no_warehouse = MetadataQueryOptions::default();
        let with_warehouse = MetadataQueryOptions {
            warehouse: Some("META_WH".to_string()),
            ..MetadataQueryOptions::default()
        };
        let slow = SLOW_METADATA_PREFETCH_WARN_THRESHOLD;
        let fast = SLOW_METADATA_PREFETCH_WARN_THRESHOLD - std::time::Duration::from_secs(1);

        // Slow, Snowflake, no dedicated warehouse → hint.
        assert!(should_warn_slow_metadata_prefetch(
            AdapterType::Snowflake,
            &no_warehouse,
            slow
        ));

        // A dedicated warehouse is already the fix → stay quiet.
        assert!(!should_warn_slow_metadata_prefetch(
            AdapterType::Snowflake,
            &with_warehouse,
            slow
        ));

        // Fast prefetch → nothing to hint.
        assert!(!should_warn_slow_metadata_prefetch(
            AdapterType::Snowflake,
            &no_warehouse,
            fast
        ));

        // The `metadata_warehouse` config is Snowflake-specific.
        assert!(!should_warn_slow_metadata_prefetch(
            AdapterType::Bigquery,
            &no_warehouse,
            slow
        ));
    }

    #[test]
    fn execute_hooks_on_any_reuse_uses_state_config_for_skip_reuse() {
        let model = model_with_state(ModelState {
            lag_tolerance: None,
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: Some(true),
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        });

        assert!(should_execute_hooks_for_skip_reuse(&model, false));
    }

    #[test]
    fn skip_reuse_hooks_fall_back_to_service_default() {
        let model = model_with_state(ModelState {
            lag_tolerance: None,
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        });

        assert!(should_execute_hooks_for_skip_reuse(&model, true));
    }

    #[test]
    fn freshness_tolerance_uses_state_lag_tolerance() {
        let model = model_with_state(ModelState {
            lag_tolerance: Some(ModelFreshnessRules {
                count: Some(2),
                period: Some(FreshnessPeriod::hour),
                updates_on: None,
            }),
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        });

        assert_eq!(freshness_tolerance_seconds_for_node(&model, 2700), 7200);
    }

    #[test]
    fn freshness_tolerance_falls_back_to_legacy_build_after() {
        let mut model = model_with_state(ModelState {
            lag_tolerance: None,
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        });
        model.__model_attr__.freshness = Some(ModelFreshness {
            build_after: Some(ModelFreshnessRules {
                count: Some(1),
                period: Some(FreshnessPeriod::day),
                updates_on: None,
            }),
            ..Default::default()
        });

        assert_eq!(freshness_tolerance_seconds_for_node(&model, 2700), 86400);
    }

    #[test]
    fn freshness_tolerance_prefers_state_lag_tolerance_over_legacy_build_after() {
        let mut model = model_with_state(ModelState {
            lag_tolerance: Some(ModelFreshnessRules {
                count: Some(2),
                period: Some(FreshnessPeriod::hour),
                updates_on: None,
            }),
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        });
        model.__model_attr__.freshness = Some(ModelFreshness {
            build_after: Some(ModelFreshnessRules {
                count: Some(1),
                period: Some(FreshnessPeriod::day),
                updates_on: None,
            }),
            ..Default::default()
        });

        assert_eq!(freshness_tolerance_seconds_for_node(&model, 2700), 7200);
    }

    #[test]
    fn request_freshness_tolerance_for_data_tests_is_always_zero() {
        let test = DbtTest::default();

        assert_eq!(
            request_freshness_tolerance_seconds_for_node(&test, false, 2700),
            0
        );
    }

    #[test]
    fn state_require_fresh_data_from_overrides_legacy_updates_on() {
        let mut model = model_with_state(ModelState {
            lag_tolerance: None,
            require_fresh_data_from: Some(UpdatesOn::Any),
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        });
        model.__model_attr__.freshness = Some(ModelFreshness {
            build_after: Some(ModelFreshnessRules {
                count: Some(1),
                period: Some(FreshnessPeriod::hour),
                updates_on: Some(UpdatesOn::All),
            }),
            ..Default::default()
        });

        assert_eq!(
            stale_upstream_policy_for_node(&model),
            dbt_state::proto::query_cache::StaleUpstreamPolicy::Any
        );
    }

    #[test]
    fn state_evaluate_volatile_sql_true_disables_tolerating_nondeterminism() {
        let mut model = model_with_state(ModelState {
            lag_tolerance: None,
            require_fresh_data_from: None,
            evaluate_volatile_sql: Some(true),
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        });
        model.__common_attr__.meta.insert(
            "run_cache_tolerate_nondeterminism".to_string(),
            dbt_yaml::Value::Bool(true, dbt_yaml::Span::default()),
        );

        assert!(!resolve_tolerate_nondeterminism(&model, false, true));
    }

    #[test]
    fn view_ignores_evaluate_volatile_sql() {
        let model = model_with_state(ModelState {
            lag_tolerance: None,
            require_fresh_data_from: None,
            evaluate_volatile_sql: Some(true),
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        });

        assert!(resolve_tolerate_nondeterminism(&model, true, false));
        assert!(!resolve_tolerate_nondeterminism(&model, false, false));
    }

    fn snapshot_with_state(state: ModelState) -> DbtSnapshot {
        let mut snapshot = DbtSnapshot::default();
        snapshot.__common_attr__.unique_id = "snapshot.test.orders_snapshot".to_string();
        snapshot.__snapshot_attr__.state = Some(state);
        snapshot
    }

    #[test]
    fn snapshot_state_config_is_honored_by_run_cache() {
        // Snapshots carry the full `ModelState` (5 keys); every run-cache accessor must read it.
        let snapshot = snapshot_with_state(ModelState {
            lag_tolerance: Some(ModelFreshnessRules {
                count: Some(2),
                period: Some(FreshnessPeriod::hour),
                updates_on: None,
            }),
            require_fresh_data_from: Some(UpdatesOn::All),
            evaluate_volatile_sql: Some(true),
            pre_clone: None,
            execute_hooks_on_any_reuse: Some(true),
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        });

        assert!(should_execute_hooks_for_skip_reuse(&snapshot, false));
        assert_eq!(freshness_tolerance_seconds_for_node(&snapshot, 2700), 7200);
        assert!(!resolve_tolerate_nondeterminism(&snapshot, false, true));
        assert_eq!(
            stale_upstream_policy_for_node(&snapshot),
            dbt_state::proto::query_cache::StaleUpstreamPolicy::All
        );
    }

    #[test]
    fn seed_state_overrides_service_default() {
        let mut seed = DbtSeed::default();
        seed.__common_attr__.unique_id = "seed.test.countries".to_string();
        assert!(resolve_ignore_external_modifications(&seed, true));
        assert!(should_execute_hooks_for_skip_reuse(&seed, true));

        seed.__seed_attr__.state = Some(SeedState {
            execute_hooks_on_any_reuse: Some(false),
            ignore_external_modifications: Some(false),
            enabled: None,
        });
        assert!(!resolve_ignore_external_modifications(&seed, true));
        assert!(!should_execute_hooks_for_skip_reuse(&seed, true));

        seed.__seed_attr__.state = Some(SeedState {
            execute_hooks_on_any_reuse: Some(true),
            ignore_external_modifications: Some(true),
            enabled: None,
        });
        assert!(resolve_ignore_external_modifications(&seed, false));
        assert!(should_execute_hooks_for_skip_reuse(&seed, false));
    }

    fn data_test_with_state(state: DataTestState) -> DbtTest {
        let mut test = DbtTest::default();
        test.__common_attr__.unique_id = "test.test.not_null_orders_id".to_string();
        test.__test_attr__.state = Some(state);
        test
    }

    #[test]
    fn data_test_state_config_is_honored_by_run_cache() {
        // Data tests carry the restricted `DataTestState` (4 keys). The supported configs are
        // honored; the model-only configs (e.g. execute_hooks_on_any_reuse) are not modeled and fall
        // back to the service default.
        let test = data_test_with_state(DataTestState {
            require_fresh_data_from: Some(UpdatesOn::All),
            evaluate_volatile_sql: Some(true),
            compare_unrendered_code: None,
            compare_selected_columns: None,
            enabled: None,
        });

        assert!(!resolve_tolerate_nondeterminism(&test, false, true));
        assert_eq!(
            stale_upstream_policy_for_node(&test),
            dbt_state::proto::query_cache::StaleUpstreamPolicy::All
        );
        assert!(should_execute_hooks_for_skip_reuse(&test, true));
        assert!(!should_execute_hooks_for_skip_reuse(&test, false));
    }

    #[test]
    fn compare_unrendered_code_falls_back_to_service_default() {
        let model = model_with_state(ModelState {
            lag_tolerance: None,
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        });

        assert!(resolve_compare_unrendered_code(&model, true));
        assert!(!resolve_compare_unrendered_code(&model, false));
        // A node with no `state:` block at all resolves the same way.
        assert!(resolve_compare_unrendered_code(&DbtModel::default(), true));
    }

    #[test]
    fn compare_unrendered_code_node_config_wins_over_service_default() {
        // Both directions: the node config overrides the default whichever way it points.
        let enabled = model_with_state(ModelState {
            lag_tolerance: None,
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: Some(true),
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        });
        let disabled = model_with_state(ModelState {
            lag_tolerance: None,
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: Some(false),
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        });

        assert!(resolve_compare_unrendered_code(&enabled, false));
        assert!(!resolve_compare_unrendered_code(&disabled, true));
    }

    #[test]
    fn compare_unrendered_code_resolves_for_snapshots_and_data_tests() {
        let snapshot = snapshot_with_state(ModelState {
            lag_tolerance: None,
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: Some(true),
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        });
        let test = data_test_with_state(DataTestState {
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            compare_unrendered_code: Some(true),
            compare_selected_columns: None,
            enabled: None,
        });

        assert!(resolve_compare_unrendered_code(&snapshot, false));
        assert!(resolve_compare_unrendered_code(&test, false));
    }

    #[test]
    fn ignore_external_modifications_only_applies_to_models() {
        let mut view = model_with_state(ModelState {
            lag_tolerance: None,
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: Some(true),
            compare_selected_columns: None,
            enabled: None,
        });
        view.__base_attr__.materialized = DbtMaterialization::View;
        assert!(resolve_ignore_external_modifications(&view, false));

        view.__model_attr__
            .state
            .as_mut()
            .unwrap()
            .ignore_external_modifications = Some(false);
        assert!(!resolve_ignore_external_modifications(&view, true));

        view.__model_attr__.state = None;
        assert!(resolve_ignore_external_modifications(&view, true));
        assert!(!resolve_ignore_external_modifications(&view, false));

        for materialization in [
            DbtMaterialization::Table,
            DbtMaterialization::Incremental,
            DbtMaterialization::MetricView,
        ] {
            view.__base_attr__.materialized = materialization;
            view.__model_attr__.state = Some(ModelState {
                lag_tolerance: None,
                require_fresh_data_from: None,
                evaluate_volatile_sql: None,
                pre_clone: None,
                execute_hooks_on_any_reuse: None,
                compare_unrendered_code: None,
                ignore_external_modifications: Some(true),
                compare_selected_columns: None,
                enabled: None,
            });
            assert!(resolve_ignore_external_modifications(&view, false));
        }

        let snapshot = snapshot_with_state(ModelState {
            lag_tolerance: None,
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: Some(true),
            compare_selected_columns: None,
            enabled: None,
        });
        let data_test = data_test_with_state(DataTestState {
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            compare_unrendered_code: None,
            compare_selected_columns: None,
            enabled: None,
        });
        assert!(resolve_ignore_external_modifications(&snapshot, false));
        assert!(!resolve_ignore_external_modifications(&data_test, false));
    }

    #[test]
    fn lenient_dependencies_follow_config_and_final_deferred_fqns() {
        let deferred_fqns = BTreeSet::from([
            "prod.analytics.customers".to_string(),
            "prod.analytics.orders".to_string(),
            "prod.analytics.unrelated".to_string(),
        ]);
        let tables = vec![TableModifiedInfo {
            name: "prod.analytics.customers".to_string(),
            last_modified_epoch: Some(123),
            kind: DependencyKind::Unknown as i32,
        }];
        let query_dependencies = vec![QueryDependency {
            name: "prod.analytics.orders".to_string(),
            query: "select * from prod.raw.orders".to_string(),
            default_catalog: "prod".to_string(),
            default_schema: "analytics".to_string(),
        }];

        assert_eq!(
            build_lenient_dependencies(true, &deferred_fqns, &tables, &query_dependencies),
            vec![
                "prod.analytics.customers".to_string(),
                "prod.analytics.orders".to_string(),
            ]
        );
        assert_eq!(
            build_lenient_dependencies(true, &deferred_fqns, &[], &[]),
            Vec::<String>::new()
        );
        assert!(
            build_lenient_dependencies(false, &deferred_fqns, &tables, &query_dependencies)
                .is_empty()
        );
    }

    #[test]
    fn collected_view_query_dependencies_for_view_is_empty_and_complete() {
        // The view fast-path in `collect_query_dependencies` must produce no
        // upstream dependencies, no seen tables, and no parser relations, while
        // still marking the result complete so the submit isn't skipped.
        // Matches the dbt-state Python plugin's view path
        // (clients/dbt_state/src/dbt_state/run_cache.py:1116-1146).
        let deps = CollectedViewQueryDependencies::for_view();

        assert!(deps.dependencies.is_empty());
        assert!(deps.seen_tables.is_empty());
        assert!(deps.parser_seen_relations.is_empty());
        assert!(deps.metadata_complete);
    }

    #[test]
    fn lenient_dependencies_can_use_query_dependencies_without_tables() {
        let deferred_fqns = BTreeSet::from([
            "prod.analytics.customers".to_string(),
            "prod.analytics.orders".to_string(),
        ]);
        let query_dependencies = vec![QueryDependency {
            name: "prod.analytics.orders".to_string(),
            query: "select * from prod.raw.orders".to_string(),
            default_catalog: "prod".to_string(),
            default_schema: "analytics".to_string(),
        }];

        assert_eq!(
            build_lenient_dependencies(true, &deferred_fqns, &[], &query_dependencies),
            vec!["prod.analytics.orders".to_string()]
        );
    }

    #[test]
    fn ready_to_clone_returns_clone_decision_in_read_write_mode() {
        let decision =
            record_service_decision("model.test.orders", &ready_to_clone_response(), 0, true);

        let RunCacheServiceDecision::Clone { clone } = decision else {
            panic!("expected clone decision");
        };
        assert_eq!(clone.request_id, "clone-request");
        assert_eq!(clone.clone_sqls, vec!["create table target clone source"]);
        assert_eq!(clone.clone_source, "source");
        assert_eq!(clone.clone_target, "target");
        assert_eq!(clone.required_source_epoch, Some(123));
        assert_eq!(clone.execution_runtime_ms, Some(456));
        assert!(clone.execution_results.is_some());
        assert_eq!(
            clone.success_confirmation(),
            Some(RunCacheExecutionConfirmation {
                request_id: "clone-request".to_string(),
                failed_to_clone: false,
                execution_results: clone.execution_results.clone(),
                execution_runtime_ms: Some(456),
            })
        );
        assert_eq!(
            clone.fallback_confirmation(),
            Some(RunCacheExecutionConfirmation {
                request_id: "clone-request".to_string(),
                failed_to_clone: true,
                execution_results: None,
                execution_runtime_ms: None,
            })
        );
    }

    #[test]
    fn ready_to_clone_stale_decision_reports_clone_still_fresh_status() {
        let mut response = ready_to_clone_response();
        let Some(submit_sql_response::Response::ReadyToClone(clone_response)) =
            response.response.as_mut()
        else {
            panic!("expected clone response");
        };
        clone_response.explained_decision = Some(ExplainedDecision {
            is_stale: true,
            ..Default::default()
        });

        let decision = record_service_decision("model.test.orders", &response, 3600, true);
        let RunCacheServiceDecision::Clone { clone } = decision else {
            panic!("expected clone decision");
        };
        assert_eq!(clone.success_status(), NodeStatus::ReusedCloned(Some(3600)));
    }

    #[test]
    fn ready_to_clone_is_ignored_in_write_only_mode() {
        assert_eq!(
            record_service_decision("model.test.orders", &ready_to_clone_response(), 0, false),
            RunCacheServiceDecision::Execute {
                after_success: RunCacheAfterSuccess::Confirm(RunCacheExecutionConfirmation {
                    request_id: "clone-request".to_string(),
                    failed_to_clone: true,
                    execution_results: None,
                    execution_runtime_ms: None,
                }),
                sao_guard: None,
            }
        );
    }

    #[test]
    fn empty_response_executes_without_confirmation() {
        assert_eq!(
            record_service_decision("model.test.orders", &empty_response(), 0, true),
            RunCacheServiceDecision::Execute {
                after_success: RunCacheAfterSuccess::None,
                sao_guard: None,
            }
        );
    }

    fn ready_to_execute_response() -> SubmitSqlResponse {
        SubmitSqlResponse {
            response: Some(submit_sql_response::Response::ReadyToExecute(
                ReadyToExecuteResponse {
                    request_id: "execute-request".to_string(),
                    ..Default::default()
                },
            )),
        }
    }

    fn skip_execution_response() -> SubmitSqlResponse {
        SubmitSqlResponse {
            response: Some(submit_sql_response::Response::SkipExecution(
                SkipExecutionResponse::default(),
            )),
        }
    }

    fn skip_execution_response_with_test_result(
        result: CachedTestExecutionResult,
    ) -> SubmitSqlResponse {
        SubmitSqlResponse {
            response: Some(submit_sql_response::Response::SkipExecution(
                SkipExecutionResponse {
                    execution_results: Some(build_test_execution_results_struct(result)),
                    ..Default::default()
                },
            )),
        }
    }

    fn test_execution_results_with_failures_only(failures: i64) -> Struct {
        let mut fields = HashMap::new();
        fields.insert(
            "failures".to_string(),
            Value {
                kind: Some(Kind::IntValue(failures)),
            },
        );
        Struct { fields }
    }

    fn ready_to_clone_response() -> SubmitSqlResponse {
        SubmitSqlResponse {
            response: Some(submit_sql_response::Response::ReadyToClone(
                ReadyToCloneResponse {
                    request_id: "clone-request".to_string(),
                    clone_sqls: vec!["create table target clone source".to_string()],
                    clone_source: "source".to_string(),
                    clone_target: "target".to_string(),
                    clone_required_last_modified_epoch: Some(123),
                    clone_execution_results: Some(Struct::default()),
                    execution_runtime_ms: Some(456),
                    ..Default::default()
                },
            )),
        }
    }

    fn empty_response() -> SubmitSqlResponse {
        SubmitSqlResponse { response: None }
    }

    fn speculative_skip_response() -> SubmitSqlSpeculativeResponse {
        SubmitSqlSpeculativeResponse {
            response: Some(submit_sql_speculative_response::Response::SkipExecution(
                SkipExecutionResponse::default(),
            )),
        }
    }

    fn speculative_clone_response() -> SubmitSqlSpeculativeResponse {
        SubmitSqlSpeculativeResponse {
            response: Some(submit_sql_speculative_response::Response::ReadyToClone(
                ReadyToCloneResponse {
                    request_id: "clone-request".to_string(),
                    clone_sqls: vec!["create table target clone source".to_string()],
                    clone_source: "source".to_string(),
                    clone_target: "target".to_string(),
                    clone_required_last_modified_epoch: Some(123),
                    clone_execution_results: Some(Struct::default()),
                    execution_runtime_ms: Some(456),
                    ..Default::default()
                },
            )),
        }
    }

    fn speculative_untracked_response() -> SubmitSqlSpeculativeResponse {
        SubmitSqlSpeculativeResponse {
            response: Some(
                submit_sql_speculative_response::Response::ReadyToExecuteUntracked(
                    ReadyToExecuteUntrackedResponse {},
                ),
            ),
        }
    }

    fn speculative_undecided_response() -> SubmitSqlSpeculativeResponse {
        SubmitSqlSpeculativeResponse {
            response: Some(submit_sql_speculative_response::Response::Undecided(
                UndecidedResponse {},
            )),
        }
    }

    pub(crate) struct RecordingRunCacheClient {
        submitted: Mutex<Vec<SubmitEnrichedSqlRequest>>,
        speculative_submitted: Mutex<Vec<SubmitEnrichedSqlRequest>>,
        response: SubmitSqlResponse,
        /// Canned speculative verdict. `None` makes the speculative RPC report
        /// `Disabled` (the trait default), mirroring a server that does not
        /// answer speculatively so the caller falls back to a regular submit.
        speculative_response: Option<SubmitSqlSpeculativeResponse>,
        /// Replies to `ExtractTableReferences`, in order. With none left, the
        /// RPC reports `Disabled`.
        table_references: Mutex<VecDeque<ExtractTableReferencesResponse>>,
        extract_requests: Mutex<Vec<ExtractTableReferencesRequest>>,
    }

    impl Default for RecordingRunCacheClient {
        fn default() -> Self {
            Self {
                submitted: Mutex::new(Vec::new()),
                speculative_submitted: Mutex::new(Vec::new()),
                response: ready_to_execute_response(),
                speculative_response: None,
                table_references: Mutex::new(VecDeque::new()),
                extract_requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl RecordingRunCacheClient {
        fn with_table_references(replies: Vec<ExtractTableReferencesResponse>) -> Self {
            Self {
                table_references: Mutex::new(replies.into()),
                ..Self::default()
            }
        }

        fn extract_requests(&self) -> Vec<ExtractTableReferencesRequest> {
            self.extract_requests.lock().unwrap().clone()
        }

        fn with_response(response: SubmitSqlResponse) -> Self {
            Self {
                response,
                ..Self::default()
            }
        }

        fn with_speculative_response(speculative_response: SubmitSqlSpeculativeResponse) -> Self {
            Self {
                speculative_response: Some(speculative_response),
                ..Self::default()
            }
        }

        fn submitted_sql(&self) -> Vec<String> {
            self.submitted
                .lock()
                .unwrap()
                .iter()
                .map(|request| request.sql.clone())
                .collect()
        }

        fn submitted_execution_types(&self) -> Vec<i32> {
            self.submitted
                .lock()
                .unwrap()
                .iter()
                .map(|request| request.execution_type)
                .collect()
        }

        fn submitted_count(&self) -> usize {
            self.submitted.lock().unwrap().len()
        }

        fn speculative_submitted_count(&self) -> usize {
            self.speculative_submitted.lock().unwrap().len()
        }
    }

    #[async_trait::async_trait]
    impl RunCacheServiceClient for RecordingRunCacheClient {
        async fn validate_client_version(
            &self,
        ) -> Result<ClientVersionStatus, RunCacheServiceError> {
            Ok(ClientVersionStatus::Supported)
        }

        async fn submit_enriched_sql(
            &self,
            request: SubmitEnrichedSqlRequest,
        ) -> Result<SubmitSqlResponse, RunCacheServiceError> {
            self.submitted.lock().unwrap().push(request);
            Ok(self.response.clone())
        }

        async fn submit_enriched_sql_speculative(
            &self,
            request: SubmitEnrichedSqlRequest,
        ) -> Result<SubmitSqlSpeculativeResponse, RunCacheServiceError> {
            self.speculative_submitted.lock().unwrap().push(request);
            match &self.speculative_response {
                Some(response) => Ok(response.clone()),
                None => Err(RunCacheServiceError::Disabled),
            }
        }

        async fn submit_values(
            &self,
            _request: SubmitValuesRequest,
        ) -> Result<SubmitSqlResponse, RunCacheServiceError> {
            Err(RunCacheServiceError::Disabled)
        }

        async fn confirm_execution(
            &self,
            _request: ConfirmExecutionRequest,
        ) -> Result<ConfirmExecutionResponse, RunCacheServiceError> {
            Err(RunCacheServiceError::Disabled)
        }

        async fn record_executions(
            &self,
            _request: RecordExecutionsRequest,
        ) -> Result<RecordExecutionsResponse, RunCacheServiceError> {
            Err(RunCacheServiceError::Disabled)
        }

        async fn extract_table_references(
            &self,
            request: ExtractTableReferencesRequest,
        ) -> Result<ExtractTableReferencesResponse, RunCacheServiceError> {
            self.extract_requests.lock().unwrap().push(request);
            self.table_references
                .lock()
                .unwrap()
                .pop_front()
                .ok_or(RunCacheServiceError::Disabled)
        }
    }

    /// `RunCacheServiceError` isn't `Clone` (and can't be made so from this
    /// crate — the type is foreign), so `TelemetryTestClient` stores which
    /// error to manufacture rather than a reusable instance.
    #[derive(Clone, Copy)]
    enum TestFailure {
        Retriable,
        NonRetriable,
    }

    impl TestFailure {
        fn build(self) -> RunCacheServiceError {
            match self {
                Self::Retriable => RunCacheServiceError::Rpc(tonic::Status::unavailable("down")),
                Self::NonRetriable => {
                    RunCacheServiceError::Rpc(tonic::Status::invalid_argument("bad request"))
                }
            }
        }
    }

    /// Test double for `TelemetryDispatcher` tests: records every batch it's
    /// asked to submit, and fails the first `fail_count` calls with a
    /// configurable error before succeeding.
    #[derive(Default)]
    struct TelemetryTestClient {
        batches: Mutex<Vec<Vec<ClientTelemetryEvent>>>,
        fail_count: std::sync::atomic::AtomicUsize,
        failure: Option<TestFailure>,
    }

    impl TelemetryTestClient {
        fn failing(fail_count: usize, failure: TestFailure) -> Self {
            Self {
                batches: Mutex::new(Vec::new()),
                fail_count: std::sync::atomic::AtomicUsize::new(fail_count),
                failure: Some(failure),
            }
        }

        fn batches(&self) -> Vec<Vec<ClientTelemetryEvent>> {
            self.batches.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl RunCacheServiceClient for TelemetryTestClient {
        async fn validate_client_version(
            &self,
        ) -> Result<ClientVersionStatus, RunCacheServiceError> {
            Ok(ClientVersionStatus::Supported)
        }

        async fn submit_enriched_sql(
            &self,
            _request: SubmitEnrichedSqlRequest,
        ) -> Result<SubmitSqlResponse, RunCacheServiceError> {
            Err(RunCacheServiceError::Disabled)
        }

        async fn submit_values(
            &self,
            _request: SubmitValuesRequest,
        ) -> Result<SubmitSqlResponse, RunCacheServiceError> {
            Err(RunCacheServiceError::Disabled)
        }

        async fn confirm_execution(
            &self,
            _request: ConfirmExecutionRequest,
        ) -> Result<ConfirmExecutionResponse, RunCacheServiceError> {
            Err(RunCacheServiceError::Disabled)
        }

        async fn submit_telemetry_batch(
            &self,
            request: dbt_state::proto::query_cache::SubmitTelemetryBatchRequest,
        ) -> Result<dbt_state::proto::query_cache::SubmitTelemetryBatchResponse, RunCacheServiceError>
        {
            if self
                .fail_count
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                    (count > 0).then(|| count - 1)
                })
                .is_ok()
            {
                let failure = self.failure.unwrap_or(TestFailure::Retriable);
                return Err(failure.build());
            }
            self.batches.lock().unwrap().push(request.events);
            Ok(dbt_state::proto::query_cache::SubmitTelemetryBatchResponse { success: true })
        }
    }

    fn test_telemetry_event(event_order: i64) -> ClientTelemetryEvent {
        session_start_event(Struct::default(), event_order)
    }

    #[test]
    fn enriched_sql_telemetry_counts_dependencies_without_existing_target() {
        let request = SubmitEnrichedSqlRequest {
            target_table: Some("db.schema.target".to_string()),
            tables: vec![TableModifiedInfo {
                name: "db.schema.dependency".to_string(),
                last_modified_epoch: Some(1),
                kind: DependencyKind::Unknown as i32,
            }],
            ..Default::default()
        };

        assert_eq!(
            enriched_sql_prepared_telemetry_input(&request).num_dependencies,
            Some(1)
        );
    }

    #[dbt_runtime::test]
    async fn flush_buffer_delivers_and_clears_buffer_on_success() {
        let client: dbt_state::service_client::SharedRunCacheServiceClient =
            Arc::new(TelemetryTestClient::default());
        let mut buffer: Vec<QueuedTelemetryEvent> =
            (0..3).map(|i| (test_telemetry_event(i), 0)).collect();

        TelemetryDispatcher::flush_buffer(&client, &mut buffer).await;

        assert!(buffer.is_empty(), "successful flush must drain the buffer");
    }

    #[dbt_runtime::test]
    async fn flush_buffer_caps_each_rpc_at_max_batch_size() {
        let client_arc = Arc::new(TelemetryTestClient::default());
        let client: dbt_state::service_client::SharedRunCacheServiceClient = client_arc.clone();
        let total = TELEMETRY_MAX_BATCH_SIZE * 2 + 20;
        let mut buffer: Vec<QueuedTelemetryEvent> = (0..total as i64)
            .map(|i| (test_telemetry_event(i), 0))
            .collect();

        TelemetryDispatcher::flush_buffer(&client, &mut buffer).await;

        assert!(buffer.is_empty());
        let batches = client_arc.batches();
        assert!(
            batches
                .iter()
                .all(|batch| batch.len() <= TELEMETRY_MAX_BATCH_SIZE),
            "no single SubmitTelemetryBatch RPC may exceed the batch cap: {batches:?}",
        );
        assert_eq!(batches.iter().map(Vec::len).sum::<usize>(), total);
    }

    #[dbt_runtime::test]
    async fn flush_buffer_requeues_retriable_failures_with_incremented_retry_count() {
        let client: dbt_state::service_client::SharedRunCacheServiceClient = Arc::new(
            TelemetryTestClient::failing(usize::MAX, TestFailure::Retriable),
        );
        let mut buffer: Vec<QueuedTelemetryEvent> = vec![(test_telemetry_event(0), 0)];

        TelemetryDispatcher::flush_buffer(&client, &mut buffer).await;
        assert_eq!(buffer.len(), 1);
        assert_eq!(buffer[0].1, 1, "retriable failure increments retry_count");

        TelemetryDispatcher::flush_buffer(&client, &mut buffer).await;
        assert_eq!(buffer[0].1, 2);

        TelemetryDispatcher::flush_buffer(&client, &mut buffer).await;
        assert_eq!(buffer[0].1, 3);

        // One more attempt exceeds `TELEMETRY_MAX_RETRY_COUNT`: dropped, not requeued.
        TelemetryDispatcher::flush_buffer(&client, &mut buffer).await;
        assert!(
            buffer.is_empty(),
            "event exceeding max retries must be dropped"
        );
    }

    #[dbt_runtime::test]
    async fn flush_buffer_drops_batch_on_non_retriable_error() {
        let client: dbt_state::service_client::SharedRunCacheServiceClient = Arc::new(
            TelemetryTestClient::failing(usize::MAX, TestFailure::NonRetriable),
        );
        let mut buffer: Vec<QueuedTelemetryEvent> = vec![(test_telemetry_event(0), 0)];

        TelemetryDispatcher::flush_buffer(&client, &mut buffer).await;

        assert!(
            buffer.is_empty(),
            "a non-retriable error must drop the batch outright, not requeue it"
        );
    }

    #[dbt_runtime::test]
    async fn dispatcher_flush_terminates_instead_of_hanging() {
        // Regression test: `flush()` closes the dispatcher's `Sender` and
        // awaits the worker task, which only exits once
        // `mpsc::Receiver::recv` returns `None` — which requires every
        // `Sender` clone, including any the worker task itself might hold,
        // to be dropped. If the worker ever holds on to a `Sender` clone
        // (e.g. to requeue retries through the channel instead of the local
        // buffer), this hangs forever.
        let client = Arc::new(TelemetryTestClient::default());
        let dispatcher = TelemetryDispatcher::spawn(client.clone());
        dispatcher.send(test_telemetry_event(0)).await;
        dispatcher.send(test_telemetry_event(1)).await;

        tokio::time::timeout(std::time::Duration::from_secs(5), dispatcher.flush())
            .await
            .expect("flush() must terminate, not hang");

        assert_eq!(client.batches().iter().flatten().count(), 2);
    }

    #[derive(Debug)]
    struct TestExtendedCtx;

    impl ExtendedCtx for TestExtendedCtx {
        fn as_any(&self) -> &dyn Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }

        fn into_any(self: Box<Self>) -> Box<dyn Any> {
            self
        }

        fn on_test_failure(
            &self,
            _ctx: &TaskRunnerCtx,
            _node: &Arc<dyn crate::task::Task>,
        ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            Box::pin(async {})
        }

        fn is_sidecar(&self) -> bool {
            false
        }
    }

    struct TestCompiledSqlCache;

    impl crate::CompiledSqlCache for TestCompiledSqlCache {
        fn get_compiled_sql_path(
            &self,
            _io: &dbt_common::io_args::IoArgs,
            common: &dbt_schemas::schemas::CommonAttributes,
        ) -> PathBuf {
            Path::new("target").join(&common.unique_id)
        }

        fn try_get_compiled_sql(
            &self,
            _io: &dbt_common::io_args::IoArgs,
            _common: &dbt_schemas::schemas::CommonAttributes,
        ) -> Option<(String, Vec<MacroSpan>, Vec<ReclassifySpan>)> {
            None
        }

        fn set_compiled_sql(
            &self,
            _io: &dbt_common::io_args::IoArgs,
            _common: &dbt_schemas::schemas::CommonAttributes,
            _rendered_sql_maybe_with_cte: &str,
            _spans: &dyn CompiledSpans,
        ) -> FsResult<()> {
            Ok(())
        }

        fn clear(&self, _unique_id: &str) {}
    }

    struct TestAdhocRunner;

    impl crate::AdhocRunner for TestAdhocRunner {
        fn run_adhoc<'a>(
            self: Arc<Self>,
            _instruction: &'a dbt_scheduler::instructions::Instruction,
            _rendered_sql: &'a str,
            _unique_id: Option<&'a str>,
            _adapter: Option<Arc<Adapter>>,
            _connection: &'a mut Option<Box<dyn dbt_adbc::Connection>>,
        ) -> Pin<Box<dyn Future<Output = FsResult<(Vec<RecordBatch>, SchemaRef)>> + Send + 'a>>
        {
            Box::pin(async { Ok((Vec::new(), Arc::new(Schema::empty()))) })
        }
    }

    pub(crate) struct EmptySourcesExtractor;

    impl SourcesExtractor for EmptySourcesExtractor {
        fn extract_upstreams(
            &self,
            _adapter_type: AdapterType,
            _sql: &str,
            _default_catalog: &str,
            _default_schema: &str,
            _quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            Ok(ExtractedUpstreams::default())
        }

        fn extract_standalone_expression_upstreams(
            &self,
            _adapter_type: AdapterType,
            _sql: &str,
            _default_catalog: &str,
            _default_schema: &str,
            _quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            Ok(ExtractedUpstreams::default())
        }
    }

    struct FailingSourcesExtractor;

    fn synthetic_extraction_error() -> Box<FsError> {
        fs_err!(ErrorCode::Generic, "synthetic extraction failure")
    }

    impl SourcesExtractor for FailingSourcesExtractor {
        fn extract_upstreams(
            &self,
            _adapter_type: AdapterType,
            _sql: &str,
            _default_catalog: &str,
            _default_schema: &str,
            _quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            Err(Box::new(synthetic_frontend_error()))
        }

        fn extract_standalone_expression_upstreams(
            &self,
            _adapter_type: AdapterType,
            _sql: &str,
            _default_catalog: &str,
            _default_schema: &str,
            _quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            Err(Box::new(synthetic_frontend_error()))
        }
    }

    struct ExpressionOnlySourcesExtractor;

    impl SourcesExtractor for ExpressionOnlySourcesExtractor {
        fn extract_upstreams(
            &self,
            _adapter_type: AdapterType,
            _sql: &str,
            _default_catalog: &str,
            _default_schema: &str,
            _quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            Err(Box::new(synthetic_frontend_error()))
        }

        fn extract_standalone_expression_upstreams(
            &self,
            _adapter_type: AdapterType,
            sql: &str,
            _default_catalog: &str,
            _default_schema: &str,
            _quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            if sql == "'alice'" {
                Ok(ExtractedUpstreams::default())
            } else if sql == "(select max(id) from raw.users)" {
                Ok(vec![FullyQualifiedName::new("db", "raw", "users").into()].into())
            } else {
                Err(Box::new(synthetic_frontend_error()))
            }
        }
    }

    /// Returns one regular table and one stage reference.
    struct StageSourcesExtractor;

    impl StageSourcesExtractor {
        fn upstreams() -> Vec<NamedReference<FullyQualifiedName>> {
            vec![
                FullyQualifiedName::new("db", "s", "t").into(),
                FullyQualifiedName::new("db", "s", "@S.STG").into(),
            ]
        }
    }

    impl SourcesExtractor for StageSourcesExtractor {
        fn extract_upstreams(
            &self,
            _adapter_type: AdapterType,
            _sql: &str,
            _default_catalog: &str,
            _default_schema: &str,
            _quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            Ok(Self::upstreams().into())
        }

        fn extract_standalone_expression_upstreams(
            &self,
            _adapter_type: AdapterType,
            _sql: &str,
            _default_catalog: &str,
            _default_schema: &str,
            _quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            Ok(Self::upstreams().into())
        }
    }

    /// Returns only a stage reference.
    struct StageOnlySourcesExtractor;

    impl SourcesExtractor for StageOnlySourcesExtractor {
        fn extract_upstreams(
            &self,
            _adapter_type: AdapterType,
            _sql: &str,
            _default_catalog: &str,
            _default_schema: &str,
            _quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            Ok(vec![FullyQualifiedName::new("db", "s", "@S.STG").into()].into())
        }

        fn extract_standalone_expression_upstreams(
            &self,
            adapter_type: AdapterType,
            sql: &str,
            catalog: &str,
            schema: &str,
            ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            self.extract_upstreams(adapter_type, sql, catalog, schema, ignore_case)
        }
    }

    #[test]
    fn parse_sql_relations_for_adapter_reports_stage_references() {
        let type_ops = DefaultTypeOps::new(AdapterType::Snowflake);
        let parsed = parse_sql_relations_for_adapter(
            AdapterType::Snowflake,
            "select * from t, @s.stg",
            "db",
            "s",
            false,
            &StageSourcesExtractor,
            &type_ops,
        )
        .expect("stage references should not fail parsing");

        assert_eq!(
            parsed.relations.keys().cloned().collect::<Vec<_>>(),
            vec![fqn_of("db", "s", "t")]
        );
        assert_eq!(
            parsed.unsupported_references,
            BTreeSet::from(["@S.STG".to_string()])
        );
    }

    #[dbt_runtime::test]
    async fn model_reading_stage_directly_has_incomplete_metadata() {
        let ctx = test_task_runner_ctx_with_mode_and_sources_extractor(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(StageOnlySourcesExtractor),
        );
        let adapter = ctx
            .adapter_store()
            .get(AdapterType::Snowflake)
            .expect("mock adapter");
        let ctx = ctx_with_adapter_in_env(&ctx, &adapter);
        let model = make_model(
            "model.test.reads_stage",
            "db",
            "s",
            "reads_stage",
            DbtMaterialization::Table,
        );

        let deps = collect_query_dependencies(&ctx, model.as_ref(), "select 1", false)
            .await
            .expect("stage references should fail open");

        assert!(!deps.metadata_complete);
    }

    #[dbt_runtime::test]
    async fn view_reading_stage_directly_stays_complete() {
        let ctx = test_task_runner_ctx_with_mode_and_sources_extractor(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(StageSourcesExtractor),
        );
        let model = make_model(
            "model.test.view_reads_stage",
            "db",
            "s",
            "view_reads_stage",
            DbtMaterialization::View,
        );

        let deps = collect_query_dependencies(&ctx, model.as_ref(), "select 1", true)
            .await
            .expect("views skip dependency collection");

        assert!(deps.metadata_complete);
    }

    #[dbt_runtime::test]
    async fn custom_materialization_reading_stage_has_incomplete_metadata() {
        let ctx = test_task_runner_ctx_with_mode_and_sources_extractor(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(StageOnlySourcesExtractor),
        );
        let adapter = ctx
            .adapter_store()
            .get(AdapterType::Snowflake)
            .expect("mock adapter");
        let ctx = ctx_with_adapter_in_env(&ctx, &adapter);
        let model = make_model(
            "model.test.custom_reads_stage",
            "db",
            "s",
            "custom_reads_stage",
            DbtMaterialization::Unknown("custom_table".to_string()),
        );

        let deps = query_dependencies_for_parse_error(
            &ctx,
            model.as_ref(),
            "select 1",
            synthetic_extraction_error(),
        )
        .await
        .expect("stage references should fail open");

        assert!(!deps.metadata_complete);
    }

    /// Returns a table and a named stage with its details, the stage also as a
    /// table named by its location, like the SQL frontend does.
    struct NamedStageSourcesExtractor {
        with_table: bool,
    }

    impl NamedStageSourcesExtractor {
        fn upstreams(&self) -> ExtractedUpstreams {
            let mut tables = vec![FullyQualifiedName::new("db", "s", "@stg/2024/").into()];
            if self.with_table {
                tables.push(FullyQualifiedName::new("db", "s", "t").into());
            }
            ExtractedUpstreams {
                tables,
                stages: BTreeSet::from([StageReference {
                    location: "@stg/2024/".to_string(),
                    pattern: Some(".*csv".to_string()),
                }]),
                ..Default::default()
            }
        }
    }

    impl SourcesExtractor for NamedStageSourcesExtractor {
        fn extract_upstreams(
            &self,
            _adapter_type: AdapterType,
            _sql: &str,
            _default_catalog: &str,
            _default_schema: &str,
            _quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            Ok(self.upstreams())
        }

        fn extract_standalone_expression_upstreams(
            &self,
            _adapter_type: AdapterType,
            _sql: &str,
            _default_catalog: &str,
            _default_schema: &str,
            _quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            Ok(self.upstreams())
        }
    }

    /// The name the dbt State service gives the stage
    /// [`NamedStageSourcesExtractor`] returns, read by a model in `db.s`.
    const NAMED_STAGE: &str = r#"@"DB"."S"."STG"/2024/ (PATTERN => '.*csv')"#;

    #[test]
    fn parse_sql_relations_for_adapter_tracks_named_stages() {
        let type_ops = DefaultTypeOps::new(AdapterType::Snowflake);
        let parsed = parse_sql_relations_for_adapter(
            AdapterType::Snowflake,
            "select * from t, @stg/2024/ (pattern => '.*csv')",
            "db",
            "s",
            false,
            &NamedStageSourcesExtractor { with_table: true },
            &type_ops,
        )
        .expect("stage references should not fail parsing");

        assert_eq!(
            parsed.relations.keys().cloned().collect::<Vec<_>>(),
            vec![fqn_of("db", "s", "t")]
        );
        assert!(parsed.unsupported_references.is_empty());
        assert_eq!(
            parsed.stages.keys().map(String::as_str).collect::<Vec<_>>(),
            [NAMED_STAGE]
        );
        assert_eq!(
            parsed.stages[NAMED_STAGE].list_sql,
            r#"LIST @"DB"."S"."STG"/2024/ PATTERN = '.*csv'"#
        );
    }

    #[dbt_runtime::test]
    async fn model_reading_named_stage_directly_tracks_it() {
        let ctx = test_task_runner_ctx_with_mode_and_sources_extractor(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(NamedStageSourcesExtractor { with_table: false }),
        );
        let adapter = ctx
            .adapter_store()
            .get(AdapterType::Snowflake)
            .expect("mock adapter");
        let ctx = ctx_with_adapter_in_env(&ctx, &adapter);
        let model = make_model(
            "model.test.reads_stage",
            "db",
            "s",
            "reads_stage",
            DbtMaterialization::Table,
        );

        let deps = collect_query_dependencies(&ctx, model.as_ref(), "select 1", false)
            .await
            .expect("named stages are tracked");

        assert!(deps.metadata_complete);
        assert_eq!(
            deps.stages.keys().map(String::as_str).collect::<Vec<_>>(),
            [NAMED_STAGE]
        );
        assert!(deps.seen_tables.is_empty());
        assert!(deps.parser_seen_relations.is_empty());
    }

    #[dbt_runtime::test]
    async fn custom_materialization_reading_named_stage_tracks_it() {
        let ctx = test_task_runner_ctx_with_mode_and_sources_extractor(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(NamedStageSourcesExtractor { with_table: false }),
        );
        let adapter = ctx
            .adapter_store()
            .get(AdapterType::Snowflake)
            .expect("mock adapter");
        let ctx = ctx_with_adapter_in_env(&ctx, &adapter);
        let model = make_model(
            "model.test.custom_reads_stage",
            "db",
            "s",
            "custom_reads_stage",
            DbtMaterialization::Unknown("custom_table".to_string()),
        );

        let deps = query_dependencies_for_parse_error(
            &ctx,
            model.as_ref(),
            "select 1",
            synthetic_extraction_error(),
        )
        .await
        .expect("named stages are tracked");

        assert!(deps.metadata_complete);
        assert_eq!(
            deps.stages.keys().map(String::as_str).collect::<Vec<_>>(),
            [NAMED_STAGE]
        );
    }

    #[dbt_runtime::test]
    async fn stages_are_sent_as_tables_with_their_last_modified_epoch() {
        let model = make_model(
            "model.test.reads_stage",
            "db",
            "s",
            "reads_stage",
            DbtMaterialization::Table,
        );
        let ctx = test_task_runner_ctx_with_nodes(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(EmptySourcesExtractor),
            nodes_from(vec![model.clone()], vec![]),
            ["model.test.reads_stage".to_string()].into_iter().collect(),
        );
        let stage = |name: &str| StageDependency {
            name: name.to_string(),
            list_sql: format!("LIST {name}"),
        };
        let listed = r#"@"DB"."S"."LISTED""#;
        let unlisted = r#"@"DB"."S"."UNLISTED""#;
        ctx.inner
            .run_cache_ctx
            .run_cache_metadata
            .insert_last_modified_epoch(listed, Some(1694505600000));

        // Speculative: reads the cache only, so the unlisted stage has no epoch
        let tables = collect_table_modified_infos(
            &ctx,
            model.as_ref(),
            false,
            &BTreeSet::new(),
            &BTreeMap::new(),
            &BTreeSet::new(),
            &BTreeMap::from([
                (listed.to_string(), stage(listed)),
                (unlisted.to_string(), stage(unlisted)),
            ]),
            true,
        )
        .await
        .unwrap();

        assert!(tables.metadata_complete);
        assert!(tables.tables.contains(&TableModifiedInfo {
            name: listed.to_string(),
            last_modified_epoch: Some(1694505600000),
            kind: DependencyKind::Unknown as i32,
        }));
        assert!(tables.tables.contains(&TableModifiedInfo {
            name: unlisted.to_string(),
            last_modified_epoch: None,
            kind: DependencyKind::Unknown as i32,
        }));
    }

    /// Returns the given tables, table-valued functions and stages.
    #[derive(Default)]
    struct TableFunctionSourcesExtractor {
        tables: Vec<FullyQualifiedName>,
        table_functions: Vec<TableFunctionReference>,
        stages: Vec<StageReference>,
    }

    impl TableFunctionSourcesExtractor {
        fn upstreams(&self) -> ExtractedUpstreams {
            ExtractedUpstreams {
                tables: self.tables.iter().cloned().map(Into::into).collect(),
                table_functions: self.table_functions.iter().cloned().collect(),
                stages: self.stages.iter().cloned().collect(),
            }
        }
    }

    /// `table_changes` reading `db.s.<table>`.
    fn table_changes(table: &str) -> TableFunctionReference {
        TableFunctionReference {
            name: "table_changes".to_string(),
            sql: Some(format!("table_changes('db.s.{table}', 0)")),
        }
    }

    /// A reply that resolves each call to the matching table.
    fn resolved(tables: &[[&str; 3]]) -> ExtractTableReferencesResponse {
        ExtractTableReferencesResponse {
            results: tables
                .iter()
                .map(|parts| SqlTableReferences {
                    parsed: true,
                    references: vec![TableReference {
                        parts: parts.iter().map(|p| p.to_string()).collect(),
                        fqn: format!("\"{}\"", parts.join("\".\"")),
                    }],
                    unresolved_references: vec![],
                })
                .collect(),
        }
    }

    /// The name the run cache gives the table `db.s.<table>`, as the target
    /// of a model.
    fn tvf_source_fqn(table: &str) -> String {
        let model = make_model(
            "model.test.source",
            "db",
            "s",
            table,
            DbtMaterialization::Table,
        );
        relation_for_node(model.as_ref()).unwrap().0
    }

    impl SourcesExtractor for TableFunctionSourcesExtractor {
        fn extract_upstreams(
            &self,
            _adapter_type: AdapterType,
            _sql: &str,
            _default_catalog: &str,
            _default_schema: &str,
            _quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            Ok(self.upstreams())
        }

        fn extract_standalone_expression_upstreams(
            &self,
            _adapter_type: AdapterType,
            _sql: &str,
            _default_catalog: &str,
            _default_schema: &str,
            _quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            Ok(self.upstreams())
        }
    }

    #[test]
    fn parse_sql_relations_for_adapter_reports_table_functions() {
        let type_ops = DefaultTypeOps::new(AdapterType::Databricks);
        let parsed = parse_sql_relations_for_adapter(
            AdapterType::Databricks,
            "select * from t, table_changes('db.s.src', 0)",
            "db",
            "s",
            false,
            &TableFunctionSourcesExtractor {
                tables: vec![FullyQualifiedName::new("db", "s", "t")],
                table_functions: vec![table_changes("src")],
                ..Default::default()
            },
            &type_ops,
        )
        .expect("table functions should not fail parsing");

        assert_eq!(parsed.relations.len(), 1);
        assert!(parsed.unsupported_references.is_empty());
        assert_eq!(
            parsed.table_functions,
            BTreeSet::from([table_changes("src")])
        );
    }

    #[test]
    fn parse_sql_relations_for_adapter_without_table_functions_has_no_unsupported_references() {
        let type_ops = DefaultTypeOps::new(AdapterType::Databricks);
        let parsed = parse_sql_relations_for_adapter(
            AdapterType::Databricks,
            "select * from t, range(10)",
            "db",
            "s",
            false,
            &TableFunctionSourcesExtractor {
                tables: vec![FullyQualifiedName::new("db", "s", "t")],
                ..Default::default()
            },
            &type_ops,
        )
        .expect("parse");

        assert_eq!(parsed.relations.len(), 1);
        assert!(parsed.unsupported_references.is_empty());
        assert!(parsed.table_functions.is_empty());
    }

    /// A context whose model reads what `extractor` returns, with `client` as
    /// the dbt State service and a view traverser that finds no views.
    fn table_function_ctx(
        client: Option<Arc<RecordingRunCacheClient>>,
        extractor: TableFunctionSourcesExtractor,
    ) -> TaskRunnerCtx {
        let extractor: Arc<dyn SourcesExtractor> = Arc::new(extractor);
        let traverser = ViewDefinitionTraverser::new(
            Arc::new(MockMetadataAdapter::with_response(
                MockFreshnessResponse::Ok(Vec::new()),
            )),
            Arc::clone(&extractor),
        );
        let ctx = test_task_runner_ctx_with_view_traverser(
            client.map(|client| client as dbt_state::service_client::SharedRunCacheServiceClient),
            RunCacheMode::ReadWrite,
            false,
            extractor,
            Nodes::default(),
            BTreeSet::new(),
            Some(Arc::new(traverser)),
        );
        let adapter = ctx
            .adapter_store()
            .get(AdapterType::Snowflake)
            .expect("mock adapter");
        ctx_with_adapter_in_env(&ctx, &adapter)
    }

    fn table_model(name: &str) -> Arc<DbtModel> {
        make_model(
            &format!("model.test.{name}"),
            "db",
            "s",
            name,
            DbtMaterialization::Table,
        )
    }

    #[dbt_runtime::test]
    async fn model_reading_table_function_directly_resolves_its_source() {
        let client = Arc::new(RecordingRunCacheClient::with_table_references(vec![
            resolved(&[["db", "s", "src"]]),
        ]));
        let ctx = table_function_ctx(
            Some(client.clone()),
            TableFunctionSourcesExtractor {
                table_functions: vec![table_changes("src")],
                ..Default::default()
            },
        );
        let model = table_model("reads_tvf");

        let deps = collect_query_dependencies(&ctx, model.as_ref(), "select 1", false)
            .await
            .expect("collect");

        assert!(deps.metadata_complete);
        assert!(deps.seen_tables.contains(&tvf_source_fqn("src")));
        assert!(
            deps.parser_seen_relations
                .contains_key(&tvf_source_fqn("src"))
        );
        let requests = client.extract_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].sqls,
            ["SELECT * FROM table_changes('db.s.src', 0)"]
        );
        assert_eq!(requests[0].default_catalog, "db");
        assert_eq!(requests[0].default_schema.as_deref(), Some("s"));
    }

    #[dbt_runtime::test]
    async fn model_reading_table_and_table_function_resolves() {
        let client = Arc::new(RecordingRunCacheClient::with_table_references(vec![
            resolved(&[["db", "s", "src"]]),
        ]));
        let ctx = table_function_ctx(
            Some(client),
            TableFunctionSourcesExtractor {
                tables: vec![FullyQualifiedName::new("db", "s", "t")],
                table_functions: vec![table_changes("src")],
                ..Default::default()
            },
        );
        let model = table_model("reads_table_and_tvf");

        let deps = collect_query_dependencies(&ctx, model.as_ref(), "select 1", false)
            .await
            .expect("collect");

        assert!(deps.metadata_complete);
        assert!(deps.seen_tables.contains(&tvf_source_fqn("t")));
        assert!(deps.seen_tables.contains(&tvf_source_fqn("src")));
    }

    #[dbt_runtime::test]
    async fn custom_materialization_reading_table_function_resolves() {
        let client = Arc::new(RecordingRunCacheClient::with_table_references(vec![
            resolved(&[["db", "s", "src"]]),
        ]));
        let ctx = table_function_ctx(
            Some(client.clone()),
            TableFunctionSourcesExtractor {
                table_functions: vec![table_changes("src")],
                ..Default::default()
            },
        );
        let model = make_model(
            "model.test.custom_reads_tvf",
            "db",
            "s",
            "custom_reads_tvf",
            DbtMaterialization::Unknown("custom_table".to_string()),
        );

        let deps = query_dependencies_for_parse_error(
            &ctx,
            model.as_ref(),
            "select 1",
            synthetic_extraction_error(),
        )
        .await
        .expect("collect");

        // Resolved from the SQL, without falling back to the manifest graph.
        assert!(deps.metadata_complete);
        assert_eq!(deps.seen_tables, BTreeSet::from([tvf_source_fqn("src")]));
        assert_eq!(client.extract_requests().len(), 1);
    }

    #[dbt_runtime::test]
    async fn model_with_unresolved_table_function_runs_without_state() {
        let unresolved = ExtractTableReferencesResponse {
            results: vec![SqlTableReferences {
                parsed: true,
                references: vec![],
                unresolved_references: vec!["read_files('/x')".to_string()],
            }],
        };
        let client = Arc::new(RecordingRunCacheClient::with_table_references(vec![
            unresolved,
        ]));
        let ctx = table_function_ctx(
            Some(client),
            TableFunctionSourcesExtractor {
                table_functions: vec![TableFunctionReference {
                    name: "read_files".to_string(),
                    sql: Some("read_files('/x')".to_string()),
                }],
                ..Default::default()
            },
        );
        let model = table_model("reads_files");

        let deps = collect_query_dependencies(&ctx, model.as_ref(), "select 1", false)
            .await
            .expect("table functions should fail open");

        assert!(!deps.metadata_complete);
    }

    #[dbt_runtime::test]
    async fn model_with_table_function_and_no_client_runs_without_state() {
        let ctx = table_function_ctx(
            None,
            TableFunctionSourcesExtractor {
                table_functions: vec![table_changes("src")],
                ..Default::default()
            },
        );
        let model = table_model("reads_tvf_no_client");

        let deps = collect_query_dependencies(&ctx, model.as_ref(), "select 1", false)
            .await
            .expect("table functions should fail open");

        assert!(!deps.metadata_complete);
    }

    #[dbt_runtime::test]
    async fn table_function_with_user_stage_skips_resolution() {
        let client = Arc::new(RecordingRunCacheClient::with_table_references(vec![
            resolved(&[["db", "s", "src"]]),
        ]));
        let ctx = table_function_ctx(
            Some(client.clone()),
            TableFunctionSourcesExtractor {
                table_functions: vec![table_changes("src")],
                stages: vec![StageReference {
                    location: "@~/f.csv".to_string(),
                    pattern: None,
                }],
                ..Default::default()
            },
        );
        let model = table_model("reads_tvf_and_user_stage");

        let deps = collect_query_dependencies(&ctx, model.as_ref(), "select 1", false)
            .await
            .expect("unsupported references should fail open");

        assert!(!deps.metadata_complete);
        assert!(client.extract_requests().is_empty());
    }

    #[dbt_runtime::test]
    async fn table_function_reading_own_target_is_declared_once() {
        let client = Arc::new(RecordingRunCacheClient::with_table_references(vec![
            resolved(&[["db", "s", "incremental"]]),
        ]));
        let ctx = table_function_ctx(
            Some(client),
            TableFunctionSourcesExtractor {
                table_functions: vec![table_changes("incremental")],
                ..Default::default()
            },
        );
        let model = table_model("incremental");
        let target = tvf_source_fqn("incremental");
        ctx.inner
            .run_cache_ctx
            .run_cache_metadata
            .insert_last_modified_epoch(&target, Some(123));

        let deps = collect_query_dependencies(&ctx, model.as_ref(), "select 1", false)
            .await
            .expect("collect");
        assert!(deps.metadata_complete);
        let tables = collect_table_modified_infos(
            &ctx,
            model.as_ref(),
            false,
            &deps.seen_tables,
            &deps.parser_seen_relations,
            &deps.unresolvable_tables,
            &deps.stages,
            false,
        )
        .await
        .unwrap();

        assert!(tables.metadata_complete);
        let declared = tables.tables.iter().filter(|t| t.name == target).count();
        assert_eq!(declared, 1);
    }

    #[dbt_runtime::test]
    async fn speculative_build_sends_table_function_source_without_epoch() {
        let client = Arc::new(RecordingRunCacheClient::with_table_references(vec![
            resolved(&[["db", "s", "src"]]),
        ]));
        let ctx = table_function_ctx(
            Some(client),
            TableFunctionSourcesExtractor {
                table_functions: vec![table_changes("src")],
                ..Default::default()
            },
        );
        let model = table_model("reads_tvf_speculative");

        let deps = collect_query_dependencies(&ctx, model.as_ref(), "select 1", false)
            .await
            .expect("collect");
        let tables = collect_table_modified_infos(
            &ctx,
            model.as_ref(),
            false,
            &deps.seen_tables,
            &deps.parser_seen_relations,
            &deps.unresolvable_tables,
            &deps.stages,
            true,
        )
        .await
        .unwrap();

        // The prefetch has not seen the source, and a speculative build
        // queries nothing: the source is sent without an epoch ("now").
        assert!(tables.tables.contains(&TableModifiedInfo {
            name: tvf_source_fqn("src"),
            last_modified_epoch: None,
            kind: DependencyKind::Unknown as i32,
        }));
    }

    fn synthetic_frontend_error() -> FrontendError {
        FrontendError::new(
            FrontendErrorCode::Unexpected,
            CodeLocation::default(),
            "synthetic extraction failure",
        )
    }

    fn task_result_with_sql(sql: &str) -> TaskResult {
        TaskResult {
            sql_instruction: dbt_scheduler::instructions::SqlInstruction {
                sql: sql.to_string(),
                ..Default::default()
            },
            config_map: Arc::new(SccHashMap::default()),
            lp_instruction: None,
        }
    }

    pub(crate) fn test_task_runner_ctx(
        run_cache_service_client: Option<dbt_state::service_client::SharedRunCacheServiceClient>,
    ) -> TaskRunnerCtx {
        test_task_runner_ctx_with_mode(run_cache_service_client, RunCacheMode::ReadWrite)
    }

    fn test_task_runner_ctx_with_mode(
        run_cache_service_client: Option<dbt_state::service_client::SharedRunCacheServiceClient>,
        run_cache_mode: RunCacheMode,
    ) -> TaskRunnerCtx {
        test_task_runner_ctx_with_mode_and_full_refresh(
            run_cache_service_client,
            run_cache_mode,
            false,
        )
    }

    fn test_task_runner_ctx_with_mode_and_full_refresh(
        run_cache_service_client: Option<dbt_state::service_client::SharedRunCacheServiceClient>,
        run_cache_mode: RunCacheMode,
        full_refresh: bool,
    ) -> TaskRunnerCtx {
        test_task_runner_ctx_with_mode_and_sources_extractor(
            run_cache_service_client,
            run_cache_mode,
            full_refresh,
            Arc::new(EmptySourcesExtractor),
        )
    }

    fn test_task_runner_ctx_with_mode_and_sources_extractor(
        run_cache_service_client: Option<dbt_state::service_client::SharedRunCacheServiceClient>,
        run_cache_mode: RunCacheMode,
        full_refresh: bool,
        sources_extractor: Arc<dyn SourcesExtractor>,
    ) -> TaskRunnerCtx {
        test_task_runner_ctx_with_nodes(
            run_cache_service_client,
            run_cache_mode,
            full_refresh,
            sources_extractor,
            Nodes::default(),
            BTreeSet::new(),
        )
    }

    pub(crate) fn test_task_runner_ctx_with_nodes(
        run_cache_service_client: Option<dbt_state::service_client::SharedRunCacheServiceClient>,
        run_cache_mode: RunCacheMode,
        full_refresh: bool,
        sources_extractor: Arc<dyn SourcesExtractor>,
        nodes: Nodes,
        selected_nodes: BTreeSet<String>,
    ) -> TaskRunnerCtx {
        test_task_runner_ctx_with_view_traverser(
            run_cache_service_client,
            run_cache_mode,
            full_refresh,
            sources_extractor,
            nodes,
            selected_nodes,
            None,
        )
    }

    fn test_task_runner_ctx_with_view_traverser(
        run_cache_service_client: Option<dbt_state::service_client::SharedRunCacheServiceClient>,
        run_cache_mode: RunCacheMode,
        full_refresh: bool,
        sources_extractor: Arc<dyn SourcesExtractor>,
        nodes: Nodes,
        selected_nodes: BTreeSet<String>,
        view_traverser: Option<Arc<ViewDefinitionTraverser>>,
    ) -> TaskRunnerCtx {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::ERROR)
            .try_init();
        let span = tracing::error_span!("run_cache_service_test");
        let _guard = span.enter();

        let state_disabled_by =
            dbt_state::node_state_config::resolve_state_disabled_by(&nodes, &selected_nodes);
        let resolver_state = Arc::new(test_resolver_state_with_nodes(nodes));
        let args = RunTasksArgs {
            run_cache_mode,
            run_cache_service: true,
            full_refresh,
            ..Default::default()
        };
        let schedule = Schedule {
            selected_nodes,
            ..Default::default()
        };

        let inner = TaskRunnerCtxInner::new(
            Arc::new(args),
            "worker-0".to_string(),
            schedule,
            BTreeMap::new(),
            SccHashMap::default(),
            Box::new(TestExtendedCtx),
            Arc::new(TestCompiledSqlCache),
            Arc::new(TestAdhocRunner),
            &resolver_state,
            Default::default(),
            Arc::new(crate::span_manager::SpanManager::new_empty()),
            Execute::Remote,
            test_adapter_globals(&resolver_state.dbt_profile),
            sources_extractor,
            Arc::new(crate::sql_rewriter::DefaultSqlRewriter),
            RunCacheCtx {
                run_cache_metadata: Arc::new(RunCacheMetadataCache::new()),
                run_cache_dev_cloned_nodes: SccHashMap::default(),
                on_run_end_executions: SccHashMap::default(),
                run_cache_deferred_fqns: BTreeSet::new(),
                run_cache_service_requested: true,
                run_cache_service_config: Some(RunCacheServiceConfig::disabled()),
                run_cache_service_client,
                state_disabled_by,
                state_explain_log_path: None,
                view_traverser,
                table_function_resolutions: Default::default(),
                heuristic_clock: std::sync::OnceLock::new(),
                prefetch: Default::default(),
                schema_prefetch: Default::default(),
                dependency_kinds: std::sync::OnceLock::new(),
                selected_target_fqns: std::sync::OnceLock::new(),
                source_freshness_overrides: std::sync::OnceLock::new(),
                shared_event_order: SharedEventOrder::new(),
                telemetry_session_start: std::sync::OnceLock::new(),
                telemetry_session_ended: std::sync::atomic::AtomicBool::new(false),
                telemetry_dispatcher: std::sync::OnceLock::new(),
                redshift_case_sensitivity_enabled: tokio::sync::OnceCell::new(),
            },
        );

        TaskRunnerCtx {
            inner: Arc::new(inner),
            env: Arc::new(JinjaEnv::new(minijinja::Environment::new())),
            schema_cache: Arc::new(MockSchemaStore::new()),
            data_store: Arc::new(MockDataStore::new()),
            resolver_state,
            rendering_listener_factory: Arc::new(DefaultRenderingEventListenerFactory::default()),
            thread_id: 0,
        }
    }

    fn test_task_runner_ctx_with_db_config(db_config: DbConfig) -> TaskRunnerCtx {
        let mut ctx = test_task_runner_ctx(None);
        let adapter_globals = test_adapter_globals(&test_dbt_profile(db_config));
        Arc::get_mut(&mut ctx.inner)
            .expect("sole owner of inner right after construction")
            .adapter_globals = adapter_globals;
        ctx
    }

    /// Mock adapters for the adapters `profile` declares, with the scopes of the same profile.
    fn test_adapter_globals(profile: &DbtProfile) -> NodeAdapterGlobals {
        let store = AdapterStore::new_mock(
            profile.adapters.keys().copied().collect(),
            profile.default_adapter,
        )
        .expect("valid store");
        NodeAdapterGlobals::new(Arc::new(store), profile)
    }

    #[dbt_runtime::test]
    async fn run_cache_dialect_sets_plain_dialect_for_default_redshift() {
        let ctx = test_task_runner_ctx_with_db_config(DbConfig::Redshift(Box::default()));
        assert_eq!(run_cache_dialect(&ctx), "redshift");
    }

    #[dbt_runtime::test]
    async fn run_cache_dialect_sets_plain_dialect_for_non_redshift_adapter() {
        let ctx = test_task_runner_ctx(None);
        assert_eq!(run_cache_dialect(&ctx), "snowflake");
    }

    #[dbt_runtime::test]
    async fn run_cache_dialect_sets_normalization_dialect_for_redshift_case_sensitive() {
        let ctx = test_task_runner_ctx_with_db_config(DbConfig::Redshift(Box::default()));
        ctx.inner
            .run_cache_ctx
            .redshift_case_sensitivity_enabled
            .set(true)
            .expect("cell already initialized");

        assert_eq!(
            run_cache_dialect(&ctx),
            REDSHIFT_CASE_SENSITIVE_NORMALIZATION_DIALECT
        );
    }

    #[dbt_runtime::test]
    async fn run_cache_dialect_non_redshift_ignores_case_sensitivity_cell() {
        let ctx = test_task_runner_ctx(None);

        ctx.inner
            .run_cache_ctx
            .redshift_case_sensitivity_enabled
            .set(true)
            .expect("cell should be empty");

        assert_eq!(run_cache_dialect(&ctx), "snowflake");
    }

    #[dbt_runtime::test]
    async fn run_cache_service_redshift_case_sensitivity_enabled_defaults_false() {
        let ctx = test_task_runner_ctx_with_db_config(DbConfig::Redshift(Box::default()));

        let adapter = ctx
            .adapter_store()
            .get(AdapterType::Redshift)
            .expect("mock Redshift adapter");

        let ctx = ctx_with_adapter_in_env(&ctx, &adapter);

        run_cache_service_before_run(&ctx, true).await.unwrap();

        assert_eq!(
            ctx.inner
                .run_cache_ctx
                .redshift_case_sensitivity_enabled
                .get(),
            Some(&false)
        );
    }

    #[dbt_runtime::test]
    async fn run_cache_service_before_run_without_run_phase_skips_warehouse_work() {
        let ctx = test_task_runner_ctx_with_db_config(DbConfig::Redshift(Box::default()));

        let adapter = ctx
            .adapter_store()
            .get(AdapterType::Redshift)
            .expect("mock Redshift adapter");

        let ctx = ctx_with_adapter_in_env(&ctx, &adapter);

        run_cache_service_before_run(&ctx, false).await.unwrap();

        assert!(
            !ctx.inner.run_cache_ctx.prefetch.is_started(),
            "no last-modified prefetch without Run-phase tasks"
        );
        assert!(ctx.inner.run_cache_ctx.heuristic_clock.get().is_none());
        assert!(
            ctx.inner
                .run_cache_ctx
                .redshift_case_sensitivity_enabled
                .get()
                .is_none()
        );
    }

    fn clone_target(relation_type: Option<RelationType>) -> Arc<dyn BaseRelation> {
        create_relation(
            AdapterType::Snowflake,
            "database".to_string(),
            "schema".to_string(),
            Some("target".to_string()),
            relation_type,
            DEFAULT_RESOLVED_QUOTING,
        )
        .expect("valid relation")
        .into()
    }

    fn cached_clone_target_relation(
        ctx: &TaskRunnerCtx,
        adapter: &Adapter,
        relation_type: RelationType,
    ) -> Arc<dyn BaseRelation> {
        let relation = clone_target(Some(relation_type));
        let jinja_state = ctx.env.new_state_with_context(ctx.base_context_overlay());
        adapter
            .cache_added(&jinja_state, Arc::clone(&relation))
            .expect("cache relation");
        relation
    }

    #[test]
    fn drop_clone_target_before_clone_keeps_existing_table() {
        let ctx = test_task_runner_ctx(None);
        let adapter = ctx
            .adapter_store()
            .get(AdapterType::Snowflake)
            .expect("mock adapter");
        let target = cached_clone_target_relation(&ctx, &adapter, RelationType::Table);
        let cached = adapter
            .engine()
            .relation_cache()
            .get_relation(target.as_ref())
            .expect("table is cached before clone");
        assert_eq!(cached.relation().relation_type(), Some(RelationType::Table));

        let replaced = drop_clone_target_before_clone(&ctx, Arc::clone(&target))
            .expect("the table occupying the target is returned");
        assert_eq!(replaced.relation_type(), Some(RelationType::Table));

        let existing = adapter
            .engine()
            .relation_cache()
            .get_relation(target.as_ref())
            .expect("cached table remains");
        assert_eq!(
            existing.relation().relation_type(),
            Some(RelationType::Table)
        );
    }

    #[test]
    fn drop_clone_target_before_clone_drops_existing_view() {
        let ctx = test_task_runner_ctx(None);
        let adapter = ctx
            .adapter_store()
            .get(AdapterType::Snowflake)
            .expect("mock adapter");
        let target = cached_clone_target_relation(&ctx, &adapter, RelationType::View);
        let cached = adapter
            .engine()
            .relation_cache()
            .get_relation(target.as_ref())
            .expect("view is cached before clone");
        assert_eq!(cached.relation().relation_type(), Some(RelationType::View));

        let replaced = drop_clone_target_before_clone(&ctx, Arc::clone(&target))
            .expect("the dropped view is returned");
        assert_eq!(replaced.relation_type(), Some(RelationType::View));

        assert!(
            adapter
                .engine()
                .relation_cache()
                .get_relation(target.as_ref())
                .is_none(),
            "existing view is removed from the relation cache"
        );
    }

    /// `target_relation_is_view` reads the adapter off `ctx.env`, not `ctx.adapter_store()`,
    /// so tests exercising it need the mock adapter wired into the jinja environment.
    fn ctx_with_adapter_in_env(ctx: &TaskRunnerCtx, adapter: &Arc<Adapter>) -> TaskRunnerCtx {
        let mut mj = minijinja::Environment::new();
        mj.add_global("adapter", adapter.as_value());
        TaskRunnerCtx {
            env: Arc::new(JinjaEnv::new(mj)),
            ..ctx.clone()
        }
    }

    #[dbt_runtime::test]
    async fn target_relation_is_view_uses_relation_cache_when_schema_already_warmed() {
        let ctx = test_task_runner_ctx(None);
        let adapter = ctx
            .adapter_store()
            .get(AdapterType::Snowflake)
            .expect("mock adapter");
        let ctx = ctx_with_adapter_in_env(&ctx, &adapter);
        let view_target = clone_target(Some(RelationType::View));
        let catalog_schema = CatalogAndSchema::from(&view_target);
        // The mock adapter has no metadata_adapter(), so if the cache weren't
        // consulted first this would fail open to `false`.
        adapter
            .engine()
            .relation_cache()
            .insert_schema(catalog_schema, vec![Arc::clone(&view_target)]);

        assert!(target_relation_is_view(&ctx, &view_target).await);
    }

    #[dbt_runtime::test]
    async fn target_relation_is_view_returns_false_for_cached_non_view() {
        let ctx = test_task_runner_ctx(None);
        let adapter = ctx
            .adapter_store()
            .get(AdapterType::Snowflake)
            .expect("mock adapter");
        let ctx = ctx_with_adapter_in_env(&ctx, &adapter);
        let table_target = clone_target(Some(RelationType::Table));
        let catalog_schema = CatalogAndSchema::from(&table_target);
        adapter
            .engine()
            .relation_cache()
            .insert_schema(catalog_schema, vec![Arc::clone(&table_target)]);

        assert!(!target_relation_is_view(&ctx, &table_target).await);
    }

    fn case_sensitivity_result_batch(values: Vec<Option<bool>>) -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "case_sensitive",
            DataType::Boolean,
            true,
        )]));
        RecordBatch::try_new(schema, vec![Arc::new(BooleanArray::from(values))])
            .expect("valid single-column boolean batch")
    }

    #[test]
    fn parse_case_sensitivity_empty_result_is_none() {
        assert_eq!(
            parse_case_sensitivity_result(&case_sensitivity_result_batch(vec![])),
            None
        );
    }

    #[test]
    fn parse_case_sensitivity_true_result_is_true() {
        assert_eq!(
            parse_case_sensitivity_result(&case_sensitivity_result_batch(vec![Some(true)])),
            Some(true)
        );
    }

    #[test]
    fn parse_case_sensitivity_false_result_is_false() {
        assert_eq!(
            parse_case_sensitivity_result(&case_sensitivity_result_batch(vec![Some(false)])),
            Some(false)
        );
    }

    #[test]
    fn parse_case_sensitivity_null_result_is_none() {
        assert_eq!(
            parse_case_sensitivity_result(&case_sensitivity_result_batch(vec![None])),
            None
        );
    }

    #[dbt_runtime::test]
    async fn target_relation_is_view_returns_false_when_uncached_and_no_metadata_adapter() {
        let ctx = test_task_runner_ctx(None);
        let adapter = ctx
            .adapter_store()
            .get(AdapterType::Snowflake)
            .expect("mock adapter");
        let ctx = ctx_with_adapter_in_env(&ctx, &adapter);
        let view_target = clone_target(Some(RelationType::View));

        // Schema was never hydrated, and the mock adapter has no metadata_adapter(),
        // so this fails open to `false` rather than panicking or blocking.
        assert!(!target_relation_is_view(&ctx, &view_target).await);
    }

    #[dbt_runtime::worker_test]
    fn drop_clone_target_before_clone_ignores_missing_target() {
        let ctx = test_task_runner_ctx(None);
        let adapter = ctx
            .adapter_store()
            .get(AdapterType::Snowflake)
            .expect("mock adapter");
        let target = clone_target(None);

        // The mock adapter reports an untyped relation for any target it has not
        // cached, so the "existing" relation passed on to grants carries no type.
        let replaced = drop_clone_target_before_clone(&ctx, Arc::clone(&target));
        assert_eq!(replaced.and_then(|relation| relation.relation_type()), None);

        assert!(
            adapter
                .engine()
                .relation_cache()
                .get_relation(target.as_ref())
                .is_none()
        );
    }

    /// A one-adapter profile on `db_config`.
    fn test_dbt_profile(db_config: DbConfig) -> DbtProfile {
        let default_adapter = db_config.adapter_type();
        let adapters = IndexMap::from([(default_adapter, ProfileAdapter::single(db_config))]);
        DbtProfile {
            profile: "default".to_string(),
            target: "dev".to_string(),
            defer_to_target: None,
            allow_clones: true,
            adapters,
            default_adapter,
            schema: "dbt_test".to_string(),
            database: "db".to_string(),
            relative_profile_path: PathBuf::new(),
            threads: None,
        }
    }

    use dbt_common::serde_utils::Omissible;
    use dbt_schemas::schemas::serde::{GrantConfig, StringOrArrayOfStrings};

    fn model_with_grants(grants: Option<GrantConfig>) -> DbtModel {
        let mut model = DbtModel::default();
        model.__common_attr__.unique_id = "model.test.target".to_string();
        model.__base_attr__.database = "database".to_string();
        model.__base_attr__.schema = "schema".to_string();
        model.__base_attr__.alias = "target".to_string();
        model.__base_attr__.materialized = DbtMaterialization::Table;
        model.deprecated_config.grants =
            OmissibleGrantConfig(grants.map_or(Omissible::Omitted, Omissible::Present));
        model
    }

    fn select_to_public() -> GrantConfig {
        GrantConfig(IndexMap::from([(
            "select".to_string(),
            StringOrArrayOfStrings::ArrayOfStrings(vec!["PUBLIC".to_string()]),
        )]))
    }

    /// Replaces the grant macros with stubs that record their arguments.
    fn ctx_recording_grant_macros(ctx: &TaskRunnerCtx) -> (TaskRunnerCtx, Arc<Mutex<Vec<String>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut mj = minijinja::Environment::new();

        let should_revoke_calls = Arc::clone(&calls);
        mj.add_function(
            "should_revoke",
            move |args: &[minijinja::Value], kwargs: minijinja::value::Kwargs| {
                let existing = args.first().cloned().unwrap_or_default();
                let full_refresh_mode: bool = kwargs.get("full_refresh_mode")?;
                kwargs.assert_all_used()?;
                should_revoke_calls.lock().unwrap().push(format!(
                    "should_revoke(existing={}, full_refresh_mode={full_refresh_mode})",
                    if existing.is_none() {
                        "none"
                    } else {
                        "relation"
                    }
                ));
                Ok(minijinja::Value::from(true))
            },
        );

        let apply_grants_calls = Arc::clone(&calls);
        mj.add_function(
            "apply_grants",
            move |args: &[minijinja::Value], kwargs: minijinja::value::Kwargs| {
                let relation = &args[0];
                let grant_config = &args[1];
                let should_revoke: bool = kwargs.get("should_revoke")?;
                kwargs.assert_all_used()?;
                apply_grants_calls.lock().unwrap().push(format!(
                    "apply_grants({}, type={}, {grant_config}, should_revoke={should_revoke})",
                    relation.get_attr("identifier")?,
                    relation.get_attr("type")?,
                ));
                Ok(minijinja::Value::from(""))
            },
        );

        let ctx = TaskRunnerCtx {
            env: Arc::new(JinjaEnv::new(mj)),
            ..ctx.clone()
        };
        (ctx, calls)
    }

    /// The node's clone grants, with an `adapter` whose `commit()` records into `calls`.
    fn recording_clone_grants(
        ctx: &TaskRunnerCtx,
        node: &dyn InternalDbtNodeAttributes,
        calls: &Arc<Mutex<Vec<String>>>,
    ) -> FsResult<Option<CloneGrants>> {
        let mut grants = CloneGrants::for_node(ctx, node)?;
        if let Some(grants) = &mut grants {
            grants.context.insert(
                "adapter".to_string(),
                minijinja::Value::from_object(RecordingAdapter(Arc::clone(calls))),
            );
        }
        Ok(grants)
    }

    #[derive(Debug)]
    struct RecordingAdapter(Arc<Mutex<Vec<String>>>);

    impl minijinja::value::Object for RecordingAdapter {
        fn call_method(
            self: &Arc<Self>,
            _state: &minijinja::State<'_, '_>,
            method: &str,
            _args: &[minijinja::Value],
            _listeners: &[std::rc::Rc<dyn minijinja::listener::RenderingEventListener>],
        ) -> Result<minijinja::Value, minijinja::Error> {
            self.0.lock().unwrap().push(format!("adapter.{method}()"));
            Ok(minijinja::Value::from(""))
        }
    }

    #[test]
    fn clone_grants_are_skipped_when_the_node_configures_none() {
        let ctx = test_task_runner_ctx(None);

        let omitted = model_with_grants(None);
        assert!(CloneGrants::for_node(&ctx, &omitted).unwrap().is_none());

        let empty = model_with_grants(Some(GrantConfig::default()));
        assert!(CloneGrants::for_node(&ctx, &empty).unwrap().is_none());

        let mut test = DbtTest::default();
        test.__common_attr__.unique_id = "test.test.not_null".to_string();
        assert!(CloneGrants::for_node(&ctx, &test).unwrap().is_none());
    }

    #[dbt_runtime::worker_test]
    fn clone_grants_apply_configured_grants_to_a_replaced_target() {
        let (ctx, calls) = ctx_recording_grant_macros(&test_task_runner_ctx(None));
        let model = model_with_grants(Some(select_to_public()));

        recording_clone_grants(&ctx, &model, &calls)
            .unwrap()
            .expect("grants are configured")
            .apply(
                &ctx.env,
                Some(clone_target(Some(RelationType::Table))),
                true,
            )
            .unwrap();

        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                "should_revoke(existing=relation, full_refresh_mode=true)".to_string(),
                "apply_grants(target, type=table, {'select': ['PUBLIC']}, should_revoke=true)"
                    .to_string(),
                "adapter.commit()".to_string(),
            ]
        );
    }

    #[dbt_runtime::worker_test]
    fn clone_grants_pass_no_existing_relation_for_a_new_target() {
        let (ctx, calls) = ctx_recording_grant_macros(&test_task_runner_ctx(None));
        let model = model_with_grants(Some(select_to_public()));

        recording_clone_grants(&ctx, &model, &calls)
            .unwrap()
            .expect("grants are configured")
            .apply(&ctx.env, None, true)
            .unwrap();

        assert_eq!(
            calls.lock().unwrap().first().map(String::as_str),
            Some("should_revoke(existing=none, full_refresh_mode=true)")
        );
    }

    #[dbt_runtime::worker_test]
    fn clone_grants_leave_the_commit_to_the_caller_when_asked() {
        let (ctx, calls) = ctx_recording_grant_macros(&test_task_runner_ctx(None));
        let model = model_with_grants(Some(select_to_public()));

        recording_clone_grants(&ctx, &model, &calls)
            .unwrap()
            .expect("grants are configured")
            .apply(&ctx.env, None, false)
            .unwrap();

        let calls = calls.lock().unwrap();
        assert!(
            !calls.iter().any(|call| call == "adapter.commit()"),
            "{calls:?}"
        );
    }

    fn ctx_failing_apply_grants(ctx: &TaskRunnerCtx) -> TaskRunnerCtx {
        let mut mj = minijinja::Environment::new();
        mj.add_function(
            "should_revoke",
            |_: &[minijinja::Value], _: minijinja::value::Kwargs| Ok(minijinja::Value::from(false)),
        );
        mj.add_function(
            "apply_grants",
            |_: &[minijinja::Value],
             _: minijinja::value::Kwargs|
             -> Result<minijinja::Value, minijinja::Error> {
                Err(minijinja::Error::new(
                    minijinja::ErrorKind::InvalidOperation,
                    "permission denied",
                ))
            },
        );
        TaskRunnerCtx {
            env: Arc::new(JinjaEnv::new(mj)),
            ..ctx.clone()
        }
    }

    #[dbt_runtime::worker_test]
    fn clone_grants_failure_names_the_node() {
        let ctx = ctx_failing_apply_grants(&test_task_runner_ctx(None));
        let model = model_with_grants(Some(select_to_public()));

        let err = CloneGrants::for_node(&ctx, &model)
            .unwrap()
            .expect("grants are configured")
            .apply(&ctx.env, None, true)
            .expect_err("apply_grants fails");

        let message = err.to_string();
        assert!(message.contains("model.test.target"), "{message}");
        assert!(message.contains("permission denied"), "{message}");
    }

    fn clone_decision_for_target() -> RunCacheCloneDecision {
        RunCacheCloneDecision::from_response(
            &ReadyToCloneResponse {
                clone_sqls: vec![
                    "create or replace table database.schema.target clone database.prod.target"
                        .to_string(),
                ],
                clone_source: "database.prod.target".to_string(),
                clone_target: "database.schema.target".to_string(),
                ..Default::default()
            },
            0,
        )
    }

    /// A hook executor that records each phase it is asked to run in `calls`.
    fn recording_hook_executor(calls: &Arc<Mutex<Vec<String>>>) -> RunCacheReuseHookExecutor {
        let calls = Arc::clone(calls);
        Arc::new(move |_, phase| {
            calls.lock().unwrap().push(format!("hooks({phase:?})"));
            Ok(Vec::new())
        })
    }

    /// The client re-checks the clone source's last_modified before cloning, to catch a change
    /// between the decision and the clone. `ignore_external_modifications` bypasses that check.
    #[dbt_runtime::test]
    async fn clone_source_freshness_check_respects_ignore_external_modifications() {
        // (service default, node-level override, expect the check to be bypassed)
        let cases = [
            (false, None, false),
            (true, None, true),
            (true, Some(false), false),
            (false, Some(true), true),
        ];
        let clone = RunCacheCloneDecision {
            required_source_epoch: Some(1_000),
            ..clone_decision_for_target()
        };
        for (service_default, node_override, expect_bypass) in cases {
            let mut ctx = test_task_runner_ctx(None);
            let mut config = RunCacheServiceConfig::disabled();
            config.ignore_external_modifications = service_default;
            Arc::get_mut(&mut ctx.inner)
                .expect("sole owner of inner right after construction")
                .run_cache_ctx
                .run_cache_service_config = Some(config);
            let mut model = model_with_grants(None);
            model.__model_attr__.state = node_override.map(|ignore| ModelState {
                lag_tolerance: None,
                require_fresh_data_from: None,
                evaluate_volatile_sql: None,
                pre_clone: None,
                execute_hooks_on_any_reuse: None,
                compare_unrendered_code: None,
                ignore_external_modifications: Some(ignore),
                compare_selected_columns: None,
                enabled: None,
            });

            let result = verify_clone_source_freshness(&ctx, &model, &clone).await;

            // The mock adapter can't report the source's last_modified, so a check that runs
            // fails and the clone falls back to execution.
            assert_eq!(
                result.is_ok(),
                expect_bypass,
                "service_default={service_default}, node_override={node_override:?}: {:?}",
                result.err()
            );
        }
    }

    async fn clone_steps(grants_order: RunCacheCloneGrantsOrder) -> Vec<String> {
        let (ctx, calls) = ctx_recording_grant_macros(&test_task_runner_ctx(None));
        let model = model_with_grants(Some(select_to_public()));

        let result = execute_clone_with_grants(
            &ctx,
            &model,
            &clone_decision_for_target(),
            Some(recording_hook_executor(&calls)),
            false,
            grants_order,
            |ctx, node| recording_clone_grants(ctx, node, &calls),
        )
        .await;
        assert!(
            result.is_ok(),
            "clone fails: {:?}",
            result.err().map(|err| err.into_error())
        );

        let calls = calls.lock().unwrap();
        // The grant macro arguments are covered by the `clone_grants_*` tests.
        calls
            .iter()
            .filter(|call| !call.starts_with("should_revoke"))
            .map(|call| {
                if call.starts_with("apply_grants") {
                    "apply_grants".to_string()
                } else {
                    call.clone()
                }
            })
            .collect()
    }

    #[dbt_runtime::test]
    async fn clone_applies_grants_before_post_hooks_that_commit() {
        assert_eq!(
            clone_steps(RunCacheCloneGrantsOrder::BeforePostHooks).await,
            vec!["hooks(Pre)", "apply_grants", "hooks(Post)"]
        );
    }

    #[dbt_runtime::test]
    async fn clone_applies_grants_after_post_hooks() {
        assert_eq!(
            clone_steps(RunCacheCloneGrantsOrder::AfterPostHooks).await,
            vec![
                "hooks(Pre)",
                "hooks(Post)",
                "apply_grants",
                "adapter.commit()"
            ]
        );
    }

    #[dbt_runtime::test]
    async fn clone_applies_grants_between_post_hook_transactions() {
        assert_eq!(
            clone_steps(RunCacheCloneGrantsOrder::BetweenPostHookTransactions).await,
            vec![
                "hooks(Pre)",
                "hooks(PostInsideTransaction)",
                "apply_grants",
                "adapter.commit()",
                "hooks(PostOutsideTransaction)",
            ]
        );
    }

    /// The clone has already replaced the target, so falling back to normal
    /// execution would rerun the materialization on top of it.
    #[dbt_runtime::test]
    async fn clone_grants_failure_is_fatal_without_pre_hooks() {
        let ctx = ctx_failing_apply_grants(&test_task_runner_ctx(None));
        let model = model_with_grants(Some(select_to_public()));
        let calls = Arc::new(Mutex::new(Vec::new()));

        let result = execute_run_cache_service_clone(
            &ctx,
            &model,
            &clone_decision_for_target(),
            Some(recording_hook_executor(&calls)),
            false,
            RunCacheCloneGrantsOrder::BeforePostHooks,
        )
        .await;

        match result {
            Err(RunCacheCloneError::Fatal(err)) => {
                assert!(err.to_string().contains("permission denied"), "{err}");
            }
            Err(RunCacheCloneError::Recoverable(err)) => {
                panic!("grant failure after the clone is recoverable: {err}")
            }
            Ok(_) => panic!("clone succeeds although apply_grants fails"),
        }
        assert_eq!(*calls.lock().unwrap(), vec!["hooks(Pre)".to_string()]);
    }

    fn test_resolver_state_with_nodes(nodes: Nodes) -> ResolverState {
        // Register a root-project `custom_table` materialization so the
        // materialization resolver classifies models materialized as
        // `custom_table` as custom (root/imported macro shadowing), matching
        // what the custom-materialization tests below exercise.
        let mut macros = Macros::default();
        let custom_table_mat = DbtMacro {
            name: "materialization_custom_table_default".to_string(),
            package_name: "test".to_string(),
            unique_id: "macro.test.materialization_custom_table_default".to_string(),
            ..Default::default()
        };
        macros
            .macros
            .insert(custom_table_mat.unique_id.clone(), custom_table_mat);

        let user_defined_schema_registry = dbt_schemas::state::hydrate_user_defined_schema_registry(
            &nodes,
            AdapterType::Snowflake,
        );

        ResolverState {
            root_project_name: "test".to_string(),
            adapter_type: AdapterType::Snowflake,
            nodes,
            disabled_nodes: Nodes::default(),
            macros,
            operations: Operations::default(),
            dbt_profile: test_dbt_profile(DbConfig::Snowflake(Box::<SnowflakeDbConfig>::default())),
            cloud_config: None,
            function_bodies: Default::default(),
            node_resolver: Arc::new(DummyNodeResolverTracker),
            get_relation_calls: Default::default(),
            get_columns_in_relation_calls: Default::default(),
            patterned_dangling_sources: Default::default(),
            run_started_at: Utc::now().with_timezone(&chrono_tz::UTC),
            runtime_config: Arc::new(DbtRuntimeConfig::default()),
            manifest_path_configs: BTreeMap::new(),
            manifest_selectors: BTreeMap::new(),
            resolved_selectors: Default::default(),
            root_project_quoting: ResolvedQuoting::default(),
            defer_nodes: None,
            nodes_with_resolution_errors: Default::default(),
            nodes_with_access_errors: Default::default(),
            semantic_layer_spec_is_legacy: false,
            test_name_truncations: Default::default(),
            user_defined_schema_registry,
        }
    }

    // ── collect_global_prefetch_relations tests ──────────────────────────────

    pub(crate) fn make_model(
        unique_id: &str,
        db: &str,
        schema: &str,
        alias: &str,
        mat: DbtMaterialization,
    ) -> Arc<DbtModel> {
        let mut model = DbtModel::default();
        model.__common_attr__.unique_id = unique_id.to_string();
        model.__common_attr__.language = Some("sql".to_string());
        model.__base_attr__.database = db.to_string();
        model.__base_attr__.schema = schema.to_string();
        model.__base_attr__.alias = alias.to_string();
        model.__base_attr__.materialized = mat;
        Arc::new(model)
    }

    fn make_source(unique_id: &str, db: &str, schema: &str, alias: &str) -> Arc<DbtSource> {
        let mut source = DbtSource::default();
        source.__common_attr__.unique_id = unique_id.to_string();
        source.__base_attr__.database = db.to_string();
        source.__base_attr__.schema = schema.to_string();
        source.__base_attr__.alias = alias.to_string();
        source.__base_attr__.materialized = DbtMaterialization::View;
        Arc::new(source)
    }

    fn nodes_from(models: Vec<Arc<DbtModel>>, sources: Vec<Arc<DbtSource>>) -> Nodes {
        let mut nodes = Nodes::default();
        for m in models {
            nodes.models.insert(m.__common_attr__.unique_id.clone(), m);
        }
        for s in sources {
            nodes.sources.insert(s.__common_attr__.unique_id.clone(), s);
        }
        nodes
    }

    pub(crate) fn fqn_of(db: &str, schema: &str, alias: &str) -> String {
        create_relation(
            AdapterType::Snowflake,
            db.to_string(),
            schema.to_string(),
            Some(alias.to_string()),
            None,
            ResolvedQuoting::default(),
        )
        .unwrap()
        .semantic_fqn()
    }

    #[test]
    fn submit_time_misses_plan_targeted_for_all_adapters() {
        // BigQuery uses the targeted path; coalescing happens during refresh.
        let bulk_relation: Arc<dyn BaseRelation> = create_relation(
            AdapterType::Bigquery,
            "db".to_string(),
            "analytics".to_string(),
            Some("orders".to_string()),
            None,
            ResolvedQuoting::default(),
        )
        .unwrap()
        .into();
        let override_relation: Arc<dyn BaseRelation> = create_relation(
            AdapterType::Bigquery,
            "db".to_string(),
            "analytics".to_string(),
            Some("source_events".to_string()),
            None,
            ResolvedQuoting::default(),
        )
        .unwrap()
        .into();
        let bulk_name = bulk_relation.semantic_fqn();
        let override_name = override_relation.semantic_fqn();
        let relations = BTreeMap::from([
            (bulk_name.clone(), bulk_relation),
            (override_name.clone(), override_relation),
        ]);

        let bigquery_plan = plan_last_modified_miss_refresh(AdapterType::Bigquery, &relations);
        assert_eq!(bigquery_plan.targeted_relations.len(), 2);
        assert!(bigquery_plan.targeted_relations.contains_key(&bulk_name));
        assert!(
            bigquery_plan
                .targeted_relations
                .contains_key(&override_name)
        );

        let snowflake_plan = plan_last_modified_miss_refresh(AdapterType::Snowflake, &relations);
        assert_eq!(snowflake_plan.targeted_relations.len(), 2);
        assert!(snowflake_plan.targeted_relations.contains_key(&bulk_name));
        assert!(
            snowflake_plan
                .targeted_relations
                .contains_key(&override_name)
        );
    }

    #[test]
    fn bigquery_submit_time_plan_skips_projectless_relations() {
        let relation: Arc<dyn BaseRelation> = create_relation(
            AdapterType::Bigquery,
            String::new(),
            "analytics".to_string(),
            Some("orders".to_string()),
            None,
            ResolvedQuoting::default(),
        )
        .unwrap()
        .into();
        let name = relation.semantic_fqn();
        let plan = plan_last_modified_miss_refresh(
            AdapterType::Bigquery,
            &BTreeMap::from([(name, relation)]),
        );

        assert!(plan.targeted_relations.is_empty());
        assert!(!plan.unaddressable_relations.is_empty());
    }

    #[test]
    fn final_refresh_targets_bigquery_relations_like_other_adapters() {
        let relation: Arc<dyn BaseRelation> = create_relation(
            AdapterType::Bigquery,
            "db".to_string(),
            "analytics".to_string(),
            Some("orders".to_string()),
            None,
            ResolvedQuoting::default(),
        )
        .unwrap()
        .into();
        let name = relation.semantic_fqn();
        let relations = BTreeMap::from([(name.clone(), relation)]);

        let bigquery_plan = plan_last_modified_miss_refresh(AdapterType::Bigquery, &relations);
        assert!(bigquery_plan.targeted_relations.contains_key(&name));

        let snowflake_plan = plan_last_modified_miss_refresh(AdapterType::Snowflake, &relations);
        assert!(snowflake_plan.targeted_relations.contains_key(&name));
    }

    #[test]
    fn prefetch_skips_projectless_bigquery_relations() {
        let model = make_model(
            "model.pkg.orders",
            "",
            "analytics",
            "orders",
            DbtMaterialization::Table,
        );
        let nodes = nodes_from(vec![model], vec![]);
        let relations = collect_global_prefetch_relations(
            AdapterType::Bigquery,
            &BTreeSet::from(["model.pkg.orders".to_string()]),
            &BTreeMap::new(),
            &nodes,
            None,
            &BTreeSet::new(),
        );

        assert!(relations.is_empty());
    }

    #[test]
    fn prefetch_keeps_cross_project_bigquery_relations_distinct() {
        let model = make_model(
            "model.pkg.orders",
            "project_a",
            "analytics",
            "orders",
            DbtMaterialization::Table,
        );
        let source = make_source("source.pkg.raw.events", "project_b", "raw", "events");
        let runnable_set = BTreeSet::from(["model.pkg.orders".to_string()]);
        let runtime_deps = BTreeMap::from([(
            "model.pkg.orders".to_string(),
            BTreeSet::from(["source.pkg.raw.events".to_string()]),
        )]);
        let nodes = nodes_from(vec![model], vec![source]);

        let relations = collect_global_prefetch_relations(
            AdapterType::Bigquery,
            &runnable_set,
            &runtime_deps,
            &nodes,
            None,
            &BTreeSet::new(),
        );

        assert_eq!(relations.len(), 2);
        assert!(relations.keys().any(|fqn| fqn.contains("project_a")));
        assert!(relations.keys().any(|fqn| fqn.contains("project_b")));
    }

    #[test]
    fn prefetch_includes_selected_node_and_source_dep() {
        let model = make_model(
            "model.pkg.orders",
            "db",
            "analytics",
            "orders",
            DbtMaterialization::Table,
        );
        let source = make_source("source.pkg.raw.events", "db", "raw", "events");

        let runnable_set: BTreeSet<String> = ["model.pkg.orders".to_string()].into_iter().collect();
        let runtime_deps: BTreeMap<String, BTreeSet<String>> = [(
            "model.pkg.orders".to_string(),
            ["source.pkg.raw.events".to_string()].into_iter().collect(),
        )]
        .into_iter()
        .collect();
        let nodes = nodes_from(vec![model], vec![source]);

        let relations = collect_global_prefetch_relations(
            AdapterType::Snowflake,
            &runnable_set,
            &runtime_deps,
            &nodes,
            None,
            &BTreeSet::new(),
        );

        assert!(
            relations.contains_key(&fqn_of("db", "analytics", "orders")),
            "selected model target should be included"
        );
        assert!(
            relations.contains_key(&fqn_of("db", "raw", "events")),
            "source dep should be included"
        );

        // A node with state disabled is dropped from the prefetch set.
        let mut disabled = DbtModel::clone(&nodes.models["model.pkg.orders"]);
        disabled.__model_attr__.state = Some(dbt_yaml::from_str("enabled: false").unwrap());
        let mut nodes = nodes;
        nodes
            .models
            .insert("model.pkg.orders".to_string(), Arc::new(disabled));
        let ctx = test_task_runner_ctx_with_nodes(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(EmptySourcesExtractor),
            nodes.clone(),
            runnable_set,
        );
        let decidable = state_decidable_set(&ctx);
        assert!(decidable.is_empty());
        let relations = collect_global_prefetch_relations(
            AdapterType::Snowflake,
            &decidable,
            &runtime_deps,
            &nodes,
            None,
            &BTreeSet::new(),
        );
        assert!(relations.is_empty());
    }

    fn make_exposure(unique_id: &str) -> Arc<dbt_schemas::schemas::nodes::DbtExposure> {
        let mut exposure = dbt_schemas::schemas::nodes::DbtExposure::default();
        exposure.__common_attr__.unique_id = unique_id.to_string();
        Arc::new(exposure)
    }

    #[test]
    fn prefetch_keeps_real_relations_alongside_an_exposure() {
        let model = make_model(
            "model.pkg.orders",
            "db",
            "analytics",
            "orders",
            DbtMaterialization::Table,
        );
        let exposure = make_exposure("exposure.pkg.dashboard");
        let mut nodes = nodes_from(vec![model], vec![]);
        nodes
            .exposures
            .insert(exposure.__common_attr__.unique_id.clone(), exposure);

        let runnable_set: BTreeSet<String> = [
            "model.pkg.orders".to_string(),
            "exposure.pkg.dashboard".to_string(),
        ]
        .into_iter()
        .collect();

        let relations = collect_global_prefetch_relations(
            AdapterType::Snowflake,
            &runnable_set,
            &BTreeMap::new(),
            &nodes,
            None,
            &BTreeSet::new(),
        );

        assert_eq!(
            relations.keys().collect::<Vec<_>>(),
            vec![&fqn_of("db", "analytics", "orders")],
            "the exposure must be dropped without disturbing real relations"
        );
    }

    #[test]
    fn non_empty_schema_check_ignores_database() {
        // BigQuery renders relations without a database; only a missing schema
        // makes the metadata query unbuildable.
        let no_database = create_relation(
            AdapterType::Bigquery,
            String::new(),
            "analytics".to_string(),
            Some("orders".to_string()),
            None,
            ResolvedQuoting::default(),
        )
        .unwrap();
        assert!(has_non_empty_schema(no_database.as_ref()));
        assert!(!has_metadata_address(
            AdapterType::Bigquery,
            no_database.as_ref()
        ));

        let no_schema = create_relation(
            AdapterType::Snowflake,
            "db".to_string(),
            String::new(),
            Some("orders".to_string()),
            None,
            ResolvedQuoting::default(),
        )
        .unwrap();
        assert!(!has_non_empty_schema(no_schema.as_ref()));
        assert!(!has_metadata_address(
            AdapterType::Snowflake,
            no_schema.as_ref()
        ));
    }

    #[test]
    fn prefetch_skips_ephemeral_nodes() {
        let ephemeral = make_model(
            "model.pkg.eph",
            "db",
            "analytics",
            "eph",
            DbtMaterialization::Ephemeral,
        );
        let runnable_set: BTreeSet<String> = ["model.pkg.eph".to_string()].into_iter().collect();
        let runtime_deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let nodes = nodes_from(vec![ephemeral], vec![]);

        let relations = collect_global_prefetch_relations(
            AdapterType::Snowflake,
            &runnable_set,
            &runtime_deps,
            &nodes,
            None,
            &BTreeSet::new(),
        );

        assert!(relations.is_empty(), "ephemeral nodes should be excluded");
    }

    #[test]
    fn prefetch_skips_data_test_own_relation_but_keeps_its_deps() {
        let model = make_model(
            "model.pkg.orders",
            "db",
            "analytics",
            "orders",
            DbtMaterialization::Table,
        );
        let mut test = DbtTest::default();
        test.__common_attr__.unique_id = "test.pkg.not_null_orders_id".to_string();
        test.__base_attr__.database = "db".to_string();
        test.__base_attr__.schema = "analytics_dbt_test__audit".to_string();
        test.__base_attr__.alias = "not_null_orders_id".to_string();
        test.__base_attr__.materialized = DbtMaterialization::Test;
        let mut nodes = nodes_from(vec![model], vec![]);
        nodes
            .tests
            .insert("test.pkg.not_null_orders_id".to_string(), Arc::new(test));
        let runnable_set = BTreeSet::from(["test.pkg.not_null_orders_id".to_string()]);
        let runtime_deps = BTreeMap::from([(
            "test.pkg.not_null_orders_id".to_string(),
            BTreeSet::from(["model.pkg.orders".to_string()]),
        )]);

        let relations = collect_global_prefetch_relations(
            AdapterType::Snowflake,
            &runnable_set,
            &runtime_deps,
            &nodes,
            None,
            &BTreeSet::new(),
        );

        assert_eq!(
            relations.keys().collect::<Vec<_>>(),
            vec![&fqn_of("db", "analytics", "orders")],
        );
    }

    #[test]
    fn prefetch_resolves_deps_through_ephemeral_models() {
        let mut ephemeral = DbtModel::default();
        ephemeral.__common_attr__.unique_id = "model.pkg.eph".to_string();
        ephemeral.__base_attr__.database = "db".to_string();
        ephemeral.__base_attr__.schema = "analytics".to_string();
        ephemeral.__base_attr__.alias = "eph".to_string();
        ephemeral.__base_attr__.materialized = DbtMaterialization::Ephemeral;
        ephemeral.__base_attr__.depends_on.nodes = vec![
            "source.pkg.raw.events".to_string(),
            "model.pkg.upstream".to_string(),
        ];
        let upstream = make_model(
            "model.pkg.upstream",
            "db",
            "analytics",
            "upstream",
            DbtMaterialization::Table,
        );
        let orders = make_model(
            "model.pkg.orders",
            "db",
            "analytics",
            "orders",
            DbtMaterialization::Table,
        );
        let source = make_source("source.pkg.raw.events", "db", "raw", "events");
        let nodes = nodes_from(vec![Arc::new(ephemeral), upstream, orders], vec![source]);
        // The ephemeral is both a dep of a selected model and selected itself.
        let runnable_set =
            BTreeSet::from(["model.pkg.orders".to_string(), "model.pkg.eph".to_string()]);
        let runtime_deps = BTreeMap::from([
            (
                "model.pkg.orders".to_string(),
                BTreeSet::from(["model.pkg.eph".to_string()]),
            ),
            (
                "model.pkg.eph".to_string(),
                BTreeSet::from(["source.pkg.raw.events".to_string()]),
            ),
        ]);

        let relations = collect_global_prefetch_relations(
            AdapterType::Snowflake,
            &runnable_set,
            &runtime_deps,
            &nodes,
            None,
            &BTreeSet::new(),
        );

        assert_eq!(
            relations.into_keys().collect::<BTreeSet<_>>(),
            BTreeSet::from([
                fqn_of("db", "analytics", "orders"),
                fqn_of("db", "analytics", "upstream"),
                fqn_of("db", "raw", "events"),
            ]),
            "the ephemeral's own relation is skipped, its deps are prefetched"
        );
    }

    #[test]
    fn prefetch_includes_deferred_relation_for_unselected_deps() {
        let orders = make_model(
            "model.pkg.orders",
            "db",
            "dev",
            "orders",
            DbtMaterialization::Table,
        );
        let deferred_dep = make_model(
            "model.pkg.customers",
            "db",
            "dev",
            "customers",
            DbtMaterialization::Table,
        );
        let local_dep = make_model(
            "model.pkg.items",
            "db",
            "dev",
            "items",
            DbtMaterialization::Table,
        );
        let nodes = nodes_from(vec![orders, deferred_dep, local_dep], vec![]);
        let defer_nodes = nodes_from(
            vec![
                make_model(
                    "model.pkg.customers",
                    "db",
                    "prod",
                    "customers",
                    DbtMaterialization::Table,
                ),
                make_model(
                    "model.pkg.items",
                    "db",
                    "prod",
                    "items",
                    DbtMaterialization::Table,
                ),
            ],
            vec![],
        );
        let runnable_set = BTreeSet::from(["model.pkg.orders".to_string()]);
        let runtime_deps = BTreeMap::from([(
            "model.pkg.orders".to_string(),
            BTreeSet::from([
                "model.pkg.customers".to_string(),
                "model.pkg.items".to_string(),
            ]),
        )]);
        // Only `customers` was deferred by static analysis.
        let deferred_fqns = BTreeSet::from([fqn_of("db", "prod", "customers")]);

        let relations = collect_global_prefetch_relations(
            AdapterType::Snowflake,
            &runnable_set,
            &runtime_deps,
            &nodes,
            Some(&defer_nodes),
            &deferred_fqns,
        );

        assert_eq!(
            relations.into_keys().collect::<BTreeSet<_>>(),
            BTreeSet::from([
                fqn_of("db", "dev", "orders"),
                fqn_of("db", "dev", "customers"),
                fqn_of("db", "prod", "customers"),
                fqn_of("db", "dev", "items"),
            ]),
        );
    }

    // Regression #15796: a source's `freshness.filter` must reach the run-cache
    // clone-verification override query, not just the plain `source freshness`
    // command's macro-based query.
    #[test]
    fn source_freshness_override_includes_filter() {
        let mut source =
            Arc::unwrap_or_clone(make_source_with_override("users", Some("updated_at"), None));
        source.__source_attr__.freshness = Some(FreshnessDefinition {
            filter: Some("deleted_at is null".to_string()),
            ..Default::default()
        });
        let source = Arc::new(source);
        let ctx = ctx_with_sources(vec![source.clone()]);
        let fqn = source_fqn(&source);

        let overrides = source_freshness_overrides_for(&ctx, [&fqn]).unwrap();

        assert!(
            matches!(
                &overrides[&fqn],
                FreshnessOverride::Field { field, filter: Some(filter) }
                    if field == "updated_at" && filter == "deleted_at is null"
            ),
            "freshness.filter should be threaded into the Field override"
        );
    }

    fn make_source_with_override(
        alias: &str,
        loaded_at_field: Option<&str>,
        loaded_at_query: Option<&str>,
    ) -> Arc<DbtSource> {
        let unique_id = format!("source.pkg.raw.{alias}");
        let mut source = Arc::unwrap_or_clone(make_source(&unique_id, "db", "raw", alias));
        source.__source_attr__.loaded_at_field = loaded_at_field.map(str::to_string);
        source.__source_attr__.loaded_at_query = loaded_at_query.map(str::to_string);
        Arc::new(source)
    }

    /// A run that selects nothing and has no runtime dependencies, so no source
    /// is a direct dependency of a selected node.
    fn ctx_with_sources(sources: Vec<Arc<DbtSource>>) -> TaskRunnerCtx {
        test_task_runner_ctx_with_nodes(
            None,
            RunCacheMode::ReadWrite,
            false,
            Arc::new(EmptySourcesExtractor),
            nodes_from(vec![], sources),
            BTreeSet::new(),
        )
    }

    fn source_fqn(source: &Arc<DbtSource>) -> String {
        relation_for_node(source.as_ref()).unwrap().0
    }

    #[test]
    fn source_freshness_overrides_cover_every_source_with_an_override() {
        let with_field = make_source_with_override("users", Some("updated_at"), None);
        let with_query = make_source_with_override("orders", None, Some("select max(ts) from t"));
        let without = make_source_with_override("events", None, None);
        let ctx = ctx_with_sources(vec![with_field.clone(), with_query.clone(), without]);

        assert_eq!(
            source_freshness_overrides(&ctx)
                .keys()
                .cloned()
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([source_fqn(&with_field), source_fqn(&with_query)]),
        );
    }

    #[test]
    fn source_freshness_override_applies_to_a_source_that_is_not_a_direct_dependency() {
        let source = make_source_with_override("users", Some("updated_at"), None);
        let ctx = ctx_with_sources(vec![source.clone()]);
        let fqn = source_fqn(&source);
        let other = fqn_of("db", "raw", "no_override");

        let overrides = source_freshness_overrides_for(&ctx, [&fqn, &other]).unwrap();

        assert_eq!(overrides.keys().collect::<Vec<_>>(), vec![&fqn]);
        assert!(matches!(
            &overrides[&fqn],
            FreshnessOverride::Field { field, filter: None } if field == "updated_at"
        ));
    }

    #[test]
    fn source_freshness_override_prefers_loaded_at_query_and_renders_it() {
        let source = make_source_with_override(
            "users",
            Some("updated_at"),
            Some("select max(ts) from {{ this }}"),
        );
        let ctx = ctx_with_sources(vec![source.clone()]);
        let (fqn, relation) = relation_for_node(source.as_ref()).unwrap();

        let overrides = source_freshness_overrides_for(&ctx, [&fqn]).unwrap();

        let expected = format!("select max(ts) from {}", relation.render_self_as_str());
        assert!(
            matches!(&overrides[&fqn], FreshnessOverride::Query(query) if *query == expected),
            "expected the rendered loaded_at_query, got {:?}",
            overrides[&fqn]
        );
    }

    // Regression #15499: a `loaded_at_query` Jinja macro / `{{ this }}` must be
    // rendered before it reaches the warehouse, else the raw `{{ ... }}` errors.
    #[test]
    fn render_freshness_override_renders_loaded_at_query_macro() {
        let relation: Arc<dyn BaseRelation> = create_relation(
            AdapterType::Snowflake,
            "db".to_string(),
            "raw".to_string(),
            Some("customers".to_string()),
            None,
            ResolvedQuoting::default(),
        )
        .unwrap()
        .into();

        let mut mj = minijinja::Environment::new();
        mj.add_function(
            "get_from_watermark_table",
            || "select max(updated_at) from db.dbt_jyeo.watermark",
        );
        let jinja_env = JinjaEnv::new(mj);
        let base_context = BTreeMap::new();

        // Macro call is expanded, not sent raw.
        let rendered = render_freshness_override(
            FreshnessOverride::Query("{{ get_from_watermark_table() }}".to_string()),
            &relation,
            &jinja_env,
            &base_context,
        )
        .unwrap();
        assert!(
            matches!(rendered, FreshnessOverride::Query(q) if q == "select max(updated_at) from db.dbt_jyeo.watermark"),
            "loaded_at_query macro should be rendered"
        );

        // `{{ this }}` resolves to the source relation.
        let rendered = render_freshness_override(
            FreshnessOverride::Query("select max(ts) from {{ this }}".to_string()),
            &relation,
            &jinja_env,
            &base_context,
        )
        .unwrap();
        let expected = format!("select max(ts) from {}", relation.render_self_as_str());
        assert!(
            matches!(rendered, FreshnessOverride::Query(q) if q == expected),
            "{{{{ this }}}} should resolve to the relation"
        );

        // Field overrides are passed through untouched.
        let rendered = render_freshness_override(
            FreshnessOverride::Field {
                field: "updated_at".to_string(),
                filter: None,
            },
            &relation,
            &jinja_env,
            &base_context,
        )
        .unwrap();
        assert!(
            matches!(rendered, FreshnessOverride::Field { field, .. } if field == "updated_at")
        );

        // A relation missing a required component (here, identifier) errors
        // rather than rendering an unqualified name into the warehouse SQL.
        let no_identifier: Arc<dyn BaseRelation> = create_relation(
            AdapterType::Snowflake,
            "db".to_string(),
            "raw".to_string(),
            None,
            None,
            ResolvedQuoting::default(),
        )
        .unwrap()
        .into();
        assert!(
            render_freshness_override(
                FreshnessOverride::Query("select 1".to_string()),
                &no_identifier,
                &jinja_env,
                &base_context,
            )
            .is_err(),
            "missing identifier should error, not render an unqualified name"
        );
    }

    #[test]
    fn prefetch_deduplicates_shared_deps() {
        let model_a = make_model(
            "model.pkg.a",
            "db",
            "analytics",
            "a",
            DbtMaterialization::Table,
        );
        let model_b = make_model(
            "model.pkg.b",
            "db",
            "analytics",
            "b",
            DbtMaterialization::Table,
        );
        let shared_source = make_source("source.pkg.raw.shared", "db", "raw", "shared");

        let runnable_set: BTreeSet<String> = ["model.pkg.a".to_string(), "model.pkg.b".to_string()]
            .into_iter()
            .collect();
        let runtime_deps: BTreeMap<String, BTreeSet<String>> = [
            (
                "model.pkg.a".to_string(),
                ["source.pkg.raw.shared".to_string()].into_iter().collect(),
            ),
            (
                "model.pkg.b".to_string(),
                ["source.pkg.raw.shared".to_string()].into_iter().collect(),
            ),
        ]
        .into_iter()
        .collect();
        let nodes = nodes_from(vec![model_a, model_b], vec![shared_source]);

        let relations = collect_global_prefetch_relations(
            AdapterType::Snowflake,
            &runnable_set,
            &runtime_deps,
            &nodes,
            None,
            &BTreeSet::new(),
        );

        // 2 selected models + 1 shared source = 3 unique entries
        assert_eq!(relations.len(), 3);
        assert!(relations.contains_key(&fqn_of("db", "raw", "shared")));
    }

    // ── HeuristicClock tests ─────────────────────────────────────────────────

    #[test]
    fn heuristic_clock_now_ms_equals_start_when_no_time_elapsed() {
        // Immediately after construction elapsed is ~0 ms, so now_ms should
        // equal start_ts_ms + HEURISTIC_CLOCK_SKEW_BUFFER_MS.
        let start_ts_ms: i64 = 1_700_000_000_000;
        let clock = HeuristicClock {
            start_ts_ms,
            start_instant: Instant::now(),
        };
        assert_eq!(clock.now_ms(), start_ts_ms);
    }

    #[test]
    fn heuristic_clock_now_ms_advances_monotonically() {
        let start_ts_ms: i64 = 1_700_000_000_000;
        let clock = HeuristicClock {
            start_ts_ms,
            start_instant: Instant::now(),
        };
        let first = clock.now_ms();
        // Spin briefly so at least one millisecond passes.
        let deadline = Instant::now() + std::time::Duration::from_millis(5);
        while Instant::now() < deadline {}
        let second = clock.now_ms();
        assert!(
            second >= first,
            "now_ms should be non-decreasing: first={first}, second={second}"
        );
    }

    #[test]
    fn heuristic_clock_now_ms_reflects_start_offset() {
        // Build a clock with a known start, then manually verify the arithmetic
        // by constructing a second clock with a start 1000 ms later and
        // checking that the difference between their now_ms values is ~1000.
        let base: i64 = 1_700_000_000_000;
        let clock_a = HeuristicClock {
            start_ts_ms: base,
            start_instant: Instant::now(),
        };
        let clock_b = HeuristicClock {
            start_ts_ms: base + 1_000,
            start_instant: Instant::now(),
        };
        // Both clocks were created at approximately the same real time, so
        // their elapsed values are nearly equal. The difference in now_ms
        // should therefore be close to 1000 ms.
        let diff = clock_b.now_ms() - clock_a.now_ms();
        assert!(
            (990..=1010).contains(&diff),
            "expected diff ~1000ms, got {diff}"
        );
    }

    #[test]
    fn heuristic_clock_once_lock_set_and_get() {
        let lock: std::sync::OnceLock<HeuristicClock> = std::sync::OnceLock::new();
        assert!(lock.get().is_none(), "lock should be empty before set");
        lock.set(HeuristicClock {
            start_ts_ms: 42_000,
            start_instant: Instant::now(),
        })
        .unwrap();
        let clock = lock.get().expect("clock should be set");
        assert_eq!(clock.now_ms(), 42_000);
    }

    #[test]
    fn unresolvable_last_modified_uses_heuristic_clock() {
        let cache = RunCacheMetadataCache::new();
        let fqn = r#""DB"."S"."SECURE_VIEW""#.to_string();
        cache.insert_last_modified_epoch(&fqn, Some(123));
        let clock = HeuristicClock {
            start_ts_ms: 1_700_000_000_000,
            start_instant: Instant::now(),
        };

        apply_unresolvable_last_modified_overrides(
            &cache,
            Some(&clock),
            &BTreeSet::from([fqn.clone()]),
            &BTreeMap::new(),
            |_| false,
        );

        assert_eq!(
            cache.last_modified_epoch(&fqn).flatten(),
            Some(1_700_000_000_000)
        );
    }

    #[test]
    fn unresolvable_last_modified_does_not_replace_source_freshness_override() {
        let cache = RunCacheMetadataCache::new();
        let fqn = r#""DB"."S"."SECURE_VIEW""#.to_string();
        cache.insert_last_modified_epoch(&fqn, Some(123));
        let clock = HeuristicClock {
            start_ts_ms: 1_700_000_000_000,
            start_instant: Instant::now(),
        };
        let overrides = BTreeMap::from([(
            fqn.clone(),
            FreshnessOverride::Field {
                field: "loaded_at".to_string(),
                filter: None,
            },
        )]);

        apply_unresolvable_last_modified_overrides(
            &cache,
            Some(&clock),
            &BTreeSet::from([fqn.clone()]),
            &overrides,
            |_| false,
        );

        assert_eq!(cache.last_modified_epoch(&fqn), None);
    }

    #[test]
    fn unresolvable_last_modified_leaves_cache_empty_when_clock_missing() {
        let cache = RunCacheMetadataCache::new();
        let fqn = r#""DB"."S"."SECURE_VIEW""#.to_string();
        cache.insert_last_modified_epoch(&fqn, Some(123));

        apply_unresolvable_last_modified_overrides(
            &cache,
            None,
            &BTreeSet::from([fqn.clone()]),
            &BTreeMap::new(),
            |_| false,
        );

        assert_eq!(cache.last_modified_epoch(&fqn), None);
    }

    #[test]
    fn unresolvable_last_modified_keeps_epoch_when_object_type_keeps_freshness() {
        let cache = RunCacheMetadataCache::new();
        let fqn = r#""DB"."S"."T""#.to_string();
        cache.insert_last_modified_epoch(&fqn, Some(123));
        cache.insert_object_type(&fqn, "BASE TABLE");
        let clock = HeuristicClock {
            start_ts_ms: 1_700_000_000_000,
            start_instant: Instant::now(),
        };

        apply_unresolvable_last_modified_overrides(
            &cache,
            Some(&clock),
            &BTreeSet::from([fqn.clone()]),
            &BTreeMap::new(),
            |t| t == "BASE TABLE",
        );

        assert_eq!(cache.last_modified_epoch(&fqn).flatten(), Some(123));
    }

    #[test]
    fn unresolvable_last_modified_overrides_epoch_when_object_type_does_not_keep_freshness() {
        let cache = RunCacheMetadataCache::new();
        let fqn = r#""DB"."S"."T""#.to_string();
        cache.insert_last_modified_epoch(&fqn, Some(123));
        cache.insert_object_type(&fqn, "VIEW");
        let clock = HeuristicClock {
            start_ts_ms: 1_700_000_000_000,
            start_instant: Instant::now(),
        };

        apply_unresolvable_last_modified_overrides(
            &cache,
            Some(&clock),
            &BTreeSet::from([fqn.clone()]),
            &BTreeMap::new(),
            |t| t == "BASE TABLE",
        );

        assert_eq!(
            cache.last_modified_epoch(&fqn).flatten(),
            Some(1_700_000_000_000)
        );
    }

    #[test]
    fn unresolvable_last_modified_overrides_epoch_when_object_type_unknown() {
        let cache = RunCacheMetadataCache::new();
        let fqn = r#""DB"."S"."T""#.to_string();
        cache.insert_last_modified_epoch(&fqn, Some(123));
        let clock = HeuristicClock {
            start_ts_ms: 1_700_000_000_000,
            start_instant: Instant::now(),
        };

        apply_unresolvable_last_modified_overrides(
            &cache,
            Some(&clock),
            &BTreeSet::from([fqn.clone()]),
            &BTreeMap::new(),
            |t| t == "BASE TABLE",
        );

        assert_eq!(
            cache.last_modified_epoch(&fqn).flatten(),
            Some(1_700_000_000_000)
        );
    }

    #[test]
    fn execution_decision_id_from_response_extracts_service_ids() {
        let mut ready = ready_to_execute_response();
        let Some(submit_sql_response::Response::ReadyToExecute(response)) = ready.response.as_mut()
        else {
            panic!("expected ready response");
        };
        response.execution_decision_id = Some("ready-id".to_string());

        let mut skip = skip_execution_response();
        let Some(submit_sql_response::Response::SkipExecution(response)) = skip.response.as_mut()
        else {
            panic!("expected skip response");
        };
        response.execution_decision_id = Some("skip-id".to_string());

        let mut clone = ready_to_clone_response();
        let Some(submit_sql_response::Response::ReadyToClone(response)) = clone.response.as_mut()
        else {
            panic!("expected clone response");
        };
        response.execution_decision_id = Some("clone-id".to_string());

        assert_eq!(
            execution_decision_id_from_response(&ready).as_deref(),
            Some("ready-id")
        );
        assert_eq!(
            execution_decision_id_from_response(&skip).as_deref(),
            Some("skip-id")
        );
        assert_eq!(
            execution_decision_id_from_response(&clone).as_deref(),
            Some("clone-id")
        );
        assert!(execution_decision_id_from_response(&empty_response()).is_none());
    }

    #[test]
    fn state_explain_execution_decision_id_allows_missing_service_response() {
        let mut ready = ready_to_execute_response();
        let Some(submit_sql_response::Response::ReadyToExecute(response)) = ready.response.as_mut()
        else {
            panic!("expected ready response");
        };
        response.execution_decision_id = Some("ready-id".to_string());
        let ready_decision = record_service_decision("model.test.orders", &ready, 0, true);

        assert_eq!(
            state_explain_execution_decision_id(Some(&ready), &ready_decision).as_deref(),
            Some("ready-id")
        );
        assert!(state_explain_execution_decision_id(None, &ready_decision).is_none());
    }

    #[test]
    fn state_explain_execution_decision_id_ignores_data_test_skip_fallback() {
        let mut response = skip_execution_response();
        let Some(submit_sql_response::Response::SkipExecution(skip)) = response.response.as_mut()
        else {
            panic!("expected skip response");
        };
        skip.execution_decision_id = Some("skip-id".to_string());

        let decision = record_service_decision(
            "test.test.not_null_orders_order_date.abc123",
            &response,
            0,
            true,
        );

        assert_eq!(
            decision,
            RunCacheServiceDecision::Execute {
                after_success: RunCacheAfterSuccess::None,
                sao_guard: None,
            }
        );
        assert!(state_explain_execution_decision_id(Some(&response), &decision).is_none());
    }

    #[test]
    fn state_explain_execution_decision_id_keeps_honored_skip() {
        let mut response = skip_execution_response_with_test_result(CachedTestExecutionResult {
            failures: 0,
            should_warn: false,
            should_error: false,
        });
        let Some(submit_sql_response::Response::SkipExecution(skip)) = response.response.as_mut()
        else {
            panic!("expected skip response");
        };
        skip.execution_decision_id = Some("skip-id".to_string());

        let decision = record_service_decision(
            "test.test.not_null_orders_order_date.abc123",
            &response,
            0,
            true,
        );

        assert_eq!(
            state_explain_execution_decision_id(Some(&response), &decision).as_deref(),
            Some("skip-id")
        );
    }

    #[test]
    fn clone_chain_depth_limit_for_adapter_returns_n_minus_1_for_prod() {
        assert_eq!(
            clone_chain_depth_limit_for_adapter(AdapterType::Databricks, true, true, true),
            Some(0)
        );
        assert_eq!(
            clone_chain_depth_limit_for_adapter(AdapterType::Bigquery, true, true, true),
            Some(2)
        );
    }

    #[test]
    fn clone_chain_depth_limit_for_adapter_returns_default_for_non_prod() {
        assert_eq!(
            clone_chain_depth_limit_for_adapter(AdapterType::Databricks, false, true, true),
            Some(1)
        );
        assert_eq!(
            clone_chain_depth_limit_for_adapter(AdapterType::Bigquery, false, true, true),
            Some(3)
        );
    }

    #[test]
    fn clone_chain_depth_limit_for_adapter_none_for_adapters_with_no_limits() {
        assert_eq!(
            clone_chain_depth_limit_for_adapter(AdapterType::Snowflake, true, true, true),
            None
        );
        assert_eq!(
            clone_chain_depth_limit_for_adapter(AdapterType::Snowflake, false, true, true),
            None
        );
    }

    #[test]
    fn clone_chain_depth_limit_for_adapter_zero_when_clones_disallowed() {
        // allow_clones=false overrides to 0 regardless of adapter or prod/dev direction,
        // including adapters that otherwise have no default limit at all.
        assert_eq!(
            clone_chain_depth_limit_for_adapter(AdapterType::Databricks, true, true, false),
            Some(0)
        );
        assert_eq!(
            clone_chain_depth_limit_for_adapter(AdapterType::Bigquery, false, true, false),
            Some(0)
        );
        assert_eq!(
            clone_chain_depth_limit_for_adapter(AdapterType::Snowflake, true, true, false),
            Some(0)
        );
        assert_eq!(
            clone_chain_depth_limit_for_adapter(AdapterType::Snowflake, false, true, false),
            Some(0)
        );
    }

    #[test]
    fn clone_chain_depth_limit_for_adapter_default_limit_when_defer_disabled() {
        // targeting the defer profile without --defer is not n-1
        assert_eq!(
            clone_chain_depth_limit_for_adapter(AdapterType::Databricks, true, false, true),
            Some(1)
        );
        assert_eq!(
            clone_chain_depth_limit_for_adapter(AdapterType::Bigquery, true, false, true),
            Some(3)
        );
    }

    fn test_task_runner_ctx_with_allow_clones(allow_clones: bool) -> TaskRunnerCtx {
        let mut ctx = test_task_runner_ctx(None);
        Arc::get_mut(&mut ctx.inner)
            .expect("sole owner of inner right after construction")
            .dbt_profile = Arc::new(DbtProfile {
            allow_clones,
            ..ctx.dbt_profile().clone()
        });
        ctx
    }

    /// Seed body hashing reads the CSV off disk relative to the project root,
    /// so the write-only record can't be built without pointing the ctx at one.
    fn set_project_root(ctx: &mut TaskRunnerCtx, project_root: &Path) {
        let inner =
            Arc::get_mut(&mut ctx.inner).expect("sole owner of inner right after construction");
        Arc::get_mut(&mut inner.arg)
            .expect("sole owner of args right after construction")
            .io
            .in_dir = project_root.to_path_buf();
    }

    fn set_defer(ctx: &mut TaskRunnerCtx, defer: bool) {
        let inner =
            Arc::get_mut(&mut ctx.inner).expect("sole owner of inner right after construction");
        Arc::get_mut(&mut inner.arg)
            .expect("sole owner of args right after construction")
            .defer = defer;
    }

    fn set_on_defer_to_target(ctx: &mut TaskRunnerCtx) {
        let profile = ctx.dbt_profile().clone();
        Arc::get_mut(&mut ctx.inner)
            .expect("sole owner of inner right after construction")
            .dbt_profile = Arc::new(DbtProfile {
            defer_to_target: Some(profile.target.clone()),
            ..profile
        });
    }

    fn test_seed_on_adapter(adapter: AdapterType) -> DbtSeed {
        let mut seed = DbtSeed::default();
        seed.__base_attr__.adapter = adapter;
        seed
    }

    fn seed_with_csv(project_root: &Path) -> DbtSeed {
        std::fs::create_dir_all(project_root.join("seeds")).unwrap();
        std::fs::write(
            project_root.join("seeds").join("cities.csv"),
            "id,name\n1,Philadelphia\n",
        )
        .unwrap();

        let mut seed = test_seed_on_adapter(AdapterType::Snowflake);
        seed.__common_attr__.unique_id = "seed.test.cities".to_string();
        seed.__common_attr__.name = "cities".to_string();
        seed.__common_attr__.original_file_path = DbtPath::from("seeds/cities.csv");
        set_state_explain_base(&mut seed.__base_attr__, DbtMaterialization::Seed, "cities");
        seed
    }

    fn values_request(record: RunCachePendingExecutionRecord) -> SubmitValuesRequest {
        match record.input {
            RunCachePendingExecutionInput::Values(request) => *request,
            RunCachePendingExecutionInput::Sql(_) => panic!("a seed submits values, not SQL"),
        }
    }

    async fn seed_write_only_request_with(
        allow_clones: bool,
        adapter: AdapterType,
        defer: bool,
        on_defer_to_target: bool,
    ) -> SubmitValuesRequest {
        let project_root = tempfile::tempdir().unwrap();
        let mut seed = seed_with_csv(project_root.path());
        seed.__base_attr__.adapter = adapter;
        let mut ctx = test_task_runner_ctx_with_allow_clones(allow_clones);
        set_project_root(&mut ctx, project_root.path());
        set_defer(&mut ctx, defer);
        if on_defer_to_target {
            set_on_defer_to_target(&mut ctx);
        }

        let record =
            prepare_write_only_execution_record(&ctx, &seed, &task_result_with_sql(""), None)
                .await
                .unwrap()
                .expect("a seed always produces a write-only record");
        values_request(record)
    }

    async fn seed_write_only_request(allow_clones: bool) -> SubmitValuesRequest {
        seed_write_only_request_with(allow_clones, AdapterType::Snowflake, false, false).await
    }

    async fn model_submit_request_with(
        defer: bool,
        on_defer_to_target: bool,
    ) -> SubmitEnrichedSqlRequest {
        let client = Arc::new(RecordingRunCacheClient::default());
        let mut ctx = test_task_runner_ctx(Some(
            client.clone() as dbt_state::service_client::SharedRunCacheServiceClient
        ));
        set_defer(&mut ctx, defer);
        if on_defer_to_target {
            set_on_defer_to_target(&mut ctx);
        }
        let mut model = DbtModel::clone(&make_model(
            "model.test.orders",
            "db",
            "dbt_test",
            "orders",
            DbtMaterialization::Table,
        ));
        model.__base_attr__.adapter = AdapterType::Databricks;
        run_cache_service_before_execution(&ctx, &model, &task_result_with_sql("select 1"), None)
            .await;

        let mut submitted = client.submitted.lock().unwrap();
        assert_eq!(
            submitted.len(),
            1,
            "model should submit exactly one request"
        );
        submitted.remove(0)
    }

    #[dbt_runtime::test]
    async fn seed_request_sends_zero_clone_chain_depth_limit_when_clones_disallowed() {
        // Regression test for https://github.com/dbt-labs/dbt-core/issues/16136.
        // Asserted on the built request rather than on the derivation: the bug
        // was that seeds hardcoded `clone_chain_depth_limit: None`, so a test of
        // the helper alone stays green through a revert. On Snowflake (no adapter
        // default) `Some(0)` can only come from `allow_clones: false`.
        let request = seed_write_only_request(false).await;
        assert_eq!(request.clone_chain_depth_limit, Some(0));
        assert_eq!(request.allow_clones, Some(false));
    }

    #[dbt_runtime::test]
    async fn seed_request_omits_clone_chain_depth_limit_when_clones_allowed() {
        assert_eq!(
            seed_write_only_request(true).await.clone_chain_depth_limit,
            None
        );
    }

    #[test]
    fn clone_chain_depth_limit_for_seed_uses_the_seed_adapter() {
        // The ctx default is Snowflake (no limit), so a Databricks seed proves
        // the node's own adapter decides, not `ctx.default_adapter_type()`.
        let ctx = test_task_runner_ctx_with_allow_clones(true);
        let seed = test_seed_on_adapter(AdapterType::Databricks);
        assert_eq!(
            clone_chain_depth_limit_for_seed(&ctx, &seed, false, false),
            Some(1)
        );
    }

    #[test]
    fn drop_stale_view_sql_drops_when_target_is_a_view_and_materialization_is_not() {
        // Regression test: a target left over as a VIEW by a prior materialization
        // must be dropped before `CREATE OR REPLACE TABLE ... CLONE ...` can succeed.
        assert_eq!(
            drop_stale_view_sql(DbtMaterialization::Table, true, "dev.model_a"),
            Some("drop view if exists dev.model_a".to_string())
        );
        assert_eq!(
            drop_stale_view_sql(DbtMaterialization::Incremental, true, "dev.model_a"),
            Some("drop view if exists dev.model_a".to_string())
        );
    }

    #[test]
    fn drop_stale_view_sql_is_none_when_target_is_not_a_view() {
        assert_eq!(
            drop_stale_view_sql(DbtMaterialization::Table, false, "dev.model_a"),
            None
        );
    }

    #[test]
    fn drop_stale_view_sql_is_none_when_materialization_is_itself_a_view() {
        // Cloning a view target as a view is not the mismatch this guards against.
        assert_eq!(
            drop_stale_view_sql(DbtMaterialization::View, true, "dev.model_a"),
            None
        );
    }

    #[dbt_runtime::test]
    async fn seed_request_respects_reduced_clone_chain_limit_against_prod() {
        // Databricks' default limit is 1; prod with deferral enabled sends n-1.
        let request = seed_write_only_request_with(true, AdapterType::Databricks, true, true).await;
        assert_eq!(request.clone_chain_depth_limit, Some(0));
        assert_eq!(request.allow_clones, Some(true));
        assert!(request.is_defer_to_profile);
        assert!(request.defer_enabled);
    }

    #[dbt_runtime::test]
    async fn seed_request_uses_full_clone_chain_depth_limit_on_dev_target() {
        let request =
            seed_write_only_request_with(true, AdapterType::Databricks, true, false).await;
        assert_eq!(request.clone_chain_depth_limit, Some(1));
        assert!(!request.is_defer_to_profile);
        assert!(request.defer_enabled);
    }

    #[dbt_runtime::test]
    async fn model_request_respects_reduced_clone_chain_limit_against_prod() {
        // Databricks' default limit is 1; prod with deferral enabled sends n-1.
        let request = model_submit_request_with(true, true).await;
        assert_eq!(request.clone_chain_depth_limit, Some(0));
        assert_eq!(request.allow_clones, Some(true));
        assert!(request.is_defer_to_profile);
        assert!(request.defer_enabled);
    }

    #[dbt_runtime::test]
    async fn model_request_uses_full_clone_chain_depth_limit_against_prod_with_no_defer() {
        // `--no-defer` on prod skips the n-1 reservation
        let request = model_submit_request_with(false, true).await;
        assert_eq!(request.clone_chain_depth_limit, Some(1));
        assert_eq!(request.allow_clones, Some(true));
        assert!(request.is_defer_to_profile);
        assert!(!request.defer_enabled);
    }

    fn state_explain_model(materialized: DbtMaterialization) -> DbtModel {
        let mut model = DbtModel::default();
        model.__common_attr__.unique_id = "model.test.orders".to_string();
        model.__common_attr__.name = "orders".to_string();
        set_state_explain_base(&mut model.__base_attr__, materialized, "orders");
        model
    }

    fn state_explain_seed() -> DbtSeed {
        let mut seed = DbtSeed::default();
        seed.__common_attr__.unique_id = "seed.test.cities".to_string();
        seed.__common_attr__.name = "cities".to_string();
        set_state_explain_base(&mut seed.__base_attr__, DbtMaterialization::Seed, "cities");
        seed
    }

    fn state_explain_snapshot() -> DbtSnapshot {
        let mut snapshot = DbtSnapshot::default();
        snapshot.__common_attr__.unique_id = "snapshot.test.orders_snapshot".to_string();
        snapshot.__common_attr__.name = "orders_snapshot".to_string();
        set_state_explain_base(
            &mut snapshot.__base_attr__,
            DbtMaterialization::Snapshot,
            "orders_snapshot",
        );
        snapshot
    }

    fn set_state_explain_base(
        base: &mut dbt_schemas::schemas::nodes::NodeBaseAttributes,
        materialized: DbtMaterialization,
        alias: &str,
    ) {
        base.database = "analytics".to_string();
        base.schema = "marts".to_string();
        base.alias = alias.to_string();
        base.materialized = materialized;
        base.quoting = ResolvedQuoting::trues();
    }

    /// Rebuilds freshness values from cloneable `(FQN, timestamp)` pairs.
    #[derive(Clone)]
    enum MockFreshnessResponse {
        Ok(Vec<(String, i64)>),
        Err(AdapterErrorKind),
        Cancelled,
    }

    fn mock_freshness_result(
        response: MockFreshnessResponse,
    ) -> Result<BTreeMap<String, MetadataFreshness>, Cancellable<AdapterError>> {
        match response {
            MockFreshnessResponse::Ok(entries) => Ok(entries
                .into_iter()
                .map(|(fqn, epoch_millis)| {
                    (
                        fqn,
                        MetadataFreshness {
                            last_altered: Utc.timestamp_millis_opt(epoch_millis).unwrap(),
                            is_view: false,
                            object_type: None,
                        },
                    )
                })
                .collect()),
            MockFreshnessResponse::Err(kind) => Err(Cancellable::Error(AdapterError::new(
                kind,
                "mock freshness failure",
            ))),
            MockFreshnessResponse::Cancelled => Err(Cancellable::Cancelled),
        }
    }

    /// Test double for freshness results and override-call recording.
    struct MockMetadataAdapter {
        response: Mutex<MockFreshnessResponse>,
        calls: Mutex<Vec<BTreeMap<String, FreshnessOverride>>>,
    }

    impl MockMetadataAdapter {
        fn with_response(response: MockFreshnessResponse) -> Self {
            Self {
                response: Mutex::new(response),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn recorded_override_maps(&self) -> Vec<BTreeMap<String, FreshnessOverride>> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl MetadataAdapter for MockMetadataAdapter {
        fn adapter_type(&self) -> AdapterType {
            AdapterType::Bigquery
        }

        fn build_schemas_from_stats_sql(
            &self,
            _: Arc<RecordBatch>,
        ) -> AdapterResult<BTreeMap<String, CatalogTable>> {
            Ok(BTreeMap::new())
        }

        fn build_columns_from_get_columns(
            &self,
            _: Arc<RecordBatch>,
        ) -> AdapterResult<BTreeMap<String, BTreeMap<String, ColumnMetadata>>> {
            Ok(BTreeMap::new())
        }

        fn create_schemas_if_not_exists(
            &self,
            _: &minijinja::State<'_, '_>,
            _: Vec<(String, String, String)>,
        ) -> AdapterResult<Vec<(String, String, String, AdapterResult<()>)>> {
            Ok(Vec::new())
        }

        fn list_relations_schemas_inner(
            &self,
            _: Option<String>,
            _: Option<ExecutionPhase>,
            _: &[Arc<dyn BaseRelation>],
            _: Option<&str>,
            _: CancellationToken,
        ) -> AsyncAdapterResult<'_, HashMap<String, AdapterResult<Arc<Schema>>>> {
            Box::pin(async { Ok(HashMap::new()) })
        }

        fn list_relations_schemas_by_patterns_inner(
            &self,
            _: &[RelationPattern],
            _: CancellationToken,
        ) -> AsyncAdapterResult<'_, Vec<(String, AdapterResult<RelationSchemaPair>)>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn freshness_inner(
            &self,
            _: &[Arc<dyn BaseRelation>],
            _: CancellationToken,
        ) -> AsyncAdapterResult<'_, BTreeMap<String, MetadataFreshness>> {
            Box::pin(async { Ok(BTreeMap::new()) })
        }

        fn freshness_all_in_schema_inner<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a [Arc<dyn BaseRelation>],
            _: &'a MetadataQueryOptions,
            _: CancellationToken,
        ) -> AsyncAdapterResult<'a, BTreeMap<String, MetadataFreshness>> {
            let response = self.response.lock().unwrap().clone();
            Box::pin(async move { mock_freshness_result(response) })
        }

        fn list_relations_in_parallel_inner(
            &self,
            _: &[CatalogAndSchema],
            _: CancellationToken,
            _: bool,
        ) -> AsyncAdapterResult<'_, BTreeMap<CatalogAndSchema, AdapterResult<RelationVec>>>
        {
            Box::pin(async { Ok(BTreeMap::new()) })
        }

        fn fetch_view_definitions_inner<'a>(
            &'a self,
            _: &'a [Arc<dyn BaseRelation>],
            _: CancellationToken,
        ) -> AsyncAdapterResult<'a, ViewDefinitionFetchResult> {
            Box::pin(async { Ok(ViewDefinitionFetchResult::default()) })
        }

        fn freshness_with_overrides_and_options<'a>(
            &'a self,
            relations: &'a [Arc<dyn BaseRelation>],
            overrides: &'a BTreeMap<String, FreshnessOverride>,
            _options: &'a MetadataQueryOptions,
            _token: CancellationToken,
        ) -> AsyncAdapterResult<'a, BTreeMap<String, MetadataFreshness>> {
            self.calls.lock().unwrap().push(overrides.clone());
            let response = self.response.lock().unwrap().clone();
            with_time_machine_metadata_wrapper(
                "global",
                "freshness_with_overrides",
                args_freshness_with_overrides(
                    relations.iter().map(|r| r.semantic_fqn()),
                    overrides,
                    None,
                ),
                async move { mock_freshness_result(response) },
            )
        }
    }

    fn bigquery_test_relation(schema: &str, table: &str) -> (String, Arc<dyn BaseRelation>) {
        let relation: Arc<dyn BaseRelation> = create_relation(
            AdapterType::Bigquery,
            "db".to_string(),
            schema.to_string(),
            Some(table.to_string()),
            None,
            ResolvedQuoting::default(),
        )
        .unwrap()
        .into();
        let name = relation.semantic_fqn();
        (name, relation)
    }

    #[dbt_runtime::test]
    async fn coalesced_refresh_caches_matched_and_unmatched_relations() {
        let ctx = test_task_runner_ctx(None);
        let cache = &ctx.inner.run_cache_ctx.run_cache_metadata;
        let (matched_name, matched_relation) = bigquery_test_relation("analytics", "orders");
        let (unmatched_name, unmatched_relation) = bigquery_test_relation("analytics", "customers");
        let relations = BTreeMap::from([
            (matched_name.clone(), matched_relation),
            (unmatched_name.clone(), unmatched_relation),
        ]);
        let adapter = MockMetadataAdapter::with_response(MockFreshnessResponse::Ok(vec![(
            matched_name.clone(),
            1_234_000,
        )]));

        refresh_last_modified_epochs_bigquery_coalesced(
            &ctx,
            cache,
            &adapter,
            never_cancels(),
            "db",
            "analytics",
            &relations,
        )
        .await
        .unwrap();

        assert_eq!(
            cache.last_modified_epoch(&matched_name),
            Some(Some(1_234_000))
        );
        assert_eq!(cache.last_modified_epoch(&unmatched_name), Some(None));
    }

    #[dbt_runtime::test]
    async fn coalesced_refresh_fails_open_for_whole_batch_on_generic_error() {
        // Cache unknown for every relation in a failed batch.
        let ctx = test_task_runner_ctx(None);
        let cache = &ctx.inner.run_cache_ctx.run_cache_metadata;
        let (first_name, first_relation) = bigquery_test_relation("analytics", "orders");
        let (second_name, second_relation) = bigquery_test_relation("analytics", "customers");
        let relations = BTreeMap::from([
            (first_name.clone(), first_relation),
            (second_name.clone(), second_relation),
        ]);
        let adapter =
            MockMetadataAdapter::with_response(MockFreshnessResponse::Err(AdapterErrorKind::Io));

        refresh_last_modified_epochs_bigquery_coalesced(
            &ctx,
            cache,
            &adapter,
            never_cancels(),
            "db",
            "analytics",
            &relations,
        )
        .await
        .unwrap();

        assert_eq!(cache.last_modified_epoch(&first_name), Some(None));
        assert_eq!(cache.last_modified_epoch(&second_name), Some(None));
    }

    #[dbt_runtime::test]
    async fn coalesced_refresh_replays_legacy_schema_recording() {
        let _guard = TIME_MACHINE_TEST_LOCK.lock().await;
        reset_time_machine_globals().await.unwrap();

        let dir = tempfile::tempdir().unwrap();
        let (name, relation) = bigquery_test_relation("analytics", "orders");
        let relations = vec![Arc::clone(&relation)];
        let adapter = MockMetadataAdapter::with_response(MockFreshnessResponse::Ok(vec![(
            name.clone(),
            2_345_000,
        )]));
        let handle = get_or_init_recording(
            dir.path(),
            "bigquery",
            "legacy-submit-time",
            None,
            never_cancels(),
        );
        adapter
            .freshness_all_in_schema(
                "db",
                "analytics",
                &relations,
                &MetadataQueryOptions::default(),
                never_cancels(),
            )
            .await
            .unwrap();
        handle.shutdown().await.unwrap();

        reset_time_machine_globals().await.unwrap();
        get_or_init_replayer(|| Ok(Arc::new(EventReplayer::load(dir.path())?))).unwrap();

        let ctx = test_task_runner_ctx(None);
        let cache = &ctx.inner.run_cache_ctx.run_cache_metadata;
        refresh_last_modified_epochs_bigquery_coalesced(
            &ctx,
            cache,
            &adapter,
            never_cancels(),
            "db",
            "analytics",
            &BTreeMap::from([(name.clone(), relation)]),
        )
        .await
        .unwrap();

        assert_eq!(cache.last_modified_epoch(&name), Some(Some(2_345_000)));
        reset_time_machine_globals().await.unwrap();
    }

    #[dbt_runtime::test]
    async fn coalesced_refresh_propagates_cancellation_and_retries_for_waiters() {
        let ctx = test_task_runner_ctx(None);
        let cache = &ctx.inner.run_cache_ctx.run_cache_metadata;
        let (first_name, first_relation) = bigquery_test_relation("analytics", "orders");
        let (second_name, second_relation) = bigquery_test_relation("analytics", "customers");
        let adapter = Arc::new(MockMetadataAdapter::with_response(
            MockFreshnessResponse::Cancelled,
        ));

        let holder = cache
            .join_schema_fetch("db", "analytics", &BTreeMap::new())
            .await;
        let relation_sets = vec![
            BTreeMap::from([(first_name.clone(), first_relation)]),
            BTreeMap::from([(second_name.clone(), second_relation)]),
        ];
        let mut callers = Vec::new();
        for relations in &relation_sets {
            let mut caller = Box::pin(refresh_last_modified_epochs_bigquery_coalesced(
                &ctx,
                cache,
                adapter.as_ref(),
                never_cancels(),
                "db",
                "analytics",
                relations,
            ));
            assert!(futures::poll!(caller.as_mut()).is_pending());
            callers.push(caller);
        }
        drop(holder);

        for caller in callers {
            assert!(caller.await.is_err());
        }
        assert_eq!(adapter.recorded_override_maps().len(), 2);
        assert_eq!(cache.last_modified_epoch(&first_name), None);
        assert_eq!(cache.last_modified_epoch(&second_name), None);
    }

    #[dbt_runtime::test]
    async fn concurrent_schema_refreshes_share_one_query() {
        let ctx = test_task_runner_ctx(None);
        let cache = &ctx.inner.run_cache_ctx.run_cache_metadata;
        let (first_name, first_relation) = bigquery_test_relation("analytics", "orders");
        let (second_name, second_relation) = bigquery_test_relation("analytics", "customers");
        let (third_name, third_relation) = bigquery_test_relation("analytics", "payments");
        let adapter = Arc::new(MockMetadataAdapter::with_response(
            MockFreshnessResponse::Ok(vec![]),
        ));

        // Hold the gate until all three callers have joined.
        let holder = cache
            .join_schema_fetch("db", "analytics", &BTreeMap::new())
            .await;
        let relation_sets = vec![
            BTreeMap::from([(first_name.clone(), first_relation)]),
            BTreeMap::from([(second_name.clone(), second_relation)]),
            BTreeMap::from([(third_name.clone(), third_relation)]),
        ];
        let mut callers = Vec::new();
        for relations in &relation_sets {
            let mut caller = Box::pin(refresh_last_modified_epochs_bigquery_coalesced(
                &ctx,
                cache,
                adapter.as_ref(),
                never_cancels(),
                "db",
                "analytics",
                relations,
            ));
            // Ensure this request joins before releasing the holder.
            assert!(futures::poll!(caller.as_mut()).is_pending());
            callers.push(caller);
        }

        drop(holder);
        for caller in callers {
            caller.await.unwrap();
        }
        assert_eq!(adapter.recorded_override_maps().len(), 1);
        assert_eq!(cache.last_modified_epoch(&first_name), Some(None));
        assert_eq!(cache.last_modified_epoch(&second_name), Some(None));
        assert_eq!(cache.last_modified_epoch(&third_name), Some(None));
    }

    #[dbt_runtime::test]
    async fn group_refresh_threads_overrides_to_the_adapter() {
        // Override relations must bypass coalescing and retain their config.
        let ctx = test_task_runner_ctx(None);
        let cache = &ctx.inner.run_cache_ctx.run_cache_metadata;
        let (name, relation) = bigquery_test_relation("analytics", "source_events");
        let relations = BTreeMap::from([(name.clone(), relation)]);
        let overrides = BTreeMap::from([(
            name.clone(),
            FreshnessOverride::Field {
                field: "loaded_at".to_string(),
                filter: None,
            },
        )]);
        let adapter = MockMetadataAdapter::with_response(MockFreshnessResponse::Ok(Vec::new()));
        let prefetch_guards = begin_last_modified_prefetches(cache, &relations).await;

        refresh_last_modified_epochs_group(
            &ctx,
            &adapter,
            never_cancels(),
            &relations,
            &overrides,
            &prefetch_guards,
        )
        .await
        .unwrap();

        let recorded = adapter.recorded_override_maps();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].len(), 1);
        match recorded[0].get(&name) {
            Some(FreshnessOverride::Field { field, .. }) => assert_eq!(field, "loaded_at"),
            other => panic!("expected a Field override for {name}, got {other:?}"),
        }
    }
}
