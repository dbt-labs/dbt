//! `CREATE FUNCTION` DDL for BigQuery JavaScript functions.
//!
//! BigQuery loads external JavaScript libraries through `OPTIONS(library=[...])`,
//! which sits between `LANGUAGE js` and `AS`. These tests render the real
//! adapter macros for scalar and aggregate JavaScript functions with and
//! without `external_libraries`.

use std::collections::BTreeMap;

use dbt_adapter::relation::RelationObject;
use dbt_adapter_core::AdapterType;
use dbt_schemas::dbt_types::RelationType;
use minijinja::Value;
use serde_json::json;

use crate::macro_test_harness::MacroTestHarness;

// `get_function_macro` resolves these by name from `<type>_function_<language>`.
const SCALAR: &str = "{{ bigquery__scalar_function_javascript(relation) }}";
const AGGREGATE: &str = "{{ bigquery__aggregate_function_javascript(relation) }}";
const OPTIONS_HOOK: &str = "{{ get_function_javascript_options() }}";

fn render(adapter_type: AdapterType, template: &str, config: serde_json::Value) -> String {
    let harness = MacroTestHarness::for_adapter(adapter_type)
        .load_all_macros()
        .build()
        .expect("harness should build");
    let relation = harness.relation(
        "proj",
        "analytics",
        "fuzzy_match",
        Some(RelationType::Function),
    );
    let model = json!({
        "name": "fuzzy_match",
        "language": "javascript",
        "arguments": [
            {"name": "a", "data_type": "string"},
            {"name": "b", "data_type": "string"},
        ],
        "returns": {"data_type": "float64"},
        "compiled_code": "return fuzzball.ratio(a, b);",
        "config": config,
    });
    let ctx = BTreeMap::from([
        ("relation", RelationObject::new(relation).into_value()),
        ("model", Value::from_serialize(&model)),
    ]);
    let sql = harness
        .render(template, ctx)
        .expect("function macro should render");
    // Collapse whitespace so assertions don't depend on template indentation.
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn with_libraries() -> serde_json::Value {
    json!({
        "external_libraries": [
            "gs://analytics-udfs/fuzzball.umd.min.js",
            "gs://analytics-udfs/lodash.min.js",
        ],
    })
}

const OPTIONS: &str = r#"OPTIONS(library = ["gs://analytics-udfs/fuzzball.umd.min.js", "gs://analytics-udfs/lodash.min.js"])"#;

#[test]
fn bigquery_scalar_js_renders_library_options_before_body() {
    let sql = render(AdapterType::Bigquery, SCALAR, with_libraries());
    assert!(
        sql.contains(&format!("LANGUAGE js {OPTIONS} AS r'''")),
        "OPTIONS must sit between LANGUAGE js and AS, got:\n{sql}"
    );
}

#[test]
fn bigquery_aggregate_js_renders_library_options_before_body() {
    let sql = render(AdapterType::Bigquery, AGGREGATE, with_libraries());
    assert!(
        sql.starts_with("CREATE OR REPLACE AGGREGATE FUNCTION"),
        "got:\n{sql}"
    );
    assert!(
        sql.contains(&format!("LANGUAGE js {OPTIONS} AS r'''")),
        "OPTIONS must sit between LANGUAGE js and AS, got:\n{sql}"
    );
}

#[test]
fn bigquery_js_without_libraries_has_no_options() {
    for template in [SCALAR, AGGREGATE] {
        let sql = render(AdapterType::Bigquery, template, json!({}));
        assert!(!sql.contains("OPTIONS"), "{template}: got:\n{sql}");
        assert!(
            sql.contains("LANGUAGE js AS r'''"),
            "{template}: got:\n{sql}"
        );
    }
}

#[test]
fn default_js_options_hook_ignores_external_libraries() {
    // Snowflake has no override, so dispatch reaches the default implementation.
    let sql = render(AdapterType::Snowflake, OPTIONS_HOOK, with_libraries());
    assert_eq!(
        sql, "",
        "the default JavaScript options hook must render nothing"
    );
}
