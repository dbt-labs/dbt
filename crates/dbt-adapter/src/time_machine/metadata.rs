//! Recording and replay helpers for MetadataAdapter async methods.
//!
//! This module provides utilities for transparently recording and replaying
//! MetadataAdapter method calls using the global time machine recorder/replayer.
//!
//! # Recording
//!
//! When recording is active (`global_recorder()` returns Some), method calls
//! are captured with their arguments and results.
//!
//! # Replay
//!
//! When replay is active (`global_replayer()` returns Some), recorded results
//! are returned instead of executing the actual implementation.
//!
//! # Usage
//!
//! Use `with_metadata_recording` to wrap any async MetadataAdapter method:
//!
//! ```ignore
//! fn list_relations_schemas(
//!     &self,
//!     unique_id: Option<String>,
//!     phase: Option<ExecutionPhase>,
//!     relations: &[Arc<dyn BaseRelation>],
//! ) -> AsyncAdapterResult<'_, HashMap<String, AdapterResult<Arc<Schema>>>> {
//!     with_metadata_recording(
//!         unique_id.clone().unwrap_or_else(|| "global".to_string()),
//!         "list_relations_schemas",
//!         args_list_relations_schemas(
//!             unique_id.clone(),
//!             phase.map(|p| p.to_string()),
//!             relations.iter().map(|r| r.semantic_fqn()),
//!         ),
//!         self.list_relations_schemas_impl(unique_id, phase, relations),
//!     )
//! }
//! ```

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use arrow_schema::{Field, Schema};
use chrono::{DateTime, Utc};
use dbt_adapter_core::{AdapterType, quote_char};
use dbt_common::cancellation::Cancellable;
use dbt_schemas::schemas::common::ResolvedQuoting;
use dbt_schemas::schemas::relations::base::BaseRelation;

use crate::metadata::{
    CatalogAndSchema, FreshnessOverride, MetadataFreshness, RelationSchemaPair, RelationVec, UDF,
};
use crate::relation::do_create_relation;
use dbt_adapter_engine::error::{AdapterError, AdapterErrorKind, AdapterResult};

use super::event::{CatalogSchema, CatalogSchemas, MetadataCallArgs};
use super::{global_recorder, global_replayer};

// -----------------------------------------------------------------------------
// Recording/Replay wrapper
// -----------------------------------------------------------------------------

/// Wrap an async MetadataAdapter call with automatic recording and replay.
///
/// Looks up and returns a recorded result during replay, records the call during
/// recording, and otherwise just runs `fut` directly.
pub fn with_time_machine_metadata_wrapper<'a, T, F>(
    caller_id: impl Into<String> + Send + 'a,
    method: &'static str,
    args: MetadataCallArgs,
    fut: F,
) -> Pin<Box<dyn Future<Output = Result<T, Cancellable<AdapterError>>> + Send + 'a>>
where
    T: MetadataResultSerialize + MetadataResultDeserialize + Send + 'a,
    F: Future<Output = Result<T, Cancellable<AdapterError>>> + Send + 'a,
{
    let caller_id = caller_id.into();

    Box::pin(async move {
        // Check for replay mode first
        if let Some(replayer) = global_replayer() {
            // In replay mode - look up the recorded result
            match replayer.get_metadata_result(&caller_id, method, &args) {
                Some(Ok(json)) => {
                    return T::from_recording_json(&json, replayer.adapter_type()).map_err(|e| {
                        Cancellable::Error(AdapterError::new(
                            AdapterErrorKind::Internal,
                            format!("Failed to deserialize replay result: {}", e),
                        ))
                    });
                }
                Some(Err(e)) => {
                    let kind = if e.is_method_mismatch {
                        AdapterErrorKind::ReplayMethodMismatch
                    } else {
                        AdapterErrorKind::Driver
                    };
                    // Use the original error message so replay output matches the recording exactly.
                    let original_msg = e.recorded_error.unwrap_or(e.message);
                    return Err(Cancellable::Error(AdapterError::new(kind, original_msg)));
                }
                None => {
                    // No matching recorded event found in replay mode.
                    // This can happen when schema data was served from cache during
                    // recording (e.g. populated by an earlier model build step) so no
                    // metadata call was made. Use ReplayDataMissing so callers can
                    // distinguish "recording incomplete" from real adapter errors.
                    return Err(Cancellable::Error(AdapterError::new(
                        AdapterErrorKind::ReplayDataMissing,
                        format!(
                            "No recorded metadata event for method '{}' with caller '{}'. \
                             Recording may be incomplete.",
                            method, caller_id
                        ),
                    )));
                }
            }
        }

        // Not in replay mode - execute the actual implementation
        let start = Instant::now();
        let result = fut.await;
        let duration_ms = start.elapsed().as_millis() as u64;

        // Record if recording is active (with backpressure support)
        if let Some(recorder) = global_recorder() {
            let (result_json, success, error) = match &result {
                Ok(value) => (value.to_recording_json(), true, None),
                Err(Cancellable::Error(e)) => (serde_json::Value::Null, false, Some(e.to_string())),
                Err(Cancellable::Cancelled) => (
                    serde_json::Value::Null,
                    false,
                    Some("Cancelled".to_string()),
                ),
            };

            recorder
                .record_metadata_call(
                    caller_id,
                    method,
                    args,
                    result_json,
                    success,
                    error,
                    duration_ms,
                )
                .await;
        }

        result
    })
}

// -----------------------------------------------------------------------------
// Result serialization traits
// -----------------------------------------------------------------------------

