use super::common::*;
use dbt_common::{ErrorCode, FsResult, fs_err};
use dbt_schemas::schemas::profiles::HardchargerDbConfig;
use dbt_schemas::schemas::serde::StringOrInteger;

/// The `auth_type` choices, in the order the select prompt offers them.
const AUTH_TYPES: [&str; 4] = ["password", "token", "client_certificate", "external"];
const AUTH_TYPE_PASSWORD: i64 = 0;
const AUTH_TYPE_TOKEN: i64 = 1;
const AUTH_TYPE_CLIENT_CERTIFICATE: i64 = 2;

impl InteractiveSetup for HardchargerDbConfig {
    fn get_fields() -> Vec<ConfigField> {
        vec![
            ConfigField {
                name: "host".to_string(),
                field_type: FieldType::Input {
                    default: Some("localhost".to_string()),
                },
                condition: FieldCondition::Always,
                prompt: "Host (hostname of the Hardcharger server)".to_string(),
                required: true,
            },
            ConfigField::optional_input("port", "Port", Some("31337")),
            ConfigField::select(
                "auth_type",
                "Authentication (password, token, client_certificate, or external for the \
                 browser sign-in)",
                AUTH_TYPES.to_vec(),
                0,
            ),
            ConfigField::input("username", "Username")
                .when_field_equals("auth_type", FieldValue::Integer(AUTH_TYPE_PASSWORD)),
            ConfigField::password("password", "Password")
                .when_field_equals("auth_type", FieldValue::Integer(AUTH_TYPE_PASSWORD)),
            ConfigField::password("token", "Access token")
                .when_field_equals("auth_type", FieldValue::Integer(AUTH_TYPE_TOKEN)),
            ConfigField::input(
                "tls_client_cert",
                "Client certificate chain (file path or PEM text)",
            )
            .when_field_equals(
                "auth_type",
                FieldValue::Integer(AUTH_TYPE_CLIENT_CERTIFICATE),
            ),
            ConfigField::input(
                "tls_client_key",
                "Client certificate private key (file path or PEM text)",
            )
            .when_field_equals(
                "auth_type",
                FieldValue::Integer(AUTH_TYPE_CLIENT_CERTIFICATE),
            ),
            ConfigField {
                name: "database".to_string(),
                field_type: FieldType::Input { default: None },
                condition: FieldCondition::Always,
                prompt: "Database (the DuckDB catalog name on the server)".to_string(),
                required: true,
            },
            ConfigField {
                name: "schema".to_string(),
                field_type: FieldType::Input {
                    default: Some("main".to_string()),
                },
                condition: FieldCondition::Always,
                prompt: "Schema (created on first run if missing)".to_string(),
                required: true,
            },
            ConfigField::confirm("tls", "Connect over TLS?", true),
            ConfigField::confirm(
                "tls_skip_verify",
                "Skip TLS certificate verification? (answer yes for self-signed setups)",
                false,
            )
            .when_field_equals("tls", FieldValue::Boolean(true)),
        ]
    }

    fn set_field(&mut self, field_name: &str, value: FieldValue) -> FsResult<()> {
        match field_name {
            "host" => set_if_some(&mut self.host, as_string(value)),
            "port" => set_if_some(&mut self.port, as_port(value)),
            "auth_type" => set_if_some(&mut self.auth_type, as_auth_type(value)),
            "username" => set_if_some(&mut self.username, as_string(value)),
            "password" => set_if_some(&mut self.password, as_string(value)),
            "token" => set_if_some(&mut self.token, as_string(value)),
            "tls_client_cert" => set_if_some(&mut self.tls_client_cert, as_string(value)),
            "tls_client_key" => set_if_some(&mut self.tls_client_key, as_string(value)),
            "database" => set_if_some(&mut self.database, as_string(value)),
            "schema" => set_if_some(&mut self.schema, as_string(value)),
            "tls" => set_if_some(&mut self.tls, as_bool(value)),
            "tls_skip_verify" => set_if_some(&mut self.tls_skip_verify, as_bool(value)),
            _ => {
                return Err(fs_err!(
                    ErrorCode::InvalidArgument,
                    "Unknown field: {}",
                    field_name
                ));
            }
        }
        Ok(())
    }

