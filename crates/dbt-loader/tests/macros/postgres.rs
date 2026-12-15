//! Postgres `get_columns_in_relation` must cover materialized views.
//!
//! Postgres excludes materialized views from `information_schema.columns`, so
//! reading only that view returns no columns for a materialized view and
//! callers silently generate column-less SQL. The macro must union in a
//! `pg_catalog` branch for `relkind = 'm'` while keeping the
//! information_schema branch for tables and views.

use std::collections::BTreeMap;

use dbt_adapter::relation::RelationObject;
use dbt_adapter_core::AdapterType;
use dbt_schemas_core::dbt_types::RelationType;
use minijinja::Value;

use crate::macro_test_harness::{MacroTestHarness, executed_sql};

fn get_columns_sql(schema: &str, relation_type: RelationType) -> String {
    let mut harness = MacroTestHarness::for_adapter(AdapterType::Postgres)
        .load_all_macros()
        .with_stub_functions()
        .build()
        .expect("harness should build");
    let mock = harness.mock().clone();
    harness
        .env_mut()
        .env
        .add_global("adapter", Value::from_dyn_object(mock));
    harness
        .env_mut()
        .env
        .add_global("execute", Value::from(true));
    harness
        .env_mut()
        .env
        .add_function("load_result", |_name: Value| {
            Ok(Value::from_serialize(BTreeMap::from([(
                "table",
                Vec::<Vec<Value>>::new(),
            )])))
        });

    let relation = harness.relation("test_db", schema, "my_mv", Some(relation_type));
    let ctx = BTreeMap::from([(
        "relation".to_string(),
        RelationObject::new(relation).into_value(),
    )]);
    harness
        .render("{{ postgres__get_columns_in_relation(relation) }}", ctx)
        .expect("render should succeed");

    executed_sql(harness.mock())
        .join("\n")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[test]
fn get_columns_in_relation_covers_materialized_views() {
    let sql = get_columns_sql("my_schema", RelationType::MaterializedView);

    assert!(
        sql.contains("information_schema"),
        "tables and views should keep the information_schema branch, got: {sql}"
    );
    assert!(
        sql.contains("union all"),
        "materialized view columns should be unioned in, got: {sql}"
    );
    assert!(
        sql.contains("pg_catalog.pg_class") && sql.contains("relkind = 'm'"),
        "materialized views should be read from pg_catalog by relkind, got: {sql}"
    );
    assert!(
        sql.contains("pg_catalog.pg_attribute") && sql.contains("attisdropped"),
        "materialized view columns should come from pg_attribute, got: {sql}"
    );
    assert!(
        sql.contains("my_mv") && sql.contains("my_schema"),
        "query should filter to the relation, got: {sql}"
    );
}

#[test]
fn get_columns_in_relation_keeps_five_column_shape_and_filters() {
    let sql = get_columns_sql("my_schema", RelationType::MaterializedView);

    // api.Column(*row) takes exactly these five positional arguments; the
    // ordinal_position used for ordering must stay inside the subquery.
    assert!(
        sql.starts_with(
            "select column_name, data_type, character_maximum_length, \
             numeric_precision, numeric_scale from ("
        ),
        "outer select should keep the five-column shape, got: {sql}"
    );
    assert!(
        sql.ends_with("order by ordinal_position"),
        "columns should stay ordered by ordinal_position, got: {sql}"
    );
    assert!(
        sql.contains("a.attnum > 0"),
        "system columns should be excluded, got: {sql}"
    );
    assert!(
        sql.contains("has_column_privilege"),
        "materialized view branch should mirror the information_schema \
         privilege filter, got: {sql}"
    );
}

#[test]
fn get_columns_in_relation_is_relation_type_agnostic() {
    // The macro never reads relation.type; one query covers tables, views
    // and materialized views, so both renders must be identical.
    assert_eq!(
        get_columns_sql("my_schema", RelationType::Table),
        get_columns_sql("my_schema", RelationType::MaterializedView)
    );
}

#[test]
fn get_columns_in_relation_without_schema() {
    let sql = get_columns_sql("", RelationType::MaterializedView);

    assert!(
        sql.contains("relkind = 'm'") && sql.contains("my_mv"),
        "materialized view branch should render without a schema, got: {sql}"
    );
    assert!(
        !sql.contains("n.nspname ="),
        "schema filter should be omitted when no schema is set, got: {sql}"
    );
}
