use crate::schemas::common::ClusterConfig;
use crate::schemas::serde::AdapterTypeOrArray;
use crate::schemas::serde::OmissibleGrantConfig;
use crate::schemas::serde::QueryTag;
use dbt_adapter_core::AdapterType;
use dbt_common::io_args::StaticAnalysisKind;
use dbt_proc_macros::Resolvable;
use dbt_yaml::DbtSchema;
use dbt_yaml::ShouldBe;
use dbt_yaml::Spanned;
use dbt_yaml::Verbatim;
use serde::{Deserialize, Serialize};
// Type aliases for clarity
type YmlValue = dbt_yaml::Value;
use indexmap::IndexMap;
use serde_with::skip_serializing_none;
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::collections::btree_map::Iter;

use super::config_keys::ConfigKeys;
use crate::schemas::common::DbtMaterialization;
use crate::schemas::common::DbtQuoting;
use crate::schemas::common::DocsConfig;
use crate::schemas::common::Hooks;
use crate::schemas::common::PartitionConfig;
use crate::schemas::common::PersistDocsConfig;
use crate::schemas::common::Schedule;
use crate::schemas::manifest::GrantAccessToTarget;
use crate::schemas::project::ResolvableConfig;
use crate::schemas::project::TypedRecursiveConfig;
use crate::schemas::project::configs::common::{
    LazyWarehouseSpecificNodeConfig, TYPED_ALIAS_KEYS, WarehouseSpecificNodeConfig,
    take_databricks_catalog_alias,
};
use crate::schemas::project::configs::config_merge::{Tags, TblProperties};
use crate::schemas::properties::SeedState;
use crate::schemas::serde::PartitionsConfig;
use crate::schemas::serde::StringOrArrayOfStrings;
use crate::schemas::serde::bool_or_string_bool;
use crate::schemas::serde::{
    IndexesConfig, PrimaryKeyConfig, StringOrInteger, column_types_map,
    event_time_or_map_to_string, f64_or_string_f64, hours_to_expiration_or_string_omissible,
    u64_or_string_u64,
};
use dbt_common::serde_utils::Omissible;
use dbt_proc_macros::DefaultTo;

