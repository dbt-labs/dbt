//! Parses a DuckDB profile's `extension_repositories`: custom, signed extension repositories
//! (DuckDB 2.0+) to register before `extensions` are installed from them.
//!
//! Registering a repository needs the database's current state, so the adapter engine compares
//! and creates repositories, before it runs the session setup SQL from
//! [`super::session_init`]. This module only validates the declarations and reports what that
//! SQL needs from DuckDB.

use crate::AuthError;
use crate::config::{AdapterConfig, YmlValue};
use crate::duckdb::session_init::{Extensions, Settings};
use crate::duckdb::target::Target;

/// DuckDB's `allow_extension_repositories` setting. DuckDB 2.0.0 defaults to 'undecided';
/// DuckDB 2.0.1 defaults to 'hosts' and adds 'hosts_only'. DuckDB parses the value
/// case-insensitively.
// https://github.com/duckdb/duckdb/blob/d54cbbe3df17e8e5ce68312f483b4155836112aa/src/main/extension/extension_repository_manager.cpp#L201-L215
// https://github.com/duckdb/duckdb/blob/8d78114e90a53823803660bf821f6073ac87da8c/src/main/extension/extension_repository_manager.cpp#L235-L252
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DuckDbRepositoryAccess {
    Undecided,
    Hosts,
    HostsOnly,
    Allowed,
    Forbidden,
}

impl DuckDbRepositoryAccess {
    pub fn parse(value: &str) -> Option<Self> {
        [
            Self::Undecided,
            Self::Hosts,
            Self::HostsOnly,
            Self::Allowed,
            Self::Forbidden,
        ]
        .into_iter()
        .find(|access| value.eq_ignore_ascii_case(access.as_str()))
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Undecided => "undecided",
            Self::Hosts => "hosts",
            Self::HostsOnly => "hosts_only",
            Self::Allowed => "allowed",
            Self::Forbidden => "forbidden",
        }
    }

    /// Whether DuckDB distrusts repositories registered by prefix, as declared ones are:
    /// 'forbidden' distrusts every user-provided repository, 'hosts_only' all but those
    /// resolved from their host.
    // https://github.com/duckdb/duckdb/blob/d54cbbe3df17e8e5ce68312f483b4155836112aa/src/main/extension/extension_helper.cpp#L877-L882
    // https://github.com/duckdb/duckdb/blob/8d78114e90a53823803660bf821f6073ac87da8c/src/main/extension/extension_repository_manager.cpp#L271-L292
    pub fn distrusts_prefixed_repositories(self) -> bool {
        matches!(self, Self::Forbidden | Self::HostsOnly)
    }
}

/// Every repository built into DuckDB. None of them can be declared. Session setup keeps its own
/// list of the built-in repositories that a plain `LOAD` is enough for.
// https://github.com/duckdb/duckdb/blob/d54cbbe3df17e8e5ce68312f483b4155836112aa/src/main/extension_install_info.cpp#L27-L33
const BUILT_IN_REPOSITORIES: &[&str] = &[
    "core",
    "core_nightly",
    "community",
    "local_build_debug",
    "local_build_release",
];

/// How a declared repository's signing key is trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DuckDbRepositoryKey<'a> {
    /// No `public_key`: DuckDB fetches the key from the prefix when it registers the
    /// repository, then keeps using the stored key.
    Discovered,
    /// `public_key`: a PEM key, several concatenated PEM keys, or a PEM key's base64 body.
    Pinned(&'a str),
}

/// An `extension_repositories` entry: a custom, signed repository (DuckDB 2.0+).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DuckDbRepositoryDeclaration<'a> {
    pub name: &'a str,
    pub prefix: &'a str,
    pub key: DuckDbRepositoryKey<'a>,
}

/// The `extension_repositories` of a DuckDB profile, and how its `extensions` use
/// user-provided repositories.
pub struct DuckDbExtensionRepositories<'a> {
    declarations: Vec<DuckDbRepositoryDeclaration<'a>>,
    /// Whether an `extensions` entry names a repository other than the built-in ones that
    /// session setup loads with a plain `LOAD`.
    uses_user_repository: bool,
    /// Whether session setup runs `INSTALL`; under MotherDuck SaaS it only runs `LOAD`.
    installs_extensions: bool,
}

