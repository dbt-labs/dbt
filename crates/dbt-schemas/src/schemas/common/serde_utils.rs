//! Serde helpers for the types of `common`.

use serde::{Deserialize, Deserializer};

use super::{DocsConfig, ModelConstraint, YmlValue};

/// Serialize a `DocsConfig` always including `node_color` as an explicit null when absent.
/// dbt-core writes manifests with omit_none=False, so node_color must be present.
pub fn serialize_docs_with_nulls<S>(docs: &DocsConfig, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::ser::SerializeMap;
    let mut map = serializer.serialize_map(Some(2))?;
    map.serialize_entry("show", &docs.show)?;
    map.serialize_entry("node_color", &docs.node_color)?;
    map.end()
}

/// Serialize an `Option<DocsConfig>` — `None` becomes the default docs object with
/// explicit nulls; `Some(v)` also serializes with explicit nulls.
pub fn serialize_option_docs_with_nulls<S>(
    docs: &Option<DocsConfig>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let docs = docs.as_ref().cloned().unwrap_or_default();
    serialize_docs_with_nulls(&docs, serializer)
}

/// Accepts the mapping-valued `constraints` dbt-core tolerates. dbt-core declares no
/// `constraints` on its `ModelConfig`, so the value lands in the untyped `_extra` dict and never
/// reaches `node.constraints`: a mapping produces no constraint and no DDL. Dropping it matches
/// that outcome, and the authored value still survives in `unrendered_config`.
pub fn model_constraints_or_map<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<ModelConstraint>>, D::Error>
where
    D: Deserializer<'de>,
{
    let value: Option<YmlValue> = Option::deserialize(deserializer)?;
    match value {
        None | Some(YmlValue::Null(_)) => Ok(None),
        // A mapping is not a constraint list on either engine; accept and drop it.
        Some(YmlValue::Mapping(_, _)) => Ok(None),
        Some(other) => Vec::<ModelConstraint>::deserialize(other)
            .map(Some)
            .map_err(|e| serde::de::Error::custom(e.to_string())),
    }
}
