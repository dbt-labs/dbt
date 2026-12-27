#![allow(unused_qualifications)]

use crate::schemas::relations::DEFAULT_DATABRICKS_DATABASE;
use crate::schemas::serde::{
    DuckDbExtension, QueryTag, StringOrArrayOfStrings, StringOrInteger, StringOrMap,
};

use dbt_adapter_core::AdapterType;
use dbt_common::ErrorCode;
use dbt_common::tracing::dbt_emit::emit_warn_log_message;
use dbt_yaml::DbtSchema;
use dbt_yaml::UntaggedEnumDeserialize;
use merge::Merge;
use serde::Deserialize;
use serde::Serialize;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::TryFrom;
use std::fmt::{self, Debug, Display};
use std::path::PathBuf;
use std::sync::{LazyLock, Once};

type YmlValue = dbt_yaml::Value;

pub type ProfileName = String;
pub type TargetName = String;
pub type DefaultTargetName = String;

#[derive(Debug, Deserialize)]
pub struct DbtProfilesIntermediate {
    pub config: Option<dbt_yaml::Value>,
    pub __profiles__: HashMap<ProfileName, dbt_yaml::Value>,
}

#[derive(Debug, Deserialize, Clone, PartialEq, DbtSchema)]
pub struct DbtProfiles {
    pub __profiles__: HashMap<ProfileName, DbConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize, UntaggedEnumDeserialize, DbtSchema)]
#[serde(tag = "type")]
#[serde(rename_all = "lowercase")]
#[allow(clippy::large_enum_variant)]
pub enum DbConfig {
    Redshift(Box<RedshiftDbConfig>),
    Snowflake(Box<SnowflakeDbConfig>),
    Postgres(Box<PostgresDbConfig>),
    Bigquery(Box<BigqueryDbConfig>),
    Trino(Box<TrinoDbConfig>),
    Datafusion(Box<DatafusionDbConfig>),
    // SqlServer,
    // SingleStore,
    Spark(Box<SparkDbConfig>),
    Databricks(Box<DatabricksDbConfig>),
    Salesforce(Box<SalesforceDbConfig>),
    DuckDB(Box<DuckDbConfig>),
    /// The dbt lake compute engine.
    LakeCompute(Box<LakeComputeConfig>),
    // Hive,
    Exasol(Box<ExasolDbConfig>),
    // Oracle,
    // Synapse,
    Fabric(Box<FabricDbConfig>),
    // Dremio,
    ClickHouse(Box<ClickHouseDbConfig>),
    MotherDuck(Box<MotherDuckDbConfig>),
    // Materialize,
    // Rockset,
    // Firebolt,
    // Teradata,
    Athena(Box<AthenaDbConfig>),
    // Vertica,
    // TiDB,
    // #[serde(rename = "glue")]
    // AWSGlue,
    // MindsDB,
    // Greenplum,
    // Impala,
    // #[serde(rename = "layer_bigquery")]
    // LayerBigquery,
    // Iomete,
    // SQLite,
    // MySQL,
    // IBMDB2,
    // AlloyDB,
    // Doris,
    // Infer,
    // Databend,
    // Fal,
    // Decodable,
    // Upsolver,
    // Starrocks,
}

macro_rules! impl_from_db_config {
    ($variant:ident, $config_type:ty) => {
        impl From<$config_type> for DbConfig {
            fn from(config: $config_type) -> Self {
                DbConfig::$variant(Box::new(config))
            }
        }
    };
}

impl_from_db_config!(Redshift, RedshiftDbConfig);
impl_from_db_config!(Snowflake, SnowflakeDbConfig);
impl_from_db_config!(Postgres, PostgresDbConfig);
impl_from_db_config!(Bigquery, BigqueryDbConfig);
impl_from_db_config!(Trino, TrinoDbConfig);
impl_from_db_config!(Datafusion, DatafusionDbConfig);
impl_from_db_config!(Databricks, DatabricksDbConfig);
impl_from_db_config!(DuckDB, DuckDbConfig);
impl_from_db_config!(Fabric, FabricDbConfig);
impl_from_db_config!(Exasol, ExasolDbConfig);
impl_from_db_config!(ClickHouse, ClickHouseDbConfig);
impl_from_db_config!(MotherDuck, MotherDuckDbConfig);
impl_from_db_config!(Athena, AthenaDbConfig);

/// Resolves BigQuery's `compute_region` / legacy `dataproc_region` alias in a raw profiles.yml
/// mapping, before it's parsed into a typed `DbConfig`.
///
/// The two are aliases (dbt-bigquery `Credentials._ALIASES`), but dbt Cloud can legitimately
/// emit both in the same profile -- `dataproc_region` from the connection, `compute_region` from
/// an environment override -- so this can't be a `#[serde(alias = ...)]` on the field: that
/// treats two keys targeting one field as a duplicate and fails to parse. `compute_region` wins
/// when both are present; if the two disagree, that's logged, since it's a plausible sign of a
/// stale manual override silently beating a newer connection-supplied value. Call this on a
/// target's raw credentials mapping before deserializing it.
pub fn canonicalize_bigquery_region_alias(credentials: &mut dbt_yaml::Mapping) {
    if credentials.get("type").and_then(|v| v.as_str()) != Some("bigquery") {
        return;
    }
    let Some(dataproc_region) = credentials.remove("dataproc_region") else {
        return;
    };
    match credentials.get("compute_region") {
        None => {
            credentials.insert("compute_region".into(), dataproc_region);
        }
        Some(compute_region) if compute_region != &dataproc_region => {
            emit_warn_log_message(
                ErrorCode::DuplicateConfigKey,
                format!(
                    "BigQuery profile sets both `compute_region` ({}) and the legacy \
                     `dataproc_region` ({}); using `compute_region`.",
                    compute_region.as_str().unwrap_or("<non-string>"),
                    dataproc_region.as_str().unwrap_or("<non-string>"),
                ),
            );
        }
        Some(_) => {}
    }
}

/// Trino's `connection_keys`. `password` is left out, as for every adapter.
const TRINO_CONNECTION_KEYS: &[&str] = &[
    "method",
    "host",
    "port",
    "user",
    "database",
    "schema",
    "http_scheme",
    "client_tags",
    "cert",
];

impl DbConfig {
    pub fn get_unique_field(&self) -> Option<&str> {
        match self {
            DbConfig::Snowflake(config) => config.account.as_deref(),
            DbConfig::Postgres(config) => config.host.as_deref(),
            DbConfig::Bigquery(config) => config.database.as_deref(),
            DbConfig::Trino(config) => config.host.as_deref(),
            DbConfig::Datafusion(config) => config.database.as_deref(),
            DbConfig::Redshift(config) => config.host.as_deref(),
            DbConfig::Databricks(config) => config.host.as_deref(),
            DbConfig::Salesforce(config) => config.client_id.as_deref(),
            // DuckDB `path` is optional — attach-only profiles default to `:memory:`.
            DbConfig::DuckDB(config) => Some(config.path.as_deref().unwrap_or(":memory:")),
            DbConfig::LakeCompute(config) => config.base_url.as_deref(),
            DbConfig::Spark(config) if config.is_fabric_lakehouse() => {
                config.lakehouseid.as_deref()
            }
            DbConfig::Spark(config) => config.host.as_deref(),
            DbConfig::Fabric(config) => config.host.as_deref(),
            DbConfig::Exasol(config) => config.host.as_deref(),
            DbConfig::ClickHouse(config) => config.host.as_deref(),
            DbConfig::MotherDuck(config) => config.host.as_deref().or(config.region.as_deref()),
            DbConfig::Athena(config) => config.s3_staging_dir.as_deref(),
        }
    }

    pub fn get_adapter_unique_id(&self) -> Option<String> {
        // Generates a hash of a database-specific unique field (eg. hostname on redshift,
        // account on snowflake). Used for telemetry to anonymously identify a data warehouse.
        self.get_unique_field()
            .map(|unique_field| format!("{:x}", md5::compute(unique_field.as_bytes())))
    }

