use std::collections::BTreeSet;

use dbt_common::{AdapterError, AdapterResult};
use dbt_schemas::schemas::InternalDbtNodeAttributes;
use dbt_schemas::schemas::serde::StringOrArrayOfStrings;
use minijinja::Value;

use super::{non_blank, resolved_identifier, snowflake_attr, split_outside_quotes};
use crate::relation::snowflake::config::{
    SnowflakeDescribeResults, get_string_by_name_from_record_batch,
};
use crate::{
    relation::config_v2::{
        ComponentConfig, ComponentConfigLoader, SimpleComponentConfigImpl, impl_loader,
    },
    value::none_value,
};

pub(crate) const TYPE_NAME: &str = "use_secondary_roles";

/// Component for the `USE SECONDARY ROLES` part of a Snowflake dynamic table's
/// `EXECUTE AS USER` clause. The value is the clause's argument as it is emitted: `ALL`, `NONE`,
/// or a comma-separated role list.
///
/// `Some("")` means no roles clause: locally, `execute_as_user` is set without
/// `use_secondary_roles`; remotely, SHOW has the column but reports no roles. `None` means
/// nothing to apply: locally, `execute_as_user` is unset; remotely, SHOW has no such column.
pub(crate) type UseSecondaryRoles = SimpleComponentConfigImpl<Option<String>>;

fn to_jinja(v: &Option<String>) -> Value {
    v.as_deref()
        .filter(|s| !s.is_empty())
        .map(Value::from)
        .unwrap_or_else(none_value)
}

/// The roles a configured clause argument names, as Snowflake stores them (see
/// [`resolved_identifier`]), in no particular order.
fn desired_role_set(roles: &str) -> BTreeSet<String> {
    split_outside_quotes(roles, ',')
        .into_iter()
        .filter(|role| !role.is_empty())
        .map(resolved_identifier)
        .collect()
}

/// The roles SHOW reports, already resolved: `[A, Mixed]` reads back as `A, Mixed`.
fn current_role_set(roles: &str) -> BTreeSet<String> {
    roles
        .split(',')
        .map(str::trim)
        .filter(|role| !role.is_empty())
        .map(str::to_string)
        .collect()
}

// Like `execute_as_user`, roles are only ever applied while `execute_as_user` is configured. SHOW
// silently omits a role dropped after the dynamic table was created, so that also reads as a
// change; the ALTER that follows names the missing role and fails, which is how the user finds
// out.
fn diff_use_secondary_roles(
    desired: &Option<String>,
    current: &Option<String>,
) -> Option<Option<String>> {
    match (desired, current) {
        (Some(d), Some(c)) if desired_role_set(d) != current_role_set(c) => Some(desired.clone()),
        _ => None,
    }
}

fn new_component(use_secondary_roles: Option<String>) -> UseSecondaryRoles {
    UseSecondaryRoles {
        type_name: TYPE_NAME,
        diff_fn: diff_use_secondary_roles,
        to_jinja_fn: to_jinja,
        value: use_secondary_roles,
    }
}

fn from_remote_state(results: &SnowflakeDescribeResults) -> AdapterResult<UseSecondaryRoles> {
    // SHOW DYNAMIC TABLES reports `[ALL]`, `[NONE]` or `[ROLE_A, Role_B]`, NULL when the
    // dynamic table was created without the clause, and `[]` once every listed role is dropped.
    let roles = get_string_by_name_from_record_batch(&results.record_batch, "secondary_role_names")
        .ok()
        .map(|s| {
            let s = s.trim();
            s.strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(s)
                .trim()
                .to_string()
        });
    Ok(new_component(roles))
}

fn invalid_config(message: String) -> AdapterError {
    AdapterError::new(dbt_common::AdapterErrorKind::Configuration, message)
}

