//! MotherDuck catalog `ATTACH` statements.
//!
//! An `ATTACH` on MotherDuck lasts for one session, so every new connection
//! runs these statements.

use std::collections::HashMap;

use dbt_adapter_core::AdapterType;
use dbt_adapter_sql::ident::sanitize_identifier;
use dbt_adapter_sql::literal::quote_string_literal;
use dbt_adbc::Connection;
use dbt_common::AdapterResult;
use dbt_schemas::schemas::dbt_catalogs::CatalogSpecView;

use crate::error::{AdapterError, AdapterErrorKind, adbc_error_to_adapter_error};
use crate::load_catalogs;

pub type AttachStmt = (String, String);

fn config_error(message: String) -> AdapterError {
    AdapterError::new(AdapterErrorKind::Configuration, message)
}

/// `(database, alias)` from a catalog's `motherduck` block: the MotherDuck
/// database to attach, and the sanitized alias that models are built under.
pub type AttachNames<'a> = (&'a str, String);

pub fn attach_names<'a>(catalog: &CatalogSpecView<'a>) -> AdapterResult<AttachNames<'a>> {
    let block = catalog.config_block("motherduck").ok_or_else(|| {
        config_error(format!(
            "Catalog '{}' requires a 'motherduck' config block",
            catalog.name
        ))
    })?;
    let field = |key: &str| {
        block
            .get(dbt_yaml::Value::from(key))
            .and_then(|value| value.as_str())
    };
    let database = field("attach_database").unwrap_or(catalog.name);
    let alias = field("catalog_database")
        .map(|alias| sanitize_identifier(alias, AdapterType::MotherDuck))
        .filter(|alias| !alias.is_empty())
        .ok_or_else(|| {
            config_error(format!(
                "Catalog '{}' motherduck requires a non-empty catalog_database",
                catalog.name
            ))
        })?;
    Ok((database, alias))
}

pub fn catalog_attach_stmts() -> AdapterResult<Vec<AttachStmt>> {
    let Some(catalogs) = load_catalogs::fetch_catalogs() else {
        return Ok(Vec::new());
    };
    let view = catalogs.view().map_err(|e| config_error(e.to_string()))?;

    let mut stmts = Vec::new();
    let mut seen_aliases: HashMap<String, &str> = HashMap::new();
    // DuckLake catalogs can be configured for other platforms only.
    for catalog in view
        .catalogs
        .iter()
        .filter(|catalog| catalog.config_block("motherduck").is_some())
    {
        let (database, alias) = attach_names(catalog)?;

        if let Some(prior) = seen_aliases.insert(alias.to_ascii_lowercase(), catalog.name) {
            return Err(config_error(format!(
                "Catalog '{}' motherduck attach alias '{alias}' collides case-insensitively with catalog '{prior}'",
                catalog.name
            )));
        }
        let source = quote_string_literal(&format!("md:{database}"), AdapterType::MotherDuck);
        // FIXME: consider quoting the alias. A sanitized alias that is a
        // reserved word (such as `select`) makes this ATTACH fail.
        stmts.push((
            catalog.name.to_string(),
            format!("ATTACH IF NOT EXISTS {source} AS {alias}"),
        ));
    }

    Ok(stmts)
}

