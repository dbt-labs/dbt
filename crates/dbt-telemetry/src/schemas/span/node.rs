use crate::{ExecutionPhase, attributes::DbtTelemetryContext, serialize::arrow::ArrowAttributes};
use dbt_tracing::{
    AnyTelemetryEvent, ArrowSerializableTelemetryEvent, SpanStatus, StaticTelemetryEvent,
    TelemetryContext, TelemetryEventRecType, TelemetryOutputFlags,
};

use prost::Name;
use serde_with::skip_serializing_none;
use std::borrow::Cow;

pub use crate::impls::node::{
    AnyNodeOutcomeDetail, NodeEvaluatedConfig, NodeEvent, get_cache_detail, get_freshness_detail,
    get_node_outcome_detail, get_test_batch_unique_id, get_test_outcome, has_node_warning,
    is_batched_test, is_statically_checked_test, set_node_warning_outcome_no_warnings,
    set_node_warning_outcome_warned, update_dbt_core_event_code_for_node_processed_end,
};
pub use crate::proto::v1::public::events::fusion::node::{
    AdapterResponseValue, MicrobatchBatchSize, MicrobatchEvaluated, NodeAccess,
    NodeAdapterResponse, NodeCacheDetail, NodeCacheReason, NodeCancelReason, NodeComputeMode,
    NodeErrorType, NodeEvaluated, NodeEvaluationDetail, NodeLanguage, NodeMaterialization,
    NodeOutcome, NodeProcessed, NodeSkipReason, NodeSkipUpstreamDetail, NodeStaticAnalysis,
    NodeType, NodeWarningOutcome, SourceFreshnessDetail, SourceFreshnessOutcome,
    TestEvaluationDetail, TestOutcome, adapter_response_value, node_evaluated::NodeOutcomeDetail,
    node_processed,
};

impl StaticTelemetryEvent for NodeEvaluated {
    const RECORD_CATEGORY: TelemetryEventRecType = TelemetryEventRecType::Span;
    const OUTPUT_FLAGS: TelemetryOutputFlags = TelemetryOutputFlags::ALL;

    fn event_display_name(&self) -> String {
        format!("Node evaluated ({})", self.unique_id)
    }

    fn get_span_status(&self) -> Option<SpanStatus> {
        match self.node_outcome() {
            NodeOutcome::Success | NodeOutcome::Skipped => SpanStatus::succeeded().into(),
            NodeOutcome::Error => SpanStatus::failed("error").into(),
            NodeOutcome::Canceled => SpanStatus::failed("canceled").into(),
            NodeOutcome::Unspecified => None,
        }
    }

    fn has_sensitive_data(&self) -> bool {
        true
    }

    fn clone_without_sensitive_data(&self) -> Option<Box<dyn AnyTelemetryEvent>> {
        // TODO: theoretically we may want to use a consistent scrambling/hashing of
        // identifiers as some may consider this sensitive
        let new_outcome_detail = match self.node_outcome_detail.as_ref() {
            Some(NodeOutcomeDetail::NodeTestDetail(test_detail)) => {
                Some(NodeOutcomeDetail::NodeTestDetail(TestEvaluationDetail {
                    // Scrub diff_table as it may contain sensitive data
                    diff_table: None,
                    ..test_detail.clone()
                }))
            }
            _ => self.node_outcome_detail.clone(),
        };

        Some(Box::new(Self {
            node_outcome_detail: new_outcome_detail,
            ..self.clone()
        }))
    }

    fn context(&self) -> Option<TelemetryContext> {
        Some(
            DbtTelemetryContext {
                phase: Some(self.phase()),
                unique_id: Some(self.unique_id.clone()),
                batch_id: None,
            }
            .into(),
        )
    }
}