fn from_local_config(
    relation_config: &dyn InternalDbtNodeAttributes,
) -> AdapterResult<UseSecondaryRoles> {
    let snowflake_config = snowflake_attr(relation_config)?;
    // USE SECONDARY ROLES is part of the EXECUTE AS USER clause, so roles without a user have
    // nothing to apply to. They are ignored rather than rejected: a project-level
    // `+use_secondary_roles` reaches every model, including those without `execute_as_user`.
    if non_blank(snowflake_config.execute_as_user.clone()).is_none() {
        return Ok(new_component(None));
    }
    let Some(use_secondary_roles) = &snowflake_config.use_secondary_roles else {
        return Ok(new_component(Some(String::new())));
    };
    let roles = match use_secondary_roles {
        StringOrArrayOfStrings::String(s)
            if s.trim().eq_ignore_ascii_case("ALL") || s.trim().eq_ignore_ascii_case("NONE") =>
        {
            s.trim().to_uppercase()
        }
        StringOrArrayOfStrings::String(s) => {
            return Err(invalid_config(format!(
                "Invalid dynamic table config: `use_secondary_roles` must be `ALL`, `NONE`, or a \
                 list of role names. Got: {s:?}. To use a single role, write it as a list: [{s}]."
            )));
        }
        StringOrArrayOfStrings::ArrayOfStrings(roles) => {
            if roles.is_empty() || roles.iter().any(|r| r.trim().is_empty()) {
                return Err(invalid_config(format!(
                    "Invalid dynamic table config: `use_secondary_roles` must be a non-empty \
                     list of non-empty role names. Got: {roles:?}."
                )));
            }
            roles
                .iter()
                .map(|r| r.trim())
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    Ok(new_component(Some(roles)))
}

impl_loader!(UseSecondaryRoles, SnowflakeDescribeResults);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relation::snowflake::config::test_helpers;

    fn local(
        execute_as_user: Option<&'static str>,
        use_secondary_roles: Option<StringOrArrayOfStrings>,
    ) -> AdapterResult<UseSecondaryRoles> {
        from_local_config(&test_helpers::make_local_config(
            test_helpers::TestDynamicTableConfig {
                execute_as_user,
                use_secondary_roles,
                ..Default::default()
            },
        ))
    }

    fn remote(secondary_role_names: Option<&str>) -> Option<String> {
        from_remote_state(&test_helpers::make_remote_state(
            test_helpers::TestRemoteState {
                secondary_role_names: secondary_role_names.map(str::to_string),
                ..Default::default()
            },
        ))
        .unwrap()
        .value
    }

    fn list(roles: &[&str]) -> Option<StringOrArrayOfStrings> {
        Some(StringOrArrayOfStrings::ArrayOfStrings(
            roles.iter().map(|r| r.to_string()).collect(),
        ))
    }

    #[test]
    fn from_remote_state_strips_the_brackets() {
        assert_eq!(remote(Some("[ALL]")).as_deref(), Some("ALL"));
        assert_eq!(remote(Some("[NONE]")).as_deref(), Some("NONE"));
        assert_eq!(
            remote(Some("[PROBE_ROLE, Probe_Mixed]")).as_deref(),
            Some("PROBE_ROLE, Probe_Mixed")
        );
        assert_eq!(remote(Some("[]")).as_deref(), Some(""));
        assert_eq!(remote(None).as_deref(), Some(""));
    }

    #[test]
    fn from_local_config_normalizes_all_and_none() {
        let all = Some(StringOrArrayOfStrings::String("all".into()));
        assert_eq!(local(Some("u"), all).unwrap().value.as_deref(), Some("ALL"));
        let none = Some(StringOrArrayOfStrings::String(" None ".into()));
        assert_eq!(
            local(Some("u"), none).unwrap().value.as_deref(),
            Some("NONE")
        );
    }

    #[test]
    fn from_local_config_joins_a_role_list() {
        assert_eq!(
            local(Some("u"), list(&["r1", "\"R 2\""]))
                .unwrap()
                .value
                .as_deref(),
            Some("r1, \"R 2\"")
        );
    }

    #[test]
    fn from_local_config_ignores_roles_without_execute_as_user() {
        assert_eq!(local(None, list(&["r1"])).unwrap().value, None);
        assert_eq!(local(Some(" "), list(&["r1"])).unwrap().value, None);
        assert_eq!(local(None, None).unwrap().value, None);
    }

    #[test]
    fn from_local_config_without_roles_is_no_roles_clause() {
        assert_eq!(local(Some("u"), None).unwrap().value.as_deref(), Some(""));
        assert_eq!(to_jinja(&Some(String::new())), none_value());
    }

    #[test]
    fn from_local_config_rejects_other_strings_and_empty_lists() {
        let single = Some(StringOrArrayOfStrings::String("analyst".into()));
        assert!(local(Some("u"), single).is_err());
        assert!(local(Some("u"), list(&[])).is_err());
        assert!(local(Some("u"), list(&["r1", " "])).is_err());
    }

    #[test]
    fn same_roles_in_another_order_or_case_are_not_a_change() {
        assert_eq!(
            diff_use_secondary_roles(
                &Some("sysadmin, \"Probe_Mixed\"".into()),
                &Some("Probe_Mixed, SYSADMIN".into())
            ),
            None
        );
        assert_eq!(
            diff_use_secondary_roles(&Some("ALL".into()), &Some("ALL".into())),
            None
        );
    }

    #[test]
    fn a_role_missing_from_show_is_a_change() {
        assert_eq!(
            diff_use_secondary_roles(&Some("a, b".into()), &Some("A".into())),
            Some(Some("a, b".into()))
        );
        assert_eq!(
            diff_use_secondary_roles(&Some("a".into()), &Some(String::new())),
            Some(Some("a".into()))
        );
    }

    #[test]
    fn unset_execute_as_user_or_unknown_state_is_not_a_change() {
        assert_eq!(diff_use_secondary_roles(&None, &Some("ALL".into())), None);
        assert_eq!(diff_use_secondary_roles(&Some("ALL".into()), &None), None);
    }

    #[test]
    fn different_roles_and_adding_or_removing_the_clause_are_changes() {
        assert_eq!(
            diff_use_secondary_roles(&Some("ALL".into()), &Some("NONE".into())),
            Some(Some("ALL".into()))
        );
        assert_eq!(
            diff_use_secondary_roles(&Some("a".into()), &Some("A, B".into())),
            Some(Some("a".into()))
        );
        assert_eq!(
            diff_use_secondary_roles(&Some("ALL".into()), &Some(String::new())),
            Some(Some("ALL".into()))
        );
        assert_eq!(
            diff_use_secondary_roles(&Some(String::new()), &Some("ALL".into())),
            Some(Some(String::new()))
        );
    }
}
