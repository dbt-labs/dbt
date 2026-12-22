use dbt_common::AdapterResult;
use dbt_schemas::schemas::InternalDbtNodeAttributes;
use minijinja::Value;

use super::{non_blank, resolved_identifier, snowflake_attr};
use crate::relation::snowflake::config::{
    SnowflakeDescribeResults, get_string_by_name_from_record_batch,
};
use crate::{
    relation::config_v2::{
        ComponentConfig, ComponentConfigLoader, SimpleComponentConfigImpl, impl_loader,
    },
    value::none_value,
};

pub(crate) const TYPE_NAME: &str = "execute_as_user";

/// Component for the Snowflake dynamic table `EXECUTE AS USER` property.
///
/// A remote value of `Some("")` means SHOW has the column but the dynamic table has no (valid)
/// user; `None` means SHOW has no such column, so nothing is known.
pub(crate) type ExecuteAsUser = SimpleComponentConfigImpl<Option<String>>;

fn to_jinja(v: &Option<String>) -> Value {
    v.as_ref().map(Value::from).unwrap_or_else(none_value)
}

// Only a configured user is ever applied. An unset config leaves the dynamic table's user alone,
// so a user set outside dbt is not unset by an ALTER. (CREATE OR ALTER is different: it declares
// the whole table, so an unset config there does unset the user; see create_or_alter.sql.) User
// names are identifiers: SHOW reports `admin` and `"ADMIN"` both as `ADMIN`, and `"Svc"` as `Svc`.
fn diff_execute_as_user(
    desired: &Option<String>,
    current: &Option<String>,
) -> Option<Option<String>> {
    match (desired, current) {
        (Some(d), Some(c)) if resolved_identifier(d) != *c => Some(desired.clone()),
        _ => None,
    }
}

fn new_component(execute_as_user: Option<String>) -> ExecuteAsUser {
    ExecuteAsUser {
        type_name: TYPE_NAME,
        diff_fn: diff_execute_as_user,
        to_jinja_fn: to_jinja,
        value: execute_as_user,
    }
}

fn from_remote_state(results: &SnowflakeDescribeResults) -> AdapterResult<ExecuteAsUser> {
    // SHOW reports NULL when the dynamic table runs as the system user, and `INVALID` once the
    // user is dropped. Neither names a user a config could ask for.
    let execute_as_user =
        get_string_by_name_from_record_batch(&results.record_batch, "execute_as_user")
            .ok()
            .map(|s| s.trim().to_string())
            .map(|s| {
                if s.eq_ignore_ascii_case("INVALID") {
                    String::new()
                } else {
                    s
                }
            });
    Ok(new_component(execute_as_user))
}

fn from_local_config(
    relation_config: &dyn InternalDbtNodeAttributes,
) -> AdapterResult<ExecuteAsUser> {
    let snowflake_config = snowflake_attr(relation_config)?;
    Ok(new_component(non_blank(
        snowflake_config.execute_as_user.clone(),
    )))
}

impl_loader!(ExecuteAsUser, SnowflakeDescribeResults);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relation::snowflake::config::test_helpers;

    fn remote(execute_as_user: Option<&str>) -> ExecuteAsUser {
        from_remote_state(&test_helpers::make_remote_state(
            test_helpers::TestRemoteState {
                execute_as_user: execute_as_user.map(str::to_string),
                ..Default::default()
            },
        ))
        .unwrap()
    }

    #[test]
    fn from_remote_state_reads_the_user() {
        assert_eq!(remote(Some("ADMIN")).value.as_deref(), Some("ADMIN"));
    }

    #[test]
    fn from_remote_state_null_and_invalid_are_blank() {
        assert_eq!(remote(None).value.as_deref(), Some(""));
        assert_eq!(remote(Some("INVALID")).value.as_deref(), Some(""));
    }

    #[test]
    fn from_remote_state_without_the_column_is_unknown() {
        let without_column = SnowflakeDescribeResults {
            record_batch: std::sync::Arc::new(
                arrow_array::record_batch!(("name", Utf8, ["test_table"])).unwrap(),
            ),
        };
        assert_eq!(from_remote_state(&without_column).unwrap().value, None);
    }

    #[test]
    fn from_local_config_reads_the_user() {
        let local = test_helpers::make_local_config(test_helpers::TestDynamicTableConfig {
            execute_as_user: Some("svc_dbt"),
            ..Default::default()
        });
        assert_eq!(
            from_local_config(&local).unwrap().value.as_deref(),
            Some("svc_dbt")
        );
    }

    #[test]
    fn same_user_in_a_different_case_is_not_a_change() {
        assert_eq!(
            diff_execute_as_user(&Some("svc_dbt".into()), &Some("SVC_DBT".into())),
            None
        );
        assert_eq!(
            diff_execute_as_user(&Some("\"SVC_DBT\"".into()), &Some("SVC_DBT".into())),
            None
        );
    }

    #[test]
    fn a_quoted_mixed_case_user_is_a_different_user() {
        assert_eq!(
            diff_execute_as_user(&Some("\"Svc\"".into()), &Some("Svc".into())),
            None
        );
        assert_eq!(
            diff_execute_as_user(&Some("svc".into()), &Some("Svc".into())),
            Some(Some("svc".into()))
        );
        assert_eq!(
            diff_execute_as_user(&Some("\"Svc\"".into()), &Some("SVC".into())),
            Some(Some("\"Svc\"".into()))
        );
    }

    #[test]
    fn adding_or_changing_the_user_are_changes() {
        assert_eq!(
            diff_execute_as_user(&Some("A".into()), &Some(String::new())),
            Some(Some("A".into()))
        );
        assert_eq!(
            diff_execute_as_user(&Some("A".into()), &Some("B".into())),
            Some(Some("A".into()))
        );
    }

    #[test]
    fn unset_config_or_unknown_state_is_not_a_change() {
        assert_eq!(diff_execute_as_user(&None, &Some("B".into())), None);
        assert_eq!(diff_execute_as_user(&None, &Some(String::new())), None);
        assert_eq!(diff_execute_as_user(&Some("A".into()), &None), None);
    }
}
