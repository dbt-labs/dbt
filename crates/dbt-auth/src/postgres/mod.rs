use crate::{AdapterConfig, Auth, AuthArgsIR, AuthError, AuthWarningPrinter};
use database::Builder as DatabaseBuilder;

use dbt_adbc::{Backend, database};
use std::borrow::Cow;

#[derive(Debug)]
enum PostgresAuthType<'a> {
    Database {
        user: &'a str,
        password: &'a str,
        host: &'a str,
        port: Cow<'a, str>,
        database: &'a str,
    },
}

struct PostgresAuthIR<'a> {
    pub auth: PostgresAuthType<'a>,
}

impl<'a> AuthArgsIR for PostgresAuthIR<'a> {
    fn apply(
        self: Box<Self>,
        mut builder: DatabaseBuilder,
        _warning_printer: &dyn AuthWarningPrinter,
    ) -> Result<DatabaseBuilder, AuthError> {
        match self.auth {
            PostgresAuthType::Database {
                user,
                password,
                host,
                port,
                database,
            } => {
                builder.with_parse_uri(format!(
                    "postgresql://{user}:{password}@{host}:{port}/{database}",
                ))?;
            }
        }

        Ok(builder)
    }
}

fn parse_auth<'a>(
    config: &'a AdapterConfig,
    _warning_printer: &dyn AuthWarningPrinter,
) -> Result<PostgresAuthType<'a>, AuthError> {
    Ok(PostgresAuthType::Database {
        user: config.require_str("user")?,
        password: config.require_str("password")?,
        host: config.require_str("host")?,
        // In profiles.yml `port` is commonly an integer; accept both numeric and string values.
        port: config.require_string("port")?,
        database: config.require_str("database")?,
    })
}

fn apply_connection_args(
    _config: &AdapterConfig,
    builder: DatabaseBuilder,
    _warning_printer: &dyn AuthWarningPrinter,
) -> Result<DatabaseBuilder, AuthError> {
    Ok(builder)
}

pub struct PostgresAuth {
    pub warning_printer: Box<dyn AuthWarningPrinter>,
}

impl PostgresAuth {
    pub fn new(warning_printer: Box<dyn AuthWarningPrinter>) -> Self {
        Self { warning_printer }
    }
}

impl Auth for PostgresAuth {
    fn backend(&self) -> Backend {
        Backend::Postgres
    }

    fn parse_auth<'a>(
        &self,
        config: &'a AdapterConfig,
    ) -> Result<Box<dyn AuthArgsIR + 'a>, AuthError> {
        let auth = parse_auth(config, self.warning_printer.as_ref())?;
        Ok(Box::new(PostgresAuthIR { auth }))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_options::uri_value;
    use dbt_test_primitives::assert_contains;
    use dbt_yaml::Mapping;

    #[test]
    fn test_uri_contains_expected_parts() {
        let config = Mapping::from_iter([
            ("user".into(), "alice".into()),
            ("password".into(), "secret".into()),
            ("host".into(), "pg.local".into()),
            ("port".into(), "5432".into()),
            ("database".into(), "db".into()),
        ]);

        let builder = PostgresAuth::new(Box::new(crate::NoopAuthWarningPrinter))
            .configure(&AdapterConfig::new(config))
            .expect("configure");

        let uri = uri_value(&builder);
        assert_contains!(&uri, "postgresql://alice:secret@pg.local:5432/db");
        assert_contains!(&uri, "user=alice");
        assert_contains!(&uri, "password=secret");
    }

    #[test]
    fn test_port_accepts_integer_value() {
        let config: Mapping = dbt_yaml::from_str(
            r#"
user: alice
password: secret
host: pg.local
port: 5432
database: db
"#,
        )
        .expect("parse yaml");

        let builder = PostgresAuth::new(Box::new(crate::NoopAuthWarningPrinter))
            .configure(&AdapterConfig::new(config))
            .expect("configure");

        let uri = uri_value(&builder);
        assert_contains!(&uri, "postgresql://alice:secret@pg.local:5432/db");
    }
}
