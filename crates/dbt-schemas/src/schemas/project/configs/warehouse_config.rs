use dbt_adapter_core::AdapterType;
use dbt_proc_macros::{DefaultTo, WarehouseScope};
use dbt_yaml::DbtSchema;
use serde::{Deserialize, Serialize};
// Type aliases for clarity
type YmlValue = dbt_yaml::Value;
use indexmap::IndexMap;
use serde_with::skip_serializing_none;
use std::collections::BTreeMap;
use std::sync::LazyLock;

use dbt_common::ErrorCode;
use dbt_common::serde_utils::Omissible;
use dbt_common::tracing::dbt_emit::emit_error_log_message;

use crate::schemas::common::{ClusterConfig, Schedule};
use crate::schemas::common::{PartitionConfig, RowFilterConfig};
use crate::schemas::manifest::GrantAccessToTarget;
use crate::schemas::project::configs::config_merge::{DefaultTo, ReplaceIfNone, TblProperties};
use crate::schemas::project::configs::lazy_default::{LazyDefault, SharedDefault};
use crate::schemas::project::{ResolvableConfig, ResolvedConfig};
use crate::schemas::serde::PartitionsConfig;
use crate::schemas::serde::QueryTag;
use crate::schemas::serde::RefreshableConfig;
use crate::schemas::serde::StringOrArrayOfStrings;
use crate::schemas::serde::{
    IndexesConfig, PrimaryKeyConfig, StringOrInteger, bool_or_string_bool, f64_or_string_f64,
    hours_to_expiration_or_string_omissible, u64_or_string_u64,
};

/// This configuration is a superset of all warehouse specific configurations
/// that users can set
// `#[warehouse(...)]` is required on every field and generates the resource applicability table.
#[skip_serializing_none]
#[derive(
    Debug, Clone, Serialize, Deserialize, Default, PartialEq, DbtSchema, DefaultTo, WarehouseScope,
)]
// Clippy mistakes repeated variants across groups for duplicated attributes.
#[allow(clippy::duplicated_attributes)]
#[warehouse(
    group(all_nodes, Model, Seed, Snapshot, Source, Test, UnitTest),
    group(materializing, Model, Seed, Snapshot, Test, UnitTest)
)]
pub struct WarehouseSpecificNodeConfig {
    // Shared
    #[warehouse(valid(all_nodes))]
    pub partition_by: Option<PartitionConfig>,
    #[warehouse(valid(all_nodes))]
    pub cluster_by: Option<ClusterConfig>,
    #[warehouse(valid(materializing))]
    pub adapter_properties: Option<BTreeMap<String, YmlValue>>,

