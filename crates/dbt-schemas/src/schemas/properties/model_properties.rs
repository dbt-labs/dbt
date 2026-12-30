use crate::schemas::common::DimensionValidityParams;
use crate::schemas::common::{ModelConstraint, semantic_layer::SemanticLayerElementConfig};
use crate::schemas::data_tests::DataTests;
use crate::schemas::dbt_column::ColumnProperties;
use crate::schemas::dbt_column::ColumnPropertiesDimensionType;
use crate::schemas::dbt_column::ColumnPropertiesEntityType;
use crate::schemas::dbt_column::Granularity;
use crate::schemas::project::ModelConfig;
use crate::schemas::project::ResolvableConfig;
use crate::schemas::project::SemanticModelConfig;
use crate::schemas::project::configs::config_merge::DefaultTo;
use crate::schemas::project::configs::semantic_model_config::ResolvedSemanticModelConfig;
use crate::schemas::properties::MetricsProperties;
use crate::schemas::properties::properties::GetConfig;
use crate::schemas::serde::FloatOrString;
use dbt_common::io_args::StaticAnalysisOffReason;
use dbt_yaml::{DbtSchema, Verbatim};
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;
use std::collections::HashMap;

// Type alias for clarity
type YmlValue = dbt_yaml::Value;

#[skip_serializing_none]
#[derive(Default, Deserialize, Serialize, Debug, Clone, DbtSchema)]
pub struct ModelProperties {
    pub columns: Option<Vec<ColumnProperties>>,
    pub config: Option<ModelConfig>,
    pub constraints: Option<Vec<ModelConstraint>>,
    pub data_tests: Option<Vec<DataTests>>,
    pub deprecation_date: Option<String>,
    pub description: Option<String>,
    pub identifier: Option<String>,
    pub latest_version: Option<FloatOrString>,
    pub name: String,
    #[serde(skip_deserializing, default)]
    pub static_analysis_off_reason: Option<StaticAnalysisOffReason>,
    pub tests: Option<Vec<DataTests>>,
    pub time_spine: Option<ModelPropertiesTimeSpine>,
    pub versions: Option<Vec<Versions>>,

    pub semantic_model: Option<ModelPropertiesSemanticModelConfig>,
    pub agg_time_dimension: Option<String>,
    pub metrics: Option<Vec<MetricsProperties>>,
    pub derived_semantics: Option<DerivedSemantics>,
    pub primary_entity: Option<String>,
}

#[derive(Deserialize, Serialize, Debug, Clone, DbtSchema, Default)]
pub struct ModelPropertiesSemanticModelConfig {
    pub enabled: bool,
    pub name: Option<String>,
    pub group: Option<String>,
    pub config: Option<SemanticLayerElementConfig>,
}

impl ResolvableConfig<SemanticModelConfig> for ModelPropertiesSemanticModelConfig {
    type Resolved = ResolvedSemanticModelConfig;
    type PackageDefaults = ();
    type ResolveDefaults = ();

    fn get_enabled_with_default(&self) -> bool {
        self.enabled
    }

    fn disable(&mut self) {
        self.enabled = false;
    }

    fn apply_package_defaults(&mut self, _: ()) {}

    fn finalize(self) -> ResolvedSemanticModelConfig {
        unreachable!("ModelPropertiesSemanticModelConfig is never finalized directly")
    }

    fn default_to(&mut self, parent: &SemanticModelConfig) {
        DefaultTo::inherit_from(&mut self.group, &parent.group);
    }
}

impl ModelProperties {
    pub fn empty(name: String) -> Self {
        Self {
            name,
            columns: None,
            config: None,
            constraints: None,
            data_tests: None,
            deprecation_date: None,
            description: None,
            identifier: None,
            latest_version: None,
            static_analysis_off_reason: None,
            tests: None,
            time_spine: None,
            versions: None,
            semantic_model: None,
            agg_time_dimension: None,
            metrics: None,
            derived_semantics: None,
            primary_entity: None,
        }
    }
}

impl GetConfig<ModelConfig> for ModelProperties {
    fn get_config(&self) -> Option<&ModelConfig> {
        self.config.as_ref()
    }
}

#[skip_serializing_none]
#[derive(Deserialize, Serialize, Debug, Clone, DbtSchema)]
pub struct ModelPropertiesTimeSpine {
    pub custom_granularities: Option<Vec<TimeSpineCustomGranularity>>,
    pub standard_granularity_column: String,
}

#[skip_serializing_none]
#[derive(Deserialize, Serialize, Debug, Clone, DbtSchema)]
pub struct TimeSpineCustomGranularity {
    pub column_name: Option<String>,
    pub name: String,
}

// derived_semantics properties nested in models
#[derive(Deserialize, Serialize, Debug, Clone, DbtSchema, PartialEq, Eq)]
pub struct DerivedSemantics {
    pub dimensions: Option<Vec<DerivedDimension>>,
    pub entities: Option<Vec<DerivedEntity>>,
}

impl Default for DerivedSemantics {
    fn default() -> Self {
        Self {
            dimensions: Some(vec![]),
            entities: Some(vec![]),
        }
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, DbtSchema, PartialEq, Eq)]
pub struct DerivedDimension {
    pub name: String,
    pub expr: String,
    #[serde(rename = "type")]
    pub type_: ColumnPropertiesDimensionType,
    pub granularity: Option<Granularity>,
    pub is_partition: Option<bool>,
    pub label: Option<String>,
    pub description: Option<String>,
    pub config: Option<SemanticLayerElementConfig>,
    pub validity_params: Option<DimensionValidityParams>,
}

