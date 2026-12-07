use std::collections::BTreeMap;
use std::sync::Arc;

use dbt_adapter::relation::RelationObject;
use dbt_adapter_core::AdapterType;
use dbt_jinja_utils::flags::Flags;
use dbt_jinja_utils::mock_object::MockJinjaObject;
use dbt_schemas_core::dbt_types::RelationType;
use minijinja::Value;

use crate::macro_test_harness::{MacroTestHarness, default_mock_config};

fn build_harness() -> MacroTestHarness {
    MacroTestHarness::for_adapter(AdapterType::Bigquery)
        .load_all_macros()
        .with_stub_functions()
        .build()
        .expect("harness should build")
}

#[test]
fn snapshot_check_cols_matches_existing_column_case_insensitively() {
    let harness = MacroTestHarness::for_adapter(AdapterType::Bigquery)
        .load_all_macros()
        .with_macro(
            "dbt_bigquery",
            "bigquery__get_columns_in_query",
            "{% macro bigquery__get_columns_in_query(select_sql) %}{{ return(['dice_change_hash']) }}{% endmacro %}",
        )
        .build()
        .expect("harness should build");

    harness
        .mock()
        .on("get_relation", |_| Ok(Value::from("snapshot_target")));
    harness.mock().on("get_columns_in_relation", |_| {
        Ok(Value::from_serialize(vec![BTreeMap::from([(
            "name",
            "DICE_CHANGE_HASH",
        )])]))
    });
    harness.mock().on("quote", |args| {
        Ok(Value::from(format!(
            "`{}`",
            args[0].as_str().expect("column name")
        )))
    });

    let node = BTreeMap::from([
        ("database", "test-db"),
        ("schema", "test_schema"),
        ("alias", "member_snapshot"),
        ("compiled_code", "select DICE_CHANGE_HASH from source"),
    ]);
    let rendered = harness
        .render(
            "{% set added, cols = snapshot_check_all_get_existing_columns(node, true, ['dice_change_hash']) %}{{ 'added' if added else 'existing' }}|{{ cols | join(',') }}",
            BTreeMap::from([("node", Value::from_serialize(node))]),
        )
        .expect("snapshot check should render");

    assert_eq!(rendered.trim(), "existing|`dice_change_hash`");
}

fn base_relation_ctx(harness: &MacroTestHarness) -> BTreeMap<String, Value> {
    let relation = harness.relation(
        "test-db",
        "test_schema",
        "member_snapshot",
        Some(RelationType::Table),
    );
    BTreeMap::from([
        (
            "base_relation".to_string(),
            RelationObject::new(relation).into_value(),
        ),
        // `make_temp_relation` (dbt-adapters/macros/adapters/relation.sql) reads
        // `model.batch` before dispatching; a real dbt `model` always has this key
        // (None for non-microbatch models), so mirror that shape here.
        (
            "model".to_string(),
            Value::from_serialize(BTreeMap::from([("batch", Value::from(()))])),
        ),
    ])
}

#[test]
fn make_temp_relation_appends_unique_suffix() {
    // dbt Core's dbt-bigquery adapter appends a `strftime("%H%M%S%f")` suffix to
    // `__dbt_tmp` temp relations (via `bigquery__make_relation_with_suffix`) to avoid
    // collisions across concurrent runs. Fusion previously fell back to the generic
    // `default__make_temp_relation`, which reused the bare `__dbt_tmp` identifier and
    // caused a conformance SQL mismatch against dbt Core (#8247).
    let harness = build_harness();
    let ctx = base_relation_ctx(&harness);

    let rendered = harness
        .render("{{ make_temp_relation(base_relation).identifier }}", ctx)
        .expect("render should succeed");
    let rendered = rendered.trim();

    let suffix = rendered
        .strip_prefix("member_snapshot__dbt_tmp")
        .unwrap_or_else(|| panic!("expected __dbt_tmp-prefixed identifier, got: {rendered:?}"));
    assert!(
        !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()),
        "BigQuery temp relation should append an all-digit timestamp suffix, got: {rendered:?}"
    );
}

#[test]
fn make_intermediate_relation_does_not_append_suffix() {
    // Unlike `make_temp_relation`, the intermediate/backup relation paths
    // (`dstring=False`) must keep the bare suffix untouched.
    let harness = build_harness();
    let ctx = base_relation_ctx(&harness);

    let rendered = harness
        .render(
            "{{ make_intermediate_relation(base_relation).identifier }}",
            ctx,
        )
        .expect("render should succeed");

    assert_eq!(rendered.trim(), "member_snapshot__dbt_tmp");
}