/// Trait for serializing MetadataAdapter result types to JSON for recording.
pub trait MetadataResultSerialize {
    /// Serialize this result to JSON for recording.
    fn to_recording_json(&self) -> serde_json::Value;
}

/// Trait for deserializing MetadataAdapter result types from JSON for replay.
pub trait MetadataResultDeserialize: Sized {
    /// Deserialize this result from JSON for replay.
    fn from_recording_json(
        json: &serde_json::Value,
        adapter_type: AdapterType,
    ) -> Result<Self, String>;
}

// Implementations for common MetadataAdapter result types

impl MetadataResultSerialize for HashMap<String, AdapterResult<Arc<Schema>>> {
    fn to_recording_json(&self) -> serde_json::Value {
        let entries: serde_json::Map<String, serde_json::Value> = self
            .iter()
            .map(|(k, v)| {
                let value = match v {
                    Ok(schema) => {
                        // Serialize Arrow fields using serde
                        let fields: Vec<serde_json::Value> = schema
                            .fields()
                            .iter()
                            .filter_map(|f| serde_json::to_value(f.as_ref()).ok())
                            .collect();
                        serde_json::json!({ "ok": fields })
                    }
                    Err(e) => serde_json::json!({ "error": e.to_string() }),
                };
                (k.clone(), value)
            })
            .collect();
        serde_json::Value::Object(entries)
    }
}

impl MetadataResultDeserialize for HashMap<String, AdapterResult<Arc<Schema>>> {
    fn from_recording_json(
        json: &serde_json::Value,
        _adapter_type: AdapterType,
    ) -> Result<Self, String> {
        let obj = json.as_object().ok_or("Expected object")?;
        let mut result = HashMap::new();

        for (key, value) in obj {
            let schema_result = if let Some(fields) = value.get("ok") {
                let fields_arr = fields.as_array().ok_or("Expected fields array")?;
                let mut arrow_fields = Vec::new();

                for field_json in fields_arr {
                    // Deserialize Arrow Field using serde
                    let field: Field = serde_json::from_value(field_json.clone())
                        .map_err(|e| format!("Failed to deserialize field: {}", e))?;
                    arrow_fields.push(field);
                }

                Ok(Arc::new(Schema::new(arrow_fields)))
            } else if let Some(error) = value.get("error") {
                let error_msg = error.as_str().unwrap_or("Unknown error");
                // Use Driver kind so Display reproduces the original recorded message
                // without adding an "Internal Error:" prefix.
                Err(AdapterError::new(AdapterErrorKind::Driver, error_msg))
            } else {
                return Err("Invalid schema entry".to_string());
            };

            result.insert(key.clone(), schema_result);
        }

        Ok(result)
    }
}

impl MetadataResultSerialize for BTreeMap<String, bool> {
    fn to_recording_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

impl MetadataResultDeserialize for BTreeMap<String, bool> {
    fn from_recording_json(
        json: &serde_json::Value,
        _adapter_type: AdapterType,
    ) -> Result<Self, String> {
        serde_json::from_value(json.clone()).map_err(|e| e.to_string())
    }
}

impl MetadataResultSerialize for BTreeMap<String, Option<i64>> {
    fn to_recording_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

impl MetadataResultDeserialize for BTreeMap<String, Option<i64>> {
    fn from_recording_json(
        json: &serde_json::Value,
        _adapter_type: AdapterType,
    ) -> Result<Self, String> {
        serde_json::from_value(json.clone()).map_err(|e| e.to_string())
    }
}

impl MetadataResultSerialize for BTreeMap<String, MetadataFreshness> {
    fn to_recording_json(&self) -> serde_json::Value {
        let entries: serde_json::Map<String, serde_json::Value> = self
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    serde_json::json!({
                        "last_altered": v.last_altered.to_rfc3339(),
                        "is_view": v.is_view,
                        "object_type": v.object_type,
                    }),
                )
            })
            .collect();
        serde_json::Value::Object(entries)
    }
}

impl MetadataResultDeserialize for BTreeMap<String, MetadataFreshness> {
    fn from_recording_json(
        json: &serde_json::Value,
        _adapter_type: AdapterType,
    ) -> Result<Self, String> {
        let obj = json.as_object().ok_or("Expected object")?;
        let mut result = BTreeMap::new();

        for (key, value) in obj {
            let last_altered_str = value
                .get("last_altered")
                .and_then(|v| v.as_str())
                .ok_or("Missing last_altered")?;
            let last_altered: DateTime<Utc> = last_altered_str
                .parse()
                .map_err(|e| format!("Invalid timestamp: {}", e))?;
            let is_view = value
                .get("is_view")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let object_type = value
                .get("object_type")
                .and_then(|v| v.as_str())
                .map(str::to_string);

            result.insert(
                key.clone(),
                MetadataFreshness {
                    last_altered,
                    is_view,
                    object_type,
                },
            );
        }

        Ok(result)
    }
}

impl MetadataResultSerialize for BTreeMap<CatalogAndSchema, AdapterResult<RelationVec>> {
    fn to_recording_json(&self) -> serde_json::Value {
        let entries: Vec<serde_json::Value> = self
            .iter()
            .map(|(db_schema, result)| {
                let value = match result {
                    Ok(relations) => {
                        let rel_names: Vec<serde_json::Value> = relations
                            .iter()
                            .map(|relation| {
                                serde_json::json!({
                                    "database": relation.database_as_resolved_str().ok(),
                                    "schema": relation.schema_as_resolved_str().ok(),
                                    "identifier": relation.identifier_as_resolved_str().ok(),
                                })
                            })
                            .collect();
                        serde_json::json!({ "ok": rel_names })
                    }
                    Err(e) => serde_json::json!({ "error": e.to_string() }),
                };
                serde_json::json!({
                    "resolved_catalog": db_schema.resolved_catalog,
                    "resolved_schema": db_schema.resolved_schema,
                    "rendered_catalog": db_schema.rendered_catalog,
                    "rendered_schema": db_schema.rendered_schema,
                    "result": value,
                })
            })
            .collect();
        serde_json::Value::Array(entries)
    }
}

