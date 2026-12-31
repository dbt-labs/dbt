//! Refreshing the dbt State service's stored `last_modified` after on-run-end
//! hooks wrote to the target of a node executed, cloned or reused this run.
//!
//! Without it, the next run sees an on-run-end write as an external
//! modification of the target and rebuilds the node.
//!
//! Executions are tracked as the service confirms or reuses them. Around the
//! on-run-end hooks a baseline epoch is taken for every tracked target, each
//! successful hook's rendered SQL is matched against the tracked targets, and
//! after the last hook the written targets are re-read and changed epochs are
//! sent to the service. On heuristic-clock engines the baseline is the
//! heuristic "now" (no warehouse read) and the post value is a real read.
//! Everything here is best-effort: failures never change hook status.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::context::TaskRunnerCtx;
use crate::run_cache::run_cache_post_hooks::{
    NoOpPostHookPolicy, parts_match, resolve_no_op_post_hook_policy,
    send_execution_metadata_update, table_changed, target_parts,
};
use crate::run_cache::run_cache_service::{
    has_metadata_address, refresh_final_last_modified_epochs, relation_for_node, run_cache_dialect,
};
use dbt_common::ErrorCode;
use dbt_common::sccmap;
use dbt_common::tracing::dbt_emit::{emit_debug_log_message, emit_warn_log_message};
use dbt_schemas::schemas::InternalDbtNodeAttributes;
use dbt_schemas::schemas::relations::base::BaseRelation;
use dbt_state::proto::query_cache::{
    ExtractTableReferencesRequest, ExtractTableReferencesResponse, RecordExecutionsResponse,
};

#[derive(Clone)]
pub struct OnRunEndTrackedExecution {
    pub execution_id: String,
    relation_name: String,
    relation: Arc<dyn BaseRelation>,
    target_parts: Vec<String>,
    policy: NoOpPostHookPolicy,
}

/// Remembers an execution whose target on-run-end hooks may modify.
fn track_execution(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    execution_id: &str,
    policy: NoOpPostHookPolicy,
) {
    if !ctx.inner.run_cache_ctx.run_cache_service_requested || execution_id.is_empty() {
        return;
    }
    let unique_id = node.unique_id();
    // The service requires a NULL epoch for data tests.
    if unique_id.starts_with("test.") {
        return;
    }
    let Ok((relation_name, relation)) = relation_for_node(node) else {
        return;
    };
    if !has_metadata_address(ctx.default_adapter_type(), relation.as_ref()) {
        return;
    }
    let target_parts = target_parts(relation.as_ref());
    if target_parts.is_empty() {
        return;
    }
    ctx.inner.run_cache_ctx.on_run_end_executions.upsert_sync(
        unique_id.to_string(),
        OnRunEndTrackedExecution {
            execution_id: execution_id.to_string(),
            relation_name,
            relation,
            target_parts,
            policy,
        },
    );
}

/// Called for executions and clones confirmed by the service: always refreshed.
pub(crate) fn track_confirmed_execution(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    execution_id: &str,
) {
    track_execution(ctx, node, execution_id, NoOpPostHookPolicy::default());
}

/// Called for executions recorded directly (write-only, full-refresh or
/// speculative): refreshed like confirmed ones. A service that predates
/// `execution_ids` returns none, so nothing is tracked.
pub(crate) fn track_recorded_execution(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    response: &RecordExecutionsResponse,
) {
    if let Some(execution_id) = response.execution_ids.first() {
        track_confirmed_execution(ctx, node, execution_id);
    }
}

/// Called for nodes reused (skipped) by the service.
pub fn track_skipped_execution(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    execution_id: &str,
) {
    let policy = resolve_no_op_post_hook_policy(
        node,
        ctx.inner.run_cache_ctx.run_cache_service_config.as_ref(),
        ctx.inner.arg.full_refresh,
        &ctx.inner.materialization_resolver,
    );
    track_execution(ctx, node, execution_id, policy);
}

/// Unique ids of the targets one rendered hook may have written. Any unparsed
/// result marks every target; a reference marks a target only when it matches
/// exactly one tracked target (`parts_match`).
fn written_targets(
    targets: &[(String, Vec<String>)],
    response: &ExtractTableReferencesResponse,
) -> BTreeSet<String> {
    if response.results.iter().any(|result| !result.parsed) {
        return targets.iter().map(|(id, _)| id.clone()).collect();
    }
    let mut written = BTreeSet::new();
    for reference in response.results.iter().flat_map(|r| &r.references) {
        let mut matching = targets.iter().filter(|(_, parts)| {
            let reference: &[String] = &reference.parts;
            parts_match(reference, parts)
        });
        if let (Some((id, _)), None) = (matching.next(), matching.next()) {
            written.insert(id.clone());
        }
    }
    written
}

