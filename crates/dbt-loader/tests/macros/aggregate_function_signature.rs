//! The shared `get_aggregate_function_create_replace_signature` macro is rendered for every
//! adapter that does not override it. These tests pin its raw output (whitespace included), so a
//! change to the shared macro that is only meant for one adapter (for example BigQuery's
//! `OPTIONS (library=[...])`) cannot alter the statement any other adapter sends.

use std::collections::BTreeMap;
use std::sync::Arc;

use dbt_adapter::relation::RelationObject;
use dbt_adapter_core::AdapterType;
use dbt_jinja_utils::mock_object::MockJinjaObject;
use dbt_schemas_core::dbt_types::RelationType;
use minijinja::Value;

use crate::macro_test_harness::MacroTestHarness;

const SIGNATURE: &str = "{{ get_aggregate_function_create_replace_signature(target_relation) }}";

fn render_raw(adapter_type: AdapterType, language: &'static str) -> String {
    let harness = MacroTestHarness::for_adapter(adapter_type)
        .load_all_macros()
        .with_stub_functions()
        .build()
        .expect("harness should build");
    harness.mock().on("quote", |args| {
        Ok(Value::from(format!(
            "`{}`",
            args[0].as_str().expect("identifier to quote")
        )))
    });

    let config = Arc::new(MockJinjaObject::new());
    config.on("get", |args| {
        Ok(match args.first().and_then(|v| v.as_str()) {
            Some("runtime_version") => Value::from("3.11"),
            Some("entry_point") => Value::from("entry"),
            _ => Value::from(()),
        })
    });
    let model = Arc::new(MockJinjaObject::new());
    model.on("get", move |args| {
        Ok(match args.first().and_then(|v| v.as_str()) {
            Some("language") => Value::from(language),
            _ => Value::from(()),
        })
    });
    model.set_attr("name", Value::from("sum_squared"));
    model.set_attr("language", Value::from(language));
    model.set_attr("config", Value::from_dyn_object(config));
    model.set_attr(
        "returns",
        Value::from_serialize(BTreeMap::from([("data_type", "float")])),
    );
    model.set_attr(
        "arguments",
        Value::from_serialize(vec![BTreeMap::from([
            ("name", "x"),
            ("data_type", "float"),
        ])]),
    );

    let relation = harness.relation("db", "sch", "sum_squared", Some(RelationType::Function));
    let ctx = BTreeMap::from([
        ("model".to_string(), Value::from_dyn_object(model)),
        (
            "target_relation".to_string(),
            RelationObject::new(relation).into_value(),
        ),
    ]);
    harness
        .render(SIGNATURE, ctx)
        .expect("signature should render")
}

#[test]
fn shared_aggregate_signature_output_is_pinned_per_adapter() {
    let mut actual = Vec::new();
    for adapter_type in [
        AdapterType::Snowflake,
        AdapterType::Databricks,
        AdapterType::Postgres,
        AdapterType::Redshift,
    ] {
        for language in ["sql", "python", "javascript"] {
            actual.push(format!(
                "{adapter_type:?}/{language}: {:?}",
                render_raw(adapter_type, language)
            ));
        }
    }
    let actual = actual.join("\n");
    let expected = include_str!("aggregate_function_signature.expected.txt");
    assert_eq!(actual.trim_end(), expected.trim_end(), "raw output changed");
}
