//! Configuration shared by the elements of the semantic layer.

use dbt_yaml::DbtSchema;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize, Clone, Eq, PartialEq, DbtSchema)]
pub struct SemanticLayerElementConfig {
    #[serde(
        default,
        serialize_with = "crate::schemas::serde::serialize_none_as_empty_map",
        deserialize_with = "crate::schemas::serde::deserialize_empty_map_as_none"
    )]
    pub meta: Option<IndexMap<String, dbt_yaml::Value>>,
}
