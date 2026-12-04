use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use dbt_adapter::response::AdapterResponse;
use dbt_adapter::{Adapter, AdapterStore};
use dbt_common::FsError;
use dbt_common::FsResult;
use dbt_common::cancellation::CancellationToken;
use dbt_common::create_info_span;
use dbt_common::io_args::FsCommand;
use dbt_common::sccmap;
use dbt_common::stats::{NodeStatus, Stat};
use dbt_common::tracing::dbt_emit::{emit_debug_log_message, emit_error_log_from_fs_error};
use dbt_common::tracing::span_info::{SpanStatusRecorder, record_span_status_with_attrs};
use dbt_dag::schedule::Schedule;
use dbt_jinja_utils::jinja_environment::JinjaEnv;
use dbt_jinja_utils::phases::NodeAdapterGlobals;
use dbt_jinja_utils::phases::run::reset_result_store;
use dbt_scheduler::schedule::summarize_stats;
use dbt_schema_store::DataStoreTrait;
use dbt_schema_store::SchemaStoreTrait;
use dbt_schema_store::store::SchemaStore;
use dbt_schemas::schemas::ContextRunResult;
use dbt_schemas::schemas::common::DbtMaterialization;
use dbt_schemas::schemas::manifest::DbtOperation;
use dbt_schemas::schemas::profiles::Execute;
use dbt_schemas::state::ResolverState;
use dbt_schemas::stats::Stats;
use dbt_state::telemetry::SharedEventOrder;
use dbt_tasks_core::RunTaskResults;
use dbt_tasks_core::RunTasksArgs;
use dbt_tasks_core::TaskRunnerStats;
use dbt_tasks_core::context::TaskRunnerCtx;
use dbt_tasks_core::context_factory::TaskRunnerCtxFactory;
use dbt_tasks_core::run_cache_lifecycle::RunCacheLifecycle;
use dbt_tasks_core::static_analysis_buckets::StaticAnalysisBuckets;
use dbt_tasks_core::task::{TP, Task};
use dbt_tasks_core::task_runner_hooks::TaskRunnerHooks;
use dbt_tasks_core::test_aggregation::GenericTestRelationships;
use dbt_tasks_core::{CompiledSqlCache, PreTaskRunData};
use dbt_telemetry::{ExecutionPhase, PhaseExecuted};
use dbt_telemetry::{HookOutcome, HookProcessed, HookType};
use dbt_yaml::Spanned;

use minijinja::value::OverlayMap;
use petgraph::Graph;
use tracing::Instrument;
use tracing::instrument;

use crate::register_seeds;
use crate::render_trace_parquet::write_collected_render_traces;
use crate::run_operation::run_operation_on_run_with_ctx;
use crate::task::effective_unit_test_execute;
use crate::utils::filter_missing_schemas;
use crate::utils::get_catalog_schemas_and_ids_by_adapter;
use crate::utils::register_catalog_schemas_remote;
use crate::visitor::visit_parallel;
use crate::visitor::visit_sequential;

/// After a cancelled run, how long the task runner waits for
/// `TaskRunnerHooks::did_collect_all_run_task_results`. The whole command has
/// `TIMEOUT_AFTER_CTRL_C` after the cancel, which must also cover the visit's wait for running
/// tasks and writing the run's artifacts, so this stays well under it.
const CANCELLED_RUN_HOOK_TIMEOUT: Duration = Duration::from_millis(500);

/// dbt Core's `num_nodes`: every selected node with a run step, also when it is
/// skipped, but not ephemeral models.
fn run_node_count(graph: &Graph<Arc<dyn Task>, ()>) -> usize {
    graph
        .node_weights()
        .filter(|task| task.task_phase() == Some(TP::Run))
        .flat_map(|task| task.dbt_nodes())
        .filter(|node| node.materialized() != DbtMaterialization::Ephemeral)
        .count()
}

