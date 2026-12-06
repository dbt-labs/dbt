//! Hardcharger authentication: translates a `profiles.yml` target into ADBC database
//! options for the Hardcharger driver (`adbc_driver_hardcharger`), which speaks
//! Chargewire to a Hardcharger (DuckDB) server.
//!
//! Profile keys mirror the Python `dbt-hardcharger` adapter so existing profiles keep
//! working unchanged:
//!
//! ```yaml
//! type: hardcharger
//! host: hardcharger.example.com
//! port: 31337              # default
//! username: dbt            # alias: user
//! password: secret         # alias: pass
//! database: my_db          # the DuckDB catalog to use; alias: catalog, dbname
//! schema: main
//! tls: true                # default; false is plain HTTP
//! tls_skip_verify: false   # default
//! auth_type: password      # or `token`, `client_certificate`, `external`
//! ```
use crate::{AdapterConfig, Auth, AuthError, AuthWarningPrinter, auth_configure_pipeline};
use database::Builder as DatabaseBuilder;
use dbt_adbc::hardcharger as options;
use dbt_adbc::{Backend, database};
use std::borrow::Cow;
use std::fs;

/// The Python adapter's `port` default, which it always writes into the URI. The
/// driver's own default for a URI without a port is the same.
// https://github.com/gizmodata/dbt-hardcharger/blob/0cd4fa055b156aeb76d3b99f5264383dc8eb92db/dbt/adapters/hardcharger/connections.py#L98
// https://github.com/gizmodata/hardcharger-adbc/blob/73d0aa0fed2543fea2be7cfcc0188e97c183766d/go/hardcharger/uri.go#L23
const DEFAULT_PORT: u16 = 31337;

const AUTH_TYPE_PASSWORD: &str = "password";
const AUTH_TYPE_TOKEN: &str = "token";
const AUTH_TYPE_CLIENT_CERTIFICATE: &str = "client_certificate";
const AUTH_TYPE_EXTERNAL: &str = "external";
const AUTH_TYPES: [&str; 4] = [
    AUTH_TYPE_PASSWORD,
    AUTH_TYPE_TOKEN,
    AUTH_TYPE_CLIENT_CERTIFICATE,
    AUTH_TYPE_EXTERNAL,
];

/// A sign-in that works over plain HTTP as well as TLS.
#[derive(Debug)]
enum SignIn<'a> {
    /// A missing password is sent as an empty one, as the Python adapter does.
    // https://github.com/gizmodata/dbt-hardcharger/blob/0cd4fa055b156aeb76d3b99f5264383dc8eb92db/dbt/adapters/hardcharger/connections.py#L200
    Password {
        username: Cow<'a, str>,
        password: Cow<'a, str>,
    },
    /// An access token obtained elsewhere.
    Token(Cow<'a, str>),
    /// Browser sign-in through the server's identity provider. Without
    /// `oauth_browser` the driver opens `$HARDCHARGER_BROWSER`, else the system browser.
    External { oauth_browser: Option<Cow<'a, str>> },
}

/// A PEM certificate chain and its private key: PEM text from the profile, or read
/// from the file it names.
#[derive(Debug)]
struct ClientCertificate<'a> {
    cert: Cow<'a, str>,
    key: Cow<'a, str>,
}

/// The certificates a TLS connection trusts.
#[derive(Debug)]
enum Trust<'a> {
    /// The system's CA certificates.
    System,
    /// These CA certificates instead of the system's.
    RootCerts(Cow<'a, str>),
    /// No verification of the server's certificate (`tls_skip_verify`).
    SkipVerify,
}

/// How a TLS connection signs in.
#[derive(Debug)]
enum TlsSignIn<'a> {
    /// A sign-in that also works over plain HTTP, presenting a client certificate
    /// to a server that asks for one (mutual TLS).
    Credentials {
        sign_in: SignIn<'a>,
        client_certificate: Option<ClientCertificate<'a>>,
    },
    /// The client certificate is the credential (`auth_type: client_certificate`).
    ClientCertificate(ClientCertificate<'a>),
}