// ---------------------------------------------------------------------------
// bigquery__generate_schema_name (LRC 4-part namespace)
// ---------------------------------------------------------------------------
const BQ_GENERATE_SCHEMA_NAME: &str = "{{ bigquery__generate_schema_name('staging', node) }}";
const DEFAULT__GENERATE_SCHEMA_NAME: &str = r#"
{% macro default__generate_schema_name(custom_schema_name, node) -%}
    custom_{{ custom_schema_name | trim }}
{%- endmacro %}
"#;

fn schema_name_harness(use_catalogs_v2: bool, override_default: bool) -> MacroTestHarness {
    let mut project_flags = BTreeMap::new();
    if use_catalogs_v2 {
        project_flags.insert("use_catalogs_v2".to_string(), Value::from(true));
    }

    let mut builder = MacroTestHarness::for_adapter(AdapterType::Bigquery)
        .load_all_macros()
        .with_stub_functions()
        .with_global(
            "target",
            Value::from_serialize(BTreeMap::from([("schema", "jaffle_shop")])),
        )
        .with_global(
            "flags",
            Value::from_object(Flags::from_project_flags(project_flags)),
        );

    if override_default {
        builder = builder.with_macro(
            "test_project",
            "default__generate_schema_name",
            DEFAULT__GENERATE_SCHEMA_NAME,
        );
    }

    builder.build().expect("harness should build")
}

fn schema_name_ctx(catalog_name: Option<&'static str>) -> BTreeMap<String, Value> {
    let config = Arc::new(MockJinjaObject::new());
    config.on("get", move |args| {
        Ok(match args.first().and_then(|v| v.as_str()) {
            Some("catalog_name") => catalog_name.map(Value::from).unwrap_or(Value::UNDEFINED),
            _ => Value::UNDEFINED,
        })
    });

    let node = Arc::new(MockJinjaObject::new());
    node.set_attr("config", Value::from_dyn_object(config));

    BTreeMap::from([
        (
            "TARGET_PACKAGE_NAME".to_string(),
            Value::from("test_project"),
        ),
        ("node".to_string(), Value::from_dyn_object(node)),
    ])
}

fn with_lakehouse_catalog(harness: &MacroTestHarness, lakehouse_catalog: &'static str) {
    harness.mock().on("build_catalog_relation", move |_| {
        Ok(Value::from_serialize(BTreeMap::from([(
            "lakehouse_catalog",
            lakehouse_catalog,
        )])))
    });
}

#[test]
fn generate_schema_name_without_catalogs_v2_matches_default() {
    let harness = schema_name_harness(false, false);
    let bigquery = harness
        .render(BQ_GENERATE_SCHEMA_NAME, schema_name_ctx(None))
        .expect("render should succeed");
    let default = harness
        .render(
            "{{ default__generate_schema_name('staging', node) }}",
            schema_name_ctx(None),
        )
        .expect("render should succeed");

    assert_eq!(bigquery.trim(), default.trim());
    assert_eq!(bigquery.trim(), "jaffle_shop_staging");
}

#[test]
fn generate_schema_name_with_catalogs_v2_prefixes_lakehouse_catalog() {
    let harness = schema_name_harness(true, false);
    with_lakehouse_catalog(&harness, "sales_catalog");

    let rendered = harness
        .render(BQ_GENERATE_SCHEMA_NAME, schema_name_ctx(Some("BQ")))
        .expect("render should succeed");

    assert_eq!(rendered.trim(), "sales_catalog.jaffle_shop_staging");
}

#[test]
fn generate_schema_name_with_catalogs_v2_but_no_lrc_matches_default() {
    let harness = schema_name_harness(true, false);

    let rendered = harness
        .render(BQ_GENERATE_SCHEMA_NAME, schema_name_ctx(None))
        .expect("render should succeed");

    assert_eq!(rendered.trim(), "jaffle_shop_staging");
}

#[test]
fn generate_schema_name_composes_on_a_projects_own_default() {
    let off = schema_name_harness(false, true);
    assert_eq!(
        off.render(BQ_GENERATE_SCHEMA_NAME, schema_name_ctx(None))
            .expect("render should succeed")
            .trim(),
        "custom_staging"
    );

    let on = schema_name_harness(true, true);
    with_lakehouse_catalog(&on, "sales_catalog");
    assert_eq!(
        on.render(BQ_GENERATE_SCHEMA_NAME, schema_name_ctx(Some("BQ")))
            .expect("render should succeed")
            .trim(),
        "sales_catalog.custom_staging"
    );
}