impl<'a> DuckDbExtensionRepositories<'a> {
    pub fn from_config(config: &'a AdapterConfig) -> Result<Self, AuthError> {
        let declarations = DuckDbRepositoryDeclaration::all_from_config(config)?;
        // Repositories are registered before `settings` are applied, so a setting that distrusts
        // them would only take effect after they were trusted. DuckDB matches setting names
        // case-insensitively:
        // https://github.com/duckdb/duckdb/blob/d54cbbe3df17e8e5ce68312f483b4155836112aa/src/include/duckdb/common/identifier.hpp#L32-L33
        if !declarations.is_empty() {
            let distrusting = Settings::from_config(config)?
                .settings()
                .filter(|(key, _)| key.eq_ignore_ascii_case("allow_extension_repositories"))
                .filter_map(|(_, value)| value.as_str().and_then(DuckDbRepositoryAccess::parse))
                .find(|access| access.distrusts_prefixed_repositories());
            if let Some(access) = distrusting {
                return Err(AuthError::config(format!(
                    "settings.allow_extension_repositories: '{}' conflicts with extension_repositories, \
                     which are registered before settings are applied",
                    access.as_str()
                )));
            }
        }
        let installs_extensions = !matches!(
            Target::from_config(config)?,
            Target::MotherduckSaasBrowserLogin { .. } | Target::MotherduckSaasTokenAuth { .. }
        );
        Ok(DuckDbExtensionRepositories {
            declarations,
            uses_user_repository: Extensions::from_config(config)?.uses_user_repository(),
            installs_extensions,
        })
    }

    /// The repositories to register before extensions are installed.
    pub fn declarations(&self) -> &[DuckDbRepositoryDeclaration<'a>] {
        &self.declarations
    }

    /// Whether session setup depends on user-provided repositories, which only DuckDB 2.0+
    /// supports: declared ones, or ones that `extensions` load from.
    pub fn uses_user_repositories(&self) -> bool {
        !self.declarations.is_empty() || self.uses_user_repository
    }

    /// Whether session setup installs from a user-provided repository, which DuckDB 2.0.0 only
    /// permits while `allow_extension_repositories` is 'allowed', even when the extension is
    /// already installed. DuckDB 2.0.1 also permits it under its 'hosts' default.
    // https://github.com/duckdb/duckdb/blob/d54cbbe3df17e8e5ce68312f483b4155836112aa/src/main/extension/extension_install_dynamic.cpp#L438-L445
    // https://github.com/duckdb/duckdb/blob/8d78114e90a53823803660bf821f6073ac87da8c/src/main/extension/extension_install_dynamic.cpp#L429-L437
    pub fn installs_from_user_repositories(&self) -> bool {
        self.installs_extensions && self.uses_user_repository
    }
}

/// A mapping entry of a profile list such as `extension_repositories[2]`, for field validation
/// with errors that name the field and never echo its value.
struct ListItem<'a> {
    list: &'static str,
    index: usize,
    map: &'a dbt_yaml::Mapping,
}

impl<'a> ListItem<'a> {
    /// Rejects fields other than `fields`.
    fn new(
        list: &'static str,
        index: usize,
        map: &'a dbt_yaml::Mapping,
        fields: &[&str],
    ) -> Result<Self, AuthError> {
        let item = ListItem { list, index, map };
        match map
            .keys()
            .find(|k| !k.as_str().is_some_and(|k| fields.contains(&k)))
            .map(|k| k.as_str())
        {
            None => Ok(item),
            Some(Some(key)) => Err(item.item_error(&format!("unknown field '{key}'"))),
            Some(None) => Err(item.item_error("field names must be strings")),
        }
    }

    fn item_error(&self, message: &str) -> AuthError {
        AuthError::config(format!("{}[{}]: {message}", self.list, self.index))
    }

    fn field_error(&self, field: &str, message: &str) -> AuthError {
        AuthError::config(format!("{}[{}].{field}: {message}", self.list, self.index))
    }

