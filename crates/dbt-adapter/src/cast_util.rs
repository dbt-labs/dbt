//! A set of util functions for casting from/to Value
use crate::relation::RelationObject;

use dbt_schemas::schemas::relations::base::BaseRelation;

use std::file;
use std::sync::Arc;

pub const THIS_RELATION_KEY: &str = "__this__";

/// Unwraps a Jinja value into the typed relation behind it. Handles two situations:
///
/// 1. Run and compile time: the value is a real `RelationObject` (`this`, `ref()`,
///    `adapter.get_relation()`, ...).
/// 2. Parse time: the value is `this`, a `ResolveThisFunction` stand-in that logs reads
///    of `database`/`schema` to detect that the model uses `this`. It hands out the real
///    relation under `THIS_RELATION_KEY` without logging the read.
pub fn downcast_value_to_dyn_base_relation(
    value: &minijinja::Value,
) -> Result<Arc<dyn BaseRelation>, minijinja::Error> {
    let as_plain_relation = |value: &minijinja::Value| {
        value
            .downcast_object::<RelationObject>()
            .map(|relation_object| relation_object.inner())
    };
    let as_parse_time_stand_in =
        |value: &minijinja::Value| -> Result<Option<Arc<dyn BaseRelation>>, minijinja::Error> {
            let invalid = |message: &'static str| {
                minijinja::Error::new(minijinja::ErrorKind::InvalidOperation, message)
            };
            value
                .as_object()
                .ok_or_else(|| invalid("relation must be an object"))?
                .get_value(&minijinja::Value::from(THIS_RELATION_KEY))
                .map(|this| {
                    this.downcast_object::<RelationObject>()
                        .map(|relation_object| relation_object.inner())
                        .ok_or_else(|| invalid("this must be a BaseRelation object"))
                })
                .transpose()
        };

    if let Some(relation) = as_plain_relation(value) {
        Ok(relation)
    } else if let Some(relation) = as_parse_time_stand_in(value)? {
        Ok(relation)
    } else {
        Err(minijinja::Error::new(
            minijinja::ErrorKind::InvalidOperation,
            format!(
                "Unsupported relation type ({}) in {}:{}",
                value,
                file!(),
                line!()
            ),
        ))
    }
}
