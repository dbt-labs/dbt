//! Classifies a DuckDB profile into a [`DuckDbTarget`]: a local or in-memory
//! database, or MotherDuck with token or browser login, in SaaS mode or not.
//!
//! The target decides how the MotherDuck token is handled, so it belongs to
//! authentication. The session setup SQL is in [`super::session_init`].

use std::borrow::Cow;

use crate::AuthError;
use crate::config::{AdapterConfig, YmlValue};
use crate::duckdb::session_init::{Attachments, Settings};

pub enum Target<'a> {
    // COPY from local files.
    Plain { path: &'a str },
    // COPY from local files.
    MotherduckBrowserLogin { path: String },
    // COPY from local files.
    MotherduckTokenAuth { path: String, token: String },
    // No COPY from files. Seeds load by in-memory insert. Python models disabled.
    MotherduckSaasBrowserLogin { path: String },
    // No COPY from files. Seeds load by in-memory insert. Python models disabled.
    MotherduckSaasTokenAuth { path: String, token: String },
}

fn is_motherduck(path: &str) -> bool {
    path.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("md:"))
        || path
            .get(..11)
            .is_some_and(|p| p.eq_ignore_ascii_case("motherduck:"))
}

fn parse_query(query: &str) -> impl Iterator<Item = (Cow<'_, str>, Cow<'_, str>)> {
    url::form_urlencoded::parse(query.as_bytes())
}

impl<'a> Target<'a> {
    pub fn from_config(config: &'a AdapterConfig) -> Result<Self, AuthError> {
        let raw = config
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let settings = Settings::from_config(config)?;
        let attachments = Attachments::from_config(config)?;
        if std::iter::once(&raw)
            .chain(attachments.paths.iter())
            .any(|p| is_motherduck(p))
        {
            let path = Self::attach_path(raw);

            // https://github.com/duckdb/dbt-duckdb/blob/67b43f1f86ef6b4252b184ebeb00b750a7e9a513/dbt/adapters/duckdb/credentials.py#L339
            let derived = match Self::database_name(raw) {
                name if name.is_empty() => "my_db".to_owned(),
                name => name,
            };
            match config.get("database").and_then(|v| v.as_str()) {
                None | Some("") => {}
                Some(requested) if requested == derived => {}
                Some(_) => {
                    return Err(AuthError::config(format!(
                        "Inconsistency detected between 'path' and 'database' fields in profile; \
                             the 'database' property must be set to '{derived}' to match the 'path'"
                    )));
                }
            }

            let target = if settings.is_saas_mode() {
                match Self::resolve_token(raw, config) {
                    Some(token) => Target::MotherduckSaasTokenAuth { path, token },
                    None => Target::MotherduckSaasBrowserLogin { path },
                }
            } else {
                match Self::resolve_token(raw, config) {
                    Some(token) => Target::MotherduckTokenAuth { path, token },
                    None => Target::MotherduckBrowserLogin { path },
                }
            };
            Ok(target)
        } else {
            // Matches upstream dbt-duckdb: `database:` for a local/in-memory
            // connection must match the name DuckDB derives from `path`, else
            // it's a hard config error (no aliasing on the primary connection).
            {
                if settings.is_saas_mode() {
                    return Err(AuthError::config(
                        "settings: motherduck_saas_mode requires a MotherDuck path (md: or motherduck:)",
                    ));
                }
                let path = match raw {
                    "" | ":memory:" => ":memory:",
                    _ => raw,
                };
                // `ducklake:` is a transparent prefix over the real path for
                // database-name derivation purposes (matches upstream).
                let derivation_path = path.strip_prefix("ducklake:").unwrap_or(path);
                let base = derivation_path
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or(derivation_path);
                let derived = if derivation_path == ":memory:" {
                    "memory"
                } else {
                    match base.rsplit_once('.') {
                        Some((stem, _)) if !stem.is_empty() => stem,
                        _ => base,
                    }
                };

                match config.get("database").and_then(|v| v.as_str()) {
                    None | Some("") => Ok(Target::Plain { path }),
                    Some(requested) if requested == derived => Ok(Target::Plain { path }),
                    Some(requested) if requested.eq_ignore_ascii_case("main") => {
                        Err(AuthError::config(
                            "database: 'main' is invalid. 'main' is DuckDB's reserved default database name"
                                .to_owned(),
                        ))
                    }
                    // Matches dbt-duckdb v1: `database:` may also name an attached
                    // database by its alias, so a project can run entirely on a
                    // remote (e.g. Quack) catalog. The alias is not rendered here:
                    // `ATTACH ... AS <alias>` already registers it.
                    Some(requested)
                        if attachments
                            .aliases
                            .iter()
                            .flatten()
                            .any(|alias| alias.eq_ignore_ascii_case(requested)) =>
                    {
                        Ok(Target::Plain { path })
                    }
                    Some(_) => Err(AuthError::config(format!(
                        "Inconsistency detected between 'path' and 'database' fields in profile; \
                         the 'database' property must be set to '{derived}' to match the 'path', \
                         or to the alias of one of the attached databases"
                    ))),
                }
            }
        }
    }