/// Run every MotherDuck catalog `ATTACH` on a new connection.
pub fn apply_catalog_attachments(conn: &mut dyn Connection) -> AdapterResult<()> {
    for (catalog, sql) in catalog_attach_stmts()? {
        let fail = |mut e: adbc_core::error::Error| {
            e.message = format!(
                "MotherDuck ATTACH for catalog '{catalog}' failed: {}",
                e.message
            );
            adbc_error_to_adapter_error(e)
        };
        let mut statement = conn.new_statement().map_err(adbc_error_to_adapter_error)?;
        statement.set_sql_query(&sql).map_err(fail)?;
        statement.execute_update().map_err(fail)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Mutex;

    use super::*;

    /// The tests share the loaded `catalogs.yml`, a process global.
    static CATALOGS_LOCK: Mutex<()> = Mutex::new(());

    fn attach(yaml: &str) -> AdapterResult<Vec<AttachStmt>> {
        let _lock = CATALOGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let value: dbt_yaml::Value = dbt_yaml::from_str(yaml).unwrap();
        load_catalogs::load_catalogs(value, Path::new("catalogs.yml"), None).unwrap();
        catalog_attach_stmts()
    }

    #[test]
    fn motherduck_attach_applies_defaults_and_aliases() {
        let stmts = attach(
            r#"
catalogs:
  - name: analytics
    type: motherduck
    table_format: default
    config:
      motherduck:
        catalog_database: analytics
  - name: reporting
    type: motherduck
    table_format: default
    config:
      motherduck:
        attach_database: source_db
        catalog_database: routed_db
"#,
        )
        .unwrap();
        assert_eq!(
            stmts,
            vec![
                (
                    "analytics".to_string(),
                    "ATTACH IF NOT EXISTS 'md:analytics' AS analytics".to_string()
                ),
                (
                    "reporting".to_string(),
                    "ATTACH IF NOT EXISTS 'md:source_db' AS routed_db".to_string()
                ),
            ]
        );
    }

    #[test]
    fn motherduck_attach_includes_ducklake_with_a_motherduck_block() {
        let stmts = attach(
            r#"
catalogs:
  - name: hot_dog_lake
    type: ducklake
    table_format: default
    config:
      duckdb:
        metadata_path: local.ducklake
      motherduck:
        attach_database: hot_dog_lake_db
        catalog_database: routed_lake
"#,
        )
        .unwrap();
        assert_eq!(
            stmts,
            vec![(
                "hot_dog_lake".to_string(),
                "ATTACH IF NOT EXISTS 'md:hot_dog_lake_db' AS routed_lake".to_string()
            )]
        );
    }

    #[test]
    fn motherduck_attach_escapes_database_and_sanitizes_alias() {
        let stmts = attach(
            r#"
catalogs:
  - name: reporting
    type: motherduck
    table_format: default
    config:
      motherduck:
        attach_database: "team's data"
        catalog_database: 'route-db"; drop'
"#,
        )
        .unwrap();
        assert_eq!(
            stmts,
            vec![(
                "reporting".to_string(),
                "ATTACH IF NOT EXISTS 'md:team''s data' AS routedbdrop".to_string()
            )]
        );
    }

    #[test]
    fn motherduck_attach_rejects_alias_that_sanitizes_away() {
        let err = attach(
            r#"
catalogs:
  - name: reporting
    type: motherduck
    table_format: default
    config:
      motherduck:
        catalog_database: '-.-'
"#,
        )
        .unwrap_err();
        assert_eq!(err.kind(), AdapterErrorKind::Configuration);
        assert!(
            err.message()
                .contains("Catalog 'reporting' motherduck requires a non-empty catalog_database"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn motherduck_attach_rejects_case_insensitive_alias_collisions() {
        let err = attach(
            r#"
catalogs:
  - name: first
    type: motherduck
    table_format: default
    config:
      motherduck:
        catalog_database: Reporting
  - name: second
    type: motherduck
    table_format: default
    config:
      motherduck:
        catalog_database: reporting
"#,
        )
        .unwrap_err();
        assert_eq!(err.kind(), AdapterErrorKind::Configuration);
        assert!(
            err.message().contains(
                "Catalog 'second' motherduck attach alias 'reporting' collides case-insensitively with catalog 'first'"
            ),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn motherduck_attach_skips_other_catalog_types() {
        let stmts = attach(
            r#"
catalogs:
  - name: lake
    type: ducklake
    table_format: default
    config:
      duckdb:
        metadata_path: /tmp/lake.ducklake
  - name: local
    type: local_filesystem
    table_format: default
    config:
      duckdb:
        root_path: /tmp/data
"#,
        )
        .unwrap();
        assert!(stmts.is_empty());
    }
}