    // XXX: this outdated and it affects the `dbt debug` command. A review is pending.
    //
    // These keys are what `dbt debug` prints as a connection's details, so a key
    // naming a credential leaks it to stdout and to any log that captures it. Since
    // `dbt debug` checks *every* declared adapter, that is now true of every entry
    // in a multi-adapter target, not just the default one.
    pub fn get_connection_keys(&self) -> &'static [&'static str] {
        Self::connection_keys_for(self.adapter_type())
    }

    /// The connection keys for an adapter type, independent of any config
    /// instance, so the credential audit in the tests below can walk every
    /// adapter without having to construct one.
    pub fn connection_keys_for(adapter_type: AdapterType) -> &'static [&'static str] {
        match adapter_type {
            AdapterType::Snowflake => &[
                "account",
                "user",
                "database",
                "warehouse",
                "role",
                "schema",
                "authenticator",
                "oauth_client_id",
                "query_tag",
                "client_session_keep_alive",
                "host",
                "port",
                "proxy_host",
                "proxy_port",
                "protocol",
                "connect_retries",
                "connect_timeout",
                "retry_on_database_errors",
                "retry_all",
                "insecure_mode",
                "reuse_connections",
                "application_name",
            ],
            AdapterType::Postgres => &[
                "host",
                "port",
                "user",
                "database",
                "schema",
                "connect_timeout",
                "role",
                "search_path",
                "keepalives_idle",
                "sslmode",
                "sslcert",
                "sslkey",
                "sslrootcert",
                "application_name",
                "retries",
            ],
            AdapterType::Bigquery => &[
                "method",
                "database",
                "execution_project",
                "schema",
                "api_endpoint",
                "storage_read_api_endpoint",
                "location",
                "priority",
                "maximum_bytes_billed",
                "impersonate_service_account",
                "job_retry_deadline_seconds",
                "job_retries",
                "job_creation_timeout_seconds",
                "job_execution_timeout_seconds",
                "reservation",
                "timeout_seconds",
                "client_id",
                "token_uri",
                "compute_region",
                "dataproc_cluster_name",
                "gcs_bucket",
                "submission_method",
                "dataproc_batch",
            ],
            AdapterType::Redshift => &[
                "host",
                "user",
                "port",
                "database",
                "method",
                "cluster_id",
                "iam_profile",
                "schema",
                "sslmode",
                "region",
                "sslmode",
                "autocreate",
                "db_groups",
                "ra3_node",
                "datasharing",
                "drop_without_cascade",
                "connect_timeout",
                "role",
                "retries",
                "retry_all",
                "autocommit",
                "access_key_id",
                "is_serverless",
                "serverless_work_group",
                "serverless_acct_id",
            ],
            AdapterType::Databricks => &["host", "http_path", "schema"],
            // TODO: Salesforce connection keys
            AdapterType::Salesforce => &["login_url", "database", "data_transform_run_timeout"],
            // `secrets` and `motherduck_token` are deliberately absent: these keys
            // reach `dbt debug`'s connection display, which must not print
            // credentials. See `connection_keys_never_expose_a_credential`.
            AdapterType::DuckDB => &[
                "path",
                "database",
                "schema",
                "extensions",
                "settings",
                "attach",
            ],
            // `token` and `fivetran_credential` are deliberately absent, for the
            // same reason.
            AdapterType::LakeCompute => &[
                "path",
                "database",
                "schema",
                "base_url",
                "method",
                "organization",
                "fivetran_auth_url",
                "default_catalog",
                "connect_retries",
                "query_retries",
                "retries",
            ],
            // Mirrors dbt-athena `_connection_keys`; the secret key and session token stay out.
            AdapterType::Athena => &[
                "region_name",
                "s3_staging_dir",
                "work_group",
                "database",
                "schema",
                "aws_profile_name",
                "aws_access_key_id",
            ],
            // Adapter types with no `DbConfig` variant, so nothing to display.
            AdapterType::Starburst | AdapterType::Dremio | AdapterType::Oracle => &[],
            AdapterType::Spark => &[
                "method",
                "host",
                "port",
                "schema",
                "endpoint",
                "workspaceid",
                "lakehouse",
                "lakehouseid",
                "lakehouse_schemas",
                "authentication",
                "tenant_id",
                "client_id",
            ],
            AdapterType::Trino => TRINO_CONNECTION_KEYS,
            // TODO: Datafusion connection keys
            AdapterType::Datafusion => &[],
            AdapterType::Fabric => &[
                "server",
                "database",
                "schema",
                "warehouse_snapshot_name",
                "snapshot_timestamp",
                "UID",
                "workspace_id",
                "authentication",
                "retries",
                "login_timeout",
                "query_timeout",
                "trace_flag",
                "encrypt",
                "trust_cert",
                "api_url",
            ],
            AdapterType::Exasol => &[
                "host",
                "port",
                "user",
                "schema",
                "encryption",
                "certificate_validation",
                "certificate_fingerprint",
                "connection_timeout",
                "query_timeout",
                "idle_timeout",
            ],
            AdapterType::ClickHouse => &[
                "database",
                "schema",
                "driver",
                "host",
                "port",
                "user",
                "cluster",
                "verify",
                "secure",
                "client_cert",
                "client_cert_key",
                "retries",
                "compression",
                "connect_timeout",
                "send_receive_timeout",
                "cluster_mode",
                "use_lw_deletes",
                "check_exchange",
                "local_suffix",
                "local_db_prefix",
                "allow_automatic_deduplication",
                "custom_settings",
                "database_engine",
                "threads",
                "sync_request_timeout",
                "compress_block_size",
            ],
            // `token` is deliberately absent: dbt debug prints these values.
            // `user` is absent because a MotherDuck profile has no username.
            AdapterType::MotherDuck => &[
                "host",
                "port",
                "database",
                "schema",
                "sslrootcert",
                "connect_timeout",
                "region",
                "session_name",
                "attach_mode",
            ],
        }
    }

    /// Returns `true` if the profile contained the removed `execute:` field.
    pub fn has_removed_execute_field(&self) -> bool {
        match self {
            DbConfig::Snowflake(config) => config.execute.is_some(),
            DbConfig::Datafusion(config) => config.execute.is_some(),
            _ => false,
        }
    }

    pub fn get_execution_timezone(&self) -> Option<String> {
        match self {
            DbConfig::Snowflake(config) => config.execution_timezone.clone(),
            _ => None,
        }
    }

    pub fn to_yaml_value(&self) -> Result<YmlValue, dbt_yaml::Error> {
        match self {
            DbConfig::Snowflake(config) => dbt_yaml::to_value(config),
            DbConfig::Postgres(config) => dbt_yaml::to_value(config),
            DbConfig::Bigquery(config) => dbt_yaml::to_value(config),
            DbConfig::Trino(config) => dbt_yaml::to_value(config),
            DbConfig::Datafusion(config) => dbt_yaml::to_value(config),
            DbConfig::Redshift(config) => dbt_yaml::to_value(config),
            DbConfig::Databricks(config) => dbt_yaml::to_value(config),
            DbConfig::Salesforce(config) => dbt_yaml::to_value(config),
            DbConfig::Spark(config) => dbt_yaml::to_value(config),
            DbConfig::Fabric(config) => dbt_yaml::to_value(config),
            DbConfig::DuckDB(config) => dbt_yaml::to_value(config),
            DbConfig::LakeCompute(config) => dbt_yaml::to_value(config),
            DbConfig::Exasol(config) => dbt_yaml::to_value(config),
            DbConfig::ClickHouse(config) => dbt_yaml::to_value(config),
            DbConfig::MotherDuck(config) => dbt_yaml::to_value(config),
            DbConfig::Athena(config) => dbt_yaml::to_value(config),
        }
    }

    pub fn adapter_type(&self) -> AdapterType {
        match self {
            DbConfig::Redshift(..) => AdapterType::Redshift,
            DbConfig::Snowflake(..) => AdapterType::Snowflake,
            DbConfig::Postgres(..) => AdapterType::Postgres,
            DbConfig::Bigquery(..) => AdapterType::Bigquery,
            DbConfig::Trino(..) => AdapterType::Trino,
            DbConfig::Datafusion(..) => AdapterType::Datafusion,
            DbConfig::Databricks(..) => AdapterType::Databricks,
            DbConfig::Salesforce(..) => AdapterType::Salesforce,
            DbConfig::DuckDB(..) => AdapterType::DuckDB,
            DbConfig::Spark(..) => AdapterType::Spark,
            DbConfig::Fabric(..) => AdapterType::Fabric,
            DbConfig::Exasol(..) => AdapterType::Exasol,
            DbConfig::ClickHouse(..) => AdapterType::ClickHouse,
            DbConfig::Athena(..) => AdapterType::Athena,
            DbConfig::LakeCompute(..) => AdapterType::LakeCompute,
            DbConfig::MotherDuck(..) => AdapterType::MotherDuck,
        }
    }

    pub fn get_database(&self) -> Option<&String> {
        match self {
            DbConfig::Redshift(config) => config.database.as_ref(),
            DbConfig::Snowflake(config) => config.database.as_ref(),
            DbConfig::Postgres(config) => config.database.as_ref().or(config.database.as_ref()),
            DbConfig::Bigquery(config) => config.database.as_ref(),
            DbConfig::Trino(config) => config.database.as_ref(),
            DbConfig::Datafusion(config) => config.database.as_ref(),
            DbConfig::Databricks(config) => config.database.as_ref(),
            DbConfig::Salesforce(config) => config.database.as_ref(),
            DbConfig::DuckDB(config) => config.database.as_ref(),
            DbConfig::Spark(config) => config.database(),
            DbConfig::Fabric(config) => config.database.as_ref(),
            DbConfig::Exasol(config) => config.database.as_ref(),
            DbConfig::ClickHouse(config) => config.database.as_ref(),
            DbConfig::Athena(config) => config.database.as_ref(),
            DbConfig::LakeCompute(config) => config.database.as_ref(),
            DbConfig::MotherDuck(config) => config.database.as_ref(),
        }
    }

    /// Returns the database name with adapter-specific defaults when not explicitly configured.
    /// - DuckDB: derived from file path stem (e.g., "jaffle_shop.duckdb" → "jaffle_shop"),
    ///   or "memory" for in-memory (":memory:") or when no path is specified
    /// - Databricks: uses hive_metastore as default catalog
    /// - Others: "dbt" as generic fallback
    pub fn get_database_or_default(&self) -> String {
        // First check if database is explicitly set
        if let Some(db) = self.get_database() {
            return db.clone();
        }

        // Otherwise, use adapter-specific defaults
        match self {
            DbConfig::DuckDB(config) => DuckDBPathInfo::parse_path(config.path.as_deref())
                .database
                .to_owned(),
            DbConfig::Databricks(_) => DEFAULT_DATABRICKS_DATABASE.to_string(),
            DbConfig::Athena(_) => DEFAULT_ATHENA_CATALOG.to_string(),
            _ => "".to_string(),
        }
    }

    pub fn get_schema(&self) -> Option<&String> {
        match self {
            DbConfig::Redshift(config) => config.schema.as_ref(),
            DbConfig::Snowflake(config) => config.schema.as_ref(),
            DbConfig::Postgres(config) => config.schema.as_ref(),
            DbConfig::Trino(config) => config.schema.as_ref(),
            DbConfig::Bigquery(config) => config.schema.as_ref(),
            DbConfig::Datafusion(config) => config.schema.as_ref(),
            DbConfig::Databricks(config) => config.schema.as_ref(),
            DbConfig::Spark(config) => config.schema.as_ref(),
            DbConfig::DuckDB(config) => config.schema.as_ref(),
            DbConfig::LakeCompute(config) => config.schema.as_ref(),
            DbConfig::Salesforce(_) => None,
            DbConfig::Fabric(config) => config.schema.as_ref(),
            DbConfig::Exasol(config) => config.schema.as_ref(),
            DbConfig::ClickHouse(config) => config.schema.as_ref(),
            DbConfig::MotherDuck(config) => config.schema.as_ref(),
            DbConfig::Athena(config) => config.schema.as_ref(),
        }
    }

    /// The database and schema a profile reports for this connection
    /// (`DbtProfile.database` / `DbtProfile.schema`).
    pub fn profile_database_and_schema(&self) -> (String, String) {
        let database = self.get_database_or_default();
        let schema = self
            .get_schema()
            .map(String::as_str)
            .unwrap_or("public")
            .to_string();
        (database, schema)
    }

    pub fn get_threads(&self) -> Option<&StringOrInteger> {
        match self {
            DbConfig::Snowflake(config) => config.threads.as_ref(),
            DbConfig::Databricks(config) => config.threads.as_ref(),
            DbConfig::Bigquery(config) => config.threads.as_ref(),
            DbConfig::Redshift(config) => config.threads.as_ref(),
            DbConfig::Postgres(config) => config.threads.as_ref(),
            DbConfig::Trino(config) => config.threads.as_ref(),
            DbConfig::DuckDB(config) => config.threads.as_ref(),
            DbConfig::Datafusion(_) => None,
            DbConfig::Salesforce(_) => None,
            DbConfig::Spark(config) => config.threads.as_ref(),
            DbConfig::Fabric(_) => None,
            DbConfig::Exasol(config) => config.threads.as_ref(),
            DbConfig::ClickHouse(config) => config.threads.as_ref(),
            DbConfig::Athena(config) => config.threads.as_ref(),
            DbConfig::LakeCompute(config) => config.threads.as_ref(),
            DbConfig::MotherDuck(config) => config.threads.as_ref(),
        }
    }

    pub fn set_threads(&mut self, threads: Option<StringOrInteger>) {
        match self {
            DbConfig::Snowflake(config) => config.threads = threads,
            DbConfig::Databricks(config) => config.threads = threads,
            DbConfig::Postgres(config) => config.threads = threads,
            DbConfig::Bigquery(config) => config.threads = threads,
            DbConfig::Trino(config) => config.threads = threads,
            DbConfig::Redshift(config) => config.threads = threads,
            DbConfig::DuckDB(config) => config.threads = threads,
            DbConfig::Datafusion(_) => (),
            DbConfig::Salesforce(_) => (),
            DbConfig::Spark(config) => config.threads = threads,
            DbConfig::Fabric(_) => (),
            DbConfig::Exasol(config) => config.threads = threads,
            DbConfig::ClickHouse(config) => config.threads = threads,
            DbConfig::Athena(config) => config.threads = threads,
            DbConfig::LakeCompute(config) => config.threads = threads,
            DbConfig::MotherDuck(config) => config.threads = threads,
        }
    }

    /// Redacts credentials nested inside a connection value, in place.
    ///
    /// Top-level secret keys never get here: `connection_keys_for` omits them.
    /// This handles secrets inside keys at any depth, including
    /// credential-looking query parameters from strings (e.g. DuckDB's
    /// `md:my_db?motherduck_token=...`).
    fn redact_nested_credentials(root: &mut dbt_yaml::Value) {
        /// Key segments (split on `_`) marking a key as a credential, so
        /// `motherduck_token` and `client_secret` are caught as well as bare `token` /
        /// `secret`. `secrets` is DuckDB's credential block. `key` catches `private_key`,
        /// `api_key` and the like.
        static CREDENTIAL_SEGMENTS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
            HashSet::from([
                "password",
                "token",
                "secret",
                "secrets",
                "passphrase",
                "key",
                "keyfile",
                "credential",
                "credentials",
            ])
        });

        static NON_CREDENTIAL_KEYS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
            HashSet::from([
                "token_uri",
                "access_key_id",
                // dbt-athena's `_connection_keys`: the key ID, not the secret key.
                "aws_access_key_id",
                "client_cert_key",
            ])
        });

        let mut stack = vec![root];
        while let Some(value) = stack.pop() {
            match value {
                dbt_yaml::Value::Mapping(map, _) => {
                    map.retain(|key, _| {
                        let Some(key) = key.as_str() else {
                            return true;
                        };
                        let key = key.to_ascii_lowercase();
                        NON_CREDENTIAL_KEYS.contains(key.as_str())
                            || !(key.split('_').any(|seg| CREDENTIAL_SEGMENTS.contains(seg)))
                    });
                    stack.extend(map.iter_mut().map(|(_, nested)| nested));
                }
                dbt_yaml::Value::Sequence(items, _) => stack.extend(items.iter_mut()),
                dbt_yaml::Value::String(s, _) => {
                    let redacted = s.split_once('?').and_then(|(base, query)| {
                        let kept = query.split('&').filter(|param| {
                            let name = param
                                .split_once('=')
                                .map_or(*param, |(name, _)| name)
                                .to_ascii_lowercase();
                            NON_CREDENTIAL_KEYS.contains(name.as_str())
                                || !name.split('_').any(|seg| CREDENTIAL_SEGMENTS.contains(seg))
                        });
                        // Only collect and join when something was dropped.
                        (kept.clone().count() != query.split('&').count()).then(|| {
                            let kept: Vec<&str> = kept.collect();
                            if kept.is_empty() {
                                base.to_string()
                            } else {
                                format!("{base}?{}", kept.join("&"))
                            }
                        })
                    });
                    if let Some(redacted) = redacted {
                        *s = redacted;
                    }
                }
                _ => {}
            }
        }
    }

    pub fn to_connection_mapping(&self) -> Result<dbt_yaml::Mapping, dbt_yaml::Error> {
        let connection_keys = self.get_connection_keys();
        let mapping = self.to_mapping()?;
        let filtered = mapping
            .into_iter()
            .filter(|(key, _)| {
                key.as_str()
                    .map(|s| connection_keys.contains(&s))
                    .unwrap_or(false)
            })
            .map(|(key, mut value)| {
                // A displayable key can still nest a credential, e.g. DuckDB's
                // `settings: {motherduck_token: ...}` or `path: md:db?motherduck_token=...`.
                Self::redact_nested_credentials(&mut value);
                (key, value)
            })
            .collect();
        Ok(filtered)
    }

    pub fn to_mapping(&self) -> Result<dbt_yaml::Mapping, dbt_yaml::Error> {
        let mut mapping = dbt_yaml::Mapping::default();

        // Convert self to YmlValue and return it as a YAML Mapping value
        let mut yml_value = self.to_yaml_value()?;
        let tmp = yml_value.as_mapping_mut().unwrap();
        std::mem::swap(tmp, &mut mapping);

        Ok(mapping)
    }

    pub fn get_aliases(&self) -> Vec<String> {
        // TODO: Implement Aliases for databases that need them. Snowflake does not need aliases.
        vec![]
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Serialize, Deserialize, DbtSchema)]
#[serde(rename_all = "snake_case")]
pub enum Execute {
    #[default]
    Remote,
    Sidecar,
    Service,
}

impl Display for Execute {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Execute::Remote => write!(f, "remote"),
            Execute::Sidecar => write!(f, "sidecar"),
            Execute::Service => write!(f, "service"),
        }
    }
}

impl std::str::FromStr for Execute {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "remote" => Ok(Execute::Remote),
            // "local" and "sidecar" both resolve to Sidecar; "local" is the
            // legacy string that predates the rename and must keep parsing.
            "local" | "sidecar" => Ok(Execute::Sidecar),
            _ => Err(format!("Invalid execute mode: {s}")),
        }
    }
}

impl Execute {
    pub fn is_default(&self) -> bool {
        matches!(self, Execute::Remote)
    }

    /// Map the `--compute` CLI flag to the effective `Execute` mode.
    ///
    /// The execute mode is fully determined by the CLI flag; no profile field
    /// participates. Adapter-specific defaults (e.g. Datafusion auto-promoting
    /// to `Inline`) are handled upstream in `validate_compute_for_adapter`.
    pub fn from_compute_flag(compute_flag: dbt_common::io_args::LocalExecutionBackendKind) -> Self {
        use dbt_common::io_args::LocalExecutionBackendKind;
        match compute_flag {
            LocalExecutionBackendKind::Remote => Execute::Remote,
            LocalExecutionBackendKind::Inline | LocalExecutionBackendKind::Worker => {
                Execute::Sidecar
            }
            LocalExecutionBackendKind::Service => Execute::Service,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, DbtSchema)]
#[serde(rename_all = "snake_case")]
pub struct DbTargets {
    #[serde(rename = "target", default = "default_target")]
    pub default_target: DefaultTargetName,
    pub outputs: HashMap<TargetName, YmlValue>,
}

fn default_target() -> String {
    "default".to_string()
}

/// Extend merge_strategies from `merge` crate
mod merge_strategies_extend {
    pub fn overwrite_always<T>(left: &mut T, right: T) {
        *left = right;
    }

    pub fn overwrite_option<T>(left: &mut Option<T>, right: Option<T>) {
        if left.is_none() {
            *left = right;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, DbtSchema, Merge)]
#[serde(rename_all = "snake_case")]
#[merge(strategy = merge_strategies_extend::overwrite_option)]
pub struct RedshiftDbConfig {
    // Configuration Parameters
    pub port: Option<StringOrInteger>, // Setting as Option but required as of dbt 1.7.1
    #[serde(alias = "dbname")] // Same as Postgres, it allows either dbname or database
    pub database: Option<String>, // Setting as Option but required as of dbt 1.7.1
    pub schema: Option<String>,        // Setting as Option but required as of dbt 1.7.1
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_timeout: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sslmode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub autocreate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub db_groups: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ra3_node: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub datasharing: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drop_without_cascade: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub autocommit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retries: Option<i64>,
    // Authentication Parameters (Password)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    pub host: Option<String>, // Setting as Option but required as of dbt 1.7.1
    pub user: Option<String>, // Setting as Option but required as of dbt 1.7.1
    #[serde(skip_serializing_if = "Option::is_none", alias = "pass")]
    pub password: Option<String>,
    // Authentication Parameters (IAM)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iam_profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_key_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret_access_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cluster_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_serverless: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serverless_work_group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serverless_acct_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads: Option<StringOrInteger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[merge(strategy = merge_strategies_extend::overwrite_always)]
    pub token_endpoint: Option<HashMap<String, YmlValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idc_region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idp_listen_port: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idc_client_display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idp_response_timeout: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, DbtSchema, Merge)]
#[merge(strategy = merge_strategies_extend::overwrite_option)]
#[serde(rename_all = "snake_case")]
pub struct SnowflakeDbConfig {
    // Configuration Parameters
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_session_keep_alive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads: Option<StringOrInteger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_tag: Option<QueryTag>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_all: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_on_database_errors: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_retries: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_timeout: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_timeout: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reuse_connections: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authenticator: Option<String>,
    // Authentication Parameters
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>, // Setting as Option but required as of dbt 1.7.1
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>, // Setting as Option but required as of dbt 1.7.1
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>, // Setting as Option but required as of dbt 1.7.1
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warehouse: Option<String>, // Setting as Option but required as of dbt 1.7.1
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata_warehouse: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adaptive_metadata_fetch: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>, // Setting as Option but required as of dbt 1.7.1
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_key_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_key_passphrase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_timezone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth_client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth_client_secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workload_identity_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workload_identity_entra_resource: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub s3_stage_vpce_dns_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<StringOrInteger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub driver_log_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub application_name: Option<String>,
    /// Removed field — kept only so that profiles containing it still parse.
    /// The value is ignored; a deprecation warning is emitted at startup.
    #[serde(default, skip_serializing)]
    #[schemars(skip)]
    #[merge(skip)]
    pub execute: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, DbtSchema, Merge)]