/// Rebuilds the relations of a recorded `list_relations_in_parallel` entry from their
/// raw components or legacy `semantic_fqn` strings. The relation type stays unset.
fn relations_from_recorded_fqns(
    ok: &serde_json::Value,
    adapter_type: AdapterType,
) -> Result<RelationVec, String> {
    ok.as_array()
        .ok_or("Expected array of relation FQNs")?
        .iter()
        .map(|fqn| {
            if let Some(fqn) = fqn.as_str() {
                return relation_from_semantic_fqn(fqn, adapter_type);
            }
            let component = |key: &str| -> Result<Option<String>, String> {
                match fqn.get(key) {
                    Some(serde_json::Value::String(value)) => Ok(Some(value.clone())),
                    Some(serde_json::Value::Null) => Ok(None),
                    _ => Err(format!("Expected relation component {key}")),
                }
            };
            do_create_relation(
                adapter_type,
                component("database")?.unwrap_or_default(),
                component("schema")?.unwrap_or_default(),
                component("identifier")?,
                None,
                ResolvedQuoting::trues(),
            )
            .map(Arc::from)
            .map_err(|e| format!("Failed to rebuild recorded relation: {e}"))
        })
        .collect()
}

/// Inverse of [`BaseRelation::semantic_fqn`]: `` `database`.`schema`.`identifier` ``, with the
/// database part absent when empty.
fn relation_from_semantic_fqn(
    fqn: &str,
    adapter_type: AdapterType,
) -> Result<Arc<dyn BaseRelation>, String> {
    let quote = quote_char(adapter_type);
    let inner = fqn
        .strip_prefix(quote)
        .and_then(|rest| rest.strip_suffix(quote))
        .ok_or_else(|| format!("Relation FQN {fqn:?} is not {quote}-quoted"))?;
    let parts: Vec<&str> = inner.split(&format!("{quote}.{quote}")).collect();
    let (database, schema, identifier) = match parts.as_slice() {
        [schema, identifier] => ("", *schema, *identifier),
        [database, schema, identifier] => (*database, *schema, *identifier),
        _ => {
            return Err(format!(
                "Relation FQN {fqn:?} must have 2 or 3 parts, found {}",
                parts.len()
            ));
        }
    };
    let relation = do_create_relation(
        adapter_type,
        database.to_string(),
        schema.to_string(),
        Some(identifier.to_string()),
        None,
        // Recorded FQN is already normalized, so quoting every part reproduces it exactly.
        ResolvedQuoting::trues(),
    )
    .map_err(|e| format!("Failed to rebuild relation from FQN {fqn:?}: {e}"))?;
    Ok(Arc::from(relation))
}

impl MetadataResultDeserialize for BTreeMap<CatalogAndSchema, AdapterResult<RelationVec>> {
    fn from_recording_json(
        json: &serde_json::Value,
        adapter_type: AdapterType,
    ) -> Result<Self, String> {
        let arr = json.as_array().ok_or("Expected array")?;
        let mut result = BTreeMap::new();

        for entry in arr {
            let resolved_catalog = entry
                .get("resolved_catalog")
                .and_then(|v| v.as_str())
                .ok_or("Missing resolved_catalog")?
                .to_string();
            let resolved_schema = entry
                .get("resolved_schema")
                .and_then(|v| v.as_str())
                .ok_or("Missing resolved_schema")?
                .to_string();
            let rendered_catalog = entry
                .get("rendered_catalog")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let rendered_schema = entry
                .get("rendered_schema")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            let db_schema = CatalogAndSchema {
                resolved_catalog,
                resolved_schema,
                rendered_catalog,
                rendered_schema,
            };

            let relations_result = if let Some(res) = entry.get("result") {
                if let Some(ok) = res.get("ok") {
                    Ok(relations_from_recorded_fqns(ok, adapter_type)?)
                } else if let Some(error) = res.get("error") {
                    let error_msg = error.as_str().unwrap_or("Unknown error");
                    Err(AdapterError::new(AdapterErrorKind::Driver, error_msg))
                } else {
                    return Err("Invalid result entry".to_string());
                }
            } else {
                return Err("Missing result field".to_string());
            };

            result.insert(db_schema, relations_result);
        }

        Ok(result)
    }
}

impl MetadataResultSerialize for Vec<(String, AdapterResult<RelationSchemaPair>)> {
    fn to_recording_json(&self) -> serde_json::Value {
        let entries: Vec<serde_json::Value> = self
            .iter()
            .map(|(name, result)| {
                let value = match result {
                    Ok((relation, schema)) => {
                        let fields: Vec<serde_json::Value> = schema
                            .fields()
                            .iter()
                            .map(|f| {
                                serde_json::json!({
                                    "name": f.name(),
                                    "type": format!("{:?}", f.data_type()),
                                    "nullable": f.is_nullable(),
                                })
                            })
                            .collect();
                        serde_json::json!({
                            "ok": {
                                "relation": relation.semantic_fqn(),
                                "schema": fields,
                            }
                        })
                    }
                    Err(e) => serde_json::json!({ "error": e.to_string() }),
                };
                serde_json::json!({
                    "name": name,
                    "result": value,
                })
            })
            .collect();
        serde_json::Value::Array(entries)
    }
}