#[derive(Debug)]
enum HardchargerAuthIR<'a> {
    /// `tls: false`.
    PlainHttp {
        host: &'a str,
        port: u16,
        sign_in: SignIn<'a>,
    },
    Tls {
        host: &'a str,
        port: u16,
        trust: Trust<'a>,
        sign_in: TlsSignIn<'a>,
    },
}

impl<'a> HardchargerAuthIR<'a> {
    pub fn apply(
        self,
        mut builder: DatabaseBuilder,
        _warning_printer: &dyn AuthWarningPrinter,
    ) -> Result<DatabaseBuilder, AuthError> {
        match self {
            Self::PlainHttp {
                host,
                port,
                sign_in,
            } => {
                builder.with_parse_uri(connection_uri(host, port, false))?;
                apply_sign_in(&mut builder, sign_in)?;
            }
            Self::Tls {
                host,
                port,
                trust,
                sign_in,
            } => {
                builder.with_parse_uri(connection_uri(host, port, true))?;
                match trust {
                    Trust::System => {}
                    Trust::RootCerts(root_certs) => {
                        builder.with_named_option(options::TLS_ROOT_CERTS, root_certs.as_ref())?;
                    }
                    Trust::SkipVerify => {
                        builder.with_named_option(options::TLS_SKIP_VERIFY, "true")?;
                    }
                }
                match sign_in {
                    TlsSignIn::Credentials {
                        sign_in,
                        client_certificate,
                    } => {
                        apply_sign_in(&mut builder, sign_in)?;
                        if let Some(client_certificate) = client_certificate {
                            apply_client_certificate(&mut builder, client_certificate)?;
                        }
                    }
                    TlsSignIn::ClientCertificate(client_certificate) => {
                        builder
                            .with_named_option(options::AUTH_TYPE, AUTH_TYPE_CLIENT_CERTIFICATE)?;
                        apply_client_certificate(&mut builder, client_certificate)?;
                    }
                }
            }
        }

        Ok(builder)
    }
}

fn apply_sign_in(builder: &mut DatabaseBuilder, sign_in: SignIn<'_>) -> Result<(), AuthError> {
    match sign_in {
        SignIn::Password { username, password } => {
            builder.with_username(username.as_ref());
            builder.with_password(password.as_ref());
        }
        SignIn::Token(token) => {
            builder.with_named_option(options::ACCESS_TOKEN, token.as_ref())?;
        }
        SignIn::External { oauth_browser } => {
            builder.with_named_option(options::AUTH_TYPE, AUTH_TYPE_EXTERNAL)?;
            if let Some(browser) = oauth_browser {
                builder.with_named_option(options::OAUTH_BROWSER, browser.as_ref())?;
            }
        }
    }
    Ok(())
}

fn apply_client_certificate(
    builder: &mut DatabaseBuilder,
    ClientCertificate { cert, key }: ClientCertificate<'_>,
) -> Result<(), AuthError> {
    builder.with_named_option(options::TLS_CLIENT_CERT, cert.as_ref())?;
    builder.with_named_option(options::TLS_CLIENT_KEY, key.as_ref())?;
    Ok(())
}

/// `hardcharger://` is the driver's own URI scheme: TLS by default, with `?tls=false`
/// for plain HTTP.
fn connection_uri(host: &str, port: u16, tls: bool) -> String {
    let host = if host.contains(':') && !host.starts_with('[') {
        Cow::Owned(format!("[{host}]"))
    } else {
        Cow::Borrowed(host)
    };
    let uri = format!("hardcharger://{host}:{port}");
    if tls { uri } else { uri + "?tls=false" }
}

/// Read a boolean profile field, accepting YAML booleans as well as the string
/// spellings dbt users commonly write (`"true"`, `"False"`, `"1"`, `"0"`).
fn get_flag(config: &AdapterConfig, field: &str, default: bool) -> Result<bool, AuthError> {
    if let Some(value) = config.get_bool(field) {
        return Ok(value);
    }
    match config.get_string(field) {
        None => Ok(default),
        Some(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(true),
            "false" | "0" | "no" | "off" => Ok(false),
            other => Err(AuthError::config(format!(
                "Hardcharger profile field '{field}' must be a boolean, got '{other}'"
            ))),
        },
    }
}