#[merge(strategy = merge_strategies_extend::overwrite_option)]
#[serde(rename_all = "snake_case")]
pub struct PostgresDbConfig {
    // Configuration Parameters
    pub port: Option<StringOrInteger>, // Setting as Option but required as of dbt 1.7.1
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(alias = "dbname")] // Postgres allows either dbname or database
    pub database: Option<String>,
    pub schema: Option<String>, // Setting as Option but required as of dbt 1.7.1
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads: Option<StringOrInteger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keepalives_idle: Option<StringOrInteger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retries: Option<StringOrInteger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sslmode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sslcert: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sslkey: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sslrootcert: Option<String>,
    // Authentication Parameters (Password)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    pub host: Option<String>, // Setting as Option but required as of dbt 1.7.1
    pub user: Option<String>, // Setting as Option but required as of dbt 1.7.1
    #[serde(skip_serializing_if = "Option::is_none", alias = "pass")]
    pub password: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, DbtSchema)]
#[serde(rename_all = "snake_case")]
pub enum BigqueryPriority {
    Batch,
    Interactive,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, DbtSchema, Merge)]
#[merge(strategy = merge_strategies_extend::overwrite_option)]
#[serde(rename_all = "snake_case")]
pub struct BigqueryDbConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads: Option<StringOrInteger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(alias = "project")]
    pub database: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(alias = "dataset")]
    pub schema: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<BigqueryPriority>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maximum_bytes_billed: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub impersonate_service_account: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyfile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retries: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyfile_json: Option<StringOrMap>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_read_api_endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compute_region: Option<String>,
    // TODO: support this https://docs.getdbt.com/docs/core/connect-data-platform/bigquery-setup
    pub dataproc_batch: Option<YmlValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dataproc_cluster_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gcs_bucket: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submission_method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_creation_timeout_seconds: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_execution_timeout_seconds: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reservation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_retries: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_retry_deadline_seconds: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workload_pool_provider_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_account_impersonation_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_endpoint: Option<YmlValue>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, DbtSchema, Merge)]
#[merge(strategy = merge_strategies_extend::overwrite_option)]
#[serde(rename_all = "snake_case")]
pub struct TrinoDbConfig {
    /// Authentication method (e.g. `none`, `ldap`, `oauth`, `jwt`, `certificate`, `kerberos`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    pub host: Option<String>, // Setting as Option but required as of dbt 1.7.1
    pub port: Option<StringOrInteger>, // Setting as Option but required as of dbt 1.7.1
    pub user: Option<String>, // Setting as Option but required as of dbt 1.7.1
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// The Trino catalog; `catalog` is accepted as the profile key (as in dbt-trino).
    #[serde(skip_serializing_if = "Option::is_none", alias = "catalog")]
    pub database: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads: Option<StringOrInteger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_scheme: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_tags: Option<StringOrArrayOfStrings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_headers: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_properties: Option<BTreeMap<String, YmlValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roles: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// CA bundle path, or a boolean toggling TLS verification.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cert: Option<YmlValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retries: Option<StringOrInteger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub impersonation_user: Option<String>,
    /// Whether connecting checks the credentials as well as reachability (default `true`).
    /// Set to `false` for servers that cannot answer the credentials check.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validate_connection: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, DbtSchema, Merge)]
#[merge(strategy = merge_strategies_extend::overwrite_option)]
#[serde(rename_all = "snake_case")]
pub struct DatafusionDbConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(default, skip_serializing)]
    #[schemars(skip)]
    #[merge(skip)]
    pub execute: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, DbtSchema, Merge)]
#[merge(strategy = merge_strategies_extend::overwrite_option)]
#[serde(rename_all = "snake_case")]
pub struct DatabricksDbConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(alias = "catalog", default = "default_databricks_database")]
    pub database: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub azure_client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub azure_client_secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub azure_tenant_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth_redirect_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth_scopes: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_tags: Option<YmlValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[merge(strategy = merge_strategies_extend::overwrite_always)]
    pub session_properties: Option<HashMap<String, YmlValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[merge(strategy = merge_strategies_extend::overwrite_always)]
    pub connection_parameters: Option<HashMap<String, YmlValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oidc_token_filepath: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[merge(strategy = merge_strategies_extend::overwrite_always)]
    pub compute: Option<HashMap<String, YmlValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_retries: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_timeout: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_all: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_max_idle: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads: Option<StringOrInteger>,
}

fn default_databricks_database() -> Option<String> {
    Some(DEFAULT_DATABRICKS_DATABASE.to_string())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, DbtSchema, Merge)]
#[merge(strategy = merge_strategies_extend::overwrite_option)]
#[serde(rename_all = "snake_case")]
pub struct SalesforceDbConfig {
    /// The method to use to authenticate with Salesforce.
    /// `jwt_bearer`, `username_password`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    // schema is not applicable here
    #[serde(alias = "data_space", default = "default_salesforce_database")]
    pub database: Option<String>,
    pub client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_key_path: Option<PathBuf>,
    pub login_url: Option<String>,
    pub username: Option<String>,
    #[serde(default = "default_data_transform_run_timeout")]
    pub data_transform_run_timeout: Option<i64>,
}

fn default_salesforce_database() -> Option<String> {
    Some("default".to_string())
}

fn default_data_transform_run_timeout() -> Option<i64> {
    Some(180000) // 3 mins
}

/// A DuckDB secret for the Secrets Manager.
/// Corresponds to upstream dbt-duckdb `Secret` dataclass.
/// Generates a `CREATE OR REPLACE SECRET` statement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, DbtSchema)]
#[serde(rename_all = "snake_case")]
pub struct DuckDbSecret {
    /// Secret type: s3, azure, gcs, r2, huggingface, etc.
    #[serde(rename = "type")]
    pub secret_type: String,
    /// Optional name. Auto-generated as `__dbt_secret_{index}` if omitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional provider (e.g., "credential_chain" for AWS default creds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Optional scope restriction (e.g., "s3://my-bucket").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Whether this is a persistent secret (survives restarts).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persistent: Option<bool>,
    /// All other key-value params become CREATE SECRET parameters.
    /// E.g., key_id, secret, region, endpoint, account_id, token, etc.
    #[serde(flatten)]
    pub params: HashMap<String, YmlValue>,
}

/// A DuckDB database attachment.
/// Corresponds to upstream dbt-duckdb `Attachment` dataclass.
/// Generates an `ATTACH IF NOT EXISTS` statement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, DbtSchema)]
#[serde(rename_all = "snake_case")]
pub struct DuckDbAttachment {
    /// Path to the database file or connection string.
    pub path: String,
    /// Alias name for the attached database.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// Database type (e.g., "duckdb", "sqlite", "postgres").
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub db_type: Option<String>,
    /// Whether to attach read-only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    /// Whether this attachment is a DuckLake database.
    /// Set to true to enable DuckLake-specific query generation (e.g., DROP without CASCADE).
    /// Not needed when the path uses the `ducklake:` scheme, but required for MotherDuck
    /// managed DuckLake where the path uses `md:` instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_ducklake: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, DbtSchema, Merge)]
#[merge(strategy = merge_strategies_extend::overwrite_option)]
#[serde(rename_all = "snake_case")]
pub struct LakeComputeConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Long-lived Fivetran personal access token, for `method: fivetran`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fivetran_credential: Option<String>,
    /// Fivetran public API base URL; only needed to reach a non-production one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fivetran_auth_url: Option<String>,
    /// Where Lake Compute writes models: `mdls` for MDLS, `horizon` for the
    /// profile's Snowflake output, or the name of a catalog. When omitted, models
    /// write to the profile's default output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_catalog: Option<String>,
    /// Days a minted Snowflake PAT stays valid before it needs re-minting.
    /// Only applies when lake compute mints a PAT for Horizon catalog access
    /// (i.e. non-keypair auth on the native Snowflake target). Default: 30.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snowflake_pat_duration_days: Option<i64>,
    /// BigQuery connection, in `project.location.connection_id` form.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bigquery_connection: Option<String>,
    /// How many times opening a connection that fails with a transient error is
    /// retried. Default: `retries`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_retries: Option<i64>,
    /// How many times a query that fails with a transient error is retried.
    /// Default: `retries`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_retries: Option<i64>,
    /// Default of `connect_retries` and `query_retries`. Default: 5.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retries: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads: Option<StringOrInteger>,
}

/// DuckDB adapter configuration
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, DbtSchema, Merge)]
#[merge(strategy = merge_strategies_extend::overwrite_option)]
#[serde(rename_all = "snake_case")]
pub struct DuckDbConfig {
    /// Path to the DuckDB database file. Defaults to in-memory (:memory:)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Database name (defaults to the name DuckDB derives from `path`)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// Schema name (defaults to "main")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Extensions to load (e.g., ["httpfs", "parquet"] or [{name: "duckpgq", repo: "community"}])
    #[serde(skip_serializing_if = "Option::is_none")]
    #[merge(strategy = merge_strategies_extend::overwrite_always)]
    pub extensions: Option<Vec<DuckDbExtension>>,
    /// DuckDB configuration settings (e.g., {"memory_limit": "4GB"})
    #[serde(skip_serializing_if = "Option::is_none")]
    #[merge(strategy = merge_strategies_extend::overwrite_always)]
    pub settings: Option<HashMap<String, YmlValue>>,
    /// Number of threads
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads: Option<StringOrInteger>,
    /// Secrets to register with DuckDB's Secrets Manager.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[merge(strategy = merge_strategies_extend::overwrite_always)]
    pub secrets: Option<Vec<DuckDbSecret>>,
    /// External databases to attach.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[merge(strategy = merge_strategies_extend::overwrite_always)]
    pub attach: Option<Vec<DuckDbAttachment>>,
    /// Whether the primary database is a DuckLake database.
    /// Set to true to enable DuckLake-specific query generation (e.g., DROP without CASCADE).
    /// Not needed when the path uses the `ducklake:` scheme, but required for MotherDuck
    /// managed DuckLake where the path uses `md:` instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_ducklake: Option<bool>,
    /// Root path for external materializations (defaults to ".")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_root: Option<String>,
    /// The Python interpreter that runs Python models: a path, or a name on `PATH`.
    /// Default: the active virtual environment, then the interpreter that runs dbt,
    /// then `python3` on `PATH`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub python_executable: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub okta_auth_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub okta_token_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub okta_client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, DbtSchema)]
pub enum SparkMethod {
    #[serde(rename = "thrift")]
    ThriftBinary,
    #[serde(rename = "http")]
    ThriftHttp,
    #[serde(rename = "livy")]
    Livy,
    #[serde(rename = "spark-connect")]
    SparkConnect,
    // TODO: EMR StartJob (?)
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, DbtSchema)]
pub enum SparkPlatformHint {
    #[serde(rename = "aws_emr_serverless")]
    AwsEmrServerless,
    #[serde(rename = "aws_emr_eks")]
    AwsEmrEks,
    #[serde(rename = "fabric_lakehouse")]
    FabricLakehouse,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Serialize, Deserialize, DbtSchema)]
pub enum SparkAuth {
    #[serde(rename = "NOSASL")]
    NoSasl,
    #[serde(rename = "CUSTOM")]
    SaslCustom,
    #[serde(rename = "KERBEROS")]
    SaslKerberos,
    #[serde(rename = "LDAP")]
    SaslLdap,
    #[default]
    #[serde(rename = "NONE")]
    SaslNone,
    #[serde(rename = "PLAIN")]
    SaslPlain,
    #[serde(rename = "BASIC")]
    Basic,
    #[serde(rename = "TOKEN")]
    Token,
    #[serde(rename = "AWS_SIGV4")]
    AwsSigV4,
}

impl Display for SparkAuth {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::NoSasl => write!(f, "NOSASL"),
            Self::SaslCustom => write!(f, "CUSTOM"),
            Self::SaslKerberos => write!(f, "KERBEROS"),
            Self::SaslLdap => write!(f, "LDAP"),
            Self::SaslNone => write!(f, "NONE"),
            Self::SaslPlain => write!(f, "PLAIN"),
            Self::Basic => write!(f, "BASIC"),
            Self::AwsSigV4 => write!(f, "AWS_SIGV4"),
            Self::Token => write!(f, "TOKEN"),
        }
    }
}

impl std::str::FromStr for SparkAuth {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "CUSTOM" => Ok(Self::SaslCustom),
            "KERBEROS" => Ok(Self::SaslKerberos),
            "LDAP" => Ok(Self::SaslLdap),
            "NONE" => Ok(Self::SaslNone),
            "NOSASL" => Ok(Self::NoSasl),
            "PLAIN" => Ok(Self::SaslPlain),
            "BASIC" => Ok(Self::Basic),
            "TOKEN" => Ok(Self::Token),
            "AWS_SIGV4" => Ok(Self::AwsSigV4),
            _ => Err(format!("Invalid Spark auth mode: {s}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, DbtSchema, Merge)]
#[merge(strategy = merge_strategies_extend::overwrite_option)]
#[serde(rename_all = "snake_case")]
pub struct SparkDbConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<SparkAuth>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub use_ssl: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<SparkMethod>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", alias = "token")]
    pub password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kerberos_service_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform_hint: Option<SparkPlatformHint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[merge(strategy = merge_strategies_extend::overwrite_always)]
    pub server_side_parameters: Option<HashMap<String, YmlValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads: Option<StringOrInteger>,

    /// Fabric API base endpoint. Defaults to `https://api.fabric.microsoft.com/v1`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// GUID of the Fabric workspace.
    #[serde(skip_serializing_if = "Option::is_none", alias = "workspace_id")]
    pub workspaceid: Option<String>,
    /// Display name of the lakehouse.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lakehouse: Option<String>,
    /// GUID of the lakehouse.
    #[serde(skip_serializing_if = "Option::is_none", alias = "lakehouse_id")]
    pub lakehouseid: Option<String>,
    /// Schema-enabled lakehouse: the lakehouse becomes the database and
    /// relations are 3-part `lakehouse.schema.table`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lakehouse_schemas: Option<bool>,
    /// Entra ID credential selection: `CLI` (default) | `SPN` | `default` |
    /// `environment` | `managed_identity`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authentication: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_scope: Option<String>,
    // TODO: python supports some extra properties:
    // - cluster
    // - connect_retries
    // - connect_timeout
    // - connection_string_suffix
    // - database (same as schema)
    // - driver
    // - organization
    // - poll_interval
    // - query_retries
    // - query_timeout
    // - retry_all
    // - token
}

impl SparkDbConfig {
    pub fn is_fabric_lakehouse(&self) -> bool {
        self.method == Some(SparkMethod::Livy)
            && self.platform_hint == Some(SparkPlatformHint::FabricLakehouse)
    }

    /// Schema-enabled lakehouses put the lakehouse in the database slot
    /// (3-part naming); classic lakehouses and plain Spark have no database.
    pub fn database(&self) -> Option<&String> {
        if self.lakehouse_schemas == Some(true) {
            self.lakehouse.as_ref()
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, DbtSchema, Merge)]
#[merge(strategy = merge_strategies_extend::overwrite_option)]
#[serde(rename_all = "snake_case")]
pub struct FabricDbConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>, // TODO: this seems to be ODBC related... keep it?
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(alias = "server")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "UID", alias = "user", alias = "username")]
    pub user: Option<String>, // default = None
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "PWD", alias = "pass", alias = "password")]
    pub password: Option<String>, // default = None
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(alias = "trusted_connection")]
    pub windows_login: Option<bool>, // default = False
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(alias = "SQL_ATTR_TRACE")]
    pub trace_flag: Option<bool>, // default = False
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>, // default = None
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(alias = "app_id")]
    pub client_id: Option<String>, // default = None
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(alias = "app_secret")]
    pub client_secret: Option<String>, // default = None
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>, // default = None
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token_expires_on: Option<String>, // default = 0 | Added for access token expiration for oAuth and integration tests scenarios.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(alias = "auth")]
    pub authentication: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encrypt: Option<bool>, // default = True  | default value in MS ODBC Driver 18 as well
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(alias = "TrustServerCertificate")]
    pub trust_cert: Option<bool>, // default = False  | default value in MS ODBC Driver 18 as well
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retries: Option<i64>, // default = 3
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(alias = "schema_auth")]
    pub schema_authorization: Option<String>, // default = None
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login_timeout: Option<i64>, // default = 0
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_timeout: Option<i64>, // default = 0
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>, // default = None
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warehouse_snapshot_name: Option<String>, // default = None
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warehouse_snapshot_id: Option<String>, // default = None
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_timestamp: Option<String>, // default = None
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_url: Option<String>, // default = "https://api.fabric.microsoft.com/v1"
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, DbtSchema, Merge)]
#[merge(strategy = merge_strategies_extend::overwrite_option)]
#[serde(rename_all = "snake_case")]
pub struct ExasolDbConfig {
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", alias = "pass")]
    pub password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<StringOrInteger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    pub schema: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encryption: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certificate_validation: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certificate_fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_timeout: Option<StringOrInteger>,
    /// Per-statement execution timeout in seconds (0 = no limit)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_timeout: Option<StringOrInteger>,
    /// Idle connection timeout in seconds
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout: Option<StringOrInteger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads: Option<StringOrInteger>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, DbtSchema, Merge)]
#[merge(strategy = merge_strategies_extend::overwrite_option)]
#[serde(rename_all = "snake_case")]
pub struct ClickHouseDbConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_schema"
    )]
    pub schema: Option<String>,

    /// Auto-detected from `port` and `secure` when not set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_host"
    )]
    pub host: Option<String>,

    /// Auto-detected from `driver` and `secure` when not set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<StringOrInteger>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_user"
    )]
    pub user: Option<String>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        alias = "pass",
        default = "default_clickhouse_empty_string"
    )]
    pub password: Option<String>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_empty_string"
    )]
    pub cluster: Option<String>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_true"
    )]
    pub verify: Option<bool>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_false"
    )]
    pub secure: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_cert: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_cert_key: Option<String>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_retries"
    )]
    pub retries: Option<i64>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_empty_string"
    )]
    pub compression: Option<String>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_connect_timeout"
    )]
    pub connect_timeout: Option<i64>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_send_receive_timeout"
    )]
    pub send_receive_timeout: Option<i64>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_false"
    )]
    pub cluster_mode: Option<bool>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_false"
    )]
    pub use_lw_deletes: Option<bool>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_true"
    )]
    pub check_exchange: Option<bool>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_local_suffix"
    )]
    pub local_suffix: Option<String>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_empty_string"
    )]
    pub local_db_prefix: Option<String>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_false"
    )]
    pub allow_automatic_deduplication: Option<bool>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_custom_settings"
    )]
    #[merge(strategy = merge_strategies_extend::overwrite_always)]
    pub custom_settings: Option<HashMap<String, YmlValue>>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_empty_string"
    )]
    pub database_engine: Option<String>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_threads"
    )]
    pub threads: Option<StringOrInteger>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_sync_request_timeout"
    )]
    pub sync_request_timeout: Option<i64>,

    #[serde(
        skip_serializing_if = "Option::is_none",
        default = "default_clickhouse_compress_block_size"
    )]
    pub compress_block_size: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, DbtSchema, Merge)]
