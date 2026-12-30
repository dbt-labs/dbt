//! Builds the anonymous `RunModel` usage event from a node's Run phase span and sends it to
//! Vortex.
//!
//! In dbt-core, this is in core/dbt/task/run.py::track_model_run.

use std::{collections::HashMap, time::Duration};

use dbt_telemetry::{
    ExecutionPhase, Invocation, NodeCacheReason, NodeEvaluated, NodeLanguage, NodeMaterialization,
    NodeOutcome, NodeOutcomeDetail, NodeSkipReason, NodeType, NodeWarningOutcome, TestOutcome,
};
use dbt_tracing::{
    LogRecordInfo, SpanEndInfo, SpanStartInfo,
    data_provider::DataProvider,
    layer::{ConsumerLayer, TelemetryConsumer},
};
use proto_rust::v1::public::events::fusion::RunModel;
use uuid::Uuid;

/// Builds the consumer that sends a `RunModel` to Vortex for every node the invocation runs.
pub fn run_model_consumer() -> ConsumerLayer {
    Box::new(RunModelConsumer)
}

/// Sends one `RunModel` per node, when the `NodeEvaluated` span of the node's Run phase closes.
///
/// A node that the run executes or skips has one Run phase span, and that span has every
/// value `RunModel` reports but the time of the node's Render and Analyze phases. Those
/// phases have a span each, which closes before the Run phase span, so their times wait in
/// [`PhaseTimes`] for it. A node with no Run phase task, e.g. an analysis, sends nothing.
struct RunModelConsumer;

/// The seconds each node's Render and Analyze phase took, by unique id, until the node's Run
/// phase span closes. It is kept on the invocation span, so each invocation has its own.
#[derive(Default)]
struct PhaseTimes {
    render: HashMap<String, f64>,
    analyze: HashMap<String, f64>,
}

impl TelemetryConsumer for RunModelConsumer {
    fn is_span_enabled(&self, span: &SpanStartInfo) -> bool {
        // The invocation span too, so that `on_span_start` can put `PhaseTimes` on it.
        span.attributes.is::<Invocation>() || span.attributes.is::<NodeEvaluated>()
    }

    fn is_log_enabled(&self, _: &LogRecordInfo) -> bool {
        false
    }

    fn on_span_start(&self, span: &SpanStartInfo, data_provider: &mut DataProvider<'_>) {
        if span.attributes.is::<Invocation>() {
            data_provider.init_root(PhaseTimes::default());
        }
    }

    fn on_span_end(&self, span: &SpanEndInfo, data_provider: &mut DataProvider<'_>) {
        let Some(node) = span.attributes.downcast_ref::<NodeEvaluated>() else {
            return;
        };
        let span_duration = span
            .end_time_unix_nano
            .duration_since(span.start_time_unix_nano)
            .unwrap_or_default();
        match node.phase() {
            ExecutionPhase::Render => {
                let seconds = phase_time(node, span_duration);
                data_provider.with_root_mut(|times: &mut PhaseTimes| {
                    times.render.insert(node.unique_id.clone(), seconds);
                });
            }
            ExecutionPhase::Analyze => {
                let seconds = phase_time(node, span_duration);
                data_provider.with_root_mut(|times: &mut PhaseTimes| {
                    times.analyze.insert(node.unique_id.clone(), seconds);
                });
            }
            ExecutionPhase::Run => {
                let (mut render_time, mut analyze_time) = (None, None);
                data_provider.with_root_mut(|times: &mut PhaseTimes| {
                    render_time = times.render.remove(&node.unique_id);
                    analyze_time = times.analyze.remove(&node.unique_id);
                });
                // The trace id of a span is the invocation id.
                let invocation_id = Uuid::from_u128(span.trace_id).to_string();
                if let Some(run_model) = run_model(
                    &invocation_id,
                    node,
                    span_duration,
                    render_time,
                    analyze_time,
                ) {
                    // Fails only in dev mode, when the output file cannot be written.
                    let _ = dbt_vortex::log_proto(run_model);
                }
            }
            // The Lineage phase span of a node is inside its Analyze phase span, and a span
            // of any other phase is not a step that `RunModel` reports.
            _ => {}
        }
    }
}

