use arrow::datatypes::DataType;
use chrono::{DateTime, Utc};
use dbt_adapter::{
    Adapter,
    relation::{RelationObject, create_relation_from_node, do_create_relation},
};
use dbt_adapter_core::AdapterType;
use dbt_adapter_engine::error::into_fs_error;
use dbt_agate::AgateTable;
use dbt_common::constants::{DBT_FRESHNESS_JSON, DBT_SOURCES_JSON, default_metadata_dir};
use dbt_common::io_args::{ClapResourceType, IoArgs, ShowOptions};
use dbt_common::tracing::dbt_emit::emit_info_log_message;
use dbt_common::tracing::event_info::store_event_attributes;
use dbt_common::tracing::span_info::{record_span_status_with_attrs, update_span_attrs};
use dbt_common::tracing::{
    dbt_emit::{
        emit_error_log_from_fs_error, emit_info_progress_message, emit_warn_log_from_fs_error,
        emit_warn_log_message,
    },
    emit::{create_info_span, emit_info_event},
};
use dbt_common::{
    CodeLocationWithFile, ErrorCode, FsError, FsResult, err, fs_err, stdfs::File, unexpected_fs_err,
};
use dbt_dag::schedule::Schedule;
use dbt_jinja_ctx::{CompileBaseCtx, CustomSqlRenderCtx, DummyConfig, JinjaObject, OperationCtx};
use dbt_jinja_utils::{
    jinja_environment::JinjaEnv,
    phases::{build_compile_base_ctx, run::build_run_node_ctx},
};
use dbt_schemas::jinja_node::LazyNodeContext;
use dbt_schemas::schemas::telemetry::{ExecutionPhase, PhaseExecuted};
use dbt_schemas::schemas::{
    DbtModel, DbtSource, FreshnessNodeRef, FreshnessResultsArtifact, FreshnessResultsMetadata,
    FreshnessResultsNode, InternalDbtNodeAttributes, NodePathKind,
    common::{FreshnessDefinition, FreshnessPeriod, FreshnessRules, FreshnessStatus},
    is_freshness_node,
    relations::base::BaseRelation,
    serialization_utils::SerializationMode,
};
use dbt_schemas::state::ResolverState;
use dbt_tasks_core::PreTaskRunData;
use dbt_tasks_core::task::run_blocking_task_operation;
use dbt_telemetry::{
    ArtifactType, ArtifactWritten, NodeOutcome, NodeProcessed, NodeType, ProgressMessage,
    ShowResult, SourceFreshnessDetail, SourceFreshnessOutcome, node_processed,
    update_dbt_core_event_code_for_node_processed_end,
};
use futures::future::join_all;
use itertools::Itertools;
use minijinja::value::{OverlayMap, Value};
use std::collections::HashMap;
use std::path::Path;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use tracing::Instrument;

#[derive(Debug, Clone)]
pub struct FreshnessResult {
    pub max_loaded_at: DateTime<Utc>,
    pub snapshotted_at: DateTime<Utc>,
    pub age: i64,
    pub status: FreshnessStatus,
    /// Seconds the check took; `None` when it was not timed, as for a metadata-only pass.
    pub execution_time: Option<f64>,
}

/// What a freshness pass produced: a result per node it could measure, and the message for
/// each node it could not.
#[derive(Debug, Default)]
pub struct FreshnessRun {
    pub results: BTreeMap<String, FreshnessResult>,
    pub errors: BTreeMap<String, String>,
}

impl FreshnessResult {
    pub fn from(
        max_loaded_at: DateTime<Utc>,
        snapshotted_at: DateTime<Utc>,
        age: i64,
    ) -> FreshnessResult {
        FreshnessResult {
            max_loaded_at,
            snapshotted_at,
            age,
            status: FreshnessStatus::Pass,
            execution_time: None,
        }
    }
}

pub struct FreshnessTimestamps(pub BTreeMap<String, FreshnessResult>);

impl PreTaskRunData for FreshnessTimestamps {
    fn get(&self, node_id: &str) -> Option<String> {
        self.0.get(node_id).map(|r| r.max_loaded_at.to_string())
    }
}

fn period_to_seconds(period: &FreshnessPeriod) -> i64 {
    match period {
        FreshnessPeriod::second => 1,
        FreshnessPeriod::minute => 60,
        FreshnessPeriod::hour => 60 * 60,
        FreshnessPeriod::day => 60 * 60 * 24,
    }
}

pub fn calculate_seconds(freshness: &FreshnessRules) -> FsResult<i64> {
    // F2 safety net: parse-time validation now demotes a partially-populated
    // freshness rule to a warning so `parse` / `run` / `build` are not
    // aborted. When the rule is actually consumed (e.g. by
    // `dbt source freshness`), revalidate and surface the same `dbt1007`
    // error rather than panicking on the missing field.
    FreshnessRules::validate(Some(freshness))?;
    let count = freshness.count.ok_or_else(|| {
        fs_err!(
            ErrorCode::InvalidArgument,
            "count and period are required when freshness is provided, count: {:?}, period: {:?}",
            freshness.count,
            freshness.period
        )
    })?;
    let period = freshness.period.as_ref().ok_or_else(|| {
        fs_err!(
            ErrorCode::InvalidArgument,
            "count and period are required when freshness is provided, count: {:?}, period: {:?}",
            freshness.count,
            freshness.period
        )
    })?;
    Ok(count * period_to_seconds(period))
}

const MAX_LOADED_AT_COLUMN: usize = 0;
const SNAPSHOTTED_AT_COLUMN: usize = 1;

/// `dbt source freshness` keeps its own wording verbatim: the message is
/// user-visible and predates the unified command, so only the new spelling
/// mentions models.
fn nothing_to_do_message(sources_only: bool) -> &'static str {
    if sources_only {
        "Nothing to do. No sources with freshness config."
    } else {
        "Nothing to do. No sources or models with a freshness config."
    }
}

/// Parse time only warns on a partial rule, so the `dbt1007` error has to surface
/// here. Up front, because failing inside the results loop would discard every
/// other node's already-measured result before any artifact is written.
fn validate_freshness_rules_early(node: &dyn FreshnessNodeRef) -> FsResult<()> {
    let criteria = node.freshness_criteria();
    let loc = node.common().name_span.start.clone();
    FreshnessRules::validate(criteria.error_after.as_ref())
        .map_err(|e| e.with_location(loc.clone()))?;
    FreshnessRules::validate(criteria.warn_after.as_ref()).map_err(|e| e.with_location(loc))?;
    Ok(())
}

/// A rule with neither `count` nor `period` is an unset threshold, which is what a source
/// inheriting only some of its thresholds from its parent carries; a half-set one is still
/// the `dbt1007` error.
fn threshold_seconds(rule: Option<&FreshnessRules>) -> FsResult<Option<i64>> {
    match rule {
        Some(r) if r.count.is_none() && r.period.is_none() => Ok(None),
        Some(r) => calculate_seconds(r).map(Some),
        None => Ok(None),
    }
}

/// Revalidates on the way through: parse time only warns on a partial rule.
fn evaluate_freshness_thresholds(
    criteria: &FreshnessDefinition,
    age: i64,
) -> FsResult<(FreshnessStatus, SourceFreshnessOutcome)> {
    let error_after = threshold_seconds(criteria.error_after.as_ref())?;
    let warn_after = threshold_seconds(criteria.warn_after.as_ref())?;

    if error_after.is_some_and(|threshold| age > threshold) {
        Ok((
            FreshnessStatus::Error,
            SourceFreshnessOutcome::OutcomeFailed,
        ))
    } else if warn_after.is_some_and(|threshold| age > threshold) {
        Ok((FreshnessStatus::Warn, SourceFreshnessOutcome::OutcomeWarned))
    } else {
        Ok((FreshnessStatus::Pass, SourceFreshnessOutcome::OutcomePassed))
    }
}

/// `None` when the node declares neither key, and so belongs to the batch
/// metadata pre-pass instead.
#[allow(clippy::too_many_arguments)]
async fn measure_query_based_freshness(
    node: &dyn FreshnessNodeRef,
    adapter_type: AdapterType,
    jinja_env: &Arc<JinjaEnv>,
    compile_base: &CompileBaseCtx,
    io_args: &IoArgs,
    dependencies: BTreeSet<String>,
) -> (FsResult<Option<FreshnessResult>>, Vec<FsError>) {
    let mut result = None;
    let mut warnings = Vec::new();

    let loaded_at_field = node.get_loaded_at_field();
    if !loaded_at_field.is_empty() {
        let filter = node.get_freshness_filter().unwrap_or("");
        match calculate_freshness(
            loaded_at_field,
            filter,
            node,
            adapter_type,
            jinja_env,
            compile_base,
            io_args,
            dependencies.clone(),
            &mut warnings,
        )
        .await
        {
            Ok(r) => result = Some(r),
            Err(e) => return (Err(e), warnings),
        }
    }

    // `loaded_at_query` wins when both are set, as before.
    let loaded_at_query = node.get_loaded_at_query();
    if !loaded_at_query.is_empty() {
        match calculate_freshness_custom_sql(
            loaded_at_query,
            node,
            adapter_type,
            jinja_env,
            compile_base,
            io_args,
            dependencies,
            &mut warnings,
        )
        .await
        {
            Ok(r) => result = Some(r),
            Err(e) => return (Err(e), warnings),
        }
    }

    (Ok(result), warnings)
}

/// Runs one node's freshness check for `join_all`.
///
/// Don't wrap this in another `TaskOp::Blocking` -- it already dispatches to
/// the pool internally, and nesting can deadlock the pool.
#[allow(clippy::too_many_arguments)]
async fn measure_one_node<N>(
    node: N,
    unique_id: String,
    kind_label_lower: String,
    adapter_type: AdapterType,
    jinja_env: Arc<JinjaEnv>,
    compile_base: CompileBaseCtx,
    io_args: IoArgs,
    dependencies: BTreeSet<String>,
) -> (
    String,
    String,
    FsResult<Option<FreshnessResult>>,
    Vec<FsError>,
)
where
    N: FreshnessNodeRef + Send + 'static,
{
    let started = std::time::Instant::now();
    let (mut result, warnings) = measure_query_based_freshness(
        &node,
        adapter_type,
        &jinja_env,
        &compile_base,
        &io_args,
        dependencies,
    )
    .await;
    if let Ok(Some(measured)) = result.as_mut() {
        measured.execution_time = Some(started.elapsed().as_secs_f64());
    }
    (unique_id, kind_label_lower, result, warnings)
}