/// Internal struct used for serializing/deserializing NodeEvaluated fields
/// stored in JSON payload.
#[skip_serializing_none]
#[derive(serde::Serialize, serde::Deserialize, Clone, PartialEq, Debug, Default)]
struct NodeEvaluatedJsonPayload {
    /// Node type specific outcome details.
    pub node_outcome_detail: Option<NodeOutcomeDetail>,
    /// Time the node evaluation spent idle.
    pub idle_time_ms: Option<u64>,
    /// dbt State decision id for the node's run-phase execution.
    pub state_decision_id: Option<String>,
    /// Response of the node's `main` statement.
    pub adapter_response: Option<NodeAdapterResponse>,
    /// Where the run phase executed.
    pub compute_mode: Option<NodeComputeMode>,
    /// Type of the catalog the node's catalog name resolves to.
    pub catalog_type: Option<String>,
    /// Adapter type the node runs on.
    pub adapter: Option<String>,
    /// Incremental strategy of a model.
    pub incremental_strategy: Option<String>,
    /// Strategy of a snapshot.
    pub snapshot_strategy: Option<String>,
    /// Language the node's code is written in.
    pub language: Option<NodeLanguage>,
    /// Whether a model's contract is enforced.
    pub contract_enforced: Option<bool>,
    /// Access level of a model or function.
    pub access: Option<NodeAccess>,
    /// Whether a model is versioned.
    pub versioned: Option<bool>,
    /// Table format of a model.
    pub table_format: Option<String>,
    /// Catalog a model is written to.
    pub catalog_name: Option<String>,
    /// Static analysis level the node runs with.
    pub static_analysis: Option<NodeStaticAnalysis>,
    /// Whether a data test stores its failing rows.
    pub store_failures: Option<bool>,
    /// Whether a model has a constraint.
    pub has_constraints: Option<bool>,
    /// Whether the node refs a public model of an upstream project.
    pub has_cross_project_ref: Option<bool>,
    /// Whether the node depends on a node resolved from the deferred state.
    pub has_deferred_ref: Option<bool>,
}

/// Internal struct used for serializing/deserializing subset of
/// NodeProcessed fields as JSON payload in ArrowAttributes.
#[skip_serializing_none]
#[derive(serde::Serialize, serde::Deserialize, Clone, PartialEq, Debug)]
struct NodeProcessedJsonPayload {
    /// Whether the node was in the selection set.
    pub in_selection: bool,
    /// Node type specific outcome details.
    pub node_outcome_detail: Option<node_processed::NodeOutcomeDetail>,
    /// Time the node spent idle across nested evaluations.
    pub idle_time_ms: Option<u64>,
    /// Source name for source nodes.
    pub source_name: Option<String>,
    /// 1-based position of this node within the invocation.
    pub node_index: Option<u32>,
    /// Total number of nodes in the selection set.
    pub node_count_total: Option<u32>,
    /// Adapter type the node runs on.
    pub adapter: Option<String>,
    /// Kind of node, for nodes an experimental adds.
    pub experimental_type: Option<String>,
    /// Response of the node's `main` statement.
    pub adapter_response: Option<NodeAdapterResponse>,
    /// Where the run phase executed.
    pub compute_mode: Option<NodeComputeMode>,
    /// Type of the catalog the node's catalog name resolves to.
    pub catalog_type: Option<String>,
    /// Incremental strategy of a model.
    pub incremental_strategy: Option<String>,
    /// Strategy of a snapshot.
    pub snapshot_strategy: Option<String>,
    /// Language the node's code is written in.
    pub language: Option<NodeLanguage>,
    /// Whether a model's contract is enforced.
    pub contract_enforced: Option<bool>,
    /// Access level of a model or function.
    pub access: Option<NodeAccess>,
    /// Whether a model is versioned.
    pub versioned: Option<bool>,
    /// Table format of a model.
    pub table_format: Option<String>,
    /// Catalog a model is written to.
    pub catalog_name: Option<String>,
    /// Whether the node runs on the profile's default adapter.
    pub on_default_adapter: Option<bool>,
}