/// The `RunModel` of the node whose span `node` closed after `span_duration`. `render_time`
/// and `analyze_time` are the times of the node's earlier phases, see [`phase_time`]. `None`
/// when the span is not of the Run phase, or has no status to send, see [`run_status`].
fn run_model(
    invocation_id: &str,
    node: &NodeEvaluated,
    span_duration: Duration,
    render_time: Option<f64>,
    analyze_time: Option<f64>,
) -> Option<RunModel> {
    if node.phase() != ExecutionPhase::Run {
        return None;
    }
    let (run_status, run_skipped, run_skipped_reason) = run_status(node)?;
    let adapter_response = node.adapter_response.as_ref();

    Some(RunModel {
        // REQUIRED invocation_id - globally unique identifier
        invocation_id: invocation_id.to_string(),
        // REQUIRED  event_id - unique identifier for this event (uuid)
        event_id: Uuid::new_v4().to_string(),
        // the time the node's Run task took in seconds
        execution_time: phase_time(node, span_duration),
        // success or failure status of that model's run
        run_status: run_status.to_string(),
        // whether or not the model was skipped
        run_skipped,
        // the materialization strategy used for that model
        model_materialization: materialization(node).to_string(),
        // the incremental strategy used for that model (ex. append, merge, etc.)
        model_incremental_strategy: node.incremental_strategy.clone().unwrap_or_default(),
        // unique identifier for the model
        model_id: format!("{:x}", md5::compute(&node.unique_id)),
        // Deprecated: no longer written. Nothing reads it.
        hashed_contents: String::new(),
        // the language used to write the model (ex. sql, python)
        language: language(node).to_string(),
        // whether or not the model is in a group. The span also has the group of a test and
        // of a function, which `has_group` does not report.
        has_group: node.node_type() == NodeType::Model && node.group.is_some(),
        // whether or not the model is contract enforced
        contract_enforced: node.contract_enforced.unwrap_or(false),
        // the access level of the model (ex. public, private, etc.)
        access: node.access().as_static_ref().to_string(),
        // whether or not the model is versioned
        versioned: node.versioned.unwrap_or(false),
        // A reason for why the model was skipped, e.g. upstream_failed or no-op
        run_skipped_reason: run_skipped_reason.to_string(),
        // A globally unique ID that is emitted at each instance of an individual
        run_model_id: Uuid::new_v4().to_string(),
        //  enrichment - toggle enrichment of message by vortex
        enrichment: None,
        // The resource type of the node (model, test, etc.)
        resource_type: node.node_type().as_static_ref().to_string(),
        table_format: node.table_format.clone().unwrap_or_default(),
        catalog_name: node.catalog_name.clone().unwrap_or_default(),
        catalog_type: node.catalog_type.clone().unwrap_or_default(),
        common_context: None,
        // Empty for a node whose Run task did not start.
        compute_mode: node.compute_mode().as_static_ref().to_string(),
        rows_affected: node.rows_affected.and_then(|rows| i64::try_from(rows).ok()),
        snapshot_strategy: node.snapshot_strategy.clone().unwrap_or_default(),
        bytes_processed: adapter_response.and_then(|response| response.bytes_processed),
        bytes_billed: adapter_response.and_then(|response| response.bytes_billed),
        slot_ms: adapter_response.and_then(|response| response.slot_ms),
        // the adapter type the node runs on
        adapter_type: node.adapter.clone().unwrap_or_default(),
        // the static analysis level the node runs with: strict, baseline or off
        static_analysis: node.static_analysis().as_static_ref().to_string(),
        // whether the data test stores its failing rows
        store_failures: node.store_failures.unwrap_or(false),
        // whether the model has a model-level or column-level constraint
        has_constraints: node.has_constraints.unwrap_or(false),
        // whether the node refs a public model of an upstream project
        has_cross_project_ref: node.has_cross_project_ref.unwrap_or(false),
        // whether the node depends on a node resolved from the deferred state
        has_deferred_ref: node.has_deferred_ref.unwrap_or(false),
        // the time the node's Render task took in seconds
        render_time,
        // the time the node's Analyze task took in seconds
        analyze_time,
    })
}

