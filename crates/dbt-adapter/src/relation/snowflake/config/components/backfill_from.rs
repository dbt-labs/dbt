use dbt_common::{AdapterError, AdapterResult};
use dbt_schemas::schemas::InternalDbtNodeAttributes;
use minijinja::Value;

use super::{non_blank, resolved_identifier, snowflake_attr, split_outside_quotes};
use crate::metadata::snowflake::snowflake_relation_identifier;
use crate::relation::snowflake::config::{
    SnowflakeDescribeResults, get_string_by_name_from_record_batch,
};
use crate::{
    relation::config_v2::{
        ComponentConfig, ComponentConfigLoader, SimpleComponentConfigImpl, impl_loader,
    },
    value::none_value,
};

pub(crate) const TYPE_NAME: &str = "backfill_from";

/// Component for the Snowflake dynamic table `BACKFILL FROM` clause.
///
/// Local values are always fully qualified (see [`qualify_table_name`]). A remote value of
/// `Some("")` means SHOW has the column but the dynamic table has no backfill; `None` means SHOW
/// has no such column (older behavior change bundles), so nothing is known.
pub(crate) type BackfillFrom = SimpleComponentConfigImpl<Option<String>>;

fn to_jinja(v: &Option<String>) -> Value {
    v.as_ref().map(Value::from).unwrap_or_else(none_value)
}

/// True when two table names, both fully qualified, name the same table: unquoted parts fold to
/// upper case, quoted ones are kept as written.
fn table_names_match(a: &str, b: &str) -> bool {
    let a = split_outside_quotes(a, '.');
    let b = split_outside_quotes(b, '.');
    a.len() == b.len()
        && a.iter()
            .zip(&b)
            .all(|(a, b)| resolved_identifier(a) == resolved_identifier(b))
}

// A backfill is a create-time clause, so only an added or changed source is a change. Removing
// the config is ignored: a finished backfill leaves nothing to undo, and rebuilding the dynamic
// table would drop the data it was backfilled with.
fn diff_backfill_from(
    desired: &Option<String>,
    current: &Option<String>,
) -> Option<Option<String>> {
    match (desired, current) {
        (Some(d), Some(c)) if c.is_empty() || !table_names_match(d, c) => Some(desired.clone()),
        _ => None,
    }
}

fn new_component(backfill_from: Option<String>) -> BackfillFrom {
    BackfillFrom {
        type_name: TYPE_NAME,
        diff_fn: diff_backfill_from,
        to_jinja_fn: to_jinja,
        value: backfill_from,
    }
}

fn is_valid_identifier(part: &str) -> bool {
    if let Some(body) = part.strip_prefix('"').and_then(|p| p.strip_suffix('"')) {
        // A quoted identifier is non-empty, and an inner `"` is only ever doubled.
        return !body.is_empty() && !body.replace("\"\"", "").contains('"');
    }
    let mut chars = part.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c == '$' || c.is_ascii_alphanumeric())
}

/// Qualifies a `backfill_from` table name against the model's own database and schema.
///
/// Snowflake resolves a partial name against the session's current database and schema, which
/// in dbt are the profile's, not the model's: a model in a custom schema would otherwise read
/// a table of the same name from another schema. Qualifying it here also gives the diff the same
/// form SHOW reports once the dynamic table exists.
fn qualify_table_name(name: &str, database: &str, schema: &str) -> AdapterResult<String> {
    let parts = split_outside_quotes(name, '.');
    if !parts.iter().all(|part| is_valid_identifier(part)) {
        return Err(AdapterError::new(
            dbt_common::AdapterErrorKind::Configuration,
            format!(
                "Invalid dynamic table config: `backfill_from` must be a table name: `table`, \
                 `schema.table` or `database.schema.table`. Got: {name:?}."
            ),
        ));
    }
    match parts.as_slice() {
        [table] => Ok(format!("{database}.{schema}.{table}")),
        [table_schema, table] => Ok(format!("{database}.{table_schema}.{table}")),
        [table_database, table_schema, table] => {
            Ok(format!("{table_database}.{table_schema}.{table}"))
        }
        _ => Err(AdapterError::new(
            dbt_common::AdapterErrorKind::Configuration,
            format!(
                "Invalid dynamic table config: `backfill_from` has too many parts. Expected \
                 `database.schema.table`. Got: {name:?}."
            ),
        )),
    }
}

fn from_remote_state(results: &SnowflakeDescribeResults) -> AdapterResult<BackfillFrom> {
    let batch = &results.record_batch;
    // SHOW reports the name as it was written in the DDL, case-folded but not qualified, so a
    // partial name is qualified with the dynamic table's own database and schema.
    let backfill_from = get_string_by_name_from_record_batch(batch, "backfill_from")
        .ok()
        .map(|name| {
            let name = name.trim();
            if name.is_empty() {
                return String::new();
            }
            let database = get_string_by_name_from_record_batch(batch, "database_name");
            let schema = get_string_by_name_from_record_batch(batch, "schema_name");
            match (split_outside_quotes(name, '.').len(), database, schema) {
                (1, Ok(database), Ok(schema)) => format!("{database}.{schema}.{name}"),
                (2, Ok(database), _) => format!("{database}.{name}"),
                _ => name.to_string(),
            }
        });
    Ok(new_component(backfill_from))
}