#[skip_serializing_none]
#[derive(Deserialize, Serialize, Debug, Clone, DbtSchema)]
pub struct ProjectSeedConfig {
    #[serde(
        default,
        rename = "+column_types",
        deserialize_with = "column_types_map"
    )]
    pub column_types: Option<BTreeMap<Spanned<String>, String>>,
    #[serde(rename = "+copy_grants")]
    pub copy_grants: Option<bool>,
    #[serde(rename = "+copy_tags")]
    pub copy_tags: Option<bool>,
    #[serde(rename = "+database", alias = "+project", alias = "+data_space")]
    pub database: Option<String>,
    #[serde(rename = "+alias")]
    pub alias: Option<String>,
    #[serde(rename = "+docs")]
    pub docs: Option<DocsConfig>,
    #[serde(default, rename = "+enabled", deserialize_with = "bool_or_string_bool")]
    pub enabled: Option<bool>,
    #[serde(
        default,
        rename = "+event_time",
        deserialize_with = "event_time_or_map_to_string"
    )]
    pub event_time: Option<String>,
    #[serde(rename = "+full_refresh")]
    pub full_refresh: Option<bool>,
    #[serde(rename = "+grants")]
    pub grants: OmissibleGrantConfig,
    #[serde(rename = "+group")]
    pub group: Option<String>,
    #[serde(rename = "+meta")]
    pub meta: Option<IndexMap<String, YmlValue>>,
    #[serde(rename = "+persist_docs")]
    pub persist_docs: Option<PersistDocsConfig>,
    #[serde(rename = "+post-hook", alias = "+post_hook")]
    pub post_hook: Verbatim<Option<Hooks>>,
    #[serde(rename = "+pre-hook", alias = "+pre_hook")]
    pub pre_hook: Verbatim<Option<Hooks>>,
    #[serde(
        default,
        rename = "+quote_columns",
        deserialize_with = "bool_or_string_bool"
    )]
    pub quote_columns: Option<bool>,
    #[serde(rename = "+schema", alias = "+dataset")]
    pub schema: Option<String>,
    #[serde(rename = "+snowflake_initialization_warehouse")]
    pub snowflake_initialization_warehouse: Option<String>,
    #[serde(rename = "+immutable_where")]
    pub immutable_where: Option<String>,
    #[serde(rename = "+snowflake_warehouse")]
    pub snowflake_warehouse: Option<String>,
    #[serde(rename = "+refresh_warehouse")]
    pub refresh_warehouse: Option<String>,
    #[serde(rename = "+static_analysis")]
    pub static_analysis: Option<Spanned<StaticAnalysisKind>>,
    #[serde(rename = "+tags")]
    pub tags: Option<StringOrArrayOfStrings>,
    #[serde(rename = "+state")]
    pub state: Option<SeedState>,
    #[serde(rename = "+transient")]
    pub transient: Option<bool>,
    #[serde(rename = "+quoting")]
    pub quoting: Option<DbtQuoting>,
    #[serde(rename = "+delimiter")]
    pub delimiter: Option<Spanned<String>>,
    #[serde(
        default,
        rename = "+all_varchar",
        deserialize_with = "bool_or_string_bool"
    )]
    pub all_varchar: Option<bool>,
    #[serde(default, rename = "+fast", deserialize_with = "bool_or_string_bool")]
    pub fast: Option<bool>,
    #[serde(rename = "+external_volume")]
    pub external_volume: Option<String>,
    #[serde(rename = "+adapter_properties")]
    pub adapter_properties: Option<BTreeMap<String, YmlValue>>,
    #[serde(rename = "+base_location_root")]
    pub base_location_root: Option<String>,
    #[serde(rename = "+base_location_subpath")]
    pub base_location_subpath: Option<String>,
    #[serde(rename = "+target_lag")]
    pub target_lag: Option<String>,
    #[serde(rename = "+refresh_mode")]
    pub refresh_mode: Option<String>,
    #[serde(rename = "+initialize")]
    pub initialize: Option<String>,
    #[serde(rename = "+scheduler")]
    pub scheduler: Option<String>,
    #[serde(rename = "+tmp_relation_type")]
    pub tmp_relation_type: Option<String>,
    #[serde(rename = "+query_tag")]
    pub query_tag: Option<QueryTag>,
    #[serde(rename = "+query_tags")]
    pub query_tags: Option<String>,
    #[serde(rename = "+table_tag")]
    pub table_tag: Option<String>,
    #[serde(rename = "+row_access_policy")]
    pub row_access_policy: Option<String>,
    #[serde(
        default,
        rename = "+automatic_clustering",
        deserialize_with = "bool_or_string_bool"
    )]
    pub automatic_clustering: Option<bool>,
    #[serde(default, rename = "+secure", deserialize_with = "bool_or_string_bool")]
    pub secure: Option<bool>,
    #[serde(rename = "+partition_by")]
    pub partition_by: Option<PartitionConfig>,
    #[serde(rename = "+cluster_by")]
    pub cluster_by: Option<ClusterConfig>,
    #[serde(
        default,
        rename = "+hours_to_expiration",
        deserialize_with = "hours_to_expiration_or_string_omissible"
    )]
    pub hours_to_expiration: Omissible<Option<StringOrInteger>>,
    #[serde(
        default,
        rename = "+job_execution_timeout_seconds",
        deserialize_with = "u64_or_string_u64"
    )]
    pub job_execution_timeout_seconds: Option<u64>,
    #[serde(rename = "+reservation")]
    pub reservation: Option<String>,
    #[serde(rename = "+labels")]
    pub labels: Option<IndexMap<String, String>>,
    #[serde(
        default,
        rename = "+labels_from_meta",
        deserialize_with = "bool_or_string_bool"
    )]
    pub labels_from_meta: Option<bool>,
    #[serde(rename = "+kms_key_name")]
    pub kms_key_name: Option<String>,
    #[serde(
        default,
        rename = "+require_partition_filter",
        deserialize_with = "bool_or_string_bool"
    )]
    pub require_partition_filter: Option<bool>,
    #[serde(
        default,
        rename = "+partition_expiration_days",
        deserialize_with = "u64_or_string_u64"
    )]
    pub partition_expiration_days: Option<u64>,
    #[serde(
        default,
        rename = "+enable_change_history",
        deserialize_with = "bool_or_string_bool"
    )]
    pub enable_change_history: Option<bool>,
    #[serde(rename = "+grant_access_to")]
    pub grant_access_to: Option<Vec<GrantAccessToTarget>>,
    #[serde(rename = "+partitions")]
    pub partitions: Option<PartitionsConfig>,
    #[serde(
        default,
        rename = "+enable_refresh",
        deserialize_with = "bool_or_string_bool"
    )]
    pub enable_refresh: Option<bool>,
    #[serde(
        default,
        rename = "+refresh_interval_minutes",
        deserialize_with = "f64_or_string_f64"
    )]
    pub refresh_interval_minutes: Option<f64>,
    #[serde(rename = "+resource_tags")]
    pub resource_tags: Option<IndexMap<String, String>>,
    #[serde(rename = "+max_staleness")]
    pub max_staleness: Option<String>,
    #[serde(rename = "+file_format")]
    pub file_format: Option<String>,
    #[serde(rename = "+catalog_name")]
    pub catalog_name: Option<String>,
    #[serde(rename = "+adapter")]
    #[schemars(with = "Option<String>")]
    pub adapter: Option<AdapterType>,
    #[serde(rename = "+propagate")]
    #[schemars(with = "Option<StringOrArrayOfStrings>")]
    pub propagate: Option<AdapterTypeOrArray>,
    #[serde(rename = "+location_root")]
    pub location_root: Option<String>,
    #[serde(rename = "+tblproperties")]
    pub tblproperties: Option<TblProperties>,
    #[serde(
        default,
        rename = "+include_full_name_in_path",
        deserialize_with = "bool_or_string_bool"
    )]
    pub include_full_name_in_path: Option<bool>,
    #[serde(rename = "+liquid_clustered_by")]
    pub liquid_clustered_by: Option<StringOrArrayOfStrings>,
    #[serde(
        default,
        rename = "+auto_liquid_cluster",
        deserialize_with = "bool_or_string_bool"
    )]
    pub auto_liquid_cluster: Option<bool>,
    #[serde(rename = "+clustered_by")]
    pub clustered_by: Option<StringOrArrayOfStrings>,
    #[serde(rename = "+buckets")]
    pub buckets: Option<i64>,
    #[serde(rename = "+catalog")]
    pub catalog: Option<String>,
    #[serde(rename = "+databricks_tags")]
    pub databricks_tags: Option<IndexMap<String, YmlValue>>,
    #[serde(rename = "+compression")]
    pub compression: Option<String>,
    #[serde(rename = "+databricks_compute")]
    pub databricks_compute: Option<String>,
    #[serde(rename = "+target_alias")]
    pub target_alias: Option<String>,
    #[serde(rename = "+source_alias")]
    pub source_alias: Option<String>,
    #[serde(rename = "+matched_condition")]
    pub matched_condition: Option<String>,
    #[serde(rename = "+not_matched_condition")]
    pub not_matched_condition: Option<String>,
    #[serde(rename = "+not_matched_by_source_condition")]
    pub not_matched_by_source_condition: Option<String>,
    #[serde(rename = "+merge_actions_explicit")]
    pub merge_actions_explicit: Option<String>,
    #[serde(rename = "+not_matched_by_source_action")]
    pub not_matched_by_source_action: Option<String>,
    #[serde(
        default,
        rename = "+merge_with_schema_evolution",
        deserialize_with = "bool_or_string_bool"
    )]
    pub merge_with_schema_evolution: Option<bool>,
    #[serde(
        default,
        rename = "+skip_matched_step",
        deserialize_with = "bool_or_string_bool"
    )]
    pub skip_matched_step: Option<bool>,
    #[serde(
        default,
        rename = "+skip_not_matched_step",
        deserialize_with = "bool_or_string_bool"
    )]
    pub skip_not_matched_step: Option<bool>,
    #[serde(
        default,
        rename = "+auto_refresh",
        deserialize_with = "bool_or_string_bool"
    )]
    pub auto_refresh: Option<bool>,
    #[serde(default, rename = "+backup", deserialize_with = "bool_or_string_bool")]
    pub backup: Option<bool>,
    #[serde(default, rename = "+bind", deserialize_with = "bool_or_string_bool")]
    pub bind: Option<bool>,
    #[serde(rename = "+dist")]
    pub dist: Option<StringOrArrayOfStrings>,
    #[serde(rename = "+sort")]
    pub sort: Option<StringOrArrayOfStrings>,
    #[serde(rename = "+sort_type")]
    pub sort_type: Option<String>,
    #[serde(
        default,
        rename = "+as_columnstore",
        deserialize_with = "bool_or_string_bool"
    )]
    pub as_columnstore: Option<bool>,

    // Athena specific fields: the configs dbt-athena's seed macros read
    #[serde(default, rename = "+table_type")]
    pub table_type: Option<String>,
    #[serde(rename = "+external_location")]
    pub external_location: Option<String>,
    #[serde(rename = "+lf_grants")]
    pub lf_grants: Option<BTreeMap<String, YmlValue>>,
    #[serde(rename = "+lf_tags_config")]
    pub lf_tags_config: Option<BTreeMap<String, YmlValue>>,
    #[serde(rename = "+s3_data_dir")]
    pub s3_data_dir: Option<String>,
    #[serde(rename = "+s3_data_naming")]
    pub s3_data_naming: Option<String>,
    #[serde(
        default,
        rename = "+seed_by_insert",
        deserialize_with = "bool_or_string_bool"
    )]
    pub seed_by_insert: Option<bool>,
    #[serde(rename = "+seed_s3_upload_args")]
    pub seed_s3_upload_args: Option<BTreeMap<String, YmlValue>>,

    // Postgres specific fields
    #[serde(default, rename = "+indexes")]
    pub indexes: IndexesConfig,
    #[serde(
        default,
        rename = "+unlogged",
        deserialize_with = "bool_or_string_bool"
    )]
    pub unlogged: Option<bool>,

    // Schedule (Databricks streaming tables)
    #[serde(rename = "+schedule")]
    pub schedule: Option<Schedule>,

    // ClickHouse
    #[serde(rename = "+engine")]
    pub engine: Option<String>,
    #[serde(rename = "+order_by")]
    pub order_by: Option<StringOrArrayOfStrings>,
    #[serde(rename = "+query_settings")]
    pub query_settings: Option<BTreeMap<String, YmlValue>>,
    #[serde(
        default,
        rename = "+disable_on_cluster",
        deserialize_with = "bool_or_string_bool"
    )]
    pub disable_on_cluster: Option<bool>,

    pub __additional_properties__: BTreeMap<String, ShouldBe<ProjectSeedConfig>>,
}