#[derive(Deserialize, Serialize, Debug, Clone, DbtSchema, PartialEq, Eq)]
pub struct DerivedEntity {
    pub name: String,
    pub expr: String,
    #[serde(rename = "type")]
    pub type_: ColumnPropertiesEntityType,
    pub description: Option<String>,
    pub label: Option<String>,
    pub config: Option<SemanticLayerElementConfig>,
}

#[skip_serializing_none]
#[derive(Deserialize, Serialize, Debug, Clone, DbtSchema)]
pub struct Versions {
    pub v: YmlValue,
    pub deprecation_date: Option<String>,
    pub defined_in: Option<String>,
    pub description: Option<String>,
    pub access: Option<String>,
    pub config: Verbatim<Option<dbt_yaml::Value>>,
    pub constraints: Option<Vec<ModelConstraint>>,
    pub data_tests: Option<Vec<DataTests>>,
    pub tests: Option<Vec<DataTests>>,
    // NOTE: this doc comment is surfaced as the JSON Schema `description` (editor hover text), so
    // keep it user-facing. Implementation rationale goes in the plain comment below.
    /// Columns for this version. Each entry is either a column definition or the single optional
    /// `include`/`exclude` directive controlling which model-level columns this version inherits.
    /// When no directive is given, every model-level column is inherited.
    //
    // Deliberately a normal field -- neither `skip_deserializing` nor `Verbatim` -- so that
    // `into_typed_with_jinja` walks it and renders `description: '{{ doc(...) }}'` on a version
    // column exactly like it does on a model-level column (dbt-labs/fs#13334). Moving it back
    // into `__additional_properties__` would silently reintroduce that bug.
    #[serde(default)]
    pub columns: Option<Vec<crate::schemas::dbt_column::VersionColumnProperties>>,
    pub __additional_properties__: Verbatim<HashMap<String, YmlValue>>,
}

impl Versions {
    pub fn get_version(&self) -> Option<String> {
        match &self.v {
            dbt_yaml::Value::String(s, _) => Some(s.to_string()),
            dbt_yaml::Value::Number(n, _) => Some(n.to_string()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbt_yaml;

    // Regression (dbt-labs/fs#13334): `columns:` inside a version block must deserialize into the
    // typed `Versions::columns` field, NOT into the `Verbatim` `__additional_properties__` bag.
    // Only the typed field is walked by `into_typed_with_jinja`, which is what renders
    // `description: '{{ doc(...) }}'` on a version column.
    #[test]
    fn test_versions_columns_deserialize_into_typed_field() {
        let yaml = "v: 2\ncolumns:\n  - name: id\n    description: primary key\n  - include: all\n    exclude:\n      - dropped\n";
        let value: dbt_yaml::Value = dbt_yaml::from_str(yaml).unwrap();
        // Use into_typed (the same path as into_typed_with_jinja) so dbt_yaml's
        // dunder-flatten mechanism is active.
        let versions: Versions = value
            .into_typed::<Versions, _, _>(
                |_, _, _| {},
                |_| -> Result<
                    Option<dbt_yaml::Value>,
                    Box<dyn std::error::Error + 'static + Send + Sync>,
                > { Ok(None) },
            )
            .unwrap();

        assert!(
            !versions.__additional_properties__.contains_key("columns"),
            "`columns` must not fall through to the Verbatim __additional_properties__ catch-all; \
             values there are never Jinja-rendered (fs#13334)"
        );

        let columns = versions
            .columns
            .as_deref()
            .expect("`columns` must populate the typed Versions::columns field");
        assert_eq!(columns.len(), 2, "both entries must be preserved");
        assert_eq!(columns[0].name.as_deref(), Some("id"));
        assert_eq!(columns[0].description.as_deref(), Some("primary key"));
        // The include/exclude directive entry has no `name`.
        assert!(columns[1].name.is_none());
        assert_eq!(
            columns[1].exclude.as_deref(),
            Some(["dropped".to_string()].as_slice())
        );
    }

    // Regression: the generated JSON Schema for Versions must expose `columns` as a named
    // array property so YAML language servers do not reject `columns: [...]` with
    // "Incorrect type. Expected 'object'".
    #[test]
    fn test_versions_schema_has_columns_as_array_property() {
        use crate::man::deny_additional_properties_in_root;
        use schemars::r#gen::SchemaSettings;

        let generator = SchemaSettings::draft07().into_generator();
        let mut root =
            generator.into_root_schema_for::<crate::schemas::properties::DbtPropertiesFile>();
        deny_additional_properties_in_root(&mut root);

        let schema_json = serde_json::to_value(&root).unwrap();
        let versions_def = &schema_json["definitions"]["Versions"];
        let columns_schema = &versions_def["properties"]["columns"];

        assert!(
            !columns_schema.is_null(),
            "`columns` must be a named property in the Versions schema definition"
        );

        let type_field = &columns_schema["type"];
        let is_array = type_field == "array"
            || type_field
                .as_array()
                .map(|arr| arr.iter().any(|v| v == "array"))
                .unwrap_or(false);
        assert!(
            is_array,
            "`columns` property must have type 'array' (got {type_field})"
        );
    }
}