    fn get_field(&self, field_name: &str) -> Option<FieldValue> {
        let string = |value: &Option<String>| value.as_ref().map(|v| FieldValue::String(v.clone()));
        match field_name {
            "host" => string(&self.host),
            "port" => self.port.as_ref().map(|v| match v {
                StringOrInteger::String(s) => FieldValue::String(s.clone()),
                StringOrInteger::Integer(i) => FieldValue::Integer(*i),
            }),
            "auth_type" => self.auth_type.as_deref().map(|auth_type| {
                let index = AUTH_TYPES
                    .iter()
                    .position(|name| *name == auth_type)
                    .unwrap_or(0);
                FieldValue::Integer(index as i64)
            }),
            "username" => string(&self.username),
            "password" => string(&self.password),
            "token" => string(&self.token),
            "tls_client_cert" => string(&self.tls_client_cert),
            "tls_client_key" => string(&self.tls_client_key),
            "database" => string(&self.database),
            "schema" => string(&self.schema),
            "tls" => self.tls.map(FieldValue::Boolean),
            "tls_skip_verify" => self.tls_skip_verify.map(FieldValue::Boolean),
            _ => None,
        }
    }

    fn is_field_set(&self, field_name: &str) -> bool {
        match field_name {
            "host" => self.host.is_some(),
            "port" => self.port.is_some(),
            "auth_type" => self.auth_type.is_some(),
            "username" => self.username.is_some(),
            "password" => self.password.is_some(),
            "token" => self.token.is_some(),
            "tls_client_cert" => self.tls_client_cert.is_some(),
            "tls_client_key" => self.tls_client_key.is_some(),
            "database" => self.database.is_some(),
            "schema" => self.schema.is_some(),
            "tls" => self.tls.is_some(),
            "tls_skip_verify" => self.tls_skip_verify.is_some(),
            _ => false,
        }
    }
}

/// Overwrite `slot` only when the prompt produced a value of the right type, so a
/// mismatched answer leaves any existing profile value in place.
fn set_if_some<T>(slot: &mut Option<T>, value: Option<T>) {
    if value.is_some() {
        *slot = value;
    }
}

fn as_string(value: FieldValue) -> Option<String> {
    match value {
        FieldValue::String(val) => Some(val),
        _ => None,
    }
}

fn as_bool(value: FieldValue) -> Option<bool> {
    match value {
        FieldValue::Boolean(val) => Some(val),
        _ => None,
    }
}

fn as_port(value: FieldValue) -> Option<StringOrInteger> {
    match value {
        FieldValue::String(val) => val.parse::<i64>().ok().map(StringOrInteger::Integer),
        FieldValue::Integer(val) => Some(StringOrInteger::Integer(val)),
        _ => None,
    }
}

/// The select prompt answers with an option index; an existing profile supplies the
/// name itself.
fn as_auth_type(value: FieldValue) -> Option<String> {
    match value {
        FieldValue::Integer(index) => usize::try_from(index)
            .ok()
            .and_then(|index| AUTH_TYPES.get(index))
            .map(|name| name.to_string()),
        FieldValue::String(val) => Some(val),
        _ => None,
    }
}

pub(crate) fn setup_hardcharger_profile(
    existing_config: Option<&HardchargerDbConfig>,
) -> FsResult<Box<HardchargerDbConfig>> {
    let default_config = HardchargerDbConfig::default();
    let mut config = ConfigProcessor::process_config(existing_config.or(Some(&default_config)))?;

    if config.threads.is_none() {
        config.threads = Some(StringOrInteger::Integer(16));
    }

    Ok(Box::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_field_maps_prompt_answers_onto_the_config() {
        let mut config = HardchargerDbConfig::default();
        config
            .set_field("host", FieldValue::String("localhost".to_string()))
            .unwrap();
        config
            .set_field("port", FieldValue::String("31337".to_string()))
            .unwrap();
        config
            .set_field("auth_type", FieldValue::Integer(3))
            .unwrap();
        config.set_field("tls", FieldValue::Boolean(false)).unwrap();

        assert_eq!(config.host.as_deref(), Some("localhost"));
        assert_eq!(config.port, Some(StringOrInteger::Integer(31337)));
        assert_eq!(config.auth_type.as_deref(), Some("external"));
        assert_eq!(config.tls, Some(false));
        assert_eq!(config.get_field("auth_type"), Some(FieldValue::Integer(3)));
    }

    #[test]
    fn set_field_keeps_existing_value_on_mismatched_answer() {
        let mut config = HardchargerDbConfig {
            host: Some("hardcharger.example.com".to_string()),
            port: Some(StringOrInteger::Integer(31337)),
            ..Default::default()
        };
        config.set_field("host", FieldValue::Boolean(true)).unwrap();
        config
            .set_field("port", FieldValue::String("not-a-port".to_string()))
            .unwrap();
        config
            .set_field("auth_type", FieldValue::Integer(9))
            .unwrap();

        assert_eq!(config.host.as_deref(), Some("hardcharger.example.com"));
        assert_eq!(config.port, Some(StringOrInteger::Integer(31337)));
        assert_eq!(config.auth_type, None);
    }

    #[test]
    fn set_field_rejects_unknown_fields() {
        let mut config = HardchargerDbConfig::default();
        assert!(
            config
                .set_field("warehouse", FieldValue::String("x".to_string()))
                .is_err()
        );
    }
}