    // BigQuery
    #[warehouse(valid(Function, Model, Test))]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "hours_to_expiration_or_string_omissible",
        skip_serializing_if = "Omissible::is_omitted"
    )]
    #[warehouse(valid(all_nodes))]
    pub hours_to_expiration: Omissible<Option<StringOrInteger>>,
    #[serde(default, deserialize_with = "u64_or_string_u64")]
    #[warehouse(valid(all_nodes))]
    pub job_execution_timeout_seconds: Option<u64>,
    #[warehouse(valid(all_nodes))]
    pub reservation: Option<String>,
    #[warehouse(valid(all_nodes))]
    pub labels: Option<IndexMap<String, String>>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(all_nodes))]
    pub labels_from_meta: Option<bool>,
    #[warehouse(valid(all_nodes))]
    pub kms_key_name: Option<String>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(all_nodes))]
    pub require_partition_filter: Option<bool>,
    #[serde(default, deserialize_with = "u64_or_string_u64")]
    #[warehouse(valid(all_nodes))]
    pub partition_expiration_days: Option<u64>,
    #[warehouse(valid(all_nodes))]
    pub grant_access_to: Option<Vec<GrantAccessToTarget>>,
    #[warehouse(valid(all_nodes))]
    pub partitions: Option<PartitionsConfig>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(all_nodes))]
    pub enable_refresh: Option<bool>,
    #[serde(default, deserialize_with = "f64_or_string_f64")]
    #[warehouse(valid(all_nodes))]
    pub refresh_interval_minutes: Option<f64>,
    #[warehouse(valid(Model, Seed, Snapshot))]
    pub resource_tags: Option<IndexMap<String, String>>,
    #[warehouse(valid(all_nodes))]
    pub max_staleness: Option<String>,
    #[warehouse(valid(Model))]
    pub jar_file_uri: Option<String>,
    #[warehouse(valid(Model))]
    pub timeout: Option<u64>,
    #[warehouse(valid(Model))]
    pub batch_id: Option<String>,
    #[warehouse(valid(Model))]
    pub dataproc_cluster_name: Option<String>,
    #[serde(default, deserialize_with = "u64_or_string_u64")]
    #[warehouse(valid(Model))]
    pub notebook_template_id: Option<u64>,
    #[warehouse(valid(Model))]
    pub intermediate_format: Option<String>,
    #[warehouse(valid(Model))]
    pub enable_list_inference: Option<bool>,
    #[warehouse(valid(Model))]
    pub storage_uri: Option<String>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(Model, Seed, Snapshot))]
    pub enable_change_history: Option<bool>,
    #[warehouse(valid(Model))]
    pub copy_materialization: Option<String>,

    // Used by both Databricks and Bigquery
    #[warehouse(valid(all_nodes))]
    pub file_format: Option<String>,

    // Databricks
    #[warehouse(valid(all_nodes))]
    pub catalog_name: Option<String>,
    #[warehouse(valid(all_nodes))]
    pub location_root: Option<String>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(Model))]
    pub use_uniform: Option<bool>,
    #[warehouse(valid(all_nodes))]
    pub tblproperties: Option<TblProperties>,
    // this config is introduced here https://github.com/databricks/dbt-databricks/pull/823
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(all_nodes))]
    pub include_full_name_in_path: Option<bool>,
    #[warehouse(valid(all_nodes))]
    pub liquid_clustered_by: Option<StringOrArrayOfStrings>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(all_nodes))]
    pub auto_liquid_cluster: Option<bool>,
    #[warehouse(valid(Model, Snapshot))]
    pub zorder: Option<StringOrArrayOfStrings>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(Model, Snapshot))]
    pub skip_optimize: Option<bool>,
    #[warehouse(valid(all_nodes))]
    pub clustered_by: Option<StringOrArrayOfStrings>,
    #[warehouse(valid(all_nodes))]
    pub buckets: Option<i64>,
    #[warehouse(valid(all_nodes))]
    pub catalog: Option<String>,
    #[warehouse(valid(all_nodes))]
    pub databricks_tags: Option<IndexMap<String, YmlValue>>,
    #[warehouse(valid(materializing))]
    pub query_tags: Option<String>,
    #[warehouse(valid(all_nodes))]
    pub compression: Option<String>,
    #[warehouse(valid(all_nodes))]
    pub databricks_compute: Option<String>,
    #[warehouse(valid(all_nodes))]
    pub target_alias: Option<String>,
    #[warehouse(valid(all_nodes))]
    pub source_alias: Option<String>,
    #[warehouse(valid(all_nodes))]
    pub matched_condition: Option<String>,
    #[warehouse(valid(all_nodes))]
    pub not_matched_condition: Option<String>,
    #[warehouse(valid(all_nodes))]
    pub not_matched_by_source_condition: Option<String>,
    #[warehouse(valid(all_nodes))]
    pub merge_actions_explicit: Option<String>,
    #[warehouse(valid(all_nodes))]
    pub not_matched_by_source_action: Option<String>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(all_nodes))]
    pub merge_with_schema_evolution: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(all_nodes))]
    pub skip_matched_step: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(all_nodes))]
    pub skip_not_matched_step: Option<bool>,
    #[warehouse(valid(all_nodes))]
    pub schedule: Option<Schedule>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(Model))]
    pub incremental_apply_config_changes: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(Model, Snapshot))]
    pub persist_constraints: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(Model))]
    pub use_materialization_v2: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(Model))]
    pub use_safer_relation_operations: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(Model))]
    pub view_update_via_alter: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(Model, Snapshot, UnitTest))]
    pub unique_tmp_table_suffix: Option<bool>,
    #[warehouse(valid(Model))]
    pub row_filter: Option<RowFilterConfig>,

    // Snowflake
    #[warehouse(valid(materializing))]
    pub table_tag: Option<String>,
    #[warehouse(valid(materializing))]
    pub row_access_policy: Option<String>,
    #[warehouse(valid(materializing))]
    pub external_volume: Option<String>,
    #[warehouse(valid(materializing))]
    pub base_location_root: Option<String>,
    #[warehouse(valid(materializing))]
    pub base_location_subpath: Option<String>,
    // Snapshot table creation shares these Snowflake relation settings with models.
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(Model, Snapshot))]
    pub change_tracking: Option<bool>,
    #[serde(default, deserialize_with = "u64_or_string_u64")]
    #[warehouse(valid(Model, Snapshot))]
    pub data_retention_time_in_days: Option<u64>,
    #[serde(default, deserialize_with = "u64_or_string_u64")]
    #[warehouse(valid(Model, Snapshot))]
    pub max_data_extension_time_in_days: Option<u64>,
    #[warehouse(valid(Model, Snapshot))]
    pub storage_serialization_policy: Option<String>,
    #[warehouse(valid(Model, Snapshot))]
    pub target_file_size: Option<String>,
    #[warehouse(valid(materializing))]
    pub target_lag: Option<String>,
    #[warehouse(valid(materializing))]
    pub snowflake_initialization_warehouse: Option<String>,
    #[warehouse(valid(materializing))]
    pub snowflake_warehouse: Option<String>,
    #[warehouse(valid(materializing))]
    pub refresh_warehouse: Option<String>,
    #[warehouse(valid(materializing))]
    pub immutable_where: Option<String>,
    #[warehouse(valid(materializing))]
    pub refresh_mode: Option<String>,
    #[warehouse(valid(materializing))]
    pub initialize: Option<String>,
    #[warehouse(valid(materializing))]
    pub scheduler: Option<String>,
    #[warehouse(valid(materializing))]
    pub tmp_relation_type: Option<String>,
    #[warehouse(valid(materializing))]
    pub query_tag: Option<QueryTag>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(materializing))]
    pub automatic_clustering: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(materializing))]
    pub copy_grants: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(materializing))]
    pub copy_tags: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(materializing))]
    pub secure: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(materializing))]
    pub transient: Option<bool>,
    #[serde(default, deserialize_with = "u64_or_string_u64")]
    #[warehouse(valid(Model, Snapshot))]
    pub iceberg_version: Option<u64>,

    // Redshift
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(all_nodes))]
    pub auto_refresh: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(all_nodes))]
    pub backup: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(all_nodes))]
    pub bind: Option<bool>,
    #[warehouse(valid(all_nodes))]
    pub dist: Option<StringOrArrayOfStrings>,
    #[warehouse(valid(all_nodes))]
    pub sort: Option<StringOrArrayOfStrings>,
    #[warehouse(valid(all_nodes))]
    pub sort_type: Option<String>,

    // MsSql
    // XXX: This is an incomplete set of configs
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(all_nodes))]
    pub as_columnstore: Option<bool>,

    // Athena
    // XXX: Incomplete; mirror new keys in same_warehouse_config and ProjectModelConfig.
    #[warehouse(valid(all_nodes))]
    pub table_type: Option<String>,
    /// Iceberg/Hive partition spec, e.g. `['month(created_at)']`.
    #[warehouse(valid(Model))]
    pub partitioned_by: Option<StringOrArrayOfStrings>,
    /// Iceberg TBLPROPERTIES passed through verbatim.
    #[warehouse(valid(Model))]
    pub table_properties: Option<BTreeMap<String, YmlValue>>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(Model))]
    pub force_batch: Option<bool>,
    #[warehouse(valid(Model))]
    pub bucket_count: Option<StringOrInteger>,
    #[warehouse(valid(Model))]
    pub bucketed_by: Option<StringOrArrayOfStrings>,
    #[warehouse(valid(Model))]
    pub delete_condition: Option<String>,
    #[warehouse(valid(Model, Seed, Source))]
    pub external_location: Option<String>,
    #[warehouse(valid(Model))]
    pub field_delimiter: Option<String>,
    /// Build through a temporary table and swap, keeping the table queryable.
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(Model))]
    pub ha: Option<bool>,
    #[warehouse(valid(Model))]
    pub insert_condition: Option<String>,
    #[warehouse(valid(Model, Seed))]
    pub lf_grants: Option<BTreeMap<String, YmlValue>>,
    /// Lake Formation tags inherited from the database.
    #[warehouse(valid(Model))]
    pub lf_inherited_tags: Option<StringOrArrayOfStrings>,
    #[warehouse(valid(Model, Seed))]
    pub lf_tags_config: Option<BTreeMap<String, YmlValue>>,
    /// Default rule applied to columns with no explicit rule.
    #[warehouse(valid(Model))]
    pub merge_update_columns_default_rule: Option<String>,
    #[warehouse(valid(Model))]
    pub merge_update_columns_rules: Option<BTreeMap<String, YmlValue>>,
    /// Use Iceberg's native DROP instead of the Glue/S3 path.
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(Model))]
    pub native_drop: Option<bool>,
    #[warehouse(valid(Model))]
    pub partitions_limit: Option<StringOrInteger>,
    #[warehouse(valid(Model, Seed))]
    pub s3_data_dir: Option<String>,
    /// Layout under the data prefix.
    #[warehouse(valid(Model, Seed))]
    pub s3_data_naming: Option<String>,
    #[warehouse(valid(Model))]
    pub s3_tmp_table_dir: Option<String>,
    /// Load seeds with INSERT statements instead of an external table.
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(Model, Seed))]
    pub seed_by_insert: Option<bool>,
    #[warehouse(valid(Model, Seed))]
    pub seed_s3_upload_args: Option<BTreeMap<String, YmlValue>>,
    #[warehouse(valid(Model))]
    pub temp_schema: Option<String>,
    #[warehouse(valid(Model))]
    pub update_condition: Option<String>,
    /// Iceberg versions retained by the expiry hook.
    #[warehouse(valid(Model))]
    pub versions_to_keep: Option<StringOrInteger>,
    #[warehouse(valid(Model))]
    pub write_compression: Option<String>,

    // Postgres
    // XXX: This is an incomplete set of configs
    #[serde(default, skip_serializing_if = "IndexesConfig::is_none")]
    #[warehouse(valid(all_nodes))]
    pub indexes: IndexesConfig,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(all_nodes))]
    pub unlogged: Option<bool>,

    // Salesforce
    #[serde(default, skip_serializing_if = "PrimaryKeyConfig::is_none")]
    #[warehouse(valid(Model))]
    pub primary_key: PrimaryKeyConfig,
    #[warehouse(valid(Model))]
    pub category: Option<DataLakeObjectCategory>,

    // ClickHouse
    // Table options, valid where the v1 macros render them: create_csv_table (seeds: engine,
    // order_by), load_csv_rows (seeds: query_settings), create_table_as (snapshots and
    // store_failures tests: all of them), the Memory fixture tables of unit tests (settings
    // only).
    #[warehouse(valid(Model, Seed, Snapshot, Test))]
    pub engine: Option<String>,
    #[warehouse(valid(Model, Seed, Snapshot, Test))]
    pub order_by: Option<StringOrArrayOfStrings>,
    #[warehouse(valid(Model, Snapshot, Test))]
    pub ttl: Option<String>,
    #[warehouse(valid(Model, Snapshot, Test, UnitTest))]
    pub settings: Option<BTreeMap<String, YmlValue>>,
    #[warehouse(valid(Model, Seed, Snapshot, Test))]
    pub query_settings: Option<BTreeMap<String, YmlValue>>,
    #[warehouse(valid(Model, Snapshot, Test))]
    pub projections: Option<Vec<YmlValue>>,
    // distributed materializations
    #[warehouse(valid(Model))]
    pub sharding_key: Option<String>,
    // Only reaches DDL through a node-built relation (`ClickHouseRelation.create_from`,
    // dbt/adapters/clickhouse/relation.py): models and seeds. Snapshot and test targets come from
    // api.Relation.create, where v1 ignores it too.
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(Model, Seed))]
    pub disable_on_cluster: Option<bool>,
    // incremental materialization
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(Model))]
    pub inserts_only: Option<bool>,
    // dictionary materialization
    #[warehouse(valid(Model))]
    pub connection_overrides: Option<BTreeMap<String, YmlValue>>,
    #[warehouse(valid(Model))]
    pub fields: Option<Vec<YmlValue>>,
    #[warehouse(valid(Model))]
    pub source_type: Option<String>,
    #[warehouse(valid(Model))]
    pub url: Option<String>,
    #[warehouse(valid(Model))]
    pub format: Option<String>,
    #[warehouse(valid(Model))]
    pub layout: Option<String>,
    #[warehouse(valid(Model))]
    pub lifetime: Option<YmlValue>,
    #[warehouse(valid(Model))]
    pub range: Option<YmlValue>,
    #[warehouse(valid(Model))]
    pub table: Option<String>,
    #[warehouse(valid(Model))]
    pub update_field: Option<String>,
    #[warehouse(valid(Model))]
    pub update_lag: Option<YmlValue>,
    // view materialization
    #[warehouse(valid(Model))]
    pub definer: Option<String>,
    #[warehouse(valid(Model))]
    pub sql_security: Option<String>,
    // materialized-view materialization
    #[warehouse(valid(Model))]
    pub refreshable: Option<RefreshableConfig>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(Model))]
    pub catchup: Option<bool>,
    #[warehouse(valid(Model))]
    pub mv_on_schema_change: Option<String>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    #[warehouse(valid(Model))]
    pub repopulate_from_mvs_on_full_refresh: Option<bool>,

    // Exasol
    // Key names match the Python dbt-exasol adapter so existing projects
    // migrate without config changes. Snapshots share Exasol table creation with models.
    #[warehouse(valid(Model, Snapshot))]
    pub partition_by_config: Option<StringOrArrayOfStrings>,
    #[warehouse(valid(Model, Snapshot))]
    pub distribute_by_config: Option<StringOrArrayOfStrings>,
    #[warehouse(valid(Model, Snapshot))]
    pub primary_key_config: Option<StringOrArrayOfStrings>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, DbtSchema)]