fn deserialize_node_evaluated_json_payload(
    json_payload: Option<&String>,
) -> Result<NodeEvaluatedJsonPayload, String> {
    let Some(json_payload) = json_payload else {
        return Ok(NodeEvaluatedJsonPayload::default());
    };

    let value = serde_json::from_str::<serde_json::Value>(json_payload).map_err(|e| {
        format!(
            "Failed to deserialize json payload for event type \"{}\" from JSON: {}",
            NodeEvaluated::full_name(),
            e
        )
    })?;

    let is_wrapped_payload = value.as_object().is_some_and(|obj| {
        obj.contains_key("node_outcome_detail")
            || obj.contains_key("idle_time_ms")
            || obj.contains_key("state_decision_id")
            || obj.contains_key("adapter_response")
            || obj.contains_key("compute_mode")
            || obj.contains_key("catalog_type")
            || obj.contains_key("adapter")
            || obj.contains_key("incremental_strategy")
            || obj.contains_key("snapshot_strategy")
            || obj.contains_key("language")
            || obj.contains_key("contract_enforced")
            || obj.contains_key("access")
            || obj.contains_key("versioned")
            || obj.contains_key("table_format")
            || obj.contains_key("catalog_name")
            || obj.contains_key("static_analysis")
            || obj.contains_key("store_failures")
            || obj.contains_key("has_constraints")
            || obj.contains_key("has_cross_project_ref")
            || obj.contains_key("has_deferred_ref")
    });

    if is_wrapped_payload {
        serde_json::from_value::<NodeEvaluatedJsonPayload>(value).map_err(|e| {
            format!(
                "Failed to deserialize json payload for event type \"{}\" from JSON: {}",
                NodeEvaluated::full_name(),
                e
            )
        })
    } else {
        Ok(NodeEvaluatedJsonPayload {
            node_outcome_detail: Some(serde_json::from_value::<NodeOutcomeDetail>(value).map_err(
                |e| {
                    format!(
                        "Failed to deserialize legacy `node_outcome_detail` in event type \"{}\" from JSON: {}",
                        NodeEvaluated::full_name(),
                        e
                    )
                },
            )?),
            ..Default::default()
        })
    }
}