/// A non-empty string field, or `None`.
fn get_non_empty<'a>(config: &'a AdapterConfig, field: &str) -> Option<Cow<'a, str>> {
    config.get_string(field).filter(|value| !value.is_empty())
}

/// PEM text given directly, or read from a file path.
fn get_pem<'a>(config: &'a AdapterConfig, field: &str) -> Result<Option<Cow<'a, str>>, AuthError> {
    let Some(value) = get_non_empty(config, field) else {
        return Ok(None);
    };
    if value.contains("-----BEGIN") {
        return Ok(Some(value));
    }
    // The value is not echoed: it may be key material that lacks its PEM header.
    fs::read_to_string(value.as_ref())
        .map(|pem| Some(Cow::Owned(pem)))
        .map_err(|e| {
            AuthError::config(format!(
                "Hardcharger profile field '{field}' is neither PEM text nor a readable file ({})",
                e.kind()
            ))
        })
}

/// `username` is canonical (matching the Python adapter's `HardchargerCredentials`);
/// `user` and `pass` are accepted as aliases. An empty value counts as absent.
fn parse_credentials(config: &AdapterConfig) -> (Option<Cow<'_, str>>, Option<Cow<'_, str>>) {
    let username = get_non_empty(config, "username").or_else(|| get_non_empty(config, "user"));
    let password = get_non_empty(config, "password").or_else(|| get_non_empty(config, "pass"));
    (username, password)
}

/// The sign-in the profile asks for. Without `auth_type` it is `token` when a token is
/// given and `password` otherwise, as in the Python adapter. Settings that contradict
/// the sign-in are refused before anything is sent to the server.
// https://github.com/gizmodata/dbt-hardcharger/blob/0cd4fa055b156aeb76d3b99f5264383dc8eb92db/dbt/adapters/hardcharger/connections.py#L150-L180
fn parse_auth_type<'a>(config: &'a AdapterConfig) -> Result<Cow<'a, str>, AuthError> {
    let auth_type = match get_non_empty(config, "auth_type") {
        Some(auth_type) => auth_type,
        None if get_non_empty(config, "token").is_some() => Cow::Borrowed(AUTH_TYPE_TOKEN),
        None => Cow::Borrowed(AUTH_TYPE_PASSWORD),
    };
    if !AUTH_TYPES.contains(&auth_type.as_ref()) {
        return Err(AuthError::config(format!(
            "Hardcharger 'auth_type' must be one of {}, got '{auth_type}'",
            AUTH_TYPES.join(", ")
        )));
    }
    refuse_contradicting_settings(config, &auth_type)?;
    Ok(auth_type)
}

/// Refuses profile settings that only another `auth_type` uses.
fn refuse_contradicting_settings(config: &AdapterConfig, auth_type: &str) -> Result<(), AuthError> {
    let (username, password) = parse_credentials(config);
    refuse_unless(
        auth_type,
        AUTH_TYPE_PASSWORD,
        username.is_some() || password.is_some(),
        || {
            format!(
                "Hardcharger auth_type '{auth_type}' signs in without a user name and password: \
                 remove 'username' and 'password' from the profile"
            )
        },
    )?;
    refuse_unless(
        auth_type,
        AUTH_TYPE_TOKEN,
        get_non_empty(config, "token").is_some(),
        || format!("Hardcharger auth_type '{auth_type}' takes no 'token'"),
    )?;
    refuse_unless(
        auth_type,
        AUTH_TYPE_EXTERNAL,
        get_non_empty(config, "oauth_browser").is_some(),
        || "Hardcharger 'oauth_browser' is for auth_type 'external'".to_string(),
    )
}

