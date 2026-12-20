//! Checks on the `schema_origin` that a model or a snapshot resolves to.
//!
//! `schema_origin` says where the columns of the relation of a node come
//! from, for every node that reads the relation. With `local` they come from
//! the YAML of the node, so the YAML must have them: every column, each with
//! a `data_type`. The check for a source is in `resolve_sources.rs`.
//!
//! The type of the config says which origins a node can set, so a value that
//! the node cannot have does not reach these checks.

use dbt_common::{CodeLocationWithFile, ErrorCode, FsResult, fs_err};
use dbt_schemas::schemas::common::{SqlSchemaOrigin, SqlStaticAnalysisConfig};
use dbt_schemas::schemas::dbt_column::DbtColumnRef;

/// Checks that a model or a snapshot declares its columns when its config
/// sets or inherits `schema_origin: local`.
///
/// `kind` is the type of the node in a message: `model` or `snapshot`. The
/// caller does not check an ephemeral model. Its SQL is pasted into the models
/// that read it, so it has no relation and no columns that another node reads.
///
/// # Errors
///
/// The node has no column in YAML, or a column with no `data_type`. The error
/// has the location of the setting, which can be a folder of the project file
/// and not the node.
pub(crate) fn check_schema_origin(
    kind: &str,
    name: &str,
    config: Option<&SqlStaticAnalysisConfig>,
    columns: &[DbtColumnRef],
) -> FsResult<()> {
    let Some(setting) = config.and_then(|config| config.schema_origin.as_ref()) else {
        return Ok(());
    };
    if **setting != SqlSchemaOrigin::Local {
        return Ok(());
    }
    let location = || CodeLocationWithFile::from(setting.span().clone());
    if columns.is_empty() {
        return Err(Box::new(
            fs_err!(
                ErrorCode::LocalSchemaNotDeclared,
                "{kind} '{name}' has schema_origin: local but declares no columns. \
                 Fix one of: declare every column of '{name}' with a data_type in a \
                 properties file, or set schema_origin: analysis on '{name}'."
            )
            .with_location(location()),
        ));
    }
    if let Some(column) = columns.iter().find(|column| column.data_type.is_none()) {
        return Err(Box::new(
            fs_err!(
                ErrorCode::LocalSchemaNotDeclared,
                "Column '{}' of {kind} '{name}' has no data_type, and '{name}' has \
                 schema_origin: local. Fix one of: give every column of '{name}' a \
                 data_type, or set schema_origin: analysis on '{name}'.",
                column.name
            )
            .with_location(location()),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbt_schemas::schemas::dbt_column::DbtColumn;
    use std::sync::Arc;

    fn column(name: &str, data_type: Option<&str>) -> DbtColumnRef {
        Arc::new(DbtColumn {
            name: name.to_string(),
            data_type: data_type.map(str::to_string),
            ..Default::default()
        })
    }

    fn check(kind: &str, origin: SqlSchemaOrigin, columns: &[DbtColumnRef]) -> FsResult<()> {
        let config = SqlStaticAnalysisConfig {
            schema_origin: Some(dbt_yaml::Spanned::new(origin)),
        };
        check_schema_origin(kind, "orders", Some(&config), columns)
    }

    #[test]
    fn a_node_that_sets_no_origin_is_not_checked() {
        check_schema_origin("model", "orders", None, &[]).unwrap();
        let empty = SqlStaticAnalysisConfig::default();
        check_schema_origin("model", "orders", Some(&empty), &[]).unwrap();
    }

    #[test]
    fn a_local_model_or_snapshot_declares_every_column_with_a_type() {
        let typed = [
            column("id", Some("bigint")),
            column("name", Some("varchar")),
        ];
        let untyped = [column("id", Some("bigint")), column("name", None)];
        for kind in ["model", "snapshot"] {
            check(kind, SqlSchemaOrigin::Local, &typed).unwrap();

            let none = check(kind, SqlSchemaOrigin::Local, &[]).unwrap_err();
            assert_eq!(none.code, ErrorCode::LocalSchemaNotDeclared);
            let message = none.to_string();
            assert!(message.contains("declares no columns"), "{message}");
            assert!(message.contains(&format!("{kind} 'orders'")), "{message}");
            // The message names the origin that takes the node out of the rule.
            assert!(message.contains("schema_origin: analysis"), "{message}");

            let one = check(kind, SqlSchemaOrigin::Local, &untyped).unwrap_err();
            assert_eq!(one.code, ErrorCode::LocalSchemaNotDeclared);
            assert!(one.to_string().contains("Column 'name'"), "{one}");
        }
    }

    #[test]
    fn analysis_needs_no_columns() {
        check("model", SqlSchemaOrigin::Analysis, &[]).unwrap();
        check("snapshot", SqlSchemaOrigin::Analysis, &[]).unwrap();
    }
}
