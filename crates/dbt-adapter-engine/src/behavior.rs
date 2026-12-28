//! Behavior flags: the base set every adapter has, the adapter-specific ones,
//! and the flags Fusion accepts but ignores.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};

use dbt_adapter_core::{AdapterType, CONCURRENT_MICROBATCH_ADAPTERS};
use dbt_common::behavior_flags::{Behavior, BehaviorFlag};

use AdapterType::*;

const USE_CONCURRENT_MICROBATCH: &str = "use_concurrent_microbatch";

// https://github.com/dbt-labs/dbt-adapters/blob/3ed165d452a0045887a5032c621e605fd5c57447/dbt-adapters/src/dbt/adapters/base/impl.py#L117
pub(crate) static DEFAULT_BASE_BEHAVIOR_FLAGS: LazyLock<[BehaviorFlag; 4]> = LazyLock::new(|| {
    [
        BehaviorFlag::new(
            "require_batched_execution_for_custom_microbatch_strategy",
            true,
            Some("https://docs.getdbt.com/docs/build/incremental-microbatch"),
            None,
            None,
        ),
        BehaviorFlag::new("enable_truthy_nulls_equals_macro", false, None, None, None),
        BehaviorFlag::new(
            "use_catalogs_v2",
            true,
            None,
            Some(
                "Validate catalogs.yml against the v2 schema. Set to `false` to keep the deprecated v1 schema.",
            ),
            Some("https://github.com/dbt-labs/dbt-core/discussions/12723"),
        ),
        BehaviorFlag::new(
            "require_resource_names_without_plus_prefix",
            false,
            None,
            Some(
                "When enabled, the + prefix in dbt_project.yml always indicates a configuration key. Folder and file names may not start with the + prefix.",
            ),
            None,
        ),
    ]
});

/// Get adapter-specific behavior flags for a given adapter type
/// This is a standalone function to avoid needing to create adapter instances
/// just to get the flags
pub fn adapter_specific_behavior_flags(adapter_type: AdapterType) -> Vec<BehaviorFlag> {
    match adapter_type {
        Snowflake => snowflake_behavior_flags(),
        Databricks => databricks_behavior_flags(),
        Bigquery => bigquery_behavior_flags(),
        Fabric => fabric_behavior_flags(),
        Redshift => redshift_behavior_flags(),
        Postgres | Salesforce | Spark | DuckDB | LakeCompute | ClickHouse | Exasol | Starburst
        | Athena | Trino | Datafusion | Dremio | Oracle | MotherDuck => vec![],
    }
}

fn snowflake_behavior_flags() -> Vec<BehaviorFlag> {
    // https://github.com/dbt-labs/dbt-adapters/blob/c4c04de76d5a6c56c95965041a93156fdeaf4641/dbt-snowflake/src/dbt/adapters/snowflake/impl.py#L46
    vec![
        BehaviorFlag::new(
            "snowflake_default_transient_dynamic_tables",
            false,
            Some(
                "When enabled, dynamic tables default to transient (matching regular table behavior). This is a breaking change from previous behavior where dynamic tables were non-transient.",
            ),
            None,
            None,
        ),
        // https://github.com/dbt-labs/dbt-adapters/pull/2147
        BehaviorFlag::new(
            "snowflake_dynamic_table_create_or_alter",
            false,
            Some(
                "When enabled, native (info schema) dynamic tables are synced with CREATE OR ALTER DYNAMIC TABLE on every run, so edits to the model's SQL are deployed without --full-refresh (matching CTAS experience). WARNING: for INCREMENTAL and AUTO refresh modes, a definition edit reinitializes the dynamic table (full recompute, incremental state discarded) -- this diverges from dbt incremental models, where a logic change requires --full-refresh. CREATE OR ALTER does not support every schema change (e.g. column reorder, mid-list insert, type narrowing, an incompatible column type change); incompatible edits still require --full-refresh, and dbt appends a hint saying so to the error of a failed CREATE OR ALTER. Snowflake compares the stored query text literally, so the first sync of an INCREMENTAL or AUTO table built by a dbt version that rendered the query with different whitespace may reinitialize it once, even when the SQL is unchanged. If `transient` is not set explicitly and the effective transient default diverges from the live table (the default flag changed, or an explicit `transient` was removed), dbt does not detect it and CREATE OR ALTER attempts a transient flip that Snowflake rejects -- recover with --full-refresh. With on_configuration_change='continue', a run carrying both a config change and a SQL edit skips both. Managed (Snowflake-catalog) Iceberg dynamic tables are synced the same way; their Iceberg identity (external volume, base location, Iceberg version) cannot change, and converting between a native and an Iceberg dynamic table is rebuilt with CREATE OR REPLACE. Dynamic tables in externally owned catalogs keep create-or-replace behavior. When disabled (default), behavior is unchanged.",
            ),
            None,
            None,
        ),
    ]
}