impl MetadataResultDeserialize for Vec<(String, AdapterResult<RelationSchemaPair>)> {
    fn from_recording_json(
        _json: &serde_json::Value,
        _adapter_type: AdapterType,
    ) -> Result<Self, String> {
        // RelationSchemaPair contains a BaseRelation which cannot be reconstructed
        // without adapter context. For replay, this method should not be called
        // as list_relations_schemas_by_patterns is not commonly used.
        Err("Replay of list_relations_schemas_by_patterns is not supported".to_string())
    }
}

impl MetadataResultSerialize for Vec<UDF> {
    fn to_recording_json(&self) -> serde_json::Value {
        let udfs: Vec<serde_json::Value> = self
            .iter()
            .map(|udf| {
                serde_json::json!({
                    "name": udf.name,
                    "signature": udf.signature,
                    "kind": format!("{:?}", udf.kind),
                    "description": udf.description,
                    "adapter_type": format!("{:?}", udf.adapter_type),
                })
            })
            .collect();
        serde_json::Value::Array(udfs)
    }
}

impl MetadataResultDeserialize for Vec<UDF> {
    fn from_recording_json(
        json: &serde_json::Value,
        _adapter_type: AdapterType,
    ) -> Result<Self, String> {
        use crate::metadata::UDFKind;
        use dbt_adapter_core::AdapterType;

        let arr = json.as_array().ok_or("Expected array")?;
        let mut result = Vec::new();

        for udf_json in arr {
            let name = udf_json
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or("Missing UDF name")?
                .to_string();
            let signature = udf_json
                .get("signature")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let description = udf_json
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let kind_str = udf_json
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("Scalar");
            let adapter_type_str = udf_json
                .get("adapter_type")
                .and_then(|v| v.as_str())
                .unwrap_or("Snowflake");

            let kind = match kind_str {
                "Aggregate" => UDFKind::Aggregate,
                "Table" => UDFKind::Table,
                _ => UDFKind::Scalar,
            };

            let adapter_type = adapter_type_str.parse().unwrap_or(AdapterType::Snowflake);

            result.push(UDF {
                name,
                description,
                signature,
                adapter_type,
                kind,
            });
        }

        Ok(result)
    }
}

impl MetadataResultSerialize for Vec<crate::metadata::ViewDefinition> {
    fn to_recording_json(&self) -> serde_json::Value {
        let entries: Vec<serde_json::Value> = self
            .iter()
            .map(|v| {
                serde_json::json!({
                    "fqn": v.fqn,
                    "definition": v.definition,
                    "dialect": v.dialect.to_string(),
                    "default_catalog": v.default_catalog,
                    "default_schema": v.default_schema,
                })
            })
            .collect();
        serde_json::Value::Array(entries)
    }
}

impl MetadataResultDeserialize for Vec<crate::metadata::ViewDefinition> {
    fn from_recording_json(
        json: &serde_json::Value,
        _adapter_type: AdapterType,
    ) -> Result<Self, String> {
        let arr = json.as_array().ok_or("Expected array")?;
        let mut out = Vec::with_capacity(arr.len());
        for entry in arr {
            let fqn = entry
                .get("fqn")
                .and_then(|v| v.as_str())
                .ok_or("Missing 'fqn'")?
                .to_string();
            let definition = entry
                .get("definition")
                .and_then(|v| v.as_str())
                .ok_or("Missing 'definition'")?
                .to_string();
            let dialect_str = entry
                .get("dialect")
                .and_then(|v| v.as_str())
                .ok_or("Missing 'dialect'")?;
            let dialect: AdapterType = dialect_str
                .parse()
                .map_err(|_| format!("Invalid dialect '{dialect_str}'"))?;
            let default_catalog = entry
                .get("default_catalog")
                .and_then(|v| v.as_str())
                .ok_or("Missing 'default_catalog'")?
                .to_string();
            let default_schema = entry
                .get("default_schema")
                .and_then(|v| v.as_str())
                .ok_or("Missing 'default_schema'")?
                .to_string();
            out.push(crate::metadata::ViewDefinition {
                fqn,
                definition,
                dialect,
                default_catalog,
                default_schema,
            });
        }
        Ok(out)
    }
}

impl MetadataResultSerialize for crate::metadata::ViewDefinitionFetchResult {
    fn to_recording_json(&self) -> serde_json::Value {
        serde_json::json!({
            "definitions": self.definitions.to_recording_json(),
            "unresolvable": self.unresolvable.iter().collect::<Vec<_>>(),
        })
    }
}

impl MetadataResultDeserialize for crate::metadata::ViewDefinitionFetchResult {
    fn from_recording_json(
        json: &serde_json::Value,
        adapter_type: AdapterType,
    ) -> Result<Self, String> {
        if json.is_array() {
            return Ok(Self {
                definitions: <Vec<crate::metadata::ViewDefinition>>::from_recording_json(
                    json,
                    adapter_type,
                )?,
                ..Default::default()
            });
        }

        let definitions = json.get("definitions").ok_or("Missing 'definitions'")?;
        let definitions =
            <Vec<crate::metadata::ViewDefinition>>::from_recording_json(definitions, adapter_type)?;
        let unresolvable = json
            .get("unresolvable")
            .map(|v| {
                serde_json::from_value(v.clone())
                    .map_err(|e| format!("Invalid 'unresolvable': {e}"))
            })
            .transpose()?
            .unwrap_or_default();

        Ok(Self {
            definitions,
            unresolvable,
        })
    }
}