impl TypedRecursiveConfig for ProjectSeedConfig {
    fn type_name() -> &'static str {
        "seed"
    }

    fn iter_children(&self) -> Iter<'_, String, ShouldBe<Self>> {
        self.__additional_properties__.iter()
    }

    fn has_set_fields(&self) -> bool {
        self.column_types.is_some()
            || self.copy_grants.is_some()
            || self.copy_tags.is_some()
            || self.database.is_some()
            || self.alias.is_some()
            || self.docs.is_some()
            || self.enabled.is_some()
            || self.event_time.is_some()
            || self.full_refresh.is_some()
            || self.grants.0.is_present()
            || self.group.is_some()
            || self.meta.is_some()
            || self.persist_docs.is_some()
            || self.post_hook.is_some()
            || self.pre_hook.is_some()
            || self.quote_columns.is_some()
            || self.schema.is_some()
            || self.snowflake_initialization_warehouse.is_some()
            || self.immutable_where.is_some()
            || self.snowflake_warehouse.is_some()
            || self.refresh_warehouse.is_some()
            || self.static_analysis.is_some()
            || self.tags.is_some()
            || self.transient.is_some()
            || self.quoting.is_some()
            || self.delimiter.is_some()
            || self.all_varchar.is_some()
            || self.fast.is_some()
            || self.external_volume.is_some()
            || self.adapter_properties.is_some()
            || self.base_location_root.is_some()
            || self.base_location_subpath.is_some()
            || self.target_lag.is_some()
            || self.refresh_mode.is_some()
            || self.initialize.is_some()
            || self.scheduler.is_some()
            || self.tmp_relation_type.is_some()
            || self.query_tag.is_some()
            || self.table_tag.is_some()
            || self.row_access_policy.is_some()
            || self.automatic_clustering.is_some()
            || self.secure.is_some()
            || self.partition_by.is_some()
            || self.cluster_by.is_some()
            || self.hours_to_expiration.is_present()
            || self.job_execution_timeout_seconds.is_some()
            || self.reservation.is_some()
            || self.labels.is_some()
            || self.labels_from_meta.is_some()
            || self.kms_key_name.is_some()
            || self.require_partition_filter.is_some()
            || self.partition_expiration_days.is_some()
            || self.enable_change_history.is_some()
            || self.grant_access_to.is_some()
            || self.partitions.is_some()
            || self.enable_refresh.is_some()
            || self.refresh_interval_minutes.is_some()
            || self.resource_tags.is_some()
            || self.max_staleness.is_some()
            || self.file_format.is_some()
            || self.catalog_name.is_some()
            || self.adapter.is_some()
            || self.propagate.is_some()
            || self.location_root.is_some()
            || self.tblproperties.is_some()
            || self.include_full_name_in_path.is_some()
            || self.liquid_clustered_by.is_some()
            || self.auto_liquid_cluster.is_some()
            || self.clustered_by.is_some()
            || self.buckets.is_some()
            || self.catalog.is_some()
            || self.databricks_tags.is_some()
            || self.compression.is_some()
            || self.databricks_compute.is_some()
            || self.target_alias.is_some()
            || self.source_alias.is_some()
            || self.matched_condition.is_some()
            || self.not_matched_condition.is_some()
            || self.not_matched_by_source_condition.is_some()
            || self.merge_actions_explicit.is_some()
            || self.not_matched_by_source_action.is_some()
            || self.merge_with_schema_evolution.is_some()
            || self.skip_matched_step.is_some()
            || self.skip_not_matched_step.is_some()
            || self.auto_refresh.is_some()
            || self.backup.is_some()
            || self.bind.is_some()
            || self.dist.is_some()
            || self.sort.is_some()
            || self.sort_type.is_some()
            || self.as_columnstore.is_some()
            || self.table_type.is_some()
            || self.external_location.is_some()
            || self.lf_grants.is_some()
            || self.lf_tags_config.is_some()
            || self.s3_data_dir.is_some()
            || self.s3_data_naming.is_some()
            || self.seed_by_insert.is_some()
            || self.seed_s3_upload_args.is_some()
            || self.indexes.is_some()
            || self.unlogged.is_some()
            || self.schedule.is_some()
    }
}

