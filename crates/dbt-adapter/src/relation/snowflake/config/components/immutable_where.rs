use dbt_common::{AdapterError, AdapterResult};
use dbt_schemas::schemas::{DbtModel, InternalDbtNodeAttributes};
use minijinja::Value;

use super::non_blank;
use crate::relation::snowflake::config::{
    SnowflakeDescribeResults, get_string_by_name_from_record_batch,
};
use crate::{
    relation::config_v2::{
        ComponentConfig, ComponentConfigLoader, SimpleComponentConfigImpl, diff, impl_loader,
    },
    value::none_value,
};

pub(crate) const TYPE_NAME: &str = "immutable_where";

/// Component for Snowflake dynamic table immutable where clause.
pub(crate) type ImmutableWhere = SimpleComponentConfigImpl<Option<String>>;

fn to_jinja(v: &Option<String>) -> Value {
    v.as_ref().map(Value::from).unwrap_or_else(none_value)
}

fn new_component(immutable_where: Option<String>) -> ImmutableWhere {
    ImmutableWhere {
        type_name: TYPE_NAME,
        diff_fn: diff::desired_state,
        to_jinja_fn: to_jinja,
        value: immutable_where,
    }
}

fn from_remote_state(results: &SnowflakeDescribeResults) -> AdapterResult<ImmutableWhere> {
    let batch = &results.record_batch;
    // Snowflake returns "IMMUTABLE WHERE (expr)" — strip prefix/suffix to get bare expression. The
    // `immutable_where` column is filled whichever keyword created the table.
    let immutable_where = get_string_by_name_from_record_batch(batch, "immutable_where")
        .ok()
        .and_then(|v| {
            let v = v.trim().to_string();
            if v.is_empty() {
                None
            } else {
                let stripped = v
                    .strip_prefix("IMMUTABLE WHERE (")
                    .and_then(|s| s.strip_suffix(')'))
                    .map(|s| s.to_string())
                    .unwrap_or(v);
                Some(stripped)
            }
        });
    Ok(new_component(immutable_where))
}

fn from_local_config(
    relation_config: &dyn InternalDbtNodeAttributes,
) -> AdapterResult<ImmutableWhere> {
    let snowflake_config = relation_config
        .as_any()
        .downcast_ref::<DbtModel>()
        .ok_or_else(|| {
            AdapterError::new(
                dbt_common::AdapterErrorKind::UnexpectedResult,
                "relation config needs to be a model",
            )
        })?
        .__adapter_attr__
        .snowflake_attr
        .as_ref()
        .ok_or_else(|| {
            AdapterError::new(
                dbt_common::AdapterErrorKind::Configuration,
                "relation config needs to be Snowflake model",
            )
        })?;
    // `frozen_where` is Snowflake's newer name for IMMUTABLE WHERE: the two set the same
    // property, so either config feeds this one component. Both inherit from folders, so a blank
    // value is how a model drops the one it inherits.
    match (
        non_blank(snowflake_config.immutable_where.clone()),
        non_blank(snowflake_config.frozen_where.clone()),
    ) {
        (Some(_), Some(_)) => Err(AdapterError::new(
            dbt_common::AdapterErrorKind::Configuration,
            "Invalid dynamic table config: set either `frozen_where` or `immutable_where`, not \
             both. They are two names for the same Snowflake property; to drop one inherited \
             from a folder, set it to ''.",
        )),
        (immutable_where, frozen_where) => Ok(new_component(immutable_where.or(frozen_where))),
    }
}

impl_loader!(ImmutableWhere, SnowflakeDescribeResults);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relation::snowflake::config::test_helpers;

    #[test]
    fn from_remote_state_none() {
        let remote_state = test_helpers::make_remote_config(test_helpers::TestDynamicTableConfig {
            immutable_where: None,
            ..Default::default()
        });
        let loaded = from_remote_state(&remote_state).unwrap();
        assert!(loaded.value.is_none());
    }

    #[test]
    fn from_remote_state_some() {
        let remote_state = test_helpers::make_remote_config(test_helpers::TestDynamicTableConfig {
            immutable_where: Some("IMMUTABLE WHERE (id < 100)"),
            ..Default::default()
        });
        let loaded = from_remote_state(&remote_state).unwrap();
        assert!(loaded.value.is_some());
        assert_eq!(loaded.value.unwrap(), "id < 100")
    }

    #[test]
    fn from_local_state_none() {
        let local_state = test_helpers::make_local_config(test_helpers::TestDynamicTableConfig {
            immutable_where: None,
            ..Default::default()
        });
        let loaded = from_local_config(&local_state).unwrap();
        assert!(loaded.value.is_none());
    }

    #[test]
    fn frozen_where_is_read_as_immutable_where() {
        let local_state = test_helpers::make_local_config(test_helpers::TestDynamicTableConfig {
            frozen_where: Some("id < 100"),
            ..Default::default()
        });
        let loaded = from_local_config(&local_state).unwrap();
        assert_eq!(loaded.value.as_deref(), Some("id < 100"));
    }

    #[test]
    fn frozen_where_and_immutable_where_together_are_rejected() {
        let local_state = test_helpers::make_local_config(test_helpers::TestDynamicTableConfig {
            immutable_where: Some("id < 100"),
            frozen_where: Some("id < 100"),
            ..Default::default()
        });
        assert!(from_local_config(&local_state).is_err());
    }

    #[test]
    fn a_blank_value_drops_the_inherited_name() {
        let local_state = test_helpers::make_local_config(test_helpers::TestDynamicTableConfig {
            immutable_where: Some(""),
            frozen_where: Some("id < 100"),
            ..Default::default()
        });
        let loaded = from_local_config(&local_state).unwrap();
        assert_eq!(loaded.value.as_deref(), Some("id < 100"));
    }

    #[test]
    fn from_local_state_some() {
        let local_state = test_helpers::make_local_config(test_helpers::TestDynamicTableConfig {
            immutable_where: Some("id < 100"),
            ..Default::default()
        });
        let loaded = from_local_config(&local_state).unwrap();
        assert!(loaded.value.is_some());
        assert_eq!(loaded.value.unwrap(), "id < 100")
    }
}
