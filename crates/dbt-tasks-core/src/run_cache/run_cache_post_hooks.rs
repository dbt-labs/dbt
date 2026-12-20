//! Refreshing the dbt State service's stored `last_modified` after a NO-OP
//! node's post-hooks ran.
//!
//! A post-hook of a reused (skipped) node may write to the node's target
//! (`grant`, `insert into {{ this }}`, `alter`, ...). The service keeps the
//! epoch recorded at the original execution, so on the next run the target
//! looks newer than recorded and is rebuilt as an external modification.
//!
//! On heuristic-clock engines the baseline is the heuristic "now" (read
//! without touching the metadata cache) and the post value is always the real
//! warehouse epoch, so a read-only hook is not mistaken for a change.
//! Everything here is best-effort: failures warn and the node stays reused.

use crate::context::TaskRunnerCtx;
use crate::run_cache::run_cache_request::{
    model_execution_type_input, snapshot_execution_type_input,
};
use crate::run_cache::run_cache_service::{
    effective_full_refresh, freshness_tolerance_seconds_for_node,
    refresh_final_last_modified_epoch_for_node, relation_for_node,
    resolve_ignore_external_modifications, run_cache_dialect,
};
use dbt_common::ErrorCode;
use dbt_common::tracing::dbt_emit::{
    emit_debug_log_message, emit_trace_log_message, emit_warn_log_message,
};
use dbt_schemas::materialization_resolver::MaterializationResolver;
use dbt_schemas::schemas::relations::base::BaseRelation;
use dbt_schemas::schemas::{DbtModel, DbtSnapshot, InternalDbtNodeAttributes};
use dbt_state::proto::query_cache::{
    ExtractTableReferencesRequest, ExtractTableReferencesResponse, ModelExecutionType,
    UpdateExecutionMetadataRequest,
};
use dbt_state::request_builder::execution_type_from_input;
use dbt_state::service_client::RunCacheServiceError;
use dbt_state::service_config::RunCacheServiceConfig;

/// Target epoch baseline before the node's hooks run. On heuristic-clock
/// engines this is the heuristic "now", read without touching the metadata
/// cache; otherwise it is a real warehouse read. `None` when it could not be
/// read.
pub async fn last_modified_epoch_before_hooks(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
) -> Option<i64> {
    if let Some(clock) = ctx.inner.run_cache_ctx.heuristic_clock.get() {
        return Some(clock.now_ms());
    }
    match refresh_final_last_modified_epoch_for_node(ctx, node).await {
        Ok(epoch) => epoch,
        Err(err) => {
            let unique_id = node.unique_id();
            emit_debug_log_message(format!(
                "dbt State service: could not read last-modified before post-hooks for {unique_id}: {err}; skipping metadata refresh"
            ));
            None
        }
    }
}

/// Whether the post-hook epoch differs from the baseline. A heuristic baseline
/// is "now", so only a later real epoch counts; real epochs can also decrease
/// (e.g. after deleting the newest row).
pub(crate) fn table_changed(heuristic_baseline: bool, before: i64, after: i64) -> bool {
    if heuristic_baseline {
        after > before
    } else {
        after != before
    }
}

/// Python's `_parts_match`: the reference's parts are a suffix of the
/// target's parts, compared case-insensitively.
pub(crate) fn parts_match(reference: &[String], target: &[String]) -> bool {
    !reference.is_empty()
        && reference.len() <= target.len()
        && reference
            .iter()
            .zip(&target[target.len() - reference.len()..])
            .all(|(r, t)| r.eq_ignore_ascii_case(t))
}

/// The relation's `[database, schema, identifier]`, without the missing parts.
pub(crate) fn target_parts(relation: &dyn BaseRelation) -> Vec<String> {
    [
        relation.database(),
        relation.schema(),
        relation.identifier(),
    ]
    .into_iter()
    .flatten()
    .map(str::to_string)
    .collect()
}