// NOTE: No #[skip_serializing_none] - we handle None serialization in serialize_with_mode
#[derive(
    Resolvable, DefaultTo, Deserialize, Serialize, Debug, Default, PartialEq, Clone, DbtSchema,
)]
pub struct SeedConfig {
    #[serde(default, deserialize_with = "column_types_map")]
    pub column_types: Option<BTreeMap<Spanned<String>, String>>,
    #[serde(alias = "project", alias = "data_space")]
    pub database: Option<String>,
    #[serde(alias = "dataset")]
    pub schema: Option<String>,
    pub alias: Option<String>,
    pub catalog_name: Option<String>,
    // Internal placement hint; kept out of serialized config/telemetry output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub adapter: Option<AdapterType>,
    // Internal placement hint; kept out of serialized config/telemetry output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<StringOrArrayOfStrings>")]
    pub propagate: Option<AdapterTypeOrArray>,
    pub docs: Option<DocsConfig>,
    #[resolved(promote, method = get_enabled_with_default)]
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub grants: OmissibleGrantConfig,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    pub quote_columns: Option<bool>,
    pub delimiter: Option<Spanned<String>>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    pub all_varchar: Option<bool>,
    pub fast: Option<bool>,
    #[serde(default, deserialize_with = "event_time_or_map_to_string")]
    pub event_time: Option<String>,
    pub full_refresh: Option<bool>,
    pub group: Option<String>,
    pub meta: Option<IndexMap<String, YmlValue>>,
    #[resolved(promote, expect = "static_analysis set by apply_resolve_defaults")]
    pub static_analysis: Option<Spanned<StaticAnalysisKind>>,
    pub persist_docs: Option<PersistDocsConfig>,
    #[serde(alias = "post-hook")]
    pub post_hook: Verbatim<Option<Hooks>>,
    #[serde(alias = "pre-hook")]
    pub pre_hook: Verbatim<Option<Hooks>>,
    #[serde(default)]
    pub tags: Tags,
    #[resolved(promote, expect = "quoting set by apply_package_defaults")]
    pub quoting: Option<DbtQuoting>,
    pub materialized: Option<DbtMaterialization>,
    // dbt State configs (state-aware run-cache behavior)
    pub state: Option<SeedState>,
    // Adapter specific configs
    #[schemars(with = "WarehouseSpecificNodeConfig")]
    pub __warehouse_specific_config__: LazyWarehouseSpecificNodeConfig,
}