/// An error when a setting is `present` and `auth_type` is not the one it belongs to.
fn refuse_unless(
    auth_type: &str,
    belongs_to: &str,
    present: bool,
    message: impl FnOnce() -> String,
) -> Result<(), AuthError> {
    if present && auth_type != belongs_to {
        return Err(AuthError::config(message()));
    }
    Ok(())
}

/// A sign-in other than `client_certificate`.
fn parse_sign_in<'a>(config: &'a AdapterConfig, auth_type: &str) -> Result<SignIn<'a>, AuthError> {
    match auth_type {
        AUTH_TYPE_PASSWORD => {
            let (username, password) = parse_credentials(config);
            let username = username.ok_or_else(|| {
                AuthError::config(
                    "Hardcharger requires 'username' in profile configuration \
                     (or another auth_type)",
                )
            })?;
            Ok(SignIn::Password {
                username,
                password: password.unwrap_or(Cow::Borrowed("")),
            })
        }
        AUTH_TYPE_TOKEN => get_non_empty(config, "token")
            .map(SignIn::Token)
            .ok_or_else(|| AuthError::config("Hardcharger auth_type 'token' requires 'token'")),
        _ => Ok(SignIn::External {
            oauth_browser: get_non_empty(config, "oauth_browser"),
        }),
    }
}

/// `tls_client_cert` and `tls_client_key`, which go together.
fn parse_client_certificate(
    config: &AdapterConfig,
) -> Result<Option<ClientCertificate<'_>>, AuthError> {
    match (
        get_pem(config, "tls_client_cert")?,
        get_pem(config, "tls_client_key")?,
    ) {
        (Some(cert), Some(key)) => Ok(Some(ClientCertificate { cert, key })),
        (None, None) => Ok(None),
        _ => Err(AuthError::config(
            "Hardcharger 'tls_client_cert' and 'tls_client_key' go together",
        )),
    }
}

fn parse_trust(config: &AdapterConfig) -> Result<Trust<'_>, AuthError> {
    // With `tls_skip_verify` the driver verifies nothing, whatever root certificates
    // it is also given:
    // https://github.com/gizmodata/chargewire-adbc/blob/8005db2608950aa606c1242a6de380e83f4a6896/go/chargewire/database.go#L613-L624
    if get_flag(config, "tls_skip_verify", false)? {
        return Ok(Trust::SkipVerify);
    }
    Ok(match get_pem(config, "tls_root_certs")? {
        Some(root_certs) => Trust::RootCerts(root_certs),
        None => Trust::System,
    })
}

fn parse_auth<'a>(
    config: &'a AdapterConfig,
    _warning_printer: &dyn AuthWarningPrinter,
) -> Result<HardchargerAuthIR<'a>, AuthError> {
    let host = config
        .get_str_non_empty("host")
        .ok_or_else(|| AuthError::config("Hardcharger requires 'host' in profile configuration"))?;

    let port = match config.get_string("port") {
        None => DEFAULT_PORT,
        Some(port) => port.trim().parse::<u16>().map_err(|_| {
            AuthError::config(format!(
                "Hardcharger 'port' must be a port number, got '{port}'"
            ))
        })?,
    };

    let auth_type = parse_auth_type(config)?;

    // TLS is on unless the profile turns it off, as in the Python adapter:
    // https://github.com/gizmodata/dbt-hardcharger/blob/0cd4fa055b156aeb76d3b99f5264383dc8eb92db/dbt/adapters/hardcharger/connections.py#L108
    if !get_flag(config, "tls", true)? {
        let has_tls_settings = get_flag(config, "tls_skip_verify", false)?
            || ["tls_root_certs", "tls_client_cert", "tls_client_key"]
                .iter()
                .any(|field| get_non_empty(config, field).is_some());
        if has_tls_settings {
            return Err(AuthError::config(
                "Hardcharger 'tls: false' is plain HTTP: remove the tls_* settings, or turn TLS on",
            ));
        }
        if auth_type == AUTH_TYPE_CLIENT_CERTIFICATE {
            return Err(AuthError::config(
                "Hardcharger auth_type 'client_certificate' needs TLS: remove 'tls: false'",
            ));
        }
        return Ok(HardchargerAuthIR::PlainHttp {
            host,
            port,
            sign_in: parse_sign_in(config, &auth_type)?,
        });
    }

    let trust = parse_trust(config)?;
    let client_certificate = parse_client_certificate(config)?;
    let sign_in = if auth_type == AUTH_TYPE_CLIENT_CERTIFICATE {
        let client_certificate = client_certificate.ok_or_else(|| {
            AuthError::config(
                "Hardcharger auth_type 'client_certificate' requires 'tls_client_cert' \
                 and 'tls_client_key'",
            )
        })?;
        TlsSignIn::ClientCertificate(client_certificate)
    } else {
        TlsSignIn::Credentials {
            sign_in: parse_sign_in(config, &auth_type)?,
            client_certificate,
        }
    };

    Ok(HardchargerAuthIR::Tls {
        host,
        port,
        trust,
        sign_in,
    })
}