#[allow(clippy::too_many_arguments)]
#[tracing::instrument(skip_all, level = "trace")]
pub async fn calculate_freshness(
    loaded_at_field: &str,
    filter: &str,
    node: &dyn FreshnessNodeRef,
    adapter_type: AdapterType,
    jinja_env: &Arc<JinjaEnv>,
    compile_base: &CompileBaseCtx,
    io_args: &IoArgs,
    dependencies: BTreeSet<String>,
    warnings: &mut Vec<FsError>,
) -> FsResult<FreshnessResult> {
    let relation = node
        .base()
        .relation_name
        .as_ref()
        .ok_or_else(|| unexpected_fs_err!("{} needs a relation name", node.kind_label()))?
        .as_str();
    let macro_expr = if filter.is_empty() {
        "collect_freshness(__dbt_freshness_relation, __dbt_freshness_loaded_at_field).table"
    } else {
        "collect_freshness(__dbt_freshness_relation, __dbt_freshness_loaded_at_field, __dbt_freshness_filter).table"
    };
    let macro_args = [
        ("__dbt_freshness_relation", relation),
        ("__dbt_freshness_loaded_at_field", loaded_at_field),
        ("__dbt_freshness_filter", filter),
    ];

    calculate_freshness_common(
        macro_expr,
        &macro_args,
        node,
        adapter_type,
        jinja_env,
        compile_base,
        io_args,
        dependencies,
        "loaded_at_field",
        warnings,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
#[tracing::instrument(skip_all, level = "trace")]
pub async fn calculate_freshness_custom_sql(
    loaded_at_query: &str,
    node: &dyn FreshnessNodeRef,
    adapter_type: AdapterType,
    jinja_env: &Arc<JinjaEnv>,
    compile_base: &CompileBaseCtx,
    io_args: &IoArgs,
    dependencies: BTreeSet<String>,
    warnings: &mut Vec<FsError>,
) -> FsResult<FreshnessResult> {
    let relation = node
        .base()
        .relation_name
        .as_ref()
        .ok_or_else(|| unexpected_fs_err!("{} needs a relation name", node.kind_label()))?
        .as_str();

    // Create a context with `this` relation for rendering the loaded_at_query
    // This allows users to use {{this}} in their loaded_at_query to reference the source table
    let this_relation = RelationObject::new(Arc::from(
        do_create_relation(
            adapter_type,
            node.base().database.clone(),
            node.base().schema.clone(),
            Some(node.base().alias.clone()),
            None,
            node.base().quoting,
        )
        .map_err(|e| {
            fs_err!(
                code => ErrorCode::Unexpected,
                loc => node.get_node_path(NodePathKind::Definition, io_args.in_dir.as_path(), io_args.out_dir.as_path()).into_owned(),
                "Failed to create 'this' relation for {} '{}': {}",
                node.kind_label().to_lowercase(),
                node.common().unique_id,
                e
            )
        })?,
    ))
    .into_value();

    // Pre-render context: operation scope (base + no-op `config`) plus
    // `this`/`database`/`schema`/`identifier` so loaded_at_query can reference
    // `{{ this }}`. Rendered typed, no BTreeMap.
    let render_context = CustomSqlRenderCtx {
        operation: OperationCtx {
            base: compile_base.clone(),
            config: JinjaObject::new(DummyConfig {}),
        },
        this: this_relation,
        database: node.base().database.clone(),
        schema: node.base().schema.clone(),
        identifier: node.base().alias.clone(),
    };

    // Pre-render the loaded_at_query to resolve any Jinja expressions like {{this}}
    let source_path = node
        .get_node_path(
            NodePathKind::Definition,
            io_args.in_dir.as_path(),
            io_args.out_dir.as_path(),
        )
        .into_owned();
    // A user's `loaded_at_query` can call a macro that reaches the adapter, so
    // this render goes to the blocking pool like the `collect_freshness`
    // expression below it: every database connection must be created by a
    // `dbt-runtime` worker thread.
    let rendered_query = {
        let jinja_env = Arc::clone(jinja_env);
        let loaded_at_query = loaded_at_query.to_owned();
        run_blocking_task_operation(move || -> FsResult<String> {
            jinja_env
                .render_named_str(
                    &source_path.to_string_lossy(),
                    &loaded_at_query,
                    &render_context,
                    &[],
                )
                .map_err(|e| {
                    let loc = e.significant_span().map(|span| {
                        CodeLocationWithFile::new(
                            span.start_line,
                            span.start_col,
                            span.start_offset,
                            source_path.clone(),
                        )
                    });
                    let fs_err = FsError::from_jinja_err(e, "Failed to render the Jinja str");
                    match loc {
                        Some(loc) => fs_err.with_location(loc),
                        None => fs_err.with_location(source_path.clone()),
                    }
                    .into()
                })
        })
        .await??
    };
    let macro_args = [
        ("__dbt_freshness_relation", relation),
        ("__dbt_freshness_loaded_at_query", rendered_query.as_str()),
    ];

    calculate_freshness_common(
        "collect_freshness_custom_sql(__dbt_freshness_relation, __dbt_freshness_loaded_at_query).table",
        &macro_args,
        node,
        adapter_type,
        jinja_env,
        compile_base,
        io_args,
        dependencies,
        "loaded_at_query",
        warnings,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
#[tracing::instrument(skip_all, level = "trace")]
async fn calculate_freshness_common(
    macro_expr: &'static str,
    macro_args: &[(&str, &str)],
    node: &dyn FreshnessNodeRef,
    adapter_type: AdapterType,
    jinja_env: &Arc<JinjaEnv>,
    compile_base: &CompileBaseCtx,
    io_args: &IoArgs,
    dependencies: BTreeSet<String>,
    error_message: &str,
    warnings: &mut Vec<FsError>,
) -> FsResult<FreshnessResult> {
    let context = build_run_node_ctx(
        node,
        &node.serialized_config(),
        adapter_type,
        None,
        compile_base,
        io_args,
        ExecutionPhase::Run,
        None,
        dependencies,
    );

    // The user's strings reach the macro as context variables, not as literals
    // in the expression source, so they never go through Jinja string escaping.
    let mut context = OverlayMap::extending(&Value::from_serialize(&context));
    for (name, value) in macro_args {
        context.insert(*name, Value::from(*value));
    }
    let context = Value::from_object(context);

    // The `collect_freshness` macros query the warehouse, so the expression has
    // to be evaluated on the blocking pool: every database connection must be
    // created by a `dbt-runtime` worker thread.
    let table = {
        let jinja_env = Arc::clone(jinja_env);
        run_blocking_task_operation(move || {
            let expr = jinja_env.compile_expression(macro_expr)?;
            expr.eval(&context, &[])?
                .downcast_object::<AgateTable>()
                .ok_or_else(|| unexpected_fs_err!("Agate table expected"))
        })
        .await??
    };

    freshness_from_table(&table, node, error_message, io_args, warnings)
}

fn freshness_from_table(
    table: &AgateTable,
    node: &dyn FreshnessNodeRef,
    error_message: &str,
    io_args: &IoArgs,
    warnings: &mut Vec<FsError>,
) -> FsResult<FreshnessResult> {
    let batch = table.original_record_batch();

    // check if table has one row and 2 columns, if not raise an error
    if batch.num_rows() != 1 || batch.num_columns() != 2 {
        return err!(
            code => ErrorCode::FreshnessConfigInvalid,
            loc => node.get_node_path(NodePathKind::Definition, io_args.in_dir.as_path(), io_args.out_dir.as_path()).into_owned(),
            "{} '{}' freshness result table should have 1 row and 2 columns, but got {} rows and {} columns",
            node.kind_label(),
            node.common().unique_id,
            batch.num_rows(),
            batch.num_columns()
        );
    }

    let max_loaded_at = validate_and_extract_datetime(
        table,
        MAX_LOADED_AT_COLUMN,
        node,
        error_message,
        io_args,
        warnings,
    )?;

    let snapshotted_at = validate_and_extract_datetime(
        table,
        SNAPSHOTTED_AT_COLUMN,
        node,
        error_message,
        io_args,
        warnings,
    )?;

    let age = snapshotted_at
        .signed_duration_since(max_loaded_at)
        .num_seconds();
    let result = FreshnessResult::from(max_loaded_at, snapshotted_at, age);

    Ok(result)
}

fn validate_and_extract_datetime(
    table: &AgateTable,
    column_index: usize,
    node: &dyn FreshnessNodeRef,
    error_message: &str,
    io_args: &IoArgs,
    warnings: &mut Vec<FsError>,
) -> FsResult<DateTime<Utc>> {
    use arrow::array::Array as _;

    let column = validate_and_extract_timestamp_column(
        &table.original_record_batch(),
        column_index,
        node,
        error_message,
        io_args,
        warnings,
    )?;
    // A NULL timestamp (e.g. a `loaded_at_field` over no rows) reads as the Unix epoch,
    // so the source is reported stale rather than failing.
    if column.is_null(0) {
        return Ok(DateTime::UNIX_EPOCH);
    }
    table.timestamp(0, column_index as isize).ok_or_else(|| fs_err!(
        code => ErrorCode::ColumnTypeMismatch,
        loc => node.get_node_path(NodePathKind::Definition, io_args.in_dir.as_path(), io_args.out_dir.as_path()).into_owned(),
        "{} '{}' {} returned a NULL or unreadable timestamp",
        node.kind_label(), node.common().unique_id, error_message
    ))
}

/// Whether a source takes part in the freshness pass that state-aware orchestration
/// (`dbt build` / `dbt run`) runs before the task runner, to decide whether downstream
/// models must rebuild.
///
/// A source opts out of freshness with the documented escape hatch
/// `config: freshness: null`, which is the *only* way `__source_attr__.freshness` ends up
/// `None`: a source that configures nothing still resolves to an empty `FreshnessDefinition`
/// (see `merge_freshness_unwrapped` in `dbt-parser`'s `resolve_sources`, META-5461), so those
/// sources keep their metadata tracked here. An opted-out source has no rule to evaluate, so
/// querying `INFORMATION_SCHEMA.TABLES` for it buys nothing and warns for objects that don't
/// live there at all — e.g. Snowflake SEQUENCE objects declared as sources, which is what
/// dbt-labs/dbt-core#14534 reported.
///
/// A `loaded_at_field` / `loaded_at_query` is still honored on an opted-out source: the user
/// named a column/query to measure freshness from, so it is measured.
///
/// Skipped sources have no entry in the returned results, which the run-cache treats like any
/// other source without freshness data: the source counts as just-updated and its dependents
/// rebuild.
fn collects_freshness_during_build(node: &DbtSource) -> bool {
    node.__source_attr__.freshness.is_some()
        || !node.get_loaded_at_field().is_empty()
        || !node.get_loaded_at_query().is_empty()
}

/// This function is used to calculate the freshness of the sources and extended models.
/// Whether `ty` survives `--resource-type`/`--exclude-resource-type` filtering.
///
/// Shared between [`run_freshness`] (gating which nodes are actually measured) and
/// [`selection_contains_source`] (gating the `sources.json` write guard), so the two
/// can never disagree about whether sources are in scope for a given invocation.
fn resource_type_allowed(
    ty: ClapResourceType,
    resource_types: &[ClapResourceType],
    exclude_resource_types: &[ClapResourceType],
) -> bool {
    (resource_types.is_empty() || resource_types.contains(&ty))
        && !exclude_resource_types.contains(&ty)
}

#[allow(clippy::too_many_arguments)]
pub async fn run_freshness(
    io_args: &IoArgs,
    schedule: &Schedule<String>,
    resolver_state: &ResolverState,
    adapter: Arc<Adapter>,
    env: &Arc<JinjaEnv>,
    is_freshness_command: bool,
    check_all: bool,
    sources_only: bool,
    resource_types: &[ClapResourceType],
    exclude_resource_types: &[ClapResourceType],
) -> FsResult<BTreeMap<String, FreshnessResult>> {
    run_freshness_with_errors(
        io_args,
        schedule,
        resolver_state,
        adapter,
        env,
        is_freshness_command,
        check_all,
        sources_only,
        resource_types,
        exclude_resource_types,
    )
    .await
    .map(|run| run.results)
}

/// [`run_freshness`], also returning the message for every node whose check failed, so a
/// caller recording the run can say why a node has no result.
#[tracing::instrument(
    skip_all,
    fields(
        _e = ?store_event_attributes(PhaseExecuted::start_general(ExecutionPhase::FreshnessAnalysis)),
    )
)]
#[allow(clippy::cognitive_complexity)]
#[allow(clippy::too_many_arguments)]
pub async fn run_freshness_with_errors(
    io_args: &IoArgs,
    schedule: &Schedule<String>,
    resolver_state: &ResolverState,
    adapter: Arc<Adapter>,
    env: &Arc<JinjaEnv>,
    is_freshness_command: bool,
    check_all: bool,
    sources_only: bool,
    resource_types: &[ClapResourceType],
    exclude_resource_types: &[ClapResourceType],
) -> FsResult<FreshnessRun> {
    // Frontier nodes (upstream dependencies of a selected node that are not
    // themselves selected) are chained in below regardless of selection, so a
    // source read by an included model would otherwise always be measured —
    // bypassing `--exclude-resource-type source`/`--resource-type model`. Gate
    // each resource type explicitly here rather than relying solely on the
    // generic scheduler-level filter over `selected_nodes`.
    let sources_allowed = resource_type_allowed(
        ClapResourceType::Source,
        resource_types,
        exclude_resource_types,
    );
    let models_allowed = resource_type_allowed(
        ClapResourceType::Model,
        resource_types,
        exclude_resource_types,
    );

    // First, collect all sources and extended models
    let set_of_nodes = schedule
        .all_selected_nodes
        .clone()
        .into_iter()
        .chain(schedule.frontier_nodes.clone().into_iter())
        .collect::<BTreeSet<_>>();

    let mut sources = if sources_allowed {
        set_of_nodes
            .iter()
            .map(|unique_id| {
                resolver_state
                    .nodes
                    .get_node(unique_id)
                    .ok_or_else(|| unexpected_fs_err!("Node must be resolved"))
            })
            .filter_map_ok(|node| node.as_any().downcast_ref::<DbtSource>())
            .collect::<Result<Vec<_>, _>>()?
    } else {
        vec![]
    };

    if is_freshness_command {
        for node in sources.iter() {
            validate_freshness_rules_early(*node)?;
        }
    }

    // Build-time freshness handles models through the extended-model path below.
    let sla_models = if is_freshness_command && !sources_only && models_allowed {
        set_of_nodes
            .iter()
            .map(|unique_id| {
                resolver_state
                    .nodes
                    .get_node(unique_id)
                    .ok_or_else(|| unexpected_fs_err!("Node must be resolved"))
            })
            .filter_map_ok(|node| {
                if is_freshness_node(node) {
                    node.as_any().downcast_ref::<DbtModel>()
                } else {
                    None
                }
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        vec![]
    };

    // `sla_models` is only populated for the freshness command, so no extra gate.
    for node in sla_models.iter() {
        validate_freshness_rules_early(*node)?;
    }

    // If we are not checking all
    let extended_models = if is_freshness_command {
        if !check_all {
            sources = sources
                .into_iter()
                .filter(|node| {
                    node.__source_attr__
                        .freshness
                        .as_ref()
                        .is_some_and(|f| f.error_after.is_some() || f.warn_after.is_some())
                })
                .collect::<Vec<_>>();
        }
        // If this is a source freshness command, then we don't need to check extended models
        vec![]
    } else {
        sources.retain(|node| collects_freshness_during_build(node));

        // If this is not a source freshness command, then we need to check extended models
        set_of_nodes
            .iter()
            .map(|unique_id| {
                resolver_state
                    .nodes
                    .get_node(unique_id)
                    .ok_or_else(|| unexpected_fs_err!("Node must be resolved"))
            })
            .filter_map_ok(|node| {
                if node.is_extended_model() {
                    node.as_any().downcast_ref::<DbtModel>()
                } else {
                    None
                }
            })
            .collect::<Result<Vec<_>, _>>()?
    };

    // Early out if we have nothing to check freshness for
    if sources.is_empty() && sla_models.is_empty() && extended_models.is_empty() {
        // If this is a freshness command, issue "Nothing to do" message.
        if is_freshness_command {
            emit_warn_log_message(
                ErrorCode::FreshnessConfigInvalid,
                nothing_to_do_message(sources_only),
            );
        }
        return Ok(FreshnessRun::default());
    }

    // Create spans for all sources BEFORE issuing any queries
    // These spans will be updated with outcomes after freshness is calculated.
    // When freshness is collected as part of a build rather than by
    // `dbt source freshness`, no spans are created so users are not confused by
    // extra counts of processed nodes. We instead issue a progress log line.
    let node_spans: HashMap<&str, tracing::Span> = if is_freshness_command {
        let sources = sources.iter().map(|node| *node as &dyn FreshnessNodeRef);
        let models = sla_models.iter().map(|node| *node as &dyn FreshnessNodeRef);
        sources
            .chain(models)
            .map(|node| {
                let node_processed_event = node.get_node_processed_event(
                    Some(ExecutionPhase::FreshnessAnalysis),
                    io_args.in_dir.as_path(),
                    io_args.out_dir.as_path(),
                    true,
                );
                let span = create_info_span(node_processed_event);
                (node.common().unique_id.as_str(), span)
            })
            .collect()
    } else {
        HashMap::new()
    };

    // Build the typed compile base once for the whole freshness pass and
    // thread `&CompileBaseCtx` into the node contexts below.
    let namespace_keys: Vec<String> = env
        .env
        .get_macro_namespace_registry()
        .map(|r| r.keys().map(|k| k.to_string()).collect())
        .unwrap_or_default();
    let compile_base = build_compile_base_ctx(
        resolver_state.node_resolver.clone(),
        &resolver_state.root_project_name,
        &resolver_state.nodes,
        resolver_state.defer_nodes.as_ref(),
        resolver_state.runtime_config.clone(),
        namespace_keys,
        None,
    );

    let results = run_freshness_with_spans(
        &sources,
        &sla_models,
        &extended_models,
        resolver_state,
        adapter,
        env,
        &compile_base,
        io_args,
        is_freshness_command,
        &node_spans,
    )
    .await;

    if is_freshness_command && let Err(ref err) = results {
        let error_message = err.to_string();
        for span in node_spans.values() {
            record_span_status_with_attrs(
                span,
                |attrs| {
                    if let Some(node_processed) = attrs.downcast_mut::<NodeProcessed>() {
                        node_processed.node_outcome = NodeOutcome::Error as i32;
                        update_dbt_core_event_code_for_node_processed_end(node_processed);
                    }
                },
                Some(error_message.as_str()),
            );
        }
    }

    // node_spans are dropped here, which closes the spans and emits the end events
    results
}

#[allow(clippy::too_many_arguments)]
async fn run_freshness_with_spans(
    sources: &Vec<&DbtSource>,
    sla_models: &Vec<&DbtModel>,
    extended_models: &Vec<&DbtModel>,
    resolver_state: &ResolverState,
    adapter: Arc<Adapter>,
    env: &Arc<JinjaEnv>,
    compile_base: &CompileBaseCtx,
    io_args: &IoArgs,
    is_freshness_command: bool,
    node_spans: &HashMap<&str, tracing::Span>,
) -> FsResult<FreshnessRun> {
    let mut results: BTreeMap<String, FreshnessResult> = BTreeMap::new();
    // Collect all relations that do not specify a 'loaded_at' field or a custom sql query.
    let (relations, name_map) = collect_relations(
        sources,
        sla_models,
        extended_models,
        resolver_state.adapter_type,
    )?;

    // Get the freshness information for the collected source relations.
    if !relations.is_empty()
        && let Some(metadata_adapter) = adapter.metadata_adapter()
    {
        let freshness_result = metadata_adapter
            .freshness(&relations, adapter.cancellation_token())
            .await
            .map_err(into_fs_error);

        // When freshness is collected as part of a build, metadata query failures
        // (e.g. authorization errors for databases the role cannot access) should not
        // fail the build. Sources without freshness data will be handled by the
        // downstream fallback (treated as updated).
        let freshness = match freshness_result {
            Ok(f) => f,
            Err(e) if !is_freshness_command => {
                emit_warn_log_message(
                    ErrorCode::FreshnessMetadataWarning,
                    format!(
                        "Failed to extract freshness metadata: {e}. Affected sources will be treated as updated."
                    ),
                );
                BTreeMap::new()
            }
            Err(e) => return Err(e),
        };

        let snapshotted_at = Utc::now();
        for (relation, metadata) in freshness {
            let unique_ids = name_map
                .get(&relation)
                .ok_or_else(|| unexpected_fs_err!("key must exist"))?;
            let mut max_loaded_at = metadata.last_altered;
            if metadata.is_view {
                // Views are considered to have fresh data by default.
                max_loaded_at = snapshotted_at;
                // Only show warning for sources, not models
                for unique_id in unique_ids {
                    if unique_id.starts_with("source.") {
                        emit_warn_log_message(
                            ErrorCode::FreshnessConfigInvalid,
                            format!(
                                "{} is a view with no 'loaded_at_field' or 'loaded_at_query' so will always be considered fresh",
                                unique_id
                            ),
                        );
                    }
                }
            }
            let freshness_result = FreshnessResult::from(
                max_loaded_at,
                snapshotted_at,
                snapshotted_at.timestamp() - max_loaded_at.timestamp(),
            );
            for unique_id in unique_ids {
                results.insert(unique_id.clone(), freshness_result.clone());
            }
        }
    }

    // Run 'loaded_at' and custom queries concurrently — see
    // `measure_one_node` for why a plain sequential `.await` loop here
    // would not actually overlap the warehouse queries.
    let dependencies: BTreeSet<String> = resolver_state
        .runtime_config
        .dependencies
        .keys()
        .cloned()
        .collect();
    let mut errors: BTreeMap<String, String> = BTreeMap::new();
    let mut node_errors: HashMap<String, Box<FsError>> =
        HashMap::with_capacity(sources.len() + sla_models.len());
    let adapter_type = resolver_state.adapter_type;

    let source_tasks = sources.iter().map(|node| {
        let node_span = node_spans
            .get(node.__common_attr__.unique_id.as_str())
            .cloned()
            .unwrap_or_else(tracing::Span::current);
        measure_one_node(
            (*node).clone(),
            node.__common_attr__.unique_id.clone(),
            node.kind_label().to_lowercase(),
            adapter_type,
            env.clone(),
            compile_base.clone(),
            io_args.clone(),
            dependencies.clone(),
        )
        .instrument(node_span)
    });
    let sla_tasks = sla_models.iter().map(|node| {
        let node_span = node_spans
            .get(node.__common_attr__.unique_id.as_str())
            .cloned()
            .unwrap_or_else(tracing::Span::current);
        measure_one_node(
            (*node).clone(),
            node.__common_attr__.unique_id.clone(),
            node.kind_label().to_lowercase(),
            adapter_type,
            env.clone(),
            compile_base.clone(),
            io_args.clone(),
            dependencies.clone(),
        )
        .instrument(node_span)
    });
    // Both batches still run concurrently with each other, not sequentially.
    let (source_results, sla_results) = futures::join!(join_all(source_tasks), join_all(sla_tasks));

    for (unique_id, kind_label_lower, outcome, warnings) in
        source_results.into_iter().chain(sla_results)
    {
        // Emitted regardless of `outcome`, so a later step's error doesn't drop warnings.
        for warning in warnings {
            emit_warn_log_from_fs_error(warning);
        }
        match outcome {
            Ok(node_result) => {
                if let Some(result) = node_result {
                    results.insert(unique_id, result);
                }
            }
            Err(e) if !is_freshness_command => {
                emit_warn_log_message(
                    ErrorCode::FreshnessMetadataWarning,
                    format!(
                        "Failed to calculate freshness for {kind_label_lower} '{unique_id}': {e}. It will be treated as updated, and dependent models will rebuild.",
                    ),
                );
            }
            Err(e) => {
                node_errors.insert(unique_id, e);
            }
        }
    }

    let reported_nodes = sources
        .iter()
        .map(|node| *node as &dyn FreshnessNodeRef)
        .chain(sla_models.iter().map(|node| *node as &dyn FreshnessNodeRef));
    for node in reported_nodes {
        let kind = node.kind_label().to_lowercase();
        if let Some(result) = results.get_mut(&node.common().unique_id) {
            if !is_freshness_command {
                // Emit a freshness info log when freshness is collected as part of a
                // build. The source freshness command generates `NodeProcessed`, so it
                // does not need this.
                emit_info_progress_message(ProgressMessage::new_from_action_and_target(
                    "Freshness".to_string(),
                    format!(
                        "{} last updated {} ago",
                        node.common().unique_id,
                        humantime::format_duration(std::time::Duration::from_secs(
                            result.age as u64
                        ))
                    ),
                ));
            }
            let (status, freshness_outcome) =
                evaluate_freshness_thresholds(&node.freshness_criteria(), result.age)?;
            result.status = status;

            // Update the span status with freshness outcome
            // The span was created before the queries, now we update it with the result
            if is_freshness_command {
                if let Some(span) = node_spans.get(node.common().unique_id.as_str()) {
                    update_span_attrs(span, |ev: &mut NodeProcessed| {
                        ev.node_outcome = NodeOutcome::Success as i32;
                        ev.node_outcome_detail =
                            Some(node_processed::NodeOutcomeDetail::NodeFreshnessOutcome(
                                SourceFreshnessDetail {
                                    node_freshness_outcome: freshness_outcome as i32,
                                    age_seconds: Some(result.age),
                                },
                            ));
                        update_dbt_core_event_code_for_node_processed_end(ev);
                    });
                }

                // Emit error/warn logs for source freshness command (for backward compatibility)
                if freshness_outcome == SourceFreshnessOutcome::OutcomeFailed {
                    let err = fs_err!(
                        code => ErrorCode::StaleSource,
                        loc => node.get_node_path(NodePathKind::Definition, io_args.in_dir.as_path(), io_args.out_dir.as_path()).into_owned(),
                        "Stale {} {}",
                        kind,
                        node.common().unique_id
                    );
                    emit_error_log_from_fs_error(*err);
                } else if freshness_outcome == SourceFreshnessOutcome::OutcomeWarned {
                    let err = fs_err!(
                        code => ErrorCode::StaleSource,
                        loc => node.get_node_path(NodePathKind::Definition, io_args.in_dir.as_path(), io_args.out_dir.as_path()).into_owned(),
                        "Stale {} {}",
                        kind,
                        node.common().unique_id
                    );
                    emit_warn_log_from_fs_error(*err);
                }
            }
        } else if is_freshness_command {
            if let Some(span) = node_spans.get(node.common().unique_id.as_str()) {
                update_span_attrs(span, |ev: &mut NodeProcessed| {
                    ev.node_outcome = NodeOutcome::Error as i32;
                    update_dbt_core_event_code_for_node_processed_end(ev);
                });
            }
            let err = node_errors
                .remove(&node.common().unique_id)
                .unwrap_or_else(|| {
                    fs_err!(
                        code => ErrorCode::FreshnessMetadataWarning,
                        loc => node.common().name_span.start.clone(),
                        "Could not find freshness information for {kind} '{}'. Please verify that you have access to view metadata for this {kind} in the warehouse.",
                        node.common().unique_id
                    )
                });
            errors.insert(node.common().unique_id.clone(), err.to_string());
            emit_error_log_from_fs_error(*err);
        } else {
            // When freshness is collected as part of a build, missing freshness info is
            // non-fatal. The downstream task runner falls back to Utc::now() for sources
            // without results, conservatively forcing dependent models to rebuild.
            emit_warn_log_message(
                ErrorCode::FreshnessMetadataWarning,
                format!(
                    "Could not find freshness information for {kind} '{}'. The {kind} will be treated as updated, and dependent models will rebuild.",
                    node.common().unique_id
                ),
            );
        }
    }

    Ok(FreshnessRun { results, errors })
}

// Helper function to create relation and update name map
fn create_relation_and_map(
    node: &impl InternalDbtNodeAttributes,
    adapter_type: AdapterType,
    name_map: &mut BTreeMap<String, Vec<String>>,
) -> FsResult<Arc<dyn BaseRelation>> {
    let relation = create_relation_from_node(adapter_type, node, None)?;
    name_map
        .entry(relation.semantic_fqn())
        .or_default()
        .push(node.unique_id().to_string());
    Ok(relation.into())
}

/// `filter` only ever reaches SQL built from `loaded_at_field`/`loaded_at_query`;
/// the metadata-only ("last altered") check has no query to filter. Mirrors
/// dbt-core's warning instead of silently dropping the config.
fn uses_metadata_check_warn_if_filter_ignored(node: &dyn FreshnessNodeRef) -> bool {
    let uses_metadata_check =
        node.get_loaded_at_field().is_empty() && node.get_loaded_at_query().is_empty();
    if uses_metadata_check && node.get_freshness_filter().is_some() {
        emit_warn_log_message(
            ErrorCode::FreshnessConfigInvalid,
            format!(
                "A filter cannot be applied to a metadata freshness check on {} '{}'",
                node.kind_label().to_lowercase(),
                node.common().unique_id
            ),
        );
    }
    uses_metadata_check
}

/// Return collection of relations and a map from relation FQN to node unique_ids.
///
/// Multiple source nodes from different packages may point to the same physical
/// table (same FQN). The map therefore uses `Vec<String>` so every unique_id
/// that shares a FQN receives freshness data.  The relations list is deduplicated
/// so the warehouse is queried only once per physical table.
#[allow(clippy::type_complexity)]
fn collect_relations(
    sources: &[&DbtSource],
    sla_models: &Vec<&DbtModel>,
    extended_models: &Vec<&DbtModel>,
    adapter_type: AdapterType,
) -> FsResult<(Vec<Arc<dyn BaseRelation>>, BTreeMap<String, Vec<String>>)> {
    let mut name_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut all_relations = Vec::new();

    // Collect relations from sources
    let source_relations = sources
        .iter()
        .filter(|node| uses_metadata_check_warn_if_filter_ignored(**node))
        .map(|node| create_relation_and_map(*node, adapter_type, &mut name_map))
        .collect::<FsResult<Vec<_>>>()?;

    all_relations.extend(source_relations);

    // Share the sources' single batch metadata call. Query-measured models are
    // excluded, same as sources.
    let sla_model_relations = sla_models
        .iter()
        .filter(|node| uses_metadata_check_warn_if_filter_ignored(**node))
        .map(|node| create_relation_and_map(*node, adapter_type, &mut name_map))
        .collect::<FsResult<Vec<_>>>()?;

    all_relations.extend(sla_model_relations);

    // Collect relations from extended models
    let model_relations = extended_models
        .iter()
        .map(|node| create_relation_and_map(*node, adapter_type, &mut name_map))
        .collect::<FsResult<Vec<_>>>()?;

    all_relations.extend(model_relations);

    // Deduplicate relations so each physical table is queried only once.
    // name_map already holds all unique_ids per FQN, so dropping duplicates
    // from the relations list is safe.
    let mut seen = BTreeSet::new();
    all_relations.retain(|r| seen.insert(r.semantic_fqn()));

    Ok((all_relations, name_map))
}

// Helper function to validate and extract timestamp column
fn validate_and_extract_timestamp_column(
    batch: &arrow::record_batch::RecordBatch,
    column_index: usize,
    node: &dyn FreshnessNodeRef,
    error_message: &str,
    io_args: &IoArgs,
    warnings: &mut Vec<FsError>,
) -> FsResult<arrow::array::ArrayRef> {
    match batch.column(column_index).data_type() {
        data_type
            if matches!(data_type, DataType::Timestamp(_, None))
                || dbt_adapter::sql_types::snowflake::is_timestamp_ntz(data_type).is_yes() =>
        {
            // No timezone info is attached so we issue a warning as we are about to make some timezone up.
            let err = fs_err!(
                code => ErrorCode::Unexpected,
                loc => node.get_node_path(NodePathKind::Definition, io_args.in_dir.as_path(), io_args.out_dir.as_path()).into_owned(),
                "{} '{}' {} has a timestamp type without a timezone, we will assume a UTC timezone",
                node.kind_label(),
                node.common().unique_id,
                error_message
            );
            // Collected, not emitted here, so concurrent checks don't log out of node order.
            warnings.push(*err);

            Ok(batch.column(column_index).clone())
        }
        data_type
            if matches!(data_type, DataType::Timestamp(_, Some(_)))
                || dbt_adapter::sql_types::snowflake::is_timestamp_ltz(data_type).is_yes()
                || dbt_adapter::sql_types::snowflake::is_timestamp_tz(data_type).is_yes() =>
        {
            Ok(batch.column(column_index).clone())
        }
        _ => {
            err!(
                code => ErrorCode::ColumnTypeMismatch,
                loc => node.get_node_path(NodePathKind::Definition, io_args.in_dir.as_path(), io_args.out_dir.as_path()).into_owned(),
                "{} '{}' {} should have a timestamp type, but got {} type",
                node.kind_label(),
                node.common().unique_id,
                error_message,
                batch.column(column_index).data_type()
            )
        }
    }
}

/// Whether the selection contains any source that would actually be measured.
///
/// Gates the `sources.json` write: a model-only `dbt freshness --select some_model`
/// would otherwise overwrite a good artifact with an empty one, even though the run
/// measured no sources and the user never asked about them.
///
/// Keyed on what was *selected*, not on what was measured. A source that was selected
/// but produced no result is a different situation, already fatal in
/// `run_freshness_with_spans`, and must still write the artifact rather than silently
/// skip it.
///
/// Also folds in `resource_types`/`exclude_resource_types`: a source that is only
/// present as a frontier node (an upstream dependency of a selected model) is still
/// "selected" here, but `run_freshness` never measures it when `--exclude-resource-type
/// source`/`--resource-type model` rules sources out. Without this check the guard
/// would think a source is in scope, write `sources.json`, and clobber it with empty
/// results anyway.
pub fn selection_contains_source(
    schedule: &Schedule<String>,
    resolver_state: &ResolverState,
    resource_types: &[ClapResourceType],
    exclude_resource_types: &[ClapResourceType],
) -> bool {
    if !resource_type_allowed(
        ClapResourceType::Source,
        resource_types,
        exclude_resource_types,
    ) {
        return false;
    }
    schedule
        .all_selected_nodes
        .iter()
        .chain(schedule.frontier_nodes.iter())
        .any(|unique_id| {
            resolver_state
                .nodes
                .get_node(unique_id)
                .is_some_and(|node| node.resource_type() == NodeType::Source)
        })
}

/// Whether `sources.json` should be (re)written for this invocation.
///
/// `dbt source freshness` (`sources_only`) always writes it, empty results
/// included, matching dbt-core. The unified `dbt freshness` spelling only writes
/// it when [`selection_contains_source`] holds, so a model-only selection — or one
/// where `--exclude-resource-type source` rules sources out entirely — doesn't
/// clobber a good artifact with an empty one.
pub fn should_write_sources_json(
    sources_only: bool,
    schedule: &Schedule<String>,
    resolver_state: &ResolverState,
    resource_types: &[ClapResourceType],
    exclude_resource_types: &[ClapResourceType],
) -> bool {
    sources_only
        || selection_contains_source(
            schedule,
            resolver_state,
            resource_types,
            exclude_resource_types,
        )
}

/// Sources only, `resource_type` unset: `sources.json` keeps the exact shape
/// `dbt source freshness` has always written.
pub fn freshness_results_to_nodes(
    resolver_state: &ResolverState,
    results: &BTreeMap<String, FreshnessResult>,
) -> Vec<FreshnessResultsNode> {
    build_result_nodes(resolver_state, results, true)
}

/// Sources and models, each tagged with its resource type.
pub fn freshness_results_to_freshness_nodes(
    resolver_state: &ResolverState,
    results: &BTreeMap<String, FreshnessResult>,
) -> Vec<FreshnessResultsNode> {
    build_result_nodes(resolver_state, results, false)
}

/// The thread name `sources.json` reports. Freshness checks run as tasks, not on named worker
/// threads, so this is the id of the thread that built the record.
fn synthetic_thread_id() -> String {
    format!(
        "Thread-{}",
        format!("{:?}", std::thread::current().id())
            .trim_start_matches("ThreadId(")
            .trim_end_matches(")")
    )
}

fn build_result_nodes(
    resolver_state: &ResolverState,
    results: &BTreeMap<String, FreshnessResult>,
    sources_only: bool,
) -> Vec<FreshnessResultsNode> {
    results
        .iter()
        .filter_map(|(unique_id, result)| {
            let node = resolver_state
                .nodes
                .get_node(unique_id)
                .expect("node must exist");
            if sources_only && node.resource_type() != NodeType::Source {
                return None;
            }
            Some(FreshnessResultsNode {
                unique_id: unique_id.clone(),
                resource_type: (!sources_only)
                    .then(|| node.resource_type().as_static_ref().to_string()),
                max_loaded_at: result.max_loaded_at,
                snapshotted_at: result.snapshotted_at,
                max_loaded_at_time_ago_in_s: result.age as f64,
                status: result.status.clone(),
                criteria: node.freshness_criteria(),
                adapter_response: BTreeMap::new(),
                timing: vec![],
                thread_id: synthetic_thread_id(),
                execution_time: 0.0,
                node: None,
            })
        })
        .collect()
}

/// Builds freshness results for the Jinja `on_run_end` context, including the node.
///
/// Unlike `freshness_results_to_nodes` (used for the sources.json artifact), this
/// variant attaches the resolved node so that macros like elementary's
/// `upload_source_freshness` can access `result.node.unique_id` and other node
/// fields. Do not drop `node: Some(..)`.
///
/// Serde skips `node`. Pass the rows through [`freshness_context_results_to_value`] to give
/// them to a hook: `Value::from_serialize` on them gives results with no `node`.
pub fn freshness_results_to_context(
    resolver_state: &ResolverState,
    results: &BTreeMap<String, FreshnessResult>,
) -> Vec<FreshnessResultsNode> {
    results
        .iter()
        .map(|(unique_id, result)| {
            let node = resolver_state
                .nodes
                .get_node_owned(unique_id)
                .expect("node must exist");
            let criteria = node.freshness_criteria();
            FreshnessResultsNode {
                unique_id: unique_id.clone(),
                resource_type: None,
                max_loaded_at: result.max_loaded_at,
                snapshotted_at: result.snapshotted_at,
                max_loaded_at_time_ago_in_s: result.age as f64,
                status: result.status.clone(),
                criteria,
                adapter_response: BTreeMap::new(),
                timing: vec![],
                thread_id: synthetic_thread_id(),
                execution_time: 0.0,
                node: Some(node),
            }
        })
        .collect()
}

/// Builds the `results` value of one `on_run_end` hook from the context results.
///
/// Call it once per hook, so each hook gets its own node objects. `node` is a view over the
/// node: a field serializes, with null fields kept, only when a hook reads it.
pub fn freshness_context_results_to_value(results: &[FreshnessResultsNode]) -> Value {
    Value::from(
        results
            .iter()
            .map(|result| {
                let base = Value::from_serialize(result);
                let node = result.node.as_ref().map(|node| {
                    Value::from_object(LazyNodeContext::from_node(
                        Arc::clone(node),
                        SerializationMode::KeepNone,
                    ))
                });
                // `node` is not serialized. Append it after the serialized fields, so a result's
                // keys stay in struct order.
                base.try_iter()
                    .into_iter()
                    .flatten()
                    .filter_map(|key| base.get_item(&key).ok().map(|value| (key, value)))
                    .chain(node.map(|node| (Value::from("node"), node)))
                    .collect::<Value>()
            })
            .collect::<Vec<_>>(),
    )
}

/// Builds the `sources.json` artifact. Kept separate from the write so callers can
/// hand it back in memory even when the write fails.
pub fn build_sources_artifact(
    invocation_id: &uuid::Uuid,
    resolver_state: &ResolverState,
    results: &BTreeMap<String, FreshnessResult>,
) -> FreshnessResultsArtifact {
    build_artifact(
        invocation_id,
        freshness_results_to_nodes(resolver_state, results),
        "https://schemas.getdbt.com/dbt/sources/v3.json",
    )
}

/// Builds the `freshness.json` artifact: the `sources.json` shape plus
/// `resource_type`, covering models as well as sources.
pub fn build_freshness_artifact(
    invocation_id: &uuid::Uuid,
    resolver_state: &ResolverState,
    results: &BTreeMap<String, FreshnessResult>,
) -> FreshnessResultsArtifact {
    build_artifact(
        invocation_id,
        freshness_results_to_freshness_nodes(resolver_state, results),
        "https://schemas.getdbt.com/dbt/freshness/v0.json",
    )
}

fn build_artifact(
    invocation_id: &uuid::Uuid,
    results: Vec<FreshnessResultsNode>,
    dbt_schema_version: &str,
) -> FreshnessResultsArtifact {
    let generated_at: DateTime<Utc> = Utc::now();
    let metadata = FreshnessResultsMetadata {
        dbt_schema_version: dbt_schema_version.to_string(),
        dbt_version: dbt_common::version::dbt_version().to_string(),
        generated_at,
        invocation_id: invocation_id.to_string(),
        invocation_started_at: None,
        env: dbt_common::constants::collect_dbt_custom_envs(),
    };

    FreshnessResultsArtifact {
        metadata,
        results,
        elapsed_time: 0.0,
    }
}

pub fn write_sources_json(
    out_dir: &Path,
    in_dir: &Path,
    sources_artifact: &FreshnessResultsArtifact,
) -> FsResult<()> {
    write_freshness_artifact(out_dir, in_dir, sources_artifact, true)
}

/// `sources.json` is still written alongside `freshness.json` for back-compat.
pub fn write_freshness_json(
    out_dir: &Path,
    in_dir: &Path,
    freshness_artifact: &FreshnessResultsArtifact,
) -> FsResult<()> {
    write_freshness_artifact(out_dir, in_dir, freshness_artifact, false)
}

fn write_freshness_artifact(
    out_dir: &Path,
    in_dir: &Path,
    artifact: &FreshnessResultsArtifact,
    sources_only: bool,
) -> FsResult<()> {
    let (file_name, artifact_type, log_message) = if sources_only {
        (
            DBT_SOURCES_JSON,
            ArtifactType::Sources,
            "Successfully wrote sources.json",
        )
    } else {
        (
            DBT_FRESHNESS_JSON,
            ArtifactType::Freshness,
            "Successfully wrote freshness.json",
        )
    };

    let results_path = out_dir.join(file_name);

    let rel_path = pathdiff::diff_paths(&results_path, in_dir)
        .unwrap_or_else(|| results_path.clone())
        .to_string_lossy()
        .into_owned();

    let _sp = create_info_span(ArtifactWritten {
        artifact_type: artifact_type as i32,
        relative_path: rel_path,
    })
    .entered();

    let results_file = File::create(results_path)?;

    serde_json::to_writer(results_file, artifact)?;
    emit_info_log_message(log_message);
    Ok(())
}

pub fn write_freshness_results_parquet(
    io: &IoArgs,
    resolver_state: &ResolverState,
    results: &BTreeMap<String, FreshnessResult>,
    errors: &BTreeMap<String, String>,
) {
    use dbt_metadata_parquet::runtime_freshness::{FreshnessResultRow, write_freshness_results};

    let freshness_dir = default_metadata_dir(&io.out_dir)
        .join("run")
        .join("freshness");

    // Microseconds, matching the column's Arrow type and every sibling producer.
    let ingested_at: i64 = Utc::now().timestamp_micros();

    let row = |unique_id: &String, result: Option<&FreshnessResult>, error: Option<&String>| {
        let node = resolver_state.nodes.get_node(unique_id)?;
        let criteria = node.freshness_criteria();
        Some(FreshnessResultRow {
            invocation_id: io.invocation_id.to_string(),
            unique_id: unique_id.clone(),
            resource_type: Some(node.resource_type().as_static_ref().to_string()),
            // A node that could not be measured has no result, only the reason.
            status: result
                .map(|r| r.status.to_string())
                .unwrap_or_else(|| "error".to_string()),
            max_loaded_at: result.map(|r| r.max_loaded_at.to_rfc3339()),
            snapshotted_at: result.map(|r| r.snapshotted_at.to_rfc3339()),
            max_loaded_at_time_ago: result.map(|r| r.age as f64),
            execution_time: result.and_then(|r| r.execution_time),
            warn_after_count: criteria
                .warn_after
                .as_ref()
                .and_then(|w| w.count.map(|c| c as i32)),
            warn_after_period: criteria
                .warn_after
                .as_ref()
                .and_then(|w| w.period.as_ref().map(|p| p.to_string())),
            error_after_count: criteria
                .error_after
                .as_ref()
                .and_then(|e| e.count.map(|c| c as i32)),
            error_after_period: criteria
                .error_after
                .as_ref()
                .and_then(|e| e.period.as_ref().map(|p| p.to_string())),
            freshness_filter: criteria.filter.filter(|f| !f.is_empty()),
            // The same values `sources.json` carries for these.
            thread_id: Some(synthetic_thread_id()),
            adapter_response: result.map(|_| "{}".to_string()),
            timing: result.map(|_| "[]".to_string()),
            error: error.cloned(),
            ingested_at,
        })
    };
    let rows: Vec<FreshnessResultRow> = results
        .iter()
        .filter_map(|(unique_id, result)| row(unique_id, Some(result), None))
        .chain(
            errors
                .iter()
                .filter(|(unique_id, _)| !results.contains_key(*unique_id))
                .filter_map(|(unique_id, message)| row(unique_id, None, Some(message))),
        )
        .collect();

    if let Err(e) = write_freshness_results(&freshness_dir, &rows) {
        emit_warn_log_message(
            ErrorCode::IoError,
            format!("Failed to write freshness results parquet: {e}"),
        );
    }
}

pub fn emit_freshness_stats(io_args: &IoArgs, results: &BTreeMap<String, FreshnessResult>) {
    if io_args.should_show(ShowOptions::Stats) {
        let info = results
            .iter()
            .map(|(unique_id, result)| format!("{unique_id} {result:?}"))
            .collect::<Vec<_>>()
            .join("\n");
        emit_info_event(
            ShowResult::new_text(info, "stats", "Source freshness stats"),
            None,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbt_schemas::IndexMap;
    use dbt_schemas::schemas::InternalDbtNode;
    use dbt_schemas::schemas::Nodes;
    use dbt_schemas::schemas::common::ModelFreshnessRules;
    use dbt_schemas::schemas::profiles::{DbConfig, SnowflakeDbConfig};
    use dbt_schemas::schemas::properties::ModelFreshness;
    use dbt_schemas::state::{
        DbtProfile, DbtRuntimeConfig, DummyNodeResolverTracker, Macros, Operations, ProfileAdapter,
    };

    #[test]
    fn freshness_bound_values_keep_wide_years_and_nanoseconds() {
        use arrow::array::{
            Array, ArrayRef, FixedSizeListArray, Int64Array, RecordBatch, StructArray, UInt32Array,
        };
        use arrow::datatypes::Field;
        use chrono::{NaiveDate, Timelike as _};

        let loaded = NaiveDate::from_ymd_opt(2500, 1, 1)
            .unwrap()
            .and_hms_nano_opt(0, 0, 0, 123_456_789)
            .unwrap()
            .and_utc();
        let snapshot = NaiveDate::from_ymd_opt(2500, 1, 1)
            .unwrap()
            .and_hms_nano_opt(1, 1, 1, 987_654_321)
            .unwrap()
            .and_utc();
        let values = [loaded, snapshot].map(|datetime| {
            let fields = vec![
                Field::new("epoch_second", DataType::Int64, true),
                Field::new("nano_of_second", DataType::UInt32, true),
            ];
            let values = Arc::new(StructArray::new(
                fields.into(),
                vec![
                    Arc::new(Int64Array::from(vec![datetime.timestamp()])) as ArrayRef,
                    Arc::new(UInt32Array::from(vec![datetime.nanosecond()])) as ArrayRef,
                ],
                None,
            ));
            Arc::new(FixedSizeListArray::new(
                Arc::new(Field::new(
                    "timestamp_ntz:9",
                    values.data_type().clone(),
                    true,
                )),
                1,
                values,
                None,
            )) as ArrayRef
        });
        let table = AgateTable::from_record_batch(Arc::new(
            RecordBatch::try_from_iter([
                ("max_loaded_at", Arc::clone(&values[0])),
                ("snapshotted_at", Arc::clone(&values[1])),
            ])
            .unwrap(),
        ));
        let result = freshness_from_table(
            &table,
            &source_with_freshness(None),
            "loaded_at",
            &IoArgs::default(),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(result.max_loaded_at, loaded);
        assert_eq!(result.snapshotted_at, snapshot);
        assert_eq!(result.age, 3661);
    }

    #[test]
    fn freshness_microsecond_values_keep_wide_years() {
        use arrow::array::{ArrayRef, RecordBatch, TimestampMicrosecondArray};
        use chrono::NaiveDate;

        let loaded = NaiveDate::from_ymd_opt(2500, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc();
        let snapshot = NaiveDate::from_ymd_opt(9999, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc();
        let table = AgateTable::from_record_batch(Arc::new(
            RecordBatch::try_from_iter([
                (
                    "max_loaded_at",
                    Arc::new(
                        TimestampMicrosecondArray::from(vec![loaded.timestamp_micros()])
                            .with_timezone("UTC"),
                    ) as ArrayRef,
                ),
                (
                    "snapshotted_at",
                    Arc::new(
                        TimestampMicrosecondArray::from(vec![snapshot.timestamp_micros()])
                            .with_timezone("UTC"),
                    ) as ArrayRef,
                ),
            ])
            .unwrap(),
        ));
        let result = freshness_from_table(
            &table,
            &source_with_freshness(None),
            "loaded_at",
            &IoArgs::default(),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(result.max_loaded_at, loaded);
        assert_eq!(result.snapshotted_at, snapshot);
        assert_eq!(result.age, 236_645_539_200);
    }

    #[test]
    fn freshness_null_max_loaded_at_is_epoch() {
        use arrow::array::{ArrayRef, RecordBatch, TimestampMicrosecondArray};
        use chrono::NaiveDate;

        let snapshot = NaiveDate::from_ymd_opt(2026, 12, 10)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc();
        let table = AgateTable::from_record_batch(Arc::new(
            RecordBatch::try_from_iter([
                (
                    "max_loaded_at",
                    Arc::new(TimestampMicrosecondArray::from(vec![None]).with_timezone("UTC"))
                        as ArrayRef,
                ),
                (
                    "snapshotted_at",
                    Arc::new(
                        TimestampMicrosecondArray::from(vec![snapshot.timestamp_micros()])
                            .with_timezone("UTC"),
                    ) as ArrayRef,
                ),
            ])
            .unwrap(),
        ));
        let result = freshness_from_table(
            &table,
            &source_with_freshness(None),
            "loaded_at",
            &IoArgs::default(),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(result.max_loaded_at, DateTime::UNIX_EPOCH);
        assert_eq!(result.snapshotted_at, snapshot);
        assert_eq!(result.age, snapshot.timestamp());
    }

    fn rules(count: i64, period: FreshnessPeriod) -> FreshnessRules {
        FreshnessRules {
            count: Some(count),
            period: Some(period),
        }
    }

    #[test]
    fn threshold_seconds_reads_an_empty_rule_as_unset_but_not_a_half_set_one() {
        assert_eq!(threshold_seconds(None).unwrap(), None);
        assert_eq!(
            threshold_seconds(Some(&FreshnessRules::default())).unwrap(),
            None,
            "`error_after: {{}}`, or an inherited unset threshold, is not a threshold"
        );
        assert_eq!(
            threshold_seconds(Some(&rules(2, FreshnessPeriod::hour))).unwrap(),
            Some(7200)
        );
        let half_set = FreshnessRules {
            count: Some(2),
            period: None,
        };
        assert!(
            threshold_seconds(Some(&half_set)).is_err(),
            "a half-set rule is still dbt1007"
        );
    }

    /// Minimal `ResolverState` for tests that only need `nodes` populated.
    fn test_resolver_state_with_nodes(nodes: Nodes) -> ResolverState {
        let user_defined_schema_registry = dbt_schemas::state::hydrate_user_defined_schema_registry(
            &nodes,
            AdapterType::Snowflake,
        );
        ResolverState {
            root_project_name: "test".to_string(),
            adapter_type: AdapterType::Snowflake,
            nodes,
            disabled_nodes: Nodes::default(),
            macros: Macros::default(),
            operations: Operations::default(),
            dbt_profile: {
                let db_config = DbConfig::Snowflake(Box::<SnowflakeDbConfig>::default());
                let default_adapter = db_config.adapter_type();
                let adapters =
                    IndexMap::from([(default_adapter, ProfileAdapter::single(db_config))]);
                DbtProfile {
                    profile: "default".to_string(),
                    target: "dev".to_string(),
                    defer_to_target: None,
                    allow_clones: true,
                    adapters,
                    default_adapter,
                    schema: "dbt_test".to_string(),
                    database: "db".to_string(),
                    relative_profile_path: std::path::PathBuf::new(),
                    threads: None,
                }
            },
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
            root_project_quoting: Default::default(),
            defer_nodes: None,
            nodes_with_resolution_errors: Default::default(),
            nodes_with_access_errors: Default::default(),
            semantic_layer_spec_is_legacy: false,
            test_name_truncations: Default::default(),
            user_defined_schema_registry,
        }
    }

    #[test]
    fn selection_contains_source_is_false_with_no_sources_selected() {
        let resolver_state = test_resolver_state_with_nodes(Nodes::default());
        let schedule = Schedule::<String>::default();
        assert!(!selection_contains_source(
            &schedule,
            &resolver_state,
            &[],
            &[]
        ));
    }

    #[test]
    fn selection_contains_source_is_true_when_a_frontier_source_is_present() {
        let mut nodes = Nodes::default();
        let source = source_with_freshness(None);
        let unique_id = source.__common_attr__.unique_id.clone();
        nodes.sources.insert(unique_id.clone(), Arc::new(source));
        let resolver_state = test_resolver_state_with_nodes(nodes);

        let mut schedule = Schedule::<String>::default();
        schedule.frontier_nodes.insert(unique_id);

        assert!(selection_contains_source(
            &schedule,
            &resolver_state,
            &[],
            &[]
        ));
    }

    #[test]
    fn selection_contains_source_is_false_when_frontier_source_is_resource_type_excluded() {
        // A source that is only present as a frontier node (an upstream dependency of
        // a selected model) must not count once `--exclude-resource-type source` (or
        // an equivalent `--resource-type model`) rules it out: `run_freshness` will
        // never measure it, so the guard must not think it's in scope either.
        let mut nodes = Nodes::default();
        let source = source_with_freshness(None);
        let unique_id = source.__common_attr__.unique_id.clone();
        nodes.sources.insert(unique_id.clone(), Arc::new(source));
        let resolver_state = test_resolver_state_with_nodes(nodes);

        let mut schedule = Schedule::<String>::default();
        schedule.frontier_nodes.insert(unique_id);

        assert!(!selection_contains_source(
            &schedule,
            &resolver_state,
            &[],
            &[ClapResourceType::Source],
        ));
        assert!(!selection_contains_source(
            &schedule,
            &resolver_state,
            &[ClapResourceType::Model],
            &[],
        ));
    }

    #[test]
    fn should_write_sources_json_is_always_true_for_source_freshness() {
        // `dbt source freshness` always writes `sources.json`, matching dbt-core,
        // even when the resolved selection contains zero source nodes.
        let resolver_state = test_resolver_state_with_nodes(Nodes::default());
        let schedule = Schedule::<String>::default();

        assert!(!selection_contains_source(
            &schedule,
            &resolver_state,
            &[],
            &[]
        ));
        assert!(should_write_sources_json(
            true,
            &schedule,
            &resolver_state,
            &[],
            &[]
        ));
    }

    #[test]
    fn should_write_sources_json_is_false_for_freshness_with_no_source_selected() {
        // The unified `dbt freshness` spelling keeps the guard: a model-only
        // selection must not clobber a good `sources.json` with an empty one.
        let resolver_state = test_resolver_state_with_nodes(Nodes::default());
        let schedule = Schedule::<String>::default();

        assert!(!should_write_sources_json(
            false,
            &schedule,
            &resolver_state,
            &[],
            &[]
        ));
    }

    #[test]
    fn should_write_sources_json_is_false_when_frontier_source_is_resource_type_excluded() {
        // Regression test for the gap left by `run_freshness`'s resource-type gate:
        // a model that depends on a source still pulls that source in as a frontier
        // node, but `--exclude-resource-type source` means it is never measured. The
        // write guard must follow suit and skip the write, not clobber an existing
        // good `sources.json` with `{"results": []}`.
        let mut nodes = Nodes::default();
        let source = source_with_freshness(None);
        let unique_id = source.__common_attr__.unique_id.clone();
        nodes.sources.insert(unique_id.clone(), Arc::new(source));
        let resolver_state = test_resolver_state_with_nodes(nodes);

        let mut schedule = Schedule::<String>::default();
        schedule.frontier_nodes.insert(unique_id);

        assert!(!should_write_sources_json(
            false,
            &schedule,
            &resolver_state,
            &[],
            &[ClapResourceType::Source],
        ));
        assert!(!should_write_sources_json(
            false,
            &schedule,
            &resolver_state,
            &[ClapResourceType::Model],
            &[],
        ));
    }

    #[test]
    fn source_freshness_writes_sources_json_with_empty_results_when_no_source_selected() {
        // Regression test: `dbt source freshness` must still write an (empty)
        // `sources.json` rather than skip the write, even though the resolved
        // selection contains no source nodes.
        let resolver_state = test_resolver_state_with_nodes(Nodes::default());
        let schedule = Schedule::<String>::default();
        let sources_only = true;

        assert!(should_write_sources_json(
            sources_only,
            &schedule,
            &resolver_state,
            &[],
            &[]
        ));

        let empty_results: BTreeMap<String, FreshnessResult> = BTreeMap::new();
        let artifact =
            build_sources_artifact(&uuid::Uuid::new_v4(), &resolver_state, &empty_results);
        assert!(artifact.results.is_empty());

        let tmp_dir = tempfile::tempdir().unwrap();
        write_sources_json(tmp_dir.path(), tmp_dir.path(), &artifact).unwrap();

        let written = std::fs::read_to_string(tmp_dir.path().join(DBT_SOURCES_JSON)).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&written).unwrap();
        assert_eq!(
            parsed["results"].as_array().unwrap().len(),
            0,
            "sources.json should contain an empty results list, not be skipped"
        );
    }

    fn source_with_freshness(freshness: Option<FreshnessDefinition>) -> DbtSource {
        let mut source = DbtSource::default();
        source.__common_attr__.unique_id = "source.pkg.raw.orders".to_string();
        source.__source_attr__.freshness = freshness;
        source
    }

    fn model_with_freshness(freshness: Option<ModelFreshness>) -> DbtModel {
        let mut model = DbtModel::default();
        model.__common_attr__.unique_id = "model.pkg.stg_orders".to_string();
        model.__model_attr__.freshness = freshness;
        model
    }

    #[test]
    fn source_accessors_read_source_attr() {
        let mut source = source_with_freshness(Some(FreshnessDefinition {
            warn_after: Some(rules(12, FreshnessPeriod::hour)),
            filter: Some("id > 0".to_string()),
            ..Default::default()
        }));
        source.__source_attr__.loaded_at_field = Some("updated_at".to_string());

        let node: &dyn FreshnessNodeRef = &source;
        assert_eq!(node.get_loaded_at_field(), "updated_at");
        assert_eq!(node.get_loaded_at_query(), "");
        assert_eq!(node.get_freshness_filter(), Some("id > 0"));
    }

    #[test]
    fn warnings_survive_a_later_error_in_the_same_check() {
        let source = source_with_freshness(None);
        let node: &dyn FreshnessNodeRef = &source;
        let io_args = IoArgs::default();
        let mut warnings = Vec::new();

        let tz_naive = arrow::record_batch::RecordBatch::try_from_iter([(
            "ts",
            Arc::new(arrow::array::TimestampNanosecondArray::from(vec![1_i64]))
                as arrow::array::ArrayRef,
        )])
        .unwrap();
        assert!(
            validate_and_extract_timestamp_column(
                &tz_naive,
                0,
                node,
                "test",
                &io_args,
                &mut warnings
            )
            .is_ok()
        );
        assert_eq!(warnings.len(), 1);

        let wrong_type = arrow::record_batch::RecordBatch::try_from_iter([(
            "n",
            Arc::new(arrow::array::Int64Array::from(vec![1_i64])) as arrow::array::ArrayRef,
        )])
        .unwrap();
        assert!(
            validate_and_extract_timestamp_column(
                &wrong_type,
                0,
                node,
                "test",
                &io_args,
                &mut warnings
            )
            .is_err()
        );

        // The first call's warning must still be here: it's threaded through `&mut
        // Vec`, independent of this call's `Err`, not bundled into a single Result.
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn model_accessors_read_model_attr_freshness() {
        let model = model_with_freshness(Some(ModelFreshness {
            warn_after: Some(rules(12, FreshnessPeriod::hour)),
            filter: Some("id > 0".to_string()),
            loaded_at_field: Some("updated_at".to_string()),
            ..Default::default()
        }));

        let node: &dyn FreshnessNodeRef = &model;
        assert_eq!(node.get_loaded_at_field(), "updated_at");
        assert_eq!(node.get_loaded_at_query(), "");
        assert_eq!(node.get_freshness_filter(), Some("id > 0"));
    }

    #[test]
    fn model_accessors_are_empty_when_no_freshness() {
        let model = model_with_freshness(None);
        let node: &dyn FreshnessNodeRef = &model;
        assert_eq!(node.get_loaded_at_field(), "");
        assert_eq!(node.get_loaded_at_query(), "");
        assert_eq!(node.get_freshness_filter(), None);
    }

    #[test]
    fn criteria_for_source_reads_source_attr_freshness() {
        let definition = FreshnessDefinition {
            error_after: Some(rules(2, FreshnessPeriod::day)),
            warn_after: Some(rules(12, FreshnessPeriod::hour)),
            ..Default::default()
        };
        let source = source_with_freshness(Some(definition.clone()));

        assert_eq!(source.freshness_criteria(), definition);
    }

    #[test]
    fn criteria_for_source_without_freshness_is_default() {
        let source = source_with_freshness(None);
        assert_eq!(source.freshness_criteria(), FreshnessDefinition::default());
    }

    #[test]
    fn criteria_for_model_uses_sla_fields_and_ignores_build_after() {
        let model = model_with_freshness(Some(ModelFreshness {
            build_after: Some(ModelFreshnessRules {
                count: Some(1),
                period: Some(FreshnessPeriod::day),
                updates_on: None,
            }),
            warn_after: Some(rules(12, FreshnessPeriod::hour)),
            error_after: Some(rules(2, FreshnessPeriod::day)),
            filter: Some("id > 0".to_string()),
            loaded_at_field: Some("updated_at".to_string()),
            loaded_at_query: None,
        }));

        assert_eq!(
            model.freshness_criteria(),
            FreshnessDefinition {
                error_after: Some(rules(2, FreshnessPeriod::day)),
                warn_after: Some(rules(12, FreshnessPeriod::hour)),
                filter: Some("id > 0".to_string()),
                loaded_at_field: Some("updated_at".to_string()),
                loaded_at_query: None,
            }
        );
    }

    /// These paths used to hard-downcast to `DbtSource` and panic on a model.
    #[test]
    fn criteria_for_model_does_not_panic() {
        let model = model_with_freshness(Some(ModelFreshness {
            warn_after: Some(rules(1, FreshnessPeriod::hour)),
            ..Default::default()
        }));
        let node: &dyn InternalDbtNode = &model;

        assert_eq!(
            node.freshness_criteria(),
            FreshnessDefinition {
                warn_after: Some(rules(1, FreshnessPeriod::hour)),
                ..Default::default()
            }
        );
    }

    #[test]
    fn thresholds_pass_when_age_within_warn() {
        let criteria = FreshnessDefinition {
            warn_after: Some(rules(1, FreshnessPeriod::hour)),
            error_after: Some(rules(2, FreshnessPeriod::hour)),
            ..Default::default()
        };
        let (status, outcome) = evaluate_freshness_thresholds(&criteria, 60).unwrap();
        assert_eq!(status, FreshnessStatus::Pass);
        assert_eq!(outcome, SourceFreshnessOutcome::OutcomePassed);
    }

    #[test]
    fn thresholds_warn_when_age_exceeds_warn_after() {
        let criteria = FreshnessDefinition {
            warn_after: Some(rules(1, FreshnessPeriod::hour)),
            error_after: Some(rules(2, FreshnessPeriod::hour)),
            ..Default::default()
        };
        let (status, outcome) = evaluate_freshness_thresholds(&criteria, 3601).unwrap();
        assert_eq!(status, FreshnessStatus::Warn);
        assert_eq!(outcome, SourceFreshnessOutcome::OutcomeWarned);
    }

    #[test]
    fn thresholds_error_takes_precedence_over_warn() {
        let criteria = FreshnessDefinition {
            warn_after: Some(rules(1, FreshnessPeriod::hour)),
            error_after: Some(rules(2, FreshnessPeriod::hour)),
            ..Default::default()
        };
        let (status, outcome) = evaluate_freshness_thresholds(&criteria, 7201).unwrap();
        assert_eq!(status, FreshnessStatus::Error);
        assert_eq!(outcome, SourceFreshnessOutcome::OutcomeFailed);
    }

    #[test]
    fn thresholds_pass_when_no_rules_set() {
        let (status, outcome) =
            evaluate_freshness_thresholds(&FreshnessDefinition::default(), 999_999).unwrap();
        assert_eq!(status, FreshnessStatus::Pass);
        assert_eq!(outcome, SourceFreshnessOutcome::OutcomePassed);
    }

    fn metadata_source(name: &str) -> DbtSource {
        let mut source = source_with_freshness(Some(FreshnessDefinition {
            warn_after: Some(rules(12, FreshnessPeriod::hour)),
            ..Default::default()
        }));
        source.__common_attr__.unique_id = format!("source.pkg.raw.{name}");
        source.__common_attr__.name = name.to_string();
        source.__base_attr__.database = "db".to_string();
        source.__base_attr__.schema = "sch".to_string();
        source.__base_attr__.alias = name.to_string();
        source
    }

    fn sla_model(name: &str, freshness: ModelFreshness) -> DbtModel {
        let mut model = model_with_freshness(Some(freshness));
        model.__common_attr__.unique_id = format!("model.pkg.{name}");
        model.__common_attr__.name = name.to_string();
        model.__base_attr__.database = "db".to_string();
        model.__base_attr__.schema = "sch".to_string();
        model.__base_attr__.alias = name.to_string();
        model
    }

    fn metadata_sla_model(name: &str) -> DbtModel {
        sla_model(
            name,
            ModelFreshness {
                warn_after: Some(rules(12, FreshnessPeriod::hour)),
                ..Default::default()
            },
        )
    }

    #[test]
    fn collect_relations_batches_sources_and_sla_models_together() {
        let s1 = metadata_source("orders");
        let s2 = metadata_source("customers");
        let m1 = metadata_sla_model("stg_orders");
        let m2 = metadata_sla_model("stg_customers");

        let (relations, name_map) =
            collect_relations(&[&s1, &s2], &vec![&m1, &m2], &vec![], AdapterType::DuckDB).unwrap();

        assert_eq!(relations.len(), 4);
        let mapped: BTreeSet<String> = name_map.values().flatten().cloned().collect();
        assert_eq!(
            mapped,
            BTreeSet::from([
                "source.pkg.raw.orders".to_string(),
                "source.pkg.raw.customers".to_string(),
                "model.pkg.stg_orders".to_string(),
                "model.pkg.stg_customers".to_string(),
            ])
        );
    }

    #[test]
    fn collect_relations_excludes_sla_models_measured_by_query() {
        let field_model = sla_model(
            "by_field",
            ModelFreshness {
                warn_after: Some(rules(12, FreshnessPeriod::hour)),
                loaded_at_field: Some("updated_at".to_string()),
                ..Default::default()
            },
        );
        let query_model = sla_model(
            "by_query",
            ModelFreshness {
                warn_after: Some(rules(12, FreshnessPeriod::hour)),
                loaded_at_query: Some("select max(updated_at) from {{ this }}".to_string()),
                ..Default::default()
            },
        );
        let metadata_model = metadata_sla_model("by_metadata");

        let (relations, name_map) = collect_relations(
            &[],
            &vec![&field_model, &query_model, &metadata_model],
            &vec![],
            AdapterType::DuckDB,
        )
        .unwrap();

        assert_eq!(relations.len(), 1);
        let mapped: BTreeSet<String> = name_map.values().flatten().cloned().collect();
        assert_eq!(
            mapped,
            BTreeSet::from(["model.pkg.by_metadata".to_string()])
        );
    }

    #[test]
    fn collect_relations_with_no_sla_models_is_sources_only() {
        let s1 = metadata_source("orders");

        let (relations, name_map) =
            collect_relations(&[&s1], &vec![], &vec![], AdapterType::DuckDB).unwrap();

        assert_eq!(relations.len(), 1);
        let mapped: BTreeSet<String> = name_map.values().flatten().cloned().collect();
        assert_eq!(
            mapped,
            BTreeSet::from(["source.pkg.raw.orders".to_string()])
        );
    }

    #[test]
    fn collect_relations_keeps_extended_models_separate() {
        let mut extended = DbtModel::default();
        extended.__common_attr__.unique_id = "model.pkg.extended".to_string();
        extended.__common_attr__.name = "extended".to_string();
        extended.__base_attr__.database = "db".to_string();
        extended.__base_attr__.schema = "sch".to_string();
        extended.__base_attr__.alias = "extended".to_string();
        extended.__base_attr__.extended_model = true;

        let (relations, name_map) =
            collect_relations(&[], &vec![], &vec![&extended], AdapterType::DuckDB).unwrap();

        assert_eq!(relations.len(), 1);
        let mapped: BTreeSet<String> = name_map.values().flatten().cloned().collect();
        assert_eq!(mapped, BTreeSet::from(["model.pkg.extended".to_string()]));
    }

    #[test]
    fn early_validation_rejects_partial_rule_on_model() {
        let partial = sla_model(
            "bad_rule",
            ModelFreshness {
                warn_after: Some(FreshnessRules {
                    count: Some(24),
                    period: None,
                }),
                ..Default::default()
            },
        );
        assert!(validate_freshness_rules_early(&partial).is_err());
    }

    #[test]
    fn early_validation_rejects_partial_rule_on_source() {
        let partial = source_with_freshness(Some(FreshnessDefinition {
            error_after: Some(FreshnessRules {
                count: None,
                period: Some(FreshnessPeriod::hour),
            }),
            ..Default::default()
        }));
        assert!(validate_freshness_rules_early(&partial).is_err());
    }

    #[test]
    fn early_validation_accepts_well_formed_and_empty_rules() {
        assert!(validate_freshness_rules_early(&metadata_source("ok")).is_ok());
        assert!(validate_freshness_rules_early(&metadata_sla_model("ok_model")).is_ok());

        // Empty rule object == omitted (F1), so it must not be rejected.
        let empty = source_with_freshness(Some(FreshnessDefinition {
            warn_after: Some(FreshnessRules::default()),
            ..Default::default()
        }));
        assert!(validate_freshness_rules_early(&empty).is_ok());
    }

    /// `dbt source freshness` must keep the exact string it shipped with.
    #[test]
    fn nothing_to_do_message_is_unchanged_for_source_freshness() {
        assert_eq!(
            nothing_to_do_message(true),
            "Nothing to do. No sources with freshness config."
        );
    }

    #[test]
    fn nothing_to_do_message_mentions_models_for_unified_freshness() {
        assert_eq!(
            nothing_to_do_message(false),
            "Nothing to do. No sources or models with a freshness config."
        );
    }

    #[test]
    fn thresholds_error_on_partial_rule() {
        let criteria = FreshnessDefinition {
            warn_after: Some(FreshnessRules {
                count: Some(1),
                period: None,
            }),
            ..Default::default()
        };
        assert!(evaluate_freshness_thresholds(&criteria, 10).is_err());
    }

    #[test]
    fn source_without_any_freshness_config_is_collected() {
        // No `freshness` anywhere in the project resolves to an empty rule, not to `None`
        // (`merge_freshness_unwrapped`, META-5461). These sources are the ones state-aware
        // orchestration tracks off `INFORMATION_SCHEMA.TABLES.LAST_ALTERED`, so they must keep
        // being collected — skipping them would make every dependent model rebuild every run.
        let node = source_with_freshness(Some(FreshnessDefinition::default()));
        assert!(collects_freshness_during_build(&node));
    }

    #[test]
    fn source_with_freshness_rules_is_collected() {
        let node = source_with_freshness(Some(FreshnessDefinition {
            warn_after: Some(FreshnessRules {
                count: Some(12),
                period: Some(FreshnessPeriod::hour),
            }),
            ..Default::default()
        }));
        assert!(collects_freshness_during_build(&node));
    }

    #[test]
    fn source_opted_out_with_freshness_null_is_skipped() {
        // `config: freshness: null` — dbt-labs/dbt-core#14534. Nothing to evaluate, so the
        // source is dropped before any metadata query is issued.
        let node = source_with_freshness(None);
        assert!(!collects_freshness_during_build(&node));
    }

    #[test]
    fn source_opted_out_but_with_loaded_at_field_is_collected() {
        let mut node = source_with_freshness(None);
        node.__source_attr__.loaded_at_field = Some("updated_at".to_string());
        assert!(collects_freshness_during_build(&node));
    }

    #[test]
    fn source_opted_out_but_with_loaded_at_query_is_collected() {
        let mut node = source_with_freshness(None);
        node.__source_attr__.loaded_at_query = Some("select max(updated_at) from t".to_string());
        assert!(collects_freshness_during_build(&node));
    }

    #[test]
    fn empty_loaded_at_strings_do_not_count_as_configured() {
        // `apply_freshness_loaded_at_override` writes `Some("")` for the peer field when only
        // one of `loaded_at_field` / `loaded_at_query` is set, so an empty string must read as
        // "unset" here.
        let mut node = source_with_freshness(None);
        node.__source_attr__.loaded_at_field = Some(String::new());
        node.__source_attr__.loaded_at_query = Some(String::new());
        assert!(!collects_freshness_during_build(&node));
    }

    #[test]
    fn non_timestamp_column_is_column_type_mismatch() {
        let schema = Arc::new(arrow::datatypes::Schema::new(vec![
            arrow::datatypes::Field::new("loaded_at", DataType::Int64, false),
        ]));
        let batch = arrow::record_batch::RecordBatch::try_new(
            schema,
            vec![Arc::new(arrow::array::Int64Array::from(vec![1_i64]))],
        )
        .unwrap();

        let node = metadata_source("my_source");
        let err = validate_and_extract_timestamp_column(
            &batch,
            0,
            &node,
            "loaded_at",
            &IoArgs::default(),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::ColumnTypeMismatch);
    }
}