    // FIXME: token hierarchy is missing parts of the Python adapter (plugins/motherduck.py):
    // - token in attachment path query strings (Python reads these for attach-only MotherDuck)
    // - token in `plugins[].config` (Python passes MD keys from plugin config)
    // - bare `token` / `TOKEN` keys (Python's get_md_config_settings accepts them)
    // - `settings:` token is applied per cursor in Python; here it is set on the init connection
    fn resolve_token(path: &str, config: &AdapterConfig) -> Option<String> {
        if let Some(token) = config
            .get("settings")
            .and_then(|v| match v {
                YmlValue::Mapping(map, _) => map.get("motherduck_token"),
                _ => None,
            })
            .and_then(|v| v.as_str())
        {
            if !token.is_empty() {
                return Some(token.to_owned());
            }
        }

        let from_path = path.split_once('?').and_then(|(_, query)| {
            parse_query(query).find_map(|(key, value)| {
                (key == "motherduck_token" && !value.is_empty()).then(|| value.into_owned())
            })
        });
        from_path.or_else(|| std::env::var("MOTHERDUCK_TOKEN").ok())
    }

    /// Derive a database name from a MotherDuck path.
    fn database_name(path: &str) -> String {
        let stripped = if let Some(rest) = path.strip_prefix("motherduck:").or_else(|| {
            let lower = path.to_lowercase();
            if lower.starts_with("motherduck:") {
                Some(&path["motherduck:".len()..])
            } else {
                None
            }
        }) {
            rest
        } else if let Some(rest) = path.strip_prefix("md:").or_else(|| {
            let lower = path.to_lowercase();
            if lower.starts_with("md:") {
                Some(&path["md:".len()..])
            } else {
                None
            }
        }) {
            rest
        } else {
            path
        };

        stripped.split('?').next().unwrap_or("").to_owned()
    }

    /// Strip URL query parameters from a MotherDuck attach path.
    fn attach_path(path: &str) -> String {
        path.split_once('?')
            .map(|(base, _)| base.to_owned())
            .unwrap_or_else(|| path.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_from_yaml(yaml: &str) -> AdapterConfig {
        let value: YmlValue = dbt_yaml::from_str(yaml).unwrap();
        let mapping = match value {
            YmlValue::Mapping(m, _) => m,
            _ => panic!("expected mapping"),
        };
        AdapterConfig::new(mapping)
    }

    #[test]
    fn test_database_name() {
        assert_eq!(Target::database_name("md:my_db"), "my_db");
        assert_eq!(Target::database_name("md:"), "");
        assert_eq!(Target::database_name("motherduck:sales"), "sales");
        assert_eq!(
            Target::database_name("md:my_db?motherduck_token=tok123"),
            "my_db"
        );
    }

    #[test]
    fn test_attach_path_strips_query() {
        assert_eq!(
            Target::attach_path("md:my_db?motherduck_token=tok"),
            "md:my_db"
        );
        assert_eq!(
            Target::attach_path("motherduck:sales?user=1"),
            "motherduck:sales"
        );
        assert_eq!(Target::attach_path("md:plain"), "md:plain");
    }

    #[test]
    fn test_resolve_motherduck_token_from_settings() {
        let config = config_from_yaml(
            r#"
path: "md:my_db"
settings:
  motherduck_token: "my_secret_token"
"#,
        );
        assert_eq!(
            Target::resolve_token(
                config
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default(),
                &config
            ),
            Some("my_secret_token".to_owned())
        );
    }

    #[test]
    fn test_resolve_motherduck_token_from_path_query() {
        let config = config_from_yaml(
            r#"
path: "md:my_db?motherduck_token=tok_from_path"
"#,
        );
        assert_eq!(
            Target::resolve_token(
                config
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default(),
                &config
            ),
            Some("tok_from_path".to_owned())
        );
    }

    #[test]
    fn test_resolve_motherduck_token_settings_wins() {
        // When token is in both settings and path, settings wins
        let config = config_from_yaml(
            r#"
path: "md:my_db?motherduck_token=tok_from_path"
settings:
  motherduck_token: "tok_from_settings"
"#,
        );
        assert_eq!(
            Target::resolve_token(
                config
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default(),
                &config
            ),
            Some("tok_from_settings".to_owned())
        );
    }

    // -----------------------------------------------------------------------
    // Empty token in settings falls through to other sources
    // -----------------------------------------------------------------------

    #[test]
    fn test_empty_settings_token_falls_through_to_path_query() {
        let config = config_from_yaml(
            r#"
path: "md:my_db?motherduck_token=tok_from_path"
settings:
  motherduck_token: ""
"#,
        );
        // Empty settings token should be skipped; path query should win
        assert_eq!(
            Target::resolve_token(
                config
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default(),
                &config
            ),
            Some("tok_from_path".to_owned())
        );
    }

    #[test]
    fn test_empty_settings_token_with_no_other_source_returns_none() {
        let config = config_from_yaml(
            r#"
path: "md:my_db"
settings:
  motherduck_token: ""
"#,
        );
        assert_eq!(
            Target::resolve_token(
                config
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default(),
                &config
            ),
            None
        );
    }

    #[test]
    fn test_parse_query_cases() {
        assert_eq!(parse_query("").count(), 0);

        let encoded: Vec<_> = parse_query("motherduck_token=ab%2Bc+d%3D").collect();
        assert_eq!(encoded.len(), 1);
        assert_eq!(encoded[0].0, "motherduck_token");
        assert_eq!(encoded[0].1, "ab+c d=");

        let decoded: Vec<_> = parse_query("motherduck_token=abc123").collect();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].1, "abc123");
        assert!(matches!(decoded[0].1, Cow::Borrowed(_)));
    }
}