impl From<ProjectSeedConfig> for SeedConfig {
    fn from(config: ProjectSeedConfig) -> Self {
        Self {
            column_types: config.column_types,
            database: config.database,
            schema: config.schema,
            alias: config.alias,
            catalog_name: config.catalog_name.clone(),
            adapter: config.adapter,
            propagate: config.propagate,
            docs: config.docs,
            enabled: config.enabled,
            grants: config.grants,
            quote_columns: config.quote_columns,
            delimiter: config.delimiter,
            all_varchar: config.all_varchar,
            fast: config.fast,
            event_time: config.event_time,
            full_refresh: config.full_refresh,
            group: config.group,
            meta: config.meta,
            static_analysis: config.static_analysis,
            persist_docs: config.persist_docs,
            post_hook: config.post_hook,
            pre_hook: config.pre_hook,
            tags: Tags(config.tags),
            quoting: config.quoting,
            materialized: Some(DbtMaterialization::Seed),
            state: config.state,
            __warehouse_specific_config__: WarehouseSpecificNodeConfig {
                description: None, // Only for BigQuery models
                adapter_properties: config.adapter_properties,
                external_volume: config.external_volume,
                base_location_root: config.base_location_root,
                base_location_subpath: config.base_location_subpath,
                change_tracking: None,
                data_retention_time_in_days: None,
                max_data_extension_time_in_days: None,
                storage_serialization_policy: None,
                target_file_size: None,
                target_lag: config.target_lag,
                snowflake_initialization_warehouse: config.snowflake_initialization_warehouse,
                immutable_where: config.immutable_where,
                snowflake_warehouse: config.snowflake_warehouse,
                refresh_warehouse: config.refresh_warehouse,
                refresh_mode: config.refresh_mode,
                initialize: config.initialize,
                scheduler: config.scheduler,
                tmp_relation_type: config.tmp_relation_type,
                query_tag: config.query_tag,
                query_tags: config.query_tags,
                table_tag: config.table_tag,
                row_access_policy: config.row_access_policy,
                automatic_clustering: config.automatic_clustering,
                copy_grants: config.copy_grants,
                copy_tags: config.copy_tags,
                secure: config.secure,
                transient: config.transient,
                iceberg_version: None,

                partition_by: config.partition_by,

                partition_by_config: None,

                distribute_by_config: None,

                primary_key_config: None,
                cluster_by: config.cluster_by,
                hours_to_expiration: config.hours_to_expiration,
                job_execution_timeout_seconds: config.job_execution_timeout_seconds,
                reservation: config.reservation,
                labels: config.labels,
                labels_from_meta: config.labels_from_meta,
                kms_key_name: config.kms_key_name,
                require_partition_filter: config.require_partition_filter,
                partition_expiration_days: config.partition_expiration_days,
                grant_access_to: config.grant_access_to,
                partitions: config.partitions,
                enable_refresh: config.enable_refresh,
                refresh_interval_minutes: config.refresh_interval_minutes,
                resource_tags: config.resource_tags,
                max_staleness: config.max_staleness,
                jar_file_uri: None,
                timeout: None,
                batch_id: None,
                dataproc_cluster_name: None,
                notebook_template_id: None,
                enable_list_inference: None,
                intermediate_format: None,
                storage_uri: None,
                enable_change_history: config.enable_change_history,
                copy_materialization: None,
                file_format: config.file_format,
                catalog_name: config.catalog_name,
                location_root: config.location_root,
                use_uniform: None,
                tblproperties: config.tblproperties,
                include_full_name_in_path: config.include_full_name_in_path,
                liquid_clustered_by: config.liquid_clustered_by,
                auto_liquid_cluster: config.auto_liquid_cluster,
                zorder: None,
                skip_optimize: None,
                clustered_by: config.clustered_by,
                buckets: config.buckets,
                catalog: config.catalog,
                databricks_tags: config.databricks_tags,
                compression: config.compression,
                databricks_compute: config.databricks_compute,
                target_alias: config.target_alias,
                source_alias: config.source_alias,
                matched_condition: config.matched_condition,
                not_matched_condition: config.not_matched_condition,
                not_matched_by_source_condition: config.not_matched_by_source_condition,
                merge_actions_explicit: config.merge_actions_explicit,
                not_matched_by_source_action: config.not_matched_by_source_action,
                merge_with_schema_evolution: config.merge_with_schema_evolution,
                skip_matched_step: config.skip_matched_step,
                skip_not_matched_step: config.skip_not_matched_step,
                unique_tmp_table_suffix: None,
                schedule: config.schedule,
                row_filter: None,
                incremental_apply_config_changes: None,
                persist_constraints: None,
                use_materialization_v2: None,
                use_safer_relation_operations: None,
                view_update_via_alter: None,

                auto_refresh: config.auto_refresh,
                backup: config.backup,
                bind: config.bind,
                dist: config.dist,
                sort: config.sort,
                sort_type: config.sort_type,

                as_columnstore: config.as_columnstore,

                table_type: config.table_type,
                partitioned_by: None, // Athena model configs; not surfaced on seeds
                table_properties: None,
                force_batch: None,
                bucket_count: None,
                bucketed_by: None,
                delete_condition: None,
                external_location: config.external_location,
                field_delimiter: None,
                ha: None,
                insert_condition: None,
                lf_grants: config.lf_grants,
                lf_inherited_tags: None,
                lf_tags_config: config.lf_tags_config,
                merge_update_columns_default_rule: None,
                merge_update_columns_rules: None,
                native_drop: None,
                partitions_limit: None,
                s3_data_dir: config.s3_data_dir,
                s3_data_naming: config.s3_data_naming,
                s3_tmp_table_dir: None,
                seed_by_insert: config.seed_by_insert,
                seed_s3_upload_args: config.seed_s3_upload_args,
                temp_schema: None,
                update_condition: None,
                versions_to_keep: None,
                write_compression: None,

                indexes: config.indexes,
                unlogged: config.unlogged,

                // seed is unsupported for Salesforce yet
                primary_key: PrimaryKeyConfig::default(),
                category: None,

                engine: config.engine,
                order_by: config.order_by,
                ttl: None,
                settings: None,
                query_settings: config.query_settings,
                projections: None,
                sharding_key: None,
                disable_on_cluster: config.disable_on_cluster,
                inserts_only: None,
                connection_overrides: None,
                fields: None,
                source_type: None,
                url: None,
                format: None,
                layout: None,
                lifetime: None,
                range: None,
                table: None,
                update_field: None,
                update_lag: None,
                definer: None,
                sql_security: None,
                refreshable: None,
                catchup: None,
                mv_on_schema_change: None,
                repopulate_from_mvs_on_full_refresh: None,
            }
            .into(),
        }
    }
}