impl ArrowSerializableTelemetryEvent for NodeEvaluated {
    type ArrowRecord<'a> = ArrowAttributes<'a>;
    fn to_arrow_record(&self) -> ArrowAttributes<'_> {
        ArrowAttributes {
            // Well-known fields for easier querying
            phase: Some(self.phase()),
            name: Some(Cow::Borrowed(self.name.as_str())),
            database: self.database.as_deref().map(Cow::Borrowed),
            schema: self.schema.as_deref().map(Cow::Borrowed),
            identifier: self.identifier.as_deref().map(Cow::Borrowed),
            unique_id: Some(Cow::Borrowed(self.unique_id.as_str())),
            materialization: self.materialization.map(|_| self.materialization()),
            custom_materialization: self.custom_materialization.as_deref().map(Cow::Borrowed),
            node_type: Some(self.node_type()),
            node_outcome: Some(self.node_outcome()),
            node_error_type: self.node_error_type.map(|_| self.node_error_type()),
            node_cancel_reason: self.node_cancel_reason.map(|_| self.node_cancel_reason()),
            node_skip_reason: self.node_skip_reason.map(|_| self.node_skip_reason()),
            sao_enabled: self.sao_enabled,
            dbt_core_event_code: self.dbt_core_event_code.as_deref().map(Cow::Borrowed),
            relative_path: Some(Cow::Borrowed(self.relative_path.as_str())),
            code_line: self.defined_at_line,
            code_column: self.defined_at_col,
            content_hash: Some(Cow::Borrowed(self.node_checksum.as_str())),
            // Serialize less frequently queried node fields into JSON as they may grow
            // with arbitrary data.
            json_payload: (self.node_outcome_detail.is_some()
                || self.idle_time_ms.is_some()
                || self.state_decision_id.is_some()
                || self.adapter_response.is_some()
                || self.compute_mode.is_some()
                || self.catalog_type.is_some()
                || self.adapter.is_some()
                || self.incremental_strategy.is_some()
                || self.snapshot_strategy.is_some()
                || self.language.is_some()
                || self.contract_enforced.is_some()
                || self.access.is_some()
                || self.versioned.is_some()
                || self.table_format.is_some()
                || self.catalog_name.is_some()
                || self.static_analysis.is_some()
                || self.store_failures.is_some()
                || self.has_constraints.is_some()
                || self.has_cross_project_ref.is_some()
                || self.has_deferred_ref.is_some())
            .then(|| {
                serde_json::to_string(&NodeEvaluatedJsonPayload {
                    node_outcome_detail: self.node_outcome_detail.clone(),
                    idle_time_ms: self.idle_time_ms,
                    state_decision_id: self.state_decision_id.clone(),
                    adapter_response: self.adapter_response.clone(),
                    compute_mode: self.compute_mode.map(|_| self.compute_mode()),
                    catalog_type: self.catalog_type.clone(),
                    adapter: self.adapter.clone(),
                    incremental_strategy: self.incremental_strategy.clone(),
                    snapshot_strategy: self.snapshot_strategy.clone(),
                    language: self.language.map(|_| self.language()),
                    contract_enforced: self.contract_enforced,
                    access: self.access.map(|_| self.access()),
                    versioned: self.versioned,
                    table_format: self.table_format.clone(),
                    catalog_name: self.catalog_name.clone(),
                    static_analysis: self.static_analysis.map(|_| self.static_analysis()),
                    store_failures: self.store_failures,
                    has_constraints: self.has_constraints,
                    has_cross_project_ref: self.has_cross_project_ref,
                    has_deferred_ref: self.has_deferred_ref,
                })
                .unwrap_or_else(|_| {
                    panic!(
                        "Failed to serialize json payload for event type \"{}\" to JSON",
                        Self::full_name()
                    )
                })
            }),
            rows_affected: self.rows_affected,
            group: self.group.as_deref().map(Cow::Borrowed),
            ..Default::default()
        }
    }

    fn from_arrow_record(record: &ArrowAttributes) -> Result<Self, String> {
        let json_payload = deserialize_node_evaluated_json_payload(record.json_payload.as_ref())?;

        Ok(Self {
            phase: record.phase.map(|v| v as i32).ok_or_else(|| {
                format!("Missing `phase` for event type \"{}\"", Self::full_name())
            })?,
            name: record.name.as_deref().map(str::to_string).ok_or_else(|| {
                format!("Missing `name` for event type \"{}\"", Self::full_name())
            })?,
            database: record.database.as_deref().map(str::to_string),
            schema: record.schema.as_deref().map(str::to_string),
            identifier: record.identifier.as_deref().map(str::to_string),
            unique_id: record
                .unique_id
                .as_deref()
                .map(str::to_string)
                .ok_or_else(|| {
                    format!(
                        "Missing `unique_id` for event type \"{}\"",
                        Self::full_name()
                    )
                })?,
            materialization: record.materialization.map(|v| v as i32),
            custom_materialization: record.custom_materialization.as_deref().map(str::to_string),
            node_type: record.node_type.map(|v| v as i32).ok_or_else(|| {
                format!(
                    "Missing `node_type` for event type \"{}\"",
                    Self::full_name()
                )
            })?,
            node_outcome: record.node_outcome.map(|v| v as i32).ok_or_else(|| {
                format!(
                    "Missing `node_outcome` for event type \"{}\"",
                    Self::full_name()
                )
            })?,
            node_error_type: record.node_error_type.map(|v| v as i32),
            node_cancel_reason: record.node_cancel_reason.map(|v| v as i32),
            node_skip_reason: record.node_skip_reason.map(|v| v as i32),
            sao_enabled: record.sao_enabled,
            state_decision_id: json_payload.state_decision_id,
            adapter_response: json_payload.adapter_response,
            compute_mode: json_payload.compute_mode.map(|v| v as i32),
            catalog_type: json_payload.catalog_type,
            group: record.group.as_deref().map(str::to_string),
            adapter: json_payload.adapter,
            incremental_strategy: json_payload.incremental_strategy,
            snapshot_strategy: json_payload.snapshot_strategy,
            language: json_payload.language.map(|v| v as i32),
            contract_enforced: json_payload.contract_enforced,
            access: json_payload.access.map(|v| v as i32),
            versioned: json_payload.versioned,
            table_format: json_payload.table_format,
            catalog_name: json_payload.catalog_name,
            static_analysis: json_payload.static_analysis.map(|v| v as i32),
            store_failures: json_payload.store_failures,
            has_constraints: json_payload.has_constraints,
            has_cross_project_ref: json_payload.has_cross_project_ref,
            has_deferred_ref: json_payload.has_deferred_ref,
            dbt_core_event_code: record.dbt_core_event_code.as_deref().map(str::to_string),
            node_outcome_detail: json_payload.node_outcome_detail,
            relative_path: record
                .relative_path
                .as_deref()
                .map(str::to_string)
                // pre-preview.70 we haven't stored relative_path in arrow, so default to "unknown"
                .unwrap_or_else(|| "unknown".to_string()),
            defined_at_line: record.code_line,
            defined_at_col: record.code_column,
            node_checksum: record
                .content_hash
                .as_deref()
                .map(str::to_string)
                // pre-preview.70 we haven't stored node_checksum in arrow, so default to "<missing>"
                .unwrap_or_else(|| "<missing>".to_string()),
            rows_affected: record.rows_affected,
            idle_time_ms: json_payload.idle_time_ms,
        })
    }
}