    /// `field` as an actual YAML string accepted by `valid`.
    fn required_str(
        &self,
        field: &str,
        valid: fn(&str) -> bool,
        expected: &str,
    ) -> Result<&'a str, AuthError> {
        match self.map.get(field) {
            Some(YmlValue::String(value, _)) if valid(value) => Ok(value),
            Some(_) => Err(self.field_error(field, expected)),
            None => Err(self.item_error(&format!("missing required field '{field}'"))),
        }
    }

    /// Like [`Self::required_str`], but a missing or null `field` is `None`.
    fn optional_str(
        &self,
        field: &str,
        valid: fn(&str) -> bool,
        expected: &str,
    ) -> Result<Option<&'a str>, AuthError> {
        match self.map.get(field) {
            None | Some(YmlValue::Null(_)) => Ok(None),
            _ => self.required_str(field, valid, expected).map(Some),
        }
    }
}

impl<'a> DuckDbRepositoryDeclaration<'a> {
    const FIELDS: &'static [&'static str] = &["name", "prefix", "public_key"];

    // https://github.com/duckdb/dbt-duckdb/blob/2c6cc268a85280cf57a4257eea2b6b5d5944824f/dbt/adapters/duckdb/credentials.py#L174-L199
    fn from_item(i: usize, item: &'a YmlValue) -> Result<Self, AuthError> {
        let YmlValue::Mapping(map, _) = item else {
            return Err(AuthError::config(format!(
                "extension_repositories[{i}]: expected a mapping with 'name', 'prefix' and optional 'public_key'"
            )));
        };
        let item = ListItem::new("extension_repositories", i, map, Self::FIELDS)?;
        let name = item.required_str(
            "name",
            is_repository_name,
            "expected a repository name of ASCII letters, digits, '_' and '-'",
        )?;
        // DuckDB lowercases user repository names before rejecting built-in ones.
        // https://github.com/duckdb/duckdb/blob/d54cbbe3df17e8e5ce68312f483b4155836112aa/src/main/extension/extension_repository_manager.cpp#L372-L376
        if BUILT_IN_REPOSITORIES
            .iter()
            .any(|built_in| built_in.eq_ignore_ascii_case(name))
        {
            return Err(item.field_error(
                "name",
                &format!("'{name}' is built into DuckDB and cannot be declared"),
            ));
        }
        let prefix = item.required_str(
            "prefix",
            |prefix| !prefix.is_empty(),
            "expected a non-empty string",
        )?;
        // `public_key: null` is the same as omitting it, matching the profile schema.
        let key = match item.optional_str(
            "public_key",
            |key| !key.trim().is_empty(),
            "expected a non-empty string",
        )? {
            None => DuckDbRepositoryKey::Discovered,
            Some(key) => DuckDbRepositoryKey::Pinned(key),
        };
        Ok(DuckDbRepositoryDeclaration { name, prefix, key })
    }

    /// Parses and validates every `extension_repositories` entry.
    fn all_from_config(config: &'a AdapterConfig) -> Result<Vec<Self>, AuthError> {
        let items = match config.get("extension_repositories") {
            None | Some(YmlValue::Null(_)) => return Ok(vec![]),
            Some(YmlValue::Sequence(seq, _)) => seq,
            Some(_) => {
                return Err(AuthError::config(
                    "extension_repositories: expected a sequence",
                ));
            }
        };
        let mut declarations: Vec<Self> = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            let declaration = Self::from_item(i, item)?;
            if let Some(j) = declarations
                .iter()
                .position(|other| other.name.eq_ignore_ascii_case(declaration.name))
            {
                return Err(AuthError::config(format!(
                    "extension_repositories[{i}].name: duplicates extension_repositories[{j}] (repository names are case-insensitive)"
                )));
            }
            declarations.push(declaration);
        }
        Ok(declarations)
    }
}

