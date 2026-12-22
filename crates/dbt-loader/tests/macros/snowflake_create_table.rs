//! Tests for `row_timestamp` in the Snowflake `create table as` macros.
//!
//! `table`, `incremental` and `snapshot` all build their final relation through
//! `snowflake__create_table_as(False, ...)`, and their staging relations through the temporary
//! (or transient staging) variant, which must not get the clause.

use std::collections::BTreeMap;
use std::sync::Arc;

use dbt_adapter::relation::{Relation, RelationObject};
use dbt_adapter_core::AdapterType;
use dbt_schemas::schemas::relations::SNOWFLAKE_RESOLVED_QUOTING;
use dbt_schemas_core::dbt_types::RelationType;
use minijinja::Value;
use minijinja::value::Kwargs;

use crate::macro_test_harness::{MacroTestHarness, default_mock_config};

fn render_create_table_as(temporary: bool, row_timestamp: Option<bool>) -> String {
    render(
        "{{ snowflake__create_table_as(temporary, this_relation, 'select 1 as id') }}",
        temporary,
        row_timestamp,
    )
    .expect("create_table_as should render")
}

/// Render `template` with `this_relation` (also `this`), `temporary` and a `config` that answers
/// `row_timestamp`, collapsing whitespace.
fn render(template: &str, temporary: bool, row_timestamp: Option<bool>) -> Result<String, String> {
    let harness = MacroTestHarness::for_adapter(AdapterType::Snowflake)
        .load_all_macros()
        .with_stub_functions()
        .build()
        .expect("harness should build");
    let catalog_relation = Value::from_object(
        dbt_adapter::catalog_relation::CatalogRelation::default_catalog_relation_snowflake(),
    );
    harness.mock().on("build_catalog_relation", move |_| {
        Ok(catalog_relation.clone())
    });

    let config = default_mock_config();
    config.on("get", move |args| {
        let key = args.first().and_then(|v| v.as_str());
        // `default` may arrive positionally or as a keyword (`default=...`), which minijinja
        // passes as a trailing `Kwargs` value.
        let default = args
            .last()
            .and_then(|v| <Kwargs as minijinja::value::ArgType>::from_value(Some(v)).ok())
            .and_then(|kwargs| kwargs.get::<Value>("default").ok())
            .or_else(|| args.get(1).cloned())
            .unwrap_or_else(|| Value::from(()));
        match key {
            Some("contract") => Ok(Value::from_serialize(BTreeMap::from([(
                "enforced".to_string(),
                Value::from(false),
            )]))),
            Some("row_timestamp") => Ok(row_timestamp.map(Value::from).unwrap_or(default)),
            _ => Ok(default),
        }
    });

    let relation = Relation::new(
        AdapterType::Snowflake,
        "TEST_DB".to_string(),
        "TEST_SCHEMA".to_string(),
        "MY_TABLE".to_string(),
    )
    .with_relation_type(Some(RelationType::Table))
    .with_quoting(SNOWFLAKE_RESOLVED_QUOTING);
    let relation = RelationObject::new(Arc::new(relation)).into_value();
    let ctx = BTreeMap::from([
        ("this_relation".to_string(), relation.clone()),
        ("this".to_string(), relation),
        ("temporary".to_string(), Value::from(temporary)),
        ("config".to_string(), Value::from_dyn_object(config)),
    ]);
    let rendered = harness
        .render(template, ctx)
        .map_err(|e| format!("{e:?}"))?;
    Ok(rendered.split_whitespace().collect::<Vec<_>>().join(" "))
}

#[test]
fn final_table_emits_row_timestamp_before_the_query() {
    let rendered = render_create_table_as(false, Some(true));
    assert!(
        rendered.contains("table TEST_DB.TEST_SCHEMA.MY_TABLE row_timestamp = true as ("),
        "got:\n{rendered}"
    );
}

#[test]
fn final_table_emits_an_explicit_false() {
    let rendered = render_create_table_as(false, Some(false));
    assert!(
        rendered.contains("row_timestamp = false as ("),
        "got:\n{rendered}"
    );
}

#[test]
fn unset_row_timestamp_emits_nothing() {
    let rendered = render_create_table_as(false, None);
    assert!(!rendered.contains("row_timestamp"), "got:\n{rendered}");
}

#[test]
fn temporary_staging_table_never_gets_row_timestamp() {
    let rendered = render_create_table_as(true, Some(true));
    assert!(rendered.contains("temporary table"), "got:\n{rendered}");
    assert!(!rendered.contains("row_timestamp"), "got:\n{rendered}");
}

#[test]
fn iceberg_table_rejects_row_timestamp_true() {
    // CREATE ICEBERG TABLE has no ROW_TIMESTAMP.
    let err = render(
        "{{ snowflake__table_row_timestamp_sql(iceberg=true) }}",
        false,
        Some(true),
    )
    .expect_err("should be rejected");
    assert!(
        err.contains("`row_timestamp` is not supported on an Iceberg table"),
        "got: {err:?}"
    );
}

#[test]
fn iceberg_table_ignores_row_timestamp_false() {
    let rendered = render(
        "{{ snowflake__table_row_timestamp_sql(iceberg=true) }}",
        false,
        Some(false),
    )
    .expect("should render");
    assert_eq!(rendered, "");
}
