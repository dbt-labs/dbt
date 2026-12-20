use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use crate::run_cache::run_cache_on_run_end::OnRunEndTrackedExecution;
use crate::run_cache::run_cache_service::{
    CachedTestExecutionResult, HeuristicClock, SourceFreshnessOverride, TelemetryDispatcher,
};
use dbt_adapter::relation::create_relation_from_node;
use dbt_adapter::response::AdapterResponse;
use dbt_adapter::{Adapter, AdapterStore};
use dbt_adapter_core::AdapterType;
use dbt_common::FsResult;
use dbt_common::collections::SccHashMap;
use dbt_common::io_args::OptimizeTestsOptions;
use dbt_common::path::DbtPath;
use dbt_common::sources_extractor::SourcesExtractor;
use dbt_common::stats::{ExecutionMetrics, NodeStatus, Stat};
use dbt_dag::schedule::Schedule;
use dbt_jinja_utils::jinja_environment::JinjaEnv;
use dbt_jinja_utils::phases::NodeAdapterGlobals;
use dbt_jinja_utils::phases::compile::{
    DependencyValidationConfig, build_compile_node_context_inner,
};
use dbt_jinja_utils::render_trace::RenderTrace;
use dbt_jinja_utils::utils::add_task_context;
use dbt_schema_store::{DataStoreTrait, SchemaStoreTrait};
use dbt_schemas::materialization_resolver::MaterializationResolver;
use dbt_schemas::schemas::common::UpdatesOn;
use dbt_schemas::schemas::nodes::TestMetadata;
use dbt_schemas::schemas::relations::base::BaseRelation;
use dbt_schemas::schemas::{BatchResults, InternalDbtNode, InternalDbtNodeAttributes, Nodes};
use dbt_schemas::state::{DbtProfile, DbtRuntimeConfig, NodeResolverTracker, ResolverState};
use dbt_state::explain::StateExplainDevClone;
use dbt_state::metadata_cache::RunCacheMetadataCache;
use dbt_state::proto::query_cache::table_modified_info::DependencyKind;
use dbt_state::service_client::SharedRunCacheServiceClient;
use dbt_state::service_config::RunCacheServiceConfig;
use dbt_state::table_function::TableFunctionResolutions;
use dbt_state::telemetry::SharedEventOrder;
use dbt_state::view_traversal::ViewDefinitionTraverser;
use dbt_telemetry::NodeType;
use minijinja::Value;
use minijinja::value::OverlayMap;

use crate::RunTasksArgs;
use crate::span_manager::SpanManager;
use crate::sql_rewriter::SqlRewriter;
use crate::task::Task;
use crate::test_aggregation::{GenericTestRelationships, is_data_test_static_analysis_eligible};
use crate::unit_test_schema::UnitTestSchemaState;
use crate::visitor::SkipReason;
use dbt_schemas::schemas::Preview;

use dbt_schemas::schemas::common::DbtMaterialization;

/// Run-cache fields that live on [`TaskRunnerCtxInner`] and are passed in at
/// construction time from the extended-context factory.
pub struct RunCacheCtx {
    pub run_cache_metadata: Arc<RunCacheMetadataCache>,
    pub run_cache_dev_cloned_nodes: SccHashMap<String, StateExplainDevClone>,
    /// Executions confirmed or reused this run, by node unique id, whose
    /// targets on-run-end hooks may modify.
    pub on_run_end_executions: SccHashMap<String, OnRunEndTrackedExecution>,
    pub run_cache_deferred_fqns: BTreeSet<String>,
    pub run_cache_service_requested: bool,
    pub run_cache_service_config: Option<RunCacheServiceConfig>,
    pub run_cache_service_client: Option<SharedRunCacheServiceClient>,
    /// Runnable nodes dbt State makes no decision for, by the unique_id of the node that disabled state.
    pub state_disabled_by: BTreeMap<String, String>,
    /// Run-scoped dbt State explain log file, when state config is available.
    pub state_explain_log_path: Option<PathBuf>,
    pub view_traverser: Option<Arc<ViewDefinitionTraverser>>,
    /// Tables that table-valued function calls resolved to, for this run.
    pub table_function_resolutions: TableFunctionResolutions,
    /// Run-start warehouse clock, set once in `run_cache_service_before_run`.
    /// When present, `confirm_run_cache_service_execution` uses it to stamp
    /// freshly-executed tables without an additional warehouse round-trip.
    pub heuristic_clock: std::sync::OnceLock<HeuristicClock>,
    /// Tracks the background dependency last-modified prefetch so per-node
    /// submits can observe its progress and await it on demand.
    pub prefetch: RunCachePrefetchState,
    /// Background schema prefetch for column-aware reuse. Separate from
    /// `prefetch` so it never delays speculative submits.
    pub schema_prefetch: RunCachePrefetchState,
    /// Dependency kind by `semantic_fqn`, built once (see `dependency_kinds_by_fqn`).
    pub dependency_kinds: std::sync::OnceLock<HashMap<String, DependencyKind>>,
    /// Targets of the selected models and snapshots, built once.
    pub selected_target_fqns: std::sync::OnceLock<BTreeSet<String>>,
    /// Freshness overrides of every source by `semantic_fqn`, built once (see
    /// `source_freshness_overrides`).
    pub source_freshness_overrides: std::sync::OnceLock<BTreeMap<String, SourceFreshnessOverride>>,
    /// Shared telemetry event order counter for monotonic ordering across
    /// state selector (compilation phase) and task execution (run phase).
    ///
    /// Always initialized: when a state selector creates one during
    /// compilation, the same counter is passed here so run-phase events
    /// continue the sequence; otherwise a fresh counter is created at run
    /// start.
    pub shared_event_order: SharedEventOrder,
    pub telemetry_session_start: std::sync::OnceLock<Instant>,
    pub telemetry_session_ended: AtomicBool,
    /// Background telemetry batching worker, started lazily on the first
    /// event so runs with the dbt State service disabled never spawn it.
    pub telemetry_dispatcher: std::sync::OnceLock<TelemetryDispatcher>,
    pub redshift_case_sensitivity_enabled: tokio::sync::OnceCell<bool>,
}