#[merge(strategy = merge_strategies_extend::overwrite_option)]
#[serde(rename_all = "snake_case")]
pub struct MotherDuckDbConfig {
    /// Optional explicit server host. Without it the driver derives the hostname
    /// from `region`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<StringOrInteger>,
    /// Not a MotherDuck setting. Passed through so auth parse can reject it.
    #[serde(alias = "username", skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    pub token: Option<String>,
    /// Authentication method. Only `token` is supported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    pub database: Option<String>,
    pub schema: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sslrootcert: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_timeout: Option<StringOrInteger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings: Option<HashMap<String, YmlValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads: Option<StringOrInteger>,
    /// MotherDuck region. Required even with `host`: tokens are keyed by
    /// region, so the region must always be given.
    pub region: Option<String>,
    /// `single` attaches the named database. `workspace` attaches every
    /// database in the account. Default `single`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attach_mode: Option<String>,
    /// Passed to the driver as `adbc.motherduck.session_name`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    /// Options for Python models, which run as MotherDuck Flights.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flights: Option<MotherDuckFlightConfig>,
}

/// The `flights:` block of a MotherDuck profile. A model's `packages` and
/// `instance_type` configs override this block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, DbtSchema)]
#[serde(rename_all = "snake_case")]
pub struct MotherDuckFlightConfig {
    /// Name of the MotherDuck access token that the Flight connects with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token_name: Option<String>,
    /// How long MotherDuck lets a run go on before it stops the run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_runtime_sec: Option<i64>,
    /// How long dbt waits for a run before it cancels the run. Default 3600.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_sec: Option<u64>,
    /// Seconds between two checks of the run's status. Default 2.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poll_interval_sec: Option<f64>,
    /// How many lines of the run's log an error quotes. Default 0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_lines: Option<u64>,
    /// Link to the run's log in an error, with `{flight_id}` and `{run_number}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_url_template: Option<String>,
    /// Packages to install for every Python model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requirements: Option<Vec<String>>,
    /// Version of the `duckdb` package in the Flight.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duckdb_version: Option<String>,
    /// Size of the machine that runs the Flight: `F4`, `F8`, `F16` or `F32`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_type: Option<String>,
}

fn default_clickhouse_schema() -> Option<String> {
    Some("default".to_string())
}

fn default_clickhouse_host() -> Option<String> {
    Some("localhost".to_string())
}

fn default_clickhouse_user() -> Option<String> {
    Some("default".to_string())
}

fn default_clickhouse_empty_string() -> Option<String> {
    Some(String::new())
}

fn default_clickhouse_true() -> Option<bool> {
    Some(true)
}

fn default_clickhouse_false() -> Option<bool> {
    Some(false)
}

fn default_clickhouse_retries() -> Option<i64> {
    Some(1)
}

fn default_clickhouse_connect_timeout() -> Option<i64> {
    Some(10)
}

fn default_clickhouse_send_receive_timeout() -> Option<i64> {
    Some(300)
}

fn default_clickhouse_local_suffix() -> Option<String> {
    Some("_local".to_string())
}

fn default_clickhouse_custom_settings() -> Option<HashMap<String, YmlValue>> {
    Some(HashMap::new())
}

fn default_clickhouse_threads() -> Option<StringOrInteger> {
    Some(StringOrInteger::Integer(1))
}

fn default_clickhouse_sync_request_timeout() -> Option<i64> {
    Some(5)
}

fn default_clickhouse_compress_block_size() -> Option<i64> {
    Some(1_048_576)
}

/// Glue catalog when `database` is unset; dbt-auth reads this same default.
pub const DEFAULT_ATHENA_CATALOG: &str = "awsdatacatalog";

/// dbt-athena credentials, including fields dbt-auth rejects so they are not dropped first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, DbtSchema, Merge)]
#[merge(strategy = merge_strategies_extend::overwrite_option)]
#[serde(rename_all = "snake_case")]
pub struct AthenaDbConfig {
    pub region_name: Option<String>,
    pub s3_staging_dir: Option<String>,
    /// Glue catalog; dbt-athena accepts `catalog` as an alias (`_ALIASES`).
    #[serde(skip_serializing_if = "Option::is_none", alias = "catalog")]
    pub database: Option<String>,
    pub schema: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aws_profile_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aws_access_key_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aws_secret_access_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aws_session_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_workgroup_check: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assume_role_arn: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assume_role_external_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assume_role_session_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assume_role_duration_seconds: Option<StringOrInteger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poll_interval: Option<YmlValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub debug_query_state: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_retries: Option<StringOrInteger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_boto3_retries: Option<StringOrInteger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_iceberg_retries: Option<StringOrInteger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub s3_data_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub s3_data_naming: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub s3_tmp_table_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spark_work_group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seed_s3_upload_args: Option<HashMap<String, YmlValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lf_tags_database: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_manager: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads: Option<StringOrInteger>,
}

#[derive(Serialize, DbtSchema)]
#[serde(untagged)]
#[serde(rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum TargetContext {
    Snowflake(SnowflakeTargetEnv),
    Trino(TrinoTargetEnv),
    Datafusion(DatafusionTargetEnv),
    Postgres(PostgresTargetEnv),
    Bigquery(BigqueryTargetEnv),
    Databricks(DatabricksTargetEnv),
    Redshift(RedshiftTargetEnv),
    Salesforce(SalesforceTargetEnv),
    DuckDB(DuckDbTargetEnv),
    Spark(SparkTargetEnv),
    Fabric(FabricTargetEnv),
    Exasol(ExasolTargetEnv),
    ClickHouse(ClickHouseTargetEnv),
    MotherDuck(MotherDuckTargetEnv),
    Athena(AthenaTargetEnv),
    // Add other variants as needed
}

#[derive(Serialize, DbtSchema)]
#[serde(rename_all = "snake_case")]
pub struct TrinoTargetEnv {
    pub host: Option<String>,
    pub user: Option<String>,
    pub method: Option<String>,
    pub client_tags: Option<Vec<String>>,
    pub __common__: CommonTargetContext,
}

#[derive(Serialize, DbtSchema)]
#[serde(rename_all = "snake_case")]
pub struct DatafusionTargetEnv {
    pub database: String,
    pub __common__: CommonTargetContext,
}

#[derive(Serialize, DbtSchema)]
#[serde(rename_all = "snake_case")]
pub struct PostgresTargetEnv {
    pub dbname: String,
    pub host: String,
    pub user: String,
    pub port: StringOrInteger,
    pub __common__: CommonTargetContext,
}

#[derive(Serialize, DbtSchema)]
pub struct SnowflakeTargetEnv {
    pub account: String,
    pub user: Option<String>,
    pub warehouse: Option<String>,
    pub metadata_warehouse: Option<String>,
    pub adaptive_metadata_fetch: Option<bool>,
    pub role: Option<String>,
    pub authenticator: Option<String>,
    pub oauth_client_id: Option<String>,
    pub workload_identity_provider: Option<String>,
    pub workload_identity_entra_resource: Option<String>,
    pub query_tag: Option<QueryTag>,
    pub client_session_keep_alive: bool, // Default: false
    pub host: Option<String>,
    pub port: Option<StringOrInteger>,
    pub protocol: Option<String>,
    pub proxy_host: Option<String>,
    pub proxy_port: Option<StringOrInteger>,
    pub insecure_mode: bool,  // Default: false
    pub connect_retries: i64, // Default: 1
    pub connect_timeout: Option<i64>,
    pub request_timeout: Option<i64>,
    pub retry_on_database_errors: bool, // Default: false
    pub retry_all: bool,                // Default: false
    pub reuse_connections: Option<bool>,
    pub s3_stage_vpce_dns_name: Option<String>,
    pub __common__: CommonTargetContext,
}

#[derive(Serialize, DbtSchema)]
#[serde(rename_all = "snake_case")]
pub struct BigqueryTargetEnv {
    pub project: String,
    pub dataset: String,
    pub client_id: Option<String>,
    pub compute_region: Option<String>,
    pub dataproc_batch: Option<YmlValue>,
    pub dataproc_cluster_name: Option<String>,
    pub dataproc_region: Option<String>,
    pub execution_project: Option<String>,
    pub gcs_bucket: Option<String>,
    pub impersonate_service_account: Option<String>,
    pub job_creation_timeout_seconds: Option<i64>,
    pub job_execution_timeout_seconds: Option<i64>,
    pub reservation: Option<String>,
    pub job_retries: Option<i64>,
    pub job_retry_deadline_seconds: Option<i64>,
    pub location: Option<String>,
    pub maximum_bytes_billed: Option<i64>,
    pub method: Option<String>,
    pub priority: Option<BigqueryPriority>,
    pub quota_project: Option<String>,
    pub retries: Option<i64>,
    pub target_name: Option<String>,
    pub timeout_seconds: Option<i64>,
    pub token_uri: Option<String>,
    pub __common__: CommonTargetContext,
}

#[derive(Serialize, DbtSchema)]
pub struct CommonTargetContext {
    pub database: String,
    pub schema: String,
    #[serde(rename = "type")]
    pub type_: String,
    pub threads: Option<u16>,
}

#[derive(Serialize, DbtSchema)]
pub struct DatabricksTargetEnv {
    pub host: Option<String>,
    pub http_path: Option<String>,
    pub catalog: Option<String>,
    pub __common__: CommonTargetContext,
}

#[derive(Serialize, DbtSchema)]
pub struct RedshiftTokenEndpoint {
    pub r#type: String,
    pub request_url: String,
    pub idp_auth_credentials: Option<String>,
    pub request_data: String,
}

#[derive(Serialize, DbtSchema)]
pub struct RedshiftTargetEnv {
    pub host: String,
    pub user: Option<String>,
    pub port: StringOrInteger,
    pub method: Option<String>,
    pub cluster_id: Option<String>,
    pub iam_profile: Option<String>,
    pub sslmode: Option<String>,
    pub region: Option<String>,
    pub autocreate: bool,
    pub db_groups: Option<Vec<String>>,
    pub ra3_node: Option<bool>,
    pub datasharing: Option<bool>,
    pub drop_without_cascade: Option<bool>,
    pub connect_timeout: Option<i64>,
    pub role: Option<String>,
    pub retries: i64,
    pub autocommit: Option<bool>,
    pub dbname: String,
    pub __common__: CommonTargetContext,
    pub retry_all: bool,
    pub access_key_id: Option<String>,
    pub is_serverless: Option<bool>,
    pub serverless_work_group: Option<String>,
    pub serverless_acct_id: Option<String>,
    pub token_endpoint: Option<HashMap<String, YmlValue>>,
    pub idc_region: Option<String>,
    pub issuer_url: Option<String>,
    pub idp_listen_port: Option<i64>,
    pub idc_client_display_name: Option<String>,
    pub idp_response_timeout: Option<i64>,
}

#[derive(Serialize, DbtSchema)]
pub struct SalesforceTargetEnv {
    pub __common__: CommonTargetContext,
}

#[derive(Serialize, DbtSchema)]
pub struct DuckDbTargetEnv {
    pub path: Option<String>,
    pub __common__: CommonTargetContext,
}

#[derive(Serialize, DbtSchema)]
pub struct MotherDuckTargetEnv {
    pub __common__: CommonTargetContext,
}

#[derive(Serialize, DbtSchema)]
pub struct SparkTargetEnv {
    pub __common__: CommonTargetContext,
    pub method: SparkMethod,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub auth: SparkAuth,
    pub use_ssl: bool,
    pub kerberos_service_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform_hint: Option<SparkPlatformHint>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspaceid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lakehouse: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lakehouseid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lakehouse_schemas: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authentication: Option<String>,
}

#[derive(Serialize, DbtSchema)]
pub struct FabricTargetEnv {
    pub __common__: CommonTargetContext,
    pub authentication: String,
    // TODO: ...
}

#[derive(Serialize, DbtSchema)]
#[serde(rename_all = "snake_case")]
pub struct ExasolTargetEnv {
    pub host: Option<String>,
    pub user: Option<String>,
    pub __common__: CommonTargetContext,
}

#[derive(Serialize, DbtSchema)]
#[serde(rename_all = "snake_case")]
pub struct ClickHouseTargetEnv {
    pub driver: Option<String>,
    pub host: Option<String>,
    pub port: Option<StringOrInteger>,
    pub user: Option<String>,
    pub retries: Option<i64>,
    pub cluster: Option<String>,
    pub database_engine: Option<String>,
    pub cluster_mode: Option<bool>,
    pub secure: Option<bool>,
    pub verify: Option<bool>,
    pub connect_timeout: Option<i64>,
    pub send_receive_timeout: Option<i64>,
    pub sync_request_timeout: Option<i64>,
    pub compress_block_size: Option<i64>,
    pub compression: Option<String>,
    pub check_exchange: Option<bool>,
    pub custom_settings: Option<HashMap<String, YmlValue>>,
    pub use_lw_deletes: Option<bool>,
    pub allow_automatic_deduplication: Option<bool>,
    pub local_suffix: Option<String>,
    pub local_db_prefix: Option<String>,
    pub __common__: CommonTargetContext,
}

