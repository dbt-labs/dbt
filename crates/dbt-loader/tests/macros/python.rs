use std::collections::BTreeMap;
use std::sync::Arc;

use dbt_adapter::relation::{RelationObject, create_relation};
use dbt_adapter_core::AdapterType;
use dbt_jinja_utils::mock_object::MockJinjaObject;
use dbt_schemas::schemas::relations::SNOWFLAKE_RESOLVED_QUOTING;
use dbt_schemas_core::filter::RunFilter;
use minijinja::Value;

use crate::macro_test_harness::MacroTestHarness;

#[test]
fn python_this_is_the_output_relation_with_run_filters() {
    let harness = MacroTestHarness::for_adapter(AdapterType::Snowflake)
        .load_all_macros()
        .with_macro(
            "dbt",
            "is_incremental",
            "{% macro is_incremental() %}{{ return(false) }}{% endmacro %}",
        )
        .build()
        .expect("Python macro harness should build");
    let relation = create_relation(
        AdapterType::Snowflake,
        "my_db".to_string(),
        "my_schema".to_string(),
        Some("my_python_model".to_string()),
        None,
        SNOWFLAKE_RESOLVED_QUOTING,
    )
    .expect("output relation should build");
    let relation: Arc<dyn dbt_schemas::schemas::relations::base::BaseRelation> = relation.into();
    let model = Value::from_serialize(serde_json::json!({
        "refs": [],
        "sources": [],
        "config": {
            "config_keys_used": [],
            "config_keys_defaults": [],
            "meta_keys_used": []
        }
    }));
    let mut plain_postfix = None;
    for filter in [
        RunFilter::default(),
        RunFilter::try_from(
            false,
            Some("{'start': '2026-11-07', 'end': '2026-12-07'}".to_string()),
        )
        .expect("sample range should parse"),
        RunFilter {
            empty: true,
            ..Default::default()
        },
    ] {
        let sampled = filter.sample.is_some();
        let this = RelationObject::new_with_filter(
            Arc::clone(&relation),
            filter,
            Some("event_at".to_string()),
        );
        let this = this.into_value();
        if sampled {
            assert!(this.to_string().contains("to_timestamp_tz('"));
        }
        let rendered = harness
            .render(
                "{{ py_script_postfix(model) }}",
                BTreeMap::from([
                    ("model".to_string(), model.clone()),
                    ("this".to_string(), this),
                ]),
            )
            .expect("Python postfix should render");

        assert!(rendered.contains("identifier = \"my_python_model\""));
        assert!(rendered.contains("return 'my_db.my_schema.my_python_model'"));
        assert!(!rendered.contains("select *"), "{rendered}");
        if let Some(plain) = &plain_postfix {
            assert_eq!(&rendered, plain);
        } else {
            assert!(rendered.contains("my_db"));
            plain_postfix = Some(rendered);
        }
    }
}

fn render_writer_options(clustered_by: Value, buckets: Option<i64>) -> String {
    let python_macros =
        include_str!("../../src/dbt_macro_assets/dbt-databricks/macros/adapters/python.sql");
    let harness = MacroTestHarness::for_adapter(AdapterType::Databricks)
        .with_macro_at_path(
            "dbt_databricks",
            "py_get_writer_options",
            python_macros,
            "dbt_macro_assets/dbt-databricks/macros/adapters/python.sql",
        )
        .with_macro(
            "dbt",
            "is_incremental",
            "{% macro is_incremental() %}{{ return(false) }}{% endmacro %}",
        )
        .build()
        .expect("Python macro harness should build");

    harness
        .mock()
        .on("resolve_file_format", |_| Ok(Value::from("delta")));

    let config = Arc::new(MockJinjaObject::new());
    config.on("get", move |args| {
        let key = args.first().and_then(Value::as_str);
        Ok(match key {
            Some("clustered_by") => clustered_by.clone(),
            Some("buckets") => buckets.map(Value::from).unwrap_or_else(|| Value::from(())),
            _ => Value::from(()),
        })
    });
    config.set_attr(
        "model",
        Value::from_serialize(BTreeMap::<String, Value>::new()),
    );

    harness
        .render(
            "{{ py_get_writer_options() }}",
            BTreeMap::from([
                ("config".to_string(), Value::from_dyn_object(config)),
                (
                    "model".to_string(),
                    Value::from_serialize(BTreeMap::<String, Value>::new()),
                ),
            ]),
        )
        .expect("writer options should render")
}

#[test]
fn clustered_by_scalar_renders_one_bucket_column() {
    let rendered = render_writer_options(Value::from("name"), Some(2));

    assert_eq!(
        rendered.trim(),
        ".format(\"delta\")\n.bucketBy(2, ['name'])"
    );
}

#[test]
fn clustered_by_array_preserves_bucket_column_order() {
    let rendered = render_writer_options(
        Value::from_serialize(vec!["name".to_string(), "date".to_string()]),
        Some(2),
    );

    assert_eq!(
        rendered.trim(),
        ".format(\"delta\")\n.bucketBy(2, ['name', 'date'])"
    );
}

#[test]
fn clustered_by_without_buckets_omits_bucket_by() {
    let rendered = render_writer_options(
        Value::from_serialize(vec!["name".to_string(), "date".to_string()]),
        None,
    );

    assert_eq!(rendered.trim(), ".format(\"delta\")");
}
