use std::collections::BTreeMap;

use dbt_adapter::relation::RelationObject;
use dbt_adapter_core::AdapterType;
use dbt_common::io_args::IoArgs;
use dbt_jinja_utils::phases::run::build_run_node_context;
use dbt_schemas::schemas::project::{ModelConfig, ProjectModelConfig};
use dbt_schemas::schemas::serde::minijinja_value_to_typed_struct;
use dbt_schemas::schemas::{AdapterAttr, DbtModel, InternalDbtNodeWrapper};
use dbt_schemas_core::dbt_types::RelationType;
use dbt_telemetry::ExecutionPhase;
use minijinja::Value;

use crate::macro_test_harness::MacroTestHarness;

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
    let project_config: ProjectModelConfig = dbt_yaml::from_str(
        "__additional_properties__: {}\n+full_refresh: true\n+databricks_tags:\n  NaN: .nan\n  Small: 0.00001\n  EmptyCase: ''\n  NullCase: null\n",
    )
    .unwrap();
    let model_config = ModelConfig::from(project_config);
    let model = DbtModel {
        __adapter_attr__: AdapterAttr::from_lazy_config_and_dialect(
            &model_config.__warehouse_specific_config__,
            AdapterType::Databricks,
        ),
        deprecated_config: model_config,
        ..Default::default()
    };
    let (run_context, _) = build_run_node_context(
        &model,
        &model.deprecated_config,
        AdapterType::Databricks,
        None,
        &Value::from_object(BTreeMap::<String, Value>::new()),
        &IoArgs::default(),
        ExecutionPhase::Run,
        None,
        Default::default(),
    );
    let config = run_context.get("config").unwrap();
    let model_config = Value::from_serialize(BTreeMap::from([(
        "tags",
        BTreeMap::from([(
            "set_tags",
            BTreeMap::from([("Small", "1e-05"), ("NaN", "nan"), ("EmptyCase", "")]),
        )]),
    )]));
    harness.mock().on("get_config_from_model", move |args| {
        let InternalDbtNodeWrapper::Model(model) =
            minijinja_value_to_typed_struct(&args[0]).unwrap()
        else {
            panic!("expected a model");
        };
        let attr = model.__adapter_attr__.databricks_attr.unwrap();
        let tags = attr.databricks_tags.as_ref().unwrap();
        assert!(tags.get("NullCase").is_none() && tags.get("EmptyCase").is_some());
        Ok(model_config.clone())
    });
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
            .config(config.clone())
            .with("relation", relation)
            .with(
                "changes",
                Value::from_serialize(BTreeMap::from([("requires_full_refresh", true)])),
            )
            .build();
        let raw_tag_sql = harness
            .render(
                "{{ alter_set_tags(relation, config.get('databricks_tags')) }}",
                context.clone(),
            )
            .unwrap();
        assert!(raw_tag_sql.contains("'NullCase' = 'None'"), "{raw_tag_sql}");
        assert!(raw_tag_sql.contains("'EmptyCase' = ''"), "{raw_tag_sql}");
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
            assert!(
                result.contains("'NullCase' = 'None'"),
                "{kind} {call}: {result}"
            );
            assert!(
                result.contains("'EmptyCase' = ''"),
                "{kind} {call}: {result}"
            );
        }
    }
}