fn from_local_config(
    relation_config: &dyn InternalDbtNodeAttributes,
) -> AdapterResult<BackfillFrom> {
    let snowflake_config = snowflake_attr(relation_config)?;
    let Some(backfill_from) = snowflake_config
        .backfill_from
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(new_component(None));
    };
    // Snowflake only backfills a regular dynamic table that has a constraint on its frozen rows,
    // and the only one dbt can emit is FROZEN (IMMUTABLE) WHERE. A custom incremental dynamic
    // table needs none: its REFRESH USING only ever adds to the backfilled rows.
    let custom_incremental = snowflake_config
        .refresh_mode
        .as_deref()
        .is_some_and(|mode| mode.eq_ignore_ascii_case("CUSTOM_INCREMENTAL"));
    let has_frozen_region = [
        &snowflake_config.immutable_where,
        &snowflake_config.frozen_where,
    ]
    .into_iter()
    .any(|value| non_blank(value.clone()).is_some());
    if !custom_incremental && !has_frozen_region {
        return Err(AdapterError::new(
            dbt_common::AdapterErrorKind::Configuration,
            "Invalid dynamic table config: `backfill_from` requires `frozen_where` (or its older \
             name `immutable_where`), unless refresh_mode is 'CUSTOM_INCREMENTAL'.",
        ));
    }
    // Snowflake rejects a backfilled CREATE that also sets a tag or a row access policy ("tags are
    // copied from backfill table"), and dbt sets both in the CREATE.
    for (name, value) in [
        ("table_tag", &snowflake_config.table_tag),
        ("row_access_policy", &snowflake_config.row_access_policy),
    ] {
        if non_blank(value.clone()).is_some() {
            return Err(AdapterError::new(
                dbt_common::AdapterErrorKind::Configuration,
                format!(
                    "Invalid dynamic table config: `backfill_from` cannot be combined with \
                     `{name}`. Snowflake does not allow it in the CREATE of a backfilled \
                     dynamic table, which copies its tags and policies from the backfill table."
                ),
            ));
        }
    }
    let quoting = relation_config.quoting();
    let database =
        snowflake_relation_identifier(relation_config.database(), quoting.database).to_string();
    let schema =
        snowflake_relation_identifier(relation_config.schema(), quoting.schema).to_string();
    Ok(new_component(Some(qualify_table_name(
        backfill_from,
        &database,
        &schema,
    )?)))
}