fn apply_connection_args(
    _config: &AdapterConfig,
    builder: DatabaseBuilder,
    _warning_printer: &dyn AuthWarningPrinter,
) -> Result<DatabaseBuilder, AuthError> {
    Ok(builder)
}

pub struct HardchargerAuth {
    pub warning_printer: Box<dyn AuthWarningPrinter>,
}

impl HardchargerAuth {
    pub fn new(warning_printer: Box<dyn AuthWarningPrinter>) -> Self {
        Self { warning_printer }
    }
}

impl Auth for HardchargerAuth {
    fn backend(&self) -> Backend {
        Backend::Hardcharger
    }

    fn configure(&self, config: &AdapterConfig) -> Result<DatabaseBuilder, AuthError> {
        auth_configure_pipeline!(self, config, parse_auth, apply_connection_args)
    }

    fn is_interactive_auth(&self, config: &AdapterConfig) -> bool {
        matches!(
            parse_auth(config, &crate::NoopAuthWarningPrinter),
            Ok(HardchargerAuthIR::PlainHttp {
                sign_in: SignIn::External { .. },
                ..
            } | HardchargerAuthIR::Tls {
                sign_in: TlsSignIn::Credentials {
                    sign_in: SignIn::External { .. },
                    ..
                },
                ..
            })
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_options::{other_option_value, uri_value};
    use adbc_core::options::{OptionDatabase, OptionValue};
    use dbt_test_primitives::assert_contains;
    use dbt_yaml::Mapping;
    use dbt_yaml::Value as YmlValue;

    const PEM: &str = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";

    fn auth() -> HardchargerAuth {
        HardchargerAuth::new(Box::new(crate::NoopAuthWarningPrinter))
    }

    fn configure(config: Mapping) -> DatabaseBuilder {
        auth()
            .configure(&AdapterConfig::new(config))
            .expect("configure")
    }

    fn configure_err(config: Mapping) -> AuthError {
        auth()
            .configure(&AdapterConfig::new(config))
            .expect_err("configure should fail")
    }

    fn option_value(builder: &DatabaseBuilder, key: OptionDatabase) -> Option<String> {
        builder.clone().into_iter().find_map(|(k, v)| {
            if k == key {
                match v {
                    OptionValue::String(s) => Some(s),
                    _ => panic!("Expected OptionValue to be String"),
                }
            } else {
                None
            }
        })
    }

    /// Every sign-in option the builder carries, so a test compares them all at once
    /// and an option that should be absent is checked too.
    #[derive(Debug, Default, PartialEq)]
    struct SignInOptions<'a> {
        username: Option<String>,
        password: Option<String>,
        auth_type: Option<&'a str>,
        access_token: Option<&'a str>,
        oauth_browser: Option<&'a str>,
        tls_client_cert: Option<&'a str>,
        tls_client_key: Option<&'a str>,
    }

    fn sign_in_options(builder: &DatabaseBuilder) -> SignInOptions<'_> {
        SignInOptions {
            username: option_value(builder, OptionDatabase::Username),
            password: option_value(builder, OptionDatabase::Password),
            auth_type: other_option_value(builder, options::AUTH_TYPE),
            access_token: other_option_value(builder, options::ACCESS_TOKEN),
            oauth_browser: other_option_value(builder, options::OAUTH_BROWSER),
            tls_client_cert: other_option_value(builder, options::TLS_CLIENT_CERT),
            tls_client_key: other_option_value(builder, options::TLS_CLIENT_KEY),
        }
    }