/// `execution_time`, `render_time` and `analyze_time`: the seconds the task of one phase
/// took. That is the span's wall time less the time the task waited for a thread, as the
/// console shows it. It is 0 for a task that did not start, whose span only measures the
/// wait until it was skipped.
fn phase_time(node: &NodeEvaluated, span_duration: Duration) -> f64 {
    let started = !(node.node_outcome() == NodeOutcome::Skipped
        && matches!(
            node.node_skip_reason(),
            NodeSkipReason::Upstream | NodeSkipReason::FailFast | NodeSkipReason::PhaseSkipped
        ));
    if !started {
        return 0.0;
    }
    span_duration
        .saturating_sub(Duration::from_millis(node.idle_time_ms.unwrap_or_default()))
        .as_secs_f64()
}

/// `run_status`, `run_skipped` and `run_skipped_reason` of the node, from its Run phase span.
///
/// `None` when the span does not say that the node was run or skipped, so there is nothing
/// to send.
fn run_status(node: &NodeEvaluated) -> Option<(&'static str, bool, &'static str)> {
    let status = match node.node_outcome() {
        NodeOutcome::Success => match &node.node_outcome_detail {
            Some(NodeOutcomeDetail::NodeTestDetail(test)) => match test.test_outcome() {
                TestOutcome::Passed if test.statically_checked == Some(true) => {
                    ("pass", true, "statically_checked_data_test")
                }
                TestOutcome::Passed => ("pass", false, ""),
                TestOutcome::Warned => ("warn", false, ""),
                TestOutcome::Failed => ("fail", false, ""),
            },
            Some(NodeOutcomeDetail::NodeFreshnessOutcome(freshness)) => (
                freshness.node_freshness_outcome().as_static_ref(),
                false,
                "",
            ),
            Some(NodeOutcomeDetail::NodeEvaluationDetail(detail))
                if detail.node_warning_outcome() == NodeWarningOutcome::WithWarnings =>
            {
                ("warn", false, "")
            }
            _ => ("success", false, ""),
        },
        NodeOutcome::Error => ("error", false, ""),
        NodeOutcome::Canceled => ("canceled", false, ""),
        NodeOutcome::Skipped => match node.node_skip_reason() {
            NodeSkipReason::Upstream => ("skipped", true, "upstream_failed"),
            // Skipped by `--fail-fast` after another node failed.
            NodeSkipReason::FailFast => ("skipped", true, "fail_fast"),
            NodeSkipReason::Cached => ("reused", true, reused_reason(node)),
            NodeSkipReason::NoOp => ("skipped", true, "no-op"),
            // The Run task did not start because an earlier phase of this node failed, e.g.
            // its SQL did not render. The node's result is that error.
            NodeSkipReason::PhaseSkipped => ("error", false, ""),
            // The Run phase is turned off for the node, so the node was not run.
            NodeSkipReason::PhaseDisabled | NodeSkipReason::Unspecified => return None,
        },
        NodeOutcome::Unspecified => return None,
    };
    Some(status)
}

/// `run_skipped_reason` of a node that was reused from the cache.
fn reused_reason(node: &NodeEvaluated) -> &'static str {
    let Some(NodeOutcomeDetail::NodeCacheDetail(cache)) = &node.node_outcome_detail else {
        return "";
    };
    match cache.node_cache_reason() {
        NodeCacheReason::NoChanges => "reused_no_changes",
        NodeCacheReason::StillFresh | NodeCacheReason::UpdateCriteriaNotMet => "reused_still_fresh",
        NodeCacheReason::ClonedExisting => "reused_cloned_from_cache",
        NodeCacheReason::ClonedExistingStillFresh => "reused_cloned_from_cache_still_fresh",
    }
}

/// `model_materialization`, as `DbtMaterialization` displays it.
fn materialization(node: &NodeEvaluated) -> &str {
    match node.materialization {
        None => "",
        Some(_) => match node.materialization() {
            NodeMaterialization::Custom => node.custom_materialization.as_deref().unwrap_or(""),
            NodeMaterialization::Unit => "unit",
            materialization => materialization.as_static_ref(),
        },
    }
}