impl MetadataResultSerialize for Vec<(String, String, AdapterResult<()>)> {
    fn to_recording_json(&self) -> serde_json::Value {
        let entries: Vec<serde_json::Value> = self
            .iter()
            .map(|(catalog, schema, result)| {
                let status = match result {
                    Ok(()) => serde_json::json!({ "ok": true }),
                    Err(e) => serde_json::json!({ "error": e.to_string() }),
                };
                serde_json::json!({
                    "catalog": catalog,
                    "schema": schema,
                    "result": status,
                })
            })
            .collect();
        serde_json::Value::Array(entries)
    }
}

impl MetadataResultDeserialize for Vec<(String, String, AdapterResult<()>)> {
    fn from_recording_json(
        json: &serde_json::Value,
        _adapter_type: AdapterType,
    ) -> Result<Self, String> {
        let arr = json.as_array().ok_or("Expected array")?;
        let mut result = Vec::new();

        for entry in arr {
            let catalog = entry
                .get("catalog")
                .and_then(|v| v.as_str())
                .ok_or("Missing catalog")?
                .to_string();
            let schema = entry
                .get("schema")
                .and_then(|v| v.as_str())
                .ok_or("Missing schema")?
                .to_string();

            let op_result = if let Some(res) = entry.get("result") {
                if res.get("ok").is_some() {
                    Ok(())
                } else if let Some(error) = res.get("error") {
                    let error_msg = error.as_str().unwrap_or("Unknown error");
                    Err(AdapterError::new(AdapterErrorKind::Driver, error_msg))
                } else {
                    return Err("Invalid result entry".to_string());
                }
            } else {
                return Err("Missing result field".to_string());
            };

            result.push((catalog, schema, op_result));
        }

        Ok(result)
    }
}

// -----------------------------------------------------------------------------
// Argument builder helpers
// -----------------------------------------------------------------------------

/// Create MetadataCallArgs for list_relations_schemas.
pub fn args_list_relations_schemas(
    unique_id: Option<String>,
    phase: Option<String>,
    relations: impl IntoIterator<Item = impl AsRef<str>>,
) -> MetadataCallArgs {
    MetadataCallArgs::ListRelationsSchemas {
        unique_id,
        phase,
        relations: relations
            .into_iter()
            .map(|r| r.as_ref().to_string())
            .collect(),
    }
}

/// Create MetadataCallArgs for list_relations_in_parallel.
pub fn args_list_relations_in_parallel(
    db_schemas: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
) -> MetadataCallArgs {
    MetadataCallArgs::ListRelationsInParallel {
        db_schemas: db_schemas
            .into_iter()
            .map(|(c, s)| CatalogSchema {
                catalog: c.into(),
                schema: s.into(),
            })
            .collect(),
    }
}

/// Create MetadataCallArgs for freshness.
pub fn args_freshness(
    relations: impl IntoIterator<Item = impl AsRef<str>>,
    warehouse: Option<String>,
) -> MetadataCallArgs {
    MetadataCallArgs::Freshness {
        relations: relations
            .into_iter()
            .map(|r| r.as_ref().to_string())
            .collect(),
        warehouse,
    }
}

/// Create MetadataCallArgs for relation-existence checks.
pub fn args_relations_exist(
    relations: impl IntoIterator<Item = impl AsRef<str>>,
    warehouse: Option<String>,
) -> MetadataCallArgs {
    MetadataCallArgs::RelationsExist {
        relations: relations
            .into_iter()
            .map(|r| r.as_ref().to_string())
            .collect(),
        warehouse,
    }
}

/// Create MetadataCallArgs for freshness checks with source overrides.
pub fn args_freshness_with_overrides(
    relations: impl IntoIterator<Item = impl AsRef<str>>,
    overrides: &BTreeMap<String, FreshnessOverride>,
    warehouse: Option<String>,
) -> MetadataCallArgs {
    MetadataCallArgs::FreshnessWithOverrides {
        relations: relations
            .into_iter()
            .map(|r| r.as_ref().to_string())
            .collect(),
        overrides: overrides
            .iter()
            .map(|(relation, override_)| {
                let kind = match override_ {
                    FreshnessOverride::Query(_) => "query",
                    FreshnessOverride::Field { .. } => "field",
                };
                (relation.clone(), kind.to_string())
            })
            .collect(),
        warehouse,
    }
}

/// Create MetadataCallArgs for schema-wide freshness.
pub fn args_freshness_all_in_schema(
    database: impl Into<String>,
    schema: impl Into<String>,
    relations: impl IntoIterator<Item = impl AsRef<str>>,
    warehouse: Option<String>,
) -> MetadataCallArgs {
    MetadataCallArgs::FreshnessAllInSchema {
        database: database.into(),
        schema: schema.into(),
        relations: relations
            .into_iter()
            .map(|r| r.as_ref().to_string())
            .collect(),
        warehouse,
    }
}

/// Create MetadataCallArgs for fetch_view_definitions.
pub fn args_fetch_view_definitions(
    relations: impl IntoIterator<Item = impl AsRef<str>>,
) -> MetadataCallArgs {
    MetadataCallArgs::FetchViewDefinitions {
        relations: relations
            .into_iter()
            .map(|r| r.as_ref().to_string())
            .collect(),
    }
}

/// Create MetadataCallArgs for stage_last_modified.
pub fn args_stage_last_modified(
    list_statements: impl IntoIterator<Item = impl AsRef<str>>,
) -> MetadataCallArgs {
    MetadataCallArgs::StageLastModified {
        list_statements: list_statements
            .into_iter()
            .map(|s| s.as_ref().to_string())
            .collect(),
    }
}