    fn password_sign_in(username: &str, password: &str) -> SignInOptions<'static> {
        SignInOptions {
            username: Some(username.to_string()),
            password: Some(password.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn test_defaults_with_required_fields() {
        let builder = configure(Mapping::from_iter([
            ("host".into(), "hardcharger.example.com".into()),
            ("username".into(), "dbt".into()),
            ("password".into(), "secret".into()),
        ]));

        assert_eq!(
            uri_value(&builder),
            "hardcharger://hardcharger.example.com:31337"
        );
        assert_eq!(sign_in_options(&builder), password_sign_in("dbt", "secret"));
        for option in [options::TLS_SKIP_VERIFY, options::TLS_ROOT_CERTS] {
            assert!(other_option_value(&builder, option).is_none(), "{option}");
        }
    }

    #[test]
    fn test_custom_port_as_string_and_number() {
        let builder = configure(Mapping::from_iter([
            ("host".into(), "localhost".into()),
            ("port".into(), "9494".into()),
            ("username".into(), "dbt".into()),
        ]));
        assert_eq!(uri_value(&builder), "hardcharger://localhost:9494");

        let builder = configure(Mapping::from_iter([
            ("host".into(), "localhost".into()),
            ("port".into(), YmlValue::number(9494i64.into())),
            ("username".into(), "dbt".into()),
        ]));
        assert_eq!(uri_value(&builder), "hardcharger://localhost:9494");
    }

    #[test]
    fn test_invalid_port_returns_error() {
        let err = configure_err(Mapping::from_iter([
            ("host".into(), "localhost".into()),
            ("port".into(), "http".into()),
            ("username".into(), "dbt".into()),
        ]));
        assert_contains!(err.msg(), "'port'");
    }

    #[test]
    fn test_ipv6_host_is_bracketed() {
        let builder = configure(Mapping::from_iter([
            ("host".into(), "::1".into()),
            ("username".into(), "dbt".into()),
        ]));
        assert_eq!(uri_value(&builder), "hardcharger://[::1]:31337");
    }

    #[test]
    fn test_tls_disabled_uses_plain_http() {
        for value in [
            YmlValue::from(false),
            "false".into(),
            "False".into(),
            "0".into(),
        ] {
            let builder = configure(Mapping::from_iter([
                ("host".into(), "localhost".into()),
                ("username".into(), "dbt".into()),
                ("tls".into(), value),
            ]));
            assert_eq!(
                uri_value(&builder),
                "hardcharger://localhost:31337?tls=false"
            );
        }
    }

    #[test]
    fn test_tls_yaml_boolean_from_str() {
        let config: Mapping = dbt_yaml::from_str(
            r#"
host: localhost
username: dbt
password: dbt
tls: false
"#,
        )
        .expect("parse yaml");
        let builder = configure(config);
        assert_eq!(
            uri_value(&builder),
            "hardcharger://localhost:31337?tls=false"
        );
    }

    #[test]
    fn test_user_and_pass_aliases() {
        let builder = configure(Mapping::from_iter([
            ("host".into(), "localhost".into()),
            ("user".into(), "alias_user".into()),
            ("pass".into(), "alias_pass".into()),
        ]));
        assert_eq!(
            sign_in_options(&builder),
            password_sign_in("alias_user", "alias_pass")
        );
    }

    #[test]
    fn test_missing_password_sends_empty_password() {
        let builder = configure(Mapping::from_iter([
            ("host".into(), "localhost".into()),
            ("username".into(), "dbt".into()),
        ]));
        assert_eq!(sign_in_options(&builder), password_sign_in("dbt", ""));
    }

    #[test]
    fn test_tls_skip_verify() {
        let builder = configure(Mapping::from_iter([
            ("host".into(), "localhost".into()),
            ("username".into(), "dbt".into()),
            ("tls_skip_verify".into(), YmlValue::from(true)),
        ]));
        assert_eq!(
            other_option_value(&builder, options::TLS_SKIP_VERIFY),
            Some("true")
        );
    }

    /// The driver verifies nothing with `tls_skip_verify`, whatever root certificates
    /// it is also given, so only the skip is sent.
    #[test]
    fn test_tls_skip_verify_wins_over_root_certs() {
        let builder = configure(Mapping::from_iter([
            ("host".into(), "localhost".into()),
            ("username".into(), "dbt".into()),
            ("tls_skip_verify".into(), YmlValue::from(true)),
            ("tls_root_certs".into(), PEM.into()),
        ]));
        assert_eq!(
            other_option_value(&builder, options::TLS_SKIP_VERIFY),
            Some("true")
        );
        assert!(other_option_value(&builder, options::TLS_ROOT_CERTS).is_none());
    }

    #[test]
    fn test_tls_root_certs_as_pem_text_and_file() {
        let builder = configure(Mapping::from_iter([
            ("host".into(), "localhost".into()),
            ("username".into(), "dbt".into()),
            ("tls_root_certs".into(), PEM.into()),
        ]));
        assert_eq!(
            other_option_value(&builder, options::TLS_ROOT_CERTS),
            Some(PEM)
        );

        let dir = std::env::temp_dir().join(format!("dbt-auth-hardcharger-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ca.pem");
        fs::write(&path, PEM).unwrap();
        let builder = configure(Mapping::from_iter([
            ("host".into(), "localhost".into()),
            ("username".into(), "dbt".into()),
            ("tls_root_certs".into(), path.to_str().unwrap().into()),
        ]));
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            other_option_value(&builder, options::TLS_ROOT_CERTS),
            Some(PEM)
        );
    }

    #[test]
    fn test_unreadable_pem_file_returns_error() {
        let err = configure_err(Mapping::from_iter([
            ("host".into(), "localhost".into()),
            ("username".into(), "dbt".into()),
            ("tls_root_certs".into(), "/nonexistent/ca.pem".into()),
        ]));
        assert_contains!(err.msg(), "'tls_root_certs'");
    }

    /// A key given without its PEM header is read as a path; the error must not
    /// print it.
    #[test]
    fn test_unreadable_pem_error_does_not_echo_the_value() {
        let key_material = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSj";
        let err = configure_err(Mapping::from_iter([
            ("host".into(), "localhost".into()),
            ("auth_type".into(), "client_certificate".into()),
            ("tls_client_cert".into(), PEM.into()),
            ("tls_client_key".into(), key_material.into()),
        ]));
        assert_contains!(err.msg(), "'tls_client_key'");
        assert!(
            !err.msg().contains(key_material),
            "the error echoed the value: {}",
            err.msg()
        );
    }

    #[test]
    fn test_token_sign_in() {
        let builder = configure(Mapping::from_iter([
            ("host".into(), "localhost".into()),
            ("token".into(), "a-token".into()),
        ]));
        assert_eq!(
            sign_in_options(&builder),
            SignInOptions {
                access_token: Some("a-token"),
                ..Default::default()
            }
        );

        let err = configure_err(Mapping::from_iter([
            ("host".into(), "localhost".into()),
            ("auth_type".into(), "token".into()),
        ]));
        assert_contains!(err.msg(), "'token'");
    }

    #[test]
    fn test_client_certificate_sign_in() {
        let builder = configure(Mapping::from_iter([
            ("host".into(), "localhost".into()),
            ("auth_type".into(), "client_certificate".into()),
            ("tls_client_cert".into(), PEM.into()),
            ("tls_client_key".into(), PEM.into()),
        ]));
        assert_eq!(
            sign_in_options(&builder),
            SignInOptions {
                auth_type: Some("client_certificate"),
                tls_client_cert: Some(PEM),
                tls_client_key: Some(PEM),
                ..Default::default()
            }
        );

        let err = configure_err(Mapping::from_iter([
            ("host".into(), "localhost".into()),
            ("auth_type".into(), "client_certificate".into()),
        ]));
        assert_contains!(err.msg(), "'tls_client_cert'");
    }

    /// With a password sign-in, a client certificate is still presented to a server
    /// that asks for one (mutual TLS).
    #[test]
    fn test_password_sign_in_with_client_certificate() {
        let builder = configure(Mapping::from_iter([
            ("host".into(), "localhost".into()),
            ("username".into(), "dbt".into()),
            ("password".into(), "secret".into()),
            ("tls_client_cert".into(), PEM.into()),
            ("tls_client_key".into(), PEM.into()),
        ]));
        assert_eq!(
            sign_in_options(&builder),
            SignInOptions {
                tls_client_cert: Some(PEM),
                tls_client_key: Some(PEM),
                ..password_sign_in("dbt", "secret")
            }
        );
    }

    #[test]
    fn test_external_sign_in() {
        let config = Mapping::from_iter([
            ("host".into(), "hardcharger.example.com".into()),
            ("auth_type".into(), "external".into()),
            ("oauth_browser".into(), "none".into()),
        ]);
        let builder = configure(config.clone());
        assert_eq!(
            sign_in_options(&builder),
            SignInOptions {
                auth_type: Some("external"),
                oauth_browser: Some("none"),
                ..Default::default()
            }
        );
        assert!(auth().is_interactive_auth(&AdapterConfig::new(config)));
    }

    #[test]
    fn test_only_external_sign_in_is_interactive() {
        let config = Mapping::from_iter([
            ("host".into(), "localhost".into()),
            ("username".into(), "dbt".into()),
        ]);
        assert!(!auth().is_interactive_auth(&AdapterConfig::new(config)));
    }

    #[test]
    fn test_contradicting_settings_return_errors() {
        for (config, expected) in [
            (
                vec![("auth_type", "external"), ("username", "dbt")],
                "remove 'username' and 'password'",
            ),
            (
                vec![
                    ("username", "dbt"),
                    ("auth_type", "password"),
                    ("token", "t"),
                ],
                "takes no 'token'",
            ),
            (
                vec![("username", "dbt"), ("oauth_browser", "none")],
                "'oauth_browser'",
            ),
            (
                vec![
                    ("username", "dbt"),
                    ("tls", "false"),
                    ("tls_skip_verify", "true"),
                ],
                "'tls: false' is plain HTTP",
            ),
            (
                vec![("username", "dbt"), ("tls_client_cert", PEM)],
                "go together",
            ),
            (
                vec![("auth_type", "client_certificate"), ("tls", "false")],
                "needs TLS",
            ),
            (
                vec![("username", "dbt"), ("auth_type", "kerberos")],
                "auth_type",
            ),
            (
                vec![("username", "dbt"), ("tls_skip_verify", "maybe")],
                "tls_skip_verify",
            ),
        ] {
            let mut mapping = Mapping::from_iter([("host".into(), "localhost".into())]);
            for (key, value) in config {
                mapping.insert(key.into(), value.into());
            }
            let err = configure_err(mapping);
            assert_contains!(err.msg(), expected);
        }
    }

    #[test]
    fn test_missing_host_returns_error() {
        let err = configure_err(Mapping::from_iter([("username".into(), "dbt".into())]));
        assert_contains!(err.msg(), "'host'");
    }

    #[test]
    fn test_missing_or_empty_username_returns_error() {
        let err = configure_err(Mapping::from_iter([("host".into(), "localhost".into())]));
        assert_contains!(err.msg(), "'username'");

        let err = configure_err(Mapping::from_iter([
            ("host".into(), "localhost".into()),
            ("username".into(), "".into()),
        ]));
        assert_contains!(err.msg(), "'username'");
    }
}