#[derive(Serialize, DbtSchema)]
#[serde(rename_all = "snake_case")]
pub struct AthenaTargetEnv {
    pub region_name: Option<String>,
    pub s3_staging_dir: Option<String>,
    pub work_group: Option<String>,
    pub aws_profile_name: Option<String>,
    pub __common__: CommonTargetContext,
}

/// The location type of a DuckDB database path.
#[derive(Debug, Clone, PartialEq)]
pub enum DuckDBLocation<'a> {
    /// In-memory database (`:memory:` or no path).
    Memory,
    /// MotherDuck cloud database (`md:` or `motherduck:` prefix).
    Motherduck { url: &'a str },
    /// Local filesystem database file.
    Filesystem { path: &'a str },
}

/// Parsed information about a DuckDB connection path.
#[derive(Debug, Clone, PartialEq)]
pub struct DuckDBPathInfo<'a> {
    pub location: DuckDBLocation<'a>,
    /// The effective database name derived from the path.
    pub database: &'a str,
    /// Whether the path uses the `ducklake:` scheme.
    pub is_ducklake: bool,
}

impl<'a> DuckDBPathInfo<'a> {
    /// Parse a DuckDB connection path into its component parts.
    ///
    /// Handles a single `ducklake:` prefix, MotherDuck (`md:` / `motherduck:`)
    /// URLs, `:memory:`, and filesystem paths.
    pub fn parse_path(path: Option<&'a str>) -> Self {
        let Some(effective) = path else {
            return Self {
                location: DuckDBLocation::Memory,
                database: "memory",
                is_ducklake: false,
            };
        };

        // Strip a single `ducklake:` prefix.
        let (is_ducklake, effective) = match effective.strip_prefix("ducklake:") {
            Some(inner) => (true, inner),
            None => (false, effective),
        };

        if effective == ":memory:" || effective.is_empty() {
            return Self {
                location: DuckDBLocation::Memory,
                database: "memory",
                is_ducklake,
            };
        }

        // Check for MotherDuck prefix.
        let lower = effective.to_lowercase();
        let md_prefix_len = if lower.starts_with("motherduck:") {
            Some("motherduck:".len())
        } else if lower.starts_with("md:") {
            Some("md:".len())
        } else {
            None
        };

        if let Some(prefix_len) = md_prefix_len {
            let stripped = &effective[prefix_len..];
            let name = stripped.split('?').next().unwrap_or("");
            let database = if name.is_empty() { "my_db" } else { name };
            return Self {
                location: DuckDBLocation::Motherduck { url: effective },
                database,
                is_ducklake,
            };
        }

        // Filesystem path — derive database name from file stem.
        let database = std::path::Path::new(effective)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("main");
        Self {
            location: DuckDBLocation::Filesystem { path: effective },
            database,
            is_ducklake,
        }
    }
}

/// Builds the target context for a `spark` profile. Microsoft Fabric Lakehouse
/// targets default the host to the Fabric API endpoint, and a
/// schema-enabled lakehouse occupies the database slot.
fn spark_target_context(
    config: SparkDbConfig,
    adapter_type: String,
) -> Result<TargetContext, String> {
    let is_fabric_lakehouse = config.is_fabric_lakehouse();
    let database = config.database().cloned().unwrap_or_default();
    let method = config.method.ok_or_else(|| missing("method"))?;
    let host = match config.host {
        Some(host) => host,
        None if is_fabric_lakehouse => "api.fabric.microsoft.com".to_string(),
        None => return Err(missing("host")),
    };
    Ok(TargetContext::Spark(SparkTargetEnv {
        method,
        host,
        port: config.port.unwrap_or(10000),
        user: config.user.unwrap_or_default(),
        password: config.password.unwrap_or_default(),

        kerberos_service_name: config.kerberos_service_name.unwrap_or_default(),
        use_ssl: config.use_ssl.unwrap_or(false),
        auth: config.auth.unwrap_or_default(),
        platform_hint: config.platform_hint,

        endpoint: config.endpoint,
        workspaceid: config.workspaceid,
        lakehouse: config.lakehouse,
        lakehouseid: config.lakehouseid,
        lakehouse_schemas: config.lakehouse_schemas,
        authentication: config.authentication,

        __common__: CommonTargetContext {
            database,
            schema: config.schema.ok_or_else(|| missing("schema"))?,
            type_: adapter_type,
            threads: None,
        },
    }))
}

fn missing(field: &str) -> String {
    format!("In file `profiles.yml`, field `{field}` is required.")
}

fn threads_from_profile(threads: Option<StringOrInteger>) -> Result<Option<u16>, String> {
    match threads {
        Some(StringOrInteger::String(threads)) => threads
            .parse::<u16>()
            .map(Some)
            .map_err(|_| "threads must be a positive integer".to_string()),
        Some(StringOrInteger::Integer(threads)) => Ok(Some(threads as u16)),
        None => Ok(None),
    }
}

fn athena_target_context(
    config: Box<AthenaDbConfig>,
    adapter_type: String,
) -> Result<TargetContext, String> {
    Ok(TargetContext::Athena(AthenaTargetEnv {
        region_name: config.region_name.clone(),
        s3_staging_dir: config.s3_staging_dir.clone(),
        work_group: config.work_group.clone(),
        aws_profile_name: config.aws_profile_name.clone(),
        __common__: CommonTargetContext {
            database: config
                .database
                .clone()
                .unwrap_or_else(|| DEFAULT_ATHENA_CATALOG.to_string()),
            schema: config.schema.ok_or_else(|| missing("schema"))?,
            type_: adapter_type,
            threads: threads_from_profile(config.threads)?,
        },
    }))
}

// This target context is only to be used in rendering yml's
// See: https://docs.getdbt.com/reference/dbt-jinja-functions/target
impl TryFrom<DbConfig> for TargetContext {
    type Error = String;