fn databricks_behavior_flags() -> Vec<BehaviorFlag> {
    vec![
        BehaviorFlag::new(
            "use_user_folder_for_python",
            true,
            Some(
                "Use the user's home folder for uploading python notebooks. Shared folder use is deprecated due to governance concerns.",
            ),
            None,
            None,
        ),
        BehaviorFlag::new(
            "use_materialization_v2",
            false,
            Some(
                "Use revamped materializations based on separating create and insert. This allows more performant column comments, as well as new column features.",
            ),
            None,
            None,
        ),
        BehaviorFlag::new(
            "use_replace_on_for_insert_overwrite",
            true,
            Some(
                "Use INSERT INTO ... REPLACE ON syntax for insert_overwrite on SQL Warehouses. When enabled, only matching partitions are overwritten; historical partitions are preserved.",
            ),
            None,
            None,
        ),
        BehaviorFlag::new(
            "use_managed_iceberg",
            false,
            Some(
                "Use managed Iceberg tables when table_format is iceberg. When this flag is disabled, UniForm is used instead.",
            ),
            None,
            None,
        ),
        // https://github.com/databricks/dbt-databricks/blob/3caad339bb3e60b7c795684374c3c8a1d9042279/dbt/adapters/databricks/impl.py#L160
        BehaviorFlag::new(
            "use_describe_as_json_for_relation_metadata",
            false,
            Some(
                "Use DESCRIBE TABLE EXTENDED AS JSON when supported to fetch relation metadata like constraints, column masks, row filters, view definition, etc. When disabled, falls back to information_schema queries.",
            ),
            None,
            None,
        ),
        // https://github.com/databricks/dbt-databricks/pull/1326
        BehaviorFlag::new(
            USE_CONCURRENT_MICROBATCH,
            false,
            Some(
                "Run the batches of a microbatch model with `concurrent_batches: true` at the same time. When disabled, the batches run one at a time. Concurrent writes to one Delta table can conflict, so this is opt-in.",
            ),
            None,
            None,
        ),
    ]
}

fn bigquery_behavior_flags() -> Vec<BehaviorFlag> {
    // https://github.com/dbt-labs/dbt-adapters/blob/b9ebd240e39882a8c43ed659de423c7504d4642a/dbt-bigquery/src/dbt/adapters/bigquery/impl.py#L109-L110
    vec![
        BehaviorFlag::new(
            "bigquery_noop_alter_relation_comment",
            false,
            Some(
                "Make bigquery__alter_relation_comment a no-op. This is useful when relation descriptions are already set in DDL (e.g. via OPTIONS(description=...)) to avoid an unnecessary update.",
            ),
            None,
            None,
        ),
        BehaviorFlag::new(
            "bigquery_enforce_maximum_bytes_billed",
            false,
            Some(
                "Apply the profile's maximum_bytes_billed to each query job, so jobs that would bill more bytes fail, as in v1. v2 ignored this setting before.",
            ),
            None,
            None,
        ),
        BehaviorFlag::new(
            "bigquery_enforce_job_config",
            false,
            Some(
                "Apply BigQuery profile job settings that v2 ignored before, as in v1. Covers the legacy timeout_seconds key, read as job_execution_timeout_seconds, and job_creation_timeout_seconds.",
            ),
            None,
            None,
        ),
    ]
}

fn fabric_behavior_flags() -> Vec<BehaviorFlag> {
    vec![BehaviorFlag::new(
        "empty",
        false,
        Some(
            "When enabled, table and view materializations will be created as empty structures (no data).",
        ),
        None,
        None,
    )]
}

fn redshift_behavior_flags() -> Vec<BehaviorFlag> {
    vec![
        // TODO: https://github.com/dbt-labs/fs/issues/11871
        BehaviorFlag::new(
            "redshift_skip_autocommit_transaction_statements",
            false,
            Some(
                "When enabled, skip BEGIN/COMMIT wrapping so statements that cannot run in a transaction block (e.g. ALTER COLUMN TYPE for VARCHAR/VARBYTE size changes) can be issued.",
            ),
            None,
            None,
        ),
        // https://github.com/dbt-labs/dbt-adapters/blob/main/dbt-redshift/src/dbt/adapters/redshift/impl.py#L56-L66
        BehaviorFlag::new(
            "redshift_grants_extended",
            false,
            Some(
                "Enable Redshift grants for groups and roles using 'user:', 'group:', and 'role:' prefixes. Unprefixed grantees remain users for backward compatibility.",
            ),
            None,
            None,
        ),
        // Fusion has never wrapped Redshift statements in a transaction, so this is opt-in.
        // dbt-redshift always does, unless `redshift_skip_autocommit_transaction_statements`
        // is set.
        BehaviorFlag::new(
            "redshift_use_transactions",
            false,
            Some(
                "When enabled, run each node's statements in one transaction (BEGIN before the first statement, COMMIT at adapter.commit(), rollback on failure), as dbt-redshift does. Off by default: each statement commits on its own. Concurrent transactions can fail with a serialization conflict, which Fusion does not retry. Has no effect when redshift_skip_autocommit_transaction_statements is enabled.",
            ),
            None,
            None,
        ),
    ]
}