#[test]
fn load_csv_rows_forwards_seed_path_from_adapter() {
    const SEED_PATH: &str = "/workspace/seeds/countries.csv";

    let harness = build_harness();
    harness
        .mock()
        .on("get_seed_file_path", |_| Ok(Value::from(SEED_PATH)))
        .on("load_dataframe", |_| Ok(Value::UNDEFINED));

    let model = Value::from_serialize(BTreeMap::from([
        ("database", Value::from("test-db")),
        ("schema", Value::from("test_schema")),
        ("alias", Value::from("countries")),
        (
            "config",
            Value::from_serialize(BTreeMap::<String, Value>::new()),
        ),
    ]));
    let ctx = BTreeMap::from([
        ("model".to_string(), model),
        ("agate_table".to_string(), Value::from("agate table")),
        ("dbt_version".to_string(), Value::from("2.0.0")),
        (
            "config".to_string(),
            Value::from_dyn_object(default_mock_config()),
        ),
    ]);

    harness
        .render("{{ bigquery__load_csv_rows(model, agate_table) }}", ctx)
        .expect("seed load macro should render");

    let calls = harness.mock().observed_calls();
    let load_call = calls
        .to("load_dataframe")
        .next()
        .expect("load_dataframe should be called");
    assert_eq!(
        load_call.args.get(3).and_then(Value::as_str),
        Some(SEED_PATH)
    );
}

mod sync_column_schemas {
    use minijinja::value::mutable_map::MutableMap;

    use super::*;
    use crate::macro_test_harness::{assert_executed_contains, executed_sql};

    const SYNC_STRUCT_FIELD: &str = "\
        {% set changes = {\
            'schema_changed': true,\
            'source_not_in_target': [],\
            'target_not_in_source': [],\
            'new_target_types': [{'column_name': 'filters', 'new_type': 'STRUCT<a INT64, b STRING, c BOOL>'}],\
            'source_relation': source,\
        } %}\
        {% do bigquery__sync_column_schemas('sync_all_columns', target, changes) %}";

    fn build_harness() -> MacroTestHarness {
        MacroTestHarness::for_adapter(AdapterType::Bigquery)
            .load_all_macros()
            .with_stub_functions()
            .with_macro(
                "dbt_bigquery",
                "bigquery__alter_column_type",
                "{% macro bigquery__alter_column_type(relation, column_name, new_column_type) %}\
                    {% do adapter.execute('alter_column_type ' ~ column_name ~ ' ' ~ new_column_type) %}\
                {% endmacro %}",
            )
            .build()
            .expect("harness should build")
    }

    fn render(harness: &MacroTestHarness) {
        let relation = |identifier| {
            RelationObject::new(harness.relation(
                "test-db",
                "test_schema",
                identifier,
                Some(RelationType::Table),
            ))
            .into_value()
        };
        let ctx = BTreeMap::from([
            ("source".to_string(), relation("toy__dbt_tmp")),
            ("target".to_string(), relation("toy")),
        ]);
        harness
            .render(SYNC_STRUCT_FIELD, ctx)
            .expect("sync_column_schemas should render");
    }

    #[test]
    fn synced_struct_column_is_not_rebuilt() {
        let harness = build_harness();
        harness.mock().on("sync_struct_columns", |_| {
            let synced = MutableMap::new();
            synced.insert(Value::from("schema_changed"), Value::from(false));
            for key in [
                "source_not_in_target",
                "target_not_in_source",
                "new_target_types",
            ] {
                synced.insert(Value::from(key), Value::from(Vec::<Value>::new()));
            }
            Ok(Value::from_object(synced))
        });

        render(&harness);

        harness
            .mock()
            .observed_calls()
            .assert_called("sync_struct_columns");
        assert_eq!(executed_sql(harness.mock()), Vec::<String>::new());
    }

    #[test]
    fn unsynced_struct_column_is_rebuilt() {
        let harness = build_harness();
        harness
            .mock()
            .on("sync_struct_columns", |_| Ok(Value::from(())));

        render(&harness);

        assert_executed_contains(
            harness.mock(),
            "alter_column_type filters STRUCT<a INT64, b STRING, c BOOL>",
        );
    }
}
