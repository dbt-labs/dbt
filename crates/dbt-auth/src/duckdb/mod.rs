pub mod init;

use crate::{AdapterConfig, Auth, AuthArgsIR, AuthError, AuthWarningPrinter};

use dbt_adbc::{Backend, database};

pub struct DuckDbAuth {
    backend: Backend,
    pub warning_printer: Box<dyn AuthWarningPrinter>,
}

impl DuckDbAuth {
    pub fn new(backend: Backend, warning_printer: Box<dyn AuthWarningPrinter>) -> Self {
        debug_assert!(matches!(backend, Backend::DuckDB | Backend::DuckDBExtended));
        Self {
            backend,
            warning_printer,
        }
    }
}

impl Auth for DuckDbAuth {
    fn backend(&self) -> Backend {
        self.backend
    }

    fn parse_auth<'a>(
        &self,
        config: &'a AdapterConfig,
    ) -> Result<Box<dyn AuthArgsIR + 'a>, AuthError> {
        let auth_args = parse_auth(config)?;
        Ok(Box::new(auth_args))
    }

    fn warning_printer(&self) -> &dyn AuthWarningPrinter {
        self.warning_printer.as_ref()
    }

    fn apply_connection_args(
        &self,
        config: &AdapterConfig,
        builder: database::Builder,
    ) -> Result<database::Builder, AuthError> {
        apply_connection_args(config, builder, self.warning_printer())
    }
}

struct DuckDbAuthIR<'a> {
    target: init::DuckDbTarget<'a>,
    /// Whether the profile sets `path`. The builder gets the `path` option only then.
    set_path: bool,
}

fn parse_auth(config: &AdapterConfig) -> Result<DuckDbAuthIR<'_>, AuthError> {
    Ok(DuckDbAuthIR {
        target: init::DuckDbTarget::from_config(config)?,
        set_path: config.get_string("path").is_some(),
    })
}

impl AuthArgsIR for DuckDbAuthIR<'_> {
    fn apply(
        self: Box<Self>,
        mut builder: database::Builder,
        _warning_printer: &dyn AuthWarningPrinter,
    ) -> Result<database::Builder, AuthError> {
        let DuckDbAuthIR { target, set_path } = *self;

        // DuckDB requires the database path to be specified
        // The path option from profiles.yml specifies where to store the database file
        if set_path {
            let path = match &target {
                init::DuckDbTarget::Plain { path } => *path,
                init::DuckDbTarget::MotherduckBrowserLogin { path, .. }
                | init::DuckDbTarget::MotherduckTokenAuth { path, .. }
                | init::DuckDbTarget::MotherduckSaasBrowserLogin { path, .. }
                | init::DuckDbTarget::MotherduckSaasTokenAuth { path, .. } => path.as_str(),
            };
            builder
                .with_named_option("path", path)
                .map_err(|e| AuthError::Config(e.to_string()))?;
        }

        match &target {
            init::DuckDbTarget::Plain { .. }
            | init::DuckDbTarget::MotherduckBrowserLogin { .. } => {}
            init::DuckDbTarget::MotherduckTokenAuth { token, .. } => {
                builder
                    .with_named_option("motherduck_token", token.as_str())
                    .map_err(|e| AuthError::Config(e.to_string()))?;
            }
            init::DuckDbTarget::MotherduckSaasBrowserLogin { .. } => {
                // this would normally be a SET GLOBAL
                builder
                    .with_named_option("motherduck_saas_mode", "true")
                    .map_err(|e| AuthError::Config(e.to_string()))?;
            }
            init::DuckDbTarget::MotherduckSaasTokenAuth { token, .. } => {
                builder
                    .with_named_option("motherduck_token", token.as_str())
                    .map_err(|e| AuthError::Config(e.to_string()))?;
                // this would normally be a SET GLOBAL
                builder
                    .with_named_option("motherduck_saas_mode", "true")
                    .map_err(|e| AuthError::Config(e.to_string()))?;
            }
        }

        Ok(builder)
    }
}

fn apply_connection_args(
    _config: &AdapterConfig,
    builder: database::Builder,
    _warning_printer: &dyn AuthWarningPrinter,
) -> Result<database::Builder, AuthError> {
    Ok(builder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use adbc_core::options::{OptionDatabase, OptionValue};

    fn config_from_yaml(yaml: &str) -> AdapterConfig {
        let value: dbt_yaml::Value = dbt_yaml::from_str(yaml).unwrap();
        let mapping = match value {
            dbt_yaml::Value::Mapping(m, _) => m,
            _ => panic!("expected mapping"),
        };
        AdapterConfig::new(mapping)
    }

    #[test]
    fn configure_preserves_duckdb_backend_variant() {
        for backend in [Backend::DuckDB, Backend::DuckDBExtended] {
            let auth = DuckDbAuth::new(backend, Box::new(crate::NoopAuthWarningPrinter));
            let builder = auth
                .configure(&AdapterConfig::new(Default::default()))
                .unwrap();

            assert_eq!(auth.backend(), backend);
            assert_eq!(builder.backend, backend);
        }
    }

    #[test]
    fn configure_uses_in_memory_path_for_motherduck() {
        let auth = DuckDbAuth::new(
            Backend::DuckDBExtended,
            Box::new(crate::NoopAuthWarningPrinter),
        );
        let config = config_from_yaml(
            r#"
path: "md:stocks_dev"
"#,
        );

        let builder = auth.configure(&config).unwrap();
        assert!(builder.other.iter().any(|(name, value)| {
            matches!(
                (name, value),
                (
                    OptionDatabase::Other(option_name),
                    OptionValue::String(option_value)
                ) if option_name == "path" && option_value == "md:stocks_dev"
            )
        }));
        assert!(!builder.other.iter().any(|(name, _)| {
            matches!(
                name,
                OptionDatabase::Other(option_name) if option_name == "motherduck_token"
            )
        }));
    }

    #[test]
    fn configure_keeps_local_path() {
        let auth = DuckDbAuth::new(
            Backend::DuckDBExtended,
            Box::new(crate::NoopAuthWarningPrinter),
        );
        let config = config_from_yaml(
            r#"
path: "/tmp/local.duckdb"
"#,
        );

        let builder = auth.configure(&config).unwrap();
        assert!(builder.other.iter().any(|(name, value)| {
            matches!(
                (name, value),
                (
                    OptionDatabase::Other(option_name),
                    OptionValue::String(option_value)
                ) if option_name == "path" && option_value == "/tmp/local.duckdb"
            )
        }));
    }

    #[test]
    fn configure_rejects_database_main_for_memory_path() {
        let auth = DuckDbAuth::new(
            Backend::DuckDBExtended,
            Box::new(crate::NoopAuthWarningPrinter),
        );
        let config = config_from_yaml(
            r#"
database: "main"
"#,
        );

        assert!(auth.configure(&config).is_err());
    }

    #[test]
    fn configure_rejects_database_main_for_local_path() {
        let auth = DuckDbAuth::new(
            Backend::DuckDBExtended,
            Box::new(crate::NoopAuthWarningPrinter),
        );
        let config = config_from_yaml(
            r#"
path: "/tmp/local.duckdb"
database: "main"
"#,
        );

        assert!(auth.configure(&config).is_err());
    }
}