#[serde(rename_all = "PascalCase")]
/// See `category` from https://developer.salesforce.com/docs/data/connectapi/references/spec?meta=postDataLakeObject
pub enum DataLakeObjectCategory {
    Profile,
    Engagement,
    #[serde(rename = "Directory_Table")]
    DirectoryTable,
    Insights,
    Other,
}

impl ReplaceIfNone for DataLakeObjectCategory {}

impl ResolvedConfig for WarehouseSpecificNodeConfig {
    fn enabled(&self) -> bool {
        true
    }
}

/// The aliases [`take_databricks_catalog_alias`] translates, for a config type that calls it.
pub const TYPED_ALIAS_KEYS: &[&str] = &["catalog"];

/// Takes the Databricks `catalog` alias value out of `warehouse_specific`, for the caller to
/// move into its own `database` field -- mirroring dbt-core's `Credentials._ALIASES`
/// (`catalog` -> `database`, `dbt/adapters/databricks/credentials.py:69-72`). `None` on every
/// other adapter (D1) or when `catalog` was not set at this config layer.
///
/// Shared by every config type that embeds [`WarehouseSpecificNodeConfig`] and has its own
/// `database` field, since that field's exact type (`Option<String>` vs
/// `Omissible<Option<String>>`) differs by config type -- callers pass whether their own
/// `database` is already set and wrap the returned value themselves.
pub fn take_databricks_catalog_alias(
    adapter_type: AdapterType,
    warehouse_specific: &mut WarehouseSpecificNodeConfig,
    database_already_set: bool,
) -> Option<String> {
    if adapter_type != AdapterType::Databricks {
        return None;
    }
    if database_already_set {
        if warehouse_specific.catalog.is_some() {
            emit_error_log_message(
                ErrorCode::InvalidConfig,
                "Config keys `catalog` and `database` both resolve to `database` for adapter \
                 'databricks'; a project cannot set the same underlying config key two different \
                 ways in the same place.",
            );
        }
        return None;
    }
    warehouse_specific.catalog.take()
}