/// Whether `name` is a valid name for a declared repository, which never needs escaping inside
/// double quotes. DuckDB 2.0.0 applies the same rule to user-provided repository names:
// https://github.com/duckdb/duckdb/blob/d54cbbe3df17e8e5ce68312f483b4155836112aa/src/main/extension/extension_repository_manager.cpp#L252-L263
fn is_repository_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::duckdb::session_init::generate_duckdb_init_sql;

    fn config_from_yaml(yaml: &str) -> AdapterConfig {
        let value: YmlValue = dbt_yaml::from_str(yaml).unwrap();
        let mapping = match value {
            YmlValue::Mapping(m, _) => m,
            _ => panic!("expected mapping"),
        };
        AdapterConfig::new(mapping)
    }

    #[test]
    fn test_extension_repositories_parse_with_and_without_key() {
        let config = config_from_yaml(
            r#"
extension_repositories:
  - name: query_farm
    prefix: https://duckdb-extensions.query.farm
  - name: Other-Repo_2
    prefix: /srv/extensions
    public_key: null
  - name: pinned
    prefix: https://pinned.invalid
    public_key: "-----BEGIN PUBLIC KEY-----\nABC=\n-----END PUBLIC KEY-----\n"
"#,
        );
        let repositories = DuckDbExtensionRepositories::from_config(&config).unwrap();
        assert_eq!(
            repositories.declarations(),
            [
                DuckDbRepositoryDeclaration {
                    name: "query_farm",
                    prefix: "https://duckdb-extensions.query.farm",
                    key: DuckDbRepositoryKey::Discovered,
                },
                DuckDbRepositoryDeclaration {
                    name: "Other-Repo_2",
                    prefix: "/srv/extensions",
                    key: DuckDbRepositoryKey::Discovered,
                },
                DuckDbRepositoryDeclaration {
                    name: "pinned",
                    prefix: "https://pinned.invalid",
                    key: DuckDbRepositoryKey::Pinned(
                        "-----BEGIN PUBLIC KEY-----\nABC=\n-----END PUBLIC KEY-----\n"
                    ),
                },
            ]
        );
        assert!(repositories.uses_user_repositories());
        assert!(!repositories.installs_from_user_repositories());

        for empty in [
            "",
            "extension_repositories: null",
            "extension_repositories: []",
        ] {
            let config = config_from_yaml(&format!("path: ':memory:'\n{empty}"));
            let repositories = DuckDbExtensionRepositories::from_config(&config).unwrap();
            assert!(repositories.declarations().is_empty());
            assert!(!repositories.uses_user_repositories());
        }
    }

    #[test]
    fn test_extension_repository_errors_name_the_field() {
        const VALID: &str = "{name: repo_a, prefix: 'https://a.invalid'}";
        for (repositories, expected) in [
            ("repo_a", "extension_repositories: expected a sequence"),
            ("[7]", "extension_repositories[0]: expected a mapping"),
            (
                "[{name: repo_a, prefix: x, url: y}]",
                "extension_repositories[0]: unknown field 'url'",
            ),
            (
                "[{prefix: x}]",
                "extension_repositories[0]: missing required field 'name'",
            ),
            (
                "[{name: repo_a}]",
                "extension_repositories[0]: missing required field 'prefix'",
            ),
            (
                "[{name: '', prefix: x}]",
                "extension_repositories[0].name: expected",
            ),
            (
                "[{name: 7, prefix: x}]",
                "extension_repositories[0].name: expected",
            ),
            (
                "[{name: 'query farm', prefix: x}]",
                "extension_repositories[0].name: expected",
            ),
            (
                "[{name: 'a\"b', prefix: x}]",
                "extension_repositories[0].name: expected",
            ),
            (
                "[{name: community, prefix: x}]",
                "extension_repositories[0].name: 'community' is built into DuckDB",
            ),
            (
                "[{name: Core_Nightly, prefix: x}]",
                "extension_repositories[0].name: 'Core_Nightly' is built into DuckDB",
            ),
            (
                "[{name: repo_a, prefix: ''}]",
                "extension_repositories[0].prefix: expected a non-empty string",
            ),
            (
                "[{name: repo_a, prefix: 7}]",
                "extension_repositories[0].prefix: expected a non-empty string",
            ),
            (
                "[{name: repo_a, prefix: x, public_key: '  '}]",
                "extension_repositories[0].public_key: expected a non-empty string",
            ),
            (
                "[{name: repo_a, prefix: x, public_key: [secret-key]}]",
                "extension_repositories[0].public_key: expected a non-empty string",
            ),
            (
                &format!("[{VALID}, {{name: REPO_A, prefix: 'https://b.invalid'}}]"),
                "extension_repositories[1].name: duplicates extension_repositories[0]",
            ),
        ] {
            let config = config_from_yaml(&format!("extension_repositories: {repositories}"));
            let err = DuckDbExtensionRepositories::from_config(&config)
                .err()
                .unwrap();
            assert!(
                err.msg().starts_with(expected),
                "{repositories}: {}",
                err.msg()
            );
            assert!(!err.msg().contains("secret-key"), "{}", err.msg());
        }
    }

    #[test]
    fn test_extensions_from_a_user_repository() {
        // A repository registered earlier can be used without declaring it again.
        let config = config_from_yaml("extensions: [httpfs, {name: a5, repo: query_farm}]");
        let repositories = DuckDbExtensionRepositories::from_config(&config).unwrap();
        assert!(repositories.declarations().is_empty());
        assert!(repositories.uses_user_repositories());
        assert!(repositories.installs_from_user_repositories());
        // Registration is the engine's job: session setup never creates repositories.
        assert_eq!(
            generate_duckdb_init_sql(&config).unwrap(),
            [
                "INSTALL httpfs",
                "LOAD httpfs",
                "INSTALL a5 FROM query_farm",
                "LOAD a5 FROM query_farm",
            ]
        );

        // Built-in repositories never need user-repository support.
        let config = config_from_yaml("extensions: [httpfs, {name: jev, repo: community}]");
        let repositories = DuckDbExtensionRepositories::from_config(&config).unwrap();
        assert!(!repositories.uses_user_repositories());
        assert!(!repositories.installs_from_user_repositories());
    }

    #[test]
    fn test_saas_mode_loads_user_repositories_without_installing() {
        let config = config_from_yaml(
            r#"
path: "md:my_db"
settings:
  motherduck_saas_mode: true
extensions:
  - name: a5
    repo: query_farm
"#,
        );
        let repositories = DuckDbExtensionRepositories::from_config(&config).unwrap();
        assert!(repositories.uses_user_repositories());
        assert!(!repositories.installs_from_user_repositories());
    }

    #[test]
    fn test_repository_access_parses_case_insensitively() {
        for (value, expected) in [
            ("undecided", Some(DuckDbRepositoryAccess::Undecided)),
            ("Hosts", Some(DuckDbRepositoryAccess::Hosts)),
            ("HOSTS_ONLY", Some(DuckDbRepositoryAccess::HostsOnly)),
            ("allowed", Some(DuckDbRepositoryAccess::Allowed)),
            ("Forbidden", Some(DuckDbRepositoryAccess::Forbidden)),
            ("hosts-only", None),
            ("", None),
        ] {
            assert_eq!(DuckDbRepositoryAccess::parse(value), expected, "{value}");
        }
    }

    #[test]
    fn test_forbidding_setting_conflicts_with_declared_repositories() {
        const REPOSITORY: &str =
            "extension_repositories: [{name: repo_a, prefix: 'https://a.invalid'}]";
        for (name, value) in [
            ("allow_extension_repositories", "forbidden"),
            ("allow_extension_repositories", "FORBIDDEN"),
            ("ALLOW_EXTENSION_REPOSITORIES", "forbidden"),
            ("Allow_Extension_Repositories", "Forbidden"),
            ("allow_extension_repositories", "hosts_only"),
            ("ALLOW_EXTENSION_REPOSITORIES", "Hosts_Only"),
        ] {
            let config = config_from_yaml(&format!("{REPOSITORY}\nsettings: {{{name}: {value}}}"));
            let err = DuckDbExtensionRepositories::from_config(&config)
                .err()
                .unwrap();
            let expected = format!(
                "settings.allow_extension_repositories: '{}' conflicts",
                value.to_ascii_lowercase()
            );
            assert!(err.msg().starts_with(&expected), "{}", err.msg());
        }
        // Allowing them, or forbidding them without declarations, is not a conflict.
        for value in ["allowed", "hosts", "undecided"] {
            let config = config_from_yaml(&format!(
                "{REPOSITORY}\nsettings: {{allow_extension_repositories: {value}}}"
            ));
            assert!(
                DuckDbExtensionRepositories::from_config(&config).is_ok(),
                "{value}"
            );
        }
        let config = config_from_yaml("settings: {allow_extension_repositories: forbidden}");
        assert_eq!(
            generate_duckdb_init_sql(&config).unwrap(),
            vec!["SET allow_extension_repositories = 'forbidden'"]
        );
    }
}