pub fn summarize_task_runner_stats(
    ctx: &TaskRunnerCtx,
    schedule: &Schedule<String>,
) -> TaskRunnerStats {
    let compile = Stats {
        stats: summarize_stats(schedule, &ctx.inner.analyze_stats),
        batch_results: Default::default(),
        compiled_code: Default::default(),
    };
    let batch_results = sccmap::to_vec_cloned(&ctx.inner.batch_results_map)
        .into_iter()
        .collect();
    let compiled_code = sccmap::to_vec_cloned(&ctx.inner.rendered_sql)
        .into_iter()
        .map(|(unique_id, info)| (unique_id, info.sql))
        .collect();
    let run = Stats {
        stats: summarize_stats(schedule, &ctx.inner.run_stats),
        batch_results,
        compiled_code,
    };
    TaskRunnerStats { compile, run }
}

/// `--infer-schemas` binds without a catalog and never executes against a
/// real warehouse, so on-run-start hooks (arbitrary SQL, run for side
/// effects on the target) have nothing meaningful to run against — skip
/// them if there's nothing to run in the first place. `dbt check` runs no
/// nodes, so it skips them too: they would only connect to the warehouse.
fn should_run_on_run_start_hooks(
    command: FsCommand,
    infer_schemas_and_typeless: bool,
    has_hooks: bool,
) -> bool {
    command != FsCommand::Check && !infer_schemas_and_typeless && has_hooks
}

/// Same reasoning as `should_run_on_run_start_hooks`, for the post-hooks
/// phase (on-run-end hooks plus any other post-run bookkeeping gated behind
/// remote execution).
fn should_run_post_hooks(
    command: FsCommand,
    execute: Execute,
    skip_post_hooks: bool,
    infer_schemas_and_typeless: bool,
) -> bool {
    command != FsCommand::Check
        && execute == Execute::Remote
        && !skip_post_hooks
        && !infer_schemas_and_typeless
}

pub struct TaskRunner {
    hooks: Box<dyn TaskRunnerHooks>,
    adapter: Arc<Adapter>,
    adapter_store: Arc<AdapterStore>,
    pub resolved_state: Arc<ResolverState>,
    jinja_env: Arc<JinjaEnv>,
    schema_store: Arc<SchemaStore>,
    data_store: Arc<dyn DataStoreTrait>,
    compiled_sql_cache: Arc<dyn CompiledSqlCache>,
    ctx_factory: Arc<dyn TaskRunnerCtxFactory>,
    static_analysis_buckets: Arc<dyn StaticAnalysisBuckets>,
    run_cache: Arc<RunCacheLifecycle>,
}

impl TaskRunner {
    pub fn new(
        hooks: Box<dyn TaskRunnerHooks>,
        adapter: Arc<Adapter>,
        adapter_store: Arc<AdapterStore>,
        resolved_state: Arc<ResolverState>,
        jinja_env: Arc<JinjaEnv>,
        schema_store: Arc<SchemaStore>,
        data_store: Arc<dyn DataStoreTrait>,
        compiled_sql_cache: Arc<dyn CompiledSqlCache>,
        ctx_factory: Arc<dyn TaskRunnerCtxFactory>,
        static_analysis_buckets: Arc<dyn StaticAnalysisBuckets>,
        run_cache: Arc<RunCacheLifecycle>,
    ) -> Self {
        Self {
            hooks,
            adapter,
            adapter_store,
            resolved_state,
            jinja_env,
            schema_store,
            data_store,
            compiled_sql_cache,
            ctx_factory,
            static_analysis_buckets,
            run_cache,
        }
    }

    pub fn into_empty_results(self) -> FsResult<RunTaskResults> {
        Ok(RunTaskResults {
            stats: TaskRunnerStats {
                compile: Stats::default(),
                run: Stats::default(),
            },
            adapter_responses: HashMap::new(),
            storeables: Vec::new(),
            showables: Vec::new(),
            jinja_env: self.jinja_env,
            resolved_state: self.resolved_state,
            preview: None,
            node_count: 0,
        })
    }