impl SharedDefault for WarehouseSpecificNodeConfig {
    fn shared_default() -> &'static Self {
        static DEFAULT: LazyLock<WarehouseSpecificNodeConfig> =
            LazyLock::new(WarehouseSpecificNodeConfig::default);
        &DEFAULT
    }
}

/// A [`WarehouseSpecificNodeConfig`] allocated only when a config sets a warehouse option.
pub type LazyWarehouseSpecificNodeConfig = LazyDefault<WarehouseSpecificNodeConfig>;

impl ResolvableConfig<WarehouseSpecificNodeConfig> for WarehouseSpecificNodeConfig {
    type Resolved = Self;
    type PackageDefaults = ();
    type ResolveDefaults = ();

    fn get_enabled_with_default(&self) -> bool {
        true
    }

    fn disable(&mut self) {}

    fn apply_package_defaults(&mut self, _: ()) {}

    fn finalize(self) -> Self {
        self
    }

    fn default_to(&mut self, parent: &WarehouseSpecificNodeConfig) {
        // Per-field inheritance is generated by `#[derive(DefaultTo)]`. Omissible
        // fields (e.g. `hours_to_expiration`) inherit only when omitted, so an
        // explicit `null` clears the inherited value (dbt-core#15473).
        self.default_to_fields(parent);
    }
}