impl StaticTelemetryEvent for MicrobatchEvaluated {
    const RECORD_CATEGORY: TelemetryEventRecType = TelemetryEventRecType::Span;
    const OUTPUT_FLAGS: TelemetryOutputFlags = TelemetryOutputFlags::ALL;

    fn event_display_name(&self) -> String {
        format!(
            "Microbatch evaluated ({}: {})",
            self.unique_id, self.batch_id
        )
    }

    fn get_span_status(&self) -> Option<SpanStatus> {
        match self.node_outcome() {
            NodeOutcome::Success | NodeOutcome::Skipped => Some(SpanStatus::succeeded()),
            NodeOutcome::Error => Some(SpanStatus::failed("error")),
            NodeOutcome::Canceled => Some(SpanStatus::failed("canceled")),
            NodeOutcome::Unspecified => None,
        }
    }

    fn context(&self) -> Option<TelemetryContext> {
        Some(
            DbtTelemetryContext {
                phase: Some(ExecutionPhase::Run),
                unique_id: Some(self.unique_id.clone()),
                batch_id: Some(self.batch_id.clone()),
            }
            .into(),
        )
    }

    fn has_sensitive_data(&self) -> bool {
        // Like node identifiers, batch identity and timing require no scrubbing.
        false
    }
}

/// Internal struct used for serializing/deserializing subset of
/// MicrobatchEvaluated fields as JSON payload in ArrowAttributes.
#[skip_serializing_none]
#[derive(serde::Serialize, serde::Deserialize, Clone, PartialEq, Debug)]
struct MicrobatchEvaluatedJsonPayload<'a> {
    batch_id: Cow<'a, str>,
    batch_size: MicrobatchBatchSize,
    batch_index: u32,
    total_batches: u32,
    event_time_start: Cow<'a, str>,
    event_time_end: Cow<'a, str>,
    idle_time_ms: u64,
}

impl ArrowSerializableTelemetryEvent for MicrobatchEvaluated {
    type ArrowRecord<'a> = ArrowAttributes<'a>;