impl From<SeedConfig> for ProjectSeedConfig {
    fn from(config: SeedConfig) -> Self {
        let warehouse_specific = config.__warehouse_specific_config__.into_inner();
        Self {
            column_types: config.column_types,
            database: config.database,
            schema: config.schema,
            alias: config.alias,
            adapter: config.adapter,
            propagate: config.propagate,
            docs: config.docs,
            enabled: config.enabled,
            grants: config.grants,
            quote_columns: config.quote_columns,
            delimiter: config.delimiter,
            all_varchar: config.all_varchar,
            fast: config.fast,
            event_time: config.event_time,
            full_refresh: config.full_refresh,
            group: config.group,
            meta: config.meta,
            persist_docs: config.persist_docs,
            post_hook: config.post_hook,
            pre_hook: config.pre_hook,
            static_analysis: config.static_analysis,
            tags: config.tags.into_inner(),
            quoting: config.quoting,
            state: config.state,
            // Snowflake fields
            adapter_properties: warehouse_specific.adapter_properties,
            snowflake_initialization_warehouse: warehouse_specific
                .snowflake_initialization_warehouse,
            immutable_where: warehouse_specific.immutable_where,
            snowflake_warehouse: warehouse_specific.snowflake_warehouse,
            refresh_warehouse: warehouse_specific.refresh_warehouse,
            transient: warehouse_specific.transient,
            copy_grants: warehouse_specific.copy_grants,
            copy_tags: warehouse_specific.copy_tags,
            external_volume: warehouse_specific.external_volume,
            base_location_root: warehouse_specific.base_location_root,
            base_location_subpath: warehouse_specific.base_location_subpath,
            target_lag: warehouse_specific.target_lag,
            refresh_mode: warehouse_specific.refresh_mode,
            initialize: warehouse_specific.initialize,
            scheduler: warehouse_specific.scheduler,
            tmp_relation_type: warehouse_specific.tmp_relation_type,
            query_tag: warehouse_specific.query_tag,
            query_tags: warehouse_specific.query_tags,
            table_tag: warehouse_specific.table_tag,
            row_access_policy: warehouse_specific.row_access_policy,
            automatic_clustering: warehouse_specific.automatic_clustering,
            secure: warehouse_specific.secure,
            // BigQuery fields
            partition_by: warehouse_specific.partition_by,
            cluster_by: warehouse_specific.cluster_by,
            hours_to_expiration: warehouse_specific.hours_to_expiration,
            job_execution_timeout_seconds: warehouse_specific.job_execution_timeout_seconds,
            reservation: warehouse_specific.reservation,
            labels: warehouse_specific.labels,
            labels_from_meta: warehouse_specific.labels_from_meta,
            kms_key_name: warehouse_specific.kms_key_name,
            require_partition_filter: warehouse_specific.require_partition_filter,
            partition_expiration_days: warehouse_specific.partition_expiration_days,
            enable_change_history: warehouse_specific.enable_change_history,
            grant_access_to: warehouse_specific.grant_access_to,
            partitions: warehouse_specific.partitions,
            enable_refresh: warehouse_specific.enable_refresh,
            refresh_interval_minutes: warehouse_specific.refresh_interval_minutes,
            resource_tags: warehouse_specific.resource_tags,
            max_staleness: warehouse_specific.max_staleness,
            // Databricks fields
            file_format: warehouse_specific.file_format,
            catalog_name: warehouse_specific.catalog_name,
            location_root: warehouse_specific.location_root,
            tblproperties: warehouse_specific.tblproperties,
            include_full_name_in_path: warehouse_specific.include_full_name_in_path,
            liquid_clustered_by: warehouse_specific.liquid_clustered_by,
            auto_liquid_cluster: warehouse_specific.auto_liquid_cluster,
            clustered_by: warehouse_specific.clustered_by,
            buckets: warehouse_specific.buckets,
            catalog: warehouse_specific.catalog,
            databricks_tags: warehouse_specific.databricks_tags,
            compression: warehouse_specific.compression,
            databricks_compute: warehouse_specific.databricks_compute,
            target_alias: warehouse_specific.target_alias,
            source_alias: warehouse_specific.source_alias,
            matched_condition: warehouse_specific.matched_condition,
            not_matched_condition: warehouse_specific.not_matched_condition,
            not_matched_by_source_condition: warehouse_specific.not_matched_by_source_condition,
            merge_actions_explicit: warehouse_specific.merge_actions_explicit,
            not_matched_by_source_action: warehouse_specific.not_matched_by_source_action,
            merge_with_schema_evolution: warehouse_specific.merge_with_schema_evolution,
            skip_matched_step: warehouse_specific.skip_matched_step,
            skip_not_matched_step: warehouse_specific.skip_not_matched_step,
            // Redshift fields
            auto_refresh: warehouse_specific.auto_refresh,
            backup: warehouse_specific.backup,
            bind: warehouse_specific.bind,
            dist: warehouse_specific.dist,
            sort: warehouse_specific.sort,
            sort_type: warehouse_specific.sort_type,
            as_columnstore: warehouse_specific.as_columnstore,

            table_type: warehouse_specific.table_type,
            external_location: warehouse_specific.external_location,
            lf_grants: warehouse_specific.lf_grants,
            lf_tags_config: warehouse_specific.lf_tags_config,
            s3_data_dir: warehouse_specific.s3_data_dir,
            s3_data_naming: warehouse_specific.s3_data_naming,
            seed_by_insert: warehouse_specific.seed_by_insert,
            seed_s3_upload_args: warehouse_specific.seed_s3_upload_args,
            indexes: warehouse_specific.indexes,
            unlogged: warehouse_specific.unlogged,
            schedule: warehouse_specific.schedule,
            // ClickHouse fields
            engine: warehouse_specific.engine,
            order_by: warehouse_specific.order_by,
            query_settings: warehouse_specific.query_settings,
            disable_on_cluster: warehouse_specific.disable_on_cluster,
            __additional_properties__: BTreeMap::new(),
        }
    }
}

