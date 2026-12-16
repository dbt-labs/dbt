use std::fs;

use crate::{AdapterConfig, Auth, AuthArgsIR, AuthError, AuthWarningPrinter, PrivateKeySource};
use database::Builder as DatabaseBuilder;

use dbt_adbc::salesforce::auth_type;
use dbt_adbc::{Backend, database, salesforce};

pub struct SalesforceAuth {
    pub warning_printer: Box<dyn AuthWarningPrinter>,
}

impl SalesforceAuth {
    pub fn new(warning_printer: Box<dyn AuthWarningPrinter>) -> Self {
        Self { warning_printer }
    }
}

/// Salesforce authentication methods
enum SalesforceAuthType<'a> {
    /// JWT Bearer authentication for Salesforce
    JwtBearer { private_key: PrivateKeySource<'a> },
    /// Username/Password authentication
    UsernamePassword {
        client_secret: &'a str,
        password: &'a str,
    },
}

struct SalesforceConnArgs<'a> {
    pub username: &'a str,
    pub client_id: &'a str,
    pub login_url: &'a str,
}

struct SalesforceAuthIR<'a> {
    pub auth: SalesforceAuthType<'a>,
    pub conn: SalesforceConnArgs<'a>,
}

impl<'a> AuthArgsIR for SalesforceAuthIR<'a> {
    fn apply(
        self: Box<Self>,
        mut builder: DatabaseBuilder,
        _warning_printer: &dyn AuthWarningPrinter,
    ) -> Result<DatabaseBuilder, AuthError> {
        match self.auth {
            SalesforceAuthType::JwtBearer { private_key } => {
                builder.with_named_option(salesforce::AUTH_TYPE, auth_type::JWT)?;
                let private_key = match private_key {
                    PrivateKeySource::Raw(key) => key.to_string(),
                    PrivateKeySource::FilePath(path) => fs::read_to_string(path)?,
                };
                builder.with_named_option(salesforce::JWT_PRIVATE_KEY, private_key)?;
            }
            SalesforceAuthType::UsernamePassword {
                client_secret,
                password,
            } => {
                builder.with_named_option(salesforce::AUTH_TYPE, auth_type::USERNAME_PASSWORD)?;
                builder.with_named_option(salesforce::CLIENT_SECRET, client_secret)?;
                builder.with_named_option(salesforce::PASSWORD, password)?;
            }
        }

        let SalesforceConnArgs {
            username,
            client_id,
            login_url,
        } = self.conn;
        builder.with_named_option(salesforce::USERNAME, username)?;
        builder.with_named_option(salesforce::CLIENT_ID, client_id)?;
        builder.with_named_option(salesforce::LOGIN_URL, login_url)?;

        Ok(builder)
    }
}

fn parse_auth_type<'a>(
    config: &'a AdapterConfig,
    _warning_printer: &dyn AuthWarningPrinter,
) -> Result<SalesforceAuthType<'a>, AuthError> {
    let method = config.require_str("method")?;

    let auth_method = match method {
        "jwt_bearer" => {
            let private_key = config.get_str("private_key");
            let private_key_path = config.get_str("private_key_path");

            // Validate that exactly one private key source is provided
            let private_key = match (private_key, private_key_path) {
                (Some(_), Some(_)) => {
                    return Err(AuthError::config(
                        "Cannot specify both 'private_key' and 'private_key_path'. Choose one.",
                    ));
                }
                (None, None) => {
                    return Err(AuthError::config(
                        "JWT authentication requires either 'private_key' or 'private_key_path'.",
                    ));
                }
                (Some(private_key), None) => PrivateKeySource::Raw(private_key),
                (None, Some(private_key_path)) => PrivateKeySource::FilePath(private_key_path),
            };
            SalesforceAuthType::JwtBearer { private_key }
        }
        "username_password" => SalesforceAuthType::UsernamePassword {
            client_secret: config.require_str("client_secret")?,
            password: config.require_str("password")?,
        },
        unsupported_method => {
            return Err(AuthError::config(format!(
                "Unsupported authentication method '{unsupported_method}' for Salesforce.
 Supported methods: 'jwt_bearer', 'username_password'"
            )));
        }
    };

    Ok(auth_method)
}

fn parse_connection_args<'a>(
    config: &'a AdapterConfig,
) -> Result<SalesforceConnArgs<'a>, AuthError> {
    Ok(SalesforceConnArgs {
        username: config.require_str("username")?,
        client_id: config.require_str("client_id")?,
        login_url: config.require_str("login_url")?,
    })
}

fn apply_connection_args(
    _config: &AdapterConfig,
    builder: DatabaseBuilder,
    _warning_printer: &dyn AuthWarningPrinter,
) -> Result<DatabaseBuilder, AuthError> {
    Ok(builder)
}

impl Auth for SalesforceAuth {
    fn backend(&self) -> Backend {
        Backend::Salesforce
    }

    fn parse_auth<'a>(
        &self,
        config: &'a AdapterConfig,
    ) -> Result<Box<dyn AuthArgsIR + 'a>, AuthError> {
        let auth = parse_auth_type(config, self.warning_printer.as_ref())?;
        let conn = parse_connection_args(config)?;
        Ok(Box::new(SalesforceAuthIR { auth, conn }))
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
    use crate::test_options::other_option_value;
    use dbt_test_primitives::assert_contains;
    use dbt_yaml::Mapping;

    #[test]
    fn test_jwt_bearer_private_key() {
        let config = Mapping::from_iter([
            ("method".into(), "jwt_bearer".into()),
            ("username".into(), "user@example.com".into()),
            ("client_id".into(), "client".into()),
            ("login_url".into(), "https://login.salesforce.com".into()),
            ("private_key".into(), "KEYDATA".into()),
        ]);

        let builder = SalesforceAuth::new(Box::new(crate::NoopAuthWarningPrinter))
            .configure(&AdapterConfig::new(config))
            .expect("configure");

        assert_eq!(
            other_option_value(&builder, salesforce::AUTH_TYPE).unwrap(),
            auth_type::JWT
        );
        assert_eq!(
            other_option_value(&builder, salesforce::JWT_PRIVATE_KEY).unwrap(),
            "KEYDATA"
        );
    }

    #[test]
    fn test_jwt_bearer_conflicting_keys_error() {
        let config = Mapping::from_iter([
            ("method".into(), "jwt_bearer".into()),
            ("username".into(), "user@example.com".into()),
            ("client_id".into(), "client".into()),
            ("login_url".into(), "https://login.salesforce.com".into()),
            ("private_key".into(), "KEYDATA".into()),
            ("private_key_path".into(), "/tmp/key.pem".into()),
        ]);

        let err = SalesforceAuth::new(Box::new(crate::NoopAuthWarningPrinter))
            .configure(&AdapterConfig::new(config))
            .expect_err("configure should fail");
        assert_contains!(
            err.msg(),
            "Cannot specify both 'private_key' and 'private_key_path'. Choose one."
        );
    }
}
