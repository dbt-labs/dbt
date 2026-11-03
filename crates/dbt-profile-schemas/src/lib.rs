use dbt_adapter_core::AdapterType;
use dbt_common::{ErrorCode, FsResult, fs_err};
use dbt_schemas::schemas::profiles::DbConfig;

mod bigquery_config;
mod clickhouse_config;
mod databricks_config;
mod duckdb_config;
mod exasol_config;
mod fabric_config;
mod postgres_config;
mod redshift_config;
mod singlestore_config;
mod snowflake_config;

pub mod common;
pub mod headless;
pub mod profile;

pub use headless::apply_values;
pub use singlestore_config::setup_singlestore_profile;

pub struct ProfileSetup {
    adapter_type: AdapterType,
}

impl ProfileSetup {
    pub fn new(adapter_type: AdapterType) -> Self {
        Self { adapter_type }
    }

    /// Takes a type-erased config, unpacks the typed config, then boxes the
    /// resulting config again.
    ///
    /// NOTE(felipecrv): this should be simplified by using type-erased
    /// configurations across the complete configuration pipeline.
    #[allow(clippy::cognitive_complexity)]
    pub fn setup(self, existing_config: Option<&DbConfig>) -> FsResult<DbConfig> {
        use AdapterType::*;

        macro_rules! unwrap_db_config {
            ($variant:ident) => {
                match existing_config {
                    None => None,
                    Some(DbConfig::$variant(c)) => Some(c),
                    Some(_) => {
                        debug_assert!(false, "DbConfig variant doesn't match AdapterType");
                        None
                    }
                }
            };
        }

        match self.adapter_type {
            Snowflake => {
                let c0 = unwrap_db_config!(Snowflake);
                let c1 = snowflake_config::setup_snowflake_profile(c0.map(Box::as_ref))?;
                Ok(DbConfig::Snowflake(c1))
            }
            Bigquery => {
                let c0 = unwrap_db_config!(Bigquery);
                let c1 = bigquery_config::setup_bigquery_profile(c0.map(Box::as_ref))?;
                Ok(DbConfig::Bigquery(c1))
            }
            Databricks => {
                let c0 = unwrap_db_config!(Databricks);
                let c1 = databricks_config::setup_databricks_profile(c0.map(Box::as_ref))?;
                Ok(DbConfig::Databricks(c1))
            }
            Redshift => {
                let c0 = unwrap_db_config!(Redshift);
                let c1 = redshift_config::setup_redshift_profile(c0.map(Box::as_ref))?;
                Ok(DbConfig::Redshift(c1))
            }
            Spark => {
                let _c0 = unwrap_db_config!(Spark);
                todo!("setup_spark_profile")
            }
            DuckDB => {
                let c0 = unwrap_db_config!(DuckDB);
                let c1 = duckdb_config::setup_duckdb_profile(c0.map(Box::as_ref))?;
                Ok(DbConfig::DuckDB(c1))
            }
            Postgres => {
                let c0 = unwrap_db_config!(Postgres);
                let c1 = postgres_config::setup_postgres_profile(c0.map(Box::as_ref))?;
                Ok(DbConfig::Postgres(c1))
            }
            Salesforce => {
                let _c0 = unwrap_db_config!(Salesforce);
                todo!("setup_salesforce_profile")
            }
            Fabric => {
                let c0 = unwrap_db_config!(Fabric);
                let c1 = fabric_config::setup_fabric_profile(c0.map(Box::as_ref))?;
                Ok(DbConfig::Fabric(c1))
            }
            ClickHouse => {
                let c0 = unwrap_db_config!(ClickHouse);
                let c1 = clickhouse_config::setup_clickhouse_profile(c0.map(Box::as_ref))?;
                Ok(DbConfig::ClickHouse(c1))
            }
            Exasol => {
                let c0 = unwrap_db_config!(Exasol);
                let c1 = exasol_config::setup_exasol_profile(c0.map(Box::as_ref))?;
                Ok(DbConfig::Exasol(c1))
            }
            Athena => {
                todo!("setup_athena_profile")
            }
            Starburst => {
                todo!("setup_starburst_profile")
            }
            Trino => {
                let _c0 = unwrap_db_config!(Trino);
                todo!("setup_trino_profile")
            }
            Datafusion => {
                let _c0 = unwrap_db_config!(Datafusion);
                todo!("setup_datafusion_profile")
            }
            Dremio => {
                todo!("setup_dremio_profile")
            }
            Oracle => {
                todo!("setup_oracle_profile")
            }
            SingleStore => {
                let c0 = unwrap_db_config!(SingleStore);
                let c1 = setup_singlestore_profile(c0.map(Box::as_ref))?;
                Ok(DbConfig::SingleStore(c1))
            }
            LakeCompute => {
                // Nothing to ask: it signs in with a Fivetran token, read from
                // the environment so it stays out of profiles.yml.
                let existing = unwrap_db_config!(LakeCompute);
                Ok(DbConfig::LakeCompute(Box::new(lake_compute_config(
                    existing.map(|c| c.as_ref()),
                ))))
            }
            MotherDuck => {
                let _c0 = unwrap_db_config!(MotherDuck);
                Err(fs_err!(
                    ErrorCode::UnsupportedFusionFeature,
                    "Interactive MotherDuck profile setup is not yet implemented."
                ))
            }
        }
    }
}

/// The env var a lakecompute output reads its Fivetran token from.
pub const LAKE_COMPUTE_TOKEN_ENV: &str = "DBT_LAKE_COMPUTE_TOKEN";

/// A lakecompute output: `method: fivetran`, its token from
/// [`LAKE_COMPUTE_TOKEN_ENV`]. Empty by default, so a profile with it loads where
/// the token isn't set (dbt renders every output of a target). An existing
/// output keeps its settings.
fn lake_compute_config(
    existing: Option<&dbt_schemas::schemas::profiles::LakeComputeConfig>,
) -> dbt_schemas::schemas::profiles::LakeComputeConfig {
    let mut config = existing.cloned().unwrap_or_default();
    config.method.get_or_insert_with(|| "fivetran".to_string());
    config
        .fivetran_credential
        .get_or_insert_with(|| format!("{{{{ env_var('{LAKE_COMPUTE_TOKEN_ENV}', '') }}}}"));
    config
}
