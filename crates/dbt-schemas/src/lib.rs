// Lets the derives of `dbt-proc-macros` name this crate by the same path here and in the crates
// that depend on it.
extern crate self as dbt_schemas;

// `DbtProfile::adapters` is a public `IndexMap`, so downstream crates need to be
// able to name it to construct a profile without taking an `indexmap` dependency
// of their own.
pub use indexmap::IndexMap;

pub mod dbt_utils;
pub mod jinja_node;
pub mod man;
pub mod materialization_resolver;
pub mod state;
pub mod stats;
pub mod yml_view;

pub mod schemas {
    pub mod common;
    pub mod data_tests;
    pub mod dbt_catalogs;
    pub mod dbt_catalogs_deprecated;
    pub mod dbt_column;
    pub mod serialization_utils;

    pub use dbt_catalogs::TableFormat;
    pub use dbt_catalogs_deprecated::{
        DeprecatedAdapterPropsView, DeprecatedCatalogSpecView, DeprecatedDatabricksUnityPropsView,
        DeprecatedDbtCatalogsView, DeprecatedFileFormat, DeprecatedSerializationPolicy,
        DeprecatedSnowflakeBuiltInPropsView, DeprecatedSnowflakeRestPropsView,
        DeprecatedTargetFileSize, DeprecatedWriteIntegrationView, deprecated_validate_catalogs,
    };
    pub mod macros;
    mod prev_state;
    pub mod profiles;
    pub mod ref_and_source;
    pub mod relations;
    mod run_results;
    pub mod selection_override;
    pub mod selectors;
    pub mod serde;
    mod sources;
    mod yaml_count;
    pub use prev_state::{
        ModificationType, OnManifestLoadFailure, StateArtifacts, config_excluded_keys,
    };
    pub use run_results::{
        BatchResults, ContextRunResult, DbtCommandExecutionArtifacts, InvocationFacts,
        MetadataFlags, Preview, RunResultOutput, RunResultsArgs, RunResultsArtifact,
        RunResultsMetadata, TimingInfo,
    };

    pub mod nodes;
    pub use nodes::{
        AbsorbedOverload, AdapterAttr, CommonAttributes, DbtAnalysis, DbtAnalysisAttr, DbtCheck,
        DbtCheckAttr, DbtExposure, DbtExposureAttr, DbtFunction, DbtFunctionAttr, DbtModel,
        DbtModelAttr, DbtSeed, DbtSeedAttr, DbtSnapshot, DbtSnapshotAttr, DbtSource, DbtSourceAttr,
        DbtTest, DbtTestAttr, DbtUnitTest, DbtUnitTestAttr, InjectedNode, InjectedNodeType,
        InternalDbtNode, InternalDbtNodeAttributes, InternalDbtNodeWrapper, IntrospectionKind,
        NodeBaseAttributes, NodePathKind, Nodes, TestMetadata, TimeSpine, TimeSpinePrimaryColumn,
        deserialize_empty_string_as_none, serialize_none_as_empty_string,
    };

    pub use properties::ExposureType;
    pub use sources::{FreshnessResultsArtifact, FreshnessResultsMetadata, FreshnessResultsNode};

    pub mod freshness_node;
    pub use freshness_node::{FreshnessNodeRef, is_freshness_node};
    pub mod legacy_catalog {
        mod catalog;
        pub use catalog::CatalogNodeStats;
        pub use catalog::CatalogTable;
        pub use catalog::ColumnMetadata;
        pub use catalog::DbtCatalog;
        pub use catalog::TableMetadata;
        pub use catalog::build_catalog;
    }
    pub mod manifest {
        mod bigquery_partition;
        mod defer_relation;
        mod group;
        #[allow(clippy::module_inception)]
        mod manifest;
        mod manifest_nodes;
        pub mod metric;
        mod operation;
        pub mod saved_query;
        pub mod semantic_model;

        // Versioned manifest modules
        pub mod v10;
        pub mod v11;
        pub mod v12;