/// Behavior flags from dbt-core that have been removed in Fusion.
/// The new behavior is always enabled; these flags are accepted but ignored.
/// See: https://docs.getdbt.com/reference/global-configs/behavior-changes
const REMOVED_IN_FUSION: &[&str] = &[
    // dbt-core flags
    // ---
    "use_info_schema_for_columns",
    "require_explicit_package_overrides_for_builtin_materializations",
    "require_resource_names_without_spaces",
    "source_freshness_run_project_hooks",
    "skip_nodes_if_on_run_start_fails",
    "state_modified_compare_more_unrendered_values",
    "require_yaml_configuration_for_mf_time_spines",
    "require_nested_cumulative_type_params",
    "require_generic_test_arguments_property",
    "require_unique_project_resource_names",
    "require_valid_schema_from_generate_schema_name",
    "require_sql_header_in_test_configs",
    "require_batched_execution_for_custom_microbatch_strategy",
    // dbt-redshift flags
    // ---
    // metadata adapter already uses SVV views
    "restrict_direct_pg_catalog_access",
    // dbt-bigquery flags
    // ---
    // metadata adapter already uses batched __TABLES__ queries for freshness.
    "bigquery_use_batch_source_freshness",
];

/// What each entry of the project's flags sets a behavior flag to.
pub fn overrides_from_flags(flags: &BTreeMap<String, minijinja::Value>) -> BTreeMap<String, bool> {
    flags
        .iter()
        .map(|(key, value)| {
            let bool_val = if value.is_true() {
                true
            } else if let Some(s) = value.as_str() {
                s == "true" || s.parse::<bool>().unwrap_or(false)
            } else {
                false
            };
            (key.clone(), bool_val)
        })
        .collect()
}

/// The removed flags that `behavior_flag_overrides` still sets, each with the value it gives.
pub fn removed_behavior_flags(
    behavior_flag_overrides: &BTreeMap<String, bool>,
) -> impl Iterator<Item = (&'static str, bool)> + '_ {
    REMOVED_IN_FUSION
        .iter()
        .filter_map(|name| Some((*name, *behavior_flag_overrides.get(*name)?)))
}

pub fn make_behavior(
    adapter_type: AdapterType,
    behavior_flag_overrides: &BTreeMap<String, bool>,
) -> Arc<Behavior> {
    let mut behavior_flags = adapter_specific_behavior_flags(adapter_type);
    for flag in DEFAULT_BASE_BEHAVIOR_FLAGS.iter() {
        behavior_flags.push(flag.clone());
    }
    for key in behavior_flag_overrides.keys() {
        if !behavior_flags.iter().any(|f| f.name == key)
            && REMOVED_IN_FUSION.contains(&key.as_str())
        {
            // Suppressed until dbt Core v1.12 ships support for Fusion warning names in
            // warn_error_options, so users running both engines can silence cross-engine
            // warnings without breaking Core.
            // emit_warn_log_message(
            //     ErrorCode::InvalidConfig,
            //     format!(
            //         "Behavior flag '{key}' has been removed in dbt Fusion. \
            //          This flag can be safely removed from your dbt_project.yml."
            //     ),
            //     None,
            // );
        }
    }
    Arc::new(Behavior::new(behavior_flags, behavior_flag_overrides))
}

/// dbt-core's `Capability.MicrobatchConcurrency`: whether the adapter runs the batches of a microbatch model at the same time.
pub fn supports_concurrent_microbatch(adapter_type: AdapterType, behavior: &Behavior) -> bool {
    match adapter_type {
        Databricks => behavior
            .flags()
            .iter()
            .any(|flag| flag.name == USE_CONCURRENT_MICROBATCH && flag.value()),
        _ => CONCURRENT_MICROBATCH_ADAPTERS.contains(&adapter_type),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn databricks_needs_the_flag_and_the_listed_adapters_do_not() {
        let supports = |adapter_type, overrides: &BTreeMap<String, bool>| {
            supports_concurrent_microbatch(adapter_type, &make_behavior(adapter_type, overrides))
        };
        let none = BTreeMap::new();
        let on = BTreeMap::from([(USE_CONCURRENT_MICROBATCH.to_string(), true)]);

        assert!(!supports(Databricks, &none));
        assert!(supports(Databricks, &on));
        for adapter_type in [Snowflake, DuckDB, MotherDuck] {
            assert!(supports(adapter_type, &none));
        }
        assert!(!supports(Redshift, &none));
    }
}
