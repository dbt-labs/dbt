use std::collections::BTreeMap;

use dbt_adapter::relation::RelationObject;
use dbt_adapter_core::AdapterType;
use dbt_schemas_core::dbt_types::RelationType;
use minijinja::Value;

use crate::macro_test_harness::{MacroTestHarness, default_mock_config};

#[test]
fn create_and_replace_render_normalized_table_tags() {
    let harness = MacroTestHarness::for_adapter(AdapterType::Databricks)
        .load_all_macros()
        .with_stub_functions()
        .with_macro(
            "test_project",
            "materialized_view_get_build_sql",
            include_str!("../../src/dbt_macro_assets/dbt-databricks/macros/materializations/materialized_view.sql"),
        )
        .with_macro(
            "test_project",
            "streaming_table_get_build_sql",
            include_str!("../../src/dbt_macro_assets/dbt-databricks/macros/materializations/streaming_table.sql"),
        )
        .with_macro(
            "test_project",
            "databricks__get_create_materialized_view_as_sql",
            "{% macro databricks__get_create_materialized_view_as_sql(relation, sql) %}CREATE MV{% endmacro %}",
        )
        .with_macro(
            "test_project",
            "databricks__get_create_streaming_table_as_sql",
            "{% macro databricks__get_create_streaming_table_as_sql(relation, sql) %}CREATE ST{% endmacro %}",
        )
        .with_macro(
            "test_project",
            "databricks__get_replace_sql",
            "{% macro databricks__get_replace_sql(existing, relation, sql) %}{{ return(['REPLACE']) }}{% endmacro %}",
        )
        .build()
        .unwrap();
    let raw_tags = Value::from_serialize(BTreeMap::from([("Small", 0.00001), ("NaN", f64::NAN)]));
    let config = default_mock_config();
    config.on("get", move |args| match args[0].as_str() {
        Some("databricks_tags") => Ok(raw_tags.clone()),
        Some("full_refresh") => Ok(Value::from(true)),
        _ => Ok(Value::UNDEFINED),
    });
    let model_config = Value::from_serialize(BTreeMap::from([(
        "tags",
        BTreeMap::from([(
            "set_tags",
            BTreeMap::from([("Small", "1e-05"), ("NaN", "nan")]),
        )]),
    )]));
    harness
        .mock()
        .on("get_config_from_model", move |_| Ok(model_config.clone()));
    harness
        .mock()
        .on("get_column_tags_from_model", |_| Ok(Value::UNDEFINED));
    harness.mock().on("clean_sql", |args| Ok(args[0].clone()));

    for (kind, relation_type) in [
        ("materialized_view", RelationType::MaterializedView),
        ("streaming_table", RelationType::StreamingTable),
    ] {
        let relation = RelationObject::new(harness.relation(
            "catalog",
            "schema",
            "probe",
            Some(relation_type),
        ))
        .into_value();
        let context = harness
            .materialization_context("probe", "SELECT 1")
            .relation_type(relation_type)
            .config(Value::from_dyn_object(config.clone()))
            .with("relation", relation)
            .with(
                "changes",
                Value::from_serialize(BTreeMap::from([("requires_full_refresh", true)])),
            )
            .build();
        let build_macro = format!("{kind}_get_build_sql");
        let import = format!(
            "{{% from 'test_project.{build_macro}' import {build_macro} as probe_build %}}"
        );
        for call in [
            "probe_build(none, relation)".to_string(),
            "probe_build(relation, relation)".to_string(),
            format!(
                "databricks__get_alter_{kind}_as_sql(relation, changes, sql, relation, none, none)"
            ),
        ] {
            let result = harness
                .render(
                    &format!("{import}{{% set statements = {call} %}}{{{{ statements[1] }}}}"),
                    context.clone(),
                )
                .unwrap();
            assert!(
                result.contains("'Small' = '1e-05'"),
                "{kind} {call}: {result}"
            );
            assert!(result.contains("'NaN' = 'nan'"), "{kind} {call}: {result}");
        }
    }
}