    fn to_arrow_record(&self) -> ArrowAttributes<'_> {
        ArrowAttributes {
            phase: Some(ExecutionPhase::Run),
            unique_id: Some(Cow::Borrowed(self.unique_id.as_str())),
            schema: Some(Cow::Borrowed(self.schema.as_str())),
            identifier: Some(Cow::Borrowed(self.identifier.as_str())),
            node_outcome: Some(self.node_outcome()),
            dbt_core_event_code: self.dbt_core_event_code.as_deref().map(Cow::Borrowed),
            json_payload: Some(
                serde_json::to_string(&MicrobatchEvaluatedJsonPayload {
                    batch_id: Cow::Borrowed(self.batch_id.as_str()),
                    batch_size: self.batch_size(),
                    batch_index: self.batch_index,
                    total_batches: self.total_batches,
                    event_time_start: Cow::Borrowed(self.event_time_start.as_str()),
                    event_time_end: Cow::Borrowed(self.event_time_end.as_str()),
                    idle_time_ms: self.idle_time_ms,
                })
                .unwrap_or_else(|_| {
                    panic!(
                        "Failed to serialize data in event type \"{}\" to JSON",
                        Self::full_name()
                    )
                }),
            ),
            ..Default::default()
        }
    }

    fn from_arrow_record(record: &ArrowAttributes) -> Result<Self, String> {
        let json_payload: MicrobatchEvaluatedJsonPayload = record
            .json_payload
            .as_ref()
            .ok_or_else(|| {
                format!(
                    "Missing json payload for event type \"{}\"",
                    Self::full_name()
                )
            })
            .and_then(|s| {
                serde_json::from_str(s).map_err(|e| {
                    format!(
                        "Failed to deserialize event type \"{}\" from JSON: {e}",
                        Self::full_name(),
                    )
                })
            })?;
        let required = |value: &Option<Cow<'_, str>>, field: &str| {
            value.as_deref().map(str::to_string).ok_or_else(|| {
                format!("Missing `{field}` for event type \"{}\"", Self::full_name())
            })
        };

        Ok(Self {
            unique_id: required(&record.unique_id, "unique_id")?,
            schema: required(&record.schema, "schema")?,
            identifier: required(&record.identifier, "identifier")?,
            batch_id: json_payload.batch_id.into_owned(),
            batch_size: json_payload.batch_size as i32,
            batch_index: json_payload.batch_index,
            total_batches: json_payload.total_batches,
            event_time_start: json_payload.event_time_start.into_owned(),
            event_time_end: json_payload.event_time_end.into_owned(),
            node_outcome: record
                .node_outcome
                .map(|value| value as i32)
                .ok_or_else(|| {
                    format!(
                        "Missing `node_outcome` for event type \"{}\"",
                        Self::full_name()
                    )
                })?,
            idle_time_ms: json_payload.idle_time_ms,
            dbt_core_event_code: record.dbt_core_event_code.as_deref().map(str::to_string),
        })
    }
}

impl StaticTelemetryEvent for NodeProcessed {
    const RECORD_CATEGORY: TelemetryEventRecType = TelemetryEventRecType::Span;
    const OUTPUT_FLAGS: TelemetryOutputFlags = TelemetryOutputFlags::ALL;

    fn event_display_name(&self) -> String {
        format!("Node processed ({})", self.unique_id)
    }

    fn get_span_status(&self) -> Option<SpanStatus> {
        match self.node_outcome() {
            NodeOutcome::Success | NodeOutcome::Skipped => SpanStatus::succeeded().into(),
            NodeOutcome::Error => SpanStatus::failed("error").into(),
            NodeOutcome::Canceled => SpanStatus::failed("canceled").into(),
            NodeOutcome::Unspecified => None,
        }
    }

    fn has_sensitive_data(&self) -> bool {
        true
    }