        pub mod common;
        pub use bigquery_partition::{
            BigqueryPartitionConfig, BigqueryPartitionConfigInner, GrantAccessToTarget, Range,
            RangeConfig, TimeConfig,
        };
        pub use defer_relation::{
            DeferRelation, defer_relation_for_model, defer_relation_for_seed,
            defer_relation_for_snapshot,
        };
        pub use group::ManifestGroup;
        pub use manifest::{
            BaseMetadata, DbtManifest, DbtNode, ManifestMetadata, build_manifest,
            nodes_from_dbt_manifest,
        };
        pub use manifest_nodes::{
            ManifestCheck, ManifestDataTest, ManifestExposure, ManifestFunction, ManifestMacro,
            ManifestMetric, ManifestModel, ManifestModelConfig, ManifestSavedQuery, ManifestSeed,
            ManifestSeedConfig, ManifestSemanticModel, ManifestSnapshot, ManifestSnapshotConfig,
            ManifestSource, ManifestUnitTest,
        };
        pub use metric::DbtMetric;
        pub use operation::DbtOperation;
        pub use saved_query::{DbtSavedQuery, DbtSavedQueryAttr};
        pub use semantic_model::DbtSemanticModel;
        pub use v10::DbtManifestV10;
        pub use v11::DbtManifestV11;
        pub use v12::DbtManifestV12;
    }

    pub mod semantic_layer {
        pub mod metric;
        pub mod project_configuration;
        pub mod saved_query;
        pub mod semantic_manifest;
        pub mod semantic_model;
    }
    pub mod project {
        mod config_tree;
        mod dbt_project;
        pub(crate) mod configs {
            pub mod analysis_config;
            pub mod check_config;
            pub mod config_eq;
            pub mod config_keys;
            pub mod config_merge;
            pub mod config_merge_tests;
            pub mod config_traits;
            pub mod data_test_config;
            pub mod experimental_node_config;
            pub mod exposure_config;
            pub mod function_config;
            pub mod lazy_default;
            pub mod metric_config;
            pub mod model_config;
            pub mod saved_query_config;
            pub mod seed_config;
            pub mod semantic_model_config;
            pub mod skill_config;
            pub mod snapshot_config;
            pub mod source_config;
            pub mod state_config;
            pub mod unit_test_config;
            pub mod warehouse_config;
            #[cfg(test)]
            pub mod warehouse_config_test_support;
            pub mod warehouse_scope;
        }