impl ResolvableConfig<SeedConfig> for SeedConfig {
    type Resolved = ResolvedSeedConfig;
    type PackageDefaults = DbtQuoting;
    type ResolveDefaults = StaticAnalysisKind;

    fn get_enabled_with_default(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    fn get_adapter(&self) -> Option<AdapterType> {
        self.adapter
    }

    fn disable(&mut self) {
        self.enabled = Some(false);
    }

    fn apply_package_defaults(&mut self, quoting: DbtQuoting) {
        if self.quoting.is_none() {
            self.quoting = Some(quoting);
        }
    }

    fn apply_resolve_defaults(&mut self, static_analysis: StaticAnalysisKind) {
        if self.static_analysis.is_none() {
            self.static_analysis = Some(Spanned::new(static_analysis));
        }
    }

    fn finalize(self) -> ResolvedSeedConfig {
        self.finalize_resolved()
    }

    fn default_to(&mut self, parent: &SeedConfig) {
        self.default_to_fields(parent);
    }

    fn typed_alias_keys() -> &'static [&'static str] {
        TYPED_ALIAS_KEYS
    }

    fn canonicalize_adapter_aliases(&mut self, alias_adapter: AdapterType) {
        if let Some(warehouse_specific) = self.__warehouse_specific_config__.get_mut()
            && let Some(catalog) = take_databricks_catalog_alias(
                alias_adapter,
                warehouse_specific,
                self.database.is_some(),
            )
        {
            self.database = Some(catalog);
            self.__warehouse_specific_config__.free_if_default();
        }
        // BigQuery's `project`/`dataset` aliases are already routed to `database`/`schema` by
        // the pre-existing, ungated serde `alias`es on those fields (D1); nothing to do here.
    }
}

impl ConfigKeys for SeedConfig {
    fn valid_field_names() -> HashSet<String> {
        let default_instance = Self::default();
        let serialized = dbt_yaml::to_value(&default_instance)
            .expect("Failed to serialize SeedConfig for field extraction");

        let mut field_names = HashSet::new();

        if let YmlValue::Mapping(map, _) = serialized {
            for (key, _) in map {
                if let YmlValue::String(key_str, _) = key {
                    field_names.insert(key_str);
                }
            }
        }

        // Add known aliases that might not show up in serialization
        field_names.insert("project".to_string()); // alias for database
        field_names.insert("data_space".to_string()); // alias for database
        field_names.insert("dataset".to_string()); // alias for schema
        field_names.insert("post-hook".to_string()); // might be serialized as post_hook
        field_names.insert("pre-hook".to_string()); // might be serialized as pre_hook

        field_names
    }
}

impl crate::schemas::project::configs::warehouse_scope::WarehouseConfigResource for SeedConfig {
    const NODE_TYPE: dbt_telemetry::NodeType = dbt_telemetry::NodeType::Seed;
}

#[cfg(test)]
mod tests {
    use super::{ProjectSeedConfig, SeedConfig};
    use crate::schemas::project::configs::warehouse_config_test_support::{
        assert_catalog_alias_frees_default_warehouse_config,
        assert_warehouse_config_allocates_only_when_set,
    };
    use crate::schemas::properties::SeedState;
    use dbt_adapter_core::AdapterType;

    #[test]
    fn test_project_seed_config_state_parses_with_plus_prefix() {
        let config: ProjectSeedConfig = dbt_yaml::from_str(
            r#"
+state:
  execute_hooks_on_reuse: true
  ignore_external_modifications: "false"
__additional_properties__: {}
"#,
        )
        .unwrap();

        let state = SeedConfig::from(config)
            .state
            .expect("+state should propagate");
        assert_eq!(state.execute_hooks_on_any_reuse, Some(true));
        assert_eq!(state.ignore_external_modifications, Some(false));
    }

    #[test]
    fn test_seed_config_state_merges_field_by_field() {
        use crate::schemas::project::dbt_project::ResolvableConfig;

        let parent = SeedConfig {
            state: Some(SeedState {
                execute_hooks_on_any_reuse: Some(true),
                ignore_external_modifications: Some(true),
                enabled: Some(false),
            }),
            ..Default::default()
        };
        let mut child = SeedConfig {
            state: Some(SeedState {
                execute_hooks_on_any_reuse: None,
                ignore_external_modifications: Some(false),
                enabled: None,
            }),
            ..Default::default()
        };
        child.default_to(&parent);
        let state = child.state.expect("state should survive the merge");
        assert_eq!(state.execute_hooks_on_any_reuse, Some(true));
        assert_eq!(state.ignore_external_modifications, Some(false));
        assert_eq!(state.enabled, Some(false));

        let mut empty = SeedConfig::default();
        empty.default_to(&parent);
        assert_eq!(empty.state, parent.state);
    }