    fn clone_without_sensitive_data(&self) -> Option<Box<dyn AnyTelemetryEvent>> {
        // Similar to NodeEvaluated, scrub sensitive data from test details
        let new_outcome_detail = match self.node_outcome_detail.as_ref() {
            Some(node_processed::NodeOutcomeDetail::NodeTestDetail(test_detail)) => {
                Some(node_processed::NodeOutcomeDetail::NodeTestDetail(
                    TestEvaluationDetail {
                        // Scrub diff_table as it may contain sensitive data
                        diff_table: None,
                        ..test_detail.clone()
                    },
                ))
            }
            _ => self.node_outcome_detail.clone(),
        };

        Some(Box::new(Self {
            node_outcome_detail: new_outcome_detail,
            ..self.clone()
        }))
    }

    fn context(&self) -> Option<TelemetryContext> {
        Some(
            DbtTelemetryContext {
                // This span cuts across multiple phases, so we don't set a single phase here
                phase: None,
                unique_id: Some(self.unique_id.clone()),
                batch_id: None,
            }
            .into(),
        )
    }
}

impl ArrowSerializableTelemetryEvent for NodeProcessed {
    type ArrowRecord<'a> = ArrowAttributes<'a>;
    fn to_arrow_record(&self) -> ArrowAttributes<'_> {
        ArrowAttributes {
            // Well-known fields for easier querying
            // Use last_phase instead of phase
            phase: Some(self.last_phase()),
            name: Some(Cow::Borrowed(self.name.as_str())),
            database: self.database.as_deref().map(Cow::Borrowed),
            schema: self.schema.as_deref().map(Cow::Borrowed),
            identifier: self.identifier.as_deref().map(Cow::Borrowed),
            unique_id: Some(Cow::Borrowed(self.unique_id.as_str())),
            materialization: self.materialization.map(|_| self.materialization()),
            custom_materialization: self.custom_materialization.as_deref().map(Cow::Borrowed),
            node_type: Some(self.node_type()),
            node_outcome: Some(self.node_outcome()),
            node_error_type: self.node_error_type.map(|_| self.node_error_type()),
            node_cancel_reason: self.node_cancel_reason.map(|_| self.node_cancel_reason()),
            node_skip_reason: self.node_skip_reason.map(|_| self.node_skip_reason()),
            sao_enabled: self.sao_enabled,
            dbt_core_event_code: Some(Cow::Borrowed(self.dbt_core_event_code.as_str())),
            relative_path: Some(Cow::Borrowed(self.relative_path.as_str())),
            code_line: self.defined_at_line,
            code_column: self.defined_at_col,
            content_hash: Some(Cow::Borrowed(self.node_checksum.as_str())),
            // Serialize in_selection and node_outcome_detail into JSON payload
            json_payload: serde_json::to_string(&NodeProcessedJsonPayload {
                in_selection: self.in_selection,
                node_outcome_detail: self.node_outcome_detail.clone(),
                idle_time_ms: self.idle_time_ms,
                source_name: self.source_name.clone(),
                node_index: self.node_index,
                node_count_total: self.node_count_total,
                adapter: self.adapter.clone(),
                experimental_type: self.experimental_type.clone(),
                adapter_response: self.adapter_response.clone(),
                compute_mode: self.compute_mode.map(|_| self.compute_mode()),
                catalog_type: self.catalog_type.clone(),
                incremental_strategy: self.incremental_strategy.clone(),
                snapshot_strategy: self.snapshot_strategy.clone(),
                language: self.language.map(|_| self.language()),
                contract_enforced: self.contract_enforced,
                access: self.access.map(|_| self.access()),
                versioned: self.versioned,
                table_format: self.table_format.clone(),
                catalog_name: self.catalog_name.clone(),
                on_default_adapter: self.on_default_adapter,
            })
            .unwrap_or_else(|_| {
                panic!(
                    "Failed to serialize json payload for event type \"{}\" to JSON",
                    Self::full_name()
                )
            })
            .into(),
            duration_ms: self.duration_ms,
            rows_affected: self.rows_affected,
            group: self.group.as_deref().map(Cow::Borrowed),
            ..Default::default()
        }
    }

    fn from_arrow_record(record: &ArrowAttributes) -> Result<Self, String> {
        let json_payload: NodeProcessedJsonPayload =
            serde_json::from_str(record.json_payload.as_ref().ok_or_else(|| {
                format!(
                    "Missing json_payload for event type \"{}\"",
                    Self::full_name()
                )
            })?)
            .map_err(|e| {
                format!(
                    "Failed to deserialize json payload for event type \"{}\" from JSON: {}",
                    Self::full_name(),
                    e
                )
            })?;

        Ok(Self {
            // Use last_phase (stored in phase field of ArrowAttributes)
            last_phase: record.phase.map(|v| v as i32).ok_or_else(|| {
                format!("Missing `phase` for event type \"{}\"", Self::full_name())
            })?,
            name: record.name.as_deref().map(str::to_string).ok_or_else(|| {
                format!("Missing `name` for event type \"{}\"", Self::full_name())
            })?,
            database: record.database.as_deref().map(str::to_string),
            schema: record.schema.as_deref().map(str::to_string),
            identifier: record.identifier.as_deref().map(str::to_string),
            unique_id: record
                .unique_id
                .as_deref()
                .map(str::to_string)
                .ok_or_else(|| {
                    format!(
                        "Missing `unique_id` for event type \"{}\"",
                        Self::full_name()
                    )
                })?,
            materialization: record.materialization.map(|v| v as i32),
            custom_materialization: record.custom_materialization.as_deref().map(str::to_string),
            node_type: record.node_type.map(|v| v as i32).ok_or_else(|| {
                format!(
                    "Missing `node_type` for event type \"{}\"",
                    Self::full_name()
                )
            })?,
            node_outcome: record.node_outcome.map(|v| v as i32).ok_or_else(|| {
                format!(
                    "Missing `node_outcome` for event type \"{}\"",
                    Self::full_name()
                )
            })?,
            node_error_type: record.node_error_type.map(|v| v as i32),
            node_cancel_reason: record.node_cancel_reason.map(|v| v as i32),
            node_skip_reason: record.node_skip_reason.map(|v| v as i32),
            sao_enabled: record.sao_enabled,
            dbt_core_event_code: record
                .dbt_core_event_code
                .as_deref()
                .map(str::to_string)
                .ok_or_else(|| {
                    format!(
                        "Missing `dbt_core_event_code` for event type \"{}\"",
                        Self::full_name()
                    )
                })?,
            node_outcome_detail: json_payload.node_outcome_detail,
            source_name: json_payload.source_name,
            relative_path: record
                .relative_path
                .as_deref()
                .map(str::to_string)
                .ok_or_else(|| {
                    format!(
                        "Missing `relative_path` for event type \"{}\"",
                        Self::full_name()
                    )
                })?,
            defined_at_line: record.code_line,
            defined_at_col: record.code_column,
            node_checksum: record
                .content_hash
                .as_deref()
                .map(str::to_string)
                .ok_or_else(|| {
                    format!(
                        "Missing `content_hash` for event type \"{}\"",
                        Self::full_name()
                    )
                })?,
            duration_ms: record.duration_ms,
            in_selection: json_payload.in_selection,
            rows_affected: record.rows_affected,
            group: record.group.as_deref().map(str::to_string),
            idle_time_ms: json_payload.idle_time_ms,
            node_index: json_payload.node_index,
            node_count_total: json_payload.node_count_total,
            adapter: json_payload.adapter,
            experimental_type: json_payload.experimental_type,
            adapter_response: json_payload.adapter_response,
            compute_mode: json_payload.compute_mode.map(|v| v as i32),
            catalog_type: json_payload.catalog_type,
            incremental_strategy: json_payload.incremental_strategy,
            snapshot_strategy: json_payload.snapshot_strategy,
            language: json_payload.language.map(|v| v as i32),
            contract_enforced: json_payload.contract_enforced,
            access: json_payload.access.map(|v| v as i32),
            versioned: json_payload.versioned,
            table_format: json_payload.table_format,
            catalog_name: json_payload.catalog_name,
            on_default_adapter: json_payload.on_default_adapter,
        })
    }
}
