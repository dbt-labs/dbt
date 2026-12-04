//! Orchestrates batch-group execution and run-result recording for microbatch models.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use dbt_common::stats::NodeStatus;
use dbt_common::{ErrorCode, FsResult, fs_err};
use dbt_schemas::schemas::{BatchResults, DbtModel, InternalDbtNodeAttributes};
use dbt_tasks_core::context::TaskRunnerCtx;
use dbt_tasks_core::task::{
    TaskResult, run_blocking_task_operation, run_concurrent_task_operations,
};

use crate::materialize::{
    materialize_latest_version_pointer, should_create_latest_version_pointer,
};
use crate::microbatch::{
    batch_window, finalize_microbatch_results, has_batch_windows, retry_failed_windows,
};
use crate::runnable::cache::cache_materialization_return_value;
use crate::runnable::model::{
    MicrobatchBatchOutcome, MicrobatchExecUnit, create_microbatch_span, execute_microbatch_batch,
    prepare_microbatch_batches,
};

/// Result of running a microbatch model inside `RunTask`.
pub struct MicrobatchModelRun {
    pub result: FsResult<NodeStatus>,
    pub partial_success_message: Option<String>,
    pub logged_batch_failure: bool,
}

/// Execute all batches of a microbatch model and record its `batch_results`.
pub async fn execute_microbatch_model(
    node: Arc<dyn InternalDbtNodeAttributes>,
    ctx: &TaskRunnerCtx,
    task_result: &TaskResult,
    prior_batch_results: Option<&BatchResults>,
) -> MicrobatchModelRun {
    let (retry_windows, carried_successes) = prior_batch_results
        .and_then(|prior| {
            retry_failed_windows(prior).map(|windows| (windows, prior.successful.as_slice()))
        })
        .map(|(w, s)| (Some(w), Some(s)))
        .unwrap_or((None, None));

    let batch_groups = match prepare_microbatch_batches(
        Arc::clone(&node),
        ctx,
        task_result,
        retry_windows,
    )
    .await
    {
        Ok(groups) => groups,
        Err(error) => {
            return MicrobatchModelRun {
                result: Err(error),
                partial_success_message: None,
                logged_batch_failure: false,
            };
        }
    };

    let groups_run = run_microbatch_groups(batch_groups, ctx).await;

    // Cancelled before any batch materialized: leave `batch_results` unset so the
    // visitor can skip (`--fail-fast`) or omit (Ctrl+C) the node cleanly.
    if groups_run.was_canceled_before_any_batch(ctx, node.as_ref()) {
        return MicrobatchModelRun {
            result: Err(groups_run.first_error.unwrap()),
            partial_success_message: None,
            logged_batch_failure: groups_run.logged_batch_failure,
        };
    }

    groups_run
        .finish(node.as_ref(), ctx, carried_successes)
        .await
}

#[derive(Default)]
struct MicrobatchGroupsRun {
    had_batches: bool,
    successful: Vec<(String, String)>,
    failed: Vec<(String, String)>,
    first_error: Option<Box<dbt_common::FsError>>,
    logged_batch_failure: bool,
    stop: Arc<AtomicBool>,
    halt: bool,
}

impl MicrobatchGroupsRun {
    fn was_canceled_before_any_batch(
        &self,
        ctx: &TaskRunnerCtx,
        node: &dyn InternalDbtNodeAttributes,
    ) -> bool {
        if !self.successful.is_empty() {
            return false;
        }
        let Some(error) = self.first_error.as_ref() else {
            return false;
        };
        error.code.is_cancellation() && ctx.is_cancelled(node)
    }

    async fn finish(
        self,
        node: &dyn InternalDbtNodeAttributes,
        ctx: &TaskRunnerCtx,
        carried_successes: Option<&[(String, String)]>,
    ) -> MicrobatchModelRun {
        let unique_id = node.unique_id().to_string();
        let outcome = finalize_microbatch_results(self.successful, self.failed, carried_successes);
        if has_batch_windows(&outcome.batch_results) {
            ctx.inner
                .batch_results_map
                .upsert_sync(unique_id.clone(), outcome.batch_results);
        }

        if let Some(error) = self.first_error {
            // Telemetry and `run_results.json` leave `rows_affected` and
            // `adapter_response` unset when any microbatch batch fails.
            ctx.inner
                .microbatch_execution_metrics
                .remove_sync(&unique_id);
            ctx.inner.main_adapter_responses.remove_sync(&unique_id);
            return MicrobatchModelRun {
                result: Err(error),
                partial_success_message: outcome.partial_success_message,
                logged_batch_failure: self.logged_batch_failure,
            };
        }

        MicrobatchModelRun {
            result: materialize_latest_version_pointer_if_needed(node, ctx, self.had_batches).await,
            partial_success_message: None,
            logged_batch_failure: false,
        }
    }

    async fn step_group(
        &mut self,
        is_first_group: bool,
        group: Vec<MicrobatchExecUnit>,
        ctx: &TaskRunnerCtx,
    ) {
        if self.halt {
            self.failed
                .extend(group.iter().map(|task| batch_window(&task.batch_ctx)));
            return;
        }
        let fail_fast = ctx.inner.arg.fail_fast_flag;
        match run_single_microbatch_group(group, ctx, &self.stop, fail_fast).await {
            Ok(outcomes) => self.record_outcomes(outcomes),
            Err(error) => {
                self.record_error(error);
                self.halt = true;
            }
        }
        self.update_halt(is_first_group, fail_fast);
    }

    fn record_error(&mut self, error: Box<dbt_common::FsError>) {
        if self.first_error.is_none() {
            self.first_error = Some(error);
        }
    }