#[derive(Debug, PartialEq, Eq)]
enum OnRunEndUpdate {
    Send(i64),
    Skip,
    SkipAndWarn,
}

fn on_run_end_update(
    heuristic_baseline: bool,
    before: Option<i64>,
    after: Option<i64>,
    policy: NoOpPostHookPolicy,
) -> OnRunEndUpdate {
    let (Some(before), Some(after)) = (before, after) else {
        return OnRunEndUpdate::Skip;
    };
    if !table_changed(heuristic_baseline, before, after) {
        return OnRunEndUpdate::Skip;
    }
    match (policy.skip_update, policy.warn_on_skip) {
        (true, true) => OnRunEndUpdate::SkipAndWarn,
        (true, false) => OnRunEndUpdate::Skip,
        (false, _) => OnRunEndUpdate::Send(after),
    }
}

/// Run-time state of the refresh around one on-run-end phase.
pub struct OnRunEndMetadataRefresh {
    targets: Vec<(String, OnRunEndTrackedExecution)>,
    baseline: BTreeMap<String, Option<i64>>,
    written: BTreeSet<String>,
    heuristic_baseline: bool,
}

fn relations_of<'a>(
    targets: impl Iterator<Item = &'a (String, OnRunEndTrackedExecution)>,
) -> BTreeMap<String, Arc<dyn BaseRelation>> {
    targets
        .map(|(_, t)| (t.relation_name.clone(), Arc::clone(&t.relation)))
        .collect()
}

impl OnRunEndMetadataRefresh {
    /// Takes the baseline epoch of every tracked target before the first
    /// on-run-end hook. `None` when there is nothing to do.
    pub async fn before_on_run_end_statement(ctx: &TaskRunnerCtx) -> Option<Self> {
        let run_cache_ctx = &ctx.inner.run_cache_ctx;
        if !run_cache_ctx.run_cache_service_requested
            || dbt_adapter::time_machine::is_replaying()
            || run_cache_ctx.run_cache_service_client.is_none()
        {
            return None;
        }
        let targets = sccmap::to_vec_cloned(&run_cache_ctx.on_run_end_executions);
        if targets.is_empty() {
            return None;
        }
        let (baseline, heuristic_baseline) = if let Some(clock) =
            run_cache_ctx.heuristic_clock.get()
        {
            let now = clock.now_ms();
            (
                targets
                    .iter()
                    .map(|(id, _)| (id.clone(), Some(now)))
                    .collect(),
                true,
            )
        } else {
            let epochs = match refresh_final_last_modified_epochs(
                ctx,
                &relations_of(targets.iter()),
            )
            .await
            {
                Ok(epochs) => epochs,
                Err(err) => {
                    emit_debug_log_message(format!(
                        "dbt State service: could not read last-modified before on-run-end hooks: {err}; skipping metadata refresh"
                    ));
                    return None;
                }
            };
            let baseline = targets
                .iter()
                .map(|(id, t)| (id.clone(), epochs.get(&t.relation_name).copied().flatten()))
                .collect();
            (baseline, false)
        };
        Some(Self {
            targets,
            baseline,
            written: BTreeSet::new(),
            heuristic_baseline,
        })
    }

    /// Marks the targets one successful hook may have written.
    pub async fn after_on_run_end_statement(&mut self, ctx: &TaskRunnerCtx, rendered_sql: &str) {
        if self.written.len() == self.targets.len() {
            return;
        }
        let all = || self.targets.iter().map(|(id, _)| id.clone());
        if rendered_sql.trim().is_empty() {
            self.written = all().collect();
            return;
        }
        let parts: Vec<(String, Vec<String>)> = self
            .targets
            .iter()
            .map(|(id, t)| (id.clone(), t.target_parts.clone()))
            .collect();
        let Some(client) = ctx.inner.run_cache_ctx.run_cache_service_client.as_ref() else {
            self.written = all().collect();
            return;
        };
        let request = ExtractTableReferencesRequest {
            dialect: run_cache_dialect(ctx),
            sqls: vec![rendered_sql.to_string()],
            default_catalog: String::new(),
            default_schema: None,
        };
        match client.extract_table_references(request).await {
            Ok(response) => self.written.extend(written_targets(&parts, &response)),
            Err(err) => {
                emit_debug_log_message(format!(
                    "dbt State service: could not extract table references from on-run-end hooks: {err}; assuming the targets are referenced"
                ));
                self.written = all().collect();
            }
        }
    }

