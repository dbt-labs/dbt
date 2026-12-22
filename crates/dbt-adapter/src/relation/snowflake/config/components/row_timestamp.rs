use dbt_common::AdapterResult;
use dbt_schemas::schemas::InternalDbtNodeAttributes;
use minijinja::Value;

use super::snowflake_attr;
use crate::relation::snowflake::config::{
    SnowflakeDescribeResults, get_bool_by_name_from_record_batch,
};
use crate::{
    relation::config_v2::{
        ComponentConfig, ComponentConfigLoader, SimpleComponentConfigImpl, impl_loader,
    },
    value::none_value,
};

pub(crate) const TYPE_NAME: &str = "row_timestamp";

/// Component for the Snowflake `ROW_TIMESTAMP` table property.
///
/// The remote value comes from SHOW TABLES, which describe_dynamic_table only runs when the
/// model sets `row_timestamp` (or `transient`); otherwise it is `None`.
pub(crate) type RowTimestamp = SimpleComponentConfigImpl<Option<bool>>;

fn to_jinja(v: &Option<bool>) -> Value {
    v.map(Value::from).unwrap_or_else(none_value)
}

// Only ever moves a table toward ROW_TIMESTAMP = TRUE. Setting it FALSE permanently deletes the
// stored row timestamps, so a config of `false` on a table that has it on is reported (see
// `warn_if_row_timestamp_disable_skipped`), not applied. An unset config, or a readback without
// the column, is never a change.
fn diff_row_timestamp(desired: &Option<bool>, current: &Option<bool>) -> Option<Option<bool>> {
    match (desired, current) {
        (Some(true), Some(false)) => Some(Some(true)),
        _ => None,
    }
}

fn new_component(row_timestamp: Option<bool>) -> RowTimestamp {
    RowTimestamp {
        type_name: TYPE_NAME,
        diff_fn: diff_row_timestamp,
        to_jinja_fn: to_jinja,
        value: row_timestamp,
    }
}

fn from_remote_state(results: &SnowflakeDescribeResults) -> AdapterResult<RowTimestamp> {
    Ok(new_component(get_bool_by_name_from_record_batch(
        &results.record_batch,
        "row_timestamp",
    )))
}

fn from_local_config(
    relation_config: &dyn InternalDbtNodeAttributes,
) -> AdapterResult<RowTimestamp> {
    Ok(new_component(
        snowflake_attr(relation_config)?.row_timestamp,
    ))
}

impl_loader!(RowTimestamp, SnowflakeDescribeResults);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relation::snowflake::config::test_helpers;

    #[test]
    fn from_remote_state_reads_the_folded_column() {
        for row_timestamp in [Some(true), Some(false), None] {
            let remote = test_helpers::make_remote_state(test_helpers::TestRemoteState {
                row_timestamp,
                ..Default::default()
            });
            assert_eq!(from_remote_state(&remote).unwrap().value, row_timestamp);
        }
    }

    #[test]
    fn from_local_config_reads_the_config() {
        let local = test_helpers::make_local_config(test_helpers::TestDynamicTableConfig {
            row_timestamp: Some(true),
            ..Default::default()
        });
        assert_eq!(from_local_config(&local).unwrap().value, Some(true));
    }

    #[test]
    fn enabling_on_a_table_without_it_is_a_change() {
        assert_eq!(
            diff_row_timestamp(&Some(true), &Some(false)),
            Some(Some(true))
        );
    }

    #[test]
    fn disabling_is_never_applied() {
        assert_eq!(diff_row_timestamp(&Some(false), &Some(true)), None);
    }

    #[test]
    fn unset_config_or_unknown_state_is_not_a_change() {
        assert_eq!(diff_row_timestamp(&None, &Some(true)), None);
        assert_eq!(diff_row_timestamp(&None, &Some(false)), None);
        assert_eq!(diff_row_timestamp(&Some(true), &None), None);
        assert_eq!(diff_row_timestamp(&Some(true), &Some(true)), None);
        assert_eq!(diff_row_timestamp(&Some(false), &Some(false)), None);
    }
}