    #[test]
    fn test_seed_query_tags_propagate_through_resolved_config() {
        let project: ProjectSeedConfig = dbt_yaml::from_str(
            r#"
+query_tags: '{"team":"seed"}'
__additional_properties__: {}
"#,
        )
        .unwrap();

        let resolved: SeedConfig = project.into();
        assert_eq!(
            resolved.__warehouse_specific_config__.query_tags.as_deref(),
            Some(r#"{"team":"seed"}"#)
        );
    }

    #[test]
    fn test_seed_clickhouse_table_options_propagate_through_resolved_config() {
        let project: ProjectSeedConfig = dbt_yaml::from_str(
            r#"
+engine: ReplacingMergeTree()
+order_by: id
+query_settings:
  max_insert_threads: 1
+disable_on_cluster: "true"
__additional_properties__: {}
"#,
        )
        .unwrap();

        let resolved: SeedConfig = project.into();
        let wh = &resolved.__warehouse_specific_config__;
        assert_eq!(wh.engine.as_deref(), Some("ReplacingMergeTree()"));
        assert!(wh.order_by.is_some());
        assert!(wh.query_settings.is_some());
        assert_eq!(wh.disable_on_cluster, Some(true));

        let round_trip: ProjectSeedConfig = resolved.into();
        assert_eq!(round_trip.engine.as_deref(), Some("ReplacingMergeTree()"));
        assert!(round_trip.query_settings.is_some());
        assert_eq!(round_trip.disable_on_cluster, Some(true));
    }

    #[test]
    fn test_athena_seed_configs_propagate_through_resolved_config() {
        let project: ProjectSeedConfig = dbt_yaml::from_str(
            r#"
+seed_by_insert: true
+seed_s3_upload_args:
  ServerSideEncryption: AES256
+s3_data_dir: s3://bucket/seeds/
+s3_data_naming: schema_table
+external_location: s3://bucket/fixed/
+lf_tags_config:
  enabled: true
+lf_grants:
  data_cell_filters:
    enabled: false
__additional_properties__: {}
"#,
        )
        .unwrap();

        let resolved: SeedConfig = project.into();
        let athena = &resolved.__warehouse_specific_config__;
        assert_eq!(athena.seed_by_insert, Some(true));
        assert_eq!(
            athena.seed_s3_upload_args.as_ref().unwrap()["ServerSideEncryption"],
            "AES256"
        );
        assert_eq!(athena.s3_data_dir.as_deref(), Some("s3://bucket/seeds/"));
        assert_eq!(athena.s3_data_naming.as_deref(), Some("schema_table"));
        assert_eq!(
            athena.external_location.as_deref(),
            Some("s3://bucket/fixed/")
        );
        assert!(athena.lf_tags_config.is_some());
        assert!(athena.lf_grants.is_some());

        let back: ProjectSeedConfig = resolved.into();
        assert_eq!(back.seed_by_insert, Some(true));
        assert_eq!(back.s3_data_naming.as_deref(), Some("schema_table"));
    }

    #[test]
    fn test_project_seed_config_resource_tags_parses() {
        let config: ProjectSeedConfig = dbt_yaml::from_str(
            r#"
+resource_tags:
  "123456789012/dbt-access": "managed"
  "123456789012/cost-center": "analytics"
__additional_properties__: {}
"#,
        )
        .unwrap();

        let resource_tags = config
            .resource_tags
            .expect("+resource_tags should parse on ProjectSeedConfig");
        assert_eq!(resource_tags.len(), 2);
        assert_eq!(resource_tags["123456789012/dbt-access"], "managed");
        assert_eq!(resource_tags["123456789012/cost-center"], "analytics");
    }

    #[test]
    fn test_project_seed_config_resource_tags_propagates_to_seed_config() {
        let project_config: ProjectSeedConfig = dbt_yaml::from_str(
            r#"
+resource_tags:
  "123456789012/dbt-access": "managed"
__additional_properties__: {}
"#,
        )
        .unwrap();

        let seed_config: SeedConfig = project_config.into();
        let resource_tags = seed_config
            .__warehouse_specific_config__
            .resource_tags
            .as_ref()
            .expect("resource_tags should propagate from ProjectSeedConfig to SeedConfig");
        assert_eq!(resource_tags["123456789012/dbt-access"], "managed");
    }

    #[test]
    fn test_seed_config_resource_tags_propagates_to_project_seed_config() {
        let project_config: ProjectSeedConfig = dbt_yaml::from_str(
            r#"
+resource_tags:
  "123456789012/dbt-access": "managed"
__additional_properties__: {}
"#,
        )
        .unwrap();

        let seed_config: SeedConfig = project_config.into();
        let round_tripped: ProjectSeedConfig = seed_config.into();
        let resource_tags = round_tripped
            .resource_tags
            .expect("resource_tags should propagate from SeedConfig back to ProjectSeedConfig");
        assert_eq!(resource_tags["123456789012/dbt-access"], "managed");
    }

    /// `+adapter` names an adapter *type*, so the value is typed rather than a
    /// free string -- anything that is not a supported adapter fails here, at
    /// deserialization.
    #[test]
    fn test_project_seed_config_adapter_parses_and_round_trips() {
        let project_config: ProjectSeedConfig = dbt_yaml::from_str(
            r#"
+adapter: snowflake
__additional_properties__: {}
"#,
        )
        .unwrap();
        assert_eq!(project_config.adapter, Some(AdapterType::Snowflake));

        let seed_config: SeedConfig = project_config.into();
        assert_eq!(seed_config.adapter, Some(AdapterType::Snowflake));

        let round_tripped: ProjectSeedConfig = seed_config.into();
        assert_eq!(round_tripped.adapter, Some(AdapterType::Snowflake));
    }

    #[test]
    fn test_project_seed_config_rejects_a_value_that_is_not_an_adapter() {
        let err = dbt_yaml::from_str::<ProjectSeedConfig>(
            r#"
+adapter: compute
__additional_properties__: {}
"#,
        )
        .expect_err("`compute` is not an adapter type");
        assert!(
            format!("{err}").contains("compute"),
            "error should name the offending value: {err}"
        );
    }

    #[test]
    fn test_seed_warehouse_config_allocates_only_when_set() {
        assert_warehouse_config_allocates_only_when_set::<SeedConfig>(
            "delimiter: ','\n",
            |config| &config.__warehouse_specific_config__,
        );
    }

    #[test]
    fn test_seed_catalog_alias_frees_default_warehouse_config() {
        assert_catalog_alias_frees_default_warehouse_config::<SeedConfig>(
            |config| &config.__warehouse_specific_config__,
            |config| config.database.as_deref(),
        );
    }
}