impl_loader!(BackfillFrom, SnowflakeDescribeResults);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relation::snowflake::config::test_helpers;

    fn local(backfill_from: &'static str) -> AdapterResult<BackfillFrom> {
        from_local_config(&test_helpers::make_local_config(
            test_helpers::TestDynamicTableConfig {
                backfill_from: Some(backfill_from),
                immutable_where: Some("id < 0"),
                ..Default::default()
            },
        ))
    }

    fn remote(backfill_from: Option<&str>) -> Option<String> {
        from_remote_state(&test_helpers::make_remote_state(
            test_helpers::TestRemoteState {
                backfill_from: backfill_from.map(str::to_string),
                ..Default::default()
            },
        ))
        .unwrap()
        .value
    }

    #[test]
    fn a_bare_or_two_part_name_is_qualified_with_the_model_database_and_schema() {
        assert_eq!(
            local("src").unwrap().value.as_deref(),
            Some("test_db.test_schema.src")
        );
        assert_eq!(
            local("other.src").unwrap().value.as_deref(),
            Some("test_db.other.src")
        );
    }

    #[test]
    fn a_three_part_name_is_kept_as_written() {
        assert_eq!(
            local("db.sch.src").unwrap().value.as_deref(),
            Some("db.sch.src")
        );
        assert_eq!(
            local("\"my.db\".sch.src").unwrap().value.as_deref(),
            Some("\"my.db\".sch.src")
        );
    }

    #[test]
    fn malformed_names_are_rejected() {
        for name in [
            "a.b.c.d",
            "a..t",
            "t at (offset => -5)",
            "db.sch.t()",
            "\"\"",
            "\"a\"b\"",
            "sch.\"\"",
        ] {
            assert!(local(name).is_err(), "{name} should be rejected");
        }
    }

    #[test]
    fn backfill_from_requires_a_frozen_region() {
        let config = test_helpers::make_local_config(test_helpers::TestDynamicTableConfig {
            backfill_from: Some("src"),
            ..Default::default()
        });
        let err = from_local_config(&config).unwrap_err().to_string();
        assert!(err.contains("requires `frozen_where`"), "got: {err}");
        assert!(err.contains("`immutable_where`"), "got: {err}");
    }

    #[test]
    fn frozen_where_satisfies_backfill_from() {
        let config = test_helpers::make_local_config(test_helpers::TestDynamicTableConfig {
            backfill_from: Some("src"),
            frozen_where: Some("id < 0"),
            ..Default::default()
        });
        assert!(from_local_config(&config).is_ok());
    }

    #[test]
    fn a_custom_incremental_dynamic_table_backfills_without_a_frozen_region() {
        for refresh_mode in ["CUSTOM_INCREMENTAL", "custom_incremental"] {
            let config = test_helpers::make_local_config(test_helpers::TestDynamicTableConfig {
                backfill_from: Some("src"),
                refresh_mode: Some(refresh_mode),
                ..Default::default()
            });
            assert_eq!(
                from_local_config(&config).unwrap().value.as_deref(),
                Some("test_db.test_schema.src")
            );
        }
    }

    #[test]
    fn a_quoted_part_may_hold_dots_and_doubled_quotes() {
        assert_eq!(
            local("\"my.sch\".src").unwrap().value.as_deref(),
            Some("test_db.\"my.sch\".src")
        );
        assert!(local("\"a\"\"b\"").is_ok());
        // SHOW reports such a name as `DEVELOPMENT."my.sch".SRC`.
        assert_eq!(
            diff_backfill_from(
                &Some("development.\"my.sch\".src".into()),
                &Some("DEVELOPMENT.\"my.sch\".SRC".into())
            ),
            None
        );
    }

    #[test]
    fn backfill_from_cannot_be_combined_with_a_tag_or_row_access_policy() {
        for config in [
            test_helpers::TestDynamicTableConfig {
                table_tag: Some("db.sch.tag = 'x'"),
                ..Default::default()
            },
            test_helpers::TestDynamicTableConfig {
                row_access_policy: Some("db.sch.rap on (id)"),
                ..Default::default()
            },
        ] {
            let config = test_helpers::make_local_config(test_helpers::TestDynamicTableConfig {
                backfill_from: Some("src"),
                immutable_where: Some("id < 0"),
                ..config
            });
            assert!(from_local_config(&config).is_err());
        }
    }

    #[test]
    fn unset_config_is_none() {
        let config = test_helpers::make_local_config(Default::default());
        assert_eq!(from_local_config(&config).unwrap().value, None);
    }

    #[test]
    fn from_remote_state_qualifies_partial_names_with_the_dynamic_table_location() {
        assert_eq!(
            remote(Some("SRC")).as_deref(),
            Some("test_db.test_schema.SRC")
        );
        assert_eq!(remote(Some("SCH.SRC")).as_deref(), Some("test_db.SCH.SRC"));
        assert_eq!(remote(Some("DB.SCH.SRC")).as_deref(), Some("DB.SCH.SRC"));
    }

    #[test]
    fn from_remote_state_tells_blank_from_missing() {
        assert_eq!(remote(None).as_deref(), Some(""));
        let without_column = SnowflakeDescribeResults {
            record_batch: std::sync::Arc::new(
                arrow_array::record_batch!(("name", Utf8, ["test_table"])).unwrap(),
            ),
        };
        assert_eq!(from_remote_state(&without_column).unwrap().value, None);
    }

    #[test]
    fn the_same_table_spelled_differently_is_not_a_change() {
        let desired = Some("test_db.test_schema.src".to_string());
        for current in [
            "TEST_DB.TEST_SCHEMA.SRC",
            "\"TEST_DB\".\"TEST_SCHEMA\".\"SRC\"",
        ] {
            assert_eq!(diff_backfill_from(&desired, &Some(current.into())), None);
        }
    }

    #[test]
    fn an_added_or_changed_source_is_a_change() {
        let desired = Some("db.sch.src".to_string());
        assert_eq!(
            diff_backfill_from(&desired, &Some(String::new())),
            Some(desired.clone())
        );
        assert_eq!(
            diff_backfill_from(&desired, &Some("DB.SCH.OTHER".into())),
            Some(desired.clone())
        );
    }

    #[test]
    fn quoted_parts_keep_their_case() {
        // `"Src"` and `src` are two different tables.
        assert_eq!(
            diff_backfill_from(
                &Some("test_db.test_schema.src".into()),
                &Some("TEST_DB.TEST_SCHEMA.\"Src\"".into())
            ),
            Some(Some("test_db.test_schema.src".into()))
        );
        assert_eq!(
            diff_backfill_from(
                &Some("test_db.test_schema.\"Src\"".into()),
                &Some("TEST_DB.TEST_SCHEMA.\"Src\"".into())
            ),
            None
        );
    }

    #[test]
    fn removing_the_config_or_missing_readback_is_not_a_change() {
        assert_eq!(diff_backfill_from(&None, &Some("DB.SCH.SRC".into())), None);
        assert_eq!(diff_backfill_from(&Some("db.sch.src".into()), &None), None);
    }
}
