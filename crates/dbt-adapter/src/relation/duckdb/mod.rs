/// Whether a profile-level `attach:` entry points at a Quack server (`path: quack:...`,
/// or `type: quack` as in https://github.com/duckdb/dbt-duckdb/issues/866) under `alias`.
/// Only an explicit alias identifies the database: DuckDB derives no usable name from a
/// `quack:host:port` path. The alias is returned as `ATTACH ... AS` renders it.
pub(crate) fn quack_attach_alias(item: &dbt_yaml::Value) -> Option<String> {
    let dbt_yaml::Value::Mapping(map, _) = item else {
        return None;
    };
    let path = map.get("path").and_then(|v| v.as_str())?;
    let has_quack_prefix = path
        .get(.."quack:".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("quack:"));
    let has_quack_type = map
        .get("type")
        .and_then(|v| v.as_str())
        .is_some_and(|t| t.eq_ignore_ascii_case("quack"));
    if !has_quack_prefix && !has_quack_type {
        return None;
    }
    map.get("alias")
        .and_then(|v| v.as_str())
        .map(dbt_auth::sanitize_identifier)
}

/// Whether `database` is the alias of a Quack attach among the profile's `attach:` entries.
pub(crate) fn is_quack_database(attach: Option<&dbt_yaml::Value>, database: &str) -> bool {
    let Some(dbt_yaml::Value::Sequence(entries, _)) = attach else {
        return false;
    };
    entries
        .iter()
        .filter_map(quack_attach_alias)
        .any(|alias| alias.eq_ignore_ascii_case(database))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quack_attach_alias_matches_quack_attaches_only() {
        let parse =
            |yaml: &str| -> dbt_yaml::Value { dbt_yaml::from_str(yaml).expect("valid YAML") };

        assert_eq!(
            quack_attach_alias(&parse("path: quack:localhost:9494\nalias: lake")),
            Some("lake".to_string())
        );
        assert_eq!(
            quack_attach_alias(&parse("path: QUACK:localhost:9494\nalias: lake")),
            Some("lake".to_string())
        );
        // `type: quack` identifies a Quack attach as well, whatever the path looks like.
        assert_eq!(
            quack_attach_alias(&parse("path: localhost:9494\ntype: Quack\nalias: lake")),
            Some("lake".to_string())
        );
        // `dbt-auth` renders `ATTACH ... AS mylake` for `alias: my-lake`: match that name.
        assert_eq!(
            quack_attach_alias(&parse("path: quack:localhost:9494\nalias: my-lake")),
            Some("mylake".to_string())
        );
        // No alias -> no database name to match.
        assert_eq!(
            quack_attach_alias(&parse("path: quack:localhost:9494")),
            None
        );
        // Other attach kinds and malformed entries are not Quack.
        assert_eq!(
            quack_attach_alias(&parse("path: /data/lake.duckdb\nalias: lake")),
            None
        );
        assert_eq!(
            quack_attach_alias(&parse("path: ducklake:lake.ducklake\nalias: lake")),
            None
        );
        assert_eq!(quack_attach_alias(&parse("alias: lake")), None);
        assert_eq!(quack_attach_alias(&parse("- a\n- b")), None);
    }

    #[test]
    fn test_relation_is_quack_follows_the_attach_aliases() {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use crate::AdapterEngine;
        use crate::adapter::Adapter;
        use crate::adapter::AdapterImpl;
        use crate::adapter::adapter_factory::backend_of;
        use crate::cache::RelationCache;
        use crate::config::AdapterConfig;
        use crate::engine::AdbcEngine;
        use crate::engine::query_comment::QueryCommentConfig;
        use crate::relation::{RelationObject, create_relation};
        use crate::sql_types::DefaultTypeOps;
        use crate::stmt_splitter::DefaultStmtSplitter;
        use dbt_adapter_core::AdapterType::{self, DuckDB, Snowflake};
        use dbt_auth::auth_for_backend;
        use dbt_common::cancellation::CancellationToken;
        use dbt_schemas::schemas::relations::DEFAULT_RESOLVED_QUOTING;
        use dbt_schemas_core::dbt_types::RelationType;
        use dbt_yaml::{Mapping, Value as YmlValue};
        use minijinja::{Environment, Value};

        let build_engine = |adapter_type: AdapterType, config: Mapping| -> Arc<dyn AdapterEngine> {
            Arc::new(AdbcEngine::new(
                adapter_type,
                auth_for_backend(backend_of(adapter_type)).into(),
                AdapterConfig::new(config),
                DEFAULT_RESOLVED_QUOTING,
                QueryCommentConfig::from_query_comment(None, adapter_type, false, None),
                Arc::new(DefaultTypeOps::new(adapter_type)),
                Arc::new(DefaultStmtSplitter),
                Arc::new(RelationCache::default()),
                BTreeMap::new(),
                None,
                Default::default(),
            ))
        };

        let attach = |path: &str, alias: &str| {
            YmlValue::Mapping(
                Mapping::from_iter([("path".into(), path.into()), ("alias".into(), alias.into())]),
                Default::default(),
            )
        };
        let config = Mapping::from_iter([
            ("path".into(), "local.duckdb".into()),
            ("database".into(), "local".into()),
            (
                "attach".into(),
                YmlValue::Sequence(
                    vec![
                        attach("quack:localhost:9494", "lake"),
                        attach("quack:localhost:9495", "my-lake"),
                        attach("/data/other.duckdb", "other"),
                    ],
                    Default::default(),
                ),
            ),
        ]);
        let adapter_value = |adapter_type| {
            let imp = AdapterImpl::new(build_engine(adapter_type, config.clone()), None);
            Value::from_object(Adapter::new(
                Arc::new(imp),
                None,
                CancellationToken::never_cancels(),
            ))
        };
        let is_quack = |adapter: &Value, adapter_type, database: &str| {
            let relation = create_relation(
                adapter_type,
                database.to_string(),
                "main".to_string(),
                Some("orders".to_string()),
                Some(RelationType::Table),
                DEFAULT_RESOLVED_QUOTING,
            )
            .unwrap();
            let mut env = Environment::new();
            env.add_global(
                "this",
                RelationObject::new(Arc::from(relation)).into_value(),
            );
            env.add_global("adapter", adapter.clone());
            env.render_str("{{ this.is_quack(adapter) }}", (), &[])
        };

        let duckdb = adapter_value(DuckDB);
        assert_eq!(is_quack(&duckdb, DuckDB, "lake").unwrap(), "True");
        assert_eq!(is_quack(&duckdb, DuckDB, "LAKE").unwrap(), "True");
        // `dbt-auth` attaches `my-lake` as `mylake`.
        assert_eq!(is_quack(&duckdb, DuckDB, "mylake").unwrap(), "True");
        assert_eq!(is_quack(&duckdb, DuckDB, "other").unwrap(), "False");
        assert_eq!(is_quack(&duckdb, DuckDB, "local").unwrap(), "False");
        assert_eq!(is_quack(&duckdb, DuckDB, "unknown").unwrap(), "False");
        // An argument that is not the dbt adapter is an error.
        let err = is_quack(&Value::from("adapter"), DuckDB, "lake").unwrap_err();
        assert_eq!(err.kind(), minijinja::ErrorKind::InvalidArgument);
        // Only the DuckDB adapter reads DuckDB `attach:` entries.
        let snowflake = adapter_value(Snowflake);
        assert_eq!(is_quack(&snowflake, Snowflake, "lake").unwrap(), "False");
    }
}
