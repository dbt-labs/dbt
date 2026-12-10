//! `CREATE FUNCTION ... LANGUAGE js` DDL for BigQuery JavaScript UDFs.
//!
//! BigQuery loads external JavaScript libraries into a JS UDF through the
//! `library` option (`OPTIONS (library=["gs://..."])`). dbt exposes that as the
//! `external_libraries` function config. These tests render the real BigQuery
//! scalar and aggregate JS signature macros and check the statement.

use std::collections::BTreeMap;
use std::sync::Arc;

use dbt_adapter::relation::RelationObject;
use dbt_adapter_core::AdapterType;
use dbt_jinja_utils::mock_object::MockJinjaObject;
use dbt_schemas_core::dbt_types::RelationType;
use minijinja::Value;

use crate::macro_test_harness::MacroTestHarness;

const SCALAR_JS_FUNCTION: &str = "{{ bigquery__scalar_function_javascript(target_relation) }}";
const AGGREGATE_JS_SIGNATURE: &str =
    "{{ get_aggregate_function_create_replace_signature(target_relation) }}";

/// Render `template` for a function `fuzzy_match(a string, b string) returns float64` of
/// the given `language`, whose config carries `external_libraries` (when `Some`) and, for
/// scalar functions, a `volatility` of `deterministic`.
fn render_raw(
    template: &str,
    language: &'static str,
    external_libraries: Option<&[&str]>,
    volatility: Option<&'static str>,
) -> String {
    let harness = MacroTestHarness::for_adapter(AdapterType::Bigquery)
        .load_all_macros()
        .with_stub_functions()
        .build()
        .expect("harness should build");

    let libraries = external_libraries.map(Value::from_serialize);
    let config = Arc::new(MockJinjaObject::new());
    config.on("get", move |args| {
        Ok(match args.first().and_then(|v| v.as_str()) {
            Some("volatility") => volatility
                .map(Value::from)
                .unwrap_or_else(|| Value::from(())),
            Some("external_libraries") => libraries.clone().unwrap_or_else(|| Value::from(())),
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
    model.set_attr("name", Value::from("fuzzy_match"));
    model.set_attr("language", Value::from(language));
    model.set_attr("config", Value::from_dyn_object(config));
    model.set_attr(
        "returns",
        Value::from_serialize(BTreeMap::from([("data_type", "float64")])),
    );
    model.set_attr(
        "arguments",
        Value::from_serialize(vec![
            BTreeMap::from([("name", "a"), ("data_type", "string")]),
            BTreeMap::from([("name", "b"), ("data_type", "string")]),
        ]),
    );
    model.set_attr("compiled_code", Value::from("return fuzzball.ratio(a, b);"));

    let relation = harness.relation(
        "my-project",
        "analytics",
        "fuzzy_match",
        Some(RelationType::Function),
    );
    let ctx = BTreeMap::from([
        ("model".to_string(), Value::from_dyn_object(model)),
        (
            "target_relation".to_string(),
            RelationObject::new(relation).into_value(),
        ),
    ]);

    harness
        .render(template, ctx)
        .expect("function DDL should render")
}

/// Like [`render_raw`], with every run of whitespace collapsed to one space.
fn render(
    template: &str,
    language: &'static str,
    external_libraries: Option<&[&str]>,
    volatility: Option<&'static str>,
) -> String {
    render_raw(template, language, external_libraries, volatility)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

const LIBRARIES: &[&str] = &[
    "gs://analytics-udfs/fuzzball.umd.min.js",
    "gs://analytics-udfs/crypto-js-aes-ecb.js",
];
const LIBRARY_OPTION: &str = r#"OPTIONS (library=["gs://analytics-udfs/fuzzball.umd.min.js", "gs://analytics-udfs/crypto-js-aes-ecb.js"])"#;

#[test]
fn scalar_js_function_with_external_libraries_renders_library_option() {
    let sql = render(
        SCALAR_JS_FUNCTION,
        "javascript",
        Some(LIBRARIES),
        Some("deterministic"),
    );

    assert!(
        sql.contains(&format!("LANGUAGE js {LIBRARY_OPTION} AS r'''")),
        "expected an OPTIONS (library=[...]) clause between LANGUAGE js and AS, got: {sql}"
    );
    assert!(
        sql.contains("DETERMINISTIC LANGUAGE js"),
        "volatility must still come before LANGUAGE js, got: {sql}"
    );
}

#[test]
fn scalar_js_function_without_external_libraries_is_unchanged() {
    let sql = render(
        SCALAR_JS_FUNCTION,
        "javascript",
        None,
        Some("deterministic"),
    );

    assert_eq!(
        sql,
        "CREATE OR REPLACE FUNCTION `my-project`.`analytics`.`fuzzy_match` ( a string, b string ) \
         RETURNS float64 DETERMINISTIC LANGUAGE js AS r''' return fuzzball.ratio(a, b); '''"
    );
}

#[test]
fn scalar_js_function_with_empty_external_libraries_has_no_options_clause() {
    let sql = render(SCALAR_JS_FUNCTION, "javascript", Some(&[]), None);

    assert!(
        !sql.to_lowercase().contains("options"),
        "an empty external_libraries list must not emit an OPTIONS clause, got: {sql}"
    );
}

#[test]
fn aggregate_js_function_with_external_libraries_renders_library_option() {
    let sql = render(AGGREGATE_JS_SIGNATURE, "javascript", Some(LIBRARIES), None);

    assert_eq!(
        sql,
        format!(
            "CREATE OR REPLACE AGGREGATE FUNCTION `my-project`.`analytics`.`fuzzy_match` \
             ( a string, b string ) RETURNS float64 LANGUAGE js {LIBRARY_OPTION} AS"
        )
    );
}

#[test]
fn aggregate_js_function_without_external_libraries_is_unchanged() {
    let sql = render(AGGREGATE_JS_SIGNATURE, "javascript", None, None);

    assert_eq!(
        sql,
        "CREATE OR REPLACE AGGREGATE FUNCTION `my-project`.`analytics`.`fuzzy_match` \
         ( a string, b string ) RETURNS float64 LANGUAGE js AS"
    );
}

#[test]
fn external_libraries_are_ignored_for_non_javascript_functions() {
    let sql = render(AGGREGATE_JS_SIGNATURE, "sql", Some(LIBRARIES), None);

    assert!(
        !sql.to_lowercase().contains("options"),
        "external_libraries only applies to JavaScript UDFs, got: {sql}"
    );
}

const OPTIONS_HELPER: &str = "{{ get_function_javascript_options() }}";

/// The "unchanged when unset" claim is about bytes, and the other tests collapse
/// whitespace, so check the helper's raw output: nothing at all, not even a newline.
#[test]
fn options_helper_renders_nothing_when_there_are_no_libraries() {
    assert_eq!(
        render_raw(OPTIONS_HELPER, "javascript", None, None),
        "",
        "unset external_libraries"
    );
    assert_eq!(
        render_raw(OPTIONS_HELPER, "javascript", Some(&[]), None),
        "",
        "empty external_libraries"
    );
    assert_eq!(
        render_raw(OPTIONS_HELPER, "sql", Some(LIBRARIES), None),
        "",
        "non-JavaScript function"
    );
}

#[test]
fn scalar_js_signature_keeps_its_raw_layout_when_there_are_no_libraries() {
    let raw = render_raw(
        "{{ bigquery__scalar_function_create_replace_signature_javascript(target_relation) }}",
        "javascript",
        None,
        None,
    );

    assert!(
        raw.contains("    LANGUAGE js\n    AS\n"),
        "LANGUAGE js must still be followed directly by a newline and AS, got: {raw:?}"
    );
}

#[test]
fn external_library_uris_are_escaped_in_the_options_string() {
    let sql = render(
        SCALAR_JS_FUNCTION,
        "javascript",
        Some(&[
            r#"gs://bucket/we"ird\name.js"#,
            "gs://bucket/two\nlines.js",
            "gs://bucket/crlf\r\nlines.js",
        ]),
        None,
    );

    assert!(
        sql.contains(
            r#"OPTIONS (library=["gs://bucket/we\"ird\\name.js", "gs://bucket/two\nlines.js", "gs://bucket/crlf\r\nlines.js"])"#
        ),
        "quotes, backslashes, carriage returns and newlines must be escaped, got: {sql}"
    );
}