/// Lifecycle handle for the background dependency last-modified prefetch.
///
/// The prefetch is started once at run start and runs concurrently with node
/// execution. This handle is `Arc`-shared so the spawned prefetch task and the
/// per-node submit paths observe the same started/done flags and can join the
/// task to completion.
#[derive(Clone, Default)]
pub struct RunCachePrefetchState {
    inner: Arc<RunCachePrefetchStateInner>,
}

#[derive(Default)]
struct RunCachePrefetchStateInner {
    /// Set once the prefetch has been kicked off (or determined to be a no-op).
    started: AtomicBool,
    /// Set once the prefetch has finished (or there was nothing to fetch).
    done: AtomicBool,
    /// Handle to the background prefetch task, taken and joined the first time
    /// the prefetch is awaited. `None` when there was nothing to spawn or it
    /// has already been joined.
    handle: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl RunCachePrefetchState {
    /// Whether the prefetch has been started.
    pub fn is_started(&self) -> bool {
        self.inner
            .started
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Mark the prefetch as started.
    pub fn mark_started(&self) {
        self.inner
            .started
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Whether the prefetch has finished (or there was nothing to fetch).
    pub fn is_done(&self) -> bool {
        self.inner.done.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Mark the prefetch as finished.
    pub fn mark_done(&self) {
        self.inner
            .done
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Store the handle to the background prefetch task.
    pub async fn set_handle(&self, handle: tokio::task::JoinHandle<()>) {
        *self.inner.handle.lock().await = Some(handle);
    }

    /// Await the background prefetch task to completion.
    ///
    /// The join handle is awaited while holding the internal lock so that
    /// concurrent callers serialize and every caller observes completion before
    /// returning (the handle itself can only be joined once). A no-op once the
    /// handle has already been joined or was never set. Returns an error
    /// description if the task did not complete cleanly.
    pub async fn join(&self) -> Result<(), String> {
        let mut guard = self.inner.handle.lock().await;
        if let Some(handle) = guard.take() {
            return handle.await.map_err(|err| err.to_string());
        }
        Ok(())
    }
}

/// Information about a rendered node, used for unit test hash computation.
#[derive(Debug, Clone)]
pub struct RenderedNodeInfo {
    pub sql: Arc<str>,
    pub materialization: DbtMaterialization,
}

/// One model's Jinja provenance, retained until the invocation writes its
/// single nested Parquet artifact.
#[derive(Debug)]
pub struct ModelRenderTrace {
    pub protocol_version: u32,
    pub dbt_version: &'static str,
    pub invocation_id: String,
    pub unique_id: String,
    pub filename: PathBuf,
    pub source_path: PathBuf,
    pub render_stage: &'static str,
    pub trace: RenderTrace,
}

pub struct TaskRunnerCtxInner {
    pub arg: Arc<RunTasksArgs>,
    pub worker_id: String,
    pub schedule: Schedule<String>,
    pub runtime_deps: BTreeMap<String, BTreeSet<String>>,
    pub base_context: Arc<BTreeMap<String, Value>>,
    pub analyze_stats: SccHashMap<String, Stat>,
    pub run_stats: SccHashMap<String, Stat>,
    pub data_test_execution_results: SccHashMap<String, CachedTestExecutionResult>,
    pub batch_results_map: SccHashMap<String, BatchResults>,
    pub main_adapter_responses: SccHashMap<String, AdapterResponse>,
    pub microbatch_execution_metrics: SccHashMap<String, ExecutionMetrics>,
    pub node_hashes: SccHashMap<String, String>,
    pub rendered_sql: SccHashMap<String, RenderedNodeInfo>,
    pub render_trace_attempts: parking_lot::Mutex<HashSet<String>>,
    pub render_traces: parking_lot::Mutex<Vec<ModelRenderTrace>>,
    pub freshness_seconds: SccHashMap<String, i64>,
    pub updates_on: SccHashMap<String, UpdatesOn>,
    pub execute: dbt_schemas::schemas::profiles::Execute,
    // TODO: Use SIPHash128 for fingerprinting the sets
    pub runnable_set: BTreeSet<String>,
    pub extended_ctx: Box<dyn ExtendedCtx>,
    pub compiled_sql_cache: Arc<dyn crate::CompiledSqlCache>,
    pub adhoc_runner: Arc<dyn crate::AdhocRunner>,
    pub materialization_resolver: Arc<MaterializationResolver>,
    pub root_project_name: String,
    /// The run's adapter store and the adapter globals each node render takes from it.
    pub(crate) adapter_globals: NodeAdapterGlobals,
    pub sources_extractor: Arc<dyn SourcesExtractor>,
    pub sql_rewriter: Arc<dyn SqlRewriter>,
    pub dbt_profile: Arc<DbtProfile>,
    pub runtime_config: Arc<DbtRuntimeConfig>,
    pub generic_test_relationships: GenericTestRelationships,
    /// Cross-model schema-inference state for `--infer-schemas`, shared by
    /// every task in this run.
    pub infer_schema_registry: Arc<dbt_common::infer_schema_registry::InferSchemaRegistry>,
    span_manager: Arc<SpanManager<FsResult<NodeStatus>, SkipReason>>,
    /// Captured show results; set by run_show, collected after the task loop.
    pub preview_results: parking_lot::Mutex<Option<Preview>>,
    /// Error from a failed show query; set by run_show when execution fails, collected after the task loop.
    pub preview_error: parking_lot::Mutex<Option<String>>,
    /// Coordinates unit-test schema hydration and memoization for this invocation.
    pub unit_test_schema: UnitTestSchemaState,
    // <Start> RunCache-related fields. These are only populated when the RunCache is enabled for the current execution.
    pub run_cache_ctx: RunCacheCtx,
    // <End> RunCache-related fields.
}

impl TaskRunnerCtxInner {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        arg: Arc<RunTasksArgs>,
        worker_id: String,
        schedule: Schedule<String>,
        base_context: BTreeMap<String, Value>,
        node_hashes: SccHashMap<String, String>,
        extended_ctx: Box<dyn ExtendedCtx>,
        compiled_sql_cache: Arc<dyn crate::CompiledSqlCache>,
        adhoc_runner: Arc<dyn crate::AdhocRunner>,
        resolver_state: &Arc<ResolverState>,
        generic_test_relationships: GenericTestRelationships,
        span_manager: Arc<SpanManager<FsResult<NodeStatus>, SkipReason>>,
        execute: dbt_schemas::schemas::profiles::Execute,
        adapter_globals: NodeAdapterGlobals,
        sources_extractor: Arc<dyn SourcesExtractor>,
        sql_rewriter: Arc<dyn SqlRewriter>,
        run_cache_ctx: RunCacheCtx,
    ) -> Self {
        let runnable_set = schedule
            .selected_nodes
            .iter()
            .filter_map(|node_id| {
                resolver_state
                    .nodes
                    .get_node(node_id)
                    .map(|node| node.common().unique_id.clone())
            })
            .collect();
        let runtime_deps = compute_runtime_dependencies(&resolver_state.nodes, &schedule);

        let materialization_resolver = MaterializationResolver::new(
            &resolver_state.macros.macros,
            &resolver_state.root_project_name,
        );

        let batch_results_map: SccHashMap<String, BatchResults> = {
            let map = SccHashMap::default();
            for (uid, br) in &arg.previous_batch_results {
                map.upsert_sync(uid.clone(), br.clone());
            }
            map
        };

        let infer_schema_registry =
            Arc::new(dbt_common::infer_schema_registry::InferSchemaRegistry::new());

        TaskRunnerCtxInner {
            arg,
            worker_id,
            schedule,
            runtime_deps,
            base_context: Arc::new(base_context),
            analyze_stats: SccHashMap::default(),
            run_stats: SccHashMap::default(),
            data_test_execution_results: SccHashMap::default(),
            batch_results_map,
            main_adapter_responses: SccHashMap::default(),
            microbatch_execution_metrics: SccHashMap::default(),
            node_hashes,
            rendered_sql: SccHashMap::default(),
            render_trace_attempts: parking_lot::Mutex::new(HashSet::new()),
            render_traces: parking_lot::Mutex::new(Vec::new()),
            freshness_seconds: SccHashMap::default(),
            updates_on: SccHashMap::default(),
            execute,
            runnable_set,
            extended_ctx,
            compiled_sql_cache,
            adhoc_runner,
            materialization_resolver: Arc::new(materialization_resolver),
            root_project_name: resolver_state.root_project_name.clone(),
            adapter_globals,
            sources_extractor,
            sql_rewriter,
            dbt_profile: Arc::new(resolver_state.dbt_profile.clone()),
            runtime_config: resolver_state.runtime_config.clone(),
            generic_test_relationships,
            infer_schema_registry,
            span_manager,
            preview_results: parking_lot::Mutex::new(None),
            preview_error: parking_lot::Mutex::new(None),
            unit_test_schema: UnitTestSchemaState::default(),
            run_cache_ctx,
        }
    }

    pub fn span_manager(&self) -> Arc<SpanManager<FsResult<NodeStatus>, SkipReason>> {
        self.span_manager.clone()
    }
}

fn compute_runtime_dependencies(
    nodes: &Nodes,
    schedule: &Schedule<String>,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for node_id in schedule.selected_nodes.iter() {
        let node = nodes.get_node(node_id).expect("Node not found");
        let unique_id = node.common().unique_id.clone();
        let mut dependency_set = BTreeSet::new();
        for dep in node.base().depends_on.nodes.iter() {
            if !nodes.contains(dep) {
                continue;
            }
            dependency_set.insert(dep.clone());
        }
        for scheduled_dep in schedule.deps.get(&unique_id).cloned().unwrap_or_default() {
            if scheduled_dep.starts_with("source.") || scheduled_dep.starts_with("seed.") {
                dependency_set.insert(scheduled_dep);
            }
        }
        deps.insert(unique_id, dependency_set);
    }
    deps
}

/// Virtual context that is part of the bigger [`TaskRunnerCtx`] structure.
///
/// It allows carrying additional information without coupling the tasks runner
/// with every piece of information available in the context.
pub trait ExtendedCtx: Send + Sync + Any {
    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
    fn into_any(self: Box<Self>) -> Box<dyn Any>;

    fn on_test_failure(
        &self,
        ctx: &TaskRunnerCtx,
        node: &Arc<dyn Task>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>>;

    fn is_sidecar(&self) -> bool;

    fn should_statically_skip_data_test(
        &self,
        _model_unique_id: &str,
        _test_metadata: &TestMetadata,
        _column_name: &str,
    ) -> bool {
        false
    }
}

/// The owned slice of a [`TaskRunnerCtx`] that blocking work needs.
///
/// It carries four of the ctx's six `Arc`s rather than cloning the whole
/// thing.
///
/// Everything shared sits behind an `Arc`, and the mutable state inside
/// [`TaskRunnerCtxInner`] is interior-mutable, so writes through this handle
/// are visible to the task's own ctx.
#[derive(Clone)]
pub struct BlockingTaskCtx {
    pub inner: Arc<TaskRunnerCtxInner>,
    pub env: Arc<JinjaEnv>,
    pub data_store: Arc<dyn DataStoreTrait>,
    pub resolver_state: Arc<ResolverState>,
    /// Copied, not shared: see [`TaskRunnerCtx::thread_id`].
    pub thread_id: i32,
}

impl BlockingTaskCtx {
    pub fn adapter_store(&self) -> &Arc<AdapterStore> {
        self.inner.adapter_globals.store()
    }

    pub fn dbt_profile(&self) -> &DbtProfile {
        &self.inner.dbt_profile
    }

    pub fn extended_ctx<T: ExtendedCtx + 'static>(&self) -> Option<&T> {
        self.inner.extended_ctx.as_any().downcast_ref::<T>()
    }

    pub fn nodes(&self) -> &Nodes {
        &self.resolver_state.nodes
    }
}

#[derive(Clone)]
pub struct TaskRunnerCtx {
    pub inner: Arc<TaskRunnerCtxInner>,
    pub env: Arc<JinjaEnv>,
    pub schema_cache: Arc<dyn SchemaStoreTrait>,
    pub data_store: Arc<dyn DataStoreTrait>,
    pub resolver_state: Arc<ResolverState>, // TODO: make private
    pub rendering_listener_factory:
        Arc<dyn dbt_jinja_utils::listener::RenderingEventListenerFactory>,
    /// Logical worker slot assigned by the visitor before task execution.
    /// Appears in stats as `"Thread-{N}"` and in Jinja as `{{ thread_id }}`.
    pub thread_id: i32,
    // **** DO NOT ADD Arc<> FIELDS HERE ****
    // Tokio spends a lot of time deallocating the TaskRunnerCtx for fast operations.
    // If you need to add a field, add it to TaskRunnerCtxInner instead.
    // (Plain scalars like thread_id are fine — only Arc/heap fields are expensive to drop.)
}

impl TaskRunnerCtx {
    /// Takes the handles blocking work needs off this ctx.
    pub fn blocking_ctx(&self) -> BlockingTaskCtx {
        BlockingTaskCtx {
            inner: Arc::clone(&self.inner),
            env: Arc::clone(&self.env),
            data_store: Arc::clone(&self.data_store),
            resolver_state: Arc::clone(&self.resolver_state),
            thread_id: self.thread_id,
        }
    }

    pub async fn is_data_test_statically_skippable(&self, unique_id: &str) -> bool {
        if !self
            .inner
            .arg
            .optimize_tests
            .contains(&OptimizeTestsOptions::TestStaticAnalysis)
        {
            return false;
        }

        let Some(test) = self.nodes().tests.get(unique_id) else {
            return false;
        };
        if !is_data_test_static_analysis_eligible(test) {
            return false;
        }

        let Some(column) = test.__test_attr__.column_name.as_deref() else {
            return false;
        };
        let Some(test_metadata) = test.__test_attr__.test_metadata.as_ref() else {
            return false;
        };
        let Some(model_unique_id) = test.__test_attr__.attached_node.as_deref() else {
            return false;
        };

        self.inner.extended_ctx.should_statically_skip_data_test(
            model_unique_id,
            test_metadata,
            column,
        )
    }
}

impl TaskRunnerCtx {
    pub fn root_project_name(&self) -> &str {
        &self.inner.root_project_name
    }

    /// The adapter unannotated nodes run on.
    ///
    /// Named for what it returns. It used to be `adapter_type()`, which read as
    /// "the adapter" and was taken as such by callers that meant the node's --
    /// the bug fixed on the render and materialize paths. Every remaining caller
    /// is now asserting it wants the *target default*, which is reviewable.
    ///
    /// Read off the store rather than stored alongside it, so there is one answer
    /// to "what is the default" and it cannot drift from the adapter the store
    /// hands out for it.
    pub fn default_adapter_type(&self) -> AdapterType {
        self.adapter_store().default_adapter_type()
    }

    /// Every adapter the active target declares. Ask it for the adapter that
    /// executes a given adapter type; see [`AdapterStore`].
    pub fn adapter_store(&self) -> &Arc<AdapterStore> {
        self.inner.adapter_globals.store()
    }

    /// The adapter globals every node render takes; see [`NodeAdapterGlobals`].
    pub fn adapter_globals(&self) -> &NodeAdapterGlobals {
        &self.inner.adapter_globals
    }

    /// The adapter that executes `node` outside compute_platform (a lakecompute node gets the run
    /// adapter).
    pub fn adapter_for(&self, node: &dyn InternalDbtNodeAttributes) -> FsResult<Arc<Adapter>> {
        self.adapter_store().get(self.adapter_type_for(node))
    }

    /// [`Self::adapter_for`]'s type; the run adapter is [`AdapterStore::run_adapter_type`].
    pub fn adapter_type_for(&self, node: &dyn InternalDbtNodeAttributes) -> AdapterType {
        adapter_type_outside_compute_platform(
            node.node_adapter(),
            self.adapter_store().run_adapter_type(),
        )
    }

    /// Whether the invocation was cancelled (Ctrl+C or `--fail-fast`), read from the token of
    /// [`Self::adapter_for`]`(node)`. A failed lookup returns false, so the task records a normal
    /// error.
    pub fn is_cancelled(&self, node: &dyn InternalDbtNodeAttributes) -> bool {
        self.adapter_for(node)
            .is_ok_and(|adapter| adapter.cancellation_token().is_cancelled())
    }

    /// Whether a failed node stopped the run under `--fail-fast`.
    pub fn stopped_by_fail_fast(&self) -> bool {
        self.inner.arg.fail_fast_flag && self.inner.arg.fail_fast.has_triggered()
    }

    /// One node's run-phase base context: the node's task keys and its adapter overlay
    /// layered over the run's base context.
    pub fn run_base_context(&self, node: &dyn InternalDbtNodeAttributes) -> FsResult<Value> {
        self.node_base_context(node, self.adapter_type_for(node))
    }

    /// A compute_platform node's run base context: its own adapter's overlay, as at compile.
    pub fn compute_platform_base_context(
        &self,
        node: &dyn InternalDbtNodeAttributes,
    ) -> FsResult<Value> {
        self.node_base_context(node, node.node_adapter())
    }

    fn node_base_context(
        &self,
        node: &dyn InternalDbtNodeAttributes,
        adapter_type: AdapterType,
    ) -> FsResult<Value> {
        let mut ctx = self.base_context_overlay();
        add_task_context(&mut ctx, node.common(), &self.thread_id);
        self.adapter_globals()
            .insert_for_node(&mut ctx, adapter_type)?;
        Ok(Value::from(ctx))
    }

    pub fn extended_ctx<T: ExtendedCtx + 'static>(&self) -> Option<&T> {
        self.inner.extended_ctx.as_any().downcast_ref::<T>()
    }

    pub fn dbt_profile(&self) -> &DbtProfile {
        &self.inner.dbt_profile
    }

    pub fn runtime_config(&self) -> &DbtRuntimeConfig {
        &self.inner.runtime_config
    }

    pub fn generic_test_relationships(&self) -> &GenericTestRelationships {
        &self.inner.generic_test_relationships
    }

    pub fn resolver_state(&self) -> &Arc<ResolverState> {
        &self.resolver_state
    }

    pub fn has_seed(&self, base_db: &str, base_schema: &str, base_identifier: &str) -> bool {
        self.resolver_state.nodes.seeds.values().any(|seed| {
            seed.base().database == base_db
                && seed.base().schema == base_schema
                && seed.base().alias == base_identifier
                && self
                    .inner
                    .runnable_set
                    .contains(seed.common().unique_id.as_str())
        })
    }

    pub fn try_get_model_original_file_path(&self, unique_id: &str) -> Option<&DbtPath> {
        self.resolver_state
            .nodes
            .models
            .get(unique_id)
            .map(|model| &model.__common_attr__.original_file_path)
    }

    pub fn try_get_relation_from_node(&self, unique_id: &str) -> Option<Arc<dyn BaseRelation>> {
        self.resolver_state.nodes.get_node(unique_id).map(|node| {
            create_relation_from_node(node.node_adapter(), node, None)
                .expect("Failed to create relation from node")
                .into()
        })
    }

    pub fn defer_nodes(&self) -> Option<&Nodes> {
        self.resolver_state.defer_nodes.as_ref()
    }

    /// Get the nodes from the resolver state.
    pub fn nodes(&self) -> &Nodes {
        &self.resolver_state.nodes
    }

    /// Get the node resolver for ref/source resolution.
    pub fn node_resolver(&self) -> Arc<dyn NodeResolverTracker> {
        self.resolver_state.node_resolver.clone()
    }

    /// An empty overlay over the shared base context, to add a context's own
    /// entries without copying the base.
    pub fn base_context_overlay(&self) -> OverlayMap {
        OverlayMap::new(Value::from_dyn_object(Arc::clone(&self.inner.base_context)))
    }

    #[allow(clippy::type_complexity, clippy::too_many_arguments)]
    pub fn build_compile_node_context<T>(
        &self,
        model: Arc<T>,
        base_context: &Value,
        ref_validation_config: DependencyValidationConfig,
    ) -> FsResult<(OverlayMap, Arc<SccHashMap<String, Value>>)>
    where
        T: InternalDbtNodeAttributes + ?Sized,
    {
        // The node's own adapter, not the target's default: `+adapter` already
        // drives macro dispatch (`DIALECT`, inserted by the callee), and the same
        // choice has to reach relation rendering and introspection or the node
        // dispatches to one adapter's macros while talking to another's
        // connection.
        let node_adapter = model.node_adapter();
        let is_operation = model.resource_type() == NodeType::Operation;
        let (mut ctx, config_map) = build_compile_node_context_inner(
            model,
            node_adapter,
            base_context,
            self.root_project_name(),
            self.resolver_state.node_resolver.clone(),
            self.inner.runtime_config.clone(),
            ref_validation_config,
        )?;

        // A hook's `DbtOperation` is parsed on the default adapter, but the hook runs on the
        // run adapter, which `--adapter` sets.
        if is_operation {
            let run_adapter = self.adapter_store().run_adapter_type();
            self.adapter_globals()
                .insert_for_hook(&mut ctx, run_adapter)?;
        } else {
            self.adapter_globals()
                .insert_for_node(&mut ctx, node_adapter)?;
        }

        Ok((ctx, config_map))
    }

    pub fn on_test_failure(
        &self,
        node: &Arc<dyn Task>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        self.inner.extended_ctx.on_test_failure(self, node)
    }

    pub fn is_sidecar(&self) -> bool {
        self.inner.extended_ctx.is_sidecar()
    }
}

/// The adapter that prepares and reads a node's relations outside its write path:
/// the node's own, except that a LakeCompute node uses `run_adapter`.
pub fn adapter_type_outside_compute_platform(
    node_adapter: AdapterType,
    run_adapter: AdapterType,
) -> AdapterType {
    match node_adapter {
        AdapterType::LakeCompute => run_adapter,
        other => other,
    }
}

/// The adapter whose warehouse holds this node's relation, for schema lookups.
pub fn schema_warehouse_adapter_type(
    node: &dyn InternalDbtNodeAttributes,
    run_adapter: AdapterType,
) -> AdapterType {
    adapter_type_outside_compute_platform(node.node_adapter(), run_adapter)
}

/// `items` by adapter, in their order: the run adapter's group first, then the declared adapters
/// in declaration order, then any adapter the target does not declare.
pub fn group_by_fetch_adapter<T>(
    items: Vec<(AdapterType, T)>,
    run_adapter: AdapterType,
    declared: &[AdapterType],
) -> Vec<(AdapterType, Vec<T>)> {
    let mut groups: Vec<(AdapterType, Vec<T>)> = std::iter::once(run_adapter)
        .chain(declared.iter().copied().filter(|t| *t != run_adapter))
        .map(|t| (t, Vec::new()))
        .collect();
    for (adapter_type, item) in items {
        match groups.iter_mut().find(|(t, _)| *t == adapter_type) {
            Some((_, group)) => group.push(item),
            None => groups.push((adapter_type, vec![item])),
        }
    }
    groups.retain(|(_, group)| !group.is_empty());
    groups
}

/// Adds one batch's main-response metrics to the model's total; a batch with no response unsets it.
pub fn record_microbatch_metrics(
    totals: &SccHashMap<String, ExecutionMetrics>,
    unique_id: &str,
    response: Option<&AdapterResponse>,
) {
    let metrics = response
        .map(|response| response.execution_metrics())
        .unwrap_or_default();
    totals
        .entry_sync(unique_id.to_string())
        .and_modify(|total| total.accumulate(metrics))
        .or_insert(metrics);
}

/// RunModel metrics: the batch total for microbatch models, else the main response.
pub fn node_execution_metrics(
    is_microbatch: bool,
    unique_id: &str,
    microbatch_totals: &SccHashMap<String, ExecutionMetrics>,
    main_responses: &SccHashMap<String, AdapterResponse>,
) -> Option<ExecutionMetrics> {
    if is_microbatch {
        Some(
            microbatch_totals
                .read_sync(unique_id, |_, total| *total)
                .unwrap_or_default(),
        )
    } else {
        main_responses.read_sync(unique_id, |_, response| response.execution_metrics())
    }
}

#[cfg(test)]
mod execution_metrics_tests {
    use super::*;

    fn response(rows: i64, bytes_processed: i64) -> AdapterResponse {
        AdapterResponse::new()
            .with_rows_affected(rows)
            .with("bytes_processed", bytes_processed)
            .with("bytes_billed", bytes_processed * 2)
            .with("slot_ms", 7_i64)
    }

    #[test]
    fn microbatch_batches_sum() {
        let totals = SccHashMap::default();
        record_microbatch_metrics(&totals, "model.a", Some(&response(10, 100)));
        record_microbatch_metrics(&totals, "model.a", Some(&response(5, 300)));

        assert_eq!(
            totals.read_sync("model.a", |_, v| *v).unwrap(),
            ExecutionMetrics {
                rows_affected: Some(15),
                bytes_processed: Some(400),
                bytes_billed: Some(800),
                slot_ms: Some(14),
            }
        );
    }

    #[test]
    fn microbatch_first_batch_without_response_leaves_total_unset() {
        let totals = SccHashMap::default();
        record_microbatch_metrics(&totals, "model.a", None);
        record_microbatch_metrics(&totals, "model.a", Some(&response(10, 100)));

        assert_eq!(
            totals.read_sync("model.a", |_, v| *v).unwrap(),
            ExecutionMetrics::default()
        );
    }

    #[test]
    fn microbatch_models_are_tracked_separately() {
        let totals = SccHashMap::default();
        record_microbatch_metrics(&totals, "model.a", Some(&response(10, 100)));
        record_microbatch_metrics(&totals, "model.b", Some(&response(1, 1)));

        assert_eq!(
            totals.read_sync("model.a", |_, v| v.rows_affected).unwrap(),
            Some(10)
        );
        assert_eq!(
            totals.read_sync("model.b", |_, v| v.rows_affected).unwrap(),
            Some(1)
        );
    }

    #[test]
    fn node_metrics_selects_source_by_materialization() {
        let totals = SccHashMap::default();
        let main = SccHashMap::default();
        record_microbatch_metrics(&totals, "model.mb", Some(&response(10, 100)));
        record_microbatch_metrics(&totals, "model.mb", Some(&response(5, 300)));
        main.upsert_sync("model.mb".to_string(), response(99, 99));
        main.upsert_sync("model.t".to_string(), response(3, 30));

        let microbatch = node_execution_metrics(true, "model.mb", &totals, &main).unwrap();
        assert_eq!(microbatch.rows_affected, Some(15));

        let table = node_execution_metrics(false, "model.t", &totals, &main).unwrap();
        assert_eq!(table.rows_affected, Some(3));

        assert_eq!(
            node_execution_metrics(false, "model.x", &totals, &main),
            None
        );
        assert_eq!(
            node_execution_metrics(true, "model.none", &totals, &main),
            Some(ExecutionMetrics::default())
        );
    }
}

#[cfg(test)]
mod adapter_routing_tests {
    use super::*;
    use dbt_schemas::schemas::{DbtModel, NodeBaseAttributes};

    #[test]
    fn adapter_type_outside_compute_platform_routes_only_lakecompute_to_the_run_adapter() {
        for node_adapter in [
            AdapterType::Snowflake,
            AdapterType::Bigquery,
            AdapterType::DuckDB,
        ] {
            assert_eq!(
                adapter_type_outside_compute_platform(node_adapter, AdapterType::Snowflake),
                node_adapter
            );
        }
        for run_adapter in [
            AdapterType::Snowflake,
            AdapterType::Bigquery,
            AdapterType::LakeCompute,
        ] {
            assert_eq!(
                adapter_type_outside_compute_platform(AdapterType::LakeCompute, run_adapter),
                run_adapter
            );
        }
    }

    #[test]
    fn schema_warehouse_adapter_type_is_the_nodes_adapter_except_lakecompute() {
        let model_on = |adapter| DbtModel {
            __base_attr__: NodeBaseAttributes {
                adapter,
                ..Default::default()
            },
            ..Default::default()
        };
        for node_adapter in [
            AdapterType::DuckDB,
            AdapterType::Bigquery,
            AdapterType::Snowflake,
        ] {
            assert_eq!(
                schema_warehouse_adapter_type(&model_on(node_adapter), AdapterType::Snowflake),
                node_adapter
            );
        }
        for run_adapter in [AdapterType::Snowflake, AdapterType::Bigquery] {
            assert_eq!(
                schema_warehouse_adapter_type(&model_on(AdapterType::LakeCompute), run_adapter),
                run_adapter
            );
        }
    }

    #[test]
    fn fetch_groups_run_the_run_adapter_first_then_declaration_order() {
        use AdapterType::{Bigquery, DuckDB, Snowflake};
        // One adapter: one group, the list as it was.
        assert_eq!(
            group_by_fetch_adapter(
                vec![(Snowflake, "a"), (Snowflake, "b"), (Snowflake, "c")],
                Snowflake,
                &[Snowflake],
            ),
            vec![(Snowflake, vec!["a", "b", "c"])]
        );
        // The run adapter's group is first whatever the declaration order; each group keeps
        // the list's order; an undeclared adapter's group is last.
        assert_eq!(
            group_by_fetch_adapter(
                vec![
                    (Bigquery, "a"),
                    (DuckDB, "b"),
                    (Snowflake, "c"),
                    (DuckDB, "d")
                ],
                Snowflake,
                &[DuckDB, Snowflake],
            ),
            vec![
                (Snowflake, vec!["c"]),
                (DuckDB, vec!["b", "d"]),
                (Bigquery, vec!["a"]),
            ]
        );
        // No relation for the run adapter: no group for it.
        assert_eq!(
            group_by_fetch_adapter(vec![(DuckDB, "a")], Snowflake, &[Snowflake, DuckDB]),
            vec![(DuckDB, vec!["a"])]
        );
    }
}
