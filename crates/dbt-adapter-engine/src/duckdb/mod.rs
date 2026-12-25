pub mod attach;
pub mod motherduck_attach;
pub mod seed;

use dbt_adapter_core::AdapterType;
use dbt_auth::AdapterConfig;
use dbt_schemas::schemas::dbt_catalogs::{CatalogSpecView, CatalogType};

use crate::errors::{AdapterError, adbc_error_to_adapter_error};

/// Adds `config_options` context to an error from creating a DuckDB database, which is where
/// DuckDB validates those options.
pub fn database_init_error(
    mut err: adbc_core::error::Error,
    config: &AdapterConfig,
) -> AdapterError {
    let has_options = !config.use_remote_credentials()
        && config
            .get("config_options")
            .and_then(dbt_yaml::Value::as_mapping)
            .is_some_and(|options| !options.is_empty());
    if has_options {
        err.message = format!(
            "DuckDB database initialization failed with profile config_options applied: {}",
            err.message
        );
    }
    adbc_error_to_adapter_error(err)
}

/// An external Iceberg REST catalog that DuckDB reaches through an Iceberg REST
/// `ATTACH`. Returned instead of a bare bool so callers see *which* catalog
/// matched (its sanitized attach alias) rather than only whether one did.
pub struct ExternalIcebergAttach {
    pub attach_alias: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuckDbAttachKind {
    /// Horizon, Unity, and Glue are Iceberg REST services under the hood.
    IcebergRest,
    DuckLake,
}

pub fn duckdb_attaches_via(catalog_type: CatalogType) -> Option<DuckDbAttachKind> {
    match catalog_type {
        CatalogType::IcebergRest
        | CatalogType::Horizon
        | CatalogType::Unity
        | CatalogType::Glue => Some(DuckDbAttachKind::IcebergRest),
        CatalogType::DuckLake => Some(DuckDbAttachKind::DuckLake),
        CatalogType::LocalFilesystem
        | CatalogType::HiveMetastore
        | CatalogType::BiglakeMetastore
        | CatalogType::SnowflakeBuiltIn
        | CatalogType::SnowflakeNative
        | CatalogType::BigqueryNative
        | CatalogType::DuckdbNative
        | CatalogType::SparkNative
        | CatalogType::MotherDuck => None,
    }
}

/// DuckDB-specific classification of a single catalog spec.
pub trait CatalogSpecDuckDbExt {
    /// `Some(..)` iff this catalog is an external Iceberg REST-attached catalog
    /// (IcebergRest/Horizon/Unity/Glue with `table_format: iceberg` and a `duckdb`
    /// config block), carrying its sanitized `ATTACH` alias.
    fn external_iceberg_attach(&self) -> Option<ExternalIcebergAttach>;

    fn resolved_attach_alias(&self) -> Option<String>;
}

impl CatalogSpecDuckDbExt for CatalogSpecView<'_> {
    fn external_iceberg_attach(&self) -> Option<ExternalIcebergAttach> {
        // DuckDB exposes these catalogs through Iceberg REST-style attachments.
        // Their information_schema coverage is incomplete, so schema-wide listing
        // is avoided while targeted DESCRIBE-based get_relation remains available.
        let is_external_iceberg = duckdb_attaches_via(self.catalog_type)
            == Some(DuckDbAttachKind::IcebergRest)
            && self.table_format.is_iceberg();
        if !is_external_iceberg {
            return None;
        }

        Some(ExternalIcebergAttach {
            attach_alias: self.resolved_attach_alias()?,
        })
    }

    /// Single source of truth for alias resolution, so routing and attachment
    /// can never drift apart.
    fn resolved_attach_alias(&self) -> Option<String> {
        let duckdb_block = self
            .config_block(AdapterType::DuckDB.as_ref())
            .or_else(|| self.config_block(AdapterType::LakeCompute.as_ref()))?;
        let alias = duckdb_block
            .get(dbt_yaml::Value::from("catalog_database"))
            .and_then(|value| value.as_str())
            .unwrap_or(self.name);
        Some(dbt_adapter_sql::ident::sanitize_identifier(
            alias,
            AdapterType::DuckDB,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::AdapterErrorKind;
    use dbt_adbc::{Backend, driver};

    #[test]
    fn database_error_context_is_limited_to_nonempty_config_options() {
        for (yaml, remote, has_context) in [
            ("config_options: {threads: 2}", false, true),
            ("config_options: {threads: 2}", true, false),
            ("config_options: {}", false, false),
            ("config_options: null", false, false),
            ("path: dev.duckdb", false, false),
        ] {
            let config = AdapterConfig::new(dbt_yaml::from_str(yaml).unwrap())
                .with_remote_credentials(remote);
            let mut err = adbc_core::error::Error::with_message_and_status(
                "original driver error",
                adbc_core::error::Status::Unauthenticated,
            );
            err.sqlstate = [50, 56, 48, 48, 48]; // 28000
            err.vendor_code = 42;
            let err = database_init_error(err, &config);
            assert_eq!(
                err.message().contains("config_options"),
                has_context,
                "{yaml}"
            );
            assert!(err.message().ends_with("original driver error"));
            assert_eq!(err.kind(), AdapterErrorKind::Authentication);
            assert_eq!(err.sqlstate(), "28000");
            assert_eq!(err.vendor_code(), Some(42));
        }
    }

    #[test]
    #[ignore = "loads the DuckDB ADBC driver from the system, local cache, or CDN"]
    fn config_options_driver_errors_include_profile_context() {
        let mut driver =
            driver::Builder::new(Backend::DuckDB, driver::LoadStrategy::SystemThenCdnCache)
                .try_load()
                .unwrap();
        let auth = dbt_auth::auth_for_backend(Backend::DuckDB);
        for options in ["{not_a_duckdb_option: true}", "{threads: not_an_integer}"] {
            let config = AdapterConfig::new(
                dbt_yaml::from_str(&format!("config_options: {options}")).unwrap(),
            );
            let builder = auth.configure(&config).unwrap();
            let err = match builder.build(&mut driver) {
                Ok(_) => panic!("invalid config_options must fail database initialization"),
                Err(err) => err,
            };
            let original_message = err.message.clone();
            let err = database_init_error(err, &config);
            assert!(err.message().contains("config_options"));
            assert!(err.message().ends_with(&original_message));
        }
    }
}