/// Delegate `DefaultTo` for `WarehouseSpecificNodeConfig` to its `ResolvableConfig::default_to`.
/// This allows `__warehouse_specific_config__` fields to participate in `default_to_fields`.
impl DefaultTo for WarehouseSpecificNodeConfig {
    fn inherit_from(&mut self, parent: &Self) {
        use crate::schemas::project::ResolvableConfig;
        ResolvableConfig::default_to(self, parent);
    }
}

/// Inheriting from a default parent changes nothing, and a default child inherits a copy of the
/// parent, so only the case where both are allocated merges field by field.
impl DefaultTo for LazyWarehouseSpecificNodeConfig {
    fn inherit_from(&mut self, parent: &Self) {
        let Some(parent_config) = parent.get() else {
            return;
        };
        match self.get_mut() {
            Some(config) => config.inherit_from(parent_config),
            None => *self = parent.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_take_databricks_catalog_alias_moves_catalog_when_database_unset() {
        let mut wh = WarehouseSpecificNodeConfig {
            catalog: Some("my_catalog".to_string()),
            ..Default::default()
        };
        let catalog = take_databricks_catalog_alias(AdapterType::Databricks, &mut wh, false);
        assert_eq!(catalog, Some("my_catalog".to_string()));
        assert_eq!(
            wh.catalog, None,
            "catalog must be cleared once moved into database"
        );
    }

    /// An explicit `database` at the *same* config layer takes precedence over the `catalog`
    /// alias (ordinary same-source-dict alias precedence) -- `catalog` is left untouched rather
    /// than allowed to clobber the explicit value. This is also the D4 same-layer-duplicate case,
    /// which now additionally emits a hard parse error (not observable from this test, which
    /// installs no tracing subscriber); see
    /// `test_databricks_catalog_alias_duplicate_at_same_layer_errors` (`dbt-parser/src/tests.rs`)
    /// for that assertion.
    #[test]
    fn test_take_databricks_catalog_alias_defers_to_an_explicit_database_at_the_same_layer() {
        let mut wh = WarehouseSpecificNodeConfig {
            catalog: Some("my_catalog".to_string()),
            ..Default::default()
        };
        let catalog = take_databricks_catalog_alias(AdapterType::Databricks, &mut wh, true);
        assert_eq!(catalog, None);
        assert_eq!(
            wh.catalog,
            Some("my_catalog".to_string()),
            "catalog must be left untouched when database is already explicitly set"
        );
    }
}