/// Create MetadataCallArgs for list_user_defined_functions.
pub fn args_list_udfs(catalog_schemas: &BTreeMap<String, BTreeSet<String>>) -> MetadataCallArgs {
    MetadataCallArgs::ListUserDefinedFunctions {
        catalog_schemas: catalog_schemas
            .iter()
            .map(|(c, schemas)| CatalogSchemas {
                catalog: c.clone(),
                schemas: schemas.iter().cloned().collect(),
            })
            .collect(),
    }
}

/// Create MetadataCallArgs for list_relations_schemas_by_patterns.
pub fn args_list_relations_schemas_by_patterns(
    patterns: impl IntoIterator<Item = impl AsRef<str>>,
) -> MetadataCallArgs {
    MetadataCallArgs::ListRelationsSchemasByPatterns {
        patterns: patterns
            .into_iter()
            .map(|p| p.as_ref().to_string())
            .collect(),
    }
}

/// Create MetadataCallArgs for create_schemas_if_not_exists.
pub fn args_create_schemas_if_not_exists(
    catalog_schemas: Vec<(String, String, String)>,
) -> MetadataCallArgs {
    MetadataCallArgs::CreateSchemasIfNotExists { catalog_schemas }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "time-machine-replay")]
    use super::super::{
        EventReplayer, TIME_MACHINE_TEST_LOCK, get_or_init_recording, get_or_init_replayer,
        reset_time_machine_globals,
    };
    use super::*;
    use arrow_schema::{DataType, Field, TimeUnit};
    #[cfg(feature = "time-machine-replay")]
    use dbt_common::cancellation::CancellationToken;
    use dbt_frontend_common::column_resolution::IdentifierCaseSensitivity;
    #[cfg(feature = "time-machine-replay")]
    use dbt_schemas_core::dbt_types::RelationType;

    #[test]
    fn test_schema_result_serialization() {
        let mut map = HashMap::new();
        let schema = Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
        ]);
        let schema = Arc::new(IdentifierCaseSensitivity::CaseInsensitive.apply_to_schema(&schema));
        map.insert("test.schema.table".to_string(), Ok(schema));
        map.insert(
            "test.schema.error".to_string(),
            Err(AdapterError::new(AdapterErrorKind::Internal, "test error")),
        );

        let json = map.to_recording_json();
        assert!(json.is_object());
        let obj = json.as_object().unwrap();
        assert!(obj.contains_key("test.schema.table"));
        assert!(obj.contains_key("test.schema.error"));

        // Check successful entry has schema
        let table_result = &obj["test.schema.table"];
        assert!(table_result.get("ok").is_some());

        let deserialized: HashMap<String, AdapterResult<Arc<Schema>>> =
            HashMap::from_recording_json(&json, AdapterType::Snowflake)
                .expect("schema recording should deserialize");
        assert_eq!(
            IdentifierCaseSensitivity::from_field(
                deserialized["test.schema.table"].as_ref().unwrap().field(0)
            ),
            Some(IdentifierCaseSensitivity::CaseInsensitive)
        );

        // Check error entry
        let error_result = &obj["test.schema.error"];
        assert!(error_result.get("error").is_some());
    }

    #[test]
    fn test_schema_roundtrip_with_complex_types() {
        // Test various Arrow DataTypes that should properly roundtrip
        let mut map: HashMap<String, AdapterResult<Arc<Schema>>> = HashMap::new();
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
            Field::new("balance", DataType::Decimal128(38, 9), true),
            Field::new(
                "created_at",
                DataType::Timestamp(TimeUnit::Microsecond, None),
                true,
            ),
            Field::new(
                "updated_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                true,
            ),
            Field::new("is_active", DataType::Boolean, false),
            Field::new("score", DataType::Float64, true),
            Field::new("date", DataType::Date32, true),
            Field::new(
                "nested",
                DataType::FixedSizeList(
                    Arc::new(Field::new(
                        "item",
                        DataType::Timestamp(TimeUnit::Microsecond, None),
                        true,
                    )),
                    1,
                ),
                true,
            ),
        ]));
        map.insert("test.schema.complex".to_string(), Ok(schema));

        // Serialize to JSON
        let json = map.to_recording_json();

        // Deserialize back
        let deserialized: HashMap<String, AdapterResult<Arc<Schema>>> =
            HashMap::from_recording_json(&json, AdapterType::Snowflake)
                .expect("Failed to deserialize");

        // Verify roundtrip
        assert_eq!(map.len(), deserialized.len());
        let original_schema = map.get("test.schema.complex").unwrap().as_ref().unwrap();
        let result_schema = deserialized
            .get("test.schema.complex")
            .unwrap()
            .as_ref()
            .unwrap();

        // Compare field by field
        assert_eq!(original_schema.fields().len(), result_schema.fields().len());
        for (orig, res) in original_schema.fields().iter().zip(result_schema.fields()) {
            assert_eq!(orig.name(), res.name(), "Field name mismatch");
            assert_eq!(
                orig.data_type(),
                res.data_type(),
                "DataType mismatch for field {}",
                orig.name()
            );
            assert_eq!(orig.is_nullable(), res.is_nullable(), "Nullable mismatch");
        }
    }

    #[test]
    fn list_relations_recording_round_trips_escaped_components() {
        for adapter_type in [
            AdapterType::Snowflake,
            AdapterType::Databricks,
            AdapterType::Bigquery,
            AdapterType::ClickHouse,
        ] {
            for database in ["", "db\".`\\"] {
                let schema = CatalogAndSchema {
                    resolved_catalog: database.to_string(),
                    resolved_schema: "sch\".`\\".to_string(),
                    rendered_catalog: String::new(),
                    rendered_schema: String::new(),
                };
                let relation = Arc::from(
                    do_create_relation(
                        adapter_type,
                        database.to_string(),
                        schema.resolved_schema.clone(),
                        Some("a\"b`.`c\\".to_string()),
                        None,
                        ResolvedQuoting::trues(),
                    )
                    .unwrap(),
                );
                let original: BTreeMap<CatalogAndSchema, AdapterResult<RelationVec>> =
                    BTreeMap::from([(schema.clone(), Ok(vec![relation]))]);
                let json = original.to_recording_json();
                let replayed =
                    BTreeMap::<CatalogAndSchema, AdapterResult<RelationVec>>::from_recording_json(
                        &json,
                        adapter_type,
                    )
                    .unwrap();
                let original = &original[&schema].as_ref().unwrap()[0];
                let replayed = &replayed[&schema].as_ref().unwrap()[0];
                assert_eq!(replayed.database(), original.database());
                assert_eq!(replayed.schema(), original.schema());
                assert_eq!(replayed.identifier(), original.identifier());
                assert_eq!(replayed.semantic_fqn(), original.semantic_fqn());
            }
        }
    }

    #[test]
    fn list_relations_in_parallel_recording_json_yields_relations() {
        // Shape written by `to_recording_json`, as found in a recorded Databricks run.
        let json = serde_json::json!([{
            "resolved_catalog": "rioter_dbt",
            "resolved_schema": "pr_schema",
            "rendered_catalog": "`rioter_dbt`",
            "rendered_schema": "`pr_schema`",
            "result": { "ok": [
                "`rioter_dbt`.`pr_schema`.`seed_table`",
                "`rioter_dbt`.`pr_schema`.`other`",
            ]},
        }, {
            "resolved_catalog": "rioter_dbt",
            "resolved_schema": "empty_schema",
            "rendered_catalog": "`rioter_dbt`",
            "rendered_schema": "`empty_schema`",
            "result": { "ok": [] },
        }, {
            "resolved_catalog": "rioter_dbt",
            "resolved_schema": "denied_schema",
            "rendered_catalog": "`rioter_dbt`",
            "rendered_schema": "`denied_schema`",
            "result": { "error": "permission denied" },
        }]);

        let listed = <BTreeMap<CatalogAndSchema, AdapterResult<RelationVec>>>::from_recording_json(
            &json,
            AdapterType::Databricks,
        )
        .expect("recording should deserialize");

        let fqns_in = |schema: &str| -> Vec<String> {
            let (_, relations) = listed
                .iter()
                .find(|(key, _)| key.resolved_schema == schema)
                .unwrap();
            relations
                .as_ref()
                .unwrap()
                .iter()
                .map(|r| r.semantic_fqn())
                .collect()
        };
        assert_eq!(
            fqns_in("pr_schema"),
            [
                "`rioter_dbt`.`pr_schema`.`seed_table`",
                "`rioter_dbt`.`pr_schema`.`other`"
            ]
        );
        assert!(fqns_in("empty_schema").is_empty());
        assert!(
            listed
                .iter()
                .find(|(key, _)| key.resolved_schema == "denied_schema")
                .unwrap()
                .1
                .is_err()
        );
    }

    #[cfg(feature = "time-machine-replay")]
    #[dbt_runtime::test]
    async fn list_relations_in_parallel_replays_recorded_relations() {
        let _guard = TIME_MACHINE_TEST_LOCK.lock().await;
        let schema = CatalogAndSchema {
            rendered_catalog: "`cat`".to_string(),
            rendered_schema: "`pr_schema`".to_string(),
            resolved_catalog: "cat".to_string(),
            resolved_schema: "pr_schema".to_string(),
        };
        let relation = |name: &str| {
            do_create_relation(
                AdapterType::Databricks,
                "cat".to_string(),
                "pr_schema".to_string(),
                Some(name.to_string()),
                Some(RelationType::Table),
                ResolvedQuoting::default(),
            )
            .unwrap()
        };
        let args = || args_list_relations_in_parallel([("cat", "pr_schema")]);

        reset_time_machine_globals().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let handle = get_or_init_recording(
            dir.path(),
            "databricks",
            "list-relations",
            None,
            CancellationToken::never_cancels(),
        );
        let seed: RelationVec = vec![Arc::from(relation("seed_table"))];
        with_time_machine_metadata_wrapper("global", "list_relations_in_parallel", args(), async {
            Ok(BTreeMap::from([(schema.clone(), Ok(seed))]))
        })
        .await
        .unwrap();
        handle.shutdown().await.unwrap();

        // Replay against an empty live listing: the result can only come from the recording.
        reset_time_machine_globals().await.unwrap();
        get_or_init_replayer(|| Ok(Arc::new(EventReplayer::load(dir.path())?))).unwrap();
        let replayed = with_time_machine_metadata_wrapper(
            "global",
            "list_relations_in_parallel",
            args(),
            async { Ok(BTreeMap::<CatalogAndSchema, AdapterResult<RelationVec>>::new()) },
        )
        .await
        .unwrap();
        reset_time_machine_globals().await.unwrap();

        let replayed_fqns: Vec<String> = replayed[&schema]
            .as_ref()
            .unwrap()
            .iter()
            .map(|r| r.semantic_fqn())
            .collect();
        assert_eq!(replayed_fqns, [relation("seed_table").semantic_fqn()]);
    }

    #[test]
    fn relation_from_semantic_fqn_round_trips_parts() {
        let relation = relation_from_semantic_fqn("`cat`.`sch`.`tbl`", AdapterType::Databricks)
            .expect("3-part FQN parses");
        assert_eq!(relation.database_as_resolved_str().unwrap(), "cat");
        assert_eq!(relation.schema_as_resolved_str().unwrap(), "sch");
        assert_eq!(relation.identifier_as_resolved_str().unwrap(), "tbl");
        assert_eq!(relation.semantic_fqn(), "`cat`.`sch`.`tbl`");
        assert_eq!(relation.relation_type(), None);

        let relation = relation_from_semantic_fqn("\"DB\".\"SCH\".\"TBL\"", AdapterType::Snowflake)
            .expect("snowflake FQN parses");
        assert_eq!(relation.semantic_fqn(), "\"DB\".\"SCH\".\"TBL\"");
    }

    #[test]
    fn relation_from_semantic_fqn_rejects_malformed_input() {
        for fqn in ["cat.sch.tbl", "`tbl`", "`a`.`b`.`c`.`d`", ""] {
            assert!(
                relation_from_semantic_fqn(fqn, AdapterType::Databricks).is_err(),
                "{fqn:?} should be rejected"
            );
        }
    }

    #[test]
    fn test_args_list_relations_schemas() {
        let args = args_list_relations_schemas(
            Some("model.test".to_string()),
            Some("compile".to_string()),
            ["db.schema.table1", "db.schema.table2"],
        );

        match args {
            MetadataCallArgs::ListRelationsSchemas {
                unique_id,
                phase,
                relations,
            } => {
                assert_eq!(unique_id, Some("model.test".to_string()));
                assert_eq!(phase, Some("compile".to_string()));
                assert_eq!(relations.len(), 2);
            }
            _ => panic!("Expected ListRelationsSchemas"),
        }
    }

    #[test]
    fn freshness_object_type_round_trips_and_defaults_to_none() {
        let freshness = BTreeMap::from([(
            "db.s.t".to_string(),
            MetadataFreshness::from_millis(1_000, false)
                .unwrap()
                .with_object_type(Some("BASE TABLE".to_string())),
        )]);
        let json = freshness.to_recording_json();
        let back = BTreeMap::<String, MetadataFreshness>::from_recording_json(
            &json,
            AdapterType::Snowflake,
        )
        .unwrap();
        assert_eq!(back["db.s.t"].object_type.as_deref(), Some("BASE TABLE"));

        let old = serde_json::json!({
            "db.s.t": {"last_altered": "1970-01-01T00:00:01+00:00", "is_view": false}
        });
        let back = BTreeMap::<String, MetadataFreshness>::from_recording_json(
            &old,
            AdapterType::Snowflake,
        )
        .unwrap();
        assert_eq!(back["db.s.t"].object_type, None);
    }

    #[test]
    fn test_args_freshness() {
        let args = args_freshness(
            ["source.a.b", "source.c.d"],
            Some("metadata_warehouse".to_string()),
        );

        match args {
            MetadataCallArgs::Freshness {
                relations,
                warehouse,
            } => {
                assert_eq!(relations.len(), 2);
                assert_eq!(relations[0], "source.a.b");
                assert_eq!(warehouse, Some("metadata_warehouse".to_string()));
            }
            _ => panic!("Expected Freshness"),
        }
    }

    #[test]
    fn test_args_fetch_view_definitions() {
        let args = args_fetch_view_definitions(["a.b.c", "d.e.f"]);
        assert!(matches!(
            args,
            MetadataCallArgs::FetchViewDefinitions { relations } if relations == vec!["a.b.c", "d.e.f"]
        ));
    }

    #[test]
    fn test_view_definition_vec_round_trips_via_recording_json() {
        use crate::metadata::ViewDefinition;
        let original = vec![ViewDefinition {
            fqn: r#""DB"."S"."V""#.to_string(),
            definition: "SELECT 1".to_string(),
            dialect: AdapterType::Snowflake,
            default_catalog: "DB".to_string(),
            default_schema: "S".to_string(),
        }];
        let json = original.to_recording_json();
        let restored =
            <Vec<ViewDefinition>>::from_recording_json(&json, AdapterType::Snowflake).expect("ok");
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].fqn, original[0].fqn);
        assert_eq!(restored[0].definition, original[0].definition);
        assert_eq!(restored[0].dialect, original[0].dialect);
        assert_eq!(restored[0].default_catalog, original[0].default_catalog);
        assert_eq!(restored[0].default_schema, original[0].default_schema);
    }

    #[test]
    fn test_view_definition_fetch_result_round_trips_unresolvable() {
        use crate::metadata::{ViewDefinition, ViewDefinitionFetchResult};
        let original = ViewDefinitionFetchResult {
            definitions: vec![ViewDefinition {
                fqn: r#""DB"."S"."V""#.to_string(),
                definition: "SELECT 1".to_string(),
                dialect: AdapterType::Snowflake,
                default_catalog: "DB".to_string(),
                default_schema: "S".to_string(),
            }],
            unresolvable: BTreeSet::from([r#""DB"."S"."SECURE_VIEW""#.to_string()]),
        };

        let json = original.to_recording_json();
        let restored =
            ViewDefinitionFetchResult::from_recording_json(&json, AdapterType::Snowflake)
                .expect("ok");

        assert_eq!(restored.definitions.len(), 1);
        assert_eq!(restored.definitions[0].fqn, original.definitions[0].fqn);
        assert_eq!(restored.unresolvable, original.unresolvable);
    }
}