    fn record_outcomes(&mut self, outcomes: Vec<MicrobatchBatchOutcome>) {
        for outcome in outcomes {
            match outcome {
                MicrobatchBatchOutcome::Succeeded(window) => self.successful.push(window),
                MicrobatchBatchOutcome::Failed { window, error } => {
                    self.failed.push(window);
                    self.logged_batch_failure = true;
                    self.record_error(error);
                }
                MicrobatchBatchOutcome::Canceled(window) => {
                    self.failed.push(window);
                    self.record_error(fs_err!(
                        ErrorCode::OperationCanceled,
                        "Microbatch run canceled"
                    ));
                }
            }
        }
    }

    /// Update `halt` after one group completes.
    ///
    /// The first batch creates the table when non-incremental, so if the first
    /// group fails with zero successes, later batches would merge into nothing.
    fn update_halt(&mut self, is_first_group: bool, fail_fast: bool) {
        if self.stop.load(Ordering::Relaxed) {
            self.halt = true;
            return;
        }
        if self.failed.is_empty() {
            return;
        }
        let missing_initial_table = is_first_group && self.successful.is_empty();
        if fail_fast || missing_initial_table {
            self.halt = true;
        }
    }
}

async fn run_microbatch_groups(
    batch_groups: Vec<Vec<MicrobatchExecUnit>>,
    ctx: &TaskRunnerCtx,
) -> MicrobatchGroupsRun {
    let mut state = MicrobatchGroupsRun {
        had_batches: !batch_groups.is_empty(),
        ..Default::default()
    };
    for (group_index, group) in batch_groups.into_iter().enumerate() {
        state.step_group(group_index == 0, group, ctx).await;
    }
    state
}

async fn run_single_microbatch_group(
    group: Vec<MicrobatchExecUnit>,
    ctx: &TaskRunnerCtx,
    stop: &Arc<AtomicBool>,
    fail_fast: bool,
) -> FsResult<Vec<MicrobatchBatchOutcome>> {
    run_concurrent_task_operations(group.into_iter().map(|task| {
        let ctx = ctx.clone();
        let stop_flag = Arc::clone(stop);
        (create_microbatch_span(&task), move |canceled| {
            let outcome =
                execute_microbatch_batch(task, &ctx, canceled || stop_flag.load(Ordering::Relaxed));
            if should_stop_remaining_batches(&outcome, fail_fast) {
                stop_flag.store(true, Ordering::Relaxed);
            }
            outcome
        })
    }))
    .await
}

fn should_stop_remaining_batches(
    outcome: &FsResult<MicrobatchBatchOutcome>,
    fail_fast: bool,
) -> bool {
    match outcome {
        Ok(MicrobatchBatchOutcome::Canceled(_)) => true,
        Ok(MicrobatchBatchOutcome::Failed { .. }) => fail_fast,
        _ => false,
    }
}

/// Create the latest version pointer view once all microbatch batches succeed.
///
/// Skipped when no batches executed (empty event window), matching dbt-core's
/// `if not relations` guard, because the target relation may not exist yet.
async fn materialize_latest_version_pointer_if_needed(
    node: &dyn InternalDbtNodeAttributes,
    ctx: &TaskRunnerCtx,
    had_batches: bool,
) -> FsResult<NodeStatus> {
    let Some(model) = node.as_any().downcast_ref::<DbtModel>() else {
        return Ok(NodeStatus::Succeeded);
    };
    if !had_batches || !should_create_latest_version_pointer(model, ctx.runtime_config()) {
        return Ok(NodeStatus::Succeeded);
    }
    let base_context = ctx.run_base_context(model)?;
    let adapter = ctx.adapter_for(model)?;
    let model_clone = model.clone();
    let ctx_clone = ctx.clone();
    run_blocking_task_operation(move || {
        let relations_map = materialize_latest_version_pointer(
            &model_clone,
            model_clone.node_adapter(),
            ctx_clone.runtime_config(),
            &ctx_clone.inner.materialization_resolver,
            ctx_clone.env.clone(),
            &base_context,
            &ctx_clone.inner.arg.io,
        )?;
        let _ = cache_materialization_return_value(&adapter, ctx_clone.env, &relations_map);
        Ok::<(), Box<dbt_common::FsError>>(())
    })
    .await??;
    Ok(NodeStatus::Succeeded)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win() -> (String, String) {
        (
            "2024-01-01T00:00:00Z".to_string(),
            "2024-01-02T00:00:00Z".to_string(),
        )
    }

    #[test]
    fn microbatch_group_halt_conditions() {
        // First group failing with no successes halts so later groups don't merge into nothing.
        let mut first_failed = MicrobatchGroupsRun {
            failed: vec![win()],
            ..Default::default()
        };
        first_failed.update_halt(true, false);
        assert!(first_failed.halt);

        // Middle group failing without `--fail-fast` lets later batches run.
        let mut middle_failed = MicrobatchGroupsRun {
            successful: vec![win()],
            failed: vec![win()],
            ..Default::default()
        };
        middle_failed.update_halt(false, false);
        assert!(!middle_failed.halt);

        // `--fail-fast` or explicit stop halts immediately after any failure.
        middle_failed.update_halt(false, true);
        assert!(middle_failed.halt);

        let stopped = MicrobatchGroupsRun {
            successful: vec![win()],
            ..Default::default()
        };
        stopped.stop.store(true, Ordering::Relaxed);
        let mut stopped = stopped;
        stopped.update_halt(false, false);
        assert!(stopped.halt);
    }
}