/// Decides from an `ExtractTableReferences` response whether any hook may
/// touch the target. Any unparsed SQL counts as a reference.
pub(crate) fn response_references_target(
    target_parts: &[String],
    response: &ExtractTableReferencesResponse,
) -> bool {
    response.results.iter().any(|result| !result.parsed)
        || response
            .results
            .iter()
            .flat_map(|result| &result.references)
            .any(|reference| parts_match(&reference.parts, target_parts))
}

/// Whether any rendered post-hook may touch the node's target. Blank SQL,
/// an RPC failure, unparsable SQL and an unresolvable target all count as a
/// reference: we cannot prove otherwise. Mirrors Python's
/// `hooks_reference_target_table`.
pub(crate) async fn any_hook_references_target(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    rendered_sqls: &[String],
) -> bool {
    if rendered_sqls.is_empty() {
        return false;
    }
    if rendered_sqls.iter().any(|sql| sql.trim().is_empty()) {
        return true;
    }
    let Ok((_, relation)) = relation_for_node(node) else {
        return true;
    };
    let target_parts = target_parts(relation.as_ref());
    if target_parts.is_empty() {
        return true;
    }
    let Some(client) = ctx.inner.run_cache_ctx.run_cache_service_client.as_ref() else {
        return true;
    };
    let request = ExtractTableReferencesRequest {
        dialect: run_cache_dialect(ctx),
        sqls: rendered_sqls.to_vec(),
        default_catalog: String::new(),
        default_schema: None,
    };
    match client.extract_table_references(request).await {
        Ok(response) => {
            if response.results.iter().any(|result| !result.parsed) {
                emit_debug_log_message(format!(
                    "Some hook SQL could not be parsed for {}; assuming it may write.",
                    node.unique_id()
                ));
            }
            response_references_target(&target_parts, &response)
        }
        Err(err) => {
            emit_debug_log_message(format!(
                "dbt State service: could not extract table references from post-hooks: {err}; assuming the target is referenced"
            ));
            true
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct NoOpPostHookPolicy {
    /// Do not send the refreshed epoch: the node has a lag tolerance, so the
    /// service must keep treating the original execution as the reference.
    pub skip_update: bool,
    /// Warn that the skipped update will cause a rebuild on the next run.
    pub warn_on_skip: bool,
}

pub(crate) fn resolve_no_op_post_hook_policy(
    node: &dyn InternalDbtNodeAttributes,
    config: Option<&RunCacheServiceConfig>,
    cli_full_refresh: bool,
    materialization_resolver: &MaterializationResolver,
) -> NoOpPostHookPolicy {
    let any = node.as_any();
    let execution_type = if let Some(model) = any.downcast_ref::<DbtModel>() {
        let full_refresh =
            effective_full_refresh(cli_full_refresh, model.deprecated_config.full_refresh);
        execution_type_from_input(&model_execution_type_input(
            model,
            full_refresh,
            materialization_resolver,
        ))
    } else if let Some(snapshot) = any.downcast_ref::<DbtSnapshot>() {
        let full_refresh =
            effective_full_refresh(cli_full_refresh, snapshot.deprecated_config.full_refresh);
        execution_type_from_input(&snapshot_execution_type_input(snapshot, full_refresh))
    } else {
        // Seeds and everything else never defer post-hook updates.
        return NoOpPostHookPolicy::default();
    };

    let tolerance_default = config.map_or(0, |c| c.freshness_tolerance_seconds);
    let ignore_default = config.is_some_and(|c| c.ignore_external_modifications);
    // Views effective tolerance is 0, so their epoch is always refreshed
    let is_view = matches!(execution_type, Ok(ModelExecutionType::View));
    let skip_update = !is_view && freshness_tolerance_seconds_for_node(node, tolerance_default) > 0;
    let warn_on_skip = skip_update
        && !resolve_ignore_external_modifications(node, ignore_default)
        && matches!(execution_type, Ok(ModelExecutionType::Full));
    NoOpPostHookPolicy {
        skip_update,
        warn_on_skip,
    }
}

/// Sends the target's post-hook epoch to the service when the post-hooks
/// changed it. Best-effort; never fails the node.
pub async fn update_execution_metadata_after_skip_post_hooks(
    ctx: &TaskRunnerCtx,
    node: &dyn InternalDbtNodeAttributes,
    execution_id: &str,
    baseline_last_modified: i64,
    rendered_post_hook_sqls: &[String],
) {
    if dbt_adapter::time_machine::is_replaying() || rendered_post_hook_sqls.is_empty() {
        return;
    }
    if !any_hook_references_target(ctx, node, rendered_post_hook_sqls).await {
        return;
    }
    let unique_id = node.unique_id();
    let heuristic_baseline = ctx.inner.run_cache_ctx.heuristic_clock.get().is_some();
    let post = match refresh_final_last_modified_epoch_for_node(ctx, node).await {
        Ok(Some(post)) if table_changed(heuristic_baseline, baseline_last_modified, post) => post,
        Ok(_) => return,
        Err(err) => {
            emit_warn_log_message(
                ErrorCode::StateServiceWarn,
                format!(
                    "dbt State service: could not read post-hook last-modified for '{unique_id}': {err}; command remains successful"
                ),
            );
            return;
        }
    };

    let policy = resolve_no_op_post_hook_policy(
        node,
        ctx.inner.run_cache_ctx.run_cache_service_config.as_ref(),
        ctx.inner.arg.full_refresh,
        &ctx.inner.materialization_resolver,
    );
    if policy.skip_update {
        if policy.warn_on_skip {
            emit_warn_log_message(
                ErrorCode::StatePostHookSkippedMetadataUpdate,
                format!(
                    "A post-hook of the reused node '{unique_id}' modified its target table, but the stored last-modified was not refreshed because the node has a lag tolerance. The node will be rebuilt on the next run; set ignore_external_modifications to avoid this."
                ),
            );
        }
        return;
    }

    send_execution_metadata_update(ctx, unique_id, execution_id, post, "post-hook").await;
}

/// Sends the refreshed epoch to the service. Best-effort; never fails the node.
/// `hook_kind` is `"post-hook"` or `"on-run-end"`, used in log messages.
pub(crate) async fn send_execution_metadata_update(
    ctx: &TaskRunnerCtx,
    unique_id: &str,
    execution_id: &str,
    last_modified_epoch: i64,
    hook_kind: &str,
) {
    let Some(client) = ctx.inner.run_cache_ctx.run_cache_service_client.as_ref() else {
        emit_debug_log_message(format!(
            "dbt State service {hook_kind} metadata update skipped for '{unique_id}': no validated client"
        ));
        return;
    };
    let request = UpdateExecutionMetadataRequest {
        execution_id: execution_id.to_string(),
        last_modified_epoch: Some(last_modified_epoch),
    };
    match client.update_execution_metadata(request).await {
        Ok(_) => emit_trace_log_message(|| {
            format!(
                "dbt State service {hook_kind} metadata updated for '{unique_id}' (execution {execution_id})"
            )
        }),
        Err(RunCacheServiceError::Disabled) => {}
        Err(err) if err.is_transient_transport_rpc() => emit_trace_log_message(|| {
            format!(
                "dbt State service {hook_kind} metadata update transport failed for '{unique_id}': {err}"
            )
        }),
        Err(err) => emit_warn_log_message(
            ErrorCode::StateServiceWarn,
            format!("Failed to update {hook_kind} metadata for '{unique_id}': {err}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbt_schemas::schemas::DbtSeed;
    use dbt_schemas::schemas::common::DbtMaterialization;
    use dbt_schemas::schemas::common::{FreshnessPeriod, ModelFreshnessRules};
    use dbt_schemas::schemas::properties::ModelState;
    use std::collections::BTreeMap;

    use crate::run_cache::run_cache_service::HeuristicClock;
    use crate::run_cache::run_cache_service::tests::{fqn_of, make_model, test_task_runner_ctx};
    use std::time::Instant;

    use dbt_state::proto::query_cache::{SqlTableReferences, TableReference};

    fn target() -> Vec<String> {
        ["db", "schema", "orders"].map(String::from).to_vec()
    }

    fn responses(results: &[(bool, &[&[&str]])]) -> ExtractTableReferencesResponse {
        ExtractTableReferencesResponse {
            results: results
                .iter()
                .map(|(parsed, refs)| SqlTableReferences {
                    parsed: *parsed,
                    references: refs
                        .iter()
                        .map(|parts| TableReference {
                            parts: parts.iter().map(|p| p.to_string()).collect(),
                            fqn: String::new(),
                        })
                        .collect(),
                    unresolved_references: vec![],
                })
                .collect(),
        }
    }

    fn response(parsed: bool, refs: &[&[&str]]) -> ExtractTableReferencesResponse {
        responses(&[(parsed, refs)])
    }

    #[test]
    fn partial_parse_counts_as_reference_unless_all_parsed_hooks_miss_target() {
        let target_ref: &[&[&str]] = &[&["db", "schema", "orders"]];
        let other_ref: &[&[&str]] = &[&["db", "schema", "customers"]];
        let audit_ref: &[&[&str]] = &[&["audit", "log"]];
        // parsed hook writes the target, another hook is unparsed
        assert!(response_references_target(
            &target(),
            &responses(&[(true, target_ref), (false, &[])])
        ));
        // unparsed hook may write anything, even if the parsed one does not
        assert!(response_references_target(
            &target(),
            &responses(&[(true, other_ref), (false, &[])])
        ));
        // all hooks parsed, none touches the target
        assert!(!response_references_target(
            &target(),
            &responses(&[(true, other_ref), (true, audit_ref)])
        ));
    }

    #[test]
    fn unparsed_sql_counts_as_reference() {
        assert!(response_references_target(&target(), &response(false, &[])));
    }

    #[test]
    fn one_part_name_matches_target_suffix() {
        assert!(response_references_target(
            &target(),
            &response(true, &[&["orders"]])
        ));
    }

    #[test]
    fn two_part_name_matches_target_suffix() {
        assert!(response_references_target(
            &target(),
            &response(true, &[&["schema", "orders"]])
        ));
        assert!(!response_references_target(
            &target(),
            &response(true, &[&["other", "orders"]])
        ));
    }

    #[test]
    fn three_part_name_matches_case_insensitively() {
        assert!(response_references_target(
            &target(),
            &response(true, &[&["DB", "SCHEMA", "ORDERS"]])
        ));
        assert!(!response_references_target(
            &target(),
            &response(true, &[&["other_db", "schema", "orders"]])
        ));
    }

    #[test]
    fn longer_reference_than_target_does_not_match() {
        assert!(!response_references_target(
            &["orders".to_string()],
            &response(true, &[&["schema", "orders"]])
        ));
    }

    #[test]
    fn other_tables_are_not_a_reference() {
        assert!(!response_references_target(
            &target(),
            &response(true, &[&["db", "schema", "customers"]])
        ));
        assert!(!response_references_target(&target(), &response(true, &[])));
    }

    fn resolver() -> MaterializationResolver {
        MaterializationResolver::new(&BTreeMap::new(), "jaffle_shop")
    }

    fn config(tolerance: i64) -> RunCacheServiceConfig {
        let mut config = RunCacheServiceConfig::disabled();
        config.freshness_tolerance_seconds = tolerance;
        config.ignore_external_modifications = false;
        config
    }

    fn model(mat: DbtMaterialization, state: Option<ModelState>) -> DbtModel {
        let mut model = DbtModel::default();
        model.__common_attr__.unique_id = "model.test.orders".to_string();
        model.__base_attr__.materialized = mat;
        model.__model_attr__.state = state;
        model
    }

    fn state(lag: bool, ignore: Option<bool>) -> ModelState {
        ModelState {
            lag_tolerance: lag.then_some(ModelFreshnessRules {
                count: Some(1),
                period: Some(FreshnessPeriod::hour),
                updates_on: None,
            }),
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: ignore,
            compare_selected_columns: None,
            enabled: None,
        }
    }

    fn policy(node: &dyn InternalDbtNodeAttributes, tolerance: i64) -> NoOpPostHookPolicy {
        resolve_no_op_post_hook_policy(node, Some(&config(tolerance)), false, &resolver())
    }

    #[test]
    fn no_tolerance_means_default_policy() {
        let m = model(DbtMaterialization::Table, None);
        assert_eq!(policy(&m, 0), NoOpPostHookPolicy::default());
    }

    #[test]
    fn tolerance_on_table_skips_update_and_warns() {
        let m = model(DbtMaterialization::Table, Some(state(true, None)));
        assert_eq!(
            policy(&m, 0),
            NoOpPostHookPolicy {
                skip_update: true,
                warn_on_skip: true
            }
        );
    }

    #[test]
    fn ignore_external_modifications_silences_the_warning() {
        let m = model(DbtMaterialization::Table, Some(state(true, Some(true))));
        assert_eq!(
            policy(&m, 0),
            NoOpPostHookPolicy {
                skip_update: true,
                warn_on_skip: false
            }
        );
    }

    #[test]
    fn view_ignores_tolerance_and_refreshes() {
        let m = model(DbtMaterialization::View, Some(state(true, None)));
        assert_eq!(policy(&m, 3600), NoOpPostHookPolicy::default());
    }

    #[test]
    fn incremental_skips_update_without_warning() {
        let m = model(DbtMaterialization::Incremental, Some(state(true, None)));
        assert_eq!(
            policy(&m, 0),
            NoOpPostHookPolicy {
                skip_update: true,
                warn_on_skip: false
            }
        );
    }

    #[test]
    fn service_default_tolerance_applies_without_node_state() {
        let m = model(DbtMaterialization::Incremental, None);
        assert!(policy(&m, 3600).skip_update);
    }

    #[test]
    fn seeds_get_the_default_policy() {
        let mut seed = DbtSeed::default();
        seed.__base_attr__.materialized = DbtMaterialization::Table;
        assert_eq!(policy(&seed, 3600), NoOpPostHookPolicy::default());
    }

    #[test]
    fn table_changed_heuristic_needs_an_increase() {
        assert!(!table_changed(true, 10, 5));
        assert!(!table_changed(true, 10, 10));
        assert!(table_changed(true, 10, 11));
    }

    #[test]
    fn table_changed_real_accepts_any_difference() {
        assert!(table_changed(false, 10, 5));
        assert!(table_changed(false, 10, 11));
        assert!(!table_changed(false, 10, 10));
    }

    fn hook_model() -> std::sync::Arc<DbtModel> {
        make_model(
            "model.test.orders",
            "db",
            "schema",
            "orders",
            DbtMaterialization::Table,
        )
    }

    #[dbt_runtime::test]
    async fn heuristic_baseline_does_not_touch_the_cache() {
        let ctx = test_task_runner_ctx(None);
        let start_ts_ms = 1_700_000_000_000;
        let _ = ctx.inner.run_cache_ctx.heuristic_clock.set(HeuristicClock {
            start_instant: Instant::now(),
            start_ts_ms,
        });
        let fqn = fqn_of("db", "schema", "orders");
        let cache = &ctx.inner.run_cache_ctx.run_cache_metadata;
        cache.insert_last_modified_epoch(&fqn, Some(7));

        let baseline = last_modified_epoch_before_hooks(&ctx, hook_model().as_ref()).await;

        assert!(baseline.is_some_and(|b| b >= start_ts_ms));
        assert_eq!(cache.last_modified_epoch(&fqn), Some(Some(7)));
    }

    #[dbt_runtime::test]
    async fn real_baseline_reads_the_warehouse() {
        let ctx = test_task_runner_ctx(None);
        let fqn = fqn_of("db", "schema", "orders");
        let cache = &ctx.inner.run_cache_ctx.run_cache_metadata;
        cache.insert_last_modified_epoch(&fqn, Some(7));

        let baseline = last_modified_epoch_before_hooks(&ctx, hook_model().as_ref()).await;

        // No adapter in the test ctx: the real read fails open and overwrites the cache.
        assert_eq!(baseline, None);
        assert_eq!(cache.last_modified_epoch(&fqn), Some(None));
    }
}