        pub use config_tree::{
            DbtProjectConfig, InlineConfigAliasing, NodeLayers, ProjectConfigResolver,
            ResolvedNode, RootProjectConfigs, authored_quoting_per_adapter,
            build_root_project_configs, disallow_plus_prefix_from_flags, init_project_config,
            recur_build_dbt_project_config, strip_resource_paths_from_ref_path,
        };
        pub use configs::analysis_config::{
            AnalysesConfig, ProjectAnalysisConfig, ResolvedAnalysesConfig,
        };
        pub use configs::check_config::{
            CheckConfig, DEFAULT_CHECK_SEVERITY, InfoSchemaConfig, ProjectCheckConfig,
            ResolvedCheckConfig, SUPPORTED_INFO_SCHEMA_VERSIONS, SelectionFilterOn,
        };
        pub use configs::config_eq::same_warehouse_config;
        pub use configs::config_keys::ConfigKeys;
        pub use configs::config_merge::{DefaultTo, Packages, Tags, TblProperties};
        pub use configs::config_traits::{ResolvableConfig, ResolvedConfig, TypedRecursiveConfig};
        pub use configs::data_test_config::{
            DEFAULT_DATA_TEST_ERROR_IF, DEFAULT_DATA_TEST_FAIL_CALC, DEFAULT_DATA_TEST_SEVERITY,
            DEFAULT_DATA_TEST_WARN_IF, DataTestConfig, ProjectDataTestConfig,
            ResolvedDataTestConfig,
        };
        pub use configs::experimental_node_config::{
            ExperimentalNodeConfig, ResolvedExperimentalNodeConfig,
        };
        pub use configs::exposure_config::{
            ExposureConfig, ProjectExposureConfig, ResolvedExposureConfig,
        };
        pub use configs::function_config::{
            FunctionConfig, FunctionKind, ProjectFunctionConfig, ResolvedFunctionConfig, Volatility,
        };
        pub use configs::metric_config::{
            MetricConfig, ProjectMetricConfigs, ResolvedMetricConfig,
        };
        pub use configs::model_config::{
            LatestVersionPointer, ModelConfig, ProjectModelConfig, ResolvedModelConfig,
        };
        pub use configs::saved_query_config::{
            ExportConfigExportAs, ResolvedSavedQueryConfig, SavedQueryCache, SavedQueryConfig,
        };
        pub use configs::seed_config::{ProjectSeedConfig, ResolvedSeedConfig, SeedConfig};
        pub use configs::semantic_model_config::{
            ProjectSemanticModelConfig, ResolvedSemanticModelConfig, SemanticModelConfig,
        };
        pub use configs::skill_config::{ProjectSkillConfig, ResolvedSkillConfig, SkillConfig};
        pub use configs::snapshot_config::{
            ProjectSnapshotConfig, ResolvedSnapshotConfig, SnapshotConfig, SnapshotMetaColumnNames,
        };
        pub use configs::source_config::{ProjectSourceConfig, ResolvedSourceConfig, SourceConfig};
        pub use configs::state_config::{
            DataTestState, ModelFreshness, ModelState, SeedState, StatePreClone,
        };
        pub use configs::unit_test_config::{
            ProjectUnitTestConfig, ResolvedUnitTestConfig, UnitTestConfig,
        };
        pub use configs::warehouse_config::{
            LazyWarehouseSpecificNodeConfig, WarehouseSpecificNodeConfig,
        };
        pub use configs::warehouse_scope::{
            KeyStatus, WarningEmission, project_surface_key_status, resolved_surface_key_status,
            warn_and_strip_deprecated_warehouse_keys,
        };
        pub use dbt_project::{
            AdapterProjectConfig, DEFAULT_SKILL_PATH, DbtProject, DbtProjectNameOnly,
            DbtProjectSimplified, ProjectDbtCloudConfig, QueryComment,
        };
    }

    pub mod properties {
        mod analysis_properties;
        mod check_properties;
        mod data_test_properties;
        mod exposure_properties;
        mod function_properties;
        pub mod metrics_properties;
        pub mod model_properties;
        #[allow(clippy::module_inception)]
        mod properties;
        mod saved_queries_properties;
        mod seed_properties;
        mod snapshot_properties;
        mod source_properties;
        mod unit_test_properties;

        pub use crate::schemas::common::ModelConstraint;
        pub use crate::schemas::project::{
            DataTestState, FunctionKind, ModelFreshness, ModelState, SeedState, StatePreClone,
            Volatility,
        };
        pub use analysis_properties::AnalysesProperties;
        pub use check_properties::CheckProperties;
        pub use data_test_properties::DataTestProperties;
        pub use exposure_properties::{ExposureProperties, ExposureType};
        pub use function_properties::{
            FUNCTION_LANGUAGE_JAVASCRIPT, FUNCTION_LANGUAGE_PYTHON, FUNCTION_LANGUAGE_SQL,
            FunctionArgument, FunctionOverload, FunctionProperties, FunctionReturnType,
            is_any_type,
        };
        pub use metrics_properties::MetricsProperties;
        pub use model_properties::ModelProperties;
        pub use model_properties::Versions;
        pub use properties::GroupConfig;
        pub use properties::GroupProperties;
        pub use properties::MacrosProperties;
        pub use properties::{DbtPropertiesFile, GetConfig, MinimalSchemaValue, MinimalTableValue};
        pub use saved_queries_properties::SavedQueriesProperties;
        pub use seed_properties::SeedProperties;
        pub use snapshot_properties::SnapshotProperties;
        pub use source_properties::{SourceProperties, Tables, TablesConfig};
        pub use unit_test_properties::{UnitTestOverrides, UnitTestProperties};
    }

    // TODO: When dbt-schemas dependency on dbt-common is removed, we should move this to dbt_schemas
    pub use dbt_telemetry as telemetry;
}