    /// Re-reads the written targets and sends the changed epochs.
    pub async fn update_metadata_after_on_run_end(self, ctx: &TaskRunnerCtx) {
        let written: Vec<&(String, OnRunEndTrackedExecution)> = self
            .targets
            .iter()
            .filter(|(id, _)| {
                self.written.contains(id) && matches!(self.baseline.get(id), Some(Some(_)))
            })
            .collect();
        if written.is_empty() {
            return;
        }
        let epochs = match refresh_final_last_modified_epochs(
            ctx,
            &relations_of(written.iter().copied()),
        )
        .await
        {
            Ok(epochs) => epochs,
            Err(err) => {
                emit_warn_log_message(
                    ErrorCode::StateServiceWarn,
                    format!(
                        "dbt State service: could not read on-run-end last-modified: {err}; command remains successful"
                    ),
                );
                return;
            }
        };
        for (unique_id, tracked) in written {
            let before = self.baseline.get(unique_id).copied().flatten();
            let after = epochs.get(&tracked.relation_name).copied().flatten();
            match on_run_end_update(self.heuristic_baseline, before, after, tracked.policy) {
                OnRunEndUpdate::Send(epoch) => {
                    send_execution_metadata_update(
                        ctx,
                        unique_id,
                        &tracked.execution_id,
                        epoch,
                        "on-run-end",
                    )
                    .await;
                }
                OnRunEndUpdate::SkipAndWarn => emit_warn_log_message(
                    ErrorCode::StateOnRunEndSkippedMetadataUpdate,
                    format!(
                        "on-run-end hooks modified '{unique_id}' after a NO-OP. The stored last_modified timestamp was not updated so that it does not extend the lag_tolerance window; as a result, this model will be rebuilt on the next run."
                    ),
                ),
                OnRunEndUpdate::Skip => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbt_schemas::schemas::common::{DbtMaterialization, FreshnessPeriod, ModelFreshnessRules};
    use dbt_schemas::schemas::properties::ModelState;
    use dbt_schemas::schemas::{DbtModel, DbtTest};
    use dbt_state::proto::query_cache::{
        ConfirmExecutionRequest, ConfirmExecutionResponse, SqlTableReferences,
        SubmitEnrichedSqlRequest, SubmitSqlResponse, SubmitValuesRequest, TableReference,
        UpdateExecutionMetadataRequest, UpdateExecutionMetadataResponse,
    };
    use dbt_state::service_client::{
        ClientVersionStatus, RunCacheServiceClient, RunCacheServiceError,
    };
    use std::sync::Mutex;
    use std::time::Instant;

    use crate::run_cache::run_cache_service::HeuristicClock;
    use crate::run_cache::run_cache_service::tests::{fqn_of, make_model, test_task_runner_ctx};

    #[derive(Default)]
    struct OnRunEndTestClient {
        references: Option<ExtractTableReferencesResponse>,
        extract_calls: Mutex<Vec<ExtractTableReferencesRequest>>,
        updates: Mutex<Vec<UpdateExecutionMetadataRequest>>,
    }

    impl OnRunEndTestClient {
        fn with_references(references: Option<ExtractTableReferencesResponse>) -> Arc<Self> {
            Arc::new(Self {
                references,
                ..Default::default()
            })
        }
    }

    #[async_trait::async_trait]
    impl RunCacheServiceClient for OnRunEndTestClient {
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

        async fn update_execution_metadata(
            &self,
            request: UpdateExecutionMetadataRequest,
        ) -> Result<UpdateExecutionMetadataResponse, RunCacheServiceError> {
            self.updates.lock().unwrap().push(request);
            Err(RunCacheServiceError::Disabled)
        }

        async fn extract_table_references(
            &self,
            request: ExtractTableReferencesRequest,
        ) -> Result<ExtractTableReferencesResponse, RunCacheServiceError> {
            self.extract_calls.lock().unwrap().push(request);
            self.references
                .clone()
                .ok_or(RunCacheServiceError::Disabled)
        }
    }

    fn responses(results: &[(bool, &[&[&str]])]) -> ExtractTableReferencesResponse {
        ExtractTableReferencesResponse {
            results: results
                .iter()
                .map(|(parsed, refs)| SqlTableReferences {
                    parsed: *parsed,
                    unresolved_references: Vec::new(),
                    references: refs
                        .iter()
                        .map(|parts| TableReference {
                            parts: parts.iter().map(|p| p.to_string()).collect(),
                            fqn: String::new(),
                        })
                        .collect(),
                })
                .collect(),
        }
    }

    fn parts(p: &[&str]) -> Vec<String> {
        p.iter().map(|s| s.to_string()).collect()
    }

    fn targets(entries: &[(&str, &[&str])]) -> Vec<(String, Vec<String>)> {
        entries
            .iter()
            .map(|(id, p)| (id.to_string(), parts(p)))
            .collect()
    }

    fn ids(set: &[&str]) -> BTreeSet<String> {
        set.iter().map(|s| s.to_string()).collect()
    }

    fn orders_model() -> Arc<DbtModel> {
        make_model(
            "model.test.orders",
            "db",
            "schema",
            "orders",
            DbtMaterialization::Table,
        )
    }

    fn customers_model() -> Arc<DbtModel> {
        make_model(
            "model.test.customers",
            "db",
            "schema",
            "customers",
            DbtMaterialization::Table,
        )
    }

    fn set_heuristic_clock(ctx: &TaskRunnerCtx, start_ts_ms: i64) {
        let _ = ctx.inner.run_cache_ctx.heuristic_clock.set(HeuristicClock {
            start_instant: Instant::now(),
            start_ts_ms,
        });
    }

    #[test]
    fn written_targets_marks_the_single_matching_target() {
        let t = targets(&[
            ("model.a", &["db", "schema", "orders"]),
            ("model.b", &["db", "schema", "customers"]),
        ]);
        let r = responses(&[(true, &[&["SCHEMA", "ORDERS"]])]);
        assert_eq!(written_targets(&t, &r), ids(&["model.a"]));
    }

    #[test]
    fn written_targets_ignores_ambiguous_references() {
        let t = targets(&[
            ("model.a", &["db", "s1", "orders"]),
            ("model.b", &["db", "s2", "orders"]),
        ]);
        assert!(written_targets(&t, &responses(&[(true, &[&["orders"]])])).is_empty());
        let r = responses(&[(true, &[&["orders"], &["s1", "orders"]])]);
        assert_eq!(written_targets(&t, &r), ids(&["model.a"]));
    }

    #[test]
    fn written_targets_ignores_untracked_tables() {
        let t = targets(&[
            ("model.a", &["db", "schema", "orders"]),
            ("model.b", &["db", "schema", "customers"]),
        ]);
        assert!(written_targets(&t, &responses(&[(true, &[&["audit", "log"]])])).is_empty());
        assert!(written_targets(&t, &responses(&[(true, &[])])).is_empty());
    }

    #[test]
    fn written_targets_marks_all_targets_when_any_sql_is_unparsed() {
        let t = targets(&[
            ("model.a", &["db", "schema", "orders"]),
            ("model.b", &["db", "schema", "customers"]),
        ]);
        let r = responses(&[(true, &[&["audit", "log"]]), (false, &[])]);
        assert_eq!(written_targets(&t, &r), ids(&["model.a", "model.b"]));
    }

    #[test]
    fn on_run_end_update_sends_a_changed_epoch() {
        let p = NoOpPostHookPolicy::default();
        assert_eq!(
            on_run_end_update(false, Some(10), Some(5), p),
            OnRunEndUpdate::Send(5)
        );
        assert_eq!(
            on_run_end_update(false, Some(10), Some(11), p),
            OnRunEndUpdate::Send(11)
        );
        assert_eq!(
            on_run_end_update(true, Some(10), Some(11), p),
            OnRunEndUpdate::Send(11)
        );
    }

    #[test]
    fn on_run_end_update_skips_unchanged_or_unknown_epochs() {
        let p = NoOpPostHookPolicy::default();
        for (heuristic, before, after) in [
            (false, Some(10), Some(10)),
            (true, Some(10), Some(9)),
            (false, None, Some(10)),
            (false, Some(10), None),
        ] {
            assert_eq!(
                on_run_end_update(heuristic, before, after, p),
                OnRunEndUpdate::Skip
            );
        }
    }

    #[test]
    fn on_run_end_update_respects_the_no_op_policy() {
        assert_eq!(
            on_run_end_update(
                false,
                Some(10),
                Some(11),
                NoOpPostHookPolicy {
                    skip_update: true,
                    warn_on_skip: true
                }
            ),
            OnRunEndUpdate::SkipAndWarn
        );
        assert_eq!(
            on_run_end_update(
                false,
                Some(10),
                Some(11),
                NoOpPostHookPolicy {
                    skip_update: true,
                    warn_on_skip: false
                }
            ),
            OnRunEndUpdate::Skip
        );
    }

    #[test]
    fn track_confirmed_execution_records_the_target_with_default_policy() {
        let ctx = test_task_runner_ctx(None);
        track_confirmed_execution(&ctx, orders_model().as_ref(), "exec-1");

        let map = &ctx.inner.run_cache_ctx.on_run_end_executions;
        let tracked = map.read_sync("model.test.orders", |_, v| v.clone());
        let tracked = tracked.expect("orders should be tracked");
        assert_eq!(tracked.execution_id, "exec-1");
        assert_eq!(tracked.relation_name, fqn_of("db", "schema", "orders"));
        let lowered: Vec<String> = tracked
            .target_parts
            .iter()
            .map(|p| p.to_lowercase())
            .collect();
        assert_eq!(lowered, parts(&["db", "schema", "orders"]));
        assert_eq!(tracked.policy, NoOpPostHookPolicy::default());
    }

    #[test]
    fn track_recorded_execution_tracks_the_returned_id() {
        let ctx = test_task_runner_ctx(None);
        let response = RecordExecutionsResponse {
            records_stored: 1,
            execution_ids: vec!["rec-1".to_string()],
        };
        track_recorded_execution(&ctx, orders_model().as_ref(), &response);
        let map = &ctx.inner.run_cache_ctx.on_run_end_executions;
        let tracked = map.read_sync("model.test.orders", |_, v| v.execution_id.clone());
        assert_eq!(tracked.as_deref(), Some("rec-1"));
    }

    #[test]
    fn track_recorded_execution_ignores_a_response_without_ids() {
        let ctx = test_task_runner_ctx(None);
        let response = RecordExecutionsResponse {
            records_stored: 1,
            execution_ids: vec![],
        };
        track_recorded_execution(&ctx, orders_model().as_ref(), &response);
        assert!(ctx.inner.run_cache_ctx.on_run_end_executions.is_empty());
    }

    #[test]
    fn track_skipped_execution_resolves_the_no_op_policy() {
        let ctx = test_task_runner_ctx(None);
        let mut model = DbtModel::default();
        model.__common_attr__.unique_id = "model.test.orders".to_string();
        model.__base_attr__.database = "db".to_string();
        model.__base_attr__.schema = "schema".to_string();
        model.__base_attr__.alias = "orders".to_string();
        model.__base_attr__.materialized = DbtMaterialization::Table;
        model.__model_attr__.state = Some(ModelState {
            lag_tolerance: Some(ModelFreshnessRules {
                count: Some(1),
                period: Some(FreshnessPeriod::hour),
                updates_on: None,
            }),
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: Some(false),
            compare_selected_columns: None,
            enabled: None,
        });

        track_skipped_execution(&ctx, &model, "exec-2");

        let tracked = ctx
            .inner
            .run_cache_ctx
            .on_run_end_executions
            .read_sync("model.test.orders", |_, v| v.clone())
            .expect("orders should be tracked");
        assert_eq!(
            tracked.policy,
            NoOpPostHookPolicy {
                skip_update: true,
                warn_on_skip: true
            }
        );
    }

    #[test]
    fn tracking_skips_data_tests_and_empty_execution_ids() {
        let ctx = test_task_runner_ctx(None);
        track_confirmed_execution(&ctx, orders_model().as_ref(), "");

        let mut test = DbtTest::default();
        test.__common_attr__.unique_id = "test.test.not_null".to_string();
        test.__base_attr__.database = "db".to_string();
        test.__base_attr__.schema = "schema".to_string();
        test.__base_attr__.alias = "not_null".to_string();
        track_confirmed_execution(&ctx, &test, "exec-3");

        assert!(ctx.inner.run_cache_ctx.on_run_end_executions.is_empty());
    }

    #[dbt_runtime::test]
    async fn begin_returns_none_without_tracked_executions_or_client() {
        let fake = OnRunEndTestClient::with_references(None);
        let ctx = test_task_runner_ctx(Some(fake));
        assert!(
            OnRunEndMetadataRefresh::before_on_run_end_statement(&ctx)
                .await
                .is_none()
        );

        let ctx = test_task_runner_ctx(None);
        track_confirmed_execution(&ctx, orders_model().as_ref(), "exec-1");
        assert!(
            OnRunEndMetadataRefresh::before_on_run_end_statement(&ctx)
                .await
                .is_none()
        );
    }

    #[dbt_runtime::test]
    async fn begin_uses_the_heuristic_clock_without_touching_the_cache() {
        let fake = OnRunEndTestClient::with_references(None);
        let ctx = test_task_runner_ctx(Some(fake));
        let start_ts_ms = 1_700_000_000_000;
        set_heuristic_clock(&ctx, start_ts_ms);
        track_confirmed_execution(&ctx, orders_model().as_ref(), "exec-1");
        let fqn = fqn_of("db", "schema", "orders");
        let cache = &ctx.inner.run_cache_ctx.run_cache_metadata;
        cache.insert_last_modified_epoch(&fqn, Some(7));

        let refresh = OnRunEndMetadataRefresh::before_on_run_end_statement(&ctx)
            .await
            .expect("refresh should begin");

        let baseline = refresh.baseline["model.test.orders"];
        assert!(baseline.is_some_and(|b| b >= start_ts_ms));
        assert!(refresh.heuristic_baseline);
        assert_eq!(cache.last_modified_epoch(&fqn), Some(Some(7)));
    }

    async fn heuristic_refresh(
        fake: Arc<OnRunEndTestClient>,
    ) -> (TaskRunnerCtx, OnRunEndMetadataRefresh) {
        let ctx = test_task_runner_ctx(Some(fake));
        set_heuristic_clock(&ctx, 1_700_000_000_000);
        track_confirmed_execution(&ctx, orders_model().as_ref(), "exec-1");
        track_confirmed_execution(&ctx, customers_model().as_ref(), "exec-2");
        let refresh = OnRunEndMetadataRefresh::before_on_run_end_statement(&ctx)
            .await
            .expect("refresh should begin");
        (ctx, refresh)
    }

    #[dbt_runtime::test]
    async fn record_succeeded_hook_marks_targets_from_table_references() {
        let fake = OnRunEndTestClient::with_references(Some(responses(&[(
            true,
            &[&["db", "schema", "orders"]],
        )])));
        let (ctx, mut refresh) = heuristic_refresh(fake.clone()).await;
        let sql = "insert into db.schema.orders select 1";

        refresh.after_on_run_end_statement(&ctx, sql).await;

        assert_eq!(refresh.written, ids(&["model.test.orders"]));
        let calls = fake.extract_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].sqls, vec![sql.to_string()]);
    }

    #[dbt_runtime::test]
    async fn record_succeeded_hook_marks_all_targets_on_blank_sql_or_rpc_failure() {
        let all = ids(&["model.test.customers", "model.test.orders"]);

        let fake = OnRunEndTestClient::with_references(Some(responses(&[(true, &[])])));
        let (ctx, mut refresh) = heuristic_refresh(fake.clone()).await;
        refresh.after_on_run_end_statement(&ctx, "  \n").await;
        assert_eq!(refresh.written, all);
        assert!(fake.extract_calls.lock().unwrap().is_empty());

        let fake = OnRunEndTestClient::with_references(None);
        let (ctx, mut refresh) = heuristic_refresh(fake).await;
        refresh
            .after_on_run_end_statement(&ctx, "insert into x select 1")
            .await;
        assert_eq!(refresh.written, all);
    }

    #[dbt_runtime::test]
    async fn finish_sends_nothing_when_no_target_was_written() {
        let fake = OnRunEndTestClient::with_references(None);
        let ctx = test_task_runner_ctx(Some(fake.clone()));
        set_heuristic_clock(&ctx, 1_700_000_000_000);
        track_confirmed_execution(&ctx, orders_model().as_ref(), "exec-1");
        let refresh = OnRunEndMetadataRefresh::before_on_run_end_statement(&ctx)
            .await
            .expect("refresh should begin");

        refresh.update_metadata_after_on_run_end(&ctx).await;

        assert!(fake.updates.lock().unwrap().is_empty());
    }
}