    fn try_from(db_config: DbConfig) -> Result<Self, Self::Error> {
        let adapter_type = db_config.adapter_type().to_string();
        match db_config {
            // Snowflake case
            DbConfig::Snowflake(config) => {
                let database = config.database.ok_or_else(|| missing("database"))?;
                Ok(TargetContext::Snowflake(SnowflakeTargetEnv {
                    account: config.account.ok_or_else(|| missing("account"))?,
                    user: config.user,
                    warehouse: config.warehouse,
                    metadata_warehouse: config.metadata_warehouse,
                    adaptive_metadata_fetch: config.adaptive_metadata_fetch,
                    role: config.role.clone(),
                    authenticator: config.authenticator,
                    oauth_client_id: config.oauth_client_id,
                    workload_identity_provider: config.workload_identity_provider,
                    workload_identity_entra_resource: config.workload_identity_entra_resource,
                    query_tag: config.query_tag,
                    client_session_keep_alive: config.client_session_keep_alive.unwrap_or(false),
                    host: config.host,
                    port: config.port,
                    protocol: config.protocol,
                    connect_retries: config.connect_retries.unwrap_or(1),
                    connect_timeout: config.connect_timeout,
                    request_timeout: config.request_timeout,
                    retry_on_database_errors: config.retry_on_database_errors.unwrap_or(false),
                    retry_all: config.retry_all.unwrap_or(false),
                    reuse_connections: config.reuse_connections,
                    s3_stage_vpce_dns_name: config.s3_stage_vpce_dns_name,
                    __common__: CommonTargetContext {
                        database,
                        schema: config.schema.ok_or_else(|| missing("schema"))?,
                        type_: adapter_type,
                        threads: match config.threads {
                            Some(StringOrInteger::String(threads)) => {
                                Some(threads.parse::<u16>().map_err(|_| {
                                    "threads must be a positive integer".to_string()
                                })?)
                            }
                            Some(StringOrInteger::Integer(threads)) => Some(threads as u16),
                            None => None,
                        },
                    },
                    proxy_host: None,
                    proxy_port: None,
                    insecure_mode: false,
                }))
            }

            // Trino case
            DbConfig::Trino(config) => {
                let database = config.database.ok_or_else(|| missing("database"))?;
                Ok(TargetContext::Trino(TrinoTargetEnv {
                    host: config.host.clone(),
                    user: config.user.clone(),
                    method: config.method.clone(),
                    client_tags: config.client_tags.clone().map(Vec::from),
                    __common__: CommonTargetContext {
                        database,
                        schema: config.schema.ok_or_else(|| missing("schema"))?,
                        type_: adapter_type,
                        threads: match config.threads {
                            Some(StringOrInteger::String(threads)) => {
                                Some(threads.parse::<u16>().map_err(|_| {
                                    "threads must be a positive integer".to_string()
                                })?)
                            }
                            Some(StringOrInteger::Integer(threads)) => Some(threads as u16),
                            None => None,
                        },
                    },
                }))
            }

            // Datafusion case
            DbConfig::Datafusion(config) => {
                let database = config.database.ok_or_else(|| missing("database"))?;
                Ok(TargetContext::Datafusion(DatafusionTargetEnv {
                    database: database.clone(),
                    __common__: CommonTargetContext {
                        database,
                        schema: config.schema.ok_or_else(|| missing("schema"))?,
                        type_: adapter_type,
                        threads: None, // Assuming Datafusion does not have threads configuration
                    },
                }))
            }

            DbConfig::Postgres(config) => {
                let database = config
                    .database
                    .ok_or_else(|| missing("dbname or database"))?;
                Ok(TargetContext::Postgres(PostgresTargetEnv {
                    dbname: database.clone(),
                    host: config.host.ok_or_else(|| missing("host"))?,
                    user: config.user.ok_or_else(|| missing("user"))?,
                    port: config.port.ok_or_else(|| missing("port"))?,
                    __common__: CommonTargetContext {
                        database,
                        schema: config.schema.ok_or_else(|| missing("schema"))?,
                        type_: adapter_type,
                        threads: None,
                    },
                }))
            }

            // Bigquery case
            DbConfig::Bigquery(config) => {
                // v1 rejects a profile that sets both a key and its legacy alias. v2 keeps loading
                // it so existing projects don't break, uses the canonical key, and warns.
                if let (Some(retries), Some(job_retries)) = (config.retries, config.job_retries) {
                    static WARN_DUPLICATE_RETRIES: Once = Once::new();
                    WARN_DUPLICATE_RETRIES.call_once(|| {
                        emit_warn_log_message(
                            ErrorCode::DuplicateConfigKey,
                            format!(
                                "BigQuery profile sets both `job_retries` ({job_retries}) and its \
                                 legacy alias `retries` ({retries}); using `job_retries` \
                                 ({job_retries}) and ignoring `retries`. Remove `retries` from \
                                 profiles.yml."
                            ),
                        )
                    });
                }
                if let (Some(timeout), Some(job_execution_timeout)) =
                    (config.timeout_seconds, config.job_execution_timeout_seconds)
                {
                    static WARN_DUPLICATE_TIMEOUT: Once = Once::new();
                    WARN_DUPLICATE_TIMEOUT.call_once(|| {
                        emit_warn_log_message(
                            ErrorCode::DuplicateConfigKey,
                            format!(
                                "BigQuery profile sets both `job_execution_timeout_seconds` \
                                 ({job_execution_timeout}) and its legacy alias \
                                 `timeout_seconds` ({timeout}); using \
                                 `job_execution_timeout_seconds` ({job_execution_timeout}) and \
                                 ignoring `timeout_seconds`. Remove `timeout_seconds` from \
                                 profiles.yml."
                            ),
                        )
                    });
                }
                let database = config
                    .database
                    .ok_or_else(|| missing("database or project"))?;
                let schema = config.schema.ok_or_else(|| missing("schema or dataset"))?;
                Ok(TargetContext::Bigquery(BigqueryTargetEnv {
                    project: database.clone(),
                    dataset: schema.clone(),
                    __common__: CommonTargetContext {
                        database,
                        schema,
                        type_: adapter_type,
                        threads: None,
                    },
                    client_id: config.client_id.clone(),
                    compute_region: config.compute_region.clone(),
                    dataproc_batch: config.dataproc_batch.clone(),
                    dataproc_cluster_name: config.dataproc_cluster_name.clone(),
                    dataproc_region: config.compute_region.clone(),
                    execution_project: config.execution_project.clone(),
                    gcs_bucket: config.gcs_bucket.clone(),
                    impersonate_service_account: config.impersonate_service_account.clone(),
                    job_creation_timeout_seconds: config.job_creation_timeout_seconds,
                    job_execution_timeout_seconds: config.job_execution_timeout_seconds,
                    reservation: config.reservation.clone(),
                    job_retries: config.job_retries,
                    job_retry_deadline_seconds: config.job_retry_deadline_seconds,
                    location: config.location.clone(),
                    maximum_bytes_billed: config.maximum_bytes_billed,
                    method: config.method.clone(),
                    priority: config.priority,
                    quota_project: config.quota_project.clone(),
                    retries: config.retries,
                    target_name: config.target_name.clone(),
                    timeout_seconds: config.timeout_seconds,
                    token_uri: config.token_uri,
                }))
            }

            DbConfig::Databricks(config) => {
                let database = config
                    .database
                    .unwrap_or_else(|| DEFAULT_DATABRICKS_DATABASE.to_string());
                Ok(TargetContext::Databricks(DatabricksTargetEnv {
                    host: config.host,
                    http_path: config.http_path,
                    catalog: Some(database.clone()),
                    __common__: CommonTargetContext {
                        database,
                        schema: config.schema.ok_or_else(|| missing("schema"))?,
                        type_: adapter_type,
                        threads: None,
                    },
                }))
            }

            DbConfig::Redshift(config) => {
                let database = config
                    .database
                    .ok_or_else(|| missing("dbname or database"))?;
                Ok(TargetContext::Redshift(RedshiftTargetEnv {
                    host: config.host.ok_or_else(|| missing("host"))?,
                    user: config.user,
                    port: config.port.ok_or_else(|| missing("port"))?,
                    method: config.method,
                    cluster_id: config.cluster_id,
                    iam_profile: config.iam_profile,
                    sslmode: config.sslmode,
                    region: config.region,
                    autocreate: config.autocreate.unwrap_or(false),
                    db_groups: config.db_groups,
                    ra3_node: config.ra3_node,
                    datasharing: config.datasharing,
                    drop_without_cascade: config.drop_without_cascade,
                    connect_timeout: config.connect_timeout,
                    role: config.role,
                    retries: config.retries.unwrap_or(1),
                    autocommit: config.autocommit,
                    dbname: database.clone(),
                    __common__: CommonTargetContext {
                        database,
                        schema: config.schema.ok_or_else(|| missing("schema"))?,
                        type_: adapter_type,
                        threads: None,
                    },
                    retry_all: false,
                    access_key_id: config.access_key_id,
                    is_serverless: config.is_serverless,
                    serverless_work_group: config.serverless_work_group,
                    serverless_acct_id: config.serverless_acct_id,
                    token_endpoint: config.token_endpoint,
                    idc_region: config.idc_region,
                    idc_client_display_name: config.idc_client_display_name,
                    issuer_url: config.issuer_url,
                    idp_listen_port: config.idp_listen_port,
                    idp_response_timeout: config.idp_response_timeout,
                }))
            }

            DbConfig::Salesforce(config) => Ok(TargetContext::Salesforce(SalesforceTargetEnv {
                __common__: CommonTargetContext {
                    database: config.database.ok_or_else(|| missing("database"))?,
                    // `SalesforceDbConfig` doesn't have `schema`
                    schema: "".to_string(),
                    type_: adapter_type,
                    threads: None,
                },
            })),

            DbConfig::DuckDB(config) => Ok(TargetContext::DuckDB(DuckDbTargetEnv {
                path: config.path.clone(),
                __common__: CommonTargetContext {
                    // Derive database name from path if not explicitly set (same logic as get_database())
                    database: config.database.clone().unwrap_or_else(|| {
                        DuckDBPathInfo::parse_path(config.path.as_deref())
                            .database
                            .to_owned()
                    }),
                    schema: config.schema.unwrap_or_else(|| "main".to_string()),
                    type_: adapter_type,
                    threads: match config.threads {
                        Some(StringOrInteger::String(threads)) => Some(
                            threads
                                .parse::<u16>()
                                .map_err(|_| "threads must be a positive integer".to_string())?,
                        ),
                        Some(StringOrInteger::Integer(threads)) => Some(threads as u16),
                        None => None,
                    },
                },
            })),

            DbConfig::LakeCompute(config) => {
                Ok(TargetContext::DuckDB(DuckDbTargetEnv {
                    path: config.path.clone(),
                    __common__: CommonTargetContext {
                        // Derive database name from path if not explicitly set (same logic as get_database())
                        database: config.database.clone().unwrap_or_else(|| {
                            DuckDBPathInfo::parse_path(config.path.as_deref())
                                .database
                                .to_owned()
                        }),
                        schema: config.schema.unwrap_or_else(|| "main".to_string()),
                        type_: adapter_type,
                        threads: match config.threads {
                            Some(StringOrInteger::String(threads)) => {
                                Some(threads.parse::<u16>().map_err(|_| {
                                    "threads must be a positive integer".to_string()
                                })?)
                            }
                            Some(StringOrInteger::Integer(threads)) => Some(threads as u16),
                            None => None,
                        },
                    },
                }))
            }

            DbConfig::Spark(config) => spark_target_context(*config, adapter_type),
            DbConfig::Fabric(config) => {
                let common = CommonTargetContext {
                    database: config.database.ok_or_else(|| missing("database"))?,
                    schema: config.schema.ok_or_else(|| missing("schema"))?,
                    type_: adapter_type,
                    threads: None,
                };

                let authentication = config.authentication.unwrap_or_default();

                Ok(TargetContext::Fabric(FabricTargetEnv {
                    __common__: common,
                    authentication,
                }))
            }
            DbConfig::Exasol(config) => Ok(TargetContext::Exasol(ExasolTargetEnv {
                host: config.host.clone(),
                user: config.user.clone(),
                __common__: CommonTargetContext {
                    database: config
                        .database
                        .clone()
                        .unwrap_or_else(|| "exasol".to_string()),
                    schema: config.schema.ok_or_else(|| missing("schema"))?,
                    type_: adapter_type,
                    threads: None,
                },
            })),

            DbConfig::ClickHouse(config) => Ok(TargetContext::ClickHouse(ClickHouseTargetEnv {
                driver: config.driver.clone(),
                host: config.host.clone(),
                port: config.port.clone(),
                user: config.user.clone(),
                retries: config.retries,
                cluster: config.cluster.clone(),
                database_engine: config.database_engine.clone(),
                cluster_mode: config.cluster_mode,
                secure: config.secure,
                verify: config.verify,
                connect_timeout: config.connect_timeout,
                send_receive_timeout: config.send_receive_timeout,
                sync_request_timeout: config.sync_request_timeout,
                compress_block_size: config.compress_block_size,
                compression: config.compression.clone(),
                check_exchange: config.check_exchange,
                custom_settings: config.custom_settings.clone(),
                use_lw_deletes: config.use_lw_deletes,
                allow_automatic_deduplication: config.allow_automatic_deduplication,
                local_suffix: config.local_suffix.clone(),
                local_db_prefix: config.local_db_prefix.clone(),
                __common__: CommonTargetContext {
                    database: String::new(),
                    schema: config.schema.clone().ok_or_else(|| missing("schema"))?,
                    type_: adapter_type,
                    threads: match config.threads {
                        Some(StringOrInteger::String(threads)) => Some(
                            threads
                                .parse::<u16>()
                                .map_err(|_| "threads must be a positive integer".to_string())?,
                        ),
                        Some(StringOrInteger::Integer(threads)) => Some(threads as u16),
                        None => None,
                    },
                },
            })),
            DbConfig::Athena(config) => athena_target_context(config, adapter_type),

            DbConfig::MotherDuck(config) => {
                let database = config.database.ok_or_else(|| missing("database"))?;
                Ok(TargetContext::MotherDuck(MotherDuckTargetEnv {
                    __common__: CommonTargetContext {
                        database,
                        schema: config.schema.ok_or_else(|| missing("schema"))?,
                        type_: adapter_type,
                        threads: None,
                    },
                }))
            }
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    /// `DbConfig` is `#[serde(tag = "type", rename_all = "lowercase")]`, so the
    /// tag is the variant identifier lowercased. `dbt-profile` hard-codes the
    /// resulting string (`LAKE_COMPUTE_TYPE`) because it deliberately does not
    /// depend on this crate. Neither can notice a rename of the variant, so pin
    /// the tag here and round trip through it.
    #[test]
    fn lake_compute_is_tagged_by_its_lowercased_identifier() {
        let value = dbt_yaml::to_value(DbConfig::LakeCompute(Box::default()))
            .expect("lake compute config should serialize");
        assert_eq!(
            value
                .get(dbt_yaml::Value::from("type"))
                .and_then(|v| v.as_str()),
            Some("lakecompute"),
            "`dbt_profile::adapters::LAKE_COMPUTE_TYPE` hard-codes this string"
        );

        let round_tripped: DbConfig =
            dbt_yaml::from_value(value).expect("the tag it emits must be the tag it accepts");
        assert!(matches!(round_tripped, DbConfig::LakeCompute(_)));

        // The adapter's retired external name is not a tag this enum accepts
        // either, same as any other unrecognized `type:`.
        assert!(
            dbt_yaml::from_str::<DbConfig>(
                "type: lake_compute\nbase_url: https://example.invalid\n"
            )
            .is_err(),
        );
    }

    #[test]
    fn trino_profile_catalog_alias() {
        let config: DbConfig =
            dbt_yaml::from_str("type: trino\nhost: h\nuser: u\ncatalog: lk\nschema: s\n").unwrap();
        let DbConfig::Trino(config) = config else {
            panic!("Expected Trino config");
        };
        assert_eq!(config.database.as_deref(), Some("lk"));
    }

    #[test]
    fn trino_profile_full() {
        let yaml = r#"
type: trino
method: oauth
host: trino.example.com
port: 443
user: me
catalog: lk
schema: s
threads: 4
http_scheme: https
client_tags: [a, b]
http_headers: {X-Foo: bar}
session_properties: {query_max_run_time: 5m}
roles: {system: x}
timezone: UTC
cert: true
retries: 3
impersonation_user: other
validate_connection: false
"#;
        let config: DbConfig = dbt_yaml::from_str(yaml).unwrap();
        let DbConfig::Trino(ref t) = config else {
            panic!("Expected Trino config");
        };
        assert_eq!(t.method.as_deref(), Some("oauth"));
        assert_eq!(
            t.roles.as_ref().unwrap().get("system").map(String::as_str),
            Some("x")
        );
        assert_eq!(t.cert.as_ref().and_then(YmlValue::as_bool), Some(true));
        assert_eq!(t.validate_connection, Some(false));
        let again: DbConfig = dbt_yaml::from_value(dbt_yaml::to_value(&config).unwrap()).unwrap();
        assert_eq!(again, config);
        let mapping = config.to_mapping().unwrap();
        assert_eq!(
            mapping.get("method").and_then(YmlValue::as_str),
            Some("oauth")
        );
        assert!(mapping.get("roles").is_some());
    }

    #[test]
    fn postgres_profile_pass_alias_maps_to_password() {
        let config: DbConfig =
            dbt_yaml::from_str("type: postgres\nhost: h\nuser: u\npass: secret\n").unwrap();
        let DbConfig::Postgres(ref p) = config else {
            panic!("Expected Postgres config");
        };
        assert_eq!(p.password.as_deref(), Some("secret"));
        let mapping = config.to_mapping().unwrap();
        assert_eq!(
            mapping.get("password").and_then(YmlValue::as_str),
            Some("secret")
        );
        assert!(mapping.get("pass").is_none());
    }

    #[test]
    fn trino_profile_validate_connection() {
        let DbConfig::Trino(config) = dbt_yaml::from_str("type: trino\nhost: h\n").unwrap() else {
            panic!("Expected Trino config");
        };
        assert_eq!(config.validate_connection, None);
        let DbConfig::Trino(config) =
            dbt_yaml::from_str("type: trino\nhost: h\nvalidate_connection: true\n").unwrap()
        else {
            panic!("Expected Trino config");
        };
        assert_eq!(config.validate_connection, Some(true));
    }

    #[test]
    fn trino_profile_client_tags_accepts_string() {
        let config: DbConfig = dbt_yaml::from_str("type: trino\nclient_tags: abc\n").unwrap();
        assert!(matches!(config, DbConfig::Trino(_)));
    }

    #[test]
    fn trino_profile_unknown_key_matches_exasol() {
        // DbConfig itself tolerates unknown keys for every adapter (strictness is
        // applied by schema validation upstream), so parity with Exasol is the contract.
        let trino = dbt_yaml::from_str::<DbConfig>("type: trino\nhost: h\nfoo: 1\n");
        let exasol = dbt_yaml::from_str::<DbConfig>("type: exasol\nhost: h\nfoo: 1\n");
        assert_eq!(trino.is_err(), exasol.is_err());
    }

    #[test]
    fn trino_profile_connection_keys_exclude_password() {
        let keys = DbConfig::connection_keys_for(AdapterType::Trino);
        assert!(!keys.contains(&"password"));
        for k in [
            "method",
            "host",
            "port",
            "user",
            "database",
            "schema",
            "http_scheme",
            "client_tags",
            "cert",
        ] {
            assert!(keys.contains(&k), "missing {k}");
        }
    }

    #[test]
    fn test_databricks_profile_deserializes_query_tags_from_both_profile_shapes() {
        let config: DbConfig = dbt_yaml::from_str(
            r#"
type: databricks
query_tags: '{"team":"analytics"}'
"#,
        )
        .unwrap();
        let DbConfig::Databricks(config) = config else {
            panic!("Expected Databricks config");
        };

        assert_eq!(
            config.query_tags.as_ref().and_then(YmlValue::as_str),
            Some(r#"{"team":"analytics"}"#)
        );

        let config: DbConfig = dbt_yaml::from_str(
            r#"
type: databricks
query_tags:
  team: analytics
  cost_center: "3000"
"#,
        )
        .unwrap();
        let DbConfig::Databricks(config) = config else {
            panic!("Expected Databricks config");
        };

        let query_tags = config.query_tags.as_ref().unwrap();
        assert_eq!(
            query_tags.get("team").and_then(YmlValue::as_str),
            Some("analytics")
        );
        assert_eq!(
            query_tags.get("cost_center").and_then(YmlValue::as_str),
            Some("3000")
        );
    }

    #[test]
    fn test_snowflake_adapter_unique_id() {
        let config: DbConfig = SnowflakeDbConfig {
            account: Some("kw27752".to_string()),
            ..Default::default()
        }
        .into();

        assert_eq!(config.get_unique_field(), Some("kw27752"));
        assert_eq!(
            config.get_adapter_unique_id(),
            Some("c27a9a57d35df4a8f81aec929cbdc7cd".to_string())
        );
    }

    #[test]
    fn test_snowflake_adapter_unique_id_with_missing_account() {
        let config: DbConfig = SnowflakeDbConfig {
            account: None,
            ..Default::default()
        }
        .into();

        assert_eq!(config.get_unique_field(), None);
        assert_eq!(config.get_adapter_unique_id(), None);
    }

    #[test]
    fn test_duckdb_adapter_unique_id_defaults_to_memory_when_path_missing() {
        let config: DbConfig = DuckDbConfig {
            path: None,
            attach: Some(vec![DuckDbAttachment {
                path: "md:some_db".to_string(),
                is_ducklake: Some(true),
                ..Default::default()
            }]),
            ..Default::default()
        }
        .into();

        assert_eq!(config.get_unique_field(), Some(":memory:"));
        assert_eq!(
            config.get_adapter_unique_id(),
            Some("f7935d72c5941a25cc019e2fb05ae050".to_string())
        );
    }

    #[test]
    fn test_bigquery_adapter_config_parsing() {
        let config: DbConfig = dbt_yaml::from_str(
            "type: bigquery\n\
             job_creation_timeout_seconds: 123\n\
             job_execution_timeout_seconds: 456\n\
             job_retry_deadline_seconds: 789",
        )
        .unwrap();
        if let DbConfig::Bigquery(bigquery_config) = config {
            assert_eq!(bigquery_config.job_creation_timeout_seconds, Some(123));
            assert_eq!(bigquery_config.job_execution_timeout_seconds, Some(456));
            assert_eq!(bigquery_config.job_retry_deadline_seconds, Some(789));
        } else {
            panic!("Expected DbConfig::Bigquery, got {config:?}",);
        }
    }

    #[test]
    fn test_bigquery_target_context_accepts_retries_and_job_retries() {
        let bigquery = |retries: &str| -> DbConfig {
            dbt_yaml::from_str(&format!(
                "type: bigquery\ndatabase: project\nschema: dataset\n{retries}"
            ))
            .unwrap()
        };
        assert!(TargetContext::try_from(bigquery("retries: 3")).is_ok());
        assert!(TargetContext::try_from(bigquery("job_retries: 3")).is_ok());
        let Ok(TargetContext::Bigquery(target)) =
            TargetContext::try_from(bigquery("retries: 3\njob_retries: 5"))
        else {
            panic!("expected both keys to load");
        };
        assert_eq!(target.job_retries, Some(5));
    }

    // Regression coverage: `compute_region` used to carry `#[serde(alias = "dataproc_region")]`,
    // which made a profile supplying both keys fail to parse with "duplicate field
    // `compute_region`" -- exactly what happens when dbt Cloud emits `dataproc_region` from the
    // connection while an environment override also sets `compute_region`.
    #[test]
    fn test_canonicalize_bigquery_region_alias() {
        let cases = [
            // (input, expected `compute_region` after canonicalizing, description)
            (
                "compute_region: a\ndataproc_region: b",
                Some("a"),
                "both present: compute_region wins, parses instead of erroring",
            ),
            (
                "dataproc_region: b",
                Some("b"),
                "dataproc_region alone canonicalizes to compute_region",
            ),
            (
                "compute_region: a",
                Some("a"),
                "compute_region alone is unaffected",
            ),
        ];
        for (fields, expected, description) in cases {
            let mut mapping: dbt_yaml::Mapping =
                dbt_yaml::from_str(&format!("type: bigquery\n{fields}")).unwrap();
            canonicalize_bigquery_region_alias(&mut mapping);
            assert!(!mapping.contains_key("dataproc_region"), "{description}");

            let config: DbConfig =
                dbt_yaml::from_value(dbt_yaml::Value::Mapping(mapping, dbt_yaml::Span::default()))
                    .unwrap_or_else(|e| panic!("{description}: {e}"));
            let DbConfig::Bigquery(bigquery_config) = config else {
                panic!("expected DbConfig::Bigquery");
            };
            assert_eq!(
                bigquery_config.compute_region.as_deref(),
                expected,
                "{description}"
            );
        }
    }

    #[test]
    fn test_canonicalize_bigquery_region_alias_ignores_other_adapters() {
        let mut mapping: dbt_yaml::Mapping =
            dbt_yaml::from_str("type: postgres\ndataproc_region: b").unwrap();
        canonicalize_bigquery_region_alias(&mut mapping);
        assert!(mapping.contains_key("dataproc_region"));
        assert!(!mapping.contains_key("compute_region"));
    }

    #[test]
    fn test_snowflake_target_context_allows_missing_user() {
        let config: DbConfig = SnowflakeDbConfig {
            account: Some("acct".to_string()),
            database: Some("db".to_string()),
            schema: Some("schema".to_string()),
            ..Default::default()
        }
        .into();

        let target = TargetContext::try_from(config).expect("snowflake target context");
        let TargetContext::Snowflake(target) = target else {
            panic!("expected snowflake target context");
        };
        assert_eq!(target.user, None);
    }

    #[test]
    fn test_snowflake_target_context_preserves_user_when_present() {
        let config: DbConfig = SnowflakeDbConfig {
            account: Some("acct".to_string()),
            user: Some("user".to_string()),
            database: Some("db".to_string()),
            schema: Some("schema".to_string()),
            ..Default::default()
        }
        .into();

        let target = TargetContext::try_from(config).expect("snowflake target context");
        let TargetContext::Snowflake(target) = target else {
            panic!("expected snowflake target context");
        };
        assert_eq!(target.user.as_deref(), Some("user"));
    }

    #[test]
    fn test_snowflake_port_accepts_integer_and_string() {
        let cases = [
            ("port: 9999", StringOrInteger::Integer(9999)),
            (
                "port: \"9999\"",
                StringOrInteger::String("9999".to_string()),
            ),
        ];

        for (port_yaml, expected_port) in cases {
            let config: DbConfig = dbt_yaml::from_str(&format!(
                "type: snowflake\n\
                 account: acct\n\
                 database: db\n\
                 schema: schema\n\
                 host: 127.0.0.1\n\
                 {port_yaml}\n\
                 protocol: http"
            ))
            .unwrap_or_else(|err| {
                panic!("failed to parse snowflake config with {port_yaml}: {err}")
            });

            let DbConfig::Snowflake(snowflake_config) = config.clone() else {
                panic!("expected snowflake config");
            };
            assert_eq!(snowflake_config.port, Some(expected_port.clone()));

            let target = TargetContext::try_from(config).expect("snowflake target context");
            let TargetContext::Snowflake(target) = target else {
                panic!("expected snowflake target context");
            };
            assert_eq!(target.port, Some(expected_port));
        }
    }

    #[test]
    fn test_snowflake_metadata_warehouse_parses_and_reaches_target_context() {
        let config: DbConfig = dbt_yaml::from_str(
            "type: snowflake\n\
             account: acct\n\
             database: db\n\
             schema: schema\n\
             warehouse: build_wh\n\
             metadata_warehouse: metadata_wh",
        )
        .unwrap();

        let DbConfig::Snowflake(snowflake_config) = config.clone() else {
            panic!("expected snowflake config");
        };
        assert_eq!(
            snowflake_config.metadata_warehouse.as_deref(),
            Some("metadata_wh")
        );

        let target = TargetContext::try_from(config).expect("snowflake target context");
        let TargetContext::Snowflake(target) = target else {
            panic!("expected snowflake target context");
        };
        assert_eq!(target.warehouse.as_deref(), Some("build_wh"));
        assert_eq!(target.metadata_warehouse.as_deref(), Some("metadata_wh"));
    }

    #[test]
    fn test_snowflake_adaptive_metadata_fetch_parses_and_reaches_target_context() {
        let config: DbConfig = dbt_yaml::from_str(
            "type: snowflake\n\
             account: acct\n\
             database: db\n\
             schema: schema\n\
             warehouse: build_wh\n\
             adaptive_metadata_fetch: false",
        )
        .unwrap();

        let DbConfig::Snowflake(snowflake_config) = config.clone() else {
            panic!("expected snowflake config");
        };
        assert_eq!(snowflake_config.adaptive_metadata_fetch, Some(false));

        let target = TargetContext::try_from(config).expect("snowflake target context");
        let TargetContext::Snowflake(target) = target else {
            panic!("expected snowflake target context");
        };
        assert_eq!(target.adaptive_metadata_fetch, Some(false));
    }

    #[test]
    fn test_snowflake_adaptive_metadata_fetch_defaults_to_unset() {
        let config: DbConfig = dbt_yaml::from_str(
            "type: snowflake\n\
             account: acct\n\
             database: db\n\
             schema: schema\n\
             warehouse: build_wh",
        )
        .unwrap();

        let DbConfig::Snowflake(snowflake_config) = config else {
            panic!("expected snowflake config");
        };
        assert_eq!(snowflake_config.adaptive_metadata_fetch, None);
    }

    #[test]
    fn test_duckdb_parse_path_variants() {
        // Memory
        let info = DuckDBPathInfo::parse_path(None);
        assert_eq!(info.location, DuckDBLocation::Memory);
        assert_eq!(info.database, "memory");
        assert!(!info.is_ducklake);

        let info = DuckDBPathInfo::parse_path(Some(":memory:"));
        assert_eq!(info.location, DuckDBLocation::Memory);
        assert_eq!(info.database, "memory");

        // MotherDuck
        let info = DuckDBPathInfo::parse_path(Some("md:my_db"));
        assert!(matches!(info.location, DuckDBLocation::Motherduck { .. }));
        assert_eq!(info.database, "my_db");
        assert!(!info.is_ducklake);

        let info = DuckDBPathInfo::parse_path(Some("motherduck:my_db?token=secret"));
        assert!(matches!(info.location, DuckDBLocation::Motherduck { .. }));
        assert_eq!(info.database, "my_db");

        // Filesystem
        let info = DuckDBPathInfo::parse_path(Some("/tmp/jaffle_shop.duckdb"));
        assert!(matches!(info.location, DuckDBLocation::Filesystem { .. }));
        assert_eq!(info.database, "jaffle_shop");
        assert!(!info.is_ducklake);

        // DuckLake with MotherDuck
        let info = DuckDBPathInfo::parse_path(Some("ducklake:md:my_db"));
        assert!(matches!(info.location, DuckDBLocation::Motherduck { .. }));
        assert_eq!(info.database, "my_db");
        assert!(info.is_ducklake);
    }

    #[test]
    fn test_duckdb_config_parses_top_level_is_ducklake() {
        let config: DbConfig = dbt_yaml::from_str(
            "type: duckdb\n\
             path: md:my_db\n\
             is_ducklake: true",
        )
        .unwrap();

        assert_eq!(config.get_database_or_default(), "my_db");

        let DbConfig::DuckDB(duckdb_config) = config else {
            panic!("Expected DbConfig::DuckDB");
        };
        assert_eq!(duckdb_config.is_ducklake, Some(true));
    }

    #[test]
    fn test_duckdb_extensions_as_strings() {
        // Test that extensions can be simple strings (existing behavior)
        let config: DbConfig = dbt_yaml::from_str(
            "type: duckdb\n\
             path: db.duckdb\n\
             extensions:\n\
               - httpfs\n\
               - parquet",
        )
        .unwrap();

        let DbConfig::DuckDB(duckdb_config) = config else {
            panic!("Expected DbConfig::DuckDB");
        };
        assert!(duckdb_config.extensions.is_some());
        let extensions = duckdb_config.extensions.unwrap();
        assert_eq!(extensions.len(), 2);
    }

    #[test]
    fn test_duckdb_extensions_as_objects() {
        // Test that extensions can be objects with name and repo (issue #1530)
        let config: DbConfig = dbt_yaml::from_str(
            "type: duckdb\n\
             path: db.duckdb\n\
             extensions:\n\
               - name: duckpgq\n\
                 repo: community",
        )
        .unwrap();

        let DbConfig::DuckDB(duckdb_config) = config else {
            panic!("Expected DbConfig::DuckDB");
        };
        assert!(duckdb_config.extensions.is_some());
        let extensions = duckdb_config.extensions.unwrap();
        assert_eq!(extensions.len(), 1);
    }

    #[test]
    fn test_duckdb_extensions_mixed() {
        // Test that extensions can mix strings and objects
        let yaml_str = r#"
type: duckdb
path: db.duckdb
extensions:
  - httpfs
  - name: duckpgq
    repo: community
  - parquet
"#;
        let config: DbConfig = dbt_yaml::from_str(yaml_str).unwrap();

        let DbConfig::DuckDB(duckdb_config) = config else {
            panic!("Expected DbConfig::DuckDB");
        };
        assert!(duckdb_config.extensions.is_some());
        let extensions = duckdb_config.extensions.unwrap();
        assert_eq!(extensions.len(), 3);
    }

    #[test]
    fn test_redshift_drop_without_cascade_round_trips_through_connection_mapping() {
        let config: DbConfig = dbt_yaml::from_str(
            "type: redshift\n\
             host: localhost\n\
             user: u\n\
             port: 5439\n\
             database: mydb\n\
             schema: public\n\
             drop_without_cascade: true",
        )
        .unwrap();

        let DbConfig::Redshift(ref redshift_config) = config else {
            panic!("Expected DbConfig::Redshift, got {config:?}");
        };
        assert_eq!(redshift_config.drop_without_cascade, Some(true));

        let mapping = config.to_connection_mapping().unwrap();
        let value = mapping
            .get(dbt_yaml::Value::from("drop_without_cascade"))
            .expect("drop_without_cascade should be present in connection mapping");
        assert_eq!(value.as_bool(), Some(true));
    }

    /// `get_connection_keys` decides what `dbt debug` prints as a connection's
    /// details. Since `dbt debug` checks every declared adapter, a credential named
    /// here leaks for every adapter in a multi-adapter target.
    #[test]
    fn connection_keys_never_expose_a_credential() {
        // Driven off `AdapterType::iter()` so a newly supported adapter is audited
        // the moment it exists, without this test needing a constructible config.
        use strum::IntoEnumIterator;

        for adapter_type in AdapterType::iter() {
            for key in DbConfig::connection_keys_for(adapter_type) {
                let mut value = dbt_yaml::Value::from(dbt_yaml::Mapping::from_iter([(
                    dbt_yaml::Value::from(*key),
                    dbt_yaml::Value::from("x"),
                )]));
                DbConfig::redact_nested_credentials(&mut value);
                assert!(
                    value.as_mapping().is_some_and(|m| m.len() == 1),
                    "`{adapter_type}` lists connection key `{key}`, which looks like a \
                     credential. `dbt debug` prints these, so remove it or add it to \
                     NON_CREDENTIAL_KEYS if it is genuinely not secret."
                );
            }
        }
    }

    #[test]
    fn motherduck_profile_defaults_target_context_and_redaction() {
        let config: DbConfig = dbt_yaml::from_str(
            r#"
type: motherduck
region: us-east-1
token: super-secret
database: analytics
schema: main
"#,
        )
        .unwrap();

        let DbConfig::MotherDuck(motherduck) = &config else {
            panic!("expected MotherDuck config");
        };
        assert_eq!(motherduck.port, None);
        assert_eq!(motherduck.method, None);
        assert_eq!(motherduck.sslrootcert, None);
        assert_eq!(motherduck.attach_mode, None);
        assert_eq!(motherduck.connect_timeout, None);

        let connection = config.to_connection_mapping().unwrap();
        let rendered = dbt_yaml::to_string(&connection).unwrap();
        assert!(!rendered.contains("super-secret"), "{rendered}");
        assert!(!connection.contains_key(dbt_yaml::Value::from("token")));

        let target = TargetContext::try_from(config).expect("MotherDuck target context");
        let TargetContext::MotherDuck(target) = target else {
            panic!("expected MotherDuck target context");
        };
        assert_eq!(target.__common__.type_, "motherduck");
        assert_eq!(target.__common__.database, "analytics");
        assert_eq!(target.__common__.schema, "main");
    }

    #[test]
    fn motherduck_profile_accepts_string_port_and_timeout() {
        let config: DbConfig = dbt_yaml::from_str(
            r#"
type: motherduck
region: us-east-1
port: "6543"
attach_mode: workspace
token: super-secret
database: analytics
schema: main
connect_timeout: "30"
"#,
        )
        .unwrap();

        let DbConfig::MotherDuck(motherduck) = config else {
            panic!("expected MotherDuck config");
        };
        assert_eq!(
            motherduck.port,
            Some(StringOrInteger::String("6543".to_string()))
        );
        assert_eq!(
            motherduck.connect_timeout,
            Some(StringOrInteger::String("30".to_string()))
        );
        assert_eq!(motherduck.attach_mode.as_deref(), Some("workspace"));
    }

    /// A displayable key can nest a credential: DuckDB's `settings` carries
    /// `motherduck_token`. Only the credential is dropped.
    #[test]
    fn connection_mapping_strips_nested_credentials() {
        let config: DbConfig = dbt_yaml::from_str(
            "type: duckdb\n\
             path: md:my_db\n\
             settings:\n  \
               motherduck_token: super-secret\n  \
               MOTHERDUCK_TOKEN: super-secret\n  \
               s3_secret_access_key: super-secret\n  \
               threads: 4\n\
             attach:\n  \
               - path: md:other_db\n    \
                 alias: other",
        )
        .unwrap();
        let mapping = config.to_connection_mapping().unwrap();

        let rendered = dbt_yaml::to_string(&mapping).unwrap();
        assert!(
            !rendered.contains("super-secret"),
            "nested credential leaked into connection mapping:\n{rendered}"
        );

        let settings = mapping
            .get(dbt_yaml::Value::from("settings"))
            .and_then(|v| v.as_mapping())
            .expect("settings should survive with its non-secret keys");
        assert_eq!(settings.len(), 1);
        assert!(settings.contains_key(dbt_yaml::Value::from("threads")));
        assert!(mapping.contains_key(dbt_yaml::Value::from("attach")));
    }

    /// A token can also ride in a path's query string, e.g. a MotherDuck
    /// `md:` path. Only that parameter should be dropped.
    #[test]
    fn connection_mapping_strips_credential_query_params() {
        let config: DbConfig = dbt_yaml::from_str(
            "type: duckdb\n\
             path: md:my_db?motherduck_token=super-secret&saas_mode=true\n\
             attach:\n  \
               - path: md:other_db?MOTHERDUCK_TOKEN=super-secret\n    \
                 alias: other",
        )
        .unwrap();
        let mapping = config.to_connection_mapping().unwrap();

        let rendered = dbt_yaml::to_string(&mapping).unwrap();
        assert!(
            !rendered.contains("super-secret"),
            "credential query param leaked into connection mapping:\n{rendered}"
        );
        assert_eq!(
            mapping
                .get(dbt_yaml::Value::from("path"))
                .and_then(|v| v.as_str()),
            Some("md:my_db?saas_mode=true")
        );
        assert!(rendered.contains("md:other_db"));
        assert!(!rendered.contains("md:other_db?"));
    }

    /// The DFS must reach credentials at any depth, through both mappings and
    /// sequences, and only drop the credential itself.
    #[test]
    fn redact_nested_credentials_reaches_three_levels_deep() {
        let mut value: dbt_yaml::Value = dbt_yaml::from_str(
            "level1:\n  \
               level2:\n    \
                 level3:\n      \
                   api_key: super-secret\n      \
                   keep: ok\n      \
                   url: md:db?motherduck_token=super-secret&saas_mode=true\n  \
               list:\n    \
                 - inner:\n        \
                     - client_secret: super-secret\n          \
                       keep: ok\n",
        )
        .unwrap();
        DbConfig::redact_nested_credentials(&mut value);

        let rendered = dbt_yaml::to_string(&value).unwrap();
        assert!(
            !rendered.contains("super-secret"),
            "nested credential leaked:\n{rendered}"
        );
        assert_eq!(rendered.matches("keep: ok").count(), 2, "{rendered}");
        assert!(rendered.contains("md:db?saas_mode=true"), "{rendered}");
    }

    #[test]
    fn test_redshift_serverless_fields_reach_connection_mapping() {
        // #14621: is_serverless / serverless_work_group must survive into the
        // connection mapping, since that is what the auth layer reads to select
        // the serverless path. They used to be dropped on deserialization.
        let config: DbConfig = dbt_yaml::from_str(
            "type: redshift\n\
             method: iam\n\
             host: 127.0.0.1\n\
             port: 5439\n\
             database: mydb\n\
             schema: public\n\
             region: us-east-1\n\
             is_serverless: true\n\
             serverless_work_group: my-workgroup",
        )
        .unwrap();

        let DbConfig::Redshift(ref redshift_config) = config else {
            panic!("Expected DbConfig::Redshift, got {config:?}");
        };
        assert_eq!(redshift_config.is_serverless, Some(true));
        assert_eq!(
            redshift_config.serverless_work_group.as_deref(),
            Some("my-workgroup")
        );

        let mapping = config.to_connection_mapping().unwrap();
        assert_eq!(
            mapping
                .get(dbt_yaml::Value::from("is_serverless"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            mapping
                .get(dbt_yaml::Value::from("serverless_work_group"))
                .and_then(|v| v.as_str()),
            Some("my-workgroup")
        );
    }

    #[test]
    fn test_clickhouse_minimal_config_parses() {
        let config: DbConfig = dbt_yaml::from_str(
            "type: clickhouse\n\
             schema: analytics\n",
        )
        .unwrap();

        let DbConfig::ClickHouse(clickhouse_config) = config else {
            panic!("Expected DbConfig::ClickHouse");
        };
        assert_eq!(clickhouse_config.host, Some("localhost".to_string()));
        assert_eq!(clickhouse_config.port, None);
        assert_eq!(clickhouse_config.user, Some("default".to_string()));
        assert_eq!(clickhouse_config.password, Some(String::new()));
        assert_eq!(clickhouse_config.schema, Some("analytics".to_string()));
        assert_eq!(clickhouse_config.secure, Some(false));
    }

    #[test]
    fn test_clickhouse_full_config_parses() {
        let config: DbConfig = dbt_yaml::from_str(
            "type: clickhouse\n\
             host: ch.prod.internal\n\
             port: 9000\n\
             user: alice\n\
             password: secret\n\
             schema: analytics\n\
             secure: true\n\
             threads: 4\n",
        )
        .unwrap();

        let DbConfig::ClickHouse(clickhouse_config) = config else {
            panic!("Expected DbConfig::ClickHouse");
        };
        assert_eq!(clickhouse_config.host, Some("ch.prod.internal".to_string()));
        assert_eq!(clickhouse_config.port, Some(StringOrInteger::Integer(9000)));
        assert_eq!(clickhouse_config.user, Some("alice".to_string()));
        assert_eq!(clickhouse_config.password, Some("secret".to_string()));
        assert_eq!(clickhouse_config.schema, Some("analytics".to_string()));
        assert_eq!(clickhouse_config.secure, Some(true));
        assert_eq!(clickhouse_config.threads, Some(StringOrInteger::Integer(4)));
    }

    #[test]
    fn test_clickhouse_schema_is_target_database() {
        let config: DbConfig = dbt_yaml::from_str(
            "type: clickhouse\n\
             schema: analytics\n",
        )
        .unwrap();

        assert_eq!(config.get_database(), None);
        let target = TargetContext::try_from(config).expect("clickhouse target context");
        let TargetContext::ClickHouse(target) = target else {
            panic!("expected clickhouse target context");
        };
        assert_eq!(target.__common__.database, "");
        assert_eq!(target.__common__.schema, "analytics");
    }

    #[test]
    fn test_clickhouse_adapter_type_dispatch() {
        let config: DbConfig = ClickHouseDbConfig {
            host: Some("ch.example.com".to_string()),
            schema: Some("analytics".to_string()),
            ..Default::default()
        }
        .into();

        assert_eq!(config.adapter_type(), AdapterType::ClickHouse);
        assert_eq!(config.get_unique_field(), Some("ch.example.com"));
    }

    fn clickhouse_profile_parity_target_context() -> ClickHouseTargetEnv {
        let yaml_str = r#"
type: clickhouse
driver: native
host: ch.prod.internal
port: 9000
user: analytics
password: secret
schema: analytics
cluster: my_cluster
database_engine: Replicated
cluster_mode: true
secure: true
verify: false
client_cert: /path/to/cert.pem
client_cert_key: /path/to/key.pem
retries: 5
compression: lz4
connect_timeout: 30
send_receive_timeout: 600
sync_request_timeout: 10
compress_block_size: 524288
check_exchange: false
use_lw_deletes: true
allow_automatic_deduplication: true
custom_settings:
  async_insert: 1
local_suffix: _shard
local_db_prefix: shard_
threads: 8
"#;
        let config: DbConfig = dbt_yaml::from_str(yaml_str).unwrap();
        let target = TargetContext::try_from(config).expect("clickhouse target context");
        let TargetContext::ClickHouse(target) = target else {
            panic!("expected clickhouse target context");
        };

        target
    }

    #[test]
    fn test_clickhouse_target_context_exposes_connection_fields() {
        let t = clickhouse_profile_parity_target_context();

        assert_eq!(t.driver.as_deref(), Some("native"));
        assert_eq!(t.host.as_deref(), Some("ch.prod.internal"));
        match t.port {
            Some(StringOrInteger::Integer(p)) => assert_eq!(p, 9000),
            other => panic!("expected Integer(9000), got {other:?}"),
        }
        assert_eq!(t.user.as_deref(), Some("analytics"));
        assert_eq!(t.retries, Some(5));
        assert_eq!(t.cluster.as_deref(), Some("my_cluster"));
        assert_eq!(t.database_engine.as_deref(), Some("Replicated"));
        assert_eq!(t.cluster_mode, Some(true));
        assert_eq!(t.secure, Some(true));
        assert_eq!(t.verify, Some(false));
        assert_eq!(t.connect_timeout, Some(30));
        assert_eq!(t.send_receive_timeout, Some(600));
        assert_eq!(t.sync_request_timeout, Some(10));
        assert_eq!(t.compress_block_size, Some(524_288));
        assert_eq!(t.compression.as_deref(), Some("lz4"));
        assert_eq!(t.check_exchange, Some(false));
    }

    #[test]
    fn test_clickhouse_target_context_exposes_materialization_fields() {
        let t = clickhouse_profile_parity_target_context();

        assert_eq!(t.use_lw_deletes, Some(true));
        assert_eq!(t.allow_automatic_deduplication, Some(true));
        assert_eq!(t.local_suffix.as_deref(), Some("_shard"));
        assert_eq!(t.local_db_prefix.as_deref(), Some("shard_"));
        let custom_settings = t.custom_settings.as_ref().expect("custom_settings");
        assert!(custom_settings.contains_key("async_insert"));
        assert_eq!(t.__common__.database, "");
        assert_eq!(t.__common__.schema, "analytics");
        assert_eq!(t.__common__.threads, Some(8));

        let serialized = dbt_yaml::to_value(&t).expect("serialize");
        let mapping = serialized.as_mapping().expect("mapping");
        assert!(!mapping.contains_key(YmlValue::string("client_cert".to_string())));
        assert!(!mapping.contains_key(YmlValue::string("client_cert_key".to_string())));
    }

    #[test]
    fn test_clickhouse_profile_parity_default_connection_fields() {
        let config: DbConfig = dbt_yaml::from_str("type: clickhouse").unwrap();
        let DbConfig::ClickHouse(ch) = &config else {
            panic!("Expected DbConfig::ClickHouse");
        };
        assert!(ch.driver.is_none());
        assert!(ch.port.is_none());
        assert!(ch.client_cert.is_none());
        assert!(ch.client_cert_key.is_none());
        assert_eq!(ch.host.as_deref(), Some("localhost"));
        assert_eq!(ch.user.as_deref(), Some("default"));
        assert_eq!(ch.password.as_deref(), Some(""));
        assert_eq!(ch.schema.as_deref(), Some("default"));
        assert_eq!(ch.cluster.as_deref(), Some(""));
        assert_eq!(ch.database_engine.as_deref(), Some(""));
        assert_eq!(ch.compression.as_deref(), Some(""));
        assert_eq!(ch.local_suffix.as_deref(), Some("_local"));
        assert_eq!(ch.local_db_prefix.as_deref(), Some(""));
        let custom_settings = ch.custom_settings.as_ref().expect("custom_settings");
        assert!(custom_settings.is_empty());
    }

    #[test]
    fn test_clickhouse_profile_parity_default_boolean_fields() {
        let config: DbConfig = dbt_yaml::from_str("type: clickhouse").unwrap();
        let DbConfig::ClickHouse(ch) = &config else {
            panic!("Expected DbConfig::ClickHouse");
        };

        assert_eq!(ch.cluster_mode, Some(false));
        assert_eq!(ch.secure, Some(false));
        assert_eq!(ch.verify, Some(true));
        assert_eq!(ch.check_exchange, Some(true));
        assert_eq!(ch.use_lw_deletes, Some(false));
        assert_eq!(ch.allow_automatic_deduplication, Some(false));
    }

    #[test]
    fn test_clickhouse_profile_parity_default_numeric_and_target_fields() {
        let config: DbConfig = dbt_yaml::from_str("type: clickhouse").unwrap();
        let DbConfig::ClickHouse(ch) = &config else {
            panic!("Expected DbConfig::ClickHouse");
        };

        assert_eq!(ch.retries, Some(1));
        assert_eq!(ch.connect_timeout, Some(10));
        assert_eq!(ch.send_receive_timeout, Some(300));
        assert_eq!(ch.sync_request_timeout, Some(5));
        assert_eq!(ch.compress_block_size, Some(1_048_576));

        let target = TargetContext::try_from(config).expect("clickhouse target context");
        let TargetContext::ClickHouse(t) = target else {
            panic!("expected clickhouse target context");
        };
        assert_eq!(t.__common__.database, "");
        assert_eq!(t.__common__.schema, "default");
        assert_eq!(t.__common__.threads, Some(1));
    }

    #[test]
    fn test_clickhouse_get_database_returns_none() {
        let config: DbConfig = ClickHouseDbConfig {
            schema: Some("analytics".to_string()),
            ..Default::default()
        }
        .into();

        assert_eq!(config.get_database(), None);
        assert_eq!(config.get_database_or_default(), "");
    }

    #[test]
    fn test_profile_database_and_schema() {
        let pair = |database: &str, schema: &str| (database.to_string(), schema.to_string());
        let snowflake: DbConfig = SnowflakeDbConfig {
            database: Some("ANALYTICS".to_string()),
            schema: Some("DBT_X".to_string()),
            ..Default::default()
        }
        .into();
        assert_eq!(
            snowflake.profile_database_and_schema(),
            pair("ANALYTICS", "DBT_X")
        );

        let no_schema: DbConfig = PostgresDbConfig {
            database: Some("pg".to_string()),
            ..Default::default()
        }
        .into();
        assert_eq!(
            no_schema.profile_database_and_schema(),
            pair("pg", "public")
        );

        let duckdb_path_only: DbConfig = DuckDbConfig {
            path: Some("/data/jaffle_shop.duckdb".to_string()),
            ..Default::default()
        }
        .into();
        assert_eq!(
            duckdb_path_only.profile_database_and_schema(),
            pair("jaffle_shop", "public")
        );
    }

    #[test]
    fn test_athena_minimal_config_parses() {
        let config: DbConfig = dbt_yaml::from_str(
            "type: athena\n\
             region_name: eu-west-1\n\
             s3_staging_dir: s3://bucket/athena/\n\
             schema: analytics\n",
        )
        .unwrap();

        let DbConfig::Athena(athena_config) = &config else {
            panic!("Expected DbConfig::Athena");
        };
        assert_eq!(athena_config.region_name, Some("eu-west-1".to_string()));
        assert_eq!(
            athena_config.s3_staging_dir,
            Some("s3://bucket/athena/".to_string())
        );
        assert_eq!(athena_config.database, None);
        assert_eq!(athena_config.schema, Some("analytics".to_string()));
        assert_eq!(config.adapter_type(), AdapterType::Athena);
        assert_eq!(config.get_unique_field(), Some("s3://bucket/athena/"));
        assert_eq!(config.get_database_or_default(), DEFAULT_ATHENA_CATALOG);
    }

    #[test]
    fn test_athena_catalog_alias_maps_to_database() {
        let config: DbConfig = dbt_yaml::from_str(
            "type: athena\n\
             region_name: eu-west-1\n\
             s3_staging_dir: s3://bucket/athena/\n\
             catalog: my_catalog\n\
             schema: analytics\n",
        )
        .unwrap();

        assert_eq!(config.get_database(), Some(&"my_catalog".to_string()));
        let mapping = config.to_mapping().unwrap();
        assert!(mapping.contains_key("database"));
        assert!(!mapping.contains_key("catalog"));
    }

    #[test]
    fn test_athena_connection_mapping_omits_secrets() {
        let config: DbConfig = dbt_yaml::from_str(
            "type: athena\n\
             region_name: eu-west-1\n\
             s3_staging_dir: s3://bucket/athena/\n\
             schema: analytics\n\
             work_group: analytics-wg\n\
             aws_access_key_id: AKIAEXAMPLE\n\
             aws_secret_access_key: secret\n\
             aws_session_token: token\n",
        )
        .unwrap();

        let mapping = config.to_connection_mapping().unwrap();
        for key in [
            "region_name",
            "s3_staging_dir",
            "schema",
            "work_group",
            "aws_access_key_id",
        ] {
            assert!(mapping.contains_key(key), "missing connection key `{key}`");
        }
        assert!(!mapping.contains_key("aws_secret_access_key"));
        assert!(!mapping.contains_key("aws_session_token"));
    }

    #[test]
    fn test_athena_unsupported_fields_survive_to_mapping() {
        let config: DbConfig = dbt_yaml::from_str(
            r#"
type: athena
region_name: eu-west-1
s3_staging_dir: s3://bucket/athena/
schema: analytics
assume_role_arn: arn:aws:iam::123456789012:role/dbt
assume_role_duration_seconds: 3600
skip_workgroup_check: true
poll_interval: 0.5
s3_data_dir: s3://bucket/data/
seed_s3_upload_args:
  ACL: bucket-owner-full-control
"#,
        )
        .unwrap();

        let mapping = config.to_mapping().unwrap();
        for key in [
            "assume_role_arn",
            "assume_role_duration_seconds",
            "skip_workgroup_check",
            "poll_interval",
            "s3_data_dir",
            "seed_s3_upload_args",
        ] {
            assert!(
                mapping.contains_key(key),
                "`{key}` must reach the auth layer"
            );
        }
    }

    #[test]
    fn test_athena_target_context() {
        let config: DbConfig = dbt_yaml::from_str(
            "type: athena\n\
             region_name: eu-west-1\n\
             s3_staging_dir: s3://bucket/athena/\n\
             schema: analytics\n\
             work_group: analytics-wg\n\
             aws_profile_name: dbt\n\
             threads: \"8\"\n",
        )
        .unwrap();

        let TargetContext::Athena(target) = TargetContext::try_from(config).unwrap() else {
            panic!("expected athena target context");
        };
        assert_eq!(target.region_name.as_deref(), Some("eu-west-1"));
        assert_eq!(
            target.s3_staging_dir.as_deref(),
            Some("s3://bucket/athena/")
        );
        assert_eq!(target.work_group.as_deref(), Some("analytics-wg"));
        assert_eq!(target.aws_profile_name.as_deref(), Some("dbt"));
        assert_eq!(target.__common__.database, DEFAULT_ATHENA_CATALOG);
        assert_eq!(target.__common__.schema, "analytics");
        assert_eq!(target.__common__.type_, "athena");
        assert_eq!(target.__common__.threads, Some(8));
    }

    #[test]
    fn test_athena_target_context_requires_schema() {
        let config: DbConfig = dbt_yaml::from_str(
            "type: athena\n\
             region_name: eu-west-1\n\
             s3_staging_dir: s3://bucket/athena/\n",
        )
        .unwrap();

        let Err(err) = TargetContext::try_from(config) else {
            panic!("expected a missing-schema error");
        };
        assert!(err.contains("`schema`"), "got: {err}");
    }
}