/// `language`. A node with no language, e.g. a seed, sends `sql`.
fn language(node: &NodeEvaluated) -> &'static str {
    match node.language {
        None => NodeLanguage::Sql.as_static_ref(),
        Some(_) => node.language().as_static_ref(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbt_telemetry::{
        NodeAccess, NodeAdapterResponse, NodeCacheDetail, NodeComputeMode, NodeEvaluationDetail,
        NodeStaticAnalysis, TestEvaluationDetail,
    };

    const INVOCATION_ID: &str = "00000000-0000-0000-0123-456789abcdef";
    const UNIQUE_ID: &str = "model.project.my_model";
    const CHECKSUM: &str = "abcdef1234567890";
    const SPAN_DURATION: Duration = Duration::from_millis(1500);

    /// The span of a node's task in `phase` that finished with success.
    fn span(
        unique_id: &str,
        node_type: NodeType,
        materialization: NodeMaterialization,
        phase: ExecutionPhase,
    ) -> NodeEvaluated {
        let mut span = NodeEvaluated::start(
            unique_id.to_string(),
            "my_model".to_string(),
            Some("db".to_string()),
            Some("schema".to_string()),
            Some("my_model".to_string()),
            Some(materialization),
            None,
            node_type,
            phase,
            "models/my_model.sql".to_string(),
            None,
            None,
            CHECKSUM.to_string(),
            Default::default(),
        );
        span.set_node_outcome(NodeOutcome::Success);
        span
    }

    /// The Run phase span of a model that finished with success.
    fn model() -> NodeEvaluated {
        let mut model = span(
            UNIQUE_ID,
            NodeType::Model,
            NodeMaterialization::Table,
            ExecutionPhase::Run,
        );
        model.set_language(NodeLanguage::Sql);
        model
    }

    fn test_node(outcome: TestOutcome, statically_checked: Option<bool>) -> NodeEvaluated {
        let mut test = span(
            UNIQUE_ID,
            NodeType::Test,
            NodeMaterialization::Test,
            ExecutionPhase::Run,
        );
        test.node_outcome_detail = Some(NodeOutcomeDetail::NodeTestDetail(
            TestEvaluationDetail::new(outcome, 0, None, None, statically_checked, None),
        ));
        test
    }

    fn skipped(reason: NodeSkipReason) -> NodeEvaluated {
        let mut model = model();
        model.set_node_outcome(NodeOutcome::Skipped);
        model.set_node_skip_reason(reason);
        model
    }

    fn reused(reason: NodeCacheReason) -> NodeEvaluated {
        let mut model = skipped(NodeSkipReason::Cached);
        model.node_outcome_detail = Some(NodeOutcomeDetail::NodeCacheDetail(NodeCacheDetail::new(
            reason, None, None,
        )));
        model
    }

    fn with_outcome(outcome: NodeOutcome) -> NodeEvaluated {
        let mut model = model();
        model.set_node_outcome(outcome);
        model
    }

    fn sent(node: &NodeEvaluated) -> Option<RunModel> {
        run_model(INVOCATION_ID, node, SPAN_DURATION, None, None)
    }

    /// Clears the ids that differ per event.
    fn without_ids(mut run_model: RunModel) -> RunModel {
        run_model.event_id.clear();
        run_model.run_model_id.clear();
        run_model
    }

    #[test]
    fn every_field_comes_from_the_run_phase_span() {
        let mut model = span(
            UNIQUE_ID,
            NodeType::Model,
            NodeMaterialization::Incremental,
            ExecutionPhase::Run,
        );
        model.incremental_strategy = Some("merge".to_string());
        model.set_language(NodeLanguage::Python);
        model.group = Some("finance".to_string());
        model.adapter = Some("bigquery".to_string());
        model.contract_enforced = Some(true);
        model.set_access(NodeAccess::Public);
        model.versioned = Some(true);
        model.table_format = Some("iceberg".to_string());
        model.catalog_name = Some("my_catalog".to_string());
        model.catalog_type = Some("iceberg_rest".to_string());
        model.set_compute_mode(NodeComputeMode::Remote);
        model.set_static_analysis(NodeStaticAnalysis::Baseline);
        model.has_constraints = Some(true);
        model.has_cross_project_ref = Some(true);
        model.has_deferred_ref = Some(true);
        model.rows_affected = Some(7);
        model.idle_time_ms = Some(500);
        // BigQuery job metrics; a microbatch model has the totals over its batches here.
        model.adapter_response = Some(NodeAdapterResponse {
            query_id: Some("job-1".to_string()),
            code: Some("MERGE".to_string()),
            bytes_processed: Some(100),
            bytes_billed: Some(200),
            slot_ms: Some(30),
            ..Default::default()
        });

        let sent = sent(&model).expect("a model that ran sends a RunModel");

        assert!(!sent.event_id.is_empty());
        assert!(!sent.run_model_id.is_empty());
        assert_ne!(sent.event_id, sent.run_model_id);
        assert_eq!(
            without_ids(sent),
            RunModel {
                invocation_id: INVOCATION_ID.to_string(),
                // The span took 1.5 s, of which the task waited 0.5 s for a thread.
                execution_time: 1.0,
                run_status: "success".to_string(),
                model_materialization: "incremental".to_string(),
                model_incremental_strategy: "merge".to_string(),
                model_id: format!("{:x}", md5::compute(UNIQUE_ID)),
                language: "python".to_string(),
                has_group: true,
                contract_enforced: true,
                access: "public".to_string(),
                versioned: true,
                resource_type: "model".to_string(),
                table_format: "iceberg".to_string(),
                catalog_name: "my_catalog".to_string(),
                catalog_type: "iceberg_rest".to_string(),
                compute_mode: "remote".to_string(),
                rows_affected: Some(7),
                bytes_processed: Some(100),
                bytes_billed: Some(200),
                slot_ms: Some(30),
                adapter_type: "bigquery".to_string(),
                static_analysis: "baseline".to_string(),
                has_constraints: true,
                has_cross_project_ref: true,
                has_deferred_ref: true,
                ..Default::default()
            }
        );
    }

    /// A field the span leaves unset sends the `RunModel` default.
    #[test]
    fn unset_span_fields_send_defaults() {
        let mut snapshot = span(
            "snapshot.project.my_snapshot",
            NodeType::Snapshot,
            NodeMaterialization::Snapshot,
            ExecutionPhase::Run,
        );
        snapshot.set_language(NodeLanguage::Sql);
        snapshot.snapshot_strategy = Some("check".to_string());

        assert_eq!(
            sent(&snapshot).map(without_ids),
            Some(RunModel {
                invocation_id: INVOCATION_ID.to_string(),
                execution_time: 1.5,
                run_status: "success".to_string(),
                model_materialization: "snapshot".to_string(),
                model_id: format!("{:x}", md5::compute("snapshot.project.my_snapshot")),
                language: "sql".to_string(),
                resource_type: "snapshot".to_string(),
                snapshot_strategy: "check".to_string(),
                ..Default::default()
            })
        );
    }

    #[test]
    fn run_status_follows_the_outcome_of_the_run_phase_span() {
        let mut warned = model();
        warned.node_outcome_detail = Some(NodeOutcomeDetail::NodeEvaluationDetail(
            NodeEvaluationDetail {
                node_warning_outcome: NodeWarningOutcome::WithWarnings as i32,
            },
        ));
        // A reused test that warned or failed keeps its test result.
        let mut reused_warned_test = test_node(TestOutcome::Warned, None);
        reused_warned_test.set_node_skip_reason(NodeSkipReason::Cached);

        let cases = [
            (model(), ("success", false, "")),
            (warned, ("warn", false, "")),
            (with_outcome(NodeOutcome::Error), ("error", false, "")),
            (with_outcome(NodeOutcome::Canceled), ("canceled", false, "")),
            (test_node(TestOutcome::Passed, None), ("pass", false, "")),
            (test_node(TestOutcome::Warned, None), ("warn", false, "")),
            (test_node(TestOutcome::Failed, None), ("fail", false, "")),
            (reused_warned_test, ("warn", false, "")),
            (
                test_node(TestOutcome::Passed, Some(true)),
                ("pass", true, "statically_checked_data_test"),
            ),
            (
                skipped(NodeSkipReason::Upstream),
                ("skipped", true, "upstream_failed"),
            ),
            (
                skipped(NodeSkipReason::FailFast),
                ("skipped", true, "fail_fast"),
            ),
            (skipped(NodeSkipReason::NoOp), ("skipped", true, "no-op")),
            // The node failed in its Render or Analyze phase.
            (skipped(NodeSkipReason::PhaseSkipped), ("error", false, "")),
            (
                reused(NodeCacheReason::NoChanges),
                ("reused", true, "reused_no_changes"),
            ),
            (
                reused(NodeCacheReason::StillFresh),
                ("reused", true, "reused_still_fresh"),
            ),
            (
                reused(NodeCacheReason::UpdateCriteriaNotMet),
                ("reused", true, "reused_still_fresh"),
            ),
            (
                reused(NodeCacheReason::ClonedExisting),
                ("reused", true, "reused_cloned_from_cache"),
            ),
            (
                reused(NodeCacheReason::ClonedExistingStillFresh),
                ("reused", true, "reused_cloned_from_cache_still_fresh"),
            ),
        ];

        for (node, expected) in cases {
            let sent = sent(&node).expect("the span has a status");
            assert_eq!(
                (
                    sent.run_status.as_str(),
                    sent.run_skipped,
                    sent.run_skipped_reason.as_str()
                ),
                expected
            );
        }
    }

    #[test]
    fn materialization_and_language_keep_the_run_model_strings() {
        let seed = span(
            "seed.project.my_seed",
            NodeType::Seed,
            NodeMaterialization::Table,
            ExecutionPhase::Run,
        );
        let unit_test = span(
            "unit_test.project.my_test",
            NodeType::UnitTest,
            NodeMaterialization::Unit,
            ExecutionPhase::Run,
        );
        let mut custom = model();
        custom.set_materialization(NodeMaterialization::Custom);
        custom.custom_materialization = Some("my_materialization".to_string());

        let strings = [seed, unit_test, custom].map(|node| {
            let sent = sent(&node).expect("a node that ran sends a RunModel");
            (
                sent.resource_type,
                sent.model_materialization,
                sent.language,
            )
        });

        let expected = [
            // A seed has no language and sends `sql`.
            ("seed", "table", "sql"),
            ("unit_test", "unit", "sql"),
            ("model", "my_materialization", "sql"),
        ]
        .map(|(resource_type, materialization, language)| {
            (
                resource_type.to_string(),
                materialization.to_string(),
                language.to_string(),
            )
        });
        assert_eq!(strings, expected);
    }

    /// A test has the group of its model on the span.
    #[test]
    fn only_a_model_reports_its_group() {
        let mut grouped_model = model();
        grouped_model.group = Some("finance".to_string());
        let mut test_of_grouped_model = test_node(TestOutcome::Passed, None);
        test_of_grouped_model.group = Some("finance".to_string());

        let has_group = |node| sent(&node).map(|sent| (sent.resource_type, sent.has_group));

        assert_eq!(has_group(grouped_model), Some(("model".to_string(), true)));
        assert_eq!(
            has_group(test_of_grouped_model),
            Some(("test".to_string(), false))
        );
    }

    /// The span of a task that did not start only measures how long the task waited.
    #[test]
    fn execution_time_is_zero_for_a_task_that_did_not_start() {
        let mut waited_longer_than_it_ran = model();
        waited_longer_than_it_ran.idle_time_ms = Some(60_000);

        let execution_time = |node| sent(&node).map(|sent| sent.execution_time);

        assert_eq!(execution_time(model()), Some(1.5));
        assert_eq!(execution_time(waited_longer_than_it_ran), Some(0.0));
        assert_eq!(execution_time(skipped(NodeSkipReason::NoOp)), Some(1.5));
        for reason in [
            NodeSkipReason::Upstream,
            NodeSkipReason::FailFast,
            NodeSkipReason::PhaseSkipped,
        ] {
            assert_eq!(execution_time(skipped(reason)), Some(0.0), "{reason:?}");
        }
    }

    /// A node has one span per phase. Only the Run phase span sends, so a node sends once,
    /// and a node with no Run phase task, e.g. an analysis, sends nothing.
    #[test]
    fn a_span_of_another_phase_sends_nothing() {
        for phase in [ExecutionPhase::Render, ExecutionPhase::Analyze] {
            let mut failed = span(
                UNIQUE_ID,
                NodeType::Model,
                NodeMaterialization::Table,
                phase,
            );
            failed.set_node_outcome(NodeOutcome::Error);
            let analysis = span(
                "analysis.project.my_analysis",
                NodeType::Analysis,
                NodeMaterialization::Analysis,
                phase,
            );

            assert_eq!(sent(&failed), None, "{phase:?}");
            assert_eq!(sent(&analysis), None, "{phase:?}");
        }
    }

    #[test]
    fn a_span_that_does_not_say_the_node_was_run_or_skipped_sends_nothing() {
        assert_eq!(sent(&skipped(NodeSkipReason::PhaseDisabled)), None);
        assert_eq!(sent(&with_outcome(NodeOutcome::Unspecified)), None);
    }
}
