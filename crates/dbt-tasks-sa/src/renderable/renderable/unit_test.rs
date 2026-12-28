use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Debug;
use std::future::Future;
use std::io::Cursor;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Weak};

use dbt_adapter::formatter::SqlLiteralFormatter;
use dbt_adapter::metadata::BIGQUERY_PSEUDOCOLUMNS;
use dbt_adapter::relation::{RelationObject, create_relation_from_node};
use dbt_adapter::sql_types::{TypeOps, make_arrow_field};
use dbt_adapter::stmt_splitter::{DefaultStmtSplitter, StmtSplitter};
use dbt_adapter::{Adapter, Column, ColumnBuilder};
use dbt_adapter_core::{AdapterType, ExecutionPhase, quote_char};
use dbt_adapter_engine::error::into_fs_error;
use dbt_common::cancellation::Cancellable;
use dbt_common::collections::SccHashMap;
use dbt_common::constants::DBT_CTE_PREFIX;
use dbt_common::io_args::{ReplayMode, TimeMachineMode};
use dbt_common::static_analysis::is_static_analysis_off_or_baseline;
use dbt_common::stats::NodeStatus;
use dbt_common::stdfs;
use dbt_common::tracing::dbt_emit::emit_trace_log_message;
use dbt_common::{ErrorCode, FsResult, MacroSpansOnly, err, fs_err};
use dbt_jinja_utils::jinja_environment::JinjaEnv;
use dbt_jinja_utils::phases::compile::DependencyValidationConfig;
use dbt_jinja_utils::phases::run::build_run_node_context;
use dbt_jinja_utils::serde::single_expression_body;
use dbt_jinja_utils::utils::macro_spans_to_macro_span_vec;
use dbt_jinja_utils::utils::render_sql;
use dbt_jinja_utils::{ConfiguredVar, env_var};
use dbt_scheduler::instructions::SqlInstruction;
use dbt_schema_store::{CanonicalFqn, CanonicalIdentifier, SchemaStoreTrait};
use dbt_schemas::schemas;
use dbt_schemas::schemas::InternalDbtNode;
use dbt_schemas::schemas::common::{DbtMaterialization, Rows};
use dbt_schemas::schemas::properties::UnitTestOverrides;
use dbt_schemas::schemas::relations::base::BaseRelation;
use dbt_schemas::schemas::{DbtUnitTest, InternalDbtNodeAttributes, NodePathKind};
use dbt_tasks_core::context::{TaskRunnerCtx, TaskRunnerCtxInner};
use dbt_tasks_core::render_task_hooks::RenderTaskHooks;
use dbt_tasks_core::task::TaskResult;
use dbt_tasks_core::unit_test_schema::{
    FixtureSchemaCachePolicy, UnitTestExpectedSchemaKey, UnitTestExpectedSchemaKeyInput,
    UnitTestSchemaState,
};
use dbt_telemetry::{ExecutionPhase as TelemetryExecutionPhase, NodeType};

use crate::renderable::unit_test_typing::{BigqueryTyping, DatabricksTyping, SnowflakeTyping};
use crate::task::{effective_unit_test_execute, is_replay_active};

use super::common::handle_render_result;
use crate::sql::dialect::sqlparser_dialect_for;
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use csv::ReaderBuilder;
use itertools::Itertools;
use minijinja::listener::RenderingEventListener;
use minijinja::value::{Object, OverlayMap};
use minijinja::{CodeLocation, State, Value, Value as MinijinjaValue};
use sqlparser::ast::{
    Expr, Ident, Query, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, TableFactor,
};
use sqlparser::dialect::{DatabricksDialect, Dialect};
use sqlparser::tokenizer::{Location, Token, Tokenizer, Whitespace};

type YmlValue = dbt_yaml::Value;

const COMPILED_INCREMENTAL_SCHEMA_MARKER: &str = ".compiled_incremental_unit_test_schema_v1";
const UNIT_TEST_SCHEMA_PROBE_MARKER: &str = ".unit_test_schema_probe_v2";
/// `FsTimeMachine` conformance archives carrying this marker probed SQL givens
/// as fixture CTEs; older `FsTimeMachine` archives probed physical upstream
/// relations and keep doing so. In-repo `--fs-replay` (`RecordReplayEngine`)
/// fixtures run the live SQL-fixture CTE probe directly.
const SQL_FIXTURE_SCHEMA_MARKER: &str = ".sql_fixture_expected_schema_v1";

type FetchedRelationSchemas = HashMap<(AdapterType, UnitTestSchemaTarget, CanonicalFqn), SchemaRef>;
type FixtureSchemaFetchKey = (usize, CanonicalFqn);

#[derive(Default)]
struct FixtureSchemaFetchState {
    cached_default_schema: parking_lot::RwLock<Option<SchemaRef>>,
    coordinated_schemas: parking_lot::RwLock<Vec<(AdapterType, SchemaRef)>>,
    schemas: tokio::sync::Mutex<HashMap<AdapterType, SchemaRef>>,
}

impl FixtureSchemaFetchState {
    fn coordinated_schema_adapter(&self, schema: &SchemaRef) -> Option<AdapterType> {
        self.coordinated_schemas.read().iter().rev().find_map(
            |(adapter_type, coordinated_schema)| {
                Arc::ptr_eq(schema, coordinated_schema).then_some(*adapter_type)
            },
        )
    }

    fn record_coordinated_schema(&self, adapter_type: AdapterType, schema: &SchemaRef) {
        let mut schemas = self.coordinated_schemas.write();
        if let Some((producer, _)) = schemas
            .iter_mut()
            .find(|(_, coordinated_schema)| Arc::ptr_eq(schema, coordinated_schema))
        {
            *producer = adapter_type;
            return;
        }
        schemas.push((adapter_type, Arc::clone(schema)));
    }
}

fn schema_adapter_for_reuse(
    state: &FixtureSchemaFetchState,
    schema: &SchemaRef,
    declared_adapter: AdapterType,
) -> AdapterType {
    state
        .coordinated_schema_adapter(schema)
        .unwrap_or(declared_adapter)
}

fn cached_fixture_schema_requires_refresh(
    adapter_is_mock: bool,
    from_prior_invocation: bool,
) -> bool {
    from_prior_invocation && !adapter_is_mock
}

struct FixtureSchemaFetchEntry {
    invocation: Weak<TaskRunnerCtxInner>,
    state: Arc<FixtureSchemaFetchState>,
}

// The shared schema store is relation-keyed. Keep exact adapter results while the invocation is
// alive, and keep foreign fixture schemas out of that store.
static FIXTURE_SCHEMA_FETCH_STATES: LazyLock<
    parking_lot::Mutex<HashMap<FixtureSchemaFetchKey, FixtureSchemaFetchEntry>>,
> = LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UnitTestSchemaPolicy {
    use_compiled_incremental: bool,
    preserve_recorded_probe_sql: bool,
    use_sql_fixtures: bool,
}

/// Identifies which unit test relation schema is being resolved for error reporting.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum UnitTestSchemaTarget {
    GivenUpstream,
    ExpectedModel { incremental_expected_path: bool },
}

impl UnitTestSchemaTarget {
    fn subject(self) -> &'static str {
        match self {
            Self::GivenUpstream => "unit test upstream relation from `given`",
            Self::ExpectedModel {
                incremental_expected_path: false,
            } => "unit test model-under-test relation from `expect`",
            Self::ExpectedModel {
                incremental_expected_path: true,
            } => "incremental unit test model-under-test relation from `expect`",
        }
    }
}

fn fetched_relation_schema(
    schemas: &FetchedRelationSchemas,
    adapter_type: AdapterType,
    schema_target: UnitTestSchemaTarget,
    canonical_fqn: &CanonicalFqn,
) -> Option<SchemaRef> {
    schemas
        .get(&(adapter_type, schema_target, canonical_fqn.clone()))
        .map(Arc::clone)
}

fn fixture_schema_fetch_state(
    ctx: &TaskRunnerCtx,
    canonical_fqn: &CanonicalFqn,
) -> Arc<FixtureSchemaFetchState> {
    let invocation = Arc::as_ptr(&ctx.inner) as usize;
    let key = (invocation, canonical_fqn.clone());
    let mut states = FIXTURE_SCHEMA_FETCH_STATES.lock();
    states.retain(|_, entry| entry.invocation.strong_count() > 0);
    if let Some(entry) = states.get(&key) {
        return Arc::clone(&entry.state);
    }

    let state = Arc::new(FixtureSchemaFetchState::default());
    states.insert(
        key,
        FixtureSchemaFetchEntry {
            invocation: Arc::downgrade(&ctx.inner),
            state: Arc::clone(&state),
        },
    );
    state
}

async fn fetch_adapter_fixture_schema<F, Fut, L>(
    state: &FixtureSchemaFetchState,
    adapter_type: AdapterType,
    default_adapter_type: AdapterType,
    owner_adapter_type: Option<AdapterType>,
    latest_schema: L,
    fetch: F,
) -> FsResult<SchemaRef>
where
    F: FnOnce(Option<Arc<dyn SchemaStoreTrait>>) -> Fut,
    Fut: Future<Output = FsResult<SchemaRef>>,
    L: FnOnce() -> Option<(AdapterType, SchemaRef)>,
{
    let mut schemas = state.schemas.lock().await;
    if let Some(cached_schema) = schemas.get(&adapter_type).map(Arc::clone) {
        let schema = latest_schema()
            .filter(|_| owner_adapter_type == Some(adapter_type))
            .filter(|(declared_adapter, schema)| {
                state
                    .coordinated_schema_adapter(schema)
                    .unwrap_or(*declared_adapter)
                    == adapter_type
            })
            .map(|(_, schema)| schema)
            .unwrap_or(cached_schema);
        if adapter_type == default_adapter_type {
            *state.cached_default_schema.write() = Some(Arc::clone(&schema));
        }
        schemas.insert(adapter_type, Arc::clone(&schema));
        return Ok(schema);
    }

    // Only the relation's owner may refresh its shared or persistent schema.
    let schema_cache = (owner_adapter_type != Some(adapter_type)).then(|| {
        Arc::new(dbt_schema_store::mock_store::MockSchemaStore::new()) as Arc<dyn SchemaStoreTrait>
    });
    let schema = fetch(schema_cache).await?;
    state.record_coordinated_schema(adapter_type, &schema);
    if adapter_type == default_adapter_type {
        *state.cached_default_schema.write() = Some(Arc::clone(&schema));
    }
    schemas.insert(adapter_type, Arc::clone(&schema));
    Ok(schema)
}

fn adapter_fixture_schema_coordination_key(
    canonical_fqn: &CanonicalFqn,
    adapter_type: AdapterType,
) -> CanonicalFqn {
    let adapter_name: &'static str = adapter_type.into();
    let table = CanonicalIdentifier::new(format!(
        "\0unit-test-fixture-schema:{adapter_name}:{}",
        canonical_fqn.table().name()
    ));
    CanonicalFqn::new(canonical_fqn.catalog(), canonical_fqn.schema(), &table)
}

async fn coordinate_adapter_fixture_schema_fetch<F, Fut, L>(
    state: &FixtureSchemaFetchState,
    schema_state: &UnitTestSchemaState,
    schema_cache: &dyn SchemaStoreTrait,
    adapter_type: AdapterType,
    default_adapter_type: AdapterType,
    owner_adapter_type: Option<AdapterType>,
    canonical_fqn: &CanonicalFqn,
    latest_schema: L,
    fetch: F,
) -> FsResult<SchemaRef>
where
    F: FnOnce(Option<Arc<dyn SchemaStoreTrait>>) -> Fut,
    Fut: Future<Output = FsResult<SchemaRef>>,
    L: Fn() -> Option<(AdapterType, SchemaRef)>,
{
    // NUL cannot occur in warehouse identifiers, so this adapter-qualified key cannot collide
    // with a relation in the shared schema cache.
    let coordination_key = adapter_fixture_schema_coordination_key(canonical_fqn, adapter_type);
    let latest_schema = &latest_schema;
    let coordinated_schema = schema_state
        .get_or_try_fetch_fixture_schema(
            coordination_key,
            schema_cache,
            FixtureSchemaCachePolicy::Refresh,
            || {
                fetch_adapter_fixture_schema(
                    state,
                    adapter_type,
                    default_adapter_type,
                    owner_adapter_type,
                    latest_schema,
                    fetch,
                )
            },
        )
        .await?;

    // The shared coordinator provides metrics and cross-task serialization. Recheck the local
    // adapter entry so a later same-adapter schema update is still observed.
    fetch_adapter_fixture_schema(
        state,
        adapter_type,
        default_adapter_type,
        owner_adapter_type,
        latest_schema,
        |_| async move { Ok(coordinated_schema) },
    )
    .await
}

async fn serialize_fixture_schema_fetch<F, Fut>(
    ctx: &TaskRunnerCtx,
    adapter_type: AdapterType,
    canonical_fqn: &CanonicalFqn,
    fetch: F,
) -> FsResult<SchemaRef>
where
    F: FnOnce(Option<Arc<dyn SchemaStoreTrait>>) -> Fut,
    Fut: Future<Output = FsResult<SchemaRef>>,
{
    let state = fixture_schema_fetch_state(ctx, canonical_fqn);
    let owner_adapter_type = fixture_schema_owner(ctx, canonical_fqn);
    coordinate_adapter_fixture_schema_fetch(
        state.as_ref(),
        &ctx.inner.unit_test_schema,
        ctx.schema_cache.as_ref(),
        adapter_type,
        ctx.default_adapter_type(),
        owner_adapter_type,
        canonical_fqn,
        || {
            let owner_adapter = owner_adapter_type?;
            let schema = ctx.schema_cache.get_schema(canonical_fqn)?.into_inner();
            let schema_adapter = schema_adapter_for_reuse(state.as_ref(), &schema, owner_adapter);
            Some((schema_adapter, schema))
        },
        fetch,
    )
    .await
}

fn schema_owner_adapter(
    schema_cache: &dyn SchemaStoreTrait,
    canonical_fqn: &CanonicalFqn,
    current_adapter: impl FnOnce(&str) -> Option<AdapterType>,
    deferred_adapter: impl FnOnce(&str) -> Option<AdapterType>,
) -> Option<AdapterType> {
    match schema_cache.schema_owner(canonical_fqn)? {
        dbt_schema_store::SchemaOwner::Current(unique_id) => current_adapter(&unique_id),
        dbt_schema_store::SchemaOwner::Deferred(unique_id) => deferred_adapter(&unique_id),
    }
}

fn fixture_schema_owner(ctx: &TaskRunnerCtx, canonical_fqn: &CanonicalFqn) -> Option<AdapterType> {
    schema_owner_adapter(
        ctx.schema_cache.as_ref(),
        canonical_fqn,
        |unique_id| {
            ctx.nodes()
                .get_node(unique_id)
                .map(|node| ctx.adapter_type_for(node))
        },
        |unique_id| {
            ctx.defer_nodes()?
                .get_node(unique_id)
                .map(|node| ctx.adapter_type_for(node))
        },
    )
}

fn is_adapter_scoped_schema_target(schema_target: UnitTestSchemaTarget) -> bool {
    matches!(
        schema_target,
        UnitTestSchemaTarget::GivenUpstream
            | UnitTestSchemaTarget::ExpectedModel {
                incremental_expected_path: true
            }
    )
}

fn requires_adapter_scoped_relation_schema(
    ctx: &TaskRunnerCtx,
    adapter: &Adapter,
    schema_target: UnitTestSchemaTarget,
) -> bool {
    is_adapter_scoped_schema_target(schema_target)
        && ctx.adapter_store().declared().len() > 1
        && adapter.as_replay().is_none()
        && !is_replay_active(ctx)
}

fn cached_deferred_schema_for_adapter(
    schema_cache: &dyn SchemaStoreTrait,
    canonical_fqn: &CanonicalFqn,
    deferred_relation: Option<(&CanonicalFqn, AdapterType)>,
    adapter_type: AdapterType,
    fetch_state: &FixtureSchemaFetchState,
) -> Option<SchemaRef> {
    let (deferred_fqn, deferred_adapter) = deferred_relation?;
    if deferred_fqn != canonical_fqn || deferred_adapter != adapter_type {
        return None;
    }

    let _fetch_guard = fetch_state.schemas.try_lock().ok()?;
    let schema = schema_cache
        .get_schema(canonical_fqn)
        .map(|entry| entry.inner().clone())?;
    let schema_adapter = schema_adapter_for_reuse(fetch_state, &schema, deferred_adapter);
    (schema_adapter == adapter_type).then_some(schema)
}

fn cached_schema_for_adapter(
    ctx: &TaskRunnerCtx,
    canonical_fqn: &CanonicalFqn,
    relation_unique_id: Option<&str>,
    deferred_relation_unique_id: Option<&str>,
    adapter_type: AdapterType,
    fetch_state: &FixtureSchemaFetchState,
) -> Option<SchemaRef> {
    let owner_adapter = fixture_schema_owner(ctx, canonical_fqn);
    if owner_adapter != Some(adapter_type) {
        return None;
    }
    let adapter = ctx.adapter_store().get(adapter_type).ok()?;
    let adapter_is_mock = adapter.engine().is_mock();
    let from_prior_invocation = ctx
        .schema_cache
        .schema_is_from_prior_invocation(canonical_fqn);
    if cached_fixture_schema_requires_refresh(adapter_is_mock, from_prior_invocation) {
        return None;
    }

    let current_schema = relation_unique_id.and_then(|_| {
        let _fetch_guard = fetch_state.schemas.try_lock().ok()?;
        let schema = ctx.schema_cache.get_schema(canonical_fqn)?.into_inner();
        let schema_adapter = schema_adapter_for_reuse(fetch_state, &schema, adapter_type);
        (schema_adapter == adapter_type).then_some(schema)
    });
    if current_schema.is_some() {
        return current_schema;
    }

    if !adapter_is_mock {
        return None;
    }
    let deferred_unique_id = deferred_relation_unique_id?;
    let defer_node = ctx.defer_nodes()?.get_node(deferred_unique_id)?;
    let deferred_relation =
        create_relation_from_node(defer_node.node_adapter(), defer_node, None).ok()?;
    let deferred_fqn = deferred_relation.get_canonical_fqn().ok()?;
    cached_deferred_schema_for_adapter(
        ctx.schema_cache.as_ref(),
        canonical_fqn,
        Some((&deferred_fqn, ctx.adapter_type_for(defer_node))),
        adapter_type,
        fetch_state,
    )
}

fn matching_captured_relation_unique_id<'a>(
    relations: impl IntoIterator<Item = (&'a str, &'a CanonicalFqn)>,
    canonical_fqn: &CanonicalFqn,
) -> Option<String> {
    let mut matching_unique_id = None;
    for (unique_id, relation_fqn) in relations {
        if relation_fqn != canonical_fqn {
            continue;
        }
        match matching_unique_id {
            Some(previous) if previous != unique_id => return None,
            Some(_) => {}
            None => matching_unique_id = Some(unique_id),
        }
    }
    matching_unique_id.map(str::to_string)
}

fn fixture_relation_unique_id(
    given_input: &str,
    captured_unique_id: Option<String>,
    tested_node: Option<(&str, &CanonicalFqn)>,
    canonical_fqn: &CanonicalFqn,
) -> Option<String> {
    if given_input != "this" {
        return captured_unique_id;
    }

    tested_node
        .filter(|(_, tested_fqn)| *tested_fqn == canonical_fqn)
        .map(|(unique_id, _)| unique_id.to_string())
}

fn given_fixture_schema_fetch_policy(
    adapter_scoped_schema: bool,
    adapter_schema_exists: bool,
    should_refresh: bool,
    schema_exists: bool,
) -> Option<FixtureSchemaCachePolicy> {
    let refresh_for_adapter = adapter_scoped_schema && schema_exists && !adapter_schema_exists;
    (refresh_for_adapter || should_refresh || !schema_exists).then_some(
        if refresh_for_adapter || should_refresh {
            FixtureSchemaCachePolicy::Refresh
        } else {
            FixtureSchemaCachePolicy::Reuse
        },
    )
}

struct UnitTestSchemaProbe {
    schema_sql: String,
    ctes: String,
    query_sql: String,
}

#[derive(Clone)]
struct ExpectedSchemaInferenceOptions {
    use_query_schema_fallback: bool,
    try_structural_inference: bool,
    cache_result: bool,
    preserve_recorded_probe_sql: bool,
    /// Match the relation resolved for `this`, including its version and quoting.
    mock_self_relation: Option<String>,
    /// Given relations with `format: sql`. Their fixtures carry their own
    /// column types, so the probe reads them instead of the physical relation.
    sql_fixture_relations: Vec<String>,
}

fn should_use_query_schema_fallback(
    is_tested_model_ephemeral: bool,
    effective_execute: schemas::profiles::Execute,
    replay_active: bool,
    mantle_replay: bool,
) -> bool {
    // Core records the temporary-table probe, including for ephemeral models.
    // Fusion's own ephemeral recordings retain their query-schema protocol.
    (is_tested_model_ephemeral && !mantle_replay)
        || (!effective_execute.is_default() && !replay_active)
}

fn is_incremental_override(unit_test: &DbtUnitTest) -> Option<bool> {
    unit_test
        .__unit_test_attr__
        .overrides
        .as_ref()
        .and_then(|overrides| overrides.macros.as_ref().as_ref())
        .and_then(|macros| macros.get("is_incremental"))
        .and_then(YmlValue::as_bool)
}

fn unit_test_schema_policy(
    ctx: &TaskRunnerCtx,
    unit_test: &DbtUnitTest,
) -> FsResult<UnitTestSchemaPolicy> {
    let override_value = is_incremental_override(unit_test);
    let recording = match ctx.inner.arg.replay.as_ref() {
        Some(ReplayMode::FsTimeMachine(TimeMachineMode::Record(config))) => Some((
            config.output_path.join(config.invocation_id.to_string()),
            true,
        )),
        Some(ReplayMode::FsTimeMachine(TimeMachineMode::Replay(config))) => {
            Some((config.artifact_path.clone(), false))
        }
        Some(ReplayMode::MantleReplay(_)) => {
            return Ok(UnitTestSchemaPolicy {
                use_compiled_incremental: false,
                preserve_recorded_probe_sql: true,
                use_sql_fixtures: false,
            });
        }
        Some(_) | None => None,
    };
    schema_policy_for_recording(
        override_value,
        recording
            .as_ref()
            .map(|(path, record)| (path.as_path(), *record)),
    )
}

fn schema_policy_for_recording(
    override_value: Option<bool>,
    recording: Option<(&Path, bool)>,
) -> FsResult<UnitTestSchemaPolicy> {
    let Some((path, is_recording)) = recording else {
        return Ok(UnitTestSchemaPolicy {
            use_compiled_incremental: override_value.is_some(),
            preserve_recorded_probe_sql: false,
            use_sql_fixtures: true,
        });
    };
    let marker = path.join(UNIT_TEST_SCHEMA_PROBE_MARKER);
    let sql_fixture_marker = path.join(SQL_FIXTURE_SCHEMA_MARKER);
    if is_recording {
        stdfs::create_dir_all(path)?;
        stdfs::write(marker, b"1\n")?;
        stdfs::write(sql_fixture_marker, b"1\n")?;
        Ok(UnitTestSchemaPolicy {
            use_compiled_incremental: override_value.is_some(),
            preserve_recorded_probe_sql: false,
            use_sql_fixtures: true,
        })
    } else {
        let current = marker.is_file();
        Ok(UnitTestSchemaPolicy {
            // v1 enabled compiled inference only for false overrides. A mixed
            // recording can carry its marker while true still used DESCRIBE.
            use_compiled_incremental: override_value.is_some()
                && (current
                    || (override_value == Some(false)
                        && path.join(COMPILED_INCREMENTAL_SCHEMA_MARKER).is_file())),
            preserve_recorded_probe_sql: !current,
            use_sql_fixtures: sql_fixture_marker.is_file(),
        })
    }
}

/// Small utility for merging objects: a key resolves in the first object that
/// defines it.
#[derive(Debug, Clone)]
struct ObjectOverlay(pub Vec<Value>);

impl Object for ObjectOverlay {
    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        self.0
            .iter()
            // `get_item` returns `Ok(UNDEFINED)` for a missing key, so skip
            // undefined values or the first object answers every key.
            .filter_map(|o| o.get_item(key).ok())
            .find(|v| !v.is_undefined())
    }

    // Package namespaces (`DbtNamespace`) resolve their macros here rather than
    // in `get_value`, because the lookup needs the render state.
    fn get_property(
        self: &Arc<Self>,
        state: &State<'_, '_>,
        name: &str,
        listeners: &[Rc<dyn RenderingEventListener>],
    ) -> Result<Value, minijinja::Error> {
        Ok(self
            .0
            .iter()
            .filter_map(|o| o.as_object()?.get_property(state, name, listeners).ok())
            .find(|v| !v.is_undefined())
            .unwrap_or(Value::UNDEFINED))
    }
}

/// Orchestrate the 3-phase unit test render pipeline.
///
/// ```text
/// Phase 1 — Discover (blocking): discover_given_relations → (given_relations, to_fetch)
/// Phase 2 — Fetch    (async):    fetch_missing_schemas(to_fetch) → fetched schemas
/// Phase 3 — Render   (blocking): render_unit_test(given_relations) → SqlInstruction
/// ```
///
/// Errors from any phase are funneled through `handle_render_result` so a
/// `run_results.json` entry is recorded when the failure happens before render.
pub(crate) async fn run_unit_test_render(
    node: Arc<dyn InternalDbtNodeAttributes>,
    mut ctx: TaskRunnerCtx,
    result_sender: Option<std::sync::mpsc::SyncSender<TaskResult>>,
    task_hooks: Arc<dyn RenderTaskHooks>,
) -> FsResult<NodeStatus> {
    use dbt_tasks_core::task::run_blocking_task_operation;

    // Phase 1 — Discover
    let ut = node.clone();
    let mut discover_ctx = ctx.clone();
    let discover_outcome =
        run_blocking_task_operation(move || discover_given_relations(&ut, &mut discover_ctx))
            .await
            .and_then(|inner| inner);
    let mut given_relations = match discover_outcome {
        Ok(r) => r,
        Err(e) => {
            return handle_render_result(
                Err(e),
                node.unique_id(),
                &node.materialized(),
                &mut ctx,
                &result_sender,
            );
        }
    };

    // Phase 2 — Fetch
    if !given_relations.relations_to_fetch.is_empty() {
        let fetch_outcome = fetch_missing_schemas(
            &given_relations.relations_to_fetch,
            node.as_ref(),
            &mut ctx,
            Arc::clone(&task_hooks),
        )
        .await;
        match fetch_outcome {
            Ok(fetched_relation_schemas) => {
                given_relations
                    .fetched_relation_schemas
                    .extend(fetched_relation_schemas);
            }
            Err(e) => {
                return handle_render_result(
                    Err(e),
                    node.unique_id(),
                    &node.materialized(),
                    &mut ctx,
                    &result_sender,
                );
            }
        }
    }

    // Phase 3 — Render (uses fetched schemas + discovered relations)
    run_blocking_task_operation(move || {
        let mut ctx = ctx;
        let res = render_unit_test(&node, &mut ctx, given_relations, task_hooks);
        // The schema probe runs statements on this thread, and the run phase may be scheduled on
        // another one. End its transaction here, not when the run phase finishes.
        let res = match ctx.adapter_for(node.as_ref()) {
            Ok(adapter) => {
                crate::materialize::end_node_transaction(&adapter, node.unique_id(), &[], res)
            }
            Err(_) => res,
        };
        handle_render_result(
            res,
            node.unique_id(),
            &node.materialized(),
            &mut ctx,
            &result_sender,
        )
    })
    .await?
}

/// Get a relation schema, preferring the exact adapter fetch from this unit test.
fn get_schema_for_unit_test_relation(
    ctx: &TaskRunnerCtx,
    relation: Arc<dyn BaseRelation>,
    schema_target: UnitTestSchemaTarget,
    adapter_type: AdapterType,
    fetched_relation_schemas: &FetchedRelationSchemas,
) -> FsResult<SchemaRef> {
    let canonical_fqn = relation.get_canonical_fqn()?;
    if let Some(schema) = fetched_relation_schema(
        fetched_relation_schemas,
        adapter_type,
        schema_target,
        &canonical_fqn,
    ) {
        return Ok(schema);
    }

    try_get_schema_from_cache(ctx, relation.as_ref(), schema_target)?.ok_or_else(|| {
        fs_err!(
            ErrorCode::Generic,
            "Schema for {} '{}' was not fetched during pre-render step",
            schema_target.subject(),
            relation.render_self_as_str()
        )
    })
}

/// Try to get schema from cache. Returns `Ok(Some(schema))` if found,
/// `Ok(None)` if a warehouse fetch is allowed, or `Err` if fetch is not allowed.
fn try_get_schema_from_cache(
    ctx: &TaskRunnerCtx,
    relation: &dyn BaseRelation,
    schema_target: UnitTestSchemaTarget,
) -> FsResult<Option<SchemaRef>> {
    let canonical_fqn = relation.get_canonical_fqn()?;
    if let Some(entry) = ctx.schema_cache.get_schema(&canonical_fqn) {
        return Ok(Some(entry.inner().clone()));
    }

    // For upstreams (models, seeds, snapshots, sources), try to get schema from the schema cache by unique_id
    let resolver_state = ctx.resolver_state();
    let mut node_static_analysis_off = false;
    // Iterate over all nodes
    for (node_unique_id, node) in resolver_state.nodes.iter() {
        // If a node is a model, seed, snapshot, or source (testable nodes)
        if node_unique_id.starts_with("model.")
            || node_unique_id.starts_with("seed.")
            || node_unique_id.starts_with("snapshot.")
            || node_unique_id.starts_with("source.")
        {
            let node_relation = create_relation_from_node(node.node_adapter(), node, None)?;
            let node_canonical_fqn = node_relation.get_canonical_fqn().ok();

            // If we have a hit
            if node_canonical_fqn.as_ref() == Some(&canonical_fqn) {
                node_static_analysis_off =
                    is_static_analysis_off_or_baseline(**node.static_analysis());
                break;
            }
        }
    }

    if ctx.inner.execute.is_default() && !node_static_analysis_off {
        return Err(fs_err!(
            ErrorCode::Generic,
            "Failed to get cached schema for {} '{}'",
            schema_target.subject(),
            relation.render_self_as_str()
        ));
    }

    // Schema not in cache, needs async fetch
    Ok(None)
}

/// Resolve a missing relation schema through the render hook or warehouse fallback.
async fn hydrate_unit_test_relation_schema(
    ctx: &TaskRunnerCtx,
    relation: Arc<dyn BaseRelation>,
    unit_test_unique_id: &str,
    fetched: &mut HashSet<String>,
    schema_target: UnitTestSchemaTarget,
    task_hooks: Arc<dyn RenderTaskHooks>,
    adapter: &Adapter,
) -> FsResult<SchemaRef> {
    let canonical_fqn = relation.get_canonical_fqn()?;
    let semantic_fqn = relation.semantic_fqn();
    let err_subject = || {
        format!(
            "{} '{}'",
            schema_target.subject(),
            relation.render_self_as_str()
        )
    };

    task_hooks
        .will_fetch_schema_for_unit_test_relation(
            ctx,
            unit_test_unique_id,
            fetched,
            &relation,
            adapter.engine().type_ops(),
        )
        .await?;

    // `fetched` tracks fqns whose schemas are already populated in `schema_cache`
    // during this call. On repeat, short-circuit to the cache.
    if fetched.contains(&semantic_fqn) {
        return ctx
            .schema_cache
            .get_schema_async(&canonical_fqn)
            .await
            .map(|entry| entry.inner().clone())
            .ok_or_else(|| {
                fs_err!(
                    ErrorCode::Generic,
                    "Failed to retrieve schema from cache for {}",
                    err_subject()
                )
            });
    }

    // Metadata-adapter path: non-sidecar modes and the sidecar `Ok(None)`
    // fall-through both land here and query the warehouse catalog directly.
    let Some(metadata_adapter) = adapter.metadata_adapter() else {
        return Err(fs_err!(
            ErrorCode::UnsupportedFeature,
            "Adapter '{}' does not support metadata operations required to resolve {}",
            adapter.adapter_type(),
            schema_target.subject()
        ));
    };

    let relations = vec![relation.clone()];
    let schemas = metadata_adapter
        .list_relations_sdf_schemas(
            adapter.engine().as_ref(),
            Some(unit_test_unique_id.to_string()),
            Some(ExecutionPhase::Analyze),
            &relations,
            None,
            adapter.cancellation_token(),
        )
        .await
        .map_err(|e| {
            into_fs_error(e).with_context(format!(
                "Failed to execute metadata adapter call to fetch schema for {}",
                err_subject()
            ))
        })?;

    let schema_res = schemas.get(&semantic_fqn).ok_or_else(|| {
        fs_err!(
            ErrorCode::RemoteError,
            "No schema found for {}",
            err_subject()
        )
    })?;
    match schema_res {
        Ok(schema) => {
            let entry = ctx.schema_cache.register_schema(
                &canonical_fqn,
                schema.original().map(Arc::clone),
                Arc::clone(schema.inner()),
                true,
            )?;
            fetched.insert(semantic_fqn);
            Ok(entry.inner().clone())
        }
        Err(err) => Err(into_fs_error(Cancellable::Error(err.clone()))
            .with_context(format!(
                "Remote database error while fetching schema for {}",
                err_subject()
            ))
            .into()),
    }
}

async fn fetch_schema_for_unit_test_relation(
    ctx: &TaskRunnerCtx,
    adapter: &Adapter,
    relation: Arc<dyn BaseRelation>,
    unit_test_unique_id: &str,
    fetched: &mut HashSet<String>,
    schema_target: UnitTestSchemaTarget,
    cache_policy: FixtureSchemaCachePolicy,
    task_hooks: Arc<dyn RenderTaskHooks>,
) -> FsResult<SchemaRef> {
    let canonical_fqn = relation.get_canonical_fqn()?;
    let semantic_fqn = relation.semantic_fqn();
    if requires_adapter_scoped_relation_schema(ctx, adapter, schema_target) {
        return serialize_fixture_schema_fetch(
            ctx,
            adapter.adapter_type(),
            &canonical_fqn,
            |schema_cache| {
                let mut fetch_ctx = ctx.clone();
                if let Some(schema_cache) = schema_cache {
                    fetch_ctx.schema_cache = schema_cache;
                }
                async move {
                    let mut fetched = HashSet::new();
                    hydrate_unit_test_relation_schema(
                        &fetch_ctx,
                        relation,
                        unit_test_unique_id,
                        &mut fetched,
                        schema_target,
                        task_hooks,
                        adapter,
                    )
                    .await
                }
            },
        )
        .await;
    }

    let coordinate_fetch = matches!(schema_target, UnitTestSchemaTarget::GivenUpstream)
        && adapter.as_replay().is_none()
        && !adapter.engine().is_mock()
        && !is_replay_active(ctx);
    if !coordinate_fetch {
        return hydrate_unit_test_relation_schema(
            ctx,
            relation,
            unit_test_unique_id,
            fetched,
            schema_target,
            task_hooks,
            adapter,
        )
        .await;
    }

    let fetched_for_fetch = &mut *fetched;
    let schema = ctx
        .inner
        .unit_test_schema
        .get_or_try_fetch_fixture_schema(
            canonical_fqn,
            ctx.schema_cache.as_ref(),
            cache_policy,
            || async move {
                hydrate_unit_test_relation_schema(
                    ctx,
                    relation,
                    unit_test_unique_id,
                    fetched_for_fetch,
                    schema_target,
                    task_hooks,
                    adapter,
                )
                .await
            },
        )
        .await?;
    fetched.insert(semantic_fqn);
    Ok(schema)
}

/// Prefer the original SQL type unless it is a bare NUMBER. `ColumnBuilder` stores
/// its precision and scale separately; [`Column::data_type`] restores them.
fn column_sql_type(column: &Column) -> Cow<'_, str> {
    match column.original_sql_str() {
        Some(sql_type) if !sql_type.eq_ignore_ascii_case("NUMBER") => Cow::Borrowed(sql_type),
        _ => Cow::Owned(column.data_type()),
    }
}

fn columns_to_schema(
    type_ops: &dyn TypeOps,
    columns: &[Arc<Column>],
    unique_id: &str,
) -> FsResult<SchemaRef> {
    let mut fields = Vec::with_capacity(columns.len());

    for column in columns {
        let sql_type_str = column_sql_type(column.as_ref());

        let field = make_arrow_field(
            type_ops,
            column.name().to_string(),
            sql_type_str.as_ref(),
            None,
            None,
        )
        .map_err(|e| {
            fs_err!(
                ErrorCode::Generic,
                "Failed to parse column type '{}' for unit test {}: {}",
                sql_type_str,
                unique_id,
                e
            )
        })?;
        fields.push(field);
    }

    Ok(Arc::new(Schema::new(fields)))
}

fn build_unit_test_schema_probe(
    adapter_type: AdapterType,
    type_ops: &dyn TypeOps,
    compiled_model_sql: &str,
    rewrite_targets: &[(String, String)],
    preserve_recorded_sql: bool,
) -> UnitTestSchemaProbe {
    let schema_sql = replace_subquery_refs_with_cte_names(
        adapter_type,
        type_ops,
        compiled_model_sql.to_string(),
        rewrite_targets,
    );
    let ctes = rewrite_targets
        .iter()
        .filter_map(|(id, query)| {
            let cte_name = create_cte_name_from_fqn(adapter_type, type_ops, id);
            schema_sql.contains(&cte_name).then(|| {
                if preserve_recorded_sql {
                    format!("{cte_name} as ({query})")
                } else {
                    format_unit_test_subquery(adapter_type, &cte_name, query, false)
                }
            })
        })
        .collect::<Vec<_>>()
        .join(",");
    // `query_sql` never reaches the warehouse, which receives `ctes` and
    // `schema_sql`. It is the local probe and the cache-key shape, so it nests
    // the model even when the recorded text is preserved: the historical
    // `WITH {ctes} {schema_sql}` repeats WITH for a model that starts with one
    // (dbt-labs/fs#18477).
    let query_sql = if ctes.is_empty() {
        schema_sql.clone()
    } else {
        let body =
            DefaultStmtSplitter.strip_trailing_statement_terminator(&schema_sql, adapter_type);
        // A nested query keeps the model's WITH clause in its own scope.
        // Newlines keep trailing comments from consuming generated delimiters.
        format!("WITH {ctes} SELECT * FROM (\n{body}\n) AS __dbt_schema_probe")
    };
    UnitTestSchemaProbe {
        schema_sql,
        ctes,
        query_sql,
    }
}

struct UnitTestExpectedColumnsCall {
    sql: String,
    select_sql_header: Option<String>,
}

/// Merge unit-test fixture `ctes` with `schema_sql` into a single T-SQL `WITH` query for Fabric
/// without producing nested `WITH` clauses or relying on `fabric__get_empty_subquery_sql`'s
/// ignored `select_sql_header` parameter.
fn build_fabric_empty_subquery_sql(schema_sql: &str, ctes: &str) -> String {
    let body =
        DefaultStmtSplitter.strip_trailing_statement_terminator(schema_sql, AdapterType::Fabric);
    if let Some(tokens) = tokenize_with_byte_spans(AdapterType::Fabric, body) {
        let mut non_ws = tokens
            .iter()
            .filter(|t| !matches!(t.token, Token::Whitespace(_)));
        if let Some(first) = non_ws.next()
            && let Token::Word(w) = &first.token
            && w.quote_style.is_none()
            && w.value.eq_ignore_ascii_case("WITH")
        {
            let with_end = first.end;
            let mut paren_depth: usize = 0;
            let mut select_start = None;
            for tok in non_ws {
                match &tok.token {
                    Token::LParen => paren_depth += 1,
                    Token::RParen => paren_depth = paren_depth.saturating_sub(1),
                    Token::Word(sw)
                        if paren_depth == 0
                            && sw.quote_style.is_none()
                            && sw.value.eq_ignore_ascii_case("SELECT") =>
                    {
                        select_start = Some(tok.start);
                        break;
                    }
                    _ => {}
                }
            }
            if let Some(sel_idx) = select_start {
                let model_ctes = body[with_end..sel_idx].trim();
                let final_select = &body[sel_idx..];
                if !model_ctes.is_empty() {
                    return format!(
                        "with {ctes},\n{model_ctes}\n, __dbt_sbq_tmp as (\n{final_select}\n)\nselect * from __dbt_sbq_tmp\nwhere 0 = 1"
                    );
                }
            }
        }
    }
    format!("with {ctes}, __dbt_sbq_tmp as (\n{body}\n)\nselect * from __dbt_sbq_tmp\nwhere 0 = 1")
}

fn build_expected_columns_call(
    adapter_type: AdapterType,
    schema_sql: String,
    rendered_ctes: Option<String>,
    preserve_recorded_probe_sql: bool,
) -> UnitTestExpectedColumnsCall {
    let Some(ctes) = rendered_ctes.filter(|c| !c.is_empty()) else {
        return UnitTestExpectedColumnsCall {
            sql: schema_sql,
            select_sql_header: None,
        };
    };
    if adapter_type == AdapterType::MotherDuck && !preserve_recorded_probe_sql {
        // `motherduck__get_empty_subquery_sql` executes `select_sql_header` as a standalone
        // session preamble via `adapter.execute(...)`, so inline fixture CTEs in `sql`.
        let body =
            DefaultStmtSplitter.strip_trailing_statement_terminator(&schema_sql, adapter_type);
        return UnitTestExpectedColumnsCall {
            sql: format!("WITH {ctes} SELECT * FROM (\n{body}\n) AS __dbt_schema_probe"),
            select_sql_header: None,
        };
    }
    if adapter_type == AdapterType::Fabric && !preserve_recorded_probe_sql {
        // `fabric__get_empty_subquery_sql` ignores `select_sql_header` and T-SQL forbids
        // nested `WITH` inside `with __dbt_sbq_tmp as (...)`.
        return UnitTestExpectedColumnsCall {
            sql: build_fabric_empty_subquery_sql(&schema_sql, &ctes),
            select_sql_header: None,
        };
    }
    UnitTestExpectedColumnsCall {
        sql: schema_sql,
        select_sql_header: Some(format!("WITH {ctes} ")),
    }
}

fn infer_unit_test_expected_schema(
    ctx: &TaskRunnerCtx,
    unit_test: &DbtUnitTest,
    compiled_model_sql: &str,
    subqueries: &[(String, String)],
    fixture_shape_subqueries: &[(String, String)],
    options: ExpectedSchemaInferenceOptions,
    task_hooks: &dyn RenderTaskHooks,
) -> FsResult<SchemaRef> {
    let adapter = ctx.adapter_for(unit_test)?;

    let (mut run_context, _result_store) = build_run_node_context(
        unit_test,
        &unit_test.deprecated_config,
        unit_test.node_adapter(),
        None,
        &Value::from_dyn_object(Arc::clone(&ctx.inner.base_context)),
        &ctx.inner.arg.io,
        TelemetryExecutionPhase::Render,
        None,
        ctx.runtime_config().dependencies.keys().cloned().collect(),
    );
    // Not `run_base_context`: it would also add `thread_id` to this render.
    ctx.adapter_globals()
        .insert_for_node(&mut run_context, ctx.adapter_type_for(unit_test))?;

    // Ensure schema inference macro evaluation is node-scoped for replay and any other
    // context-dependent adapter behavior.
    //
    // Without TARGET_UNIQUE_ID, replay sees an empty node_id ("node ") and disables test-temp
    // alpha conversion, causing mismatches like `__dbt_tmp` vs `__dbt_tmp<digits>`.
    run_context.insert(
        minijinja::constants::TARGET_UNIQUE_ID.to_string(),
        MinijinjaValue::from(unit_test.__common_attr__.unique_id.clone()),
    );
    run_context.insert(
        minijinja::constants::TARGET_PACKAGE_NAME.to_string(),
        MinijinjaValue::from(unit_test.__common_attr__.package_name.clone()),
    );

    if let Some(overrides) = &unit_test.__unit_test_attr__.overrides {
        apply_unit_test_overrides(&mut run_context, overrides, ctx)?;
    }

    // Compile and run a one-off macro without registering it in the shared environment.
    let unique_id = &unit_test.__common_attr__.unique_id;

    // Schema-probe SQL: when the fallback runs outside of default mode,
    // rewrite every mocked subquery into a CTE because we have no warehouse to
    // query. When it runs against the real warehouse, rewrite ephemerals and
    // SQL givens, which type themselves as in dbt-core. Dict and CSV givens
    // stay real relation refs so the warehouse provides their schemas (e.g.
    // for type-checking expect-row literals).
    let rewrite_as_cte = |id: &str| {
        id.starts_with(DBT_CTE_PREFIX)
            || options.mock_self_relation.as_deref() == Some(id)
            || options.sql_fixture_relations.iter().any(|r| r == id)
    };
    let fallback_rewrite_targets: Vec<(String, String)> = if options.use_query_schema_fallback {
        subqueries.to_vec()
    } else {
        subqueries
            .iter()
            .filter(|(id, _)| rewrite_as_cte(id))
            .cloned()
            .collect()
    };
    let type_ops = adapter.engine().type_ops();
    let fallback_probe = build_unit_test_schema_probe(
        unit_test.node_adapter(),
        type_ops.as_ref(),
        compiled_model_sql,
        &fallback_rewrite_targets,
        options.preserve_recorded_probe_sql,
    );
    let local_probe_sql = if options.try_structural_inference {
        // Generated dict/CSV fixtures contain Jinja raw blocks. Render those
        // before SQL analysis, keeping SQL fixtures and compiled model SQL intact.
        let rendered_subqueries = subqueries
            .iter()
            .zip(&unit_test.__unit_test_attr__.given)
            .map(|((id, sql), given)| {
                let sql = if given.format == schemas::common::Formats::Sql {
                    sql.clone()
                } else {
                    ctx.env.render_str(sql, &run_context, &[])?
                };
                Ok((id.clone(), sql))
            })
            .collect::<FsResult<Vec<_>>>()?;
        Some(
            build_unit_test_schema_probe(
                unit_test.node_adapter(),
                type_ops.as_ref(),
                compiled_model_sql,
                &rendered_subqueries,
                false,
            )
            .query_sql,
        )
    } else {
        None
    };

    let cache_key = if options.cache_result {
        let fallback_shape_rewrite_targets: Vec<(String, String)> =
            if options.use_query_schema_fallback {
                fixture_shape_subqueries.to_vec()
            } else {
                fixture_shape_subqueries
                    .iter()
                    .filter(|(id, _)| rewrite_as_cte(id))
                    .cloned()
                    .collect()
            };
        let fallback_probe_shape_sql = build_unit_test_schema_probe(
            unit_test.node_adapter(),
            type_ops.as_ref(),
            compiled_model_sql,
            &fallback_shape_rewrite_targets,
            options.preserve_recorded_probe_sql,
        )
        .query_sql;
        let distinct_local_probe_shape_sql =
            (options.try_structural_inference && !options.use_query_schema_fallback).then(|| {
                build_unit_test_schema_probe(
                    unit_test.node_adapter(),
                    type_ops.as_ref(),
                    compiled_model_sql,
                    fixture_shape_subqueries,
                    options.preserve_recorded_probe_sql,
                )
                .query_sql
            });
        let local_probe_shape_sql = distinct_local_probe_shape_sql
            .as_deref()
            .unwrap_or(&fallback_probe_shape_sql);
        let overrides =
            serde_json::to_string(&unit_test.__unit_test_attr__.overrides).map_err(|error| {
                fs_err!(
                    ErrorCode::SerializationError,
                    "Failed to serialize overrides for unit test '{}': {error}",
                    unique_id
                )
            })?;
        Some(UnitTestExpectedSchemaKey::new(
            UnitTestExpectedSchemaKeyInput {
                adapter_type: unit_test.node_adapter(),
                model_unique_id: unit_test
                    .tested_node_unique_id
                    .as_deref()
                    .unwrap_or(unique_id.as_str()),
                local_probe_shape_sql,
                fallback_probe_shape_sql: &fallback_probe_shape_sql,
                fallback_with_query_schema: options.use_query_schema_fallback,
                serialized_overrides: &overrides,
            },
        ))
    } else {
        None
    };

    let UnitTestSchemaProbe {
        schema_sql, ctes, ..
    } = fallback_probe;
    let inlines_ctes_into_sql = !ctes.is_empty()
        && !options.preserve_recorded_probe_sql
        && matches!(
            unit_test.node_adapter(),
            AdapterType::MotherDuck | AdapterType::Fabric
        );
    let materialization = if unit_test.node_adapter() == AdapterType::DuckDB
        || unit_test.node_adapter() == AdapterType::ClickHouse
        || unit_test.node_adapter() == AdapterType::MotherDuck
        || options.use_query_schema_fallback
    {
        r#"
  {% macro get_expected_columns(sql, select_sql_header) -%}
      {%- if select_sql_header is not none -%}
          {%- set select_sql_header = render(select_sql_header) -%}
      {%- endif -%}
      {%- set columns_in_relation = get_column_schema_from_query(sql, select_sql_header) -%}
      {{ return(columns_in_relation) }}
  {%- endmacro %}"#
    } else if unit_test.node_adapter() == AdapterType::Fabric && inlines_ctes_into_sql {
        r#"
{% macro get_expected_columns(sql, select_sql_header) -%}
    {%- set target_relation = this.incorporate(type='table') -%}
    {%- set temp_relation = make_temp_relation(target_relation) -%}
    {% do run_query(get_create_table_as_sql(True, temp_relation, sql)) %}
    {%- set columns_in_relation = adapter.get_columns_in_relation(temp_relation) -%}
    {% do adapter.drop_relation(temp_relation) %}
    {# DIVERGENCE: commit the drop before the render phase ends; end_node_transaction rolls back an open transaction (https://github.com/dbt-labs/dbt/issues/16499) #}
    {% do adapter.commit() %}
    {{ return(columns_in_relation) }}
{%- endmacro %}"#
    } else {
        r#"
{% macro get_expected_columns(sql, select_sql_header) -%}
    {%- if select_sql_header is not none -%}
        {%- set select_sql_header = render(select_sql_header) -%}
    {%- endif -%}
    {%- set target_relation = this.incorporate(type='table') -%}
    {%- set temp_relation = make_temp_relation(target_relation) -%}
    {% do run_query(get_create_table_as_sql(True, temp_relation, get_empty_subquery_sql(sql, select_sql_header))) %}
    {%- set columns_in_relation = adapter.get_columns_in_relation(temp_relation) -%}
    {% do adapter.drop_relation(temp_relation) %}
    {# DIVERGENCE: commit the drop before the render phase ends; end_node_transaction rolls back an open transaction (https://github.com/dbt-labs/dbt/issues/16499) #}
    {% do adapter.commit() %}
    {{ return(columns_in_relation) }}
{%- endmacro %}"#
    };

    let infer_schema = || {
        if let Some(local_probe_sql) = local_probe_sql.as_deref()
            && let Some(schema) =
                task_hooks.try_infer_unit_test_schema(ctx, unit_test, local_probe_sql)?
        {
            return Ok(schema);
        }

        // Render raw Jinja blocks on fixture CTEs before inlining them into `sql`, without
        // re-rendering `schema_sql` (which was already compiled once).
        let prepared_ctes = if ctes.is_empty() {
            None
        } else if inlines_ctes_into_sql {
            Some(ctx.env.render_str(&ctes, &run_context, &[]).map_err(|e| {
                fs_err!(
                    ErrorCode::JinjaError,
                    "Internal error while rendering fixture CTEs for unit test {}: {}",
                    unique_id,
                    e
                )
            })?)
        } else {
            Some(ctes)
        };
        let expected_call = build_expected_columns_call(
            unit_test.node_adapter(),
            schema_sql,
            prepared_ctes,
            options.preserve_recorded_probe_sql,
        );

        let template = ctx.env.template_from_str(materialization).map_err(|e| {
            fs_err!(
                ErrorCode::JinjaError,
                "Internal error while compiling macro to infer schema for unit test {}: {}",
                unique_id,
                e
            )
        })?;
        let state = template.eval_to_state(run_context, &[]).map_err(|e| {
            fs_err!(
                ErrorCode::JinjaError,
                "Internal error while preparing macro context to infer schema for unit test {}: {}",
                unique_id,
                e
            )
        })?;
        let func = state.lookup("get_expected_columns", &[]).ok_or_else(|| {
            fs_err!(
                ErrorCode::Unexpected,
                "Internal error: macro lookup failed while inferring schema for unit test {}",
                unique_id
            )
        })?;

        let mut args = vec![Value::from(expected_call.sql)];
        match expected_call.select_sql_header {
            None => args.push(Value::from(())),
            Some(header) => args.push(Value::from(header)),
        }

        let columns_as_value = func.call(&state, &args, &[]).map_err(|e| {
            fs_err!(
                ErrorCode::JinjaError,
                "Internal error while evaluating macro to infer schema for unit test {}: {}",
                unique_id,
                e
            )
        })?;

        let columns = Column::vec_from_jinja_value(unit_test.node_adapter(), &columns_as_value)
            .map_err(|e| {
                fs_err!(
                    ErrorCode::Generic,
                    "Internal error while extracting columns from inferred schema for unit test {}: {}",
                    unit_test.__common_attr__.unique_id,
                    e
                )
            })?;

        columns_to_schema(
            adapter.engine().type_ops().as_ref(),
            &columns,
            &unit_test.__common_attr__.unique_id,
        )
    };

    if let Some(key) = cache_key {
        ctx.inner
            .unit_test_schema
            .get_or_try_infer_expected_schema(key, infer_schema)
    } else {
        infer_schema()
    }
}

#[allow(clippy::too_many_arguments)]
fn infer_schema_from_compiled_sql(
    ctx: &TaskRunnerCtx,
    unit_test: &DbtUnitTest,
    raw_model_sql: &str,
    compile_context: &OverlayMap,
    original_file_path: &Path,
    subqueries: &[(String, String)],
    fixture_shape_subqueries: &[(String, String)],
    options: ExpectedSchemaInferenceOptions,
    task_hooks: &dyn RenderTaskHooks,
) -> FsResult<SchemaRef> {
    let compiled_model_sql = render_sql(
        raw_model_sql,
        &ctx.env,
        compile_context,
        ctx.rendering_listener_factory.as_ref(),
        original_file_path,
    )?;

    infer_unit_test_expected_schema(
        ctx,
        unit_test,
        &compiled_model_sql,
        subqueries,
        fixture_shape_subqueries,
        options,
        task_hooks,
    )
}

/// `run_started_at` is a plain datetime global, not a macro invoked with
/// `()` (dbt-core lets it be frozen via `overrides.macros` anyway). Stubbing
/// it out as a callable like other macro overrides breaks
/// `.strftime()`/`.astimezone()`, so eval its value as Jinja and bind the
/// resulting `Value` directly.
fn bind_run_started_at_override(
    macro_value: &YmlValue,
    compile_context: &OverlayMap,
    env: &JinjaEnv,
) -> Value {
    macro_value
        .as_str()
        .and_then(single_expression_body)
        .and_then(|expr| {
            env.compile_expression(expr)
                .ok()?
                .eval(compile_context.clone(), &[])
                .ok()
        })
        .unwrap_or_else(|| MinijinjaValue::from_serialize(macro_value.clone()))
}

fn bind_override_macros(
    macros: &BTreeMap<String, YmlValue>,
    compile_context: &mut OverlayMap,
    env: &JinjaEnv,
) {
    // `run_started_at` is a plain datetime global, not a macro invoked with
    // `()`, so it binds a real value rather than a callable stub (see
    // `bind_run_started_at_override`). Handle it first and out of band.
    for (macro_name, macro_value) in macros.iter() {
        if macro_name == "run_started_at" {
            let value = bind_run_started_at_override(macro_value, compile_context, env);
            compile_context.insert(macro_name.clone(), value);
        }
    }

    // dbt-core treats the unprefixed `macro` and the namespaced `dbt.macro`
    // spellings as the *same* macro (dbt-labs/dbt-core#9626): an override of
    // either form must apply to both `{{ macro() }}` and `{{ dbt.macro() }}`, and
    // when both forms are given the unprefixed (global) value wins. Other package
    // namespaces (e.g. `dbt_utils.macro`) only receive their own override.
    //
    // So apply namespaced overrides first, then unprefixed ones (which mirror into
    // the `dbt.` namespace). The unprefixed pass runs last so its stub is bound
    // outermost and therefore wins when both spellings are overridden.

    // Pass 1: namespaced `pkg.macro` overrides.
    for (macro_name, macro_value) in macros.iter() {
        let Some((pkg, attr)) = macro_name.split_once('.') else {
            // Bare names are handled in pass 2.
            continue;
        };
        let fn_stub = macro_fn_stub(macro_value);
        wrap_namespace_stub(compile_context, pkg, attr, fn_stub.clone());
        if pkg == "dbt" {
            // A `dbt.macro` override also overrides the unprefixed `macro()`.
            compile_context.insert(attr.to_string(), fn_stub);
        }
    }

    // Pass 2: unprefixed `macro` overrides, applied last so they win over any
    // `dbt.macro` override of the same macro.
    for (macro_name, macro_value) in macros.iter() {
        if macro_name == "run_started_at" || macro_name.contains('.') {
            continue;
        }
        let fn_stub = macro_fn_stub(macro_value);
        compile_context.insert(macro_name.clone(), fn_stub.clone());
        // An unprefixed override also overrides `dbt.macro()`.
        wrap_namespace_stub(compile_context, "dbt", macro_name, fn_stub);
    }
}

/// Build the callable stub that unit-test `overrides.macros` entries bind in
/// place of the real macro: it ignores any arguments and returns the literal
/// override value.
fn macro_fn_stub(macro_value: &YmlValue) -> Value {
    let return_value = MinijinjaValue::from_serialize(macro_value.clone());
    MinijinjaValue::from_function(move |_args: &[MinijinjaValue]| Ok(return_value.clone()))
}

/// Bind `fn_stub` as the `pkg.attr` macro override, merging it over the existing
/// `pkg` namespace (if any) via [`ObjectOverlay`] so the rest of the namespace
/// stays callable.
fn wrap_namespace_stub(compile_context: &mut OverlayMap, pkg: &str, attr: &str, fn_stub: Value) {
    let object_stub = Value::from(BTreeMap::from([(attr, fn_stub)]));
    compile_context.update(pkg, |og| match og {
        // Check `object_stub` first
        Some(og) => Value::from_object(ObjectOverlay(vec![object_stub, og])),
        None => object_stub,
    });
}

/// Apply overrides to the compile context for unit tests
pub fn apply_unit_test_overrides(
    compile_context: &mut OverlayMap,
    overrides: &UnitTestOverrides,
    ctx: &TaskRunnerCtx,
) -> FsResult<()> {
    // Override for Macros
    if let Some(macros) = overrides.macros.as_ref() {
        bind_override_macros(macros, compile_context, &ctx.env);
    }

    // Override for Environment Variables
    if let Some(env_vars) = &overrides.env_vars {
        // The overrides are [serde_json::YmlValue]s, but the overrides_fn uses
        // [MinijinjaValue::from_serialize] to convert them into [minijinja::YmlValue]s.
        let env_var_func_func = {
            let the_overrides = env_vars.clone();
            let overrides_fn =
                move |var: &str| the_overrides.get(var).map(MinijinjaValue::from_serialize);
            move |state: &State, args: &[MinijinjaValue]| {
                env_var(
                    true, // placeholder_on_secret_access
                    Some(&overrides_fn),
                    state,
                    args,
                )
            }
        };
        compile_context.insert(
            "env_var".to_string(),
            MinijinjaValue::from_func_func("env_var", env_var_func_func),
        );
    }

    // Override for Variables
    if let Some(vars) = &overrides.vars {
        // Layer overrides over the CLI vars so project vars stay visible, like Core's UnitTestVar.
        let configured = ctx
            .env
            .get_global("var")
            .and_then(|var| var.downcast_object::<ConfiguredVar>())
            .ok_or_else(|| {
                fs_err!(
                    ErrorCode::InvalidConfig,
                    "unit test environment `var` global is not a ConfiguredVar"
                )
            })?;
        compile_context.insert(
            "var".to_string(),
            MinijinjaValue::from_object(configured.with_cli_overrides(vars)),
        );
    }
    Ok(())
}

fn create_cte_name_from_fqn(
    adapter_type: AdapterType,
    type_ops: &dyn TypeOps,
    fqn: &str,
) -> String {
    let cte_name = fqn.replace(quote_char(adapter_type), "").replace(".", "_");
    type_ops.format_ident(&cte_name)
}

fn replace_subquery_refs_with_cte_names(
    adapter_type: AdapterType,
    type_ops: &dyn TypeOps,
    mut sql: String,
    subqueries: &[(String, String)],
) -> String {
    let quote = quote_char(adapter_type);
    let mut aliases = HashMap::new();
    for (fqn, _) in subqueries
        .iter()
        .sorted_by_key(|(fqn, _)| std::cmp::Reverse(fqn.len()))
    {
        let formatted_cte_name = create_cte_name_from_fqn(adapter_type, type_ops, fqn);
        let rewritten = replace_whole_relation_name(adapter_type, &sql, fqn, &formatted_cte_name);
        if rewritten == sql {
            continue;
        }
        sql = rewritten;
        let alias = last_fqn_part(fqn, quote);
        let bare = alias.trim_matches(quote);
        let cte = formatted_cte_name.trim_matches(quote);
        if alias != fqn && !bare.is_empty() && !cte.eq_ignore_ascii_case(bare) {
            aliases.insert(cte.to_ascii_lowercase(), alias);
        }
    }
    preserve_fixture_aliases(adapter_type, sql, aliases)
}

/// `DatabricksDialect` in `sqlparser` leaves backslash string escapes disabled by
/// default, but Databricks SQL (and `SqlLiteralFormatter::format_unit_test_str`)
/// escapes quotes with `\'` and backslashes with `\\`.
#[derive(Debug)]
struct DatabricksTokenizerDialect;

impl Dialect for DatabricksTokenizerDialect {
    fn is_delimited_identifier_start(&self, ch: char) -> bool {
        DatabricksDialect.is_delimited_identifier_start(ch)
    }

    fn is_identifier_start(&self, ch: char) -> bool {
        DatabricksDialect.is_identifier_start(ch)
    }

    fn is_identifier_part(&self, ch: char) -> bool {
        DatabricksDialect.is_identifier_part(ch)
    }

    fn supports_nested_comments(&self) -> bool {
        DatabricksDialect.supports_nested_comments()
    }

    fn supports_string_literal_backslash_escape(&self) -> bool {
        true
    }
}

static DATABRICKS_TOKENIZER_DIALECT: DatabricksTokenizerDialect = DatabricksTokenizerDialect;

/// `DuckDbDialect` in `sqlparser` leaves PostgreSQL-style `E'...'` escape strings
/// and nested `/* ... */` block comments disabled by default, though DuckDB accepts both.
#[derive(Debug)]
struct DuckDbTokenizerDialect;

impl Dialect for DuckDbTokenizerDialect {
    fn is_delimited_identifier_start(&self, ch: char) -> bool {
        sqlparser::dialect::DuckDbDialect.is_delimited_identifier_start(ch)
    }

    fn is_identifier_start(&self, ch: char) -> bool {
        sqlparser::dialect::DuckDbDialect.is_identifier_start(ch)
    }

    fn is_identifier_part(&self, ch: char) -> bool {
        sqlparser::dialect::DuckDbDialect.is_identifier_part(ch)
    }

    fn supports_nested_comments(&self) -> bool {
        true
    }

    fn supports_string_escape_constant(&self) -> bool {
        true
    }
}

static DUCKDB_TOKENIZER_DIALECT: DuckDbTokenizerDialect = DuckDbTokenizerDialect;

fn tokenizer_dialect_for(adapter_type: AdapterType) -> &'static dyn Dialect {
    match adapter_type {
        AdapterType::Databricks | AdapterType::Spark => &DATABRICKS_TOKENIZER_DIALECT,
        AdapterType::DuckDB | AdapterType::LakeCompute | AdapterType::MotherDuck => {
            &DUCKDB_TOKENIZER_DIALECT
        }
        _ => sqlparser_dialect_for(adapter_type),
    }
}

fn is_string_or_comment_token(token: &Token) -> bool {
    matches!(
        token,
        Token::SingleQuotedString(_)
            | Token::DoubleQuotedString(_)
            | Token::TripleSingleQuotedString(_)
            | Token::TripleDoubleQuotedString(_)
            | Token::DollarQuotedString(_)
            | Token::SingleQuotedByteStringLiteral(_)
            | Token::DoubleQuotedByteStringLiteral(_)
            | Token::TripleSingleQuotedByteStringLiteral(_)
            | Token::TripleDoubleQuotedByteStringLiteral(_)
            | Token::SingleQuotedRawStringLiteral(_)
            | Token::DoubleQuotedRawStringLiteral(_)
            | Token::TripleSingleQuotedRawStringLiteral(_)
            | Token::TripleDoubleQuotedRawStringLiteral(_)
            | Token::NationalStringLiteral(_)
            | Token::QuoteDelimitedStringLiteral(_)
            | Token::NationalQuoteDelimitedStringLiteral(_)
            | Token::EscapedStringLiteral(_)
            | Token::UnicodeStringLiteral(_)
            | Token::HexStringLiteral(_)
            | Token::Whitespace(
                Whitespace::SingleLineComment { .. } | Whitespace::MultiLineComment(_)
            )
    )
}

struct TokenByteSpan {
    location: Location,
    token: Token,
    start: usize,
    end: usize,
}

/// Tokenizes `sql` using the adapter's dialect and converts each token span to byte offsets.
/// Returns `None` if tokenization fails (e.g. intentionally malformed SQL).
fn tokenize_with_byte_spans(adapter_type: AdapterType, sql: &str) -> Option<Vec<TokenByteSpan>> {
    let tokens = Tokenizer::new(tokenizer_dialect_for(adapter_type), sql)
        .with_unescape(false)
        .tokenize_with_location()
        .ok()?;
    // Token spans are ordered. Walk the source once, even for long generated lines.
    let mut chars = sql.chars();
    let mut cursor = Location::new(1, 1);
    let mut offset = 0;
    let mut byte_offset = |location: Location| {
        while cursor < location {
            let ch = chars.next()?;
            offset += ch.len_utf8();
            if ch == '\n' {
                cursor.line += 1;
                cursor.column = 1;
            } else {
                cursor.column += 1;
            }
        }
        (cursor == location).then_some(offset)
    };
    let mut out = Vec::with_capacity(tokens.len());
    for tok in tokens {
        let start = byte_offset(tok.span.start)?;
        let end = byte_offset(tok.span.end)?;
        if start < end {
            out.push(TokenByteSpan {
                location: tok.span.start,
                token: tok.token,
                start,
                end,
            });
        }
    }
    Some(out)
}

/// Partitions token byte spans into `(excluded, quoted_idents)`, where `excluded` holds
/// string literals and SQL comments and `quoted_idents` holds delimited identifier tokens.
fn excluded_and_quoted_ident_spans(
    tokens: &[TokenByteSpan],
) -> (Vec<(usize, usize)>, Vec<(usize, usize)>) {
    let mut excluded = Vec::new();
    let mut quoted_idents = Vec::new();
    for tok in tokens {
        if is_string_or_comment_token(&tok.token) {
            excluded.push((tok.start, tok.end));
        } else if let Token::Word(w) = &tok.token
            && w.quote_style.is_some()
        {
            quoted_idents.push((tok.start, tok.end));
        }
    }
    (excluded, quoted_idents)
}

/// Returns `true` if `[start, end)` cuts through any delimited identifier token (overlapping it
/// without completely containing it).
fn overlaps_partial_quoted_ident(
    quoted_idents: &[(usize, usize)],
    start: usize,
    end: usize,
) -> bool {
    let first = quoted_idents.partition_point(|&(_, q_end)| q_end <= start);
    for &(q_start, q_end) in &quoted_idents[first..] {
        if q_start >= end {
            break;
        }
        if q_start < start || q_end > end {
            return true;
        }
    }
    false
}

/// Finds byte spans `[start, end)` of whole-relation occurrences of `fqn` outside
/// `excluded` string/comment spans and without cutting through any delimited identifier.
fn whole_relation_match_spans(
    sql: &str,
    fqn: &str,
    excluded: &[(usize, usize)],
    quoted_idents: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    if fqn.is_empty() {
        return Vec::new();
    }
    let is_ident_char = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let starts_ident = fqn.chars().next().is_some_and(is_ident_char);
    let ends_ident = fqn.chars().next_back().is_some_and(is_ident_char);
    let mut matches = Vec::new();
    let mut seg_start = 0;
    for &(excl_start, excl_end) in excluded
        .iter()
        .chain(std::iter::once(&(sql.len(), sql.len())))
    {
        let seg_end = excl_start.max(seg_start);
        let mut pos = seg_start;
        while let Some(rel) = sql[pos..seg_end].find(fqn) {
            let start = pos + rel;
            let end = start + fqn.len();
            let before = sql[..start].chars().next_back();
            let after = sql[end..].chars().next();
            let blocked = before == Some('.')
                || overlaps_partial_quoted_ident(quoted_idents, start, end)
                || (starts_ident && before.is_some_and(is_ident_char))
                || (ends_ident && after.is_some_and(is_ident_char));
            if !blocked {
                matches.push((start, end));
                pos = end;
            } else {
                pos = start + sql[start..].chars().next().map_or(1, char::len_utf8);
            }
        }
        seg_start = excl_end.max(seg_start);
    }
    matches
}

/// Replaces occurrences of `fqn` that are a whole relation name outside SQL string
/// literals and comments. Longest-first ordering only protects names in the rewrite
/// list; the schema probe rewrites a subset of the givens, so an occurrence must also
/// not continue a longer identifier (`DB.S.ORDERS` in `DB.S.ORDERS_DAILY`, `DB.S.T` in
/// `OTHERDB.S.T`, `"DB"."S"."T"` in `"DB"."S"."T""DAILY"`) or qualify one (`X.DB.S.T`).
/// A trailing `.` stays allowed so `DB.S.T.col` still resolves to the CTE.
fn replace_whole_relation_name(
    adapter_type: AdapterType,
    sql: &str,
    fqn: &str,
    replacement: &str,
) -> String {
    if fqn.is_empty() {
        return sql.to_string();
    }
    let is_ident_char = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let repl_starts_ident = replacement.chars().next().is_some_and(is_ident_char);
    let repl_ends_ident = replacement.chars().next_back().is_some_and(is_ident_char);
    let (excluded, quoted_idents) = tokenize_with_byte_spans(adapter_type, sql)
        .map(|tokens| excluded_and_quoted_ident_spans(&tokens))
        .unwrap_or_default();
    let matches = whole_relation_match_spans(sql, fqn, &excluded, &quoted_idents);
    if matches.is_empty() {
        return sql.to_string();
    }
    let mut out = String::with_capacity(sql.len());
    let mut copied_to = 0;
    for (start, end) in matches {
        let before = sql[..start].chars().next_back();
        let after = sql[end..].chars().next();
        out.push_str(&sql[copied_to..start]);
        if repl_starts_ident && before.is_some_and(is_ident_char) {
            out.push(' ');
        }
        out.push_str(replacement);
        if repl_ends_ident && after.is_some_and(is_ident_char) {
            out.push(' ');
        }
        copied_to = end;
    }
    out.push_str(&sql[copied_to..]);
    out
}

/// The last part of `fqn` as written, quotes included: `` `p`.`d`.`t` `` gives `` `t` ``.
fn last_fqn_part(fqn: &str, quote: char) -> &str {
    let mut quoted = false;
    let mut start = 0;
    for (i, c) in fqn.char_indices() {
        if c == quote {
            quoted = !quoted;
        } else if c == '.' && !quoted {
            start = i + 1;
        }
    }
    &fqn[start..]
}

/// An explicit alias, an unrelated table or an ambiguous name hides any outer
/// binding with the same name. Each SELECT in a set operation has its own scope.
type FixtureScope = HashMap<String, Option<usize>>;

struct FixtureBinding<'a> {
    table: Location,
    cte: String,
    alias: &'a str,
    short_refs: Vec<Location>,
    full_refs: Vec<Location>,
    keep_cte: bool,
}

struct FixtureAliases<'a> {
    aliases: HashMap<String, &'a str>,
    quote: char,
    bare_refs: HashSet<Location>,
    row_projections: HashSet<Location>,
    scopes: Vec<BTreeMap<Location, FixtureScope>>,
    bindings: Vec<FixtureBinding<'a>>,
}

impl FixtureAliases<'_> {
    fn add_table(&mut self, scope: &mut FixtureScope, table: &TableFactor) {
        let alias = match table {
            TableFactor::Table { alias, .. }
            | TableFactor::Derived { alias, .. }
            | TableFactor::TableFunction { alias, .. }
            | TableFactor::Function { alias, .. }
            | TableFactor::UNNEST { alias, .. }
            | TableFactor::JsonTable { alias, .. }
            | TableFactor::OpenJsonTable { alias, .. }
            | TableFactor::NestedJoin { alias, .. }
            | TableFactor::Pivot { alias, .. }
            | TableFactor::Unpivot { alias, .. }
            | TableFactor::MatchRecognize { alias, .. }
            | TableFactor::XmlTable { alias, .. }
            | TableFactor::SemanticView { alias, .. }
            | TableFactor::Values { alias, .. } => alias,
        };
        if let Some(alias) = alias {
            scope.insert(alias.name.value.to_ascii_lowercase(), None);
            return;
        }
        if let TableFactor::NestedJoin {
            table_with_joins: from,
            ..
        } = table
        {
            self.add_table(scope, &from.relation);
            for join in &from.joins {
                self.add_table(scope, &join.relation);
            }
            return;
        }
        let TableFactor::Table {
            name,
            args: None,
            version: None,
            sample: None,
            ..
        } = table
        else {
            return;
        };
        let Some(id) = name.0.last().and_then(|part| part.as_ident()) else {
            return;
        };
        let key = id.value.to_ascii_lowercase();
        let Some(&alias) = self.aliases.get(&key).filter(|_| name.0.len() == 1) else {
            scope.insert(key, None);
            return;
        };
        for name in [key, alias.trim_matches(self.quote).to_ascii_lowercase()] {
            scope
                .entry(name)
                .and_modify(|slot| *slot = None)
                .or_insert(Some(self.bindings.len()));
        }
        self.bindings.push(FixtureBinding {
            table: id.span.start,
            cte: id.to_string(),
            alias,
            short_refs: Vec::new(),
            full_refs: Vec::new(),
            keep_cte: false,
        });
    }

    fn reference(&mut self, id: &Ident) {
        let key = id.value.to_ascii_lowercase();
        let pos = id.span.start;
        let resolve = |name: &str| {
            self.scopes
                .iter()
                .rev()
                .filter_map(|branches| branches.range(..=pos).next_back().map(|(_, scope)| scope))
                .find_map(|scope| scope.get(name))
                .copied()
                .flatten()
        };
        let Some(index) = resolve(&key) else {
            return;
        };
        let binding = &mut self.bindings[index];
        let short = binding.alias.trim_matches(self.quote).to_ascii_lowercase();
        if key == short {
            binding.short_refs.push(pos);
        } else {
            binding.full_refs.push(pos);
            // A correlated full reference must still name its outer table when
            // an inner table also goes by the short name.
            // A full row must also stay qualified. A column can have the
            // same name as the table and take precedence over its alias.
            binding.keep_cte |= resolve(&short) != Some(index) || self.bare_refs.contains(&pos);
        }
    }
}

impl dbt_sqlparser_compat::Visitor for FixtureAliases<'_> {
    fn pre_visit_query(&mut self, query: &Query) -> dbt_sqlparser_compat::Flow {
        let mut branches = BTreeMap::new();
        let mut wildcards = Vec::new();
        let mut pending = vec![query.body.as_ref()];
        while let Some(body) = pending.pop() {
            match body {
                SetExpr::SetOperation { left, right, .. } => {
                    pending.extend([left.as_ref(), right.as_ref()])
                }
                SetExpr::Select(select) => {
                    let mut scope = FixtureScope::new();
                    for from in &select.from {
                        self.add_table(&mut scope, &from.relation);
                        for join in &from.joins {
                            self.add_table(&mut scope, &join.relation);
                        }
                    }
                    branches.insert(select.select_token.0.span.start, scope);
                    for item in &select.projection {
                        if let SelectItem::UnnamedExpr(Expr::Identifier(id)) = item {
                            self.row_projections.insert(id.span.start);
                        }
                        if let SelectItem::QualifiedWildcard(
                            SelectItemQualifiedWildcardKind::ObjectName(name),
                            _,
                        ) = item
                            && let Some(id) = name.0.first().and_then(|part| part.as_ident())
                        {
                            wildcards.push(id);
                        }
                    }
                }
                _ => {
                    // A parenthesized query gets its own visit. It must not
                    // inherit names from the preceding UNION branch.
                    use sqlparser::ast::Spanned;
                    branches.insert(body.span().start, FixtureScope::new());
                }
            }
        }
        self.scopes.push(branches);
        for id in wildcards {
            self.reference(id);
        }
        std::ops::ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> dbt_sqlparser_compat::Flow {
        self.scopes.pop();
        std::ops::ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> dbt_sqlparser_compat::Flow {
        let first = match expr {
            Expr::Identifier(id) => {
                self.bare_refs.insert(id.span.start);
                Some(id)
            }
            Expr::Function(function) => {
                use sqlparser::ast::{FunctionArg, FunctionArgExpr, FunctionArguments};
                if let FunctionArguments::List(args) = &function.args {
                    for arg in &args.args {
                        let (FunctionArg::Named { arg, .. }
                        | FunctionArg::ExprNamed { arg, .. }
                        | FunctionArg::Unnamed(arg)) = arg;
                        if let FunctionArgExpr::QualifiedWildcard(name) = arg
                            && let Some(id) = name.0.first().and_then(|part| part.as_ident())
                        {
                            self.reference(id);
                        }
                    }
                }
                None
            }
            Expr::CompoundIdentifier(ids) => ids.first(),
            Expr::QualifiedWildcard(name, _) => name.0.first().and_then(|part| part.as_ident()),
            _ => None,
        };
        if let Some(id) = first {
            self.reference(id);
        }
        std::ops::ControlFlow::Continue(())
    }
}

/// Parse after normalizing all qualified CTE definitions. Apply only identifier
/// edits to the source so comments, literals and dialect-specific spelling survive.
fn preserve_fixture_aliases(
    adapter_type: AdapterType,
    sql: String,
    aliases: HashMap<String, &str>,
) -> String {
    if aliases.is_empty() {
        return sql;
    }
    let Ok(mut tokens) =
        Tokenizer::new(tokenizer_dialect_for(adapter_type), &sql).tokenize_with_location()
    else {
        return sql;
    };
    // sqlparser expects Snowflake's MATCH_CONDITION for ASOF. DuckDB uses
    // ordinary JOIN constraints, so ignore only the modifier during analysis.
    if matches!(
        adapter_type,
        AdapterType::DuckDB | AdapterType::MotherDuck | AdapterType::LakeCompute
    ) {
        use sqlparser::keywords::Keyword;
        let mut next = Keyword::NoKeyword;
        for token in tokens.iter_mut().rev() {
            match &token.token {
                Token::Whitespace(_) => continue,
                Token::Word(word)
                    if word.keyword == Keyword::ASOF
                        && matches!(next, Keyword::JOIN | Keyword::LEFT | Keyword::INNER) =>
                {
                    token.token = Token::Whitespace(Whitespace::Space);
                }
                Token::Word(word) => next = word.keyword,
                _ => next = Keyword::NoKeyword,
            }
        }
    }
    let Ok(statements) = sqlparser::parser::Parser::new(sqlparser_dialect_for(adapter_type))
        .with_tokens_with_locations(tokens)
        .parse_statements()
    else {
        return sql;
    };
    let mut visitor = FixtureAliases {
        aliases,
        quote: quote_char(adapter_type),
        bare_refs: HashSet::new(),
        row_projections: HashSet::new(),
        scopes: Vec::new(),
        bindings: Vec::new(),
    };
    let _ = dbt_sqlparser_compat::visit(statements.as_slice(), &mut visitor);
    let mut edits = HashMap::new();
    for binding in &visitor.bindings {
        let cte = &binding.cte;
        let alias = binding.alias;
        if binding.keep_cte {
            for &pos in &binding.full_refs {
                if visitor.row_projections.contains(&pos) {
                    edits.insert(pos, format!("{cte} AS {alias}"));
                }
            }
            for &pos in &binding.short_refs {
                let mut replacement = cte.clone();
                if visitor.bare_refs.contains(&pos) {
                    // The warehouse decides whether the bare name is a column
                    // or the entire row. Expose the original name for this row
                    // without hiding the CTE from the correlated subquery.
                    replacement = format!("(SELECT {alias} FROM (SELECT {cte}.*) AS {alias})");
                    if visitor.row_projections.contains(&pos) {
                        replacement.push_str(&format!(" AS {alias}"));
                    }
                }
                edits.insert(pos, replacement);
            }
        } else if !binding.short_refs.is_empty() {
            edits.insert(binding.table, format!("{cte} AS {alias}"));
            for &pos in &binding.full_refs {
                edits.insert(pos, alias.to_string());
            }
        }
    }
    if edits.is_empty() {
        return sql;
    }
    let Some(tokens) = tokenize_with_byte_spans(adapter_type, &sql) else {
        return sql;
    };
    let mut out = String::with_capacity(sql.len());
    let mut copied = 0;
    for token in tokens {
        let Some(replacement) = edits.get(&token.location) else {
            continue;
        };
        out.push_str(&sql[copied..token.start]);
        out.push_str(replacement);
        copied = token.end;
    }
    out.push_str(&sql[copied..]);
    out
}

/// Per-given: (rendered FQN string, relation Arc).
type GivenRelations = Vec<(String, Arc<dyn BaseRelation>)>;
struct RelationToFetch {
    relation: Arc<dyn BaseRelation>,
    schema_target: UnitTestSchemaTarget,
    cache_policy: FixtureSchemaCachePolicy,
}

/// Relations needing async schema fetch (cache misses or persisted entries).
type RelationsToFetch = Vec<RelationToFetch>;

#[derive(Default)]
struct DiscoveredGivenRelations {
    given_relations: GivenRelations,
    relations_to_fetch: RelationsToFetch,
    fetched_relation_schemas: FetchedRelationSchemas,
    given_relation_ids: Vec<String>,
}

/// A `RenderingEventListener` that collects unique IDs from resolved
/// source and ref calls
#[derive(Debug, Default)]
struct UnitTestGivenCapture {
    pub uids: RefCell<Vec<String>>,
}

impl UnitTestGivenCapture {
    fn new() -> Rc<UnitTestGivenCapture> {
        Rc::new(UnitTestGivenCapture::default())
    }
}

impl RenderingEventListener for UnitTestGivenCapture {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn name(&self) -> &str {
        "UnitTestGivenCapture"
    }
    fn on_macro_start(&self, _file_path: Option<&Path>, _line: &u32, _col: &u32, _offset: &u32) {}
    fn on_macro_stop(&self, _file_path: Option<&Path>, _line: &u32, _col: &u32, _offset: &u32) {}
    fn on_malicious_return(&self, _location: &CodeLocation) {}
    fn on_function_start(&self) {}
    fn on_function_end(&self) {}

    /// Collect all unique IDs encountered for given source/ref eval
    fn on_ref_or_source_resolved(&self, unique_id: &str) {
        self.uids.borrow_mut().push(unique_id.to_string());
    }
}

fn row_column_names_or_default<'a>(
    rows: &[BTreeMap<String, YmlValue>],
    column_names: Vec<&'a str>,
    expect_schema: &'a SchemaRef,
) -> Vec<&'a str> {
    if rows.is_empty() {
        column_names
    } else {
        // Compare the union of asserted columns. `create_values` fills omitted
        // cells with NULL; columns omitted from every row remain uncompared.
        let names = rows
            .iter()
            .flat_map(|row| row.keys())
            .map(|k| k.to_ascii_lowercase())
            .collect::<HashSet<_>>();
        expect_schema
            .fields
            .iter()
            .filter_map(|f| {
                if names.contains(&f.name().to_ascii_lowercase()) {
                    Some(f.name().as_str())
                } else {
                    None
                }
            })
            .collect()
    }
}

fn extract_expect_values<'a>(
    ctx: &TaskRunnerCtx,
    unit_test: &DbtUnitTest,
    type_ops: &dyn TypeOps,
    expect_schema: &'a SchemaRef,
) -> FsResult<(String, Vec<&'a str>)> {
    let column_names = Vec::from_iter(
        expect_schema
            .fields()
            .into_iter()
            .map(|field| field.name().as_str()),
    );

    let expect_rows = &unit_test.__unit_test_attr__.expect.rows;
    let expect_fixture = &unit_test.__unit_test_attr__.expect.fixture;
    let expect_format = &unit_test.__unit_test_attr__.expect.format;

    match (expect_format, expect_fixture, expect_rows) {
        // dict
        (schemas::common::Formats::Dict, _, Some(Rows::List(rows))) => Ok((
            create_values(
                expect_schema,
                rows,
                unit_test.node_adapter(),
                type_ops,
                None,
                &unit_test.__unit_test_attr__.model,
                false,
            )?,
            row_column_names_or_default(rows, column_names, expect_schema),
        )),
        (schemas::common::Formats::Dict, _, _) => Err(fs_err!(
            ErrorCode::NotYetSupportedOption,
            "Unit test {} is invalid. Format `dict` only supports inline YAML rows.",
            unit_test.__common_attr__.name
        )),
        // csv (inline string)
        (schemas::common::Formats::Csv, _, Some(Rows::String(csv_str))) => {
            let rows = parse_csv_rows(csv_str.as_bytes()).map_err(|e| {
                fs_err!(
                    ErrorCode::InvalidConfig,
                    "Failed to parse expected value in unit test '{}' (model '{}'). {}",
                    unit_test.__common_attr__.name,
                    unit_test.__unit_test_attr__.model,
                    e
                )
            })?;
            Ok((
                create_values(
                    expect_schema,
                    &rows,
                    unit_test.node_adapter(),
                    type_ops,
                    None,
                    &unit_test.__unit_test_attr__.model,
                    false,
                )?,
                row_column_names_or_default(&rows, column_names, expect_schema),
            ))
        }
        (schemas::common::Formats::Csv, _, Some(Rows::List(_))) => Err(fs_err!(
            ErrorCode::InvalidConfig,
            "Unit test {} is invalid. Format `csv` only supports inline string rows or fixture files",
            unit_test.__common_attr__.name
        )),
        (schemas::common::Formats::Sql, _, Some(Rows::List(_))) => Err(fs_err!(
            ErrorCode::NotYetSupportedOption,
            "Unit test {} is invalid. Format `sql` only supports inline string rows or fixture files",
            unit_test.__common_attr__.name
        )),
        // sql: the parser already read a resolved `fixture:` into `rows`, so
        // `rows` is the normalized value and is matched first. The `fixture`
        // arm below is a fallback for a node that reached here without that
        // eager read; it is not where fixture-vs-rows precedence is decided.
        // That rule lives once, in `resolve_unit_tests` (dbt-labs/fs#15487).
        (schemas::common::Formats::Sql, _, Some(Rows::String(sql))) => {
            Ok((sql.to_string(), column_names))
        }
        (schemas::common::Formats::Sql, Some(fixture), _) => {
            let filename = ctx.inner.arg.io.in_dir.join(fixture.clone());
            Ok((stdfs::read_to_string(filename)?, column_names))
        }
        // all other raw fixture values
        (_, Some(fixture), _) => {
            let rows = get_fixture_rows(fixture, &unit_test.__unit_test_attr__.expect.format, ctx)?;
            Ok((
                create_values(
                    expect_schema,
                    &rows,
                    unit_test.node_adapter(),
                    type_ops,
                    None,
                    &unit_test.__unit_test_attr__.model,
                    false,
                )?,
                row_column_names_or_default(&rows, column_names, expect_schema),
            ))
        }
        (_, _, _) => Err(fs_err!(
            ErrorCode::InvalidConfig,
            "The unit test {} has no fixture",
            unit_test.__common_attr__.name
        )),
    }
}

/// Step 0 (blocking): Eval Jinja for each `given` input to discover relations.
/// Returns the resolved relations and any that need async schema fetching.
fn discover_given_relations(
    node: &Arc<dyn InternalDbtNodeAttributes>,
    ctx: &mut TaskRunnerCtx,
) -> FsResult<DiscoveredGivenRelations> {
    let ut = node
        .as_any()
        .downcast_ref::<DbtUnitTest>()
        .expect("run_unit_test_render called on non-DbtUnitTest");
    let base_context = ctx.run_base_context(ut)?;

    let (compile_context, _config_map) = ctx.build_compile_node_context(
        node.clone(),
        &base_context,
        DependencyValidationConfig::new_unvalidated(),
    )?;

    let mut given_relations = Vec::new();
    let mut relations_to_fetch = Vec::new();
    let mut fetched_relation_schemas = HashMap::new();
    let mut listeners = ctx.rendering_listener_factory.create_listeners(
        &ut.__common_attr__.path,
        &dbt_frontend_common::error::CodeLocation::start_of_file(),
    );

    let given_capture = UnitTestGivenCapture::new();
    listeners.push(Rc::clone(&given_capture) as Rc<dyn RenderingEventListener>);

    // ClickHouse runs with static analysis off and the persisted schema cache
    // has no TTL, so a cached schema goes stale when an upstream model is
    // rebuilt with different column types between invocations.
    let adapter = ctx.adapter_for(ut)?;
    let force_refetch = ut.node_adapter() == AdapterType::ClickHouse;
    let refresh_persisted_given_schemas = !is_replay_active(ctx) && !adapter.engine().is_mock();
    let adapter_scoped_schema =
        requires_adapter_scoped_relation_schema(ctx, &adapter, UnitTestSchemaTarget::GivenUpstream);

    for given in &ut.__unit_test_attr__.given {
        let captured_uid_count = given_capture.uids.borrow().len();
        let given_relation = {
            ctx.env
                .compile_expression(&given.input)?
                .eval(compile_context.clone(), &listeners)?
        };
        let given_relation = given_relation
            .as_object()
            .expect("Failed to convert relation to object")
            .downcast_ref::<RelationObject>()
            .expect("Failed to downcast relation to object");

        let fqn_string = given_relation.render_self_as_str();
        let relation = given_relation.inner();

        // SQL-format givens use raw SQL directly — no schema needed.
        // Only check/fetch schemas for Dict and Csv formats.
        if given.format != schemas::common::Formats::Sql {
            let canonical_fqn = relation.get_canonical_fqn()?;
            let (captured_relations, captured_deferred_relations) = {
                let captured_unique_ids = given_capture.uids.borrow();
                let mut captured_relations = Vec::new();
                let mut captured_deferred_relations = Vec::new();
                for unique_id in &captured_unique_ids[captured_uid_count..] {
                    if let Some(relation_fqn) = ctx
                        .try_get_relation_from_node(unique_id)
                        .and_then(|relation| relation.get_canonical_fqn().ok())
                    {
                        captured_relations.push((unique_id.clone(), relation_fqn));
                    }
                    if let Some(relation_fqn) = check_defer_relation(unique_id, ctx)
                        .and_then(|relation| relation.get_canonical_fqn().ok())
                    {
                        captured_deferred_relations.push((unique_id.clone(), relation_fqn));
                    }
                }
                (captured_relations, captured_deferred_relations)
            };
            let captured_relation_unique_id = matching_captured_relation_unique_id(
                captured_relations
                    .iter()
                    .map(|(unique_id, relation_fqn)| (unique_id.as_str(), relation_fqn)),
                &canonical_fqn,
            );
            let captured_deferred_relation_unique_id = matching_captured_relation_unique_id(
                captured_deferred_relations
                    .iter()
                    .map(|(unique_id, relation_fqn)| (unique_id.as_str(), relation_fqn)),
                &canonical_fqn,
            );
            let tested_node_fqn = if given.input.as_str() == "this" {
                ut.tested_node_unique_id
                    .as_deref()
                    .and_then(|unique_id| ctx.try_get_relation_from_node(unique_id))
                    .map(|relation| relation.get_canonical_fqn())
                    .transpose()?
            } else {
                None
            };
            let tested_node = ut
                .tested_node_unique_id
                .as_deref()
                .zip(tested_node_fqn.as_ref());
            let relation_unique_id = fixture_relation_unique_id(
                given.input.as_str(),
                captured_relation_unique_id,
                tested_node,
                &canonical_fqn,
            );
            let deferred_relation_unique_id = if given.input.as_str() == "this" {
                ut.tested_node_unique_id.clone()
            } else {
                captured_deferred_relation_unique_id
            };
            let should_refresh = force_refetch
                || (refresh_persisted_given_schemas
                    && ctx
                        .schema_cache
                        .schema_is_from_prior_invocation(&canonical_fqn));
            let is_default_adapter = adapter.adapter_type() == ctx.default_adapter_type();
            let fetch_state =
                adapter_scoped_schema.then(|| fixture_schema_fetch_state(ctx, &canonical_fqn));
            let current_adapter_schema = fetch_state.as_deref().and_then(|fetch_state| {
                cached_schema_for_adapter(
                    ctx,
                    &canonical_fqn,
                    relation_unique_id.as_deref(),
                    deferred_relation_unique_id.as_deref(),
                    adapter.adapter_type(),
                    fetch_state,
                )
            });
            if let Some(fetch_state) = fetch_state.as_deref() {
                if fetch_state.cached_default_schema.read().is_none() {
                    let current_default_schema = if is_default_adapter {
                        current_adapter_schema.clone()
                    } else {
                        cached_schema_for_adapter(
                            ctx,
                            &canonical_fqn,
                            relation_unique_id.as_deref(),
                            deferred_relation_unique_id.as_deref(),
                            ctx.default_adapter_type(),
                            fetch_state,
                        )
                    };
                    if let Some(schema) = current_default_schema {
                        let mut cached_default_schema = fetch_state.cached_default_schema.write();
                        if cached_default_schema.is_none() {
                            *cached_default_schema = Some(schema);
                        }
                    }
                }
            }
            let cached_default_schema = if is_default_adapter {
                fetch_state
                    .as_deref()
                    .and_then(|fetch_state| fetch_state.cached_default_schema.read().clone())
            } else {
                None
            };
            let adapter_schema = current_adapter_schema.or(cached_default_schema);
            let schema_exists = adapter_schema.is_some() || ctx.schema_cache.exists(&canonical_fqn);
            if let Some(cache_policy) = given_fixture_schema_fetch_policy(
                adapter_scoped_schema,
                adapter_schema.is_some(),
                should_refresh,
                schema_exists,
            ) {
                relations_to_fetch.push(RelationToFetch {
                    relation: Arc::clone(&relation),
                    schema_target: UnitTestSchemaTarget::GivenUpstream,
                    cache_policy,
                });
            } else if let Some(schema) = adapter_schema {
                fetched_relation_schemas.insert(
                    (
                        adapter.adapter_type(),
                        UnitTestSchemaTarget::GivenUpstream,
                        canonical_fqn,
                    ),
                    schema,
                );
            }
        }

        given_relations.push((fqn_string, relation));
    }

    // Incremental tests read the existing model relation's schema; fetch it if uncached.
    // An `is_incremental` override instead uses compiled SQL, either value.
    let model_unique_id = get_unique_id(
        &ut.__unit_test_attr__.model,
        &ut.__common_attr__.package_name,
        ut.__unit_test_attr__
            .version
            .as_ref()
            .map(|v| v.to_string()),
        "model",
    );
    let resolver_state = ctx.resolver_state();
    let use_compiled_schema_for_incremental =
        unit_test_schema_policy(ctx, ut)?.use_compiled_incremental;
    let tested_model = resolver_state.nodes.get_node(&model_unique_id);
    let should_fetch_expected_schema = tested_model.is_some_and(|node| {
        node.materialized() == DbtMaterialization::Incremental
            && !use_compiled_schema_for_incremental
    });
    let model_static_analysis_off = tested_model
        .is_some_and(|node| is_static_analysis_off_or_baseline(**node.static_analysis()));

    if should_fetch_expected_schema
        && let Some(expect_relation) = ctx.try_get_relation_from_node(&model_unique_id)
    {
        // Must match the relation `render_unit_test` reads for this mode.
        let schema_relation = if model_static_analysis_off {
            check_defer_relation(&model_unique_id, ctx).unwrap_or_else(|| expect_relation.clone())
        } else {
            expect_relation
        };
        let canonical_fqn = schema_relation.get_canonical_fqn()?;
        // The model ID proves deferred cache ownership, but is a fetch identity only when the
        // current and schema relations have the same FQN.
        let schema_relation_unique_id = ctx
            .try_get_relation_from_node(&model_unique_id)
            .and_then(|relation| relation.get_canonical_fqn().ok())
            .filter(|relation_fqn| relation_fqn == &canonical_fqn)
            .map(|_| model_unique_id.clone());
        let schema_target = UnitTestSchemaTarget::ExpectedModel {
            incremental_expected_path: true,
        };
        let adapter_scoped_expected_schema =
            requires_adapter_scoped_relation_schema(ctx, &adapter, schema_target);
        let expected_fetch_state =
            adapter_scoped_expected_schema.then(|| fixture_schema_fetch_state(ctx, &canonical_fqn));
        let current_adapter_schema = expected_fetch_state.as_deref().and_then(|fetch_state| {
            cached_schema_for_adapter(
                ctx,
                &canonical_fqn,
                schema_relation_unique_id.as_deref(),
                Some(model_unique_id.as_str()),
                adapter.adapter_type(),
                fetch_state,
            )
        });
        let schema_exists = if adapter_scoped_expected_schema {
            current_adapter_schema.is_some()
        } else {
            ctx.schema_cache.exists(&canonical_fqn)
        };
        if force_refetch || !schema_exists {
            relations_to_fetch.push(RelationToFetch {
                relation: schema_relation,
                schema_target,
                cache_policy: if force_refetch {
                    FixtureSchemaCachePolicy::Refresh
                } else {
                    FixtureSchemaCachePolicy::Reuse
                },
            });
        } else if let Some(schema) = current_adapter_schema {
            fetched_relation_schemas.insert(
                (adapter.adapter_type(), schema_target, canonical_fqn),
                schema,
            );
        }
    }

    listeners.clear();

    let given_relation_ids = Rc::try_unwrap(given_capture)
        .map(|c| c.uids.into_inner())
        .unwrap_or_else(|rc| rc.uids.borrow().clone());

    Ok(DiscoveredGivenRelations {
        given_relations,
        relations_to_fetch,
        fetched_relation_schemas,
        given_relation_ids,
    })
}

/// Step 1 (async): Fetch missing schemas and retain this unit test's exact results.
async fn fetch_missing_schemas(
    to_fetch: &[RelationToFetch],
    unit_test: &dyn InternalDbtNodeAttributes,
    ctx: &mut TaskRunnerCtx,
    task_hooks: Arc<dyn RenderTaskHooks>,
) -> FsResult<FetchedRelationSchemas> {
    let adapter = ctx.adapter_for(unit_test)?;
    let unit_test_unique_id = unit_test.common().unique_id.as_str();
    let mut fetched = HashSet::new();
    let mut fetched_relation_schemas = HashMap::new();
    for request in to_fetch {
        let canonical_fqn = request.relation.get_canonical_fqn()?;
        let schema = fetch_schema_for_unit_test_relation(
            ctx,
            &adapter,
            Arc::clone(&request.relation),
            unit_test_unique_id,
            &mut fetched,
            request.schema_target,
            request.cache_policy,
            task_hooks.clone(),
        )
        .await?;
        fetched_relation_schemas.insert(
            (adapter.adapter_type(), request.schema_target, canonical_fqn),
            schema,
        );
    }
    Ok(fetched_relation_schemas)
}

fn check_defer_relation(
    model_unique_id: &str,
    ctx: &TaskRunnerCtx,
) -> Option<Arc<dyn BaseRelation>> {
    ctx.defer_nodes()
        .and_then(|nodes| nodes.get_node(model_unique_id))
        .and_then(|defer_node| {
            create_relation_from_node(defer_node.node_adapter(), defer_node, None).ok()
        })
        .map(|r| Arc::from(r) as Arc<dyn BaseRelation>)
}

/// Columns of a SQL `given` fixture for `adapter.get_columns_in_relation`.
/// Inference runs only when model Jinja asks for them. An undefined result
/// keeps the ordinary metadata lookup. Fixture columns are optional: an
/// inference or column-build error also returns undefined, so it cannot fail
/// a render that the ordinary lookup can serve.
fn sql_fixture_columns(
    ctx: Arc<TaskRunnerCtx>,
    unit_test: Arc<DbtUnitTest>,
    task_hooks: Arc<dyn RenderTaskHooks>,
    type_ops: Arc<dyn TypeOps>,
    fixture_sql: String,
) -> Value {
    dbt_adapter::adapter::fixture_columns::lazy_fixture_columns(move || {
        let columns = task_hooks
            .try_infer_unit_test_fixture_schema(&ctx, &unit_test, &fixture_sql)
            .map_err(|error| error.to_string())
            .and_then(|schema| {
                let Some(schema) = schema else {
                    return Ok(None);
                };
                let builder = ColumnBuilder::new(unit_test.node_adapter());
                schema
                    .fields()
                    .iter()
                    .map(|field| builder.build(field, type_ops.as_ref()).map(Arc::from))
                    .collect::<Result<Vec<_>, _>>()
                    .map(Some)
                    .map_err(|error| error.to_string())
            });
        match columns {
            Ok(Some(columns)) => Ok(dbt_adapter::value::columns_to_value_mut(columns)),
            Ok(None) => Ok(Value::UNDEFINED),
            Err(error) => {
                emit_trace_log_message(|| {
                    format!(
                        "SQL fixture columns are unavailable for '{}': {error}",
                        unit_test.__common_attr__.unique_id
                    )
                });
                Ok(Value::UNDEFINED)
            }
        }
    })
}

fn render_unit_test(
    unit_test: &Arc<dyn InternalDbtNodeAttributes>,
    ctx: &mut TaskRunnerCtx,
    given_relations: DiscoveredGivenRelations,
    task_hooks: Arc<dyn RenderTaskHooks>,
) -> FsResult<(SqlInstruction, Arc<SccHashMap<String, MinijinjaValue>>)> {
    let node = unit_test
        .as_any()
        .downcast_ref::<DbtUnitTest>()
        .expect("run_unit_test_render called on non-DbtUnitTest");
    let DiscoveredGivenRelations {
        given_relations,
        fetched_relation_schemas,
        given_relation_ids,
        ..
    } = given_relations;
    let base_context = ctx.run_base_context(node)?;

    // Compiled path lives at target/compiled/<package>/<dir-of-yaml>/<unit_test_name>.sql.
    let absolute_path_unit_test = node.get_node_path_abs(
        NodePathKind::Compiled,
        ctx.inner.arg.io.in_dir.as_path(),
        ctx.inner.arg.io.out_dir.as_path(),
    );
    let absolute_path_macro_span = absolute_path_unit_test.with_extension("macro_spans.json");
    let relative_path_unit_test = absolute_path_unit_test
        .strip_prefix(&ctx.inner.arg.io.out_dir)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| absolute_path_unit_test.clone());

    let adapter_type = node.node_adapter();
    let adapter = ctx.adapter_for(node)?;
    let fetched_schema_adapter_type = ctx.adapter_type_for(node);
    let type_ops = adapter.engine().type_ops().as_ref();
    let replay_active = is_replay_active(ctx);
    let is_mock = adapter.engine().is_mock();
    let effective_execute = effective_unit_test_execute(node, ctx.inner.execute);
    let cache_expected_schema =
        effective_execute == schemas::profiles::Execute::Sidecar && !replay_active && !is_mock;

    let model_unique_id = get_unique_id(
        &node.__unit_test_attr__.model,
        &node.__common_attr__.package_name,
        node.__unit_test_attr__
            .version
            .as_ref()
            .map(|v| v.to_string()),
        "model",
    );

    // The tested model's SQL is rendered as part of the unit test, so any dbt
    // UDFs it calls via `{{ function('name') }}` must be allowed by dependency
    // validation. Those functions are dependencies of the *model*, not of the
    // unit test, and (unlike refs/sources) cannot be mocked, so they are never
    // present in the unit test's own `depends_on` or in `given_relation_ids`.
    // Carry them over from the tested model to avoid a spurious dbt1501 error
    // (dbt-core #15246).
    let tested_model_function_deps: Vec<String> = {
        let resolver_state = ctx.resolver_state();
        resolver_state
            .nodes
            .get_node(&model_unique_id)
            .map(|model| {
                model
                    .base()
                    .depends_on
                    .nodes
                    .iter()
                    .filter(|dep| resolver_state.nodes.functions.contains_key(*dep))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    };

    // Build compile context first so we can use it for rendering given_fqn
    let (mut compile_context, config_map) = ctx.build_compile_node_context(
        unit_test.clone(),
        &base_context,
        DependencyValidationConfig::new_for_node(node)
            .validate()
            .allow_dependencies(given_relation_ids.iter())
            .allow_dependencies(tested_model_function_deps),
    )?;

    // Apply overrides to the compile context
    if let Some(overrides) = &node.__unit_test_attr__.overrides {
        apply_unit_test_overrides(&mut compile_context, overrides, ctx)?;
    }

    let resolver_state = ctx.resolver_state();

    // Build subqueries from pre-discovered relations (Discover phase) and their
    // schemas (now cached from Fetch phase).
    let mut subqueries = Vec::new();
    let mut fixture_shape_subqueries = Vec::new();
    let mut fixture_columns = BTreeMap::new();
    let has_sql_given = node
        .__unit_test_attr__
        .given
        .iter()
        .any(|given| given.format == schemas::common::Formats::Sql);
    let fixture_owner = (cache_expected_schema && has_sql_given)
        .then(|| (Arc::new(ctx.clone()), Arc::new(node.clone())));
    let mut sql_fixture_relations = Vec::new();
    for (given_idx, ((fqn_string, relation), given)) in given_relations
        .iter()
        .zip(&node.__unit_test_attr__.given)
        .enumerate()
    {
        let (given_values, fixture_shape_values) = match given.format {
            // SQL uses the string value verbatim.
            //
            // `rows` is consulted before `fixture` on purpose. `resolve_unit_tests`
            // resolves a `fixture:` name to a path, reads its content into
            // `rows` as raw text, and applies dbt-core's fixture-always-wins
            // rule while doing so, so `rows` is already the normalized value.
            // Reading `fixture` first re-read the same file from disk on every
            // `dbt test`/`dbt build` and discarded what the parser had computed
            // (dbt-labs/fs#15487). The `fixture` branch stays as a fallback for
            // a node that reached here without the parser's eager read.
            schemas::common::Formats::Sql => {
                let sql = if let Some(Rows::String(sql)) = &given.rows {
                    sql.clone()
                } else if let Some(fixture) = &given.fixture {
                    let filename = ctx.inner.arg.io.in_dir.join(fixture.clone());
                    stdfs::read_to_string(filename)?
                } else {
                    return Err(fs_err!(
                        ErrorCode::InvalidConfig,
                        "The unit test {} with sql format has no fixture",
                        node.__common_attr__.name
                    ));
                };
                let fixture_shape = cache_expected_schema.then(|| sql.clone());
                (sql, fixture_shape)
            }
            // dict: inline YAML rows only
            schemas::common::Formats::Dict => {
                let given_schema = strip_pseudocolumns(
                    &get_schema_for_unit_test_relation(
                        ctx,
                        Arc::clone(relation),
                        UnitTestSchemaTarget::GivenUpstream,
                        fetched_schema_adapter_type,
                        &fetched_relation_schemas,
                    )?,
                    node.node_adapter(),
                );
                if let Some(Rows::List(rows)) = &given.rows {
                    create_values_and_shape_sql(
                        &given_schema,
                        rows,
                        node.node_adapter(),
                        type_ops,
                        given.input.as_str(),
                        cache_expected_schema,
                    )?
                } else {
                    return Err(fs_err!(
                        ErrorCode::InvalidConfig,
                        "Unit test {} is invalid. Format `dict` only supports inline YAML rows.",
                        node.__common_attr__.name
                    ));
                }
            }
            // csv: inline string or fixture file
            schemas::common::Formats::Csv => {
                let given_schema = strip_pseudocolumns(
                    &get_schema_for_unit_test_relation(
                        ctx,
                        Arc::clone(relation),
                        UnitTestSchemaTarget::GivenUpstream,
                        fetched_schema_adapter_type,
                        &fetched_relation_schemas,
                    )?,
                    node.node_adapter(),
                );

                if let Some(Rows::String(csv_str)) = &given.rows {
                    let rows = parse_csv_rows(csv_str.as_bytes()).map_err(|e| {
                        fs_err!(
                            ErrorCode::InvalidConfig,
                            "Failed to parse given value in unit test '{}' (given[{}], {}). {}",
                            node.__common_attr__.name,
                            given_idx + 1,
                            given.input.as_str(),
                            e
                        )
                    })?;
                    create_values_and_shape_sql(
                        &given_schema,
                        &rows,
                        node.node_adapter(),
                        type_ops,
                        given.input.as_str(),
                        cache_expected_schema,
                    )?
                } else if let Some(fixture) = &given.fixture {
                    let rows = get_fixture_rows(fixture, &given.format, ctx)?;
                    create_values_and_shape_sql(
                        &given_schema,
                        &rows,
                        node.node_adapter(),
                        type_ops,
                        given.input.as_str(),
                        cache_expected_schema,
                    )?
                } else {
                    return Err(fs_err!(
                        ErrorCode::InvalidConfig,
                        "Unit test {} is invalid. Format `csv` requires inline string rows or a fixture file.",
                        node.__common_attr__.name
                    ));
                }
            }
        };

        // Model Jinja can inspect an input before fixture CTE substitution.
        // Keep these columns in this render's context, never the shared schema
        // cache: another test may mock the same relation with different types.
        if let Some((fixture_ctx, fixture_test)) = &fixture_owner
            && given.format == schemas::common::Formats::Sql
        {
            fixture_columns.insert(
                relation.semantic_fqn(),
                sql_fixture_columns(
                    Arc::clone(fixture_ctx),
                    Arc::clone(fixture_test),
                    Arc::clone(&task_hooks),
                    Arc::clone(adapter.engine().type_ops()),
                    given_values.clone(),
                ),
            );
        }
        if given.format == schemas::common::Formats::Sql {
            sql_fixture_relations.push(fqn_string.clone());
        }
        subqueries.push((fqn_string.clone(), given_values));
        if let Some(fixture_shape_values) = fixture_shape_values {
            fixture_shape_subqueries.push((fqn_string.clone(), fixture_shape_values));
        }
    }
    if !fixture_columns.is_empty() {
        compile_context.insert(
            dbt_adapter::adapter::UNIT_TEST_FIXTURE_COLUMNS.to_string(),
            Value::from_iter(fixture_columns),
        );
    }
    // create a subquery for expect...
    // todo: updating the model with a unique id should be done already in parse?
    let expect_relation = ctx
        .try_get_relation_from_node(&model_unique_id)
        .ok_or_else(|| {
            fs_err!(
                ErrorCode::InvalidConfig,
                "Unit test '{}' references model '{}' which was not found",
                node.__common_attr__.name,
                model_unique_id
            )
        })?;
    let original_file_path = ctx
        .try_get_model_original_file_path(&model_unique_id)
        .ok_or_else(|| {
            fs_err!(
                ErrorCode::InvalidConfig,
                "Unit test '{}' references model '{}' but its file path was not found",
                node.__common_attr__.name,
                model_unique_id
            )
        })?;
    let absolute_path = ctx
        .inner
        .arg
        .io
        .map_to_workspace_path(original_file_path, NodeType::Model);

    let raw_sql = stdfs::read_to_string(&absolute_path).map_err(|e| {
        fs_err!(
            ErrorCode::IoError,
            "Failed to read file: {} for fqn: {}",
            e,
            expect_relation.render_self_as_str()
        )
    })?;

    let tested_model = resolver_state.nodes.get_node(&model_unique_id);
    let model_static_analysis_off = tested_model
        .is_some_and(|node| is_static_analysis_off_or_baseline(**node.static_analysis()));
    let model_materialization = tested_model.map(|node| node.materialized());
    let is_incremental = model_materialization == Some(DbtMaterialization::Incremental);
    let schema_policy = unit_test_schema_policy(ctx, node)?;
    let use_compiled_schema_for_incremental = schema_policy.use_compiled_incremental;

    // Ephemeral models have no registered dataset, so the temp-table fallback in
    // `infer_unit_test_expected_schema` fails with "Dataset not found".
    // Force the self-contained query-schema path instead.
    let is_tested_model_ephemeral = model_materialization == Some(DbtMaterialization::Ephemeral);

    let use_query_schema_fallback = should_use_query_schema_fallback(
        is_tested_model_ephemeral,
        effective_execute,
        replay_active,
        matches!(
            ctx.inner.arg.replay.as_ref(),
            Some(ReplayMode::MantleReplay(_))
        ),
    );
    let schema_inference_options = ExpectedSchemaInferenceOptions {
        use_query_schema_fallback,
        try_structural_inference: use_query_schema_fallback
            || effective_execute == schemas::profiles::Execute::Sidecar,
        cache_result: cache_expected_schema,
        preserve_recorded_probe_sql: schema_policy.preserve_recorded_probe_sql,
        // Use the same identity as fixture discovery and model rendering.
        // A model-config FQN can differ for versioned or deferred relations.
        mock_self_relation: (use_compiled_schema_for_incremental
            && !schema_policy.preserve_recorded_probe_sql)
            .then(|| {
                compile_context
                    .get("this")?
                    .downcast_object_ref::<RelationObject>()
                    .map(|relation| relation.render_self_as_str())
            })
            .flatten(),
        sql_fixture_relations: if schema_policy.use_sql_fixtures {
            sql_fixture_relations
        } else {
            Vec::new()
        },
    };
    let infer_compiled_schema = || {
        infer_schema_from_compiled_sql(
            ctx,
            node,
            &raw_sql,
            &compile_context,
            original_file_path,
            &subqueries,
            &fixture_shape_subqueries,
            schema_inference_options.clone(),
            task_hooks.as_ref(),
        )
    };

    // An explicit override selects the model branch used to type expect rows.
    // Historical recordings retain the schema source they recorded.
    //
    // SQL-fixture typing applies only where this falls through to
    // `infer_compiled_schema` (the compiled-SQL probe). A cached static-analysis
    // schema and the incremental describe/cache branches still type expect
    // from the model relation's schema, independent of the givens.
    let fetched_expect_schema = match (model_static_analysis_off, is_incremental) {
        (_, true) if use_compiled_schema_for_incremental => infer_compiled_schema()?,
        // (static analysis is off) + (incremental model): use prod relation from defer
        // state if available (dev table may not exist yet during build --defer)
        (true, true) => {
            let schema_relation = check_defer_relation(&model_unique_id, ctx)
                .unwrap_or_else(|| expect_relation.clone());
            get_schema_for_unit_test_relation(
                ctx,
                schema_relation,
                UnitTestSchemaTarget::ExpectedModel {
                    incremental_expected_path: true,
                },
                fetched_schema_adapter_type,
                &fetched_relation_schemas,
            )?
        }
        // (static analysis is on) + (incremental model): require cached schema.
        (false, true) => get_schema_for_unit_test_relation(
            ctx,
            expect_relation.clone(),
            UnitTestSchemaTarget::ExpectedModel {
                incremental_expected_path: true,
            },
            fetched_schema_adapter_type,
            &fetched_relation_schemas,
        )?,
        // (static analysis is off) + (not incremental): infer schema via empty relation.
        // (static analysis is on) + (not incremental): try cache, then infer schema.
        (_, false) => {
            let cached_schema = if !model_static_analysis_off {
                let expect_cfqn = expect_relation.get_canonical_fqn().ok();
                if let Some(cfqn) = expect_cfqn {
                    ctx.schema_cache
                        .get_schema(&cfqn)
                        .map(|entry| entry.inner().clone())
                } else {
                    None
                }
            } else {
                None
            };

            if let Some(schema) = cached_schema {
                schema
            } else {
                infer_compiled_schema()?
            }
        }
    };
    let expect_schema = strip_pseudocolumns(&fetched_expect_schema, adapter_type);

    let mut column_names_to_field_names: BTreeMap<String, &String> = BTreeMap::new();
    let mut column_names_to_data_types: BTreeMap<String, &DataType> = BTreeMap::new();

    for field in expect_schema.fields() {
        column_names_to_data_types.insert(field.name().to_ascii_lowercase(), field.data_type());
        column_names_to_field_names.insert(field.name().to_ascii_lowercase(), field.name());
    }

    let (expect_values, expected_column_names_to_compare) =
        extract_expect_values(ctx, node, type_ops, &expect_schema)?;

    let model_catalog = expect_relation.get_database()?;
    let model_schema = expect_relation.get_schema()?;
    let model_alias = expect_relation.get_identifier()?;

    let expect_table = format!("{model_alias}_expect");
    let fqn_expect = format_fqn(type_ops, &model_catalog, &model_schema, &expect_table);
    subqueries.push((fqn_expect.clone(), expect_values));

    // create a subquery for the model
    let actual_table = format!("{model_alias}_actual");
    let fqn_actual = format_fqn(type_ops, &model_catalog, &model_schema, &actual_table);

    // A terminal `;` would land inside `<model>_actual as ( ... )` (databricks/dbt-databricks#1729).
    // The model's source is rendered as part of the whole query, so a `;` written in the source or
    // produced by a macro only appears after rendering. Mark where the source ends, so the `;`
    // can be stripped from the rendered query.
    subqueries.push((
        fqn_actual.clone(),
        format!("{raw_sql}{TESTED_MODEL_END_MARKER}"),
    ));

    // now build the final query
    let mut query_str = String::new();
    // ... iterate over all subqueries
    let mut subqueries_vec = vec![];
    for (fqn, values) in &subqueries {
        let query = format_unit_test_subquery(adapter_type, fqn, values, true);
        subqueries_vec.push(query);
    }

    // Create ORDER BY clause for all columns except actual_or_expected
    // Filter to only include orderable columns
    let orderable_columns: Vec<String> = expected_column_names_to_compare
        .iter()
        .filter_map(|col| {
            let col_lower = col.to_ascii_lowercase();
            let data_type = column_names_to_data_types.get(&col_lower)?;
            let col_name = column_names_to_field_names.get(&col_lower)?;
            if is_orderable_type(node.node_adapter(), data_type) {
                Some(type_ops.format_ident(col_name))
            } else {
                None
            }
        })
        .collect();
    let order_by_columns = if orderable_columns.is_empty() {
        // If no columns are orderable, don't use ORDER BY
        String::new()
    } else {
        orderable_columns.join(", ")
    };

    let order_by_clause = if order_by_columns.is_empty() {
        String::new()
    } else {
        format!("ORDER BY {}", order_by_columns)
    };

    let expected_column_names_formatted = expected_column_names_to_compare
        .iter()
        .map(
            |col| match column_names_to_field_names.get(&col.to_ascii_lowercase()) {
                Some(col_name) => Ok(type_ops.format_ident(col_name)),
                None => Err(fs_err!(
                    ErrorCode::InvalidConfig,
                    "Column {} could not be found",
                    col
                )),
            },
        )
        .collect::<FsResult<Vec<String>>>()?
        .join(", ");

    // Redshift errors (SQLSTATE XX000) on a top-level UNION ALL immediately
    // followed by ORDER BY. dbt-labs/dbt-core#14549
    query_str.push_str(&format!(
        r#"-- Build actual result given inputs
WITH
            {}
        SELECT * FROM (
        (SELECT {}, 'actual' AS actual_or_expected FROM {})
        UNION ALL
        (SELECT {}, 'expected' AS actual_or_expected FROM {})
        ) unit_test_diff
        {}"#,
        subqueries_vec.join(",\n  "),
        expected_column_names_formatted,
        fqn_actual,
        expected_column_names_formatted,
        fqn_expect,
        order_by_clause
    ));

    // create a subquery for the actual value ...

    let rendered_sql = render_sql(
        &query_str,
        &ctx.env,
        &compile_context,
        ctx.rendering_listener_factory.as_ref(),
        original_file_path,
    )
    .map_err(|e| {
        fs_err!(
            ErrorCode::Generic,
            "Error rendering unit test '{}': Please pay attention to fixture files: {}",
            node.__common_attr__.name,
            e
        )
    })
    .map_err(|e| e.with_location(original_file_path.to_path_buf()))?;
    let macro_spans = ctx
        .rendering_listener_factory
        .drain_macro_spans(original_file_path);

    let rendered_sql = strip_tested_model_terminator(rendered_sql, adapter_type);

    // todo: use Jinja to render all refs, here we just replace the fqns with the actual values
    let rendered_sql =
        replace_subquery_refs_with_cte_names(adapter_type, type_ops, rendered_sql, &subqueries);

    stdfs::create_dir_all(absolute_path_unit_test.parent().unwrap())?;
    stdfs::write(&absolute_path_unit_test, &rendered_sql)?;

    // todo: the macro spans are off: render the whole query, not just the actual sql model
    let macro_spans = macro_spans_to_macro_span_vec(&macro_spans);
    stdfs::write(
        absolute_path_macro_span,
        serde_json::to_string_pretty(&macro_spans).unwrap(),
    )?;

    Ok((
        SqlInstruction {
            fqn: vec![
                node.__base_attr__.database.clone(),
                node.__base_attr__.schema.clone(),
                node.__common_attr__.name.clone(),
            ],
            sql: rendered_sql,
            original_path: relative_path_unit_test,
            spans: Box::new(MacroSpansOnly { macro_spans }),
        },
        config_map,
    ))
}

/// Follows the tested model's source in the unit-test query until the query is rendered.
const TESTED_MODEL_END_MARKER: &str = "/* dbt: end of the tested model */";

/// Drop the statement terminator that ends the tested model's rendered SQL, and the marker after
/// it. The query is unchanged if the marker is missing.
fn strip_tested_model_terminator(rendered_sql: String, adapter_type: AdapterType) -> String {
    let Some(end) = rendered_sql.rfind(TESTED_MODEL_END_MARKER) else {
        return rendered_sql;
    };
    let (head, tail) = rendered_sql.split_at(end);
    let statement = DefaultStmtSplitter.strip_trailing_statement_terminator(head, adapter_type);
    // `StmtSplitter` returns subslices of its input, so `statement` lies within `head`; it may
    // also be trimmed at its start. Keep everything up to its end and drop only what follows it.
    let statement_start = statement.as_ptr() as usize - head.as_ptr() as usize;
    debug_assert!(statement_start + statement.len() <= head.len());
    let statement_end = statement_start + statement.len();
    let prefix = &head[..statement_end];
    let rest = &tail[TESTED_MODEL_END_MARKER.len()..];
    // After Jinja rendering (for example whitespace control or a macro expansion), the model's
    // rendered SQL may end in an unterminated line comment. Close the line before `)` so the
    // closing parenthesis is not commented out.
    let newline = if !rest.starts_with('\n')
        && !rest.starts_with('\r')
        && ends_with_unterminated_line_comment(adapter_type, prefix)
    {
        "\n"
    } else {
        ""
    };
    format!("{prefix}{newline}{rest}")
}

fn ends_with_unterminated_line_comment(adapter_type: AdapterType, sql: &str) -> bool {
    Tokenizer::new(tokenizer_dialect_for(adapter_type), sql)
        .tokenize()
        .is_ok_and(|tokens| {
            matches!(
                tokens.last(),
                Some(Token::Whitespace(Whitespace::SingleLineComment { comment, .. }))
                    if !comment.ends_with('\n') && !comment.ends_with('\r')
            )
        })
}

fn starts_whitespace_stripping_jinja_tag_at(body: &str, tok: &TokenByteSpan) -> bool {
    tok.token == Token::LBrace
        && body.get(tok.start..).is_some_and(|rest| {
            rest.starts_with("{%-") || rest.starts_with("{{-") || rest.starts_with("{#-")
        })
}

/// Finds the byte offset of the closing two-byte delimiter (`%}`, `}}`, or `#}`) for a Jinja
/// tag whose opening delimiter (`{%`, `{{`, or `{#`) begins at `open_start`.
fn find_jinja_tag_close(s: &str, open_start: usize, close_delim: &[u8; 2]) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = open_start + 2;
    if close_delim == b"#}" {
        while i + 1 < bytes.len() {
            if &bytes[i..i + 2] == close_delim {
                return Some(i);
            }
            i += 1;
        }
        return None;
    }
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
        } else if b == b'\'' || b == b'"' {
            quote = Some(b);
            i += 1;
        } else if i + 1 < bytes.len() && &bytes[i..i + 2] == close_delim {
            return Some(i);
        } else {
            i += 1;
        }
    }
    None
}

/// Finds the next Jinja opener (`{%`, `{{`, or `{#`) at or after `from`, returning
/// `(byte_offset, close_delimiter)`.
fn find_next_jinja_opener(s: &str, from: usize) -> Option<(usize, &'static [u8; 2])> {
    let bytes = s.as_bytes();
    let mut i = from;
    while i + 1 < bytes.len() {
        if bytes[i] == b'{' {
            match bytes[i + 1] {
                b'%' => return Some((i, b"%}")),
                b'{' => return Some((i, b"}}")),
                b'#' => return Some((i, b"#}")),
                _ => {}
            }
        }
        i += 1;
    }
    None
}

/// Returns `true` when `tail` (starting at a whitespace-stripping Jinja opener right after a
/// line comment) contains an unstripped top-level newline that is guaranteed to terminate the
/// comment before the closing `)`.
fn jinja_tail_has_unstripped_newline(tail: &str) -> bool {
    let mut pos = 0;
    let mut depth: usize = 0;
    let mut prev_stripped_right = false;
    while pos < tail.len() {
        let next = find_next_jinja_opener(tail, pos);
        let plain_end = next.map_or(tail.len(), |(idx, _)| idx);
        let next_strips_left = next.is_some_and(|(idx, _)| tail[idx + 2..].starts_with('-'));
        if depth == 0 && pos < plain_end {
            let mut plain = &tail[pos..plain_end];
            if prev_stripped_right {
                plain = plain.trim_start();
            }
            if next_strips_left {
                plain = plain.trim_end();
            }
            if plain.contains('\n') || plain.contains('\r') {
                return true;
            }
        }
        let Some((open_idx, close_delim)) = next else {
            break;
        };
        let Some(close_idx) = find_jinja_tag_close(tail, open_idx, close_delim) else {
            return false;
        };
        let interior = &tail[open_idx + 2..close_idx];
        prev_stripped_right = interior.ends_with('-');
        if close_delim == b"%}" {
            let trimmed = interior
                .trim_start_matches(['-', '+'])
                .trim_end_matches(['-', '+'])
                .trim();
            let keyword = trimmed
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .next()
                .unwrap_or("");
            if keyword.starts_with("end") && keyword.len() > 3 {
                depth = depth.saturating_sub(1);
            } else if matches!(
                keyword,
                "if" | "for" | "block" | "filter" | "macro" | "call" | "with" | "raw"
            ) || (keyword == "set" && !trimmed.contains('='))
            {
                depth += 1;
            }
        }
        pos = close_idx + 2;
    }
    false
}

fn has_line_comment_before_jinja_strip(adapter_type: AdapterType, body: &str) -> bool {
    if let Some(tokens) = tokenize_with_byte_spans(adapter_type, body) {
        for (i, tok) in tokens.iter().enumerate() {
            if !matches!(
                tok.token,
                Token::Whitespace(Whitespace::SingleLineComment { .. })
            ) {
                continue;
            }
            let mut j = i + 1;
            while matches!(
                tokens.get(j).map(|t| &t.token),
                Some(Token::Whitespace(
                    Whitespace::Space | Whitespace::Newline | Whitespace::Tab
                ))
            ) {
                j += 1;
            }
            if let Some(next_tok) = tokens.get(j)
                && starts_whitespace_stripping_jinja_tag_at(body, next_tok)
                && !jinja_tail_has_unstripped_newline(&body[next_tok.start..])
            {
                return true;
            }
        }
        return false;
    }
    // Non-SQL Jinja syntax (such as an apostrophe inside `{# ... #}`) can prevent SQL
    // tokenization; check directly whether a line comment precedes a whitespace-stripping tag.
    let comment_prefixes: &[&str] = match adapter_type {
        AdapterType::Bigquery => &["--", "#"],
        AdapterType::Snowflake => &["--", "//", "#"],
        _ => &["--"],
    };
    for opener in ["{%-", "{{-", "{#-"] {
        for (pos, _) in body.match_indices(opener) {
            let before = &body[..pos];
            let trimmed = before.trim_end();
            let stripped = &before[trimmed.len()..];
            if !(stripped.contains('\n') || stripped.contains('\r')) {
                continue;
            }
            let prev_line = trimmed
                .rsplit_once(['\n', '\r'])
                .map_or(trimmed, |(_, line)| line);
            if comment_prefixes
                .iter()
                .any(|prefix| prev_line.contains(prefix))
                && !jinja_tail_has_unstripped_newline(&body[pos..])
            {
                return true;
            }
        }
    }
    false
}

/// `rendered_later`: `values` is part of the unit-test query that is still a Jinja template and
/// is rendered as a whole afterwards (the model SQL, given and expected rows), as opposed to
/// already-rendered SQL such as the schema probe.
fn format_unit_test_subquery(
    adapter_type: AdapterType,
    fqn: &str,
    values: &str,
    rendered_later: bool,
) -> String {
    let body = values
        .strip_suffix(TESTED_MODEL_END_MARKER)
        .unwrap_or(values);
    if ends_with_unterminated_line_comment(adapter_type, body) {
        return format!("\t{fqn} as ({values}\n)");
    }
    // In a template, whitespace control right after a line comment
    // (`-- note\n{%- if var('dry_run') %}...{% endif %}`) strips the newline that ends the
    // comment, so a closing parenthesis on the same line would be commented out. A literal
    // newline would be stripped too when the template ends in `-%}`; Jinja never strips
    // expression output, so emit the newline as `{{ '\n' }}`.
    let trimmed = body.trim_end();
    let ends_with_jinja_tag =
        trimmed.ends_with("%}") || trimmed.ends_with("}}") || trimmed.ends_with("#}");
    if rendered_later
        && ends_with_jinja_tag
        && has_line_comment_before_jinja_strip(adapter_type, body)
    {
        return format!("\t{fqn} as ({values}{{{{ '\\n' }}}})");
    }
    format!("\t{fqn} as ({values})")
}

fn format_fqn(type_ops: &dyn TypeOps, catalog: &str, schema: &str, table: &str) -> String {
    format!(
        "{}.{}.{}",
        type_ops.format_ident(catalog),
        type_ops.format_ident(schema),
        type_ops.format_ident(table),
    )
}

// types supported in ORDER BY clauses
fn is_orderable_type(adapter_type: AdapterType, data_type: &DataType) -> bool {
    match adapter_type {
        AdapterType::Bigquery => {
            !data_type.is_nested()
                && !BigqueryTyping::is_json(data_type)
                && !BigqueryTyping::is_geography(data_type)
        }
        AdapterType::Databricks if databricks::contains_map(data_type) => false,
        // TODO(jason): Update this as more complex types are supported
        _ => is_supported_type(adapter_type, data_type),
    }
}

// Check if this is a data type we provide support for
fn is_supported_type(adapter_type: AdapterType, ref_type: &DataType) -> bool {
    ref_type.is_primitive()
        || matches!(
            ref_type,
            DataType::Utf8
                | DataType::Utf8View
                | DataType::LargeUtf8
                | DataType::Binary
                | DataType::LargeBinary
                | DataType::Boolean
                | DataType::Null
        )
        || match adapter_type {
            AdapterType::Snowflake => {
                SnowflakeTyping::is_any_timestamp(ref_type).is_yes()
                    || SnowflakeTyping::is_time(ref_type).is_yes()
                    || SnowflakeTyping::is_semi_structured_array(ref_type)
                    || SnowflakeTyping::is_variant(ref_type)
                    || SnowflakeTyping::is_object(ref_type)
                    || SnowflakeTyping::is_geography(ref_type)
                    || SnowflakeTyping::is_geometry(ref_type)
            }
            AdapterType::Bigquery => {
                // Support Arrays and Structs for BigQuery
                matches!(ref_type, DataType::List(_) | DataType::Struct(_))
                    || BigqueryTyping::is_distinct_type(ref_type)
            }
            AdapterType::Databricks => {
                DatabricksTyping::is_timestamp_ntz(ref_type)
                    || dbt_adapter::sql_types::databricks::is_complex_type(ref_type)
            }
            AdapterType::DuckDB | AdapterType::MotherDuck => {
                // DuckDB distinct types are wrapped as FixedSizeList(Field(name, ..), 1)
                match ref_type {
                    DataType::FixedSizeList(_, 1) => true,
                    DataType::List(element) => is_supported_type(adapter_type, element.data_type()),
                    _ => false,
                }
            }
            _ => false,
        }
}

/// Renders a `dbt_yaml::value::Sequence` to a SQL literal expression. All dialects
/// other than Snowflake (which supports heterogeneous arrays) have explicit casts
/// for each element.
fn yml_sequence_to_sql_literal(
    adapter_type: AdapterType,
    type_ops: &dyn TypeOps,
    value: dbt_yaml::value::Sequence,
    parent_data_type: &DataType,
) -> FsResult<String> {
    let (DataType::List(element_field)
    | DataType::LargeList(element_field)
    | DataType::FixedSizeList(element_field, _)) = parent_data_type
    else {
        return Err(fs_err!(
            ErrorCode::InvalidConfig,
            "Array value provided for non-array type: {:?}",
            parent_data_type
        ));
    };
    let element_type_literal = match adapter_type {
        AdapterType::Databricks => {
            databricks::format_type(type_ops, element_field.data_type(), true)?
        }
        _ => {
            let mut out = String::new();
            type_ops
                .format_arrow_type_as_sql(element_field.data_type(), true, &mut out)
                .map_err(|e| {
                    fs_err!(
                        ErrorCode::InvalidConfig,
                        "Failed to format element type {:?}: {}",
                        element_field.data_type(),
                        e
                    )
                })?;
            out
        }
    };

    // Snowflake's containers are 'untyped' and can be heterogeneous, e.g.
    // SELECT ARRAY_CONSTRUCT(1, 'two')
    let supports_hlist = adapter_type == AdapterType::Snowflake;

    let (open, close) = match adapter_type {
        AdapterType::Databricks => ("array(", ")"),
        _ => ("[", "]"),
    };

    let child_literals = value
        .into_iter()
        .map(|v| match adapter_type {
            AdapterType::Bigquery => bigquery::typed_sql_literal(type_ops, v, element_field),
            _ => {
                let literal =
                    yml_value_to_sql_literal(adapter_type, type_ops, v, element_field.data_type())?;

                if supports_hlist || element_field.data_type().is_nested() {
                    Ok(literal)
                } else {
                    Ok(format!("CAST({} AS {})", literal, element_type_literal))
                }
            }
        })
        .collect::<FsResult<Vec<_>>>()?;

    Ok(format!("{open}{}{close}", child_literals.join(", ")))
}

/// Renders a `dbt_yaml::value::Mapping` to a SQL literal expression. All dialects
/// other than Snowflake use STRUCT() and each field's concrete type; Snowflake
/// flattens the mapping back into JSON and uses JSON_PARSE
fn yml_mapping_to_sql_literal(
    adapter_type: AdapterType,
    type_ops: &dyn TypeOps,
    sql_literal_formatter: &SqlLiteralFormatter,
    mapping: dbt_yaml::mapping::Mapping,
    parent_data_type: &DataType,
) -> FsResult<String> {
    match adapter_type {
        // We represent structs as a list with an arrow bin type object
        AdapterType::Snowflake => {
            let json_str = serde_json::to_string(&mapping).map_err(|_| {
                fs_err!(
                    ErrorCode::InvalidArgument,
                    "Unable to serialize struct field"
                )
            })?;

            Ok(format!(
                "PARSE_JSON({})",
                sql_literal_formatter.format_str(&json_str)
            ))
        }
        // We have type information for individual struct fields
        AdapterType::Databricks if matches!(parent_data_type, DataType::Map(_, _)) => {
            databricks::map_literal(type_ops, mapping, parent_data_type)
        }
        _ => {
            let DataType::Struct(fields) = parent_data_type else {
                return Err(fs_err!(
                    ErrorCode::InvalidConfig,
                    "Object value provided for non-struct type: {:?}",
                    parent_data_type
                ));
            };

            let struct_fields: Vec<String> = fields
                .iter()
                .map(|field| {
                    let field_name = field.name();
                    let field_value = mapping
                        .get(field_name)
                        .cloned()
                        .unwrap_or_else(YmlValue::null);
                    let value_literal = match adapter_type {
                        AdapterType::Bigquery => {
                            bigquery::typed_sql_literal(type_ops, field_value, field)?
                        }
                        _ => yml_value_to_sql_literal(
                            adapter_type,
                            type_ops,
                            field_value,
                            field.data_type(),
                        )?,
                    };
                    let name_literal = match adapter_type {
                        AdapterType::Databricks => databricks::quote_field_name(field_name),
                        _ => type_ops.format_ident(field_name),
                    };
                    Ok(format!("{value_literal} AS {name_literal}"))
                })
                .collect::<FsResult<Vec<_>>>()?;
            Ok(format!("STRUCT({})", struct_fields.join(", ")))
        }
    }
}

mod databricks {
    use super::*;

    /// "MAP is not a comparable data type", so ORDER BY also fails on a STRUCT or ARRAY containing one.
    /// https://docs.databricks.com/aws/en/sql/language-manual/data-types/map-type
    pub(super) fn contains_map(data_type: &DataType) -> bool {
        match data_type {
            DataType::Map(_, _) => true,
            DataType::List(f) => contains_map(f.data_type()),
            DataType::Struct(fields) => fields.iter().any(|f| contains_map(f.data_type())),
            _ => false,
        }
    }

    /// Struct field names may be reserved words or contain spaces, and `format_ident` knows no
    /// Databricks keywords, so always quote them.
    pub(super) fn quote_field_name(name: &str) -> String {
        format!("`{}`", name.replace('`', "``"))
    }

    /// Format cast types without seed-style numeric coercions. Quote struct field names.
    pub(super) fn format_type(
        type_ops: &dyn TypeOps,
        data_type: &DataType,
        nullable: bool,
    ) -> FsResult<String> {
        Ok(match data_type {
            DataType::Null => "VOID".to_string(),
            DataType::Decimal128(precision, scale) | DataType::Decimal256(precision, scale) => {
                format!("DECIMAL({precision}, {scale})")
            }
            DataType::List(f) => format!(
                "ARRAY<{}>",
                format_type(type_ops, f.data_type(), f.is_nullable())?
            ),
            DataType::Struct(fields) => {
                let fields = fields
                    .iter()
                    .map(|f| {
                        Ok(format!(
                            "{} {}",
                            quote_field_name(f.name()),
                            format_type(type_ops, f.data_type(), f.is_nullable())?
                        ))
                    })
                    .collect::<FsResult<Vec<_>>>()?;
                format!("STRUCT<{}>", fields.join(", "))
            }
            DataType::Map(entries, _) => match entries.data_type() {
                DataType::Struct(kv) if kv.len() == 2 => format!(
                    "MAP<{}, {}>",
                    format_type(type_ops, kv[0].data_type(), kv[0].is_nullable())?,
                    format_type(type_ops, kv[1].data_type(), kv[1].is_nullable())?
                ),
                other => {
                    return Err(fs_err!(
                        ErrorCode::InvalidConfig,
                        "Unexpected MAP entry type: {other:?}"
                    ));
                }
            },
            _ => {
                let mut out = String::new();
                type_ops
                    .format_arrow_type_as_sql(data_type, nullable, &mut out)
                    .map_err(|e| {
                        fs_err!(
                            ErrorCode::InvalidConfig,
                            "Failed to format type {data_type:?}: {e}"
                        )
                    })?;
                out
            }
        })
    }

    fn typed_literal(type_ops: &dyn TypeOps, value: YmlValue, field: &Field) -> FsResult<String> {
        let data_type = field.data_type();
        let literal =
            yml_value_to_sql_literal(AdapterType::Databricks, type_ops, value, data_type)?;
        if dbt_adapter::sql_types::databricks::is_complex_type(data_type) {
            return Ok(literal);
        }
        let formatted_type =
            format_type(type_ops, data_type, field.is_nullable()).map_err(|e| {
                fs_err!(
                    ErrorCode::InvalidConfig,
                    "Failed to format MAP key/value type {data_type:?}: {e}"
                )
            })?;
        Ok(format!("CAST({literal} AS {formatted_type})"))
    }

    /// Renders a YAML mapping for a MAP column as `map(k1, v1, k2, v2)`.
    pub(super) fn map_literal(
        type_ops: &dyn TypeOps,
        mapping: dbt_yaml::mapping::Mapping,
        map_type: &DataType,
    ) -> FsResult<String> {
        let DataType::Map(entries, _) = map_type else {
            unreachable!("map_literal is only called for MAP types");
        };
        let DataType::Struct(kv) = entries.data_type() else {
            return Err(fs_err!(
                ErrorCode::InvalidConfig,
                "Unexpected MAP entry type: {:?}",
                entries.data_type()
            ));
        };
        let [key_field, value_field] = &kv[..] else {
            return Err(fs_err!(
                ErrorCode::InvalidConfig,
                "Unexpected MAP entry type: {:?}",
                entries.data_type()
            ));
        };
        let args = mapping
            .into_iter()
            .map(|(k, v)| {
                if k.is_null() {
                    return Err(fs_err!(
                        ErrorCode::InvalidConfig,
                        "MAP fixture keys cannot be null"
                    ));
                }
                Ok(format!(
                    "{}, {}",
                    typed_literal(type_ops, k, key_field)?,
                    typed_literal(type_ops, v, value_field)?
                ))
            })
            .collect::<FsResult<Vec<_>>>()?;
        Ok(format!("map({})", args.join(", ")))
    }
}

mod bigquery {
    use super::*;

    /// BigQuery has no `STRING -> JSON` cast, so `PARSE_JSON` is the only constructor, and its
    /// result is already typed - callers must not wrap it (dbt-labs/dbt-core#15708).
    pub(super) fn is_json_literal(data_type: &DataType, value: &YmlValue) -> bool {
        BigqueryTyping::is_json(data_type) && !value.is_null()
    }

    pub(super) fn typed_sql_literal(
        type_ops: &dyn TypeOps,
        value: YmlValue,
        field: &Field,
    ) -> FsResult<String> {
        let data_type = field.data_type();
        let already_typed = is_json_literal(data_type, &value);
        let literal = yml_value_to_sql_literal(AdapterType::Bigquery, type_ops, value, data_type)?;
        if already_typed {
            return Ok(literal);
        }

        let mut formatted_type = String::new();
        type_ops
            .format_field_as_cast_type(field, &mut formatted_type)
            .map_err(|e| {
                fs_err!(
                    ErrorCode::InvalidConfig,
                    "Failed to format nested BigQuery fixture type {data_type:?}: {e}"
                )
            })?;
        Ok(format!("CAST({literal} AS {formatted_type})"))
    }
}

/// Converts a yaml value to a String literal for the given adapter type
fn yml_value_to_sql_literal(
    adapter_type: AdapterType,
    type_ops: &dyn TypeOps,
    value: YmlValue,
    data_type: &DataType,
) -> FsResult<String> {
    let literal_formatter = SqlLiteralFormatter::new(adapter_type);

    match adapter_type {
        AdapterType::Bigquery if bigquery::is_json_literal(data_type, &value) => {
            // A string fixture is the JSON document itself; anything else is serialized to JSON.
            let json_str = match &value {
                YmlValue::String(s, _) => s.clone(),
                _ => serde_json::to_string(&value).map_err(|_| {
                    fs_err!(
                        ErrorCode::InvalidArgument,
                        "Unable to serialize JSON fixture value"
                    )
                })?,
            };
            // `format_str` does not escape backslashes for BigQuery; JSON text is full of them.
            let json_str = json_str.replace('\\', "\\\\");
            return Ok(format!(
                "PARSE_JSON({})",
                literal_formatter.format_str(&json_str)
            ));
        }
        _ => {}
    }

    match value {
        // Scalars are handled the same across dialects
        YmlValue::Null(_) => Ok(literal_formatter.none_value()),
        YmlValue::Bool(b, _) => Ok(literal_formatter.format_bool(b)),
        YmlValue::Number(n, _) => Ok(n.to_string()),
        // A string fixture for a type that cannot be produced by casting a
        // string literal (e.g. BigQuery STRUCT/GEOGRAPHY) is a SQL expression
        // that must be injected verbatim. See dbt-labs/dbt-core#14625.
        YmlValue::String(s, _)
            if type_ops.cast_from_quoted_string_literal_unsupported_for(data_type) =>
        {
            Ok(s)
        }
        YmlValue::String(s, _) => Ok(literal_formatter.format_unit_test_str(&s)),
        // Mappings/sequences have per-dialect customizations
        YmlValue::Mapping(m, _) => {
            yml_mapping_to_sql_literal(adapter_type, type_ops, &literal_formatter, m, data_type)
        }
        YmlValue::Sequence(s, _) => {
            yml_sequence_to_sql_literal(adapter_type, type_ops, s, data_type)
        }
        _ => err!(
            ErrorCode::InvalidConfig,
            "Unsupported JSON value type: {value:?}"
        ),
    }
}

fn columns_to_formatted_types<'a>(
    ref_schema: &'a SchemaRef,
    type_ops: &dyn TypeOps,
) -> FsResult<Vec<(&'a String, &'a DataType, String)>> {
    ref_schema
        .fields()
        .iter()
        .map(|f| {
            let mut formatted = String::new();
            match type_ops.adapter_type() {
                AdapterType::Bigquery => type_ops.format_field_as_cast_type(f, &mut formatted),
                AdapterType::Databricks => {
                    return Ok((
                        f.name(),
                        f.data_type(),
                        databricks::format_type(type_ops, f.data_type(), f.is_nullable())?,
                    ));
                }
                _ => type_ops.format_arrow_type_as_sql(
                    f.data_type(),
                    f.is_nullable(),
                    &mut formatted,
                ),
            }
            .map_err(|e| {
                fs_err!(
                    ErrorCode::InvalidConfig,
                    "Failed to format type {:?}: {}",
                    f.data_type(),
                    e
                )
            })?;
            Ok((f.name(), f.data_type(), formatted))
        })
        .collect::<FsResult<Vec<_>>>()
}

/// Queryable pseudocolumns per adapter that are not reported by the information
/// schema, and therefore never appear in a relation's fetched schema.
///
/// Pseudocolumns are system-generated columns that can be queried but are absent
/// from `INFORMATION_SCHEMA` (e.g. BigQuery's `_FILE_NAME` on external tables).
/// The BigQuery set is sourced from [`dbt_adapter::metadata::BIGQUERY_PSEUDOCOLUMNS`]
/// so there is a single source of truth. Names are compared case-insensitively.
fn known_pseudocolumns(adapter_type: AdapterType) -> &'static [&'static str] {
    match adapter_type {
        AdapterType::Bigquery => &BIGQUERY_PSEUDOCOLUMNS,
        _ => &[],
    }
}

fn strip_pseudocolumns(ref_schema: &SchemaRef, adapter_type: AdapterType) -> SchemaRef {
    let pseudocolumns = known_pseudocolumns(adapter_type);
    if pseudocolumns.is_empty() {
        return ref_schema.clone();
    }

    let fields: Vec<Field> = ref_schema
        .fields()
        .iter()
        .filter(|f| {
            !pseudocolumns
                .iter()
                .any(|pseudocolumn| pseudocolumn.eq_ignore_ascii_case(f.name()))
        })
        .map(|f| f.as_ref().clone())
        .collect();

    if fields.len() == ref_schema.fields().len() {
        return ref_schema.clone();
    }

    Arc::new(Schema::new_with_metadata(
        fields,
        ref_schema.metadata().clone(),
    ))
}

/// Return `ref_schema` extended with any recognized pseudocolumns (see
/// [`known_pseudocolumns`]) that a fixture row references but that are missing
/// from the fetched schema. This lets unit tests provide values for queryable
/// columns like BigQuery's `_FILE_NAME` without raising a spurious "invalid
/// column name" warning. Pseudocolumns are only appended when actually
/// referenced, so fixtures that don't use them produce identical SQL.
///
/// This is intended for `given`/upstream input relations only — see the
/// `allow_pseudocolumns` argument of [`create_values`].
///
/// Note: the dbt Core v1 (Python `dbt-adapters`) implementation only exposes
/// `_FILE_NAME` for tables it has verified are `EXTERNAL`. Here we accept the
/// pseudocolumn purely on the strength of the fixture referencing it, because
/// Fusion's schema cache carries columns but not table type. A fixture that
/// references `_FILE_NAME` against a non-external table is therefore allowed
/// here and only fails later at the warehouse (with a raw SQL error rather
/// than dbt's friendlier column-name message).
fn append_referenced_pseudocolumns(
    ref_schema: &SchemaRef,
    rows: &[BTreeMap<String, YmlValue>],
    adapter_type: AdapterType,
) -> SchemaRef {
    let pseudocolumns = known_pseudocolumns(adapter_type);
    if pseudocolumns.is_empty() {
        return ref_schema.clone();
    }

    let existing: HashSet<String> = ref_schema
        .fields()
        .iter()
        .map(|f| f.name().to_ascii_lowercase())
        .collect();

    let mut extra_fields = Vec::new();
    for pseudocolumn in pseudocolumns {
        let pseudocolumn_lower = pseudocolumn.to_ascii_lowercase();
        if existing.contains(&pseudocolumn_lower) {
            continue;
        }
        let referenced = rows.iter().any(|row| {
            row.keys()
                .any(|k| k.to_ascii_lowercase() == pseudocolumn_lower)
        });
        if referenced {
            // Pseudocolumns are typed as strings here; the fixture supplies a
            // literal that `create_values` casts to this type. This matches the
            // string-valued pseudocolumns (`_FILE_NAME`, `_TABLE_SUFFIX`, …); the
            // few timestamp/date ones would need a richer mapping if used.
            extra_fields.push(Field::new(*pseudocolumn, DataType::Utf8, true));
        }
    }

    if extra_fields.is_empty() {
        return ref_schema.clone();
    }

    let mut fields: Vec<Field> = ref_schema
        .fields()
        .iter()
        .map(|f| f.as_ref().clone())
        .collect();
    fields.extend(extra_fields);
    Arc::new(Schema::new_with_metadata(
        fields,
        ref_schema.metadata().clone(),
    ))
}

fn create_values_and_shape_sql(
    ref_schema: &SchemaRef,
    rows: &[BTreeMap<String, YmlValue>],
    adapter_type: AdapterType,
    type_ops: &dyn TypeOps,
    relation_name: &str,
    include_shape: bool,
) -> FsResult<(String, Option<String>)> {
    let values_sql = create_values(
        ref_schema,
        rows,
        adapter_type,
        type_ops,
        None,
        relation_name,
        true,
    )?;
    let shape_sql = if include_shape {
        let schema = append_referenced_pseudocolumns(ref_schema, rows, adapter_type);
        // Dict and CSV values are explicitly cast to this schema. A typed empty
        // query therefore preserves their output shape without keying on literals.
        Some(create_values(
            &schema,
            &[],
            adapter_type,
            type_ops,
            None,
            relation_name,
            false,
        )?)
    } else {
        None
    };
    Ok((values_sql, shape_sql))
}

/// Reference: https://github.com/dbt-labs/dbt-adapters/blob/60fc903f705f447a7b58d0df6b33d7be7cd00690/dbt-adapters/src/dbt/include/global_project/macros/unit_test_sql/get_fixture_sql.sql#L51
fn create_values(
    ref_schema: &SchemaRef,
    rows: &[BTreeMap<String, YmlValue>],
    adapter_type: AdapterType,
    type_ops: &dyn TypeOps,
    named_column: Option<(String, YmlValue)>,
    relation_name: &str,
    allow_pseudocolumns: bool,
) -> FsResult<String> {
    // Accept queryable pseudocolumns (e.g. BigQuery's `_FILE_NAME`) that a
    // fixture references but the information schema does not report. This only
    // applies to `given`/input relations; `expect` fixtures describe the
    // model's own output and must never gain synthetic columns.
    let augmented_schema = if allow_pseudocolumns {
        append_referenced_pseudocolumns(ref_schema, rows, adapter_type)
    } else {
        ref_schema.clone()
    };
    let ref_schema = &augmented_schema;

    let columns = columns_to_formatted_types(ref_schema, type_ops)?;

    let mut enriched_rows = vec![];
    for (i, row) in rows.iter().enumerate() {
        let mut input_row = row
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v))
            .collect::<BTreeMap<_, _>>();
        let mut enriched_row = vec![];
        for ref_field in ref_schema.fields() {
            let ref_name = ref_field.name();
            let ref_type = ref_field.data_type();

            // Either a value exists, or we push NULL and move on

            let Some(row_value) = input_row.remove(&ref_name.to_ascii_lowercase()) else {
                enriched_row.push(YmlValue::null());
                continue;
            };

            if !is_supported_type(adapter_type, ref_type) {
                return err!(
                    ErrorCode::InvalidConfig,
                    "The column '{}' has a non-primitive type '{}'. Only primitive types like numeric, temporal and varchar are supported for unit_testing{}",
                    ref_name,
                    ref_type.to_string(),
                    match adapter_type {
                        AdapterType::Bigquery => ", plus ARRAY and STRUCT types for BigQuery",
                        AdapterType::Databricks =>
                            ", plus ARRAY, STRUCT and MAP types for Databricks",
                        _ => "",
                    }
                );
            }
            // todo: this is a hack to handle null values in a more robust way, but maybe we should only allows this if the column is nullable?
            // Emit a null if the value is:
            // - `NULL` (actually null)
            // - "null" (string)
            // - ""     (empty string, but only if *not* string typed)
            let is_string_typed = matches!(
                ref_type,
                DataType::Utf8
                    | DataType::Utf8View
                    | DataType::LargeUtf8
                    | DataType::Binary
                    | DataType::LargeBinary
            );
            if row_value.is_null()
                || row_value.is_string() && (row_value.as_str().unwrap()).to_lowercase() == "null"
                || row_value.is_string()
                    && row_value.as_str().unwrap().is_empty()
                    && !is_string_typed
            {
                enriched_row.push(YmlValue::null());
            } else {
                enriched_row.push(row_value.clone());
            }
        }

        if !input_row.is_empty() {
            let invalid_columns: Vec<_> = input_row.keys().collect();
            let accepted_columns: Vec<_> = ref_schema
                .fields()
                .iter()
                .map(|f| f.name().as_str())
                .collect();
            // `expect` fixtures never allow pseudocolumns; use that to match dbt
            // Core's wording ("expected output" vs the quoted input relation name).
            let fixture_desc = if allow_pseudocolumns {
                format!("'{relation_name}'")
            } else {
                "expected output".to_string()
            };
            return err!(
                ErrorCode::InvalidConfig,
                "Invalid column name(s): {} in row {} of unit test fixture for {fixture_desc}. Accepted columns for {fixture_desc} are: {:?}",
                invalid_columns.iter().map(|c| format!("'{c}'")).join(", "),
                i + 1,
                accepted_columns
            );
        }

        enriched_rows.push(enriched_row);
    }

    let constant_column = if let Some((column_name, column_value)) = named_column {
        format!(", {column_value:?} AS {column_name}")
    } else {
        "".to_string()
    };

    match adapter_type {
        AdapterType::Bigquery => {
            // For BigQuery, just use the UNNEST clause directly
            // https://github.com/dbt-labs/fs/issues/3964
            let values_clause = create_bigquery_relation_to_select_from(
                type_ops,
                enriched_rows,
                ref_schema,
                &columns,
            )?;
            Ok(format!(
                "SELECT * {constant_column} FROM {{% raw %}}{values_clause}{{% endraw %}}"
            ))
        }
        _ => {
            // Use UNION ALL approach - much cleaner and more efficient!
            let query = create_select_with_union_all(
                adapter_type,
                type_ops,
                enriched_rows,
                ref_schema,
                &columns,
                &constant_column,
            )?;
            Ok(format!("{{% raw %}}{query}{{% endraw %}}"))
        }
    }
}

fn create_select_with_union_all(
    adapter_type: AdapterType,
    type_ops: &dyn TypeOps,
    enriched_rows: Vec<Vec<YmlValue>>,
    ref_schema: &SchemaRef,
    columns: &Vec<(&String, &DataType, String)>,
    constant_column: &str,
) -> FsResult<String> {
    if enriched_rows.is_empty() {
        // Handle empty case with NULL values
        let null_casts: Vec<String> = columns
            .iter()
            .map(|(name, df_type, formatted_type)| {
                let formatted_name = type_ops.format_ident(name);
                let ty = match formatted_type.as_str() {
                    "null" => "varchar",
                    _ => formatted_type,
                };

                match adapter_type {
                    AdapterType::Snowflake if SnowflakeTyping::is_geography(df_type) => {
                        Ok(format!("TO_GEOGRAPHY(NULL) AS {formatted_name}"))
                    }
                    AdapterType::Snowflake if SnowflakeTyping::is_geometry(df_type) => {
                        Ok(format!("TO_GEOMETRY(NULL) AS {formatted_name}"))
                    }
                    _ => Ok(format!("CAST(NULL AS {ty}) AS {formatted_name}")),
                }
            })
            .collect::<FsResult<Vec<_>>>()?;
        // Use WHERE FALSE to ensure 0 rows are returned while preserving the schema
        return Ok(format!(
            "SELECT {}{} WHERE FALSE",
            null_casts.join(", "),
            constant_column
        ));
    }

    let select_statements: Vec<String> = enriched_rows
        .into_iter()
        .map(|row| {
            let cast_expressions: Vec<String> = row
                .iter()
                .zip(ref_schema.fields())
                .enumerate()
                .map(|(i, (value, field))| {
                    let sql_literal = yml_value_to_sql_literal(adapter_type, type_ops, value.clone(), field.data_type())?;
                    let can_cast = type_ops
                        .can_cast_literal_to_type(&sql_literal, field.data_type())
                        .map_err(|e| fs_err!(
                            ErrorCode::InvalidConfig,
                            "The column '{}' has a literal '{}' that is not compatible with the type '{}' of the reference table: {}",
                            field.name(),
                            sql_literal,
                            field.data_type(),
                            e,
                        ))?;
                    if !can_cast {
                        return err!(
                            ErrorCode::InvalidConfig,
                            "The column '{}' has a literal '{}' that is not compatible with the type '{}' of the reference table",
                            field.name(),
                            sql_literal,
                            field.data_type().to_string()
                        );
                    }
                    let (name, df_type, ty) = &columns[i];
                    let formatted_name = type_ops.format_ident(name);
                    let ty = match ty.as_str() {
                        "null" => "varchar",
                        _ => ty,
                    };
                    // if a cast is to a type of the form NUMBER(x,0), change it to just NUMBER
                    let ty = if ty.starts_with("NUMBER(") && ty.ends_with(",0)") {
                        "NUMBER"
                    } else {
                        ty
                    };

                    let safe_cast_literal = match adapter_type {
                        AdapterType::Snowflake => match value.as_bool() {
                            Some(value) => SqlLiteralFormatter::new(adapter_type)
                                .format_str(if value { "True" } else { "False" }),
                            None if value.is_number() => {
                                SqlLiteralFormatter::new(adapter_type).format_str(&sql_literal)
                            }
                            None => sql_literal.clone(),
                        },
                        _ => sql_literal.clone(),
                    };

                    match adapter_type {
                        AdapterType::Snowflake if SnowflakeTyping::is_geography(df_type) =>
                            Ok(format!("TO_GEOGRAPHY({sql_literal}) AS {formatted_name}")),
                        AdapterType::Snowflake if SnowflakeTyping::is_geometry(df_type) =>
                            Ok(format!("TO_GEOMETRY({sql_literal}) AS {formatted_name}")),
                        AdapterType::Snowflake
                            if !SnowflakeTyping::is_variant(df_type)
                                && !SnowflakeTyping::is_object(df_type)
                                && !SnowflakeTyping::is_semi_structured_array(df_type) =>
                            Ok(format!("TRY_CAST({safe_cast_literal} AS {ty}) AS {formatted_name}")),
                        _ => Ok(format!("CAST({sql_literal} AS {ty}) AS {formatted_name}"))
                    }
                })
                .collect::<FsResult<Vec<_>>>()?;
            Ok(format!(
                "SELECT {}{}",
                cast_expressions.join(", "),
                constant_column
            ))
        })
        .collect::<FsResult<Vec<_>>>()?;

    Ok(select_statements.join("\nUNION ALL\n"))
}

fn create_bigquery_relation_to_select_from(
    type_ops: &dyn TypeOps,
    enriched_rows: Vec<Vec<YmlValue>>,
    schema: &SchemaRef,
    columns: &Vec<(&String, &DataType, String)>,
) -> FsResult<String> {
    let columns_mapped: BTreeMap<String, String> = columns
        .iter()
        .map(|(col, _, ty)| (col.to_lowercase(), ty.clone()))
        .collect();
    let struct_values: Vec<String> = enriched_rows
        .into_iter()
        .map(|row| {
            let struct_fields: Vec<String> = row
                .into_iter()
                .enumerate()
                .map(|(i, value)| {
                    let field_name = schema.field(i).name().to_lowercase();
                    let formatted_name = &type_ops.format_ident(&field_name);

                    // format cast target
                    let bigquery_type = columns_mapped.get(&field_name).ok_or_else(|| {
                        fs_err!(
                            ErrorCode::InvalidConfig,
                            "Column type not found for field: {}",
                            field_name
                        )
                    })?;

                    let data_type = schema.field(i).data_type();
                    let skip_cast = bigquery::is_json_literal(data_type, &value);

                    // Complex-type handling (verbatim SQL-expression injection
                    // for STRUCT/GEOGRAPHY, STRUCT(...) for mappings, arrays for
                    // sequences) lives in `yml_value_to_sql_literal`.
                    let formatted_value = yml_value_to_sql_literal(
                        AdapterType::Bigquery,
                        type_ops,
                        value,
                        data_type,
                    )?;

                    if skip_cast {
                        Ok(format!("{formatted_value} AS {formatted_name}"))
                    } else {
                        Ok(format!(
                            "CAST({formatted_value} AS {bigquery_type}) AS {formatted_name}"
                        ))
                    }
                })
                .collect::<FsResult<Vec<_>>>()?;
            Ok(format!("STRUCT({})", struct_fields.join(", ")))
        })
        .collect::<FsResult<Vec<_>>>()?;

    if struct_values.is_empty() {
        // Generate a typed empty array that returns 0 rows with correct schema
        // e.g., UNNEST(ARRAY<STRUCT<id INT64, name STRING>>[])
        let struct_fields: Vec<String> = columns
            .iter()
            .map(|(name, _, ty)| {
                let formatted_name = type_ops.format_ident(name);
                format!("{formatted_name} {ty}")
            })
            .collect();
        Ok(format!(
            "UNNEST(ARRAY<STRUCT<{}>>[])",
            struct_fields.join(", ")
        ))
    } else {
        Ok(format!("UNNEST([{}])", struct_values.join(", ")))
    }
}

/// generate the unique id for a model (can be made more extensible for each type of node)
/// Copied from parse.rs
fn get_unique_id(
    model_name: &str,
    package_name: &str,
    version: Option<String>,
    node_type: &str,
) -> String {
    if let Some(version) = version {
        format!("{node_type}.{package_name}.{model_name}.v{version}")
    } else {
        format!("{node_type}.{package_name}.{model_name}")
    }
}

fn parse_csv_rows(data: &[u8]) -> FsResult<Vec<BTreeMap<String, YmlValue>>> {
    let mut reader = ReaderBuilder::new()
        .has_headers(true)
        .flexible(true)
        .from_reader(Cursor::new(data));

    let headers = reader
        .headers()
        .map_err(|e| fs_err!(ErrorCode::InvalidConfig, "Failed to read headers: {}", e))?
        .clone();
    let mut rows = Vec::new();

    for result in reader.records() {
        let record = result
            .map_err(|e| fs_err!(ErrorCode::InvalidConfig, "Failed to read record: {}", e))?;
        if record.len() > headers.len() {
            let error = record.position().map_or_else(
                || {
                    format!(
                        "CSV error: found record with {} fields, but the previous record has {} fields",
                        record.len(),
                        headers.len()
                    )
                },
                |position| {
                    format!(
                        "CSV error: record {} (line: {}, byte: {}): found record with {} fields, but the previous record has {} fields",
                        position.record(),
                        position.line(),
                        position.byte(),
                        record.len(),
                        headers.len()
                    )
                },
            );
            return err!(ErrorCode::InvalidConfig, "Failed to read record: {}", error);
        }
        let mut row = BTreeMap::new();
        for (i, header) in headers.iter().enumerate() {
            let value = match record.get(i) {
                None | Some("") => YmlValue::null(),
                Some(field) => YmlValue::string(field.to_string()),
            };
            row.insert(header.to_string(), value);
        }
        rows.push(row);
    }
    Ok(rows)
}

fn get_fixture_rows(
    fixture: &str,
    format: &schemas::common::Formats,
    ctx: &TaskRunnerCtx,
) -> FsResult<Vec<BTreeMap<String, YmlValue>>> {
    match format {
        schemas::common::Formats::Dict => Err(fs_err!(
            ErrorCode::NotYetSupportedOption,
            "The unit test {} has a dict format, which is not supported yet",
            fixture
        )),
        schemas::common::Formats::Csv => {
            let fixture_path = ctx.inner.arg.io.in_dir.join(fixture);
            let file = stdfs::read(&fixture_path)?;
            parse_csv_rows(&file).map_err(|e| {
                fs_err!(
                    ErrorCode::InvalidConfig,
                    "Failed to parse fixture '{}'. {}",
                    fixture_path.display(),
                    e
                )
            })
        }
        schemas::common::Formats::Sql => Err(fs_err!(
            ErrorCode::NotYetSupportedOption,
            "The unit test {} has a sql format, which is not supported yet",
            fixture
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
    use dbt_adapter::sql_types::DefaultTypeOps;
    use dbt_common::io_args::ComputeArg;
    use dbt_schemas::schemas::profiles::Execute;
    use dbt_tasks_core::context::adapter_type_outside_compute_platform;
    use dbt_test_primitives::assert_contains;
    use minijinja::dispatch_object::DispatchObject;

    type YmlValue = dbt_yaml::Value;

    #[test]
    fn fetched_relation_schemas_are_adapter_scoped() {
        let canonical_fqn = CanonicalFqn::default();
        let mut schemas = FetchedRelationSchemas::new();
        schemas.insert(
            (
                AdapterType::Snowflake,
                UnitTestSchemaTarget::GivenUpstream,
                canonical_fqn.clone(),
            ),
            Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)])),
        );
        schemas.insert(
            (
                AdapterType::Bigquery,
                UnitTestSchemaTarget::GivenUpstream,
                canonical_fqn.clone(),
            ),
            Arc::new(Schema::new(vec![Field::new("id", DataType::Utf8, false)])),
        );

        let snowflake = fetched_relation_schema(
            &schemas,
            AdapterType::Snowflake,
            UnitTestSchemaTarget::GivenUpstream,
            &canonical_fqn,
        )
        .unwrap();
        let bigquery = fetched_relation_schema(
            &schemas,
            AdapterType::Bigquery,
            UnitTestSchemaTarget::GivenUpstream,
            &canonical_fqn,
        )
        .unwrap();
        assert_eq!(snowflake.field(0).data_type(), &DataType::Int64);
        assert_eq!(bigquery.field(0).data_type(), &DataType::Utf8);
    }

    #[dbt_runtime::test]
    async fn incremental_expected_schemas_are_adapter_scoped_in_both_orders() {
        async fn assert_order(order: [(AdapterType, DataType); 2]) {
            let schema_target = UnitTestSchemaTarget::ExpectedModel {
                incremental_expected_path: true,
            };
            assert!(is_adapter_scoped_schema_target(schema_target));
            let canonical_fqn = CanonicalFqn::default();
            let state = FixtureSchemaFetchState::default();
            let mut schemas = FetchedRelationSchemas::new();

            for (adapter_type, data_type) in order {
                let schema = fetch_adapter_fixture_schema(
                    &state,
                    adapter_type,
                    AdapterType::Snowflake,
                    Some(AdapterType::Snowflake),
                    || None,
                    |_| async move {
                        Ok(Arc::new(Schema::new(vec![Field::new(
                            "id", data_type, false,
                        )])))
                    },
                )
                .await
                .unwrap();
                schemas.insert((adapter_type, schema_target, canonical_fqn.clone()), schema);
            }

            let snowflake = fetched_relation_schema(
                &schemas,
                AdapterType::Snowflake,
                schema_target,
                &canonical_fqn,
            )
            .unwrap();
            let bigquery = fetched_relation_schema(
                &schemas,
                AdapterType::Bigquery,
                schema_target,
                &canonical_fqn,
            )
            .unwrap();
            assert_eq!(snowflake.field(0).data_type(), &DataType::Int64);
            assert_eq!(bigquery.field(0).data_type(), &DataType::Utf8);
        }

        assert_order([
            (AdapterType::Snowflake, DataType::Int64),
            (AdapterType::Bigquery, DataType::Utf8),
        ])
        .await;
        assert_order([
            (AdapterType::Bigquery, DataType::Utf8),
            (AdapterType::Snowflake, DataType::Int64),
        ])
        .await;
        assert!(!is_adapter_scoped_schema_target(
            UnitTestSchemaTarget::ExpectedModel {
                incremental_expected_path: false,
            }
        ));
    }

    #[test]
    fn lakecompute_fetched_schema_uses_run_adapter_key() {
        let canonical_fqn = CanonicalFqn::default();
        let run_adapter =
            adapter_type_outside_compute_platform(AdapterType::LakeCompute, AdapterType::DuckDB);
        assert_eq!(run_adapter, AdapterType::DuckDB);
        assert_ne!(
            adapter_fixture_schema_coordination_key(&canonical_fqn, run_adapter),
            adapter_fixture_schema_coordination_key(&canonical_fqn, AdapterType::LakeCompute)
        );

        let mut schemas = FetchedRelationSchemas::new();
        schemas.insert(
            (
                run_adapter,
                UnitTestSchemaTarget::GivenUpstream,
                canonical_fqn.clone(),
            ),
            Arc::new(Schema::empty()),
        );
        assert!(
            fetched_relation_schema(
                &schemas,
                run_adapter,
                UnitTestSchemaTarget::GivenUpstream,
                &canonical_fqn,
            )
            .is_some()
        );
        assert!(
            fetched_relation_schema(
                &schemas,
                AdapterType::LakeCompute,
                UnitTestSchemaTarget::GivenUpstream,
                &canonical_fqn,
            )
            .is_none()
        );
    }

    #[test]
    fn mock_adapter_reuses_warm_fixture_schema() {
        assert!(!cached_fixture_schema_requires_refresh(true, true));
        assert!(cached_fixture_schema_requires_refresh(false, true));
        assert!(!cached_fixture_schema_requires_refresh(false, false));
        assert_eq!(
            given_fixture_schema_fetch_policy(true, true, false, true),
            None
        );
    }

    #[test]
    fn deferred_schema_reuse_requires_matching_adapter_provenance() {
        fn canonical_fqn(table: &str) -> CanonicalFqn {
            let database = CanonicalIdentifier::new("database");
            let schema = CanonicalIdentifier::new("schema");
            let table = CanonicalIdentifier::new(table);
            CanonicalFqn::new(&database, &schema, &table)
        }

        let deferred_fqn = canonical_fqn("prod_model");
        let current_fqn = canonical_fqn("dev_model");
        let schema = Arc::new(Schema::new(vec![Field::new(
            "deferred_id",
            DataType::Int64,
            false,
        )]));
        let schema_cache = dbt_schema_store::mock_store::MockSchemaStore::new();
        schema_cache
            .register_schema(&deferred_fqn, None, Arc::clone(&schema), true)
            .unwrap();
        let state = FixtureSchemaFetchState::default();

        let reused = cached_deferred_schema_for_adapter(
            &schema_cache,
            &deferred_fqn,
            Some((&deferred_fqn, AdapterType::Snowflake)),
            AdapterType::Snowflake,
            &state,
        )
        .unwrap();
        assert_eq!(reused.field(0).name(), "deferred_id");
        assert!(
            cached_deferred_schema_for_adapter(
                &schema_cache,
                &deferred_fqn,
                Some((&current_fqn, AdapterType::Snowflake)),
                AdapterType::Snowflake,
                &state,
            )
            .is_none()
        );
        assert!(
            cached_deferred_schema_for_adapter(
                &schema_cache,
                &deferred_fqn,
                Some((&deferred_fqn, AdapterType::DuckDB)),
                AdapterType::Snowflake,
                &state,
            )
            .is_none()
        );

        state.record_coordinated_schema(AdapterType::DuckDB, &schema);
        assert!(
            cached_deferred_schema_for_adapter(
                &schema_cache,
                &deferred_fqn,
                Some((&deferred_fqn, AdapterType::Snowflake)),
                AdapterType::Snowflake,
                &state,
            )
            .is_none()
        );
    }

    #[test]
    fn this_fixture_uses_only_the_matching_tested_node() {
        fn canonical_fqn(table: &str) -> CanonicalFqn {
            let database = CanonicalIdentifier::new("database");
            let schema = CanonicalIdentifier::new("schema");
            let table = CanonicalIdentifier::new(table);
            CanonicalFqn::new(&database, &schema, &table)
        }

        let tested_fqn = canonical_fqn("tested");
        let other_fqn = canonical_fqn("other");
        let tested_node = "model.package.tested";
        assert_eq!(
            fixture_relation_unique_id(
                "this",
                None,
                Some((tested_node, &tested_fqn)),
                &tested_fqn,
            )
            .as_deref(),
            Some(tested_node)
        );
        assert_eq!(
            fixture_relation_unique_id("this", None, Some((tested_node, &tested_fqn)), &other_fqn,),
            None
        );
        assert_eq!(
            fixture_relation_unique_id(
                "ref('upstream')",
                Some("model.package.upstream".to_string()),
                None,
                &other_fqn,
            )
            .as_deref(),
            Some("model.package.upstream")
        );
    }

    #[test]
    fn captured_relation_id_matches_returned_relation() {
        fn canonical_fqn(table: &str) -> CanonicalFqn {
            let database = CanonicalIdentifier::new("database");
            let schema = CanonicalIdentifier::new("schema");
            let table = CanonicalIdentifier::new(table);
            CanonicalFqn::new(&database, &schema, &table)
        }

        let first_fqn = canonical_fqn("first");
        let returned_fqn = canonical_fqn("returned");
        let captured_relations = [
            ("model.package.first", first_fqn),
            ("model.package.returned", returned_fqn.clone()),
        ];
        assert_eq!(
            matching_captured_relation_unique_id(
                captured_relations
                    .iter()
                    .map(|(unique_id, relation_fqn)| (*unique_id, relation_fqn)),
                &returned_fqn,
            )
            .as_deref(),
            Some("model.package.returned")
        );

        let ambiguous_relations = [
            ("model.package.returned", returned_fqn.clone()),
            ("model.other.returned", returned_fqn.clone()),
        ];
        assert_eq!(
            matching_captured_relation_unique_id(
                ambiguous_relations
                    .iter()
                    .map(|(unique_id, relation_fqn)| (*unique_id, relation_fqn)),
                &returned_fqn,
            ),
            None
        );
    }

    #[test]
    fn mock_fixture_schema_reuse_uses_matching_producer() {
        let state = FixtureSchemaFetchState::default();
        let duckdb_schema = Arc::new(Schema::new(vec![Field::new(
            "created_at",
            DataType::Timestamp(TimeUnit::Microsecond, None),
            false,
        )]));

        assert_eq!(
            schema_adapter_for_reuse(&state, &duckdb_schema, AdapterType::Snowflake),
            AdapterType::Snowflake
        );

        state.record_coordinated_schema(AdapterType::DuckDB, &duckdb_schema);
        assert_eq!(
            schema_adapter_for_reuse(&state, &duckdb_schema, AdapterType::Snowflake),
            AdapterType::DuckDB
        );
    }

    #[dbt_runtime::test]
    async fn fixture_schema_cache_selection_uses_owner_in_both_directions() {
        use dbt_schema_store::mock_store::MockSchemaStore;

        for default_adapter in [AdapterType::Snowflake, AdapterType::DuckDB] {
            for owner_adapter in [
                None,
                Some(AdapterType::Snowflake),
                Some(AdapterType::DuckDB),
            ] {
                for fixture_adapter in [AdapterType::Snowflake, AdapterType::DuckDB] {
                    let canonical_fqn = CanonicalFqn::default();
                    let shared: Arc<dyn SchemaStoreTrait> = Arc::new(MockSchemaStore::new());
                    let original =
                        Arc::new(Schema::new(vec![Field::new("id", DataType::Utf8, false)]));
                    let refreshed =
                        Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
                    shared
                        .register_schema(&canonical_fqn, None, Arc::clone(&original), true)
                        .unwrap();
                    let state = FixtureSchemaFetchState::default();
                    let fetched = fetch_adapter_fixture_schema(
                        &state,
                        fixture_adapter,
                        default_adapter,
                        owner_adapter,
                        || None,
                        |fixture_cache| {
                            assert_eq!(
                                fixture_cache.is_none(),
                                owner_adapter == Some(fixture_adapter)
                            );
                            let cache = fixture_cache.unwrap_or_else(|| Arc::clone(&shared));
                            let canonical_fqn = canonical_fqn.clone();
                            let refreshed = Arc::clone(&refreshed);
                            async move {
                                Ok(cache
                                    .register_schema(&canonical_fqn, None, refreshed, true)?
                                    .into_inner())
                            }
                        },
                    )
                    .await
                    .unwrap();
                    assert_eq!(fetched, refreshed);
                    let expected_shared = if owner_adapter == Some(fixture_adapter) {
                        &refreshed
                    } else {
                        &original
                    };
                    assert_eq!(
                        shared.get_schema(&canonical_fqn).unwrap().inner(),
                        expected_shared
                    );
                    // A producer hint cannot grant ownership of the shared entry.
                    let reused = fetch_adapter_fixture_schema(
                        &state,
                        fixture_adapter,
                        default_adapter,
                        owner_adapter,
                        || {
                            shared
                                .get_schema(&canonical_fqn)
                                .map(|entry| (fixture_adapter, entry.into_inner()))
                        },
                        |_| async { Ok(Arc::new(Schema::empty())) },
                    )
                    .await
                    .unwrap();
                    assert_eq!(reused, refreshed);
                }
            }
        }
    }

    #[test]
    fn fixture_schema_owner_uses_store_identity_and_manifest() {
        use dbt_schema_store::SchemaOwner;
        use dbt_schema_store::mock_store::MockSchemaStore;

        let store = MockSchemaStore::new();
        let canonical_fqn = CanonicalFqn::default();
        let unique_id = "model.package.tested";
        assert_eq!(
            schema_owner_adapter(
                &store,
                &canonical_fqn,
                |_| Some(AdapterType::Snowflake),
                |_| None
            ),
            None
        );
        for adapter_type in [AdapterType::Snowflake, AdapterType::DuckDB] {
            store.set_schema_owner(
                canonical_fqn.clone(),
                SchemaOwner::Current(unique_id.to_string()),
            );
            assert_eq!(
                schema_owner_adapter(
                    &store,
                    &canonical_fqn,
                    |owner| (owner == unique_id).then_some(adapter_type),
                    |_| None,
                ),
                Some(adapter_type)
            );
            store.set_schema_owner(
                canonical_fqn.clone(),
                SchemaOwner::Deferred(unique_id.to_string()),
            );
            assert_eq!(
                schema_owner_adapter(
                    &store,
                    &canonical_fqn,
                    |_| Some(AdapterType::Bigquery),
                    |owner| (owner == unique_id).then_some(adapter_type),
                ),
                Some(adapter_type)
            );
        }
    }

    #[dbt_runtime::test]
    async fn source_alias_fixture_preserves_selected_model_schema_in_both_directions() {
        use dbt_schema_store::SchemaOwner;
        use dbt_schema_store::store::SchemaStore;

        for (model_adapter, source_adapter) in [
            (AdapterType::DuckDB, AdapterType::Snowflake),
            (AdapterType::Snowflake, AdapterType::DuckDB),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let canonical_fqn = CanonicalFqn::default();
            let model_id = "model.package.b";
            let source_id = "source.package.raw.b";
            let store = SchemaStore::new(
                dir.path().to_path_buf(),
                HashMap::from([(canonical_fqn.clone(), model_id.to_string())]),
                HashMap::from([(canonical_fqn.clone(), source_id.to_string())]),
                HashMap::new(),
                vec![],
                HashMap::new(),
            );
            let adapters = HashMap::from([(model_id, model_adapter), (source_id, source_adapter)]);
            let resolve_owner = |cache: &dyn SchemaStoreTrait| {
                schema_owner_adapter(
                    cache,
                    &canonical_fqn,
                    |unique_id| adapters.get(unique_id).copied(),
                    |_| None,
                )
            };
            assert_eq!(
                store.schema_owner(&canonical_fqn),
                Some(SchemaOwner::Current(model_id.to_string()))
            );
            assert_eq!(resolve_owner(&store), Some(model_adapter));
            let model_schema = Arc::new(Schema::new(vec![
                Field::new("id", DataType::Utf8, false),
                Field::new("name", DataType::Utf8, true),
            ]));
            store
                .register_schema(&canonical_fqn, None, Arc::clone(&model_schema), true)
                .unwrap();
            assert!(store.get_schema_by_unique_id(source_id).is_none());
            let state = FixtureSchemaFetchState::default();
            let schema_state = UnitTestSchemaState::default();
            let source_schema = coordinate_adapter_fixture_schema_fetch(
                &state,
                &schema_state,
                &store,
                source_adapter,
                AdapterType::Snowflake,
                resolve_owner(&store),
                &canonical_fqn,
                || {
                    Some((
                        model_adapter,
                        store.get_schema(&canonical_fqn).unwrap().into_inner(),
                    ))
                },
                |fixture_cache| {
                    let cache =
                        fixture_cache.expect("an aliased source cannot write the model slot");
                    let canonical_fqn = canonical_fqn.clone();
                    async move {
                        let schema =
                            Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
                        Ok(cache
                            .register_schema(&canonical_fqn, None, schema, true)?
                            .into_inner())
                    }
                },
            )
            .await
            .unwrap();
            assert_eq!(source_schema.field(0).data_type(), &DataType::Int64);
            assert_eq!(
                store.get_schema(&canonical_fqn).unwrap().inner(),
                &model_schema
            );
            assert_eq!(
                store.get_schema_by_unique_id(model_id).unwrap().inner(),
                &model_schema
            );

            store.promote_to_frontier(&canonical_fqn).unwrap();
            store.save(dir.path()).unwrap();
            drop(store);
            drop(state);
            drop(schema_state);
            let reloaded = SchemaStore::new(
                dir.path().to_path_buf(),
                HashMap::new(),
                HashMap::from([(canonical_fqn.clone(), model_id.to_string())]),
                HashMap::new(),
                vec![],
                HashMap::new(),
            );
            assert_eq!(resolve_owner(&reloaded), Some(model_adapter));
            assert!(reloaded.schema_is_from_prior_invocation(&canonical_fqn));
            assert!(!cached_fixture_schema_requires_refresh(true, true));
            let schema = reloaded.get_schema(&canonical_fqn).unwrap().into_inner();
            let mut metadata = model_schema.metadata().clone();
            metadata.insert(
                dbt_frontend_common::error::DBT_CACHED_PARQUET_PATH_KEY.to_string(),
                canonical_fqn.to_string(),
            );
            assert_eq!(
                schema,
                Arc::new(Schema::new_with_metadata(
                    model_schema.fields().clone(),
                    metadata
                ))
            );
            let reused = cached_deferred_schema_for_adapter(
                &reloaded,
                &canonical_fqn,
                Some((&canonical_fqn, model_adapter)),
                model_adapter,
                &FixtureSchemaFetchState::default(),
            )
            .unwrap();
            assert_eq!(reused, schema);
            let rows: Vec<BTreeMap<String, YmlValue>> =
                dbt_yaml::from_str("- {id: '001', name: alice}\n- {id: '002', name: null}")
                    .unwrap();
            let type_ops = DefaultTypeOps::new(model_adapter);
            assert!(
                create_values(
                    &source_schema,
                    &rows,
                    model_adapter,
                    &type_ops,
                    None,
                    "b",
                    false
                )
                .is_err()
            );
            let sql =
                create_values(&schema, &rows, model_adapter, &type_ops, None, "b", false).unwrap();
            let cast = if model_adapter == AdapterType::Snowflake {
                "TRY_CAST"
            } else {
                "CAST"
            };
            for literal in ["'001'", "'alice'", "NULL"] {
                let expected = format!("{cast}({literal} AS text)");
                assert_contains!(sql, expected.as_str());
            }
        }
    }

    #[dbt_runtime::test]
    async fn secondary_fixture_schema_does_not_satisfy_default_adapter() {
        let state = FixtureSchemaFetchState::default();
        let secondary_schema = fetch_adapter_fixture_schema(
            &state,
            AdapterType::Bigquery,
            AdapterType::Snowflake,
            Some(AdapterType::Snowflake),
            || None,
            |_| async {
                Ok(Arc::new(Schema::new(vec![Field::new(
                    "id",
                    DataType::Utf8,
                    false,
                )])))
            },
        )
        .await
        .unwrap();

        assert_eq!(
            state.coordinated_schema_adapter(&secondary_schema),
            Some(AdapterType::Bigquery)
        );
        assert!(state.cached_default_schema.read().is_none());
        assert_eq!(
            given_fixture_schema_fetch_policy(true, false, false, true),
            Some(FixtureSchemaCachePolicy::Refresh)
        );
    }

    #[dbt_runtime::test]
    async fn secondary_fixture_hydration_preserves_shared_expected_schema() {
        assert_fixture_hydration_preserves_shared_expected_schema(
            AdapterType::Snowflake,
            AdapterType::DuckDB,
        )
        .await;
    }

    #[dbt_runtime::test]
    async fn default_fixture_hydration_preserves_shared_expected_schema() {
        assert_fixture_hydration_preserves_shared_expected_schema(
            AdapterType::DuckDB,
            AdapterType::Snowflake,
        )
        .await;
    }

    async fn assert_fixture_hydration_preserves_shared_expected_schema(
        owner_adapter: AdapterType,
        fixture_adapter: AdapterType,
    ) {
        let canonical_fqn = CanonicalFqn::default();
        let schema_cache = dbt_schema_store::mock_store::MockSchemaStore::new();
        let owning_schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Utf8, false),
            Field::new("name", DataType::Utf8, false),
        ]));
        schema_cache
            .register_schema(&canonical_fqn, None, Arc::clone(&owning_schema), true)
            .unwrap();
        let secondary_schema =
            Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let state = FixtureSchemaFetchState::default();
        let schema_state = UnitTestSchemaState::default();
        let fetched = coordinate_adapter_fixture_schema_fetch(
            &state,
            &schema_state,
            &schema_cache,
            fixture_adapter,
            AdapterType::Snowflake,
            Some(owner_adapter),
            &canonical_fqn,
            || Some((owner_adapter, Arc::clone(&owning_schema))),
            |fixture_cache| {
                let fixture_cache = fixture_cache.unwrap();
                let canonical_fqn = canonical_fqn.clone();
                let secondary_schema = Arc::clone(&secondary_schema);
                async move {
                    // Both the render hook and metadata fallback register by relation.
                    let entry = fixture_cache.register_schema(
                        &canonical_fqn,
                        None,
                        secondary_schema,
                        true,
                    )?;
                    Ok(entry.into_inner())
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(fetched, secondary_schema);

        // Non-incremental expected rows with static analysis read this shared entry.
        let expected_schema = schema_cache
            .get_schema(&canonical_fqn)
            .unwrap()
            .into_inner();
        assert_eq!(expected_schema, owning_schema);
        let rows: Vec<BTreeMap<String, YmlValue>> =
            dbt_yaml::from_str("- {id: '001', name: alice}").unwrap();
        let type_ops = DefaultTypeOps::new(owner_adapter);
        assert!(
            create_values(&fetched, &rows, owner_adapter, &type_ops, None, "s", false,).is_err()
        );
        let sql = create_values(
            &expected_schema,
            &rows,
            owner_adapter,
            &type_ops,
            None,
            "s",
            false,
        )
        .unwrap();
        let cast = if owner_adapter == AdapterType::Snowflake {
            "TRY_CAST"
        } else {
            "CAST"
        };
        let expected = format!(
            "{cast}('alice' AS text) AS {}",
            type_ops.format_ident("name")
        );
        assert_contains!(sql, expected.as_str());
    }

    #[dbt_runtime::test]
    async fn secondary_fixture_hydration_does_not_persist_foreign_schema() {
        assert_fixture_hydration_does_not_persist_foreign_schema(
            AdapterType::Snowflake,
            AdapterType::DuckDB,
        )
        .await;
    }

    #[dbt_runtime::test]
    async fn default_fixture_hydration_does_not_persist_foreign_schema() {
        assert_fixture_hydration_does_not_persist_foreign_schema(
            AdapterType::DuckDB,
            AdapterType::Snowflake,
        )
        .await;
    }

    async fn assert_fixture_hydration_does_not_persist_foreign_schema(
        owner_adapter: AdapterType,
        fixture_adapter: AdapterType,
    ) {
        use dbt_schema_store::store::SchemaStore;

        for has_owning_schema in [false, true] {
            let target_dir = tempfile::tempdir().unwrap();
            let canonical_fqn = CanonicalFqn::default();
            let unique_id = "model.package.s";
            let frontier = HashMap::from([(canonical_fqn.clone(), unique_id.to_string())]);
            let schema_cache = SchemaStore::new(
                target_dir.path().to_path_buf(),
                HashMap::new(),
                frontier.clone(),
                HashMap::new(),
                vec![],
                HashMap::new(),
            );
            let owning_schema =
                Arc::new(Schema::new(vec![Field::new("id", DataType::Utf8, false)]));
            if has_owning_schema {
                schema_cache
                    .register_schema(&canonical_fqn, None, Arc::clone(&owning_schema), true)
                    .unwrap();
            }
            let state = FixtureSchemaFetchState::default();
            let schema_state = UnitTestSchemaState::default();
            let secondary_schema = coordinate_adapter_fixture_schema_fetch(
                &state,
                &schema_state,
                &schema_cache,
                fixture_adapter,
                AdapterType::Snowflake,
                Some(owner_adapter),
                &canonical_fqn,
                || None,
                |fixture_cache| {
                    let fixture_cache = fixture_cache.unwrap();
                    let canonical_fqn = canonical_fqn.clone();
                    async move {
                        let schema =
                            Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
                        Ok(fixture_cache
                            .register_schema(&canonical_fqn, None, schema, true)?
                            .into_inner())
                    }
                },
            )
            .await
            .unwrap();
            assert_eq!(secondary_schema.field(0).data_type(), &DataType::Int64);
            schema_cache.save(target_dir.path()).unwrap();
            drop(schema_cache);
            drop(schema_state);
            drop(state);

            // A fresh invocation has no in-memory producer records.
            let reloaded = SchemaStore::new(
                target_dir.path().to_path_buf(),
                HashMap::new(),
                frontier,
                HashMap::new(),
                vec![],
                HashMap::new(),
            );
            if !has_owning_schema {
                assert!(!reloaded.exists(&canonical_fqn));
                continue;
            }
            assert!(reloaded.schema_is_from_prior_invocation(&canonical_fqn));
            assert!(!cached_fixture_schema_requires_refresh(true, true));
            let schema = reloaded
                .get_schema_by_unique_id(unique_id)
                .unwrap()
                .into_inner();
            let mut expected_metadata = owning_schema.metadata().clone();
            expected_metadata.insert(
                dbt_frontend_common::error::DBT_CACHED_PARQUET_PATH_KEY.to_string(),
                canonical_fqn.to_string(),
            );
            let expected_schema = Arc::new(Schema::new_with_metadata(
                owning_schema.fields().clone(),
                expected_metadata,
            ));
            assert_eq!(schema, expected_schema);
            let state = FixtureSchemaFetchState::default();
            let reused = cached_deferred_schema_for_adapter(
                &reloaded,
                &canonical_fqn,
                Some((&canonical_fqn, owner_adapter)),
                owner_adapter,
                &state,
            )
            .unwrap();
            assert_eq!(reused, schema);
            assert!(
                cached_deferred_schema_for_adapter(
                    &reloaded,
                    &canonical_fqn,
                    Some((&canonical_fqn, owner_adapter)),
                    fixture_adapter,
                    &state,
                )
                .is_none()
            );
            let rows: Vec<BTreeMap<String, YmlValue>> =
                dbt_yaml::from_str("- {id: '001'}").unwrap();
            let sql = create_values(
                &schema,
                &rows,
                owner_adapter,
                &DefaultTypeOps::new(owner_adapter),
                None,
                "s",
                true,
            )
            .unwrap();
            let cast = if owner_adapter == AdapterType::Snowflake {
                "TRY_CAST"
            } else {
                "CAST"
            };
            let type_ops = DefaultTypeOps::new(owner_adapter);
            let expected = format!("{cast}('001' AS text) AS {}", type_ops.format_ident("id"));
            assert_contains!(sql, expected.as_str());
        }
    }

    #[dbt_runtime::test]
    async fn default_fixture_refresh_updates_cached_schema() {
        assert_eq!(
            given_fixture_schema_fetch_policy(true, false, false, true),
            Some(FixtureSchemaCachePolicy::Refresh)
        );

        let cached_schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let state = FixtureSchemaFetchState {
            cached_default_schema: parking_lot::RwLock::new(Some(cached_schema)),
            ..Default::default()
        };
        fetch_adapter_fixture_schema(
            &state,
            AdapterType::Bigquery,
            AdapterType::Snowflake,
            Some(AdapterType::Snowflake),
            || None,
            |_| async { Ok(Arc::new(Schema::empty())) },
        )
        .await
        .unwrap();
        assert_eq!(
            state
                .cached_default_schema
                .read()
                .as_ref()
                .unwrap()
                .field(0)
                .data_type(),
            &DataType::Int64
        );

        fetch_adapter_fixture_schema(
            &state,
            AdapterType::Snowflake,
            AdapterType::Snowflake,
            Some(AdapterType::Snowflake),
            || None,
            |_| async {
                Ok(Arc::new(Schema::new(vec![Field::new(
                    "id",
                    DataType::Utf8,
                    false,
                )])))
            },
        )
        .await
        .unwrap();
        assert_eq!(
            state
                .cached_default_schema
                .read()
                .as_ref()
                .unwrap()
                .field(0)
                .data_type(),
            &DataType::Utf8
        );
    }

    #[dbt_runtime::test]
    async fn adapter_scoped_fixture_fetches_coalesce_and_report_metrics() {
        let state = FixtureSchemaFetchState::default();
        let schema_state = UnitTestSchemaState::default();
        let schema_cache = dbt_schema_store::mock_store::MockSchemaStore::new();
        let canonical_fqn = CanonicalFqn::default();
        let fetch_count = AtomicUsize::new(0);
        let first = coordinate_adapter_fixture_schema_fetch(
            &state,
            &schema_state,
            &schema_cache,
            AdapterType::Snowflake,
            AdapterType::Snowflake,
            Some(AdapterType::Snowflake),
            &canonical_fqn,
            || None,
            |_| async {
                fetch_count.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
                Ok(Arc::new(Schema::new(vec![Field::new(
                    "id",
                    DataType::Int64,
                    false,
                )])))
            },
        );
        let second = coordinate_adapter_fixture_schema_fetch(
            &state,
            &schema_state,
            &schema_cache,
            AdapterType::Snowflake,
            AdapterType::Snowflake,
            Some(AdapterType::Snowflake),
            &canonical_fqn,
            || None,
            |_| async {
                fetch_count.fetch_add(1, Ordering::Relaxed);
                Ok(Arc::new(Schema::empty()))
            },
        );
        let (first, second) = tokio::join!(first, second);

        assert_eq!(fetch_count.load(Ordering::Relaxed), 1);
        assert_eq!(first.unwrap().field(0).name(), "id");
        assert_eq!(second.unwrap().field(0).name(), "id");
        let stats = schema_state.stats_snapshot();
        assert_eq!(stats.fixture_requests, 2);
        assert_eq!(stats.fixture_owners, 1);
        assert_eq!(stats.fixture_coalesced, 1);
    }

    #[dbt_runtime::test]
    async fn same_adapter_fixture_fetch_reads_latest_schema() {
        let state = FixtureSchemaFetchState::default();
        let schema_state = UnitTestSchemaState::default();
        let schema_cache = dbt_schema_store::mock_store::MockSchemaStore::new();
        let canonical_fqn = CanonicalFqn::default();
        let latest_schema: parking_lot::RwLock<Option<SchemaRef>> = parking_lot::RwLock::new(None);
        let fetch_count = AtomicUsize::new(0);

        let first = coordinate_adapter_fixture_schema_fetch(
            &state,
            &schema_state,
            &schema_cache,
            AdapterType::Snowflake,
            AdapterType::Snowflake,
            Some(AdapterType::Snowflake),
            &canonical_fqn,
            || {
                latest_schema
                    .read()
                    .clone()
                    .map(|schema| (AdapterType::Snowflake, schema))
            },
            |_| async {
                fetch_count.fetch_add(1, Ordering::Relaxed);
                Ok(Arc::new(Schema::new(vec![Field::new(
                    "id",
                    DataType::Int64,
                    false,
                )])))
            },
        )
        .await
        .unwrap();

        *latest_schema.write() = Some(Arc::new(Schema::new(vec![Field::new(
            "id",
            DataType::Utf8,
            false,
        )])));

        let second = coordinate_adapter_fixture_schema_fetch(
            &state,
            &schema_state,
            &schema_cache,
            AdapterType::Snowflake,
            AdapterType::Snowflake,
            Some(AdapterType::Snowflake),
            &canonical_fqn,
            || {
                latest_schema
                    .read()
                    .clone()
                    .map(|schema| (AdapterType::Snowflake, schema))
            },
            |_| async {
                fetch_count.fetch_add(1, Ordering::Relaxed);
                Ok(Arc::new(Schema::empty()))
            },
        )
        .await
        .unwrap();

        assert_eq!(fetch_count.load(Ordering::Relaxed), 1);
        assert_eq!(first.field(0).data_type(), &DataType::Int64);
        assert_eq!(second.field(0).data_type(), &DataType::Utf8);
        let stats = schema_state.stats_snapshot();
        assert_eq!(stats.fixture_requests, 2);
        assert_eq!(stats.fixture_owners, 1);
        assert_eq!(stats.fixture_coalesced, 1);
    }

    #[dbt_runtime::test]
    async fn repeated_adapter_fixture_fetch_keeps_producer_schema() {
        async fn fetch(data_type: DataType) -> FsResult<SchemaRef> {
            Ok(Arc::new(Schema::new(vec![Field::new(
                "id", data_type, false,
            )])))
        }

        let state = FixtureSchemaFetchState::default();
        let snowflake = fetch_adapter_fixture_schema(
            &state,
            AdapterType::Snowflake,
            AdapterType::Snowflake,
            Some(AdapterType::Snowflake),
            || None,
            |_| fetch(DataType::Int64),
        )
        .await
        .unwrap();
        let bigquery = fetch_adapter_fixture_schema(
            &state,
            AdapterType::Bigquery,
            AdapterType::Snowflake,
            Some(AdapterType::Snowflake),
            || None,
            |_| fetch(DataType::Utf8),
        )
        .await
        .unwrap();
        let repeated_snowflake = fetch_adapter_fixture_schema(
            &state,
            AdapterType::Snowflake,
            AdapterType::Snowflake,
            Some(AdapterType::Snowflake),
            || Some((AdapterType::Snowflake, Arc::clone(&bigquery))),
            |_| fetch(DataType::Null),
        )
        .await
        .unwrap();

        assert_eq!(snowflake.field(0).data_type(), &DataType::Int64);
        assert_eq!(bigquery.field(0).data_type(), &DataType::Utf8);
        assert_eq!(repeated_snowflake.field(0).data_type(), &DataType::Int64);
    }

    #[dbt_runtime::test]
    async fn concurrent_adapter_fixture_fetches_keep_their_schema() {
        async fn fetch(data_type: DataType) -> FsResult<SchemaRef> {
            tokio::task::yield_now().await;
            Ok(Arc::new(Schema::new(vec![Field::new(
                "id", data_type, false,
            )])))
        }

        let canonical_fqn = CanonicalFqn::default();
        let fetch_state = FixtureSchemaFetchState::default();
        let snowflake = fetch_adapter_fixture_schema(
            &fetch_state,
            AdapterType::Snowflake,
            AdapterType::Snowflake,
            Some(AdapterType::Snowflake),
            || None,
            |_| fetch(DataType::Int64),
        );
        let bigquery = fetch_adapter_fixture_schema(
            &fetch_state,
            AdapterType::Bigquery,
            AdapterType::Snowflake,
            Some(AdapterType::Snowflake),
            || None,
            |_| fetch(DataType::Utf8),
        );
        let (snowflake, bigquery) = tokio::join!(snowflake, bigquery);

        let mut schemas = FetchedRelationSchemas::new();
        schemas.insert(
            (
                AdapterType::Snowflake,
                UnitTestSchemaTarget::GivenUpstream,
                canonical_fqn.clone(),
            ),
            snowflake.unwrap(),
        );
        schemas.insert(
            (
                AdapterType::Bigquery,
                UnitTestSchemaTarget::GivenUpstream,
                canonical_fqn.clone(),
            ),
            bigquery.unwrap(),
        );
        assert_eq!(
            fetched_relation_schema(
                &schemas,
                AdapterType::Snowflake,
                UnitTestSchemaTarget::GivenUpstream,
                &canonical_fqn,
            )
            .unwrap()
            .field(0)
            .data_type(),
            &DataType::Int64
        );
        assert_eq!(
            fetched_relation_schema(
                &schemas,
                AdapterType::Bigquery,
                UnitTestSchemaTarget::GivenUpstream,
                &canonical_fqn,
            )
            .unwrap()
            .field(0)
            .data_type(),
            &DataType::Utf8
        );
    }

    #[test]
    fn schema_policy_preserves_old_mixed_recordings() {
        let dir = tempfile::tempdir().unwrap();
        for (legacy, current, override_value, compiled, preserve) in [
            (false, false, None, false, true),
            (false, false, Some(false), false, true),
            (false, false, Some(true), false, true),
            (true, false, None, false, true),
            (true, false, Some(false), true, true),
            (true, false, Some(true), false, true),
            (false, true, None, false, false),
            (false, true, Some(false), true, false),
            (false, true, Some(true), true, false),
            (true, true, Some(true), true, false),
        ] {
            let path = dir
                .path()
                .join(format!("{legacy}-{current}-{override_value:?}"));
            stdfs::create_dir_all(&path).unwrap();
            if legacy {
                stdfs::write(path.join(COMPILED_INCREMENTAL_SCHEMA_MARKER), b"1\n").unwrap();
            }
            if current {
                stdfs::write(path.join(UNIT_TEST_SCHEMA_PROBE_MARKER), b"1\n").unwrap();
            }
            assert_eq!(
                schema_policy_for_recording(override_value, Some((&path, false))).unwrap(),
                UnitTestSchemaPolicy {
                    use_compiled_incremental: compiled,
                    preserve_recorded_probe_sql: preserve,
                    // None of these recordings probed SQL givens as fixtures.
                    use_sql_fixtures: false,
                },
            );
        }
    }

    #[test]
    fn schema_policy_sql_fixture_marker_is_independent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        // A v2 recording made before SQL-fixture probing keeps physical probes.
        stdfs::write(path.join(UNIT_TEST_SCHEMA_PROBE_MARKER), b"1\n").unwrap();
        assert!(
            !schema_policy_for_recording(None, Some((path, false)))
                .unwrap()
                .use_sql_fixtures
        );
        let recorded = schema_policy_for_recording(None, Some((path, true))).unwrap();
        assert!(recorded.use_sql_fixtures);
        assert!(path.join(SQL_FIXTURE_SCHEMA_MARKER).is_file());
        assert!(
            schema_policy_for_recording(None, Some((path, false)))
                .unwrap()
                .use_sql_fixtures
        );
        assert!(
            schema_policy_for_recording(None, None)
                .unwrap()
                .use_sql_fixtures
        );
    }

    #[test]
    fn schema_policy_versions_all_new_recordings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recording");
        let policy = schema_policy_for_recording(None, Some((&path, true))).unwrap();
        assert!(!policy.preserve_recorded_probe_sql);
        assert!(path.join(UNIT_TEST_SCHEMA_PROBE_MARKER).is_file());
        assert!(path.join(SQL_FIXTURE_SCHEMA_MARKER).is_file());
        assert!(!path.join(COMPILED_INCREMENTAL_SCHEMA_MARKER).exists());
        for override_value in [None, Some(false), Some(true)] {
            let recorded =
                schema_policy_for_recording(override_value, Some((&path, true))).unwrap();
            let replayed =
                schema_policy_for_recording(override_value, Some((&path, false))).unwrap();
            assert_eq!(recorded, replayed);
            assert_eq!(
                recorded,
                schema_policy_for_recording(override_value, None).unwrap()
            );
        }
    }

    /// The warehouse probe rewrites only some givens (SQL fixtures), so a
    /// rewritten name must not corrupt a longer, unrewritten relation name.
    #[test]
    fn schema_probe_partial_rewrite_keeps_prefix_colliding_relations() {
        let type_ops = DefaultTypeOps::new(AdapterType::Snowflake);
        for (sql_given, dict_given) in [
            ("ANALYTICS.DBT.ORDERS", "ANALYTICS.DBT.ORDERS_DAILY"),
            ("DB.S.T", "OTHERDB.S.T"),
            ("\"DB\".\"S\".\"T\"", "\"OTHERDB\".\"S\".\"T\""),
        ] {
            let model_sql = format!("select * from {dict_given} join {sql_given} using (id)");
            let targets = vec![(sql_given.to_string(), "select 1 as id".to_string())];
            let probe = build_unit_test_schema_probe(
                AdapterType::Snowflake,
                &type_ops,
                &model_sql,
                &targets,
                false,
            );
            let cte_name = create_cte_name_from_fqn(AdapterType::Snowflake, &type_ops, sql_given);
            assert!(
                probe
                    .schema_sql
                    .contains(&format!("from {dict_given} join")),
                "{}",
                probe.schema_sql
            );
            assert!(
                probe.schema_sql.contains(&format!("join {cte_name} using")),
                "{}",
                probe.schema_sql
            );
            assert_eq!(probe.ctes.matches(" as (").count(), 1, "{}", probe.ctes);
        }
    }

    #[test]
    fn whole_relation_name_replacement_respects_boundaries() {
        let replace =
            |sql: &str| replace_whole_relation_name(AdapterType::Snowflake, sql, "DB.S.T", "CTE");
        assert_eq!(replace("from DB.S.T"), "from CTE");
        assert_eq!(replace("from DB.S.T, DB.S.T"), "from CTE, CTE");
        assert_eq!(replace("(DB.S.T)"), "(CTE)");
        assert_eq!(
            replace("select DB.S.T.id from DB.S.T"),
            "select CTE.id from CTE"
        );
        assert_eq!(replace("from DB.S.T_DAILY"), "from DB.S.T_DAILY");
        assert_eq!(replace("from OTHERDB.S.T"), "from OTHERDB.S.T");
        assert_eq!(replace("from X.DB.S.T"), "from X.DB.S.T");
        // Quoted names delimit themselves, so only a qualifying `.` blocks them.
        let quoted = |sql: &str| {
            replace_whole_relation_name(AdapterType::Snowflake, sql, "\"DB\".\"S\".\"T\"", "CTE")
        };
        assert_eq!(quoted("from\"DB\".\"S\".\"T\""), "from CTE");
        assert_eq!(quoted("\"DB\".\"S\".\"T\"as x"), "CTE as x");
        assert_eq!(quoted("from\"DB\".\"S\".\"T\"as x"), "from CTE as x");
        assert_eq!(
            quoted("from \"X\".\"DB\".\"S\".\"T\""),
            "from \"X\".\"DB\".\"S\".\"T\""
        );
        // String literals and SQL comments must never be rewritten, and dialect
        // string/comment forms with apostrophes must not suppress later rewrites.
        assert_eq!(
            replace("select 'DB.S.T', 'it''s DB.S.T' from DB.S.T"),
            "select 'DB.S.T', 'it''s DB.S.T' from CTE"
        );
        assert_eq!(
            replace("-- read DB.S.T\n/* also DB.S.T */ select * from DB.S.T"),
            "-- read DB.S.T\n/* also DB.S.T */ select * from CTE"
        );
        // Snowflake: backslash-escaped quotes, dollar-quoted strings, // comments, UTF-8.
        assert_eq!(
            replace(
                "select 'O\\'Brien', 'café O\\'Brien DB.S.T', $$O'Brien DB.S.T$$ // DB.S.T\nfrom DB.S.T"
            ),
            "select 'O\\'Brien', 'café O\\'Brien DB.S.T', $$O'Brien DB.S.T$$ // DB.S.T\nfrom CTE"
        );
        // BigQuery: triple-quoted strings, backslash escapes, double-quoted strings, # comments.
        assert_eq!(
            replace_whole_relation_name(
                AdapterType::Bigquery,
                "select '''O\\'Brien `p`.`d`.`t`''', \"don't `p`.`d`.`t`\" # `p`.`d`.`t`\nfrom `p`.`d`.`t`",
                "`p`.`d`.`t`",
                "CTE",
            ),
            "select '''O\\'Brien `p`.`d`.`t`''', \"don't `p`.`d`.`t`\" # `p`.`d`.`t`\nfrom CTE"
        );
        // Databricks and Spark: backslash escapes in single- and double-quoted strings.
        for adapter in [AdapterType::Databricks, AdapterType::Spark] {
            assert_eq!(
                replace_whole_relation_name(
                    adapter,
                    "select 'O\\'Brien', 'a\\\\\\'b `c`.`s`.`t`', \"don't `c`.`s`.`t`\" from `c`.`s`.`t`",
                    "`c`.`s`.`t`",
                    "CTE",
                ),
                "select 'O\\'Brien', 'a\\\\\\'b `c`.`s`.`t`', \"don't `c`.`s`.`t`\" from CTE",
                "adapter={adapter:?}"
            );
        }
        // DuckDB / Postgres: E'...' escaped strings and $tag$...$tag$ dollar-quoted strings.
        for adapter in [AdapterType::DuckDB, AdapterType::Postgres] {
            assert_eq!(
                replace_whole_relation_name(
                    adapter,
                    "select e'O\\'Brien DB.S.T', $$O'Brien DB.S.T$$, $q$don't DB.S.T$q$ from DB.S.T",
                    "DB.S.T",
                    "CTE",
                ),
                "select e'O\\'Brien DB.S.T', $$O'Brien DB.S.T$$, $q$don't DB.S.T$q$ from CTE",
                "adapter={adapter:?}"
            );
        }
    }

    #[test]
    fn ephemeral_and_single_part_relations_use_token_aware_replacement() {
        let sf_ops = DefaultTypeOps::new(AdapterType::Snowflake);
        let rewritten = replace_subquery_refs_with_cte_names(
            AdapterType::Snowflake,
            &sf_ops,
            "select '__dbt__cte__stg_ephem' as tag, my___dbt__cte__stg_ephem, id from __dbt__cte__stg_ephem"
                .to_string(),
            &[(
                "__dbt__cte__stg_ephem".to_string(),
                "select 1 as id".to_string(),
            )],
        );
        assert_eq!(
            rewritten,
            "select '__dbt__cte__stg_ephem' as tag, my___dbt__cte__stg_ephem, id from \"__dbt__cte__stg_ephem\""
        );

        let pg_ops = DefaultTypeOps::new(AdapterType::Postgres);
        let single_part = replace_subquery_refs_with_cte_names(
            AdapterType::Postgres,
            &pg_ops,
            "select 'orders' as kind, u.orders from orders join users u on u.id = orders.id"
                .to_string(),
            &[("orders".to_string(), "select 1 as id".to_string())],
        );
        assert_eq!(
            single_part,
            "select 'orders' as kind, u.orders from orders join users u on u.id = orders.id"
        );
        let single_part_quoted = replace_whole_relation_name(
            AdapterType::Postgres,
            "select 'orders' as kind, u.orders from orders join users u on u.id = orders.id",
            "orders",
            "cte_orders",
        );
        assert_eq!(
            single_part_quoted,
            "select 'orders' as kind, u.orders from cte_orders join users u on u.id = cte_orders.id"
        );
    }

    #[test]
    fn format_unit_test_subquery_preserves_closing_paren_after_escaped_strings_and_comments() {
        for (adapter, body) in [
            (
                AdapterType::Databricks,
                "select 'O\\'Brien' as v -- fixture comment",
            ),
            (
                AdapterType::Spark,
                "select 'O\\'Brien' as v -- fixture comment",
            ),
            (
                AdapterType::DuckDB,
                "select e'O\\'Brien' as v -- fixture comment",
            ),
        ] {
            let formatted = format_unit_test_subquery(adapter, "cte_t", body, false);
            assert!(
                formatted.ends_with("\n)"),
                "expected newline before closing paren for {adapter:?}, got: {formatted:?}"
            );
        }
    }

    #[test]
    fn expected_columns_call_handles_motherduck_and_fabric_sql_fixtures() {
        let md_ops = DefaultTypeOps::new(AdapterType::MotherDuck);
        let md_probe = build_unit_test_schema_probe(
            AdapterType::MotherDuck,
            &md_ops,
            "select id from \"db\".\"main\".\"stg_input\"",
            &[(
                "\"db\".\"main\".\"stg_input\"".to_string(),
                "select 1 as id".to_string(),
            )],
            false,
        );
        let md_call = build_expected_columns_call(
            AdapterType::MotherDuck,
            md_probe.schema_sql,
            Some(md_probe.ctes),
            false,
        );
        assert!(md_call.select_sql_header.is_none());
        assert!(md_call.sql.starts_with("WITH "), "{}", md_call.sql);

        let fabric_ops = DefaultTypeOps::new(AdapterType::Fabric);
        let fabric_probe = build_unit_test_schema_probe(
            AdapterType::Fabric,
            &fabric_ops,
            "select id from \"db\".\"dbo\".\"stg_input\";",
            &[(
                "\"db\".\"dbo\".\"stg_input\"".to_string(),
                "select 1 as id".to_string(),
            )],
            false,
        );
        let fabric_call = build_expected_columns_call(
            AdapterType::Fabric,
            fabric_probe.schema_sql,
            Some(fabric_probe.ctes),
            false,
        );
        assert!(fabric_call.select_sql_header.is_none());
        assert_eq!(fabric_call.sql.to_lowercase().matches("with ").count(), 1);
        assert!(
            fabric_call.sql.contains(", __dbt_sbq_tmp as ("),
            "{}",
            fabric_call.sql
        );

        let fabric_with_cte_probe = build_unit_test_schema_probe(
            AdapterType::Fabric,
            &fabric_ops,
            "WITH helper AS (SELECT id FROM \"db\".\"dbo\".\"stg_input\") -- trailing comment\nSELECT id FROM helper",
            &[(
                "\"db\".\"dbo\".\"stg_input\"".to_string(),
                "select 1 as id".to_string(),
            )],
            false,
        );
        let fabric_cte_call = build_expected_columns_call(
            AdapterType::Fabric,
            fabric_with_cte_probe.schema_sql,
            Some(fabric_with_cte_probe.ctes),
            false,
        );
        assert_eq!(
            fabric_cte_call.sql.to_lowercase().matches("with ").count(),
            1,
            "{}",
            fabric_cte_call.sql
        );
        assert!(
            fabric_cte_call.sql.contains("helper AS (SELECT id FROM"),
            "{}",
            fabric_cte_call.sql
        );
        sqlparser::parser::Parser::parse_sql(
            sqlparser_dialect_for(AdapterType::Fabric),
            &fabric_cte_call.sql,
        )
        .unwrap_or_else(|e| {
            panic!(
                "Fabric CTE SQL failed to parse: {e}\n{}",
                fabric_cte_call.sql
            )
        });
    }

    #[test]
    fn query_schema_fallback_preserves_ephemeral_replay_protocol() {
        use schemas::profiles::Execute;

        for (ephemeral, execute, replay, mantle, expected) in [
            (true, Execute::Remote, true, true, false),
            (true, Execute::Sidecar, true, true, false),
            (false, Execute::Sidecar, true, true, false),
            (true, Execute::Remote, true, false, true),
            (true, Execute::Sidecar, true, false, true),
            (true, Execute::Remote, false, false, true),
            (true, Execute::Sidecar, false, false, true),
            (false, Execute::Remote, false, false, false),
            (false, Execute::Sidecar, false, false, true),
        ] {
            assert_eq!(
                should_use_query_schema_fallback(ephemeral, execute, replay, mantle),
                expected,
                "ephemeral={ephemeral}, execute={execute:?}, replay={replay}, mantle={mantle}"
            );
        }
    }

    #[test]
    fn schema_probe_preserves_model_cte_scope_and_comments() {
        for adapter in [
            AdapterType::Snowflake,
            AdapterType::Bigquery,
            AdapterType::DuckDB,
        ] {
            let type_ops = DefaultTypeOps::new(adapter);
            for suffix in ["", ";", ";;", " -- model comment", "; -- model comment"] {
                let sql = format!(
                    "WITH staged AS (SELECT * FROM raw.events) SELECT id FROM staged{suffix}"
                );
                let probe = build_unit_test_schema_probe(
                    adapter,
                    &type_ops,
                    &sql,
                    &[(
                        "raw.events".to_string(),
                        "SELECT 1 AS id -- fixture comment".to_string(),
                    )],
                    false,
                );
                sqlparser::parser::Parser::parse_sql(
                    sqlparser_dialect_for(adapter),
                    &probe.query_sql,
                )
                .unwrap_or_else(|error| panic!("{adapter:?}: {error}: {}", probe.query_sql));
                let wrapped = format!(
                    "WITH {} SELECT * FROM (\n{}\n) AS probe WHERE false",
                    probe.ctes,
                    DefaultStmtSplitter
                        .strip_trailing_statement_terminator(&probe.schema_sql, adapter)
                );
                sqlparser::parser::Parser::parse_sql(sqlparser_dialect_for(adapter), &wrapped)
                    .expect("the warehouse header and wrapped model must remain valid SQL");
            }
        }
    }

    #[test]
    fn schema_probe_keeps_historical_sql_exactly() {
        let adapter = AdapterType::Snowflake;
        let type_ops = DefaultTypeOps::new(adapter);
        let model = "WITH staged AS (SELECT * FROM raw.events) SELECT id FROM staged; -- trailing";
        let fixture = "SELECT 1 AS id -- fixture comment";
        let probe = build_unit_test_schema_probe(
            adapter,
            &type_ops,
            model,
            &[("raw.events".to_string(), fixture.to_string())],
            true,
        );
        let name = create_cte_name_from_fqn(adapter, &type_ops, "raw.events");
        assert_eq!(probe.ctes, format!("{name} as ({fixture})"));
        assert_eq!(
            probe.schema_sql,
            format!("WITH staged AS (SELECT * FROM {name}) SELECT id FROM staged; -- trailing")
        );
        assert_eq!(
            probe.query_sql,
            format!(
                "WITH {} SELECT * FROM (\n{}\n) AS __dbt_schema_probe",
                probe.ctes,
                DefaultStmtSplitter.strip_trailing_statement_terminator(&probe.schema_sql, adapter)
            )
        );
    }

    /// With `preserve_recorded_probe_sql` (Mantle replay, old recordings), the
    /// local probe handed to `RenderTaskHooks::try_infer_unit_test_schema`
    /// used the historical `WITH <fixtures> <model>` text. A model with its
    /// own WITH clause yielded `WITH <fixtures> WITH <model ctes> ...`, which
    /// no dialect parses, so local schema inference failed with dbt0101
    /// "mismatched input 'WITH'" or, after a CTE with OVER (...), "mismatched
    /// input ')'" (dbt-labs/fs#18477). The local probe must nest the model
    /// instead, while the warehouse texts (`ctes`, `schema_sql`) stay as
    /// recorded.
    #[test]
    fn local_schema_probe_with_recorded_sql_nests_model_with_clause() {
        for adapter in [AdapterType::Snowflake, AdapterType::Bigquery] {
            let type_ops = DefaultTypeOps::new(adapter);
            let model = "WITH ranked AS (SELECT *, ROW_NUMBER() OVER (PARTITION BY id ORDER BY id DESC) AS rn FROM raw.events) SELECT id FROM ranked WHERE rn = 1";
            let fixture = "SELECT 1 AS id UNION ALL SELECT 2 AS id";
            let probe = build_unit_test_schema_probe(
                adapter,
                &type_ops,
                model,
                &[("raw.events".to_string(), fixture.to_string())],
                true,
            );
            let name = create_cte_name_from_fqn(adapter, &type_ops, "raw.events");
            assert_eq!(probe.ctes, format!("{name} as ({fixture})"), "{adapter:?}");
            assert_eq!(
                probe.query_sql,
                format!(
                    "WITH {} SELECT * FROM (\n{}\n) AS __dbt_schema_probe",
                    probe.ctes, probe.schema_sql
                ),
                "{adapter:?}"
            );
            sqlparser::parser::Parser::parse_sql(sqlparser_dialect_for(adapter), &probe.query_sql)
                .unwrap_or_else(|error| panic!("{adapter:?}: {error}: {}", probe.query_sql));
        }
    }

    #[test]
    fn configured_local_unit_test_uses_query_schema_fallback() {
        let mut unit_test = DbtUnitTest::default();
        unit_test.deprecated_config.compute = Some(ComputeArg::Sidecar);
        let effective_execute = effective_unit_test_execute(&unit_test, Execute::Remote);

        assert!(should_use_query_schema_fallback(
            false,
            effective_execute,
            false,
            false
        ));
    }

    #[test]
    fn test_parse_csv_rows_fills_missing_trailing_fields_with_null() {
        let rows = parse_csv_rows(b"id,name,note\n1,alpha\n")
            .expect("a short CSV record should match Python DictReader semantics");

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("note"), Some(&YmlValue::null()));
        assert_eq!(rows[0].len(), 3);
    }

    #[test]
    fn test_snowflake_unit_test_string_fixture_preserves_backslash_escapes() {
        let value = r#"{"Data":[{"Value":"[{\\"id\\":\\"128091\\"}]"}]}"#;
        let literal = yml_value_to_sql_literal(
            AdapterType::Snowflake,
            &DefaultTypeOps::new(AdapterType::Snowflake),
            YmlValue::string(value.to_string()),
            &DataType::Utf8,
        )
        .expect("Snowflake string fixture should render");

        assert_eq!(literal, format!("'{value}'"));
    }

    #[test]
    fn test_parse_csv_rows_preserves_non_empty_scalar_text_and_nulls_empty_cells() {
        let rows =
            parse_csv_rows(b"id,code,enabled,ratio,empty,quoted_empty\n1,000001,true,1.5,,\"\"\n")
                .expect("non-empty CSV cells should remain text and empty cells should be null");

        assert_eq!(rows.len(), 1);
        for (column, expected) in [
            ("id", "1"),
            ("code", "000001"),
            ("enabled", "true"),
            ("ratio", "1.5"),
        ] {
            assert_eq!(
                rows[0].get(column),
                Some(&YmlValue::string(expected.to_string()))
            );
        }
        assert_eq!(rows[0].get("empty"), Some(&YmlValue::null()));
        assert_eq!(rows[0].get("quoted_empty"), Some(&YmlValue::null()));
    }

    #[test]
    fn test_parse_csv_rows_rejects_fields_beyond_the_header() {
        let error = parse_csv_rows(b"id,name\n1,alpha,extra\n")
            .expect_err("an extra CSV field must not be silently discarded");

        assert_contains!(
            error.to_string(),
            "found record with 3 fields, but the previous record has 2 fields"
        );
    }

    /// Binds `value` as the `run_started_at` override and renders `template`,
    /// exercising the same path unit tests use.
    fn render_run_started_at_override(value: YmlValue, template: &str) -> String {
        assert!(
            dbt_runtime::is_pool_worker(),
            "Jinja must render on a dbt-runtime worker"
        );
        let mut raw_env = minijinja::Environment::new();
        minijinja_contrib::add_to_environment(&mut raw_env);
        let env = JinjaEnv::new(raw_env);

        let mut macros = BTreeMap::new();
        macros.insert("run_started_at".to_string(), value);

        let mut compile_context = OverlayMap::new(Value::from(BTreeMap::<String, Value>::new()));
        bind_override_macros(&macros, &mut compile_context, &env);

        env.render_str(template, &compile_context, &[])
            .expect("bound run_started_at override should render")
    }

    /// Regression test for https://github.com/dbt-labs/dbt-fusion/issues/12271:
    /// dbt-core lets `overrides.macros` freeze `run_started_at`, but unlike a
    /// real macro override it's accessed without `()`, so wrapping it as a
    /// callable stub broke `.strftime()`/`.astimezone()`.
    #[dbt_runtime::worker_test]
    fn test_run_started_at_override_binds_a_real_value_not_a_callable_stub() {
        let rendered = render_run_started_at_override(
            YmlValue::string(
                "{{ modules.datetime.datetime.strptime('2025-09-04 20:00:00', '%Y-%m-%d %H:%M:%S') }}"
                    .to_string(),
            ),
            "{{ run_started_at.strftime('%Y-%m-%d') }}",
        );
        assert_eq!(rendered, "2025-09-04");
    }

    // Unhappy paths: a non-datetime override must still bind as a plain value,
    // never a callable stub, so bare interpolation renders it. `.strftime()` on
    // these would error the same as it does in dbt-core.
    #[dbt_runtime::worker_test]
    fn test_run_started_at_override_plain_string_binds_as_value() {
        let rendered = render_run_started_at_override(
            YmlValue::string("2025-09-04 20:00:00".to_string()),
            "{{ run_started_at }}",
        );
        assert_eq!(rendered, "2025-09-04 20:00:00");
    }

    #[dbt_runtime::worker_test]
    fn test_run_started_at_override_non_datetime_expression_evaluates() {
        let rendered = render_run_started_at_override(
            YmlValue::string("{{ 'hello' }}".to_string()),
            "{{ run_started_at }}",
        );
        assert_eq!(rendered, "hello");
    }

    #[dbt_runtime::worker_test]
    fn test_run_started_at_override_non_string_binds_as_value() {
        let rendered =
            render_run_started_at_override(YmlValue::number(12345.into()), "{{ run_started_at }}");
        assert_eq!(rendered, "12345");
    }

    /// A package namespace that, like `DbtNamespace`, resolves macros only in
    /// `get_property` and dispatches to the `<package>.<macro>` template.
    #[derive(Debug)]
    struct PackageNamespace(&'static str);

    impl Object for PackageNamespace {
        fn get_property(
            self: &Arc<Self>,
            state: &State<'_, '_>,
            name: &str,
            _listeners: &[Rc<dyn RenderingEventListener>],
        ) -> Result<Value, minijinja::Error> {
            let template = format!("{}.{name}", self.0);
            if state.env().get_template(&template).is_err() {
                return Ok(Value::UNDEFINED);
            }
            Ok(Value::from_object(DispatchObject {
                macro_name: name.to_string(),
                package_name: Some(self.0.to_string()),
                strict: true,
                auto_execute: false,
                context: None,
            }))
        }
    }

    /// Binds one `overrides.macros` entry over a `my_project` package and renders
    /// `{{ my_project.pick_label() }}`, where `pick_label` calls `my_project.is_ci()`.
    fn render_package_macro_override(macro_name: &str, value: YmlValue) -> String {
        assert!(
            dbt_runtime::is_pool_worker(),
            "Jinja must render on a dbt-runtime worker"
        );
        let mut raw_env = minijinja::Environment::new();
        let pick_label = "{% macro pick_label() %}{% if my_project.is_ci() %}{{ return('ci') }}\
                          {% else %}{{ return('local') }}{% endif %}{% endmacro %}";
        for (name, source) in [
            (
                "my_project.is_ci",
                "{% macro is_ci() %}{{ return(false) }}{% endmacro %}",
            ),
            ("my_project.pick_label", pick_label),
            (
                "my_project.unused_macro",
                "{% macro unused_macro() %}{{ return('unused') }}{% endmacro %}",
            ),
        ] {
            raw_env
                .add_template(name, source)
                .expect("macro template should parse");
        }
        let env = JinjaEnv::new(raw_env);

        let macros = BTreeMap::from([(macro_name.to_string(), value)]);
        let mut compile_context = OverlayMap::new(Value::from(BTreeMap::from([(
            "my_project".to_string(),
            Value::from_object(PackageNamespace("my_project")),
        )])));
        bind_override_macros(&macros, &mut compile_context, &env);

        env.render_str("{{ my_project.pick_label() }}", &compile_context, &[])
            .expect("the package's other macros should stay callable")
    }

    /// Regression test for https://github.com/dbt-labs/dbt/issues/16477: overriding
    /// one package macro must keep the package's other macros callable, and they
    /// must see the override, as in dbt-core.
    #[dbt_runtime::worker_test]
    fn test_package_macro_override_is_seen_by_other_package_macros() {
        let rendered = render_package_macro_override("my_project.is_ci", YmlValue::bool(true));
        assert_eq!(rendered, "ci");
    }

    #[dbt_runtime::worker_test]
    fn test_package_macro_override_keeps_unrelated_package_macros() {
        let rendered = render_package_macro_override(
            "my_project.unused_macro",
            YmlValue::string("stub".to_string()),
        );
        assert_eq!(rendered, "local");
    }

    /// Binds the given `overrides.macros` entries over a `dbt` package namespace
    /// that exposes a `current_timestamp` macro (returning `REAL_DBT`), and a bare
    /// `current_timestamp` global (returning `REAL_BARE`), then renders both
    /// `{{ current_timestamp() }}` and `{{ dbt.current_timestamp() }}`. Returns
    /// `"<bare>|<dbt>"`.
    ///
    /// This mirrors the reported bug (https://github.com/dbt-labs/dbt/issues/17042):
    /// a unit-test macro override must apply to *both* the unprefixed and the
    /// `dbt.`-namespaced call of the same macro, as in dbt-core (dbt-core#9626).
    fn render_current_timestamp_override(overrides: &[(&str, YmlValue)]) -> String {
        assert!(
            dbt_runtime::is_pool_worker(),
            "Jinja must render on a dbt-runtime worker"
        );
        let mut raw_env = minijinja::Environment::new();
        minijinja_contrib::add_to_environment(&mut raw_env);
        raw_env
            .add_template(
                "dbt.current_timestamp",
                "{% macro current_timestamp() %}{{ return('REAL_DBT') }}{% endmacro %}",
            )
            .expect("dbt.current_timestamp template should parse");
        raw_env.add_global(
            "current_timestamp",
            MinijinjaValue::from_function(|_args: &[MinijinjaValue]| {
                Ok(MinijinjaValue::from("REAL_BARE"))
            }),
        );
        let env = JinjaEnv::new(raw_env);

        let macros: BTreeMap<String, YmlValue> = overrides
            .iter()
            .map(|(name, value)| (name.to_string(), value.clone()))
            .collect();
        let mut compile_context = OverlayMap::new(Value::from(BTreeMap::from([(
            "dbt".to_string(),
            Value::from_object(PackageNamespace("dbt")),
        )])));
        bind_override_macros(&macros, &mut compile_context, &env);

        env.render_str(
            "{{ current_timestamp() }}|{{ dbt.current_timestamp() }}",
            &compile_context,
            &[],
        )
        .expect("override render should not fail")
    }

    /// Regression test for https://github.com/dbt-labs/dbt/issues/17042: an
    /// unprefixed override of `current_timestamp` must also apply to
    /// `{{ dbt.current_timestamp() }}`, not just the bare call.
    #[dbt_runtime::worker_test]
    fn test_unprefixed_macro_override_applies_to_dbt_namespaced_call() {
        let rendered = render_current_timestamp_override(&[(
            "current_timestamp",
            YmlValue::string("OVERRIDE".to_string()),
        )]);
        assert_eq!(rendered, "OVERRIDE|OVERRIDE");
    }

    /// A `dbt.`-namespaced override must also apply to the unprefixed call, as in
    /// dbt-core (dbt-core#9626).
    #[dbt_runtime::worker_test]
    fn test_dbt_namespaced_macro_override_applies_to_unprefixed_call() {
        let rendered = render_current_timestamp_override(&[(
            "dbt.current_timestamp",
            YmlValue::string("OVERRIDE".to_string()),
        )]);
        assert_eq!(rendered, "OVERRIDE|OVERRIDE");
    }

    /// When both spellings are overridden, the unprefixed (global) value wins for
    /// both calls, matching dbt-core (dbt-core#9626).
    #[dbt_runtime::worker_test]
    fn test_unprefixed_macro_override_wins_over_dbt_namespaced() {
        let rendered = render_current_timestamp_override(&[
            ("current_timestamp", YmlValue::string("GLOBAL".to_string())),
            ("dbt.current_timestamp", YmlValue::string("NS".to_string())),
        ]);
        assert_eq!(rendered, "GLOBAL|GLOBAL");
    }

    #[test]
    fn test_create_cte_name_from_fqn_with_bigquery_backticks() {
        let adapter_type = AdapterType::Bigquery;
        let fqn = "`project.dataset.table`";
        let result =
            create_cte_name_from_fqn(adapter_type, &DefaultTypeOps::new(adapter_type), fqn);
        assert_eq!(result, "project_dataset_table");
    }

    #[test]
    fn test_create_cte_name_from_fqn_with_bigquery_quoted_fqn() {
        let adapter_type = AdapterType::Bigquery;
        let fqn = "`my-gcp-project`.`my_schema`.`na_unit_test__my_model_expect`";
        let result =
            create_cte_name_from_fqn(adapter_type, &DefaultTypeOps::new(adapter_type), fqn);
        assert_eq!(
            result,
            "`my-gcp-project_my_schema_na_unit_test__my_model_expect`"
        );
    }

    #[test]
    fn test_create_cte_name_from_fqn_with_snowflake_quotes() {
        let adapter_type = AdapterType::Snowflake;
        let fqn = "database.schema.table";
        let result =
            create_cte_name_from_fqn(adapter_type, &DefaultTypeOps::new(adapter_type), fqn);
        assert_eq!(result, "\"database_schema_table\"");
    }

    /// `{%-` after a line comment strips the newline that ends it when the unit-test query is
    /// rendered; the closing parenthesis must still start a new line, also when the template
    /// itself ends in `-%}` or is followed by `TESTED_MODEL_END_MARKER`.
    #[test]
    fn test_unit_test_subquery_closes_after_comment_before_jinja_whitespace_control() {
        let env = minijinja::Environment::new();
        for template in [
            "select 1\n-- note\n{%- if x %}\n  limit 0\n{% endif %}",
            "select 1\n-- note\n{%- if x %}\n  limit 0\n{% endif -%}",
            "select 1\n-- note\n{%- if x %}\n  limit 0\n{% endif -%}\n",
        ] {
            let formatted = format_unit_test_subquery(AdapterType::Bigquery, "cte", template, true);
            let rendered = env
                .render_str(
                    &format!("WITH {formatted} SELECT * FROM cte"),
                    minijinja::context! { x => false },
                    &[],
                )
                .unwrap();
            assert_eq!(
                rendered, "WITH \tcte as (select 1\n-- note\n) SELECT * FROM cte",
                "{template}"
            );
            sqlparser::parser::Parser::parse_sql(
                &sqlparser::dialect::BigQueryDialect {},
                &rendered,
            )
            .expect("rendered unit test CTE should parse cleanly");

            // Exact path used for the tested model in `render_unit_test`, where
            // `TESTED_MODEL_END_MARKER` sits between the model template and `)`.
            let marked = format_unit_test_subquery(
                AdapterType::Bigquery,
                "cte",
                &format!("{template}{TESTED_MODEL_END_MARKER}"),
                true,
            );
            let rendered_marked = env
                .render_str(
                    &format!("WITH {marked} SELECT * FROM cte"),
                    minijinja::context! { x => false },
                    &[],
                )
                .unwrap();
            let stripped = strip_tested_model_terminator(rendered_marked, AdapterType::Bigquery);
            assert_eq!(
                stripped, "WITH \tcte as (select 1\n-- note\n) SELECT * FROM cte",
                "marked {template}"
            );
        }

        // Exact shapes of models ending in inline/standalone `--` comments separated from
        // `{%- if dry_run %}` by blank or whitespace-only lines.
        for template in [
            "select distinct session_id\nfrom t\nwhere coalesce(user_email, '') like '%@example.com' -- exclude test users\n\n{%- if dry_run %}\n  limit 0\n{% endif %}",
            "select subscription_id\nfrom t\nwhere not is_test\n  -- first comment\n  -- second comment\n  \n{%- if dry_run %}\n  limit 0\n{% endif %}",
        ] {
            let marked = format_unit_test_subquery(
                AdapterType::Bigquery,
                "`p_d_m_actual`",
                &format!("{template}{TESTED_MODEL_END_MARKER}"),
                true,
            );
            let rendered = env
                .render_str(
                    &format!("WITH {marked} SELECT * FROM `p_d_m_actual`"),
                    minijinja::context! { dry_run => false },
                    &[],
                )
                .unwrap();
            let stripped = strip_tested_model_terminator(rendered, AdapterType::Bigquery);
            assert!(
                stripped.ends_with("\n) SELECT * FROM `p_d_m_actual`"),
                "closing paren must sit on its own line: {stripped}"
            );
            sqlparser::parser::Parser::parse_sql(
                &sqlparser::dialect::BigQueryDialect {},
                &stripped,
            )
            .expect("rendered model CTE must remain valid SQL");
        }

        // Post-render guard in `strip_tested_model_terminator` also protects macro output
        // that renders a trailing line comment without whitespace control in the template.
        let rendered_from_macro = format!(
            "WITH \tcte as (select 1\n-- from macro{TESTED_MODEL_END_MARKER}) SELECT * FROM cte"
        );
        assert_eq!(
            strip_tested_model_terminator(rendered_from_macro, AdapterType::Bigquery),
            "WITH \tcte as (select 1\n-- from macro\n) SELECT * FROM cte"
        );

        // Template with an apostrophe inside a Jinja comment (preventing SQL tokenization
        // pre-render) still closes on a new line when followed by whitespace control.
        let jinja_apostrophe_template =
            "{# don't drop newline #}\nselect 1\n-- note\n{%- if x %}\n  limit 0\n{% endif %}";
        let formatted_apostrophe = format_unit_test_subquery(
            AdapterType::Bigquery,
            "cte",
            jinja_apostrophe_template,
            true,
        );
        let rendered_apostrophe = env
            .render_str(
                &format!("WITH {formatted_apostrophe} SELECT * FROM cte"),
                minijinja::context! { x => false },
                &[],
            )
            .unwrap();
        assert_eq!(
            rendered_apostrophe,
            "WITH \tcte as (\nselect 1\n-- note\n) SELECT * FROM cte"
        );

        // Dialect-specific tokenization of `{%-` (Postgres `CustomBinaryOperator("%-")`)
        // and `{#-` (DuckDB `Token::HashMinus`, Postgres `CustomBinaryOperator("#-")`).
        for (adapter, template) in [
            (
                AdapterType::Postgres,
                "select 1\n-- note\n{%- if x %}\n  limit 0\n{% endif %}",
            ),
            (AdapterType::Postgres, "select 1\n-- note\n{#- trailing #}"),
            (AdapterType::DuckDB, "select 1\n-- note\n{#- trailing #}"),
            (AdapterType::Snowflake, "select 1\n# note\n{{- '' }}"),
        ] {
            let formatted = format_unit_test_subquery(adapter, "cte", template, true);
            let rendered = env
                .render_str(
                    &format!("WITH {formatted} SELECT * FROM cte"),
                    minijinja::context! { x => false },
                    &[],
                )
                .unwrap();
            assert!(
                rendered.ends_with("\n) SELECT * FROM cte"),
                "adapter={adapter:?} template={template:?} rendered={rendered:?}"
            );
        }

        // No line comment before the whitespace control, comment only inside a string literal,
        // earlier header comment already terminated by an unstripped top-level newline before
        // SQL, trailing newline after `{% endif %}`, or already-rendered SQL: unchanged.
        for (template, rendered_later) in [
            ("select 1\n{%- if x %}\n  limit 0\n{% endif %}", true),
            (
                "select '-- not a comment\n{%- if x %}'\n{%- if x %}\n  limit 0\n{% endif %}",
                true,
            ),
            (
                "-- header comment\n{%- set k = 1 %}\nselect *\nfrom {{ ref('t') }}",
                true,
            ),
            (
                "select 1\n-- note\n{%- if x %}\n  limit 0\n{% endif %}\n",
                true,
            ),
            (
                "select 1\n-- note\n{%- if x %}\n  limit 0\n{% endif %}",
                false,
            ),
        ] {
            assert_eq!(
                format_unit_test_subquery(AdapterType::Bigquery, "cte", template, rendered_later),
                format!("\tcte as ({template})"),
                "template={template:?} rendered_later={rendered_later}"
            );
        }
    }

    #[test]
    fn fixture_token_offsets_follow_multibyte_text_and_line_breaks() {
        let sql = "select '\u{e9} P.D.T', t.id -- \u{1f600} P.D.T\r\nfrom P.D.T";
        assert_eq!(
            replace_subquery_refs_with_cte_names(
                AdapterType::DuckDB,
                &DefaultTypeOps::new(AdapterType::DuckDB),
                sql.to_string(),
                &[("P.D.T".to_string(), String::new())],
            ),
            "select '\u{e9} P.D.T', t.id -- \u{1f600} P.D.T\r\nfrom P_D_T AS T"
        );
    }

    #[test]
    fn fixture_aliases_follow_select_scopes() {
        let ops = DefaultTypeOps::new(AdapterType::DuckDB);
        let fixtures = [
            ("p.d.t".to_string(), String::new()),
            ("p.e.t".to_string(), String::new()),
        ];
        for (sql, expected) in [
            // With outer id = 11 and inner id = 22, both sums must be 33.
            (
                "select (select t.id + p.d.t.id from p.e.t t) from p.d.t",
                "select (select t.id + p_d_t.id from p_e_t t) from p_d_t",
            ),
            (
                "select t.id, (select t.id + p.d.t.id from p.e.t) from p.d.t",
                "select p_d_t.id, (select t.id + p_d_t.id from p_e_t AS t) from p_d_t",
            ),
            (
                "select (select t.id from (select 1) as other) from p.d.t",
                "select (select t.id from (select 1) as other) from p_d_t AS t",
            ),
            (
                "select p.d.t.id,p.e.t.id from p.d.t cross join p.e.t union all select t.id,t.id from p.d.t",
                "select p_d_t.id,p_e_t.id from p_d_t cross join p_e_t union all select t.id,t.id from p_d_t AS t",
            ),
            (
                "select p.d.t.id,p.e.t.id from p.d.t cross join p.e.t where exists(select t.id from p.d.t)",
                "select p_d_t.id,p_e_t.id from p_d_t cross join p_e_t where exists(select t.id from p_d_t AS t)",
            ),
            (
                "select (select 0 from p.e.t where false union all (select t.id)) from p.d.t",
                "select (select 0 from p_e_t where false union all (select t.id)) from p_d_t AS t",
            ),
            ("select t.id from p_d_t", "select t.id from p_d_t"),
            (
                "select t.id, to_json(p.d.t) from p.d.t",
                "select p_d_t.id, to_json(p_d_t) from p_d_t",
            ),
            (
                "select t, (select t.id + p.d.t.id from p.e.t t) from p.d.t",
                "select (SELECT t FROM (SELECT p_d_t.*) AS t) AS t, (select t.id + p_d_t.id from p_e_t t) from p_d_t",
            ),
            ("select p.d.t from p.d.t", "select p_d_t AS t from p_d_t"),
            (
                "select count(t.*) from p.d.t",
                "select count(t.*) from p_d_t AS t",
            ),
            (
                "select (select t.id + p.d.t.id from (p.e.t t cross join (select 1))) from p.d.t",
                "select (select t.id + p_d_t.id from (p_e_t t cross join (select 1))) from p_d_t",
            ),
        ] {
            assert_eq!(
                replace_subquery_refs_with_cte_names(
                    AdapterType::DuckDB,
                    &ops,
                    sql.to_string(),
                    &fixtures,
                ),
                expected,
                "{sql}"
            );
        }
    }

    #[test]
    fn fixture_aliases_preserve_bigquery_row_references() {
        let ops = DefaultTypeOps::new(AdapterType::Bigquery);
        let fixtures = [("`p`.`d`.`t`".to_string(), String::new())];
        for expr in ["t", "to_json_string(t)", "struct(t)", "t.*"] {
            assert_eq!(
                replace_subquery_refs_with_cte_names(
                    AdapterType::Bigquery,
                    &ops,
                    format!("select {expr} from `p`.`d`.`t`"),
                    &fixtures,
                ),
                format!("select {expr} from p_d_t AS `t`")
            );
        }
    }

    #[test]
    fn test_replace_fqn_keeping_implicit_alias() {
        let bq_type_ops = DefaultTypeOps::new(AdapterType::Bigquery);
        let sf_type_ops = DefaultTypeOps::new(AdapterType::Snowflake);

        // BigQuery unaliased FQN referenced by its implicit table alias (`record_type.id`).
        let bq_fqn = "`my-gcp-project`.`salesforce`.`record_type`";
        let bq_sql = format!(
            "WITH\n\t{bq_fqn} as (select '1' as id, 'Sales' as name),\n\
             \t`my-gcp-project`.`m`.`actual` as (\n\
             \t\tselect record_type.id, `record_type`.name\n\
             \t\tfrom {bq_fqn}\n\
             \t\twhere record_type.id is not null\n\
             \t)\nSELECT * FROM `my-gcp-project`.`m`.`actual`"
        );
        let bq_rewritten = replace_subquery_refs_with_cte_names(
            AdapterType::Bigquery,
            &bq_type_ops,
            bq_sql,
            &[
                (bq_fqn.to_string(), String::new()),
                ("`my-gcp-project`.`m`.`actual`".to_string(), String::new()),
            ],
        );
        assert!(
            bq_rewritten.contains("\t`my-gcp-project_salesforce_record_type` as (select"),
            "CTE definition itself must not get an alias: {bq_rewritten}"
        );
        assert!(
            bq_rewritten.contains(
                "from `my-gcp-project_salesforce_record_type` AS `record_type`\n\t\twhere"
            ),
            "unaliased table ref must keep implicit alias: {bq_rewritten}"
        );
        sqlparser::parser::Parser::parse_sql(
            &sqlparser::dialect::BigQueryDialect {},
            &bq_rewritten,
        )
        .expect("BigQuery rewritten SQL should parse cleanly");

        // Snowflake unaliased FQN referenced by its implicit table alias (`t.id` and `t.*`).
        assert_eq!(
            replace_subquery_refs_with_cte_names(
                AdapterType::Snowflake,
                &sf_type_ops,
                "select t.id from \"DB\".\"S\".\"T\" join other on other.id = t.id".to_string(),
                &[("\"DB\".\"S\".\"T\"".to_string(), String::new())],
            ),
            "select t.id from DB_S_T AS \"T\" join other on other.id = t.id"
        );
        assert_eq!(
            replace_subquery_refs_with_cte_names(
                AdapterType::Snowflake,
                &sf_type_ops,
                "select \"t\".id from \"db\".\"s\".\"t\" where \"t\".id = 1".to_string(),
                &[("\"db\".\"s\".\"t\"".to_string(), String::new())],
            ),
            "select \"t\".id from \"db_s_t\" AS \"t\" where \"t\".id = 1"
        );
        assert_eq!(
            replace_subquery_refs_with_cte_names(
                AdapterType::Snowflake,
                &sf_type_ops,
                "select t.* from DB.S.T where t.id = 1".to_string(),
                &[("DB.S.T".to_string(), String::new())],
            ),
            "select t.* from DB_S_T AS T where t.id = 1"
        );

        // DuckDB accepts both qualifiers in the same SELECT. AS T hides P_D_T.
        assert_eq!(
            replace_subquery_refs_with_cte_names(
                AdapterType::DuckDB,
                &DefaultTypeOps::new(AdapterType::DuckDB),
                "select t.id, P.D.T.id from P.D.T".to_string(),
                &[("P.D.T".to_string(), String::new())],
            ),
            "select t.id, T.id from P_D_T AS T"
        );

        // Explicit alias (with or without `AS`, or separated by a comment): unchanged.
        for (sql, expected) in [
            (
                format!(
                    "select record_type.id from {bq_fqn} as record_type where record_type.id = '1'"
                ),
                "select record_type.id from `my-gcp-project_salesforce_record_type` as record_type where record_type.id = '1'",
            ),
            (
                format!("select record_type.id from {bq_fqn} r where record_type.id = '1'"),
                "select record_type.id from `my-gcp-project_salesforce_record_type` r where record_type.id = '1'",
            ),
            (
                format!(
                    "select record_type.id from {bq_fqn} /* explicit */ r where record_type.id = '1'"
                ),
                "select record_type.id from `my-gcp-project_salesforce_record_type` /* explicit */ r where record_type.id = '1'",
            ),
        ] {
            assert_eq!(
                replace_subquery_refs_with_cte_names(
                    AdapterType::Bigquery,
                    &bq_type_ops,
                    sql,
                    &[(bq_fqn.to_string(), String::new())],
                ),
                expected
            );
        }

        // No qualifier usage in SQL (or qualifier only in string/comment, or full-FQN qualifier):
        // renders identically to plain CTE replacement so recorded SQL is unaffected.
        for (sql, expected) in [
            (
                format!("select id from {bq_fqn} where id = '1'"),
                "select id from `my-gcp-project_salesforce_record_type` where id = '1'",
            ),
            (
                format!("select 'record_type.id' as label -- record_type.name\nfrom {bq_fqn}"),
                "select 'record_type.id' as label -- record_type.name\nfrom `my-gcp-project_salesforce_record_type`",
            ),
            (
                format!("select {bq_fqn}.id from {bq_fqn}"),
                "select `my-gcp-project_salesforce_record_type`.id from `my-gcp-project_salesforce_record_type`",
            ),
        ] {
            assert_eq!(
                replace_subquery_refs_with_cte_names(
                    AdapterType::Bigquery,
                    &bq_type_ops,
                    sql,
                    &[(bq_fqn.to_string(), String::new())],
                ),
                expected
            );
        }

        // Clauses that attach directly to the table reference (`FOR SYSTEM_TIME`, `TABLESAMPLE`,
        // `PIVOT`, `AT`) are treated as aliased and keep the old rendering.
        for (adapter, type_ops, fqn, sql, expected) in [
            (
                AdapterType::Bigquery,
                &bq_type_ops as &dyn TypeOps,
                bq_fqn,
                format!(
                    "select record_type.id from {bq_fqn} FOR SYSTEM_TIME AS OF CURRENT_TIMESTAMP() where record_type.id = '1'"
                ),
                "select record_type.id from `my-gcp-project_salesforce_record_type` FOR SYSTEM_TIME AS OF CURRENT_TIMESTAMP() where record_type.id = '1'",
            ),
            (
                AdapterType::Bigquery,
                &bq_type_ops as &dyn TypeOps,
                bq_fqn,
                format!(
                    "select record_type.id from {bq_fqn} TABLESAMPLE SYSTEM (10 PERCENT) where record_type.id = '1'"
                ),
                "select record_type.id from `my-gcp-project_salesforce_record_type` TABLESAMPLE SYSTEM (10 PERCENT) where record_type.id = '1'",
            ),
            (
                AdapterType::Bigquery,
                &bq_type_ops as &dyn TypeOps,
                bq_fqn,
                format!(
                    "select record_type.id from {bq_fqn} PIVOT (sum(x) FOR k IN ('a')) where record_type.id = '1'"
                ),
                "select record_type.id from `my-gcp-project_salesforce_record_type` PIVOT (sum(x) FOR k IN ('a')) where record_type.id = '1'",
            ),
            (
                AdapterType::Snowflake,
                &sf_type_ops as &dyn TypeOps,
                "DB.S.T",
                "select t.id from DB.S.T AT (OFFSET => -60) where t.id = 1".to_string(),
                "select t.id from DB_S_T AT (OFFSET => -60) where t.id = 1",
            ),
        ] {
            assert_eq!(
                replace_subquery_refs_with_cte_names(
                    adapter,
                    type_ops,
                    sql,
                    &[(fqn.to_string(), String::new())],
                ),
                expected
            );
        }

        // Occurrences of `fqn` inside string literals and SQL comments are never rewritten,
        // while real table references still get the implicit alias when qualified.
        let sql_with_literals_and_comments = format!(
            "select '{bq_fqn}' as src, \"don't {bq_fqn}\" as d, record_type.id\n\
             -- {bq_fqn}\n\
             /* {bq_fqn} */ # {bq_fqn}\n\
             from {bq_fqn}\n\
             where record_type.id = '1'"
        );
        assert_eq!(
            replace_subquery_refs_with_cte_names(
                AdapterType::Bigquery,
                &bq_type_ops,
                sql_with_literals_and_comments,
                &[(bq_fqn.to_string(), String::new())],
            ),
            format!(
                "select '{bq_fqn}' as src, \"don't {bq_fqn}\" as d, record_type.id\n\
                 -- {bq_fqn}\n\
                 /* {bq_fqn} */ # {bq_fqn}\n\
                 from `my-gcp-project_salesforce_record_type` AS `record_type`\n\
                 where record_type.id = '1'"
            )
        );

        // Comma joins, subqueries, and comments between table ref and WHERE keep the alias;
        // longer identifiers with `fqn` as a prefix/suffix (including doubled-quote delimited
        // identifiers) are left untouched in both alias-preserving and plain replacement paths.
        assert_eq!(
            replace_subquery_refs_with_cte_names(
                AdapterType::Bigquery,
                &bq_type_ops,
                format!(
                    "select record_type.id from {bq_fqn} /* note */ where record_type.id in (select record_type.id from {bq_fqn})"
                ),
                &[(bq_fqn.to_string(), String::new())],
            ),
            "select record_type.id from `my-gcp-project_salesforce_record_type` AS `record_type` /* note */ where record_type.id in (select record_type.id from `my-gcp-project_salesforce_record_type` AS `record_type`)"
        );
        assert_eq!(
            replace_subquery_refs_with_cte_names(
                AdapterType::Snowflake,
                &sf_type_ops,
                "select t.id, \"DB.S.T\" from DB.S.T join DB.S.T_DAILY on DB.S.T_DAILY.id = t.id"
                    .to_string(),
                &[("DB.S.T".to_string(), String::new())],
            ),
            "select t.id, \"DB.S.T\" from DB_S_T AS T join DB.S.T_DAILY on DB.S.T_DAILY.id = t.id"
        );
        assert_eq!(
            replace_subquery_refs_with_cte_names(
                AdapterType::Snowflake,
                &sf_type_ops,
                "select t.id from \"DB\".\"S\".\"T\" join \"DB\".\"S\".\"T\"\"DAILY\" on \"DB\".\"S\".\"T\"\"DAILY\".id = t.id join \"OTHER\"\"DB\".\"S\".\"T\" o on o.id = t.id"
                    .to_string(),
                &[("\"DB\".\"S\".\"T\"".to_string(), String::new())],
            ),
            "select t.id from DB_S_T AS \"T\" join \"DB\".\"S\".\"T\"\"DAILY\" on \"DB\".\"S\".\"T\"\"DAILY\".id = t.id join \"OTHER\"\"DB\".\"S\".\"T\" o on o.id = t.id"
        );
        assert_eq!(
            replace_subquery_refs_with_cte_names(
                AdapterType::Bigquery,
                &bq_type_ops,
                format!(
                    "select record_type.id from {bq_fqn} join `my-gcp-project`.`salesforce`.`record_type``daily` d on d.id = record_type.id join `other``my-gcp-project`.`salesforce`.`record_type` o on o.id = record_type.id"
                ),
                &[(bq_fqn.to_string(), String::new())],
            ),
            "select record_type.id from `my-gcp-project_salesforce_record_type` AS `record_type` join `my-gcp-project`.`salesforce`.`record_type``daily` d on d.id = record_type.id join `other``my-gcp-project`.`salesforce`.`record_type` o on o.id = record_type.id"
        );
        // Single-part quoted FQN via `replace_whole_relation_name` also ignores partial quoted-ident overlaps.
        assert_eq!(
            replace_whole_relation_name(
                AdapterType::Snowflake,
                "select * from \"T\" join \"T\"\"DAILY\" d on d.id = 1 join \"OTHER\"\"T\" o on o.id = 1",
                "\"T\"",
                "CTE",
            ),
            "select * from CTE join \"T\"\"DAILY\" d on d.id = 1 join \"OTHER\"\"T\" o on o.id = 1"
        );
        assert_eq!(
            replace_whole_relation_name(
                AdapterType::Bigquery,
                "select * from `t` join `t``daily` d on d.id = 1 join `other``t` o on o.id = 1",
                "`t`",
                "CTE",
            ),
            "select * from CTE join `t``daily` d on d.id = 1 join `other``t` o on o.id = 1"
        );

        // Identifier-fusion space guards when quoted FQN has no surrounding whitespace.
        assert_eq!(
            replace_whole_relation_name(
                AdapterType::Snowflake,
                "from\"DB\".\"S\".\"T\"as x",
                "\"DB\".\"S\".\"T\"",
                "DB_S_T",
            ),
            "from DB_S_T as x"
        );
        assert_eq!(
            replace_subquery_refs_with_cte_names(
                AdapterType::Snowflake,
                &sf_type_ops,
                "select \"T\".id from\"DB\".\"S\".\"T\"where \"T\".id = 1".to_string(),
                &[("\"DB\".\"S\".\"T\"".to_string(), String::new())],
            ),
            "select \"T\".id from DB_S_T AS \"T\" where \"T\".id = 1"
        );
        assert_eq!(
            replace_subquery_refs_with_cte_names(
                AdapterType::Snowflake,
                &sf_type_ops,
                "select \"T\".id from\"DB\".\"S\".\"T\"as x where x.id = 1".to_string(),
                &[("\"DB\".\"S\".\"T\"".to_string(), String::new())],
            ),
            "select \"T\".id from DB_S_T as x where x.id = 1"
        );

        // Single-part and ephemeral names use token-aware replacement (never rewriting literals/comments).
        assert_eq!(
            replace_subquery_refs_with_cte_names(
                AdapterType::Snowflake,
                &sf_type_ops,
                "select '__dbt__cte__stg_ephem' as tag, my___dbt__cte__stg_ephem, id -- __dbt__cte__stg_ephem\nfrom __dbt__cte__stg_ephem".to_string(),
                &[("__dbt__cte__stg_ephem".to_string(), "select 1 as id".to_string())],
            ),
            "select '__dbt__cte__stg_ephem' as tag, my___dbt__cte__stg_ephem, id -- __dbt__cte__stg_ephem\nfrom \"__dbt__cte__stg_ephem\""
        );
        assert_eq!(
            replace_whole_relation_name(
                AdapterType::Postgres,
                "select 'orders' as kind, u.orders from orders join users u on u.id = orders.id",
                "orders",
                "cte_orders",
            ),
            "select 'orders' as kind, u.orders from cte_orders join users u on u.id = cte_orders.id"
        );

        // Spark backslash escapes, DuckDB nested comments, and additional post-table keywords (`ASOF`, `SEMI`).
        let spark_ops = DefaultTypeOps::new(AdapterType::Spark);
        assert_eq!(
            replace_subquery_refs_with_cte_names(
                AdapterType::Spark,
                &spark_ops,
                "select 'O\\'Brien', t.id from `cat`.`sch`.`t` semi join other on other.id = t.id"
                    .to_string(),
                &[("`cat`.`sch`.`t`".to_string(), String::new())],
            ),
            "select 'O\\'Brien', t.id from cat_sch_t AS `t` semi join other on other.id = t.id"
        );
        let duck_ops = DefaultTypeOps::new(AdapterType::DuckDB);
        assert_eq!(
            replace_subquery_refs_with_cte_names(
                AdapterType::DuckDB,
                &duck_ops,
                "select /* outer /* inner */ db.s.t */ t.id from db.s.t asof join rhs on t.ts >= rhs.ts"
                    .to_string(),
                &[("db.s.t".to_string(), String::new())],
            ),
            "select /* outer /* inner */ db.s.t */ t.id from db_s_t AS t asof join rhs on t.ts >= rhs.ts"
        );
    }

    #[test]
    fn test_unit_test_subquery_closes_after_trailing_line_comment() {
        let result = format_unit_test_subquery(
            AdapterType::Snowflake,
            "\"database_schema_model_actual\"",
            "SELECT 1\n-- trailing comment",
            true,
        );

        assert_eq!(
            result,
            "\t\"database_schema_model_actual\" as (SELECT 1\n-- trailing comment\n)"
        );

        let sql = format!("WITH {result} SELECT * FROM \"database_schema_model_actual\"");
        sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::SnowflakeDialect {}, &sql)
            .expect("unit test CTE should remain valid after a trailing line comment");
    }

    #[test]
    fn test_unit_test_subquery_preserves_existing_formatting() {
        for values in [
            "SELECT 1",
            "SELECT '-- not a comment'",
            "SELECT 1\n-- terminated comment\n",
        ] {
            assert_eq!(
                format_unit_test_subquery(
                    AdapterType::Snowflake,
                    "\"database_schema_model_actual\"",
                    values,
                    true,
                ),
                format!("\t\"database_schema_model_actual\" as ({values})")
            );
        }
    }

    /// The CTE for `body` after the marker is added, the query rendered (here a no-op) and the
    /// terminator stripped.
    fn tested_model_cte(body: &str) -> String {
        let marked = format_unit_test_subquery(
            AdapterType::Snowflake,
            "\"database_schema_model_actual\"",
            &format!("{body}{TESTED_MODEL_END_MARKER}"),
            true,
        );
        strip_tested_model_terminator(marked, AdapterType::Snowflake)
    }

    #[test]
    fn test_tested_model_without_terminator_is_unchanged() {
        for body in [
            "SELECT 1",
            "SELECT ';'",
            "SELECT 1\n-- trailing comment",
            "SELECT 1\n-- terminated comment\n",
        ] {
            assert_eq!(
                tested_model_cte(body),
                format_unit_test_subquery(
                    AdapterType::Snowflake,
                    "\"database_schema_model_actual\"",
                    body,
                    true,
                ),
                "{body:?}"
            );
        }
    }

    #[test]
    fn test_terminator_strip_keeps_the_rest_of_the_query() {
        let query = |model: &str| {
            format!(
                "-- Build actual result given inputs\nWITH\n\t\"expect\" as (SELECT 1 AS id),\n\
                 \t\"actual\" as ({model})\nSELECT * FROM \"actual\""
            )
        };
        let rendered = query(&format!("SELECT 1 AS id;{TESTED_MODEL_END_MARKER}"));
        assert_eq!(
            strip_tested_model_terminator(rendered, AdapterType::Snowflake),
            query("SELECT 1 AS id")
        );
    }

    #[test]
    fn test_snowflake_time_is_supported_type() {
        let time_type = DataType::FixedSizeList(
            Arc::new(Field::new(
                "time:9",
                DataType::Time64(TimeUnit::Microsecond),
                true,
            )),
            1,
        );

        assert!(is_supported_type(AdapterType::Snowflake, &time_type));
    }

    fn map_type(value: DataType) -> DataType {
        DataType::Map(
            Arc::new(Field::new(
                "entries",
                DataType::Struct(
                    vec![
                        Field::new("key", DataType::Utf8, false),
                        Field::new("value", value, true),
                    ]
                    .into(),
                ),
                false,
            )),
            false,
        )
    }

    fn list_of(item: DataType) -> DataType {
        DataType::List(Arc::new(Field::new("item", item, true)))
    }

    fn struct_of(fields: Vec<Field>) -> DataType {
        DataType::Struct(fields.into())
    }

    #[test]
    fn test_duckdb_list_fixture_element_types() {
        let type_ops = DefaultTypeOps::new(AdapterType::DuckDB);
        for element in [
            struct_of(vec![Field::new("x", DataType::Int64, true)]),
            map_type(DataType::Int64),
        ] {
            for data_type in [list_of(element.clone()), list_of(list_of(element))] {
                let schema = Arc::new(Schema::new(vec![Field::new("items", data_type, true)]));
                let rows = vec![BTreeMap::from([(
                    "items".to_string(),
                    yml_seq(vec![yml_map(vec![("x", YmlValue::number(1.into()))])]),
                )])];
                let error = create_values(
                    &schema,
                    &rows,
                    AdapterType::DuckDB,
                    &type_ops,
                    None,
                    "fixture_input",
                    false,
                )
                .unwrap_err();
                assert_contains!(error.to_string(), "Only primitive types");
            }
        }

        for (data_type, value) in [
            (
                list_of(DataType::Int64),
                yml_seq(vec![YmlValue::number(1.into())]),
            ),
            (
                list_of(list_of(DataType::Int64)),
                yml_seq(vec![yml_seq(vec![YmlValue::number(1.into())])]),
            ),
        ] {
            let schema = Arc::new(Schema::new(vec![Field::new("items", data_type, true)]));
            let rows = vec![BTreeMap::from([("items".to_string(), value)])];
            let sql = create_values(
                &schema,
                &rows,
                AdapterType::DuckDB,
                &type_ops,
                None,
                "fixture_input",
                false,
            )
            .unwrap();
            let sql = sql
                .strip_prefix("{% raw %}")
                .unwrap()
                .strip_suffix("{% endraw %}")
                .unwrap();
            sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::DuckDbDialect {}, sql)
                .expect("scalar list fixtures must produce valid DuckDB SQL");
        }
    }

    #[test]
    fn test_databricks_complex_types_are_supported_and_orderable_unless_they_contain_a_map() {
        let map = map_type(DataType::Int32);
        let orderable = [
            list_of(DataType::Int32),
            struct_of(vec![Field::new("a", DataType::Int32, true)]),
            list_of(struct_of(vec![Field::new("a", DataType::Int32, true)])),
        ];
        let unorderable = [
            map.clone(),
            struct_of(vec![Field::new("m", map.clone(), true)]),
            list_of(map.clone()),
            list_of(struct_of(vec![Field::new("m", map, true)])),
        ];
        for ty in orderable.iter().chain(&unorderable) {
            assert!(is_supported_type(AdapterType::Databricks, ty), "{ty}");
        }
        for ty in &orderable {
            assert!(is_orderable_type(AdapterType::Databricks, ty), "{ty}");
        }
        for ty in &unorderable {
            assert!(!is_orderable_type(AdapterType::Databricks, ty), "{ty}");
        }
        // other adapters keep rejecting complex types
        assert!(!is_supported_type(
            AdapterType::Snowflake,
            &list_of(DataType::Int32)
        ));
    }

    fn render_databricks(fields: Vec<Field>, row: Vec<YmlValue>) -> String {
        let type_ops = DefaultTypeOps::new(AdapterType::Databricks);
        let schema = Arc::new(Schema::new(fields));
        let columns = columns_to_formatted_types(&schema, &type_ops).unwrap();
        create_select_with_union_all(
            AdapterType::Databricks,
            &type_ops,
            vec![row],
            &schema,
            &columns,
            "",
        )
        .unwrap()
    }

    fn yml_seq(v: Vec<YmlValue>) -> YmlValue {
        YmlValue::Sequence(v, Default::default())
    }

    fn yml_map(entries: Vec<(&str, YmlValue)>) -> YmlValue {
        let mut m = dbt_yaml::mapping::Mapping::new();
        for (k, v) in entries {
            m.insert(YmlValue::string(k.to_string()), v);
        }
        YmlValue::Mapping(m, Default::default())
    }

    #[test]
    fn test_databricks_string_fixtures_for_complex_columns_are_sql_expressions() {
        let sql = render_databricks(
            vec![
                Field::new("m", map_type(DataType::Int32), true),
                Field::new(
                    "s",
                    struct_of(vec![Field::new("a", DataType::Int32, true)]),
                    true,
                ),
            ],
            vec![
                YmlValue::string("map('k', 1)".to_string()),
                YmlValue::string("named_struct('a', 1)".to_string()),
            ],
        );
        assert_contains!(sql, "CAST(map('k', 1) AS ");
        assert_contains!(sql, "CAST(named_struct('a', 1) AS STRUCT<`a` ");
    }

    #[test]
    fn test_databricks_timestamp_ntz_string_fixture_stays_a_quoted_cast() {
        let ntz = DataType::FixedSizeList(
            Arc::new(Field::new("timestamp_ntz", DataType::Int64, true)),
            1,
        );
        assert!(
            !DefaultTypeOps::new(AdapterType::Databricks)
                .cast_from_quoted_string_literal_unsupported_for(&ntz)
        );
        assert!(is_orderable_type(AdapterType::Databricks, &ntz));
        let sql = render_databricks(
            vec![Field::new("ts", ntz, true)],
            vec![YmlValue::string("2024-01-01 10:00:00".to_string())],
        );
        assert_contains!(sql, "CAST('2024-01-01 10:00:00' AS TIMESTAMP_NTZ)");
    }

    #[test]
    fn test_databricks_nested_string_fixtures_escape_backslashes() {
        let sql = render_databricks(
            vec![
                Field::new("m", map_type(DataType::Utf8), true),
                Field::new(
                    "s",
                    struct_of(vec![Field::new("txt", DataType::Utf8, true)]),
                    true,
                ),
                Field::new("a", list_of(DataType::Utf8), true),
            ],
            vec![
                yml_map(vec![(r"k\", YmlValue::string(r"a\".to_string()))]),
                yml_map(vec![("txt", YmlValue::string(r"a\nb".to_string()))]),
                yml_seq(vec![YmlValue::string(r"a\'b".to_string())]),
            ],
        );
        assert_contains!(sql, r"CAST('k\\' AS");
        assert_contains!(sql, r"CAST('a\\' AS");
        assert_contains!(sql, r"STRUCT('a\\nb' AS `txt`)");
        assert_contains!(sql, r"array(CAST('a\\\'b' AS");
    }

    #[test]
    fn test_databricks_null_only_complex_fixtures_use_void() {
        let sql = render_databricks(
            vec![
                Field::new("m", map_type(DataType::Null), true),
                Field::new(
                    "s",
                    struct_of(vec![Field::new("n", DataType::Null, true)]),
                    true,
                ),
                Field::new("a", list_of(DataType::Null), true),
            ],
            vec![
                yml_map(vec![("k", YmlValue::null())]),
                yml_map(vec![("n", YmlValue::null())]),
                yml_seq(vec![YmlValue::null()]),
            ],
        );
        assert_contains!(sql, "AS MAP<string, VOID>");
        assert_contains!(sql, "AS STRUCT<`n` VOID>");
        assert_contains!(sql, "array(CAST(NULL AS VOID))");
        assert_contains!(sql, "AS ARRAY<VOID>");
    }

    #[test]
    fn test_databricks_complex_fixtures_preserve_decimal_precision() {
        for (data_type, value, formatted_type) in [
            (
                DataType::Decimal128(38, 10),
                "12345678901234567890.1234567891",
                "DECIMAL(38, 10)",
            ),
            (
                DataType::Decimal128(38, 0),
                "100000000000000000000",
                "DECIMAL(38, 0)",
            ),
        ] {
            let sql = render_databricks(
                vec![
                    Field::new("m", map_type(data_type.clone()), true),
                    Field::new(
                        "s",
                        struct_of(vec![Field::new("n", data_type.clone(), true)]),
                        true,
                    ),
                    Field::new("a", list_of(data_type.clone()), true),
                    Field::new("ma", map_type(list_of(data_type)), true),
                ],
                vec![
                    yml_map(vec![("k", YmlValue::string(value.to_string()))]),
                    yml_map(vec![("n", YmlValue::string(value.to_string()))]),
                    yml_seq(vec![YmlValue::string(value.to_string())]),
                    yml_map(vec![(
                        "k",
                        yml_seq(vec![YmlValue::string(value.to_string())]),
                    )]),
                ],
            );
            assert_contains!(sql, &format!("AS MAP<string, {formatted_type}>"));
            assert_contains!(sql, &format!("AS STRUCT<`n` {formatted_type}>"));
            assert_contains!(sql, &format!("AS ARRAY<{formatted_type}>"));
            assert_contains!(sql, &format!("array(CAST('{value}' AS {formatted_type}))"));
            assert!(!sql.contains("double"), "{sql}");
            assert!(!sql.contains("bigint"), "{sql}");
        }
    }

    #[test]
    fn test_databricks_map_fixture_rejects_null_key() {
        let type_ops = DefaultTypeOps::new(AdapterType::Databricks);
        let mut m = dbt_yaml::mapping::Mapping::new();
        m.insert(YmlValue::null(), YmlValue::number(1.into()));
        let err = yml_value_to_sql_literal(
            AdapterType::Databricks,
            &type_ops,
            YmlValue::Mapping(m, Default::default()),
            &map_type(DataType::Int32),
        )
        .unwrap_err();
        assert!(err.to_string().contains("keys cannot be null"), "{err}");
    }

    #[test]
    fn test_databricks_yaml_list_fixture_renders_array_constructor() {
        let sql = render_databricks(
            vec![
                Field::new("ints", list_of(DataType::Int32), true),
                Field::new("strs", list_of(DataType::Utf8), true),
            ],
            vec![
                yml_seq(vec![YmlValue::number(1.into()), YmlValue::number(2.into())]),
                yml_seq(vec![YmlValue::string("x".to_string())]),
            ],
        );
        assert_contains!(sql, "array(CAST(1 AS ");
        assert_contains!(sql, "AS ARRAY<");
        assert_contains!(sql, "array(CAST('x' AS ");
        assert!(!sql.contains('['), "{sql}");
    }

    #[test]
    fn test_databricks_yaml_list_of_structs_fixture() {
        let sql = render_databricks(
            vec![Field::new(
                "items",
                list_of(struct_of(vec![
                    Field::new("a", DataType::Int32, true),
                    Field::new("b", DataType::Utf8, true),
                ])),
                true,
            )],
            vec![yml_seq(vec![yml_map(vec![
                ("a", YmlValue::number(1.into())),
                ("b", YmlValue::string("x".to_string())),
            ])])],
        );
        assert_contains!(sql, "array(STRUCT(1 AS `a`, 'x' AS `b`))");
        assert_contains!(sql, "AS ARRAY<STRUCT<`a` ");
    }

    #[test]
    fn test_databricks_yaml_mapping_fixture_for_map_column() {
        let sql = render_databricks(
            vec![Field::new("m", map_type(DataType::Int32), true)],
            vec![yml_map(vec![
                ("k1", YmlValue::number(1.into())),
                ("k2", YmlValue::number(2.into())),
            ])],
        );
        assert_contains!(sql, "map(CAST('k1' AS ");
        assert_contains!(sql, ", CAST(1 AS ");
        assert_contains!(sql, "CAST('k2' AS ");
    }

    #[test]
    fn test_databricks_yaml_mapping_fixture_for_struct_column_with_odd_field_names() {
        let sql = render_databricks(
            vec![Field::new(
                "s",
                struct_of(vec![
                    Field::new("order", DataType::Int32, true),
                    Field::new("my field", DataType::Utf8, true),
                ]),
                true,
            )],
            vec![yml_map(vec![
                ("order", YmlValue::number(1.into())),
                ("my field", YmlValue::string("x".to_string())),
            ])],
        );
        assert_contains!(sql, "STRUCT(1 AS `order`, 'x' AS `my field`)");
        assert_contains!(sql, "STRUCT<`order` ");
        assert_contains!(sql, ", `my field` ");
    }

    #[test]
    fn test_create_bigquery_relation_with_simple_data() {
        let fields = vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
            Field::new("active", DataType::Boolean, false),
        ];
        let schema = Arc::new(Schema::new(fields));
        let id = "id".to_string();
        let name = "name".to_string();
        let active = "active".to_string();
        let columns = vec![
            (&id, &DataType::Int64, "INT64".to_string()),
            (&name, &DataType::Utf8, "STRING".to_string()),
            (&active, &DataType::Boolean, "BOOL".to_string()),
        ];
        let enriched_rows = vec![
            vec![
                YmlValue::number(1.into()),
                YmlValue::string("Alice".to_string()),
                YmlValue::bool(true),
            ],
            vec![
                YmlValue::number(2.into()),
                YmlValue::string("Bob".to_string()),
                YmlValue::bool(false),
            ],
        ];
        let result = create_bigquery_relation_to_select_from(
            &DefaultTypeOps::new(AdapterType::Bigquery),
            enriched_rows,
            &schema,
            &columns,
        )
        .unwrap();
        // Should generate UNNEST with STRUCT values
        assert_contains!(result, "UNNEST");
        assert_contains!(result, "STRUCT");
        assert_contains!(result, "CAST(1 AS INT64) AS id");
        assert_contains!(result, "CAST('''Alice''' AS STRING) AS name");
        assert_contains!(result, "CAST(true AS BOOL) AS active");
    }

    #[test]
    fn test_create_bigquery_relation_with_nulls() {
        let fields = vec![
            Field::new("id", DataType::Int64, true),
            Field::new("description", DataType::Utf8, true),
        ];
        let schema = Arc::new(Schema::new(fields));
        let id = "id".to_string();
        let description = "description".to_string();
        let columns = vec![
            (&id, &DataType::Int64, "INT64".to_string()),
            (&description, &DataType::Utf8, "STRING".to_string()),
        ];
        let enriched_rows = vec![
            vec![YmlValue::number(1.into()), YmlValue::null()],
            vec![YmlValue::null(), YmlValue::string("Test".to_string())],
        ];
        let result = create_bigquery_relation_to_select_from(
            &DefaultTypeOps::new(AdapterType::Bigquery),
            enriched_rows,
            &schema,
            &columns,
        )
        .unwrap();
        assert_contains!(result, "UNNEST");
        assert_contains!(result, "CAST(NULL AS INT64) AS id");
        assert_contains!(result, "CAST('''Test''' AS STRING) AS description");
    }

    #[test]
    fn test_create_bigquery_relation_empty_rows() {
        let fields = vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, false),
        ];
        let schema = Arc::new(Schema::new(fields));
        let id = "id".to_string();
        let name = "name".to_string();
        let columns = vec![
            (&id, &DataType::Int64, "INT64".to_string()),
            (&name, &DataType::Utf8, "STRING".to_string()),
        ];
        let enriched_rows = vec![];
        let result = create_bigquery_relation_to_select_from(
            &DefaultTypeOps::new(AdapterType::Bigquery),
            enriched_rows,
            &schema,
            &columns,
        )
        .unwrap();
        // Should generate typed empty array: UNNEST(ARRAY<STRUCT<id INT64, name STRING>>[])
        assert_contains!(result, "UNNEST(ARRAY<STRUCT<");
        assert_contains!(result, "id INT64");
        assert_contains!(result, "name STRING");
        assert_contains!(result, ">>[]");
    }

    #[test]
    fn test_create_bigquery_relation_with_string_escaping() {
        let fields = vec![Field::new("message", DataType::Utf8, false)];
        let schema = Arc::new(Schema::new(fields));
        let message = "message".to_string();
        let columns = vec![(&message, &DataType::Utf8, "STRING".to_string())];
        let enriched_rows = vec![vec![YmlValue::string("Hello 'World'".to_string())]];
        let result = create_bigquery_relation_to_select_from(
            &DefaultTypeOps::new(AdapterType::Bigquery),
            enriched_rows,
            &schema,
            &columns,
        )
        .unwrap();
        // Should properly escape single quotes for BigQuery
        assert!(result.contains(r"'Hello \'World\''"));
    }

    #[test]
    fn test_create_bigquery_relation_with_different_types() {
        let fields = vec![
            Field::new("date_col", DataType::Date32, false),
            Field::new(
                "timestamp_col",
                DataType::Timestamp(TimeUnit::Nanosecond, None),
                false,
            ),
            Field::new("float_col", DataType::Float64, false),
        ];
        let schema = Arc::new(Schema::new(fields));
        let date_col = "date_col".to_string();
        let timestamp_col = "timestamp_col".to_string();
        let float_col = "float_col".to_string();
        let columns = vec![
            (&date_col, &DataType::Date32, "DATE".to_string()),
            (
                &timestamp_col,
                &DataType::Timestamp(TimeUnit::Nanosecond, None),
                "DATETIME".to_string(),
            ),
            (&float_col, &DataType::Float64, "FLOAT64".to_string()),
        ];
        let enriched_rows = vec![vec![
            YmlValue::string("2023-01-01".to_string()),
            YmlValue::string("2023-01-01 12:00:00".to_string()),
            YmlValue::number(3.15.into()),
        ]];
        let result = create_bigquery_relation_to_select_from(
            &DefaultTypeOps::new(AdapterType::Bigquery),
            enriched_rows,
            &schema,
            &columns,
        )
        .unwrap();
        // Should use appropriate BigQuery types
        assert_contains!(result, "CAST('''2023-01-01''' AS DATE) AS date_col");
        assert_contains!(
            result,
            "CAST('''2023-01-01 12:00:00''' AS DATETIME) AS timestamp_col"
        );
        assert_contains!(result, "CAST(3.15 AS FLOAT64) AS float_col");
    }

    #[test]
    fn test_create_values_bigquery_preserves_original_relation_types() {
        let type_ops = DefaultTypeOps::new(AdapterType::Bigquery);
        let fields = [
            ("event_timestamp", "TIMESTAMP"),
            ("local_datetime", "DATETIME"),
            ("event_id", "INT64"),
            ("event_name", "STRING"),
            ("amount", "NUMERIC(10, 2)"),
            ("tag_ids", "ARRAY<INT64>"),
            ("actor", "STRUCT<id INT64, name STRING>"),
        ]
        .into_iter()
        .map(|(name, sql_type)| {
            make_arrow_field(&type_ops, name.to_string(), sql_type, None, None).unwrap()
        })
        .collect::<Vec<_>>();
        let schema = Arc::new(Schema::new(fields));
        let rows: Vec<BTreeMap<String, YmlValue>> = dbt_yaml::from_str(
            r#"
- event_timestamp: '2026-01-01 00:00:00+00:00'
  local_datetime: '2026-01-01 00:00:00'
  event_id: 42
  event_name: created
  amount: '12.34'
  tag_ids: [1, 2]
  actor: {id: 7, name: alice}
"#,
        )
        .unwrap();

        let result = create_values(
            &schema,
            &rows,
            AdapterType::Bigquery,
            &type_ops,
            None,
            "events",
            true,
        )
        .unwrap();

        for expected in [
            "CAST('''2026-01-01 00:00:00+00:00''' AS TIMESTAMP) AS event_timestamp",
            "CAST('''2026-01-01 00:00:00''' AS DATETIME) AS local_datetime",
            "CAST(42 AS INT64) AS event_id",
            "CAST('''created''' AS STRING) AS event_name",
            "CAST('''12.34''' AS NUMERIC) AS amount",
            "CAST([CAST(1 AS INT64), CAST(2 AS INT64)] AS ARRAY<INT64>) AS tag_ids",
            "CAST(STRUCT(CAST(7 AS INT64) AS id, CAST('''alice''' AS STRING) AS name) AS STRUCT<id INT64, name STRING>) AS actor",
        ] {
            assert_contains!(result, expected);
        }
    }

    #[test]
    fn test_create_values_bigquery_range_literals() {
        let ops = DefaultTypeOps::new(AdapterType::Bigquery);
        let schema = Arc::new(Schema::new(vec![
            make_arrow_field(&ops, "period".to_string(), "RANGE<DATE>", None, None).unwrap(),
        ]));
        for (value, literal) in [
            (YmlValue::null(), "NULL"),
            (
                YmlValue::string("[2026-01-01, 2026-02-01)".to_string()),
                "'''[2026-01-01, 2026-02-01)'''",
            ),
        ] {
            let rows = vec![BTreeMap::from([("period".to_string(), value)])];
            let result = create_values(
                &schema,
                &rows,
                AdapterType::Bigquery,
                &ops,
                None,
                "fixture_input",
                false,
            )
            .unwrap();
            assert_contains!(result, &format!("CAST({literal} AS RANGE<DATE>) AS period"));
        }
    }

    /// The original-SQL-type preference is BigQuery-only: other adapters keep
    /// formatting from the Arrow type even when the metadata is present.
    #[test]
    fn test_columns_to_formatted_types_non_bigquery_uses_arrow_type() {
        let type_ops = DefaultTypeOps::new(AdapterType::Snowflake);
        let schema = Arc::new(Schema::new(vec![
            make_arrow_field(&type_ops, "amount".to_string(), "NUMBER(10,2)", None, None).unwrap(),
            make_arrow_field(&type_ops, "name".to_string(), "VARCHAR(16)", None, None).unwrap(),
            make_arrow_field(&type_ops, "ts".to_string(), "TIMESTAMP_NTZ(9)", None, None).unwrap(),
        ]));

        let formatted: Vec<String> = columns_to_formatted_types(&schema, &type_ops)
            .unwrap()
            .into_iter()
            .map(|(_, _, formatted)| formatted)
            .collect();

        assert_eq!(
            formatted,
            vec!["float8", "text", "timestamp without time zone"]
        );
    }

    #[test]
    fn test_create_values_bigquery_preserves_inferred_logical_types() {
        let type_ops = DefaultTypeOps::new(AdapterType::Bigquery);
        let fields = [
            ("location", "GEOGRAPHY"),
            ("created_at", "TIMESTAMP"),
            ("payload", "JSON"),
        ]
        .into_iter()
        .map(|(name, sql_type)| {
            make_arrow_field(&type_ops, name.to_string(), sql_type, None, None).unwrap()
        })
        .collect::<Vec<_>>();
        let schema = Arc::new(Schema::new(fields));
        let rows = vec![BTreeMap::from([
            (
                "location".to_string(),
                YmlValue::string("ST_GEOGPOINT(100, -37)".to_string()),
            ),
            (
                "created_at".to_string(),
                YmlValue::string("2026-01-01 00:00:00+00".to_string()),
            ),
            (
                "payload".to_string(),
                YmlValue::string(r#"{"segmentCode":"HORECA"}"#.to_string()),
            ),
        ])];

        let result = create_values(
            &schema,
            &rows,
            AdapterType::Bigquery,
            &type_ops,
            None,
            "fixture_types",
            false,
        )
        .unwrap();

        assert_contains!(
            result,
            "CAST(ST_GEOGPOINT(100, -37) AS GEOGRAPHY) AS location"
        );
        assert_contains!(
            result,
            "CAST('''2026-01-01 00:00:00+00''' AS TIMESTAMP) AS created_at"
        );
        assert_contains!(
            result,
            r#"PARSE_JSON('{"segmentCode":"HORECA"}') AS payload"#
        );
    }

    #[test]
    fn test_create_values_bigquery_preserves_decimal_and_nested_types() {
        let type_ops = DefaultTypeOps::new(AdapterType::Bigquery);
        let fields = [
            ("amount", "NUMERIC"),
            ("wide_amount", "BIGNUMERIC(30, 20)"),
            (
                "records",
                "ARRAY<STRUCT<item_value TIMESTAMP, amount BIGNUMERIC(30, 20)>>",
            ),
            ("nested", "STRUCT<items ARRAY<TIMESTAMP>>"),
        ]
        .into_iter()
        .map(|(name, sql_type)| {
            make_arrow_field(&type_ops, name.to_string(), sql_type, None, None).unwrap()
        })
        .collect::<Vec<_>>();
        let schema = Arc::new(Schema::new(fields));

        let mut record = dbt_yaml::mapping::Mapping::new();
        record.insert(
            YmlValue::string("item_value".to_string()),
            YmlValue::string("2026-01-01 00:00:00+00".to_string()),
        );
        record.insert(
            YmlValue::string("amount".to_string()),
            YmlValue::string("2.12345678901234567890".to_string()),
        );
        let mut nested = dbt_yaml::mapping::Mapping::new();
        nested.insert(
            YmlValue::string("items".to_string()),
            YmlValue::Sequence(vec![], Default::default()),
        );
        let rows = vec![BTreeMap::from([
            (
                "amount".to_string(),
                YmlValue::string("123456789.123456789".to_string()),
            ),
            (
                "wide_amount".to_string(),
                YmlValue::string("1.12345678901234567890".to_string()),
            ),
            (
                "records".to_string(),
                YmlValue::Sequence(
                    vec![YmlValue::Mapping(record, Default::default())],
                    Default::default(),
                ),
            ),
            (
                "nested".to_string(),
                YmlValue::Mapping(nested, Default::default()),
            ),
        ])];

        // `allow_pseudocolumns` is the only rendering difference between
        // `given` and `expect` fixtures.
        for allow_pseudocolumns in [true, false] {
            let result = create_values(
                &schema,
                &rows,
                AdapterType::Bigquery,
                &type_ops,
                None,
                "fixture_input",
                allow_pseudocolumns,
            )
            .unwrap();

            assert_contains!(
                result,
                "CAST('''123456789.123456789''' AS NUMERIC) AS amount"
            );
            assert_contains!(
                result,
                "CAST('''1.12345678901234567890''' AS BIGNUMERIC) AS wide_amount"
            );
            assert_contains!(
                result,
                "CAST('''2026-01-01 00:00:00+00''' AS TIMESTAMP) AS item_value"
            );
            assert_contains!(
                result,
                "CAST('''2.12345678901234567890''' AS BIGNUMERIC) AS amount"
            );
            assert_contains!(
                result,
                "AS ARRAY<STRUCT<item_value TIMESTAMP, amount BIGNUMERIC>>) AS records"
            );
            assert_contains!(result, "CAST([] AS ARRAY<TIMESTAMP>) AS items");
        }
    }

    #[test]
    fn test_create_select_with_union_all() {
        // Test single row case
        let id = "id".to_string();
        let name = "name".to_string();
        let active = "active".to_string();
        let columns = vec![
            (&id, &DataType::Int64, "BIGINT".to_string()),
            (&name, &DataType::Utf8, "VARCHAR".to_string()),
            (&active, &DataType::Boolean, "BOOLEAN".to_string()),
        ];
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, false),
            Field::new("active", DataType::Boolean, false),
        ]));

        let single_row = vec![vec![
            YmlValue::number(1.into()),
            YmlValue::string("Alice".to_string()),
            YmlValue::bool(true),
        ]];

        let result = create_select_with_union_all(
            AdapterType::Bigquery,
            &DefaultTypeOps::new(AdapterType::Bigquery),
            single_row,
            &schema,
            &columns,
            "",
        )
        .unwrap();

        // Should generate: SELECT CAST(1 AS BIGINT) AS id, CAST('''Alice''' AS VARCHAR) AS name, CAST(true AS BOOLEAN) AS active
        assert!(result.starts_with("SELECT"));
        assert_contains!(result, "CAST(1 AS BIGINT) AS id");
        assert_contains!(result, "CAST('''Alice''' AS VARCHAR) AS name");
        assert_contains!(result, "CAST(true AS BOOLEAN) AS active");
        assert!(!result.contains("UNION ALL")); // Single row shouldn't have UNION ALL
        assert!(!result.contains("VALUES")); // No VALUES clause

        // Test multiple rows case
        let multiple_rows = vec![
            vec![
                YmlValue::number(1.into()),
                YmlValue::string("Alice".to_string()),
                YmlValue::bool(true),
            ],
            vec![
                YmlValue::number(2.into()),
                YmlValue::string("Bob".to_string()),
                YmlValue::bool(false),
            ],
            vec![
                YmlValue::number(3.into()),
                YmlValue::string("Charlie".to_string()),
                YmlValue::bool(true),
            ],
        ];

        let result = create_select_with_union_all(
            AdapterType::Bigquery,
            &DefaultTypeOps::new(AdapterType::Bigquery),
            multiple_rows,
            &schema,
            &columns,
            "",
        )
        .unwrap();

        // Should generate UNION ALL structure
        assert_contains!(result, "UNION ALL");
        assert!(!result.contains("VALUES")); // No VALUES clause

        // Should have three SELECT statements
        let select_count = result.matches("SELECT").count();
        assert_eq!(select_count, 3);

        // Should have two UNION ALL clauses (between 3 SELECT statements)
        let union_count = result.matches("UNION ALL").count();
        assert_eq!(union_count, 2);

        // Verify each row's data is present
        assert_contains!(result, "CAST(1 AS BIGINT) AS id");
        assert_contains!(result, "CAST('''Alice''' AS VARCHAR) AS name");
        assert_contains!(result, "CAST(2 AS BIGINT) AS id");
        assert_contains!(result, "CAST('''Bob''' AS VARCHAR) AS name");
        assert_contains!(result, "CAST(3 AS BIGINT) AS id");
        assert_contains!(result, "CAST('''Charlie''' AS VARCHAR) AS name");

        // Verify structure: each SELECT should be on its own line with UNION ALL between
        let lines: Vec<&str> = result.split('\n').collect();
        assert!(lines[0].starts_with("SELECT"));
        assert_eq!(lines[1], "UNION ALL");
        assert!(lines[2].starts_with("SELECT"));
        assert_eq!(lines[3], "UNION ALL");
        assert!(lines[4].starts_with("SELECT"));
    }

    #[test]
    fn test_create_select_with_union_all_empty_rows() {
        // Test empty rows case
        let id = "id".to_string();
        let name = "name".to_string();
        let columns = vec![
            (&id, &DataType::Int64, "BIGINT".to_string()),
            (&name, &DataType::Utf8, "VARCHAR".to_string()),
        ];
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, false),
        ]));

        let empty_rows = vec![];

        let result = create_select_with_union_all(
            AdapterType::Bigquery,
            &DefaultTypeOps::new(AdapterType::Bigquery),
            empty_rows,
            &schema,
            &columns,
            "",
        )
        .unwrap();

        // Should generate: SELECT CAST(NULL AS BIGINT) AS id, CAST(NULL AS VARCHAR) AS name WHERE FALSE
        assert!(result.starts_with("SELECT"));
        assert_contains!(result, "CAST(NULL AS BIGINT) AS id");
        assert_contains!(result, "CAST(NULL AS VARCHAR) AS name");
        assert_contains!(result, "WHERE FALSE"); // Empty case returns 0 rows
        assert!(!result.contains("UNION ALL")); // Empty case shouldn't have UNION ALL
        assert!(!result.contains("VALUES")); // No VALUES clause
    }

    #[test]
    fn test_create_select_with_union_all_with_constant_column() {
        // Test with constant column (used for additional metadata)
        let id = "id".to_string();
        let columns = vec![(&id, &DataType::Int64, "BIGINT".to_string())];
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));

        let rows = vec![
            vec![YmlValue::number(1.into())],
            vec![YmlValue::number(2.into())],
        ];

        let result = create_select_with_union_all(
            AdapterType::Bigquery,
            &DefaultTypeOps::new(AdapterType::Bigquery),
            rows,
            &schema,
            &columns,
            ", 'test' AS source",
        )
        .unwrap();

        // Should include the constant column in each SELECT
        assert_contains!(result, "CAST(1 AS BIGINT) AS id, 'test' AS source");
        assert_contains!(result, "CAST(2 AS BIGINT) AS id, 'test' AS source");
        assert_contains!(result, "UNION ALL");
    }

    #[test]
    fn test_create_select_with_union_all_null_handling() {
        // Test proper null handling in the data
        let id = "id".to_string();
        let name = "name".to_string();
        let columns = vec![
            (&id, &DataType::Int64, "BIGINT".to_string()),
            (&name, &DataType::Utf8, "VARCHAR".to_string()),
        ];
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, false),
        ]));
        let rows = vec![
            vec![YmlValue::number(1.into()), YmlValue::null()],
            vec![YmlValue::null(), YmlValue::string("Bob".to_string())],
        ];

        let result = create_select_with_union_all(
            AdapterType::Bigquery,
            &DefaultTypeOps::new(AdapterType::Bigquery),
            rows,
            &schema,
            &columns,
            "",
        )
        .unwrap();

        // Should properly handle NULL values in the data
        assert_contains!(
            result,
            "CAST(1 AS BIGINT) AS id, CAST(NULL AS VARCHAR) AS name"
        );
        assert_contains!(
            result,
            "CAST(NULL AS BIGINT) AS id, CAST('''Bob''' AS VARCHAR) AS name"
        );
        assert_contains!(result, "UNION ALL");
    }

    #[test]
    fn test_create_select_with_union_all_null_type_handling() {
        // Test handling of "null" type (should be converted to varchar)
        let id = "id".to_string();
        let nullable_col = "nullable_col".to_string();
        let columns = vec![
            (&id, &DataType::Int64, "BIGINT".to_string()),
            (&nullable_col, &DataType::Utf8, "null".to_string()), // This should be converted to varchar
        ];
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("nullable_col", DataType::Utf8, true),
        ]));
        let rows = vec![vec![
            YmlValue::number(1.into()),
            YmlValue::string("test".to_string()),
        ]];

        let result = create_select_with_union_all(
            AdapterType::Bigquery,
            &DefaultTypeOps::new(AdapterType::Bigquery),
            rows,
            &schema,
            &columns,
            "",
        )
        .unwrap();

        // "null" type should be converted to "varchar"
        assert_contains!(result, "CAST('''test''' AS varchar) AS nullable_col");
        assert!(!result.contains("CAST('''test''' AS null)"));
    }

    #[test]
    fn test_create_select_with_union_all_number_type_normalization() {
        // Test NUMBER(x,0) type normalization (should be converted to just NUMBER)
        let id = "id".to_string();
        let amount = "amount".to_string();
        let columns = vec![
            (&id, &DataType::Int64, "BIGINT".to_string()),
            (&amount, &DataType::Int64, "NUMBER(10,0)".to_string()), // This should be normalized to NUMBER
        ];

        let rows = vec![vec![
            YmlValue::number(1.into()),
            YmlValue::number(100.into()),
        ]];

        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("amount", DataType::Int64, false),
        ]));

        let result = create_select_with_union_all(
            AdapterType::Bigquery,
            &DefaultTypeOps::new(AdapterType::Bigquery),
            rows,
            &schema,
            &columns,
            "",
        )
        .unwrap();

        // NUMBER(10,0) should be normalized to NUMBER
        assert_contains!(result, "CAST(100 AS NUMBER) AS amount");
        assert!(!result.contains("CAST(100 AS NUMBER(10,0)) AS amount"));

        // Other types should remain unchanged
        assert_contains!(result, "CAST(1 AS BIGINT) AS id");
    }

    #[test]
    fn test_create_select_with_union_all_number_type_variants() {
        // Test various NUMBER type variants to ensure only NUMBER(x,0) is normalized
        let id = "id".to_string();
        let amount1 = "amount1".to_string();
        let amount2 = "amount2".to_string();
        let amount3 = "amount3".to_string();
        let columns = vec![
            (&id, &DataType::Int64, "BIGINT".to_string()),
            (&amount1, &DataType::Int64, "NUMBER(10,0)".to_string()), // Should normalize to NUMBER
            (&amount2, &DataType::Int64, "NUMBER(10,2)".to_string()), // Should remain NUMBER(10,2)
            (&amount3, &DataType::Int64, "NUMBER".to_string()),       // Should remain NUMBER
        ];

        let rows = vec![vec![
            YmlValue::number(1.into()),
            YmlValue::number(100.into()),
            YmlValue::number(99.99.into()),
            YmlValue::number(50.into()),
        ]];

        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("amount1", DataType::Int64, false),
            Field::new("amount2", DataType::Int64, false),
            Field::new("amount3", DataType::Int64, false),
        ]));

        let result = create_select_with_union_all(
            AdapterType::Bigquery,
            &DefaultTypeOps::new(AdapterType::Bigquery),
            rows,
            &schema,
            &columns,
            "",
        )
        .unwrap();

        // Verify normalization behavior
        assert_contains!(result, "CAST(100 AS NUMBER) AS amount1"); // Normalized
        assert_contains!(result, "CAST(99.99 AS NUMBER(10,2)) AS amount2"); // Not normalized
        assert_contains!(result, "CAST(50 AS NUMBER) AS amount3"); // Already NUMBER
        assert!(!result.contains("CAST(100 AS NUMBER(10,0)) AS amount1")); // Original form should not appear
    }

    #[test]
    fn test_get_unique_id_without_version() {
        let result = get_unique_id("my_model", "my_pkg", None, "model");
        assert_eq!(result, "model.my_pkg.my_model");
    }

    #[test]
    fn test_get_unique_id_with_version() {
        let result = get_unique_id("my_model", "my_pkg", Some("2".to_string()), "model");
        assert_eq!(result, "model.my_pkg.my_model.v2");
    }

    #[test]
    fn test_create_select_with_union_all_semistructured() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("variant_col", SnowflakeTyping::variant(), true),
            Field::new("object_col", SnowflakeTyping::object(), true),
            Field::new(
                "array_col",
                DataType::List(Arc::new(Field::new(
                    "item",
                    SnowflakeTyping::variant(),
                    true,
                ))),
                true,
            ),
        ]));

        let columns =
            columns_to_formatted_types(&schema, &DefaultTypeOps::new(AdapterType::Snowflake))
                .expect("Must format column types");

        let mut object_map = dbt_yaml::mapping::Mapping::new();
        object_map.insert(
            YmlValue::string("foo".to_string()),
            YmlValue::string("bar".to_string()),
        );

        let yml_rows = vec![vec![
            YmlValue::null(),
            YmlValue::Mapping(object_map.clone(), Default::default()),
            // Snowflake supports hlists, so try serializing number, string, mapping
            YmlValue::Sequence(
                vec![
                    YmlValue::number(4.into()),
                    YmlValue::string("abcdef".to_string()),
                    YmlValue::Mapping(object_map, Default::default()),
                ],
                Default::default(),
            ),
        ]];

        let result = create_select_with_union_all(
            AdapterType::Snowflake,
            &DefaultTypeOps::new(AdapterType::Snowflake),
            yml_rows,
            &schema,
            &columns,
            "",
        )
        .unwrap();

        assert_contains!(
            result,
            "CAST(NULL AS VARIANT) AS \"variant_col\"",
            "variant_col should be NULL"
        );
        assert_contains!(
            result,
            "CAST(PARSE_JSON('{\"foo\":\"bar\"}') AS OBJECT) AS \"object_col\"",
            "object_col should use PARSE_JSON"
        );
        assert_contains!(
            result,
            "CAST([4, 'abcdef', PARSE_JSON('{\"foo\":\"bar\"}')] AS ARRAY) AS \"array_col\"",
            "array_col should be a heterogeneous array literal"
        );
    }

    #[test]
    fn test_create_select_with_union_all_snowflake_safe_scalar_casts() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("invalid_number", DataType::Decimal128(19, 0), true),
            Field::new("valid_number", DataType::Decimal128(19, 0), true),
            Field::new("numeric_yaml", DataType::Decimal128(19, 0), true),
            Field::new("boolean_yaml", DataType::Boolean, true),
            Field::new("boolean_string", DataType::Utf8, true),
            Field::new("invalid_binary", DataType::Binary, true),
            Field::new("valid_binary", DataType::Binary, true),
            Field::new("time_value", DataType::Time64(TimeUnit::Microsecond), true),
            Field::new(
                "timestamp_value",
                DataType::Timestamp(TimeUnit::Microsecond, None),
                true,
            ),
            Field::new("null_value", DataType::Utf8, true),
            Field::new("string_value", DataType::Utf8, true),
        ]));
        let formatted_types = [
            "NUMBER(19,0)",
            "NUMBER(19,0)",
            "NUMBER(19,0)",
            "BOOLEAN",
            "VARCHAR",
            "BINARY",
            "BINARY",
            "TIME(6)",
            "TIMESTAMP_NTZ(6)",
            "VARCHAR",
            "VARCHAR",
        ];
        let columns = schema
            .fields()
            .iter()
            .zip(formatted_types)
            .map(|(field, formatted_type)| {
                (field.name(), field.data_type(), formatted_type.to_string())
            })
            .collect();
        let rows = vec![vec![
            YmlValue::string("invalid-number".to_string()),
            YmlValue::string("42".to_string()),
            YmlValue::number(7.into()),
            YmlValue::bool(true),
            YmlValue::bool(false),
            YmlValue::string("not-hex".to_string()),
            YmlValue::string("4142".to_string()),
            YmlValue::string("12:34:56".to_string()),
            YmlValue::string("2024-01-02 03:04:05".to_string()),
            YmlValue::null(),
            YmlValue::string("ordinary".to_string()),
        ]];

        let result = create_select_with_union_all(
            AdapterType::Snowflake,
            &DefaultTypeOps::new(AdapterType::Snowflake),
            rows,
            &schema,
            &columns,
            "",
        )
        .unwrap();

        for expected in [
            "TRY_CAST('invalid-number' AS NUMBER) AS \"invalid_number\"",
            "TRY_CAST('42' AS NUMBER) AS \"valid_number\"",
            "TRY_CAST('7' AS NUMBER) AS \"numeric_yaml\"",
            "TRY_CAST('True' AS BOOLEAN) AS \"boolean_yaml\"",
            "TRY_CAST('False' AS VARCHAR) AS \"boolean_string\"",
            "TRY_CAST('not-hex' AS BINARY) AS \"invalid_binary\"",
            "TRY_CAST('4142' AS BINARY) AS \"valid_binary\"",
            "TRY_CAST('12:34:56' AS TIME(6)) AS \"time_value\"",
            "TRY_CAST('2024-01-02 03:04:05' AS TIMESTAMP_NTZ(6)) AS \"timestamp_value\"",
            "TRY_CAST(NULL AS VARCHAR) AS \"null_value\"",
            "TRY_CAST('ordinary' AS VARCHAR) AS \"string_value\"",
        ] {
            assert_contains!(result, expected);
        }
    }

    #[test]
    fn test_create_bigquery_relation_semistructured() {
        // BigQuery has 'full' type information for the object and array columns
        let schema = Arc::new(Schema::new(vec![
            Field::new("numeric_col", BigqueryTyping::numeric(), true),
            Field::new(
                "object_col",
                DataType::Struct(vec![Arc::new(Field::new("foo", DataType::Utf8, true))].into()),
                true,
            ),
            Field::new(
                "array_col",
                DataType::List(Arc::new(Field::new(
                    "item",
                    BigqueryTyping::numeric(),
                    true,
                ))),
                true,
            ),
        ]));

        let columns =
            columns_to_formatted_types(&schema, &DefaultTypeOps::new(AdapterType::Bigquery))
                .expect("Must format column types");

        let mut object_map = dbt_yaml::mapping::Mapping::new();
        object_map.insert(
            YmlValue::string("foo".to_string()),
            YmlValue::string("bar".to_string()),
        );

        let yml_rows = vec![vec![
            YmlValue::null(),
            YmlValue::Mapping(object_map, Default::default()),
            YmlValue::Sequence(
                vec![YmlValue::number(4.into()), YmlValue::number(2.into())],
                Default::default(),
            ),
        ]];

        let result = create_bigquery_relation_to_select_from(
            &DefaultTypeOps::new(AdapterType::Bigquery),
            yml_rows,
            &schema,
            &columns,
        )
        .unwrap();

        assert_contains!(
            result,
            "STRUCT(CAST(NULL AS NUMERIC) AS numeric_col",
            "numeric_col should be NULL cast"
        );
        assert_contains!(
            result,
            "CAST(STRUCT(CAST('''bar''' AS string) AS foo) AS STRUCT<foo string>) AS object_col",
            "object_col should use typed STRUCT with AS aliases"
        );
        assert_contains!(
            result,
            "CAST([CAST(4 AS NUMERIC), CAST(2 AS NUMERIC)] AS ARRAY<NUMERIC>) AS array_col",
            "array_col should have typed elements and ARRAY<T> type parameter"
        );
    }

    /// A STRUCT fixture supplied as a YAML mapping (not a string SQL
    /// expression) must still render as a `STRUCT(...)` built from typed
    /// fields — the non-string path flagged in review for dbt-core#14625.
    #[test]
    fn test_create_bigquery_relation_struct_from_mapping() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "struct_field",
            DataType::Struct(
                vec![
                    Arc::new(Field::new("field1", DataType::Utf8, true)),
                    Arc::new(Field::new("field2", DataType::Int64, true)),
                ]
                .into(),
            ),
            true,
        )]));

        let columns =
            columns_to_formatted_types(&schema, &DefaultTypeOps::new(AdapterType::Bigquery))
                .expect("Must format column types");

        let mut object_map = dbt_yaml::mapping::Mapping::new();
        object_map.insert(
            YmlValue::string("field1".to_string()),
            YmlValue::string("A".to_string()),
        );
        object_map.insert(
            YmlValue::string("field2".to_string()),
            YmlValue::number(1.into()),
        );
        let yml_rows = vec![vec![YmlValue::Mapping(object_map, Default::default())]];

        let result = create_bigquery_relation_to_select_from(
            &DefaultTypeOps::new(AdapterType::Bigquery),
            yml_rows,
            &schema,
            &columns,
        )
        .unwrap();

        assert_contains!(
            result,
            "STRUCT(CAST('''A''' AS string) AS field1, CAST(1 AS int64) AS field2)",
            "a mapping fixture must render as STRUCT(...) with typed fields"
        );
    }

    /// Regression for dbt-labs/dbt-core#14625: a string fixture value for a
    /// STRUCT / GEOGRAPHY column is a SQL expression and must be injected
    /// verbatim, not single-quoted as a string literal (which BigQuery cannot
    /// CAST to the target type). Plain string columns must still be quoted.
    #[test]
    fn test_create_bigquery_relation_string_expr_for_complex_type() {
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "struct_field",
                DataType::Struct(
                    vec![
                        Arc::new(Field::new("field1", DataType::Utf8, true)),
                        Arc::new(Field::new("field2", DataType::Utf8, true)),
                    ]
                    .into(),
                ),
                true,
            ),
            Field::new("name", DataType::Utf8, true),
        ]));

        let columns =
            columns_to_formatted_types(&schema, &DefaultTypeOps::new(AdapterType::Bigquery))
                .expect("Must format column types");

        let yml_rows = vec![vec![
            YmlValue::string("STRUCT(\"A\" AS field1, \"B\" AS field2)".to_string()),
            YmlValue::string("hello".to_string()),
        ]];

        let result = create_bigquery_relation_to_select_from(
            &DefaultTypeOps::new(AdapterType::Bigquery),
            yml_rows,
            &schema,
            &columns,
        )
        .unwrap();

        assert_contains!(
            result,
            "CAST(STRUCT(\"A\" AS field1, \"B\" AS field2) AS STRUCT<field1 string, field2 string>) AS struct_field",
            "struct expression must be injected raw, not quoted"
        );
        assert_contains!(
            result,
            "CAST('''hello''' AS string) AS name",
            "plain string values must remain quoted"
        );
    }

    #[test]
    fn test_create_bigquery_relation_string_expr_for_geography() {
        let geography_type =
            DataType::FixedSizeList(Arc::new(Field::new("geography", DataType::Binary, true)), 1);
        let nested_struct_type = DataType::Struct(
            vec![Arc::new(Field::new(
                "nested_point",
                geography_type.clone(),
                true,
            ))]
            .into(),
        );
        let geography_array_type =
            DataType::List(Arc::new(Field::new("item", geography_type.clone(), true)));
        let schema = Arc::new(Schema::new(vec![
            Field::new("some_point", geography_type, true),
            Field::new("nested_struct", nested_struct_type, true),
            Field::new("geography_array", geography_array_type, true),
        ]));

        let columns =
            columns_to_formatted_types(&schema, &DefaultTypeOps::new(AdapterType::Bigquery))
                .expect("Must format column types");

        let mut nested_struct_map = dbt_yaml::mapping::Mapping::new();
        nested_struct_map.insert(
            YmlValue::string("nested_point".to_string()),
            YmlValue::string("ST_GEOGPOINT(101, -38)".to_string()),
        );

        let yml_rows = vec![vec![
            YmlValue::string("ST_GEOGPOINT(100, -37)".to_string()),
            YmlValue::Mapping(nested_struct_map, Default::default()),
            YmlValue::Sequence(
                vec![YmlValue::string("ST_GEOGPOINT(102, -39)".to_string())],
                Default::default(),
            ),
        ]];

        let result = create_bigquery_relation_to_select_from(
            &DefaultTypeOps::new(AdapterType::Bigquery),
            yml_rows,
            &schema,
            &columns,
        )
        .unwrap();

        assert_contains!(
            result,
            "CAST(ST_GEOGPOINT(100, -37) AS GEOGRAPHY) AS some_point"
        );
        assert_contains!(
            result,
            "CAST(ST_GEOGPOINT(101, -38) AS GEOGRAPHY) AS nested_point",
            "nested GEOGRAPHY expression should stay raw inside STRUCT"
        );
        assert_contains!(
            result,
            "CAST(ST_GEOGPOINT(102, -39) AS GEOGRAPHY)",
            "array GEOGRAPHY expression should stay raw inside ARRAY"
        );
        assert!(
            !result.contains("CAST('ST_GEOGPOINT(100, -37)' AS"),
            "GEOGRAPHY expression should not be quoted as a string literal: {result}"
        );
        assert!(
            !result.contains("'ST_GEOGPOINT(101, -38)'"),
            "nested GEOGRAPHY expression should not be quoted as a string literal: {result}"
        );
        assert!(
            !result.contains("'ST_GEOGPOINT(102, -39)'"),
            "array GEOGRAPHY expression should not be quoted as a string literal: {result}"
        );
    }

    /// Regression for dbt-labs/dbt-core#15708: a BigQuery `JSON` column is
    /// mockable from either an object or a JSON string, both rendered with
    /// `PARSE_JSON` and no enclosing cast.
    #[test]
    fn test_create_values_bigquery_json_column() {
        let json_type =
            DataType::FixedSizeList(Arc::new(Field::new("json", DataType::Utf8, true)), 1);
        let schema = Arc::new(Schema::new(vec![
            Field::new("from_object", json_type.clone(), true),
            Field::new("from_string", json_type.clone(), true),
            Field::new("with_escapes", json_type.clone(), true),
            Field::new("missing", json_type, true),
        ]));
        let type_ops = DefaultTypeOps::new(AdapterType::Bigquery);

        let mut object_map = dbt_yaml::mapping::Mapping::new();
        object_map.insert(
            YmlValue::string("segmentCode".to_string()),
            YmlValue::string("HORECA".to_string()),
        );
        let mut escaped_map = dbt_yaml::mapping::Mapping::new();
        escaped_map.insert(
            YmlValue::string("note".to_string()),
            YmlValue::string("a\nb".to_string()),
        );

        let rows = vec![BTreeMap::from([
            (
                "from_object".to_string(),
                YmlValue::Mapping(object_map, Default::default()),
            ),
            (
                "from_string".to_string(),
                YmlValue::string(r#"{"segmentCode":"HORECA"}"#.to_string()),
            ),
            (
                "with_escapes".to_string(),
                YmlValue::Mapping(escaped_map, Default::default()),
            ),
            ("missing".to_string(), YmlValue::null()),
        ])];

        // `allow_pseudocolumns` is the only thing separating given from expect
        for allow_pseudocolumns in [true, false] {
            let result = create_values(
                &schema,
                &rows,
                AdapterType::Bigquery,
                &type_ops,
                None,
                "json_source",
                allow_pseudocolumns,
            )
            .expect("JSON fixture should render");

            assert_contains!(
                result,
                r#"PARSE_JSON('{"segmentCode":"HORECA"}') AS from_object"#,
                "object fixture should render as PARSE_JSON"
            );
            assert_contains!(
                result,
                r#"PARSE_JSON('{"segmentCode":"HORECA"}') AS from_string"#,
                "JSON string fixture should render as PARSE_JSON"
            );
            // BigQuery unescapes `\\` back to a single backslash, so PARSE_JSON
            // receives the `\n` escape rather than a literal newline.
            assert_contains!(
                result,
                r#"PARSE_JSON('{"note":"a\\nb"}') AS with_escapes"#,
                "backslashes in JSON text must survive the string literal"
            );
            assert_contains!(
                result,
                "CAST(NULL AS JSON) AS missing",
                "a null JSON value keeps the cast that carries the column type"
            );
            assert!(
                !result.contains("CAST(PARSE_JSON"),
                "PARSE_JSON is already typed JSON and must not be cast: {result}"
            );
        }
    }

    fn row(pairs: &[(&str, i64)]) -> BTreeMap<String, YmlValue> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), YmlValue::number((*v).into())))
            .collect()
    }

    /// A fixture row with a numeric `id` and a string-valued `_FILE_NAME`
    /// pseudocolumn (`file_name_key` lets tests vary the casing), mirroring how
    /// a real BigQuery external-table fixture supplies `_FILE_NAME`.
    fn row_with_file_name(
        id: i64,
        file_name_key: &str,
        file_name: &str,
    ) -> BTreeMap<String, YmlValue> {
        BTreeMap::from([
            ("id".to_string(), YmlValue::number(id.into())),
            (
                file_name_key.to_string(),
                YmlValue::string(file_name.to_string()),
            ),
        ])
    }

    fn schema_id_name() -> SchemaRef {
        Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
        ]))
    }

    #[test]
    fn different_fixture_rows_share_expected_schema_inference() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use dbt_tasks_core::unit_test_schema::UnitTestSchemaState;

        let schema = schema_id_name();
        let type_ops = DefaultTypeOps::new(AdapterType::Snowflake);
        let (first_values, first_shape) = create_values_and_shape_sql(
            &schema,
            &[row(&[("id", 1)])],
            AdapterType::Snowflake,
            &type_ops,
            "orders",
            true,
        )
        .unwrap();
        let (second_values, second_shape) = create_values_and_shape_sql(
            &schema,
            &[row(&[("id", 2)])],
            AdapterType::Snowflake,
            &type_ops,
            "orders",
            true,
        )
        .unwrap();

        assert_ne!(first_values, second_values);
        assert_eq!(first_shape, second_shape);

        let (_, omitted_shape) = create_values_and_shape_sql(
            &schema,
            &[row(&[("id", 1)])],
            AdapterType::Snowflake,
            &type_ops,
            "orders",
            false,
        )
        .unwrap();
        assert!(omitted_shape.is_none());

        let state = UnitTestSchemaState::default();
        let inference_count = AtomicUsize::new(0);
        for fixture_shape in [first_shape.unwrap(), second_shape.unwrap()] {
            let probe_shape = format!("WITH orders AS ({fixture_shape}) SELECT * FROM orders");
            let key = UnitTestExpectedSchemaKey::new(UnitTestExpectedSchemaKeyInput {
                adapter_type: AdapterType::Snowflake,
                model_unique_id: "model.pkg.orders",
                local_probe_shape_sql: &probe_shape,
                fallback_probe_shape_sql: &probe_shape,
                fallback_with_query_schema: true,
                serialized_overrides: "null",
            });
            state
                .get_or_try_infer_expected_schema(key, || {
                    inference_count.fetch_add(1, Ordering::Relaxed);
                    Ok(Arc::clone(&schema))
                })
                .unwrap();
        }

        let stats = state.stats_snapshot();
        assert_eq!(inference_count.load(Ordering::Relaxed), 1);
        assert_eq!(stats.expected_misses, 1);
        assert_eq!(stats.expected_hits, 1);
    }

    #[test]
    fn test_pseudocolumn_appended_when_referenced_bigquery() {
        let schema = schema_id_name();
        let rows = vec![row_with_file_name(1, "_FILE_NAME", "gs://bucket/file1.csv")];
        let result = append_referenced_pseudocolumns(&schema, &rows, AdapterType::Bigquery);
        let names: Vec<&str> = result.fields().iter().map(|f| f.name().as_str()).collect();
        assert_eq!(names, vec!["id", "name", "_FILE_NAME"]);
        let file_name = result.field_with_name("_FILE_NAME").unwrap();
        assert_eq!(file_name.data_type(), &DataType::Utf8);
    }

    #[test]
    fn test_pseudocolumn_matching_is_case_insensitive() {
        let schema = schema_id_name();
        let rows = vec![row_with_file_name(1, "_file_name", "gs://bucket/file1.csv")];
        let result = append_referenced_pseudocolumns(&schema, &rows, AdapterType::Bigquery);
        // The canonical pseudocolumn name is appended regardless of the fixture casing.
        assert!(result.field_with_name("_FILE_NAME").is_ok());
    }

    #[test]
    fn test_pseudocolumn_not_appended_when_unreferenced() {
        let schema = schema_id_name();
        let rows = vec![row(&[("id", 1), ("name", 2)])];
        let result = append_referenced_pseudocolumns(&schema, &rows, AdapterType::Bigquery);
        let names: Vec<&str> = result.fields().iter().map(|f| f.name().as_str()).collect();
        assert_eq!(names, vec!["id", "name"]);
    }

    #[test]
    fn test_pseudocolumn_not_appended_for_other_adapters() {
        let schema = schema_id_name();
        let rows = vec![row_with_file_name(1, "_FILE_NAME", "gs://bucket/file1.csv")];
        // Only BigQuery exposes pseudocolumns today; other adapters leave the fixture
        // to raise the usual "invalid column" warning.
        let result = append_referenced_pseudocolumns(&schema, &rows, AdapterType::Postgres);
        let names: Vec<&str> = result.fields().iter().map(|f| f.name().as_str()).collect();
        assert_eq!(names, vec!["id", "name"]);
    }

    #[test]
    fn test_pseudocolumn_not_duplicated_when_already_present() {
        // A relation that already reports `_FILE_NAME` as a native column must not gain a duplicate.
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("_FILE_NAME", DataType::Utf8, true),
        ]));
        let rows = vec![row_with_file_name(1, "_FILE_NAME", "gs://bucket/file1.csv")];
        let result = append_referenced_pseudocolumns(&schema, &rows, AdapterType::Bigquery);
        let count = result
            .fields()
            .iter()
            .filter(|f| f.name().eq_ignore_ascii_case("_FILE_NAME"))
            .count();
        assert_eq!(count, 1);
    }

    #[test]
    fn strip_pseudocolumns_removes_bigquery_pseudocolumns() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new(
                "_PARTITIONTIME",
                DataType::Timestamp(TimeUnit::Microsecond, None),
                true,
            ),
            Field::new("_PARTITIONDATE", DataType::Date32, true),
            Field::new("_FILE_NAME", DataType::Utf8, true),
        ]));
        let result = strip_pseudocolumns(&schema, AdapterType::Bigquery);
        let names: Vec<&str> = result.fields().iter().map(|f| f.name().as_str()).collect();
        assert_eq!(names, vec!["id"]);
    }

    #[test]
    fn strip_pseudocolumns_ignores_case() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new(
                "_partitiontime",
                DataType::Timestamp(TimeUnit::Microsecond, None),
                true,
            ),
            Field::new("_PartitionDate", DataType::Date32, true),
        ]));
        let result = strip_pseudocolumns(&schema, AdapterType::Bigquery);
        let names: Vec<&str> = result.fields().iter().map(|f| f.name().as_str()).collect();
        assert_eq!(names, vec!["id"]);
    }

    #[test]
    fn strip_pseudocolumns_preserves_schema_metadata() {
        let metadata = HashMap::from([("TimePartitioning.Type".to_string(), "DAY".to_string())]);
        let schema = Arc::new(Schema::new_with_metadata(
            vec![
                Field::new("id", DataType::Int64, false),
                Field::new(
                    "_PARTITIONTIME",
                    DataType::Timestamp(TimeUnit::Microsecond, None),
                    true,
                ),
            ],
            metadata.clone(),
        ));
        let result = strip_pseudocolumns(&schema, AdapterType::Bigquery);
        assert_eq!(result.metadata(), &metadata);
    }

    #[test]
    fn strip_pseudocolumns_reuses_schema_when_nothing_matches() {
        let schema = schema_id_name();
        let result = strip_pseudocolumns(&schema, AdapterType::Bigquery);
        assert!(Arc::ptr_eq(&schema, &result));
    }

    #[test]
    fn strip_pseudocolumns_is_a_no_op_for_other_adapters() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new(
                "_PARTITIONTIME",
                DataType::Timestamp(TimeUnit::Microsecond, None),
                true,
            ),
        ]));
        let result = strip_pseudocolumns(&schema, AdapterType::Snowflake);
        assert!(Arc::ptr_eq(&schema, &result));
    }

    #[test]
    fn column_sql_type_keeps_snowflake_number_precision_and_scale() {
        let column = Column::new(
            AdapterType::Snowflake,
            "HALF_OF_ONE".to_string(),
            "NUMBER".to_string(),
            None,
            Some(11),
            Some(4),
        );
        assert_eq!(column_sql_type(&column), "NUMBER(11,4)");

        let no_precision = Column::new(
            AdapterType::Snowflake,
            "ID".to_string(),
            "NUMBER".to_string(),
            None,
            None,
            None,
        );
        assert_eq!(column_sql_type(&no_precision), "NUMBER");
    }

    #[test]
    fn columns_to_schema_preserves_snowflake_decimal_round_trip() {
        let type_ops = DefaultTypeOps::new(AdapterType::Snowflake);
        let builder = ColumnBuilder::new(AdapterType::Snowflake);

        for (precision, scale) in [(11, 4), (38, 0), (38, 37), (4, 4)] {
            let data_type = DataType::Decimal128(precision, scale);
            let field = Arc::new(Field::new("AMOUNT", data_type.clone(), true));
            let column: Arc<Column> = Arc::from(builder.build(&field, &type_ops).unwrap());
            assert_eq!(column.original_sql_str(), Some("NUMBER"));
            assert_eq!(column.data_type(), format!("NUMBER({precision},{scale})"));

            let schema = columns_to_schema(&type_ops, &[column], "unit_test.decimal").unwrap();
            assert_eq!(schema.field(0).data_type(), &data_type);
            assert_eq!(
                type_ops
                    .get_original_sql_type_from_field(schema.field(0))
                    .unwrap(),
                format!("NUMBER({precision},{scale})")
            );
        }
    }

    #[test]
    fn column_sql_type_preserves_explicit_types_and_missing_metadata() {
        for (sql_type, precision, scale) in [
            ("NUMBER(9,2)", Some(11), Some(4)),
            ("VARCHAR(40)", None, None),
            ("TIMESTAMP_NTZ(6)", Some(6), None),
            ("NUMBER", Some(11), None),
            ("NUMBER", None, Some(4)),
        ] {
            let column = Column::new(
                AdapterType::Snowflake,
                "VALUE".to_string(),
                sql_type.to_string(),
                None,
                precision,
                scale,
            );
            assert_eq!(column_sql_type(&column), sql_type);
        }
    }
}