    pub async fn register_seeds_for_selected_ids(
        &self,
        run_task_args: &RunTasksArgs,
        schedule: &Schedule<String>,
    ) -> FsResult<()> {
        // Pre-register only *selected* seeds (not frontier dependencies) so that
        // frontier seeds don't mask "missing in remote" static analysis errors.
        let selected_seed_ids: Vec<&String> = schedule
            .sorted_nodes
            .iter()
            .filter(|uid| {
                self.resolved_state.nodes.seeds.contains_key(*uid)
                    && schedule.selected_nodes.contains(*uid)
            })
            .collect();
        register_seeds::pre_register_seeds(
            &selected_seed_ids,
            &self.resolved_state.nodes.seeds,
            Arc::clone(&self.schema_store) as Arc<dyn SchemaStoreTrait>,
            Arc::clone(&self.data_store),
            &self.adapter_store,
            Arc::clone(self.adapter.engine().type_ops()),
            &run_task_args.io.in_dir,
        )
        .await;

        Ok(())
    }

    /// Print the task graph for debugging
    ///
    /// Make sure to gate this behind a show option since this function will eagerly
    /// calculate and emit an event which can be expensive for large graphs.
    pub fn show_taskgraph(&self, graph: &Graph<Arc<dyn Task>, ()>) {
        self.hooks.show_taskgraph(graph);
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_context(
        &self,
        run_task_args: Arc<RunTasksArgs>,
        generic_test_relationships: GenericTestRelationships,
        graph: &Graph<Arc<dyn Task>, ()>,
        base_context: BTreeMap<String, minijinja::Value>,
        schedule: Schedule<String>,
        freshness_results: Option<Box<dyn PreTaskRunData>>,
        shared_event_order: Option<SharedEventOrder>,
    ) -> Result<TaskRunnerCtx, Box<FsError>> {
        let extended_ctx_factory = self
            .hooks
            .create_extended_ctx_factory(&run_task_args)
            .await?;
        let invocation_id = run_task_args.io.invocation_id.to_string();
        Arc::clone(&self.ctx_factory)
            .build(
                run_task_args,
                invocation_id,
                Arc::clone(&self.resolved_state),
                extended_ctx_factory,
                generic_test_relationships,
                graph,
                Arc::clone(&self.schema_store) as Arc<dyn SchemaStoreTrait>,
                Arc::clone(&self.data_store),
                Arc::clone(&self.compiled_sql_cache),
                base_context,
                schedule,
                Arc::clone(&self.jinja_env),
                freshness_results,
                Arc::clone(&self.static_analysis_buckets),
                Arc::clone(&self.adapter),
                NodeAdapterGlobals::new(
                    Arc::clone(&self.adapter_store),
                    &self.resolved_state.dbt_profile,
                ),
                self.run_cache.clone(),
                shared_event_order,
            )
            .await
    }

    fn should_register_schemas(
        &self,
        run_task_args: &RunTasksArgs,
        schedule: &Schedule<String>,
    ) -> bool {
        let execute = Execute::from_compute_flag(run_task_args.local_execution_backend);
        // Do not pre-register warehouse schemas when every selected runnable is
        // a unit test whose resolved compute override is local.
        let selected_nodes_need_remote = schedule.selected_nodes.iter().any(|unique_id| {
            self.resolved_state
                .nodes
                .unit_tests
                .get(unique_id)
                .is_none_or(|unit_test| {
                    effective_unit_test_execute(unit_test, execute) == Execute::Remote
                })
        });

        run_task_args.command == FsCommand::Clone
            || (run_task_args.is_runnable()
                && execute == Execute::Remote
                && selected_nodes_need_remote)
    }

    async fn register_schemas(
        &self,
        ctx: &TaskRunnerCtx,
        schedule: &Schedule<String>,
    ) -> FsResult<()> {
        // Walking the schedule is pure in-memory work; only the adapter calls
        // below talk to the warehouse and need the blocking pool.
        let groups = get_catalog_schemas_and_ids_by_adapter(
            &self.resolved_state.nodes,
            schedule,
            self.adapter.adapter_type(),
        );
        // One adapter at a time, so a recorded run keeps its order.
        for (adapter_type, selected_catalog_schemas) in groups {
            let adapter = ctx.adapter_store().get(adapter_type)?;
            let mut group_context = ctx.base_context_overlay();
            ctx.adapter_globals()
                .insert_for_connection(&mut group_context, adapter_type)?;
            self.register_adapter_schemas(adapter, selected_catalog_schemas, group_context)
                .await?;
        }
        Ok(())
    }

    async fn register_adapter_schemas(
        &self,
        adapter: Arc<Adapter>,
        selected_catalog_schemas: BTreeMap<String, BTreeMap<String, String>>,
        base_context: OverlayMap,
    ) -> FsResult<()> {
        let jinja_env = Arc::clone(&self.jinja_env);
        let filter_adapter = Arc::clone(&adapter);
        let filter_context = base_context.clone();
        let missing_catalog_schemas = dbt_runtime::spawn_blocking(move || {
            let state = jinja_env.new_state_with_context(filter_context);
            filter_missing_schemas(&filter_adapter, &state, &selected_catalog_schemas)
        })
        .await??;

        // Keep schema creation sequential during recording and replay because
        // Time Machine requires writes to occur in recorded order.
        let schema_batches = if adapter.time_machine().is_some() {
            vec![missing_catalog_schemas]
        } else {
            missing_catalog_schemas
                .into_iter()
                .map(|catalog_schema| vec![catalog_schema])
                .collect()
        };
        // Submit all batches before awaiting so schema creation can overlap.
        let create_handles = schema_batches
            .into_iter()
            .map(|catalog_schemas| {
                let jinja_env = Arc::clone(&self.jinja_env);
                let adapter = Arc::clone(&adapter);
                let mut base_context = base_context.clone();
                // Cloning the context shares the result store, so concurrent creates could
                // overwrite or consume each other's statement results.
                reset_result_store(&mut base_context);
                dbt_runtime::spawn_blocking(move || {
                    let state = jinja_env.new_state_with_context(base_context);
                    register_catalog_schemas_remote(&adapter, &state, catalog_schemas)
                })
            })
            .collect::<Vec<_>>();
        // Await every create, even after a failure, so none is still running when the run reports
        // the error. `and` keeps the first error in submission order.
        let mut outcome: FsResult<()> = Ok(());
        for create in create_handles {
            outcome = outcome.and(create.await.map_err(Into::into).flatten());
        }
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    #[instrument(name = "run_tasks_with_listener", skip_all, level = "trace")]
    pub async fn run(
        mut self,
        run_task_args: Arc<RunTasksArgs>,
        schedule: Schedule<String>,
        mut ctx: TaskRunnerCtx,
        graph: Graph<Arc<dyn Task>, ()>,
        has_dynamic_closure: bool,
        token: CancellationToken,
    ) -> Result<RunTaskResults, Box<FsError>> {
        self.hooks.will_run(&run_task_args, &schedule);

        let registered_schemas = if self.should_register_schemas(run_task_args.as_ref(), &schedule)
        {
            self.register_schemas(&ctx, &schedule).await?;
            true
        } else {
            false
        };

        self.hooks
            .did_register_schemas(registered_schemas, &run_task_args, &schedule, &mut ctx)
            .await?;

        let mut on_run_start_sqls = Vec::new();

        // Create span for on-run-start phase if there are any hooks
        let on_run_start_span = if should_run_on_run_start_hooks(
            run_task_args.command,
            run_task_args.infer_schemas_and_typeless || run_task_args.skip_on_run_start_hooks,
            !self.resolved_state.operations.on_run_start.is_empty(),
        ) {
            Some(create_info_span(PhaseExecuted::start_with_node_count(
                ExecutionPhase::OnRunStart,
                self.resolved_state.operations.on_run_start.len() as u64,
            )))
        } else {
            None
        };

        // Execute all on-run-start hooks and record status on phase span
        if let Some(ref span) = on_run_start_span {
            let result: FsResult<()> = async {
                for (idx, operation) in self
                    .resolved_state
                    .operations
                    .on_run_start
                    .iter()
                    .enumerate()
                {
                    // Create span for individual hook with HookProcessed event
                    let hook_span = create_info_span(HookProcessed::start_on_run(
                        operation.__common_attr__.package_name.as_str(),
                        operation.__common_attr__.name.as_str(),
                        HookType::OnRunStart,
                        idx as u32,
                        operation.__common_attr__.unique_id.as_str(),
                    ));

                    let result =
                        run_operation_on_run_with_ctx(operation, &ctx, &None, &None, &None)
                            .instrument(hook_span.clone())
                            .await;

                    let (hook_outcome, error_message) = match &result {
                        Ok(rendered_sql) => {
                            on_run_start_sqls.push(rendered_sql.clone());
                            (HookOutcome::Success, None)
                        }
                        Err(e) => (HookOutcome::Error, Some(e.message().to_string())),
                    };

                    record_span_status_with_attrs(
                        &hook_span,
                        |attrs| {
                            if let Some(hook_attrs) = attrs.downcast_mut::<HookProcessed>() {
                                hook_attrs.set_hook_outcome(hook_outcome);
                            }
                        },
                        error_message.as_deref(),
                    );

                    result?;
                }
                Ok(())
            }
            .instrument(span.clone())
            .await
            .record_status(span);

            result?;
        }

        // Explicitly drop the on-run-start span so it's closed before model execution
        drop(on_run_start_span);

        self.hooks
            .will_visit_taskgraph(
                &run_task_args,
                &schedule,
                has_dynamic_closure,
                &on_run_start_sqls,
                &graph,
                &mut ctx,
                &token,
            )
            .await?;
        let abandoned = if run_task_args.no_parallel {
            visit_sequential(&run_task_args.io, &graph, &mut ctx, &token)
                .in_current_span()
                .await?
        } else {
            visit_parallel(&run_task_args.io, &graph, &mut ctx, &token)
                .in_current_span()
                .await?
        };
        // Ctrl+C or `--fail-fast` stopped the run. From the cancel, the whole command gets
        // `TIMEOUT_AFTER_CTRL_C` (3s) before it is dropped, and run_results.json is only written
        // after this returns. So a cancelled run only gathers its node results and releases its
        // resources here: never add warehouse queries, network calls or other slow work to it.
        if token.is_cancelled() {
            let mut stats = summarize_task_runner_stats(&ctx, &schedule);
            abandoned.apply(&mut stats.run.stats);
            let adapter_responses = sccmap::to_vec_cloned(&ctx.inner.main_adapter_responses)
                .into_iter()
                .filter(|(unique_id, _)| !abandoned.contains(unique_id))
                .collect();
            // A slow hook must not cost the run its run_results.json, so stop waiting for it
            // after `CANCELLED_RUN_HOOK_TIMEOUT`.
            let hook =
                self.hooks
                    .did_collect_all_run_task_results(&run_task_args, &mut ctx, &token);
            if tokio::time::timeout(CANCELLED_RUN_HOOK_TIMEOUT, hook)
                .await
                .is_err()
            {
                emit_debug_log_message(format!(
                    "did_collect_all_run_task_results still running {CANCELLED_RUN_HOOK_TIMEOUT:?} after a cancelled run; not waiting for it"
                ));
            }
            return Ok(RunTaskResults {
                stats,
                adapter_responses,
                storeables: Vec::new(),
                showables: Vec::new(),
                jinja_env: self.jinja_env,
                resolved_state: self.resolved_state,
                preview: None,
                node_count: run_node_count(&graph),
            });
        }

        self.hooks
            .did_visit_taskgraph(&run_task_args, &schedule, &graph, &mut ctx, &token)
            .await?;

        let mut stats = summarize_task_runner_stats(&ctx, &schedule);
        let adapter_responses: HashMap<String, AdapterResponse> =
            sccmap::to_vec_cloned(&ctx.inner.main_adapter_responses)
                .into_iter()
                .collect();
        self.run_on_run_end_hooks(&ctx, &mut stats, &adapter_responses)
            .await;

        let showables = self.hooks.collect_showables(&mut ctx);
        let preview = self.hooks.collect_preview(&mut ctx);
        let storeables = self.hooks.collect_storeables(&run_task_args, &mut ctx);

        self.hooks
            .did_collect_all_run_task_results(&run_task_args, &mut ctx, &token)
            .await;

        if let Err(error) = write_collected_render_traces(&ctx) {
            dbt_common::tracing::dbt_emit::emit_warn_log_from_fs_error(*error);
        }

        Ok(RunTaskResults {
            stats,
            adapter_responses,
            storeables,
            showables,
            jinja_env: self.jinja_env,
            resolved_state: self.resolved_state,
            preview,
            node_count: run_node_count(&graph),
        })
    }

    /// Execute all `on-run-end` hooks on their phase span without discarding model stats.
    ///
    /// Hooks are attached to the *command*, not to individual models, so a failing
    /// `on-run-end` hook is recorded as its own `operation.<project>.<name>` node rather
    /// than turning already-built models into phantom compilation errors (dbt-labs/fs#12418).
    async fn run_on_run_end_hooks(
        &self,
        ctx: &TaskRunnerCtx,
        stats: &mut TaskRunnerStats,
        adapter_responses: &HashMap<String, AdapterResponse>,
    ) {
        let arg = &ctx.inner.arg;
        let execute = Execute::from_compute_flag(arg.local_execution_backend);
        if !should_run_post_hooks(
            arg.command,
            execute,
            arg.skip_post_hooks,
            arg.infer_schemas_and_typeless,
        ) {
            return;
        }
        let operations = &self.resolved_state.operations.on_run_end;
        if operations.is_empty() {
            return;
        }

        let batch = OnRunEndBatch::new(&self.resolved_state, ctx, stats, adapter_responses);
        let mut hook_stats = Vec::with_capacity(operations.len());
        let mut hook_failed = false;
        let span = batch.phase_span.clone();
        async {
            for (idx, operation) in operations.iter().enumerate() {
                hook_stats.push(batch.execute_one(idx, operation, &mut hook_failed).await);
            }
        }
        .instrument(span)
        .await;

        // Only append `operation.` nodes when an on-run-end hook failed so all-success
        // artifacts remain unchanged (dbt-labs/fs#12418).
        if hook_stats.iter().any(|s| s.status == NodeStatus::Errored) {
            stats.run.stats.extend(hook_stats);
        }
    }
}

struct OnRunEndBatch<'a> {
    ctx: &'a TaskRunnerCtx,
    schemas: Option<Vec<String>>,
    database_schemas: Option<Vec<(String, String)>>,
    results: Option<Vec<ContextRunResult>>,
    had_earlier_error: bool,
    phase_span: tracing::Span,
}

impl<'a> OnRunEndBatch<'a> {
    fn new(
        resolved_state: &ResolverState,
        ctx: &'a TaskRunnerCtx,
        stats: &TaskRunnerStats,
        adapter_responses: &HashMap<String, AdapterResponse>,
    ) -> Self {
        let results = stats.collect_as_results(&resolved_state.nodes, adapter_responses);
        let successful_relational_nodes = stats.collect_successful_relational_nodes(resolved_state);
        let schemas: Vec<String> = successful_relational_nodes
            .iter()
            .map(|(_, schema)| schema.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let database_schemas: Vec<(String, String)> =
            successful_relational_nodes.into_iter().collect();
        let had_earlier_error = stats
            .run
            .stats
            .iter()
            .any(|stat| stat.status == NodeStatus::Errored);
        let phase_span = create_info_span(PhaseExecuted::start_with_node_count(
            ExecutionPhase::OnRunEnd,
            resolved_state.operations.on_run_end.len() as u64,
        ));
        Self {
            ctx,
            schemas: Some(schemas),
            database_schemas: Some(database_schemas),
            results: Some(results),
            had_earlier_error,
            phase_span,
        }
    }

    async fn execute_one(
        &self,
        idx: usize,
        operation: &Spanned<DbtOperation>,
        hook_failed: &mut bool,
    ) -> Stat {
        let unique_id = operation.__common_attr__.unique_id.clone();
        let start_time = SystemTime::now();
        // dbt-core stops running hooks once one fails and records the remainder as skipped.
        if *hook_failed {
            return Stat::new_main(
                unique_id,
                start_time,
                SystemTime::now(),
                NodeStatus::SkippedUpstreamFailed,
                None,
            );
        }

        let hook_span = create_info_span(HookProcessed::start_on_run(
            operation.__common_attr__.package_name.as_str(),
            operation.__common_attr__.name.as_str(),
            HookType::OnRunEnd,
            (idx + 1) as u32,
            unique_id.as_str(),
        ));
        let result = run_operation_on_run_with_ctx(
            operation,
            self.ctx,
            &self.schemas,
            &self.database_schemas,
            &self.results,
        )
        .instrument(hook_span.clone())
        .await;
        let _ = result.as_ref().record_status(&self.phase_span);

        let (status, hook_outcome, error_message) = self.classify_hook_result(&result);
        record_span_status_with_attrs(
            &hook_span,
            |attrs| {
                if let Some(hook_attrs) = attrs.downcast_mut::<HookProcessed>() {
                    hook_attrs.set_hook_outcome(hook_outcome);
                }
            },
            error_message.as_deref(),
        );
        if let Err(error) = result {
            emit_error_log_from_fs_error(*error);
            *hook_failed = true;
        }
        Stat::new_main(
            unique_id,
            start_time,
            SystemTime::now(),
            status,
            error_message,
        )
    }

    fn classify_hook_result(
        &self,
        result: &FsResult<String>,
    ) -> (NodeStatus, HookOutcome, Option<String>) {
        match result {
            Ok(_) => (NodeStatus::Succeeded, HookOutcome::Success, None),
            Err(error) => {
                let prefix = if self.had_earlier_error {
                    "Secondary error after an earlier node failure: "
                } else {
                    ""
                };
                (
                    NodeStatus::Errored,
                    HookOutcome::Error,
                    Some(format!("{prefix}{}", error.message())),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_run_start_hooks_run_when_there_are_hooks_and_infer_schemas_is_off() {
        assert!(should_run_on_run_start_hooks(FsCommand::Build, false, true));
    }

    #[test]
    fn on_run_start_hooks_skipped_under_infer_schemas() {
        assert!(!should_run_on_run_start_hooks(FsCommand::Build, true, true));
    }

    #[test]
    fn on_run_start_hooks_skipped_when_there_are_none() {
        assert!(!should_run_on_run_start_hooks(
            FsCommand::Build,
            false,
            false
        ));
    }

    #[test]
    fn on_run_start_hooks_skipped_under_check() {
        assert!(!should_run_on_run_start_hooks(
            FsCommand::Check,
            false,
            true
        ));
    }

    #[test]
    fn post_hooks_run_for_remote_execution_without_infer_schemas_or_skip() {
        assert!(should_run_post_hooks(
            FsCommand::Build,
            Execute::Remote,
            false,
            false
        ));
    }

    #[test]
    fn post_hooks_skipped_under_infer_schemas() {
        assert!(!should_run_post_hooks(
            FsCommand::Build,
            Execute::Remote,
            false,
            true
        ));
    }

    #[test]
    fn post_hooks_skipped_when_explicitly_requested() {
        assert!(!should_run_post_hooks(
            FsCommand::Build,
            Execute::Remote,
            true,
            false
        ));
    }

    #[test]
    fn post_hooks_skipped_for_non_remote_execution() {
        assert!(!should_run_post_hooks(
            FsCommand::Build,
            Execute::Sidecar,
            false,
            false
        ));
    }

    #[test]
    fn post_hooks_skipped_under_check() {
        assert!(!should_run_post_hooks(
            FsCommand::Check,
            Execute::Remote,
            false,
            false
        ));
    }
}
