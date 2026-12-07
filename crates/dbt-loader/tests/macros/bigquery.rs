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

fn render_governance_tags(
    relation_type: RelationType,
    column_dict: Value,
) -> dbt_common::FsResult<String> {
    let harness = build_harness();
    harness.mock().on("quote", |args| {
        Ok(Value::from(format!(
            "`{}`",
            args[0].as_str().expect("column name")
        )))
    });
    let relation = harness.relation("test-db", "test_schema", "customers", Some(relation_type));
    let ctx = BTreeMap::from([
        (
            "relation".to_string(),
            RelationObject::new(relation).into_value(),
        ),
        ("column_dict".to_string(), column_dict),
    ]);
    harness.render(
        "{{ bigquery__get_alter_column_data_governance_tags_sql(relation, column_dict) }}",
        ctx,
    )
}

fn column_dict(columns: BTreeMap<&str, Value>) -> Value {
    Value::from_serialize(columns)
}

fn tag_entry(key: &str, value: &str) -> Value {
    Value::from_serialize(BTreeMap::from([("key", key), ("value", value)]))
}

fn tag_list(entries: &[(&str, &str)]) -> Value {
    let items: Vec<BTreeMap<&str, &str>> = entries
        .iter()
        .map(|(k, v)| BTreeMap::from([("key", *k), ("value", *v)]))
        .collect();
    Value::from_serialize(items)
}

#[test]
fn data_governance_tags_empty_when_no_column_declares_tags() {
    let plain = Value::from_serialize(BTreeMap::from([("description", "plain column")]));
    let rendered = render_governance_tags(
        RelationType::Table,
        column_dict(BTreeMap::from([("id", plain)])),
    )
    .expect("columns without data_governance_tags should render empty SQL");
    assert!(rendered.trim().is_empty(), "got unexpected SQL: {rendered}");
}

#[test]
fn data_governance_tags_alter_batches_multiple_columns_and_skips_untagged() {
    // Exercise both single-dict `{key, value}` and canonical list `[{key, value}]` forms.
    let email = Value::from_serialize(BTreeMap::from([
        ("data_type", Value::from("STRING")),
        (
            "data_governance_tags",
            tag_entry("my-project/data_class", "email"),
        ),
    ]));
    let ssn = Value::from_serialize(BTreeMap::from([
        ("data_type", Value::from("STRING")),
        (
            "data_governance_tags",
            tag_list(&[("94408448616/data_class", "ssn")]),
        ),
    ]));
    let plain = Value::from_serialize(BTreeMap::from([(
        "description",
        Value::from("untagged column"),
    )]));

    let rendered = render_governance_tags(
        RelationType::Table,
        column_dict(BTreeMap::from([
            ("email", email),
            ("name", plain),
            ("ssn", ssn),
        ])),
    )
    .expect("governance tag SQL should render");

    let sql = rendered.trim();
    assert!(
        sql.starts_with("alter table "),
        "expected a single ALTER TABLE statement, got: {sql}"
    );
    assert!(
        sql.contains(
            "alter column `email` set options (data_governance_tags=[(\"my-project/data_class\", \"email\")])"
        ),
        "missing email clause, got: {sql}"
    );
    assert!(
        sql.contains(
            "alter column `ssn` set options (data_governance_tags=[(\"94408448616/data_class\", \"ssn\")])"
        ),
        "missing ssn clause, got: {sql}"
    );
    assert!(
        !sql.contains("`name`"),
        "untagged column must not appear in ALTER TABLE, got: {sql}"
    );
}

#[test]
fn data_governance_tags_empty_list_or_map_clears_column_tags() {
    for empty_val in [
        tag_list(&[]),
        Value::from_serialize(BTreeMap::<&str, &str>::new()),
    ] {
        let cleared = Value::from_serialize(BTreeMap::from([("data_governance_tags", empty_val)]));
        let rendered = render_governance_tags(
            RelationType::Table,
            column_dict(BTreeMap::from([("email", cleared)])),
        )
        .expect("empty list or mapping should emit clear clause");
        assert!(
            rendered
                .trim()
                .contains("alter column `email` set options (data_governance_tags=[])"),
            "expected empty tuple array, got: {rendered}"
        );
    }
}

#[test]
fn data_governance_tags_escapes_string_literals() {
    let email = Value::from_serialize(BTreeMap::from([(
        "data_governance_tags",
        tag_list(&[("my-project/data_class", "say \"hi\"\\\nline2\r")]),
    )]));
    // Use an interior newline/CR so leading/trailing whitespace validation passes.
    let email_interior = Value::from_serialize(BTreeMap::from([(
        "data_governance_tags",
        tag_list(&[("my-project/data_class", "say \"hi\"\\\nline2\rline3")]),
    )]));
    let err_trailing = render_governance_tags(
        RelationType::Table,
        column_dict(BTreeMap::from([("email", email)])),
    )
    .expect_err("trailing \\r must fail leading/trailing whitespace validation");
    assert!(err_trailing.to_string().contains("leading or trailing"));

    let rendered = render_governance_tags(
        RelationType::Table,
        column_dict(BTreeMap::from([("email", email_interior)])),
    )
    .expect("escaped tag value should render");
    assert!(
        rendered.contains(r#"("my-project/data_class", "say \"hi\"\\\nline2\rline3")"#),
        "unexpected escaping in SQL: {rendered}"
    );
}

#[test]
fn data_governance_tags_rejects_views_and_materialized_views() {
    let email = Value::from_serialize(BTreeMap::from([(
        "data_governance_tags",
        tag_list(&[("my-project/data_class", "email")]),
    )]));
    for rel_type in [
        RelationType::View,
        RelationType::MaterializedView,
        RelationType::External,
    ] {
        let err = render_governance_tags(
            rel_type,
            column_dict(BTreeMap::from([("email", email.clone())])),
        )
        .expect_err("non-table relation with data_governance_tags must fail");
        assert!(
            err.to_string().contains("only supports on table columns"),
            "unexpected error: {err}"
        );
    }

    // Views with description only remain unaffected.
    let desc_only =
        Value::from_serialize(BTreeMap::from([("description", Value::from("view email"))]));
    let rendered = render_governance_tags(
        RelationType::View,
        column_dict(BTreeMap::from([("email", desc_only)])),
    )
    .expect("view with description only should render empty");
    assert!(rendered.trim().is_empty());
}

#[test]
fn data_governance_tags_rejects_struct_parent_and_skips_nested_dotted_path() {
    for dtype in ["STRUCT<email STRING>", "ARRAY<STRUCT <email STRING>>"] {
        let struct_col = Value::from_serialize(BTreeMap::from([
            ("data_type", Value::from(dtype)),
            (
                "data_governance_tags",
                tag_list(&[("my-project/data_class", "pii")]),
            ),
        ]));
        let err_struct = render_governance_tags(
            RelationType::Table,
            column_dict(BTreeMap::from([("profile", struct_col)])),
        )
        .expect_err("STRUCT parent column must fail");
        assert!(
            err_struct.to_string().contains("RECORD/STRUCT"),
            "unexpected error for dtype {dtype}: {err_struct}"
        );
    }

    let nested_col = Value::from_serialize(BTreeMap::from([
        ("data_type", Value::from("STRING")),
        (
            "data_governance_tags",
            tag_list(&[("my-project/data_class", "email")]),
        ),
    ]));
    let rendered = render_governance_tags(
        RelationType::Table,
        column_dict(BTreeMap::from([("profile.email", nested_col)])),
    )
    .expect("nested dotted field path is left to CREATE TABLE");
    assert!(rendered.trim().is_empty(), "got unexpected SQL: {rendered}");

    // Even though ALTER COLUMN skips dotted paths, invalid keys/values and policy_tags
    // conflicts on nested fields must still fail upfront.
    let bad_nested_key = Value::from_serialize(BTreeMap::from([(
        "data_governance_tags",
        tag_list(&[("no_slash", "email")]),
    )]));
    let err_nested_key = render_governance_tags(
        RelationType::Table,
        column_dict(BTreeMap::from([("profile.email", bad_nested_key)])),
    )
    .expect_err("invalid tag key on nested column must still fail");
    assert!(
        err_nested_key
            .to_string()
            .contains("expected '<parent_id>/<tag_key>'"),
        "unexpected error: {err_nested_key}"
    );

    let bad_nested_both = Value::from_serialize(BTreeMap::from([
        (
            "policy_tags",
            Value::from_serialize(vec!["projects/p/locations/us/taxonomies/1/policyTags/2"]),
        ),
        (
            "data_governance_tags",
            tag_list(&[("my-project/data_class", "email")]),
        ),
    ]));
    let err_nested_both = render_governance_tags(
        RelationType::Table,
        column_dict(BTreeMap::from([("profile.email", bad_nested_both)])),
    )
    .expect_err("policy_tags + data_governance_tags on nested column must still fail");
    assert!(
        err_nested_both
            .to_string()
            .contains("cannot specify both `policy_tags` and `data_governance_tags`"),
        "unexpected error: {err_nested_both}"
    );
}

#[test]
fn data_governance_tags_persist_docs_warns_nested_without_enforced_contract() {
    for contract_val in [
        Value::from_serialize(BTreeMap::from([(
            "enforced".to_string(),
            Value::from(false),
        )])),
        Value::from(()),
    ] {
        let exceptions = Arc::new(MockJinjaObject::new());
        exceptions.on("warn", |_| Ok(Value::UNDEFINED));

        let harness = MacroTestHarness::for_adapter(AdapterType::Bigquery)
            .load_all_macros()
            .with_stub_functions()
            .with_global("exceptions", Value::from_dyn_object(exceptions.clone()))
            .build()
            .expect("harness should build");

        let config = Arc::new(MockJinjaObject::new());
        config.on("persist_relation_docs", |_| Ok(Value::from(false)));
        config.on("persist_column_docs", |_| Ok(Value::from(true)));
        let contract_ret = contract_val.clone();
        config.on("get", move |args| {
            let key = args.first().and_then(|v| v.as_str());
            match key {
                Some("contract") => Ok(contract_ret.clone()),
                _ => Ok(args.get(1).cloned().unwrap_or(Value::UNDEFINED)),
            }
        });

        harness.mock().on("get_columns_in_relation", |_| {
            Ok(Value::from(vec![mock_bq_column(&[
                "email",
                "profile.work_email",
            ])]))
        });
        harness.mock().on("quote", |args| {
            Ok(Value::from(format!(
                "`{}`",
                args[0].as_str().expect("column name")
            )))
        });
        harness
            .mock()
            .on("update_columns", |_| Ok(Value::UNDEFINED));
        harness.mock().on("execute", |_| {
            Ok(Value::from_serialize(("SUCCESS", Vec::<Value>::new())))
        });

        let model = Value::from_serialize(BTreeMap::from([(
            "columns",
            column_dict(BTreeMap::from([
                (
                    "email",
                    Value::from_serialize(BTreeMap::from([(
                        "data_governance_tags",
                        tag_list(&[("my-project/data_class", "email")]),
                    )])),
                ),
                (
                    "profile.work_email",
                    Value::from_serialize(BTreeMap::from([(
                        "data_governance_tags",
                        tag_list(&[("my-project/data_class", "work")]),
                    )])),
                ),
            ])),
        )]));
        let relation = harness.relation(
            "test-db",
            "test_schema",
            "customers",
            Some(RelationType::Table),
        );
        let ctx = BTreeMap::from([
            (
                "relation".to_string(),
                RelationObject::new(relation).into_value(),
            ),
            ("model".to_string(), model),
            ("config".to_string(), Value::from_dyn_object(config)),
            ("dbt_version".to_string(), Value::from("2.0.0")),
            ("execute".to_string(), Value::from(true)),
        ]);

        harness
            .render(
                "{{ bigquery__persist_docs(relation, model, false, true) }}",
                ctx,
            )
            .expect("persist_docs with nested tags and no contract should warn");

        let exception_calls = exceptions.observed_calls();
        let warnings: Vec<_> = exception_calls.to("warn").collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let message = warnings[0].args[0].to_string();
        assert!(
            message.contains("profile.work_email")
                && message.contains("nested STRUCT field require an enforced contract"),
            "unexpected warning: {message}"
        );

        let sql = crate::macro_test_harness::executed_sql(harness.mock())
            .into_iter()
            .collect::<String>();
        assert!(
            sql.contains("alter column `email` set options (data_governance_tags="),
            "top-level ALTER tags should still run, got: {sql}"
        );
        assert!(
            !sql.contains("profile.work_email"),
            "nested column must not appear in ALTER DDL, got: {sql}"
        );
    }
}

#[test]
fn data_governance_tags_persist_docs_contract_enforced_table_rebuild_vs_incremental() {
    for (table_rebuilt, expr) in [
        (
            true,
            "{{ bigquery__persist_docs(relation, model, false, true) }}",
        ),
        (
            false,
            "{{ bigquery__persist_docs_impl(relation, model, false, true, false) }}",
        ),
    ] {
        let exceptions = Arc::new(MockJinjaObject::new());
        exceptions.on("warn", |_| Ok(Value::UNDEFINED));

        let harness = MacroTestHarness::for_adapter(AdapterType::Bigquery)
            .load_all_macros()
            .with_stub_functions()
            .with_global("exceptions", Value::from_dyn_object(exceptions.clone()))
            .build()
            .expect("harness should build");

        let config = Arc::new(MockJinjaObject::new());
        config.on("persist_relation_docs", |_| Ok(Value::from(false)));
        config.on("persist_column_docs", |_| Ok(Value::from(true)));
        config.on("get", |args| {
            let key = args.first().and_then(|v| v.as_str());
            match key {
                Some("contract") => Ok(Value::from_serialize(BTreeMap::from([(
                    "enforced".to_string(),
                    Value::from(true),
                )]))),
                _ => Ok(args.get(1).cloned().unwrap_or(Value::UNDEFINED)),
            }
        });

        harness.mock().on("get_columns_in_relation", |_| {
            Ok(Value::from(vec![mock_bq_column(&[
                "profile.work_email",
                "profile.old_email",
            ])]))
        });
        harness
            .mock()
            .on("update_columns", |_| Ok(Value::UNDEFINED));
        harness.mock().on("execute", |_| {
            Ok(Value::from_serialize(("SUCCESS", Vec::<Value>::new())))
        });

        let model = Value::from_serialize(BTreeMap::from([(
            "columns",
            column_dict(BTreeMap::from([
                (
                    "profile.work_email",
                    Value::from_serialize(BTreeMap::from([(
                        "data_governance_tags",
                        tag_list(&[("my-project/data_class", "work")]),
                    )])),
                ),
                (
                    "profile.old_email",
                    Value::from_serialize(BTreeMap::from([(
                        "data_governance_tags",
                        tag_list(&[]),
                    )])),
                ),
            ])),
        )]));
        let relation = harness.relation(
            "test-db",
            "test_schema",
            "customers",
            Some(RelationType::Table),
        );
        let ctx = BTreeMap::from([
            (
                "relation".to_string(),
                RelationObject::new(relation).into_value(),
            ),
            ("model".to_string(), model),
            ("config".to_string(), Value::from_dyn_object(config)),
            ("dbt_version".to_string(), Value::from("2.0.0")),
            ("execute".to_string(), Value::from(true)),
        ]);

        harness
            .render(expr, ctx)
            .expect("persist_docs should succeed");

        let exception_calls = exceptions.observed_calls();
        let warnings: Vec<String> = exception_calls
            .to("warn")
            .map(|c| c.args[0].to_string())
            .collect();
        if table_rebuilt {
            assert!(
                warnings.is_empty(),
                "contracted table rebuild already applied/cleared nested tags; expected 0 warnings, got: {warnings:?}"
            );
        } else {
            assert_eq!(
                warnings.len(),
                2,
                "expected 2 warnings on incremental update, got: {warnings:?}"
            );
            assert!(
                warnings
                    .iter()
                    .any(|m| { m.contains("profile.work_email") && m.contains("incremental run") }),
                "expected incremental nested tag warning, got: {warnings:?}"
            );
            assert!(
                warnings.iter().any(|m| {
                    m.contains("profile.old_email") && m.contains("clearing `data_governance_tags`")
                }),
                "expected nested clear warning, got: {warnings:?}"
            );
        }
        harness.mock().observed_calls().assert_not_called("execute");
    }
}

#[test]
fn data_governance_tags_persist_docs_view_nested_clear_no_warn() {
    let exceptions = Arc::new(MockJinjaObject::new());
    exceptions.on("warn", |_| Ok(Value::UNDEFINED));

    let harness = MacroTestHarness::for_adapter(AdapterType::Bigquery)
        .load_all_macros()
        .with_stub_functions()
        .with_global("exceptions", Value::from_dyn_object(exceptions.clone()))
        .build()
        .expect("harness should build");

    let config = Arc::new(MockJinjaObject::new());
    config.on("persist_relation_docs", |_| Ok(Value::from(false)));
    config.on("persist_column_docs", |_| Ok(Value::from(true)));

    harness.mock().on("get_columns_in_relation", |_| {
        Ok(Value::from(vec![mock_bq_column(&["profile.old_email"])]))
    });
    harness
        .mock()
        .on("update_columns", |_| Ok(Value::UNDEFINED));

    let model = Value::from_serialize(BTreeMap::from([(
        "columns",
        column_dict(BTreeMap::from([(
            "profile.old_email",
            Value::from_serialize(BTreeMap::from([("data_governance_tags", tag_list(&[]))])),
        )])),
    )]));
    let relation = harness.relation(
        "test-db",
        "test_schema",
        "customers_view",
        Some(RelationType::View),
    );
    let ctx = BTreeMap::from([
        (
            "relation".to_string(),
            RelationObject::new(relation).into_value(),
        ),
        ("model".to_string(), model),
        ("config".to_string(), Value::from_dyn_object(config)),
        ("dbt_version".to_string(), Value::from("2.0.0")),
        ("execute".to_string(), Value::from(true)),
    ]);

    harness
        .render(
            "{{ bigquery__persist_docs(relation, model, false, true) }}",
            ctx,
        )
        .expect("view with empty nested clear should succeed cleanly");

    let exception_calls = exceptions.observed_calls();
    assert_eq!(exception_calls.to("warn").count(), 0);
    harness.mock().observed_calls().assert_not_called("execute");
}

#[test]
fn data_governance_tags_create_table_as_omits_tags_on_temporary_table() {
    for temporary in [false, true] {
        let dbt_ns = Arc::new(MockJinjaObject::new());
        dbt_ns.on("default__get_empty_schema_sql", |_| {
            Ok(Value::from("select cast(null as string) as email"))
        });

        let harness = MacroTestHarness::for_adapter(AdapterType::Bigquery)
            .load_all_macros()
            .with_stub_functions()
            .with_global("dbt", Value::from_dyn_object(dbt_ns))
            .build()
            .expect("harness should build");

        let model = Value::from_serialize(BTreeMap::from([
            ("resource_type", Value::from("model")),
            ("constraints", Value::from(Vec::<Value>::new())),
            (
                "columns",
                column_dict(BTreeMap::from([
                    (
                        "email",
                        Value::from_serialize(BTreeMap::from([
                            ("name", Value::from("email")),
                            ("data_type", Value::from("STRING")),
                            (
                                "data_governance_tags",
                                tag_list(&[("my-project/data_class", "email")]),
                            ),
                        ])),
                    ),
                    (
                        "profile.ssn",
                        Value::from_serialize(BTreeMap::from([
                            ("name", Value::from("profile.ssn")),
                            ("data_type", Value::from("STRING")),
                            (
                                "data_governance_tags",
                                tag_list(&[("my-project/data_class", "ssn")]),
                            ),
                        ])),
                    ),
                ])),
            ),
        ]));

        let config = Arc::new(MockJinjaObject::new());
        config.set_attr("model", model.clone());
        config.on("get", |args| {
            let key = args.first().and_then(|v| v.as_str());
            let default = args.get(1).cloned().unwrap_or(Value::UNDEFINED);
            match key {
                Some("contract") => Ok(Value::from_serialize(BTreeMap::from([(
                    "enforced".to_string(),
                    Value::from(true),
                )]))),
                _ => Ok(default),
            }
        });

        let mock = harness.mock();
        mock.on("parse_partition_by", |_| Ok(Value::from(())));
        mock.on("build_catalog_relation", |_| {
            Ok(Value::from_serialize(BTreeMap::from([(
                "table_format",
                "default",
            )])))
        });
        mock.on("get_table_options", |_| {
            Ok(Value::from(BTreeMap::<String, Value>::new()))
        });
        mock.on("get_column_schema_from_query", |_| {
            Ok(Value::from_serialize(vec![BTreeMap::from([
                ("name", "email"),
                ("column", "email"),
                ("dtype", "STRING"),
                ("data_type", "STRING"),
            ])]))
        });
        mock.on("nest_column_data_types", |args| {
            Ok(args.first().cloned().unwrap_or(Value::UNDEFINED))
        });
        mock.on("get_struct_select_expression", |args| {
            Ok(args.first().cloned().unwrap_or(Value::UNDEFINED))
        });
        mock.on("render_raw_model_constraints", |_| {
            Ok(Value::from(Vec::<Value>::new()))
        });
        mock.on("render_raw_columns_constraints", |args| {
            let raw_cols = args
                .first()
                .and_then(|v| v.get_attr("raw_columns").ok())
                .expect("raw_columns kwarg");
            let mut rendered = Vec::new();
            for col_name in ["email", "profile.ssn"] {
                let col = raw_cols
                    .get_item(&Value::from(col_name))
                    .expect("column should exist");
                let dtype = col
                    .get_item(&Value::from("data_type"))
                    .expect("data_type should be preserved");
                let has_dgt = col
                    .get_item(&Value::from("data_governance_tags"))
                    .map(|v| !v.is_undefined() && !v.is_none())
                    .unwrap_or(false);
                if has_dgt {
                    rendered.push(Value::from(format!("{col_name} {dtype} WITH_DGT")));
                } else {
                    rendered.push(Value::from(format!("{col_name} {dtype} NO_DGT")));
                }
            }
            Ok(Value::from(rendered))
        });
        let relation = harness.relation(
            "test-db",
            "test_schema",
            if temporary {
                "customers__dbt_tmp"
            } else {
                "customers"
            },
            Some(RelationType::Table),
        );
        let ctx = BTreeMap::from([
            (
                "relation".to_string(),
                RelationObject::new(relation).into_value(),
            ),
            ("temporary".to_string(), Value::from(temporary)),
            ("model".to_string(), model),
            ("config".to_string(), Value::from_dyn_object(config)),
            ("dbt_version".to_string(), Value::from("2.0.0")),
            ("execute".to_string(), Value::from(true)),
        ]);

        let sql = harness
            .render(
                "{{ bigquery__create_table_as(temporary, relation, 'select 1 as email') }}",
                ctx,
            )
            .expect("create_table_as should render");

        if temporary {
            assert!(
                sql.contains("email STRING NO_DGT") && sql.contains("profile.ssn STRING NO_DGT"),
                "temporary table must omit data_governance_tags, got: {sql}"
            );
            assert!(
                !sql.contains("WITH_DGT"),
                "temporary table must not attach data_governance_tags, got: {sql}"
            );
        } else {
            assert!(
                sql.contains("email STRING WITH_DGT")
                    && sql.contains("profile.ssn STRING WITH_DGT"),
                "permanent table must keep data_governance_tags, got: {sql}"
            );
        }
    }
}

#[test]
fn data_governance_tags_rejects_mutual_exclusivity_with_policy_tags() {
    let col = Value::from_serialize(BTreeMap::from([
        (
            "policy_tags",
            Value::from_serialize(vec!["projects/p/locations/us/taxonomies/1/policyTags/2"]),
        ),
        (
            "data_governance_tags",
            tag_list(&[("my-project/data_class", "email")]),
        ),
    ]));
    let err = render_governance_tags(
        RelationType::Table,
        column_dict(BTreeMap::from([("email", col)])),
    )
    .expect_err("policy_tags combined with data_governance_tags must fail");
    assert!(
        err.to_string()
            .contains("cannot specify both `policy_tags` and `data_governance_tags`"),
        "unexpected error: {err}"
    );

    // Non-BigQuery mapping-valued policy_tags must NOT trigger false positives.
    let map_pt_col = Value::from_serialize(BTreeMap::from([
        (
            "policy_tags",
            Value::from_serialize(vec![BTreeMap::from([("masking_policy", "mask_email")])]),
        ),
        (
            "data_governance_tags",
            tag_list(&[("my-project/data_class", "email")]),
        ),
    ]));
    let ok = render_governance_tags(
        RelationType::Table,
        column_dict(BTreeMap::from([("email", map_pt_col)])),
    )
    .expect("mapping-valued policy_tags must be ignored");
    assert!(ok.contains(r#"("my-project/data_class", "email")"#));
}

#[test]
fn data_governance_tags_forwards_multi_entry_list_without_truncation() {
    let col = Value::from_serialize(BTreeMap::from([(
        "data_governance_tags",
        tag_list(&[
            ("my-project/data_class", "email"),
            ("my-project/domain", "marketing"),
        ]),
    )]));
    let rendered = render_governance_tags(
        RelationType::Table,
        column_dict(BTreeMap::from([("email", col)])),
    )
    .expect("multi-entry tag list must forward all entries");
    assert!(rendered.contains(r#"("my-project/data_class", "email")"#));
    assert!(rendered.contains(r#"("my-project/domain", "marketing")"#));
}

#[test]
fn data_governance_tags_rejects_invalid_keys_values_shapes_and_duplicates() {
    let invalid_cases = [
        ("my-project", "email", "expected '<parent_id>/<tag_key>'"),
        ("a/b/c", "email", "expected '<parent_id>/<tag_key>'"),
        ("/key", "email", "expected '<parent_id>/<tag_key>'"),
        ("proj/", "email", "expected '<parent_id>/<tag_key>'"),
        ("my proj/key", "email", "with no whitespace"),
        ("my\u{00a0}proj/key", "email", "with no whitespace"),
        ("my-project/key", "", "non-empty tag value short name"),
        ("my-project/key", "   ", "non-empty tag value short name"),
        (
            "my-project/key",
            " email ",
            "leading or trailing whitespace",
        ),
        ("my-project/key", "pii/email", "leaf tag value short name"),
    ];
    for (key, value, expected) in invalid_cases {
        let col = Value::from_serialize(BTreeMap::from([(
            "data_governance_tags",
            tag_list(&[(key, value)]),
        )]));
        let err = render_governance_tags(
            RelationType::Table,
            column_dict(BTreeMap::from([("email", col)])),
        )
        .expect_err("invalid tag entry must fail");
        assert!(
            err.to_string().contains(expected),
            "case ({key:?}, {value:?}) gave unexpected error: {err}"
        );
    }

    // Scalar top-level value rejected
    let bad_scalar = Value::from_serialize(BTreeMap::from([(
        "data_governance_tags",
        Value::from("my-project/data_class"),
    )]));
    let err_scalar = render_governance_tags(
        RelationType::Table,
        column_dict(BTreeMap::from([("email", bad_scalar)])),
    )
    .expect_err("scalar data_governance_tags must fail");
    assert!(
        err_scalar.to_string().contains("expected a {'key':"),
        "unexpected error: {err_scalar}"
    );

    // Malformed entries: non-mapping list element, missing key/value, extra key, arbitrary map
    let bad_entries = [
        Value::from_serialize(vec!["my-project/data_class"]),
        Value::from_serialize(BTreeMap::from([("key", "my-project/data_class")])),
        Value::from_serialize(BTreeMap::from([("value", "email")])),
        Value::from_serialize(BTreeMap::from([
            ("key", "my-project/data_class"),
            ("value", "email"),
            ("extra", "nope"),
        ])),
        Value::from_serialize(BTreeMap::from([("my-project/data_class", "email")])),
    ];
    for bad in bad_entries {
        let col = Value::from_serialize(BTreeMap::from([("data_governance_tags", bad)]));
        let err = render_governance_tags(
            RelationType::Table,
            column_dict(BTreeMap::from([("email", col)])),
        )
        .expect_err("malformed entry must fail");
        assert!(
            err.to_string()
                .contains("expected a mapping with exact keys 'key' and 'value'"),
            "unexpected error: {err}"
        );
    }

    // Duplicate tag keys in a list must be rejected
    let dup_col = Value::from_serialize(BTreeMap::from([(
        "data_governance_tags",
        tag_list(&[
            ("my-project/data_class", "email"),
            ("my-project/data_class", "ssn"),
        ]),
    )]));
    let err_dup = render_governance_tags(
        RelationType::Table,
        column_dict(BTreeMap::from([("email", dup_col)])),
    )
    .expect_err("duplicate tag keys in list must fail");
    assert!(
        err_dup
            .to_string()
            .contains("Duplicate `data_governance_tags` key 'my-project/data_class'"),
        "unexpected error: {err_dup}"
    );
}

fn mock_bq_column(flat_names: &[&'static str]) -> Value {
    let col = Arc::new(MockJinjaObject::new());
    let flat_vals: Vec<Value> = flat_names
        .iter()
        .map(|name| Value::from_serialize(BTreeMap::from([("name", *name)])))
        .collect();
    col.on("flatten", move |_| Ok(Value::from(flat_vals.clone())));
    Value::from_dyn_object(col)
}

#[test]
fn data_governance_tags_persist_docs_rejects_struct_parent_without_yaml_data_type() {
    let harness = build_harness();
    let config = Arc::new(MockJinjaObject::new());
    config.on("persist_relation_docs", |_| Ok(Value::from(false)));
    config.on("persist_column_docs", |_| Ok(Value::from(true)));
    harness.mock().on("get_columns_in_relation", |_| {
        Ok(Value::from(vec![
            mock_bq_column(&["email"]),
            mock_bq_column(&["profile.work_email", "profile.identity.ssn"]),
        ]))
    });
    harness.mock().on("quote", |args| {
        Ok(Value::from(format!(
            "`{}`",
            args[0].as_str().expect("column name")
        )))
    });
    harness
        .mock()
        .on("update_columns", |_| Ok(Value::UNDEFINED));

    let model = Value::from_serialize(BTreeMap::from([(
        "columns",
        column_dict(BTreeMap::from([
            // No `data_type` declared in schema.yml — must still be rejected as RECORD/STRUCT!
            (
                "profile",
                Value::from_serialize(BTreeMap::from([(
                    "data_governance_tags",
                    tag_list(&[("my-project/data_class", "pii")]),
                )])),
            ),
            (
                "email",
                Value::from_serialize(BTreeMap::from([("description", Value::from("Email"))])),
            ),
        ])),
    )]));
    let relation = harness.relation(
        "test-db",
        "test_schema",
        "customers",
        Some(RelationType::Table),
    );
    let ctx = BTreeMap::from([
        (
            "relation".to_string(),
            RelationObject::new(relation).into_value(),
        ),
        ("model".to_string(), model),
        ("config".to_string(), Value::from_dyn_object(config)),
        ("dbt_version".to_string(), Value::from("2.0.0")),
    ]);

    let err = harness
        .render(
            "{{ bigquery__persist_docs(relation, model, false, true) }}",
            ctx,
        )
        .expect_err("uncontracted STRUCT parent with DGT must fail before mutation");
    assert!(
        err.to_string().contains("RECORD/STRUCT"),
        "unexpected error: {err}"
    );
    harness
        .mock()
        .observed_calls()
        .assert_not_called("update_columns");
    harness.mock().observed_calls().assert_not_called("execute");
}

#[test]
fn data_governance_tags_persist_docs_clears_before_policy_tags_on_rollback() {
    use std::sync::Mutex;

    let order: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let harness = build_harness();
    let config = Arc::new(MockJinjaObject::new());
    config.on("persist_relation_docs", |_| Ok(Value::from(false)));
    config.on("persist_column_docs", |_| Ok(Value::from(true)));
    harness.mock().on("get_columns_in_relation", |_| {
        Ok(Value::from(vec![
            mock_bq_column(&["ssn"]),
            mock_bq_column(&["email"]),
        ]))
    });
    harness.mock().on("quote", |args| {
        Ok(Value::from(format!(
            "`{}`",
            args[0].as_str().expect("column name")
        )))
    });
    let order_uc = order.clone();
    harness.mock().on("update_columns", move |_| {
        order_uc.lock().unwrap().push("update_columns".to_string());
        Ok(Value::UNDEFINED)
    });
    let order_exec = order.clone();
    harness.mock().on("execute", move |args| {
        let sql = args
            .first()
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        order_exec.lock().unwrap().push(format!("execute:{sql}"));
        Ok(Value::from_serialize(("SUCCESS", Vec::<Value>::new())))
    });

    let model = Value::from_serialize(BTreeMap::from([(
        "columns",
        column_dict(BTreeMap::from([
            // Rollback column: clear DGT before attaching legacy policy_tags.
            (
                "ssn",
                Value::from_serialize(BTreeMap::from([
                    (
                        "policy_tags",
                        Value::from_serialize(vec![
                            "projects/p/locations/us/taxonomies/1/policyTags/2",
                        ]),
                    ),
                    ("data_governance_tags", tag_list(&[])),
                ])),
            ),
            // Sibling column updated via post-update DDL.
            (
                "email",
                Value::from_serialize(BTreeMap::from([(
                    "data_governance_tags",
                    tag_list(&[("my-project/data_class", "email")]),
                )])),
            ),
        ])),
    )]));
    let relation = harness.relation(
        "test-db",
        "test_schema",
        "customers",
        Some(RelationType::Table),
    );
    let ctx = BTreeMap::from([
        (
            "relation".to_string(),
            RelationObject::new(relation).into_value(),
        ),
        ("model".to_string(), model),
        ("config".to_string(), Value::from_dyn_object(config)),
        ("dbt_version".to_string(), Value::from("2.0.0")),
        ("execute".to_string(), Value::from(true)),
    ]);

    harness
        .render(
            "{{ bigquery__persist_docs(relation, model, false, true) }}",
            ctx,
        )
        .expect("rollback persist_docs should succeed");

    let recorded = order.lock().unwrap();
    assert_eq!(
        recorded.len(),
        3,
        "expected clear -> update_columns -> set, got: {recorded:?}"
    );
    assert!(
        recorded[0].contains("alter column `ssn` set options (data_governance_tags=[])"),
        "expected pre-clear first, got: {:?}",
        recorded[0]
    );
    assert_eq!(recorded[1], "update_columns");
    assert!(
        recorded[2].contains(
            r#"alter column `email` set options (data_governance_tags=[("my-project/data_class", "email")])"#
        ),
        "expected post-set last, got: {:?}",
        recorded[2]
    );
}

#[test]
fn data_governance_tags_persist_docs_skips_ddl_under_dbt_1x() {
    let harness = build_harness();
    let config = Arc::new(MockJinjaObject::new());
    config.on("persist_relation_docs", |_| Ok(Value::from(false)));
    config.on("persist_column_docs", |_| Ok(Value::from(true)));
    harness.mock().on("get_columns_in_relation", |_| {
        Ok(Value::from(vec![mock_bq_column(&["email"])]))
    });
    harness
        .mock()
        .on("update_columns", |_| Ok(Value::UNDEFINED));

    let model = Value::from_serialize(BTreeMap::from([(
        "columns",
        column_dict(BTreeMap::from([(
            "email",
            Value::from_serialize(BTreeMap::from([(
                "data_governance_tags",
                tag_list(&[("my-project/data_class", "email")]),
            )])),
        )])),
    )]));
    let relation = harness.relation(
        "test-db",
        "test_schema",
        "customers",
        Some(RelationType::Table),
    );
    let ctx = BTreeMap::from([
        (
            "relation".to_string(),
            RelationObject::new(relation).into_value(),
        ),
        ("model".to_string(), model),
        ("config".to_string(), Value::from_dyn_object(config)),
        ("dbt_version".to_string(), Value::from("1.13.0")),
        ("execute".to_string(), Value::from(true)),
    ]);

    harness
        .render(
            "{{ bigquery__persist_docs(relation, model, false, true) }}",
            ctx,
        )
        .expect("dbt 1.x path should only invoke adapter.update_columns");

    harness
        .mock()
        .observed_calls()
        .assert_called("update_columns");
    harness.mock().observed_calls().assert_not_called("execute");
}

#[test]
fn data_governance_tags_allows_bare_mapping_policy_tags() {
    let bare_map_pt_col = Value::from_serialize(BTreeMap::from([
        (
            "policy_tags",
            Value::from_serialize(BTreeMap::from([("masking_policy", "mask_email")])),
        ),
        (
            "data_governance_tags",
            tag_list(&[("my-project/data_class", "email")]),
        ),
    ]));
    let ok = render_governance_tags(
        RelationType::Table,
        column_dict(BTreeMap::from([("email", bare_map_pt_col)])),
    )
    .expect("bare mapping-valued policy_tags must be ignored");
    assert!(ok.contains(r#"("my-project/data_class", "email")"#));
}

#[test]
fn data_governance_tags_persist_docs_explicit_clear_only_skips_update_columns() {
    for empty_val in [
        tag_list(&[]),
        Value::from_serialize(BTreeMap::<&str, &str>::new()),
    ] {
        let harness = build_harness();
        let config = Arc::new(MockJinjaObject::new());
        config.on("persist_relation_docs", |_| Ok(Value::from(false)));
        config.on("persist_column_docs", |_| Ok(Value::from(true)));
        harness.mock().on("get_columns_in_relation", |_| {
            Ok(Value::from(vec![mock_bq_column(&["email"])]))
        });
        harness.mock().on("quote", |args| {
            Ok(Value::from(format!(
                "`{}`",
                args[0].as_str().expect("column name")
            )))
        });
        harness
            .mock()
            .on("update_columns", |_| Ok(Value::UNDEFINED));
        harness.mock().on("execute", |_| {
            Ok(Value::from_serialize(("SUCCESS", Vec::<Value>::new())))
        });

        // Simulates DbtColumn with omitted description (serialized as "") and explicit clear `[]`/`{}`.
        let model = Value::from_serialize(BTreeMap::from([(
            "columns",
            column_dict(BTreeMap::from([(
                "email",
                Value::from_serialize(BTreeMap::from([
                    ("description", Value::from("")),
                    ("data_governance_tags", empty_val),
                ])),
            )])),
        )]));
        let relation = harness.relation(
            "test-db",
            "test_schema",
            "customers",
            Some(RelationType::Table),
        );
        let ctx = BTreeMap::from([
            (
                "relation".to_string(),
                RelationObject::new(relation).into_value(),
            ),
            ("model".to_string(), model),
            ("config".to_string(), Value::from_dyn_object(config)),
            ("dbt_version".to_string(), Value::from("2.0.0")),
            ("execute".to_string(), Value::from(true)),
        ]);

        harness
            .render(
                "{{ bigquery__persist_docs(relation, model, false, true) }}",
                ctx,
            )
            .expect("explicit clear-only persist_docs should succeed");

        // Must NOT call update_columns (would clobber existing BQ description with "").
        harness
            .mock()
            .observed_calls()
            .assert_not_called("update_columns");
        let calls = harness.mock().observed_calls();
        let exec_call = calls
            .to("execute")
            .next()
            .expect("ALTER TABLE clear DDL should execute");
        assert!(
            exec_call
                .args
                .first()
                .and_then(Value::as_str)
                .unwrap_or_default()
                .contains("alter column `email` set options (data_governance_tags=[])")
        );
    }
}

#[test]
fn data_governance_tags_persist_docs_python_model_warns_even_with_contract() {
    let exceptions = Arc::new(MockJinjaObject::new());
    exceptions.on("warn", |_| Ok(Value::UNDEFINED));

    let harness = MacroTestHarness::for_adapter(AdapterType::Bigquery)
        .load_all_macros()
        .with_stub_functions()
        .with_global("exceptions", Value::from_dyn_object(exceptions.clone()))
        .build()
        .expect("harness should build");

    let config = Arc::new(MockJinjaObject::new());
    config.on("persist_relation_docs", |_| Ok(Value::from(false)));
    config.on("persist_column_docs", |_| Ok(Value::from(true)));
    config.on("get", |args| {
        let key = args.first().and_then(|v| v.as_str());
        match key {
            Some("contract") => Ok(Value::from_serialize(BTreeMap::from([(
                "enforced".to_string(),
                Value::from(true),
            )]))),
            _ => Ok(args.get(1).cloned().unwrap_or(Value::UNDEFINED)),
        }
    });

    harness.mock().on("get_columns_in_relation", |_| {
        Ok(Value::from(vec![mock_bq_column(&["profile.work_email"])]))
    });
    harness
        .mock()
        .on("update_columns", |_| Ok(Value::UNDEFINED));
    harness.mock().on("execute", |_| {
        Ok(Value::from_serialize(("SUCCESS", Vec::<Value>::new())))
    });

    let model = Value::from_serialize(BTreeMap::from([
        ("language", Value::from("python")),
        (
            "columns",
            column_dict(BTreeMap::from([(
                "profile.work_email",
                Value::from_serialize(BTreeMap::from([(
                    "data_governance_tags",
                    tag_list(&[("my-project/data_class", "work")]),
                )])),
            )])),
        ),
    ]));
    let relation = harness.relation(
        "test-db",
        "test_schema",
        "py_customers",
        Some(RelationType::Table),
    );
    let ctx = BTreeMap::from([
        (
            "relation".to_string(),
            RelationObject::new(relation).into_value(),
        ),
        ("model".to_string(), model),
        ("config".to_string(), Value::from_dyn_object(config)),
        ("dbt_version".to_string(), Value::from("2.0.0")),
        ("execute".to_string(), Value::from(true)),
    ]);

    harness
        .render(
            "{{ bigquery__persist_docs(relation, model, false, true) }}",
            ctx,
        )
        .expect("python model persist_docs should succeed with warning");

    let exception_calls = exceptions.observed_calls();
    let warnings: Vec<String> = exception_calls
        .to("warn")
        .map(|c| c.args[0].to_string())
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("profile.work_email") && warnings[0].contains("Python models"),
        "expected Python nested DGT warning, got: {:?}",
        warnings[0]
    );
}

#[test]
fn data_governance_tags_rejects_views_mvs_external_even_without_persist_docs() {
    let tagged_model = Value::from_serialize(BTreeMap::from([(
        "columns",
        column_dict(BTreeMap::from([(
            "email",
            Value::from_serialize(BTreeMap::from([(
                "data_governance_tags",
                tag_list(&[("my-project/data_class", "email")]),
            )])),
        )])),
    )]));
    let cleared_model = Value::from_serialize(BTreeMap::from([(
        "columns",
        column_dict(BTreeMap::from([(
            "email",
            Value::from_serialize(BTreeMap::from([("data_governance_tags", tag_list(&[]))])),
        )])),
    )]));

    // 1. bigquery__create_view_as rejects non-empty DGT even with persist_docs.columns=false
    //    and handles missing/none contract safely; empty [] clear succeeds.
    for (model, should_err) in [(tagged_model.clone(), true), (cleared_model.clone(), false)] {
        let harness = build_harness();
        let config = Arc::new(MockJinjaObject::new());
        config.on("get", |args| {
            Ok(args.get(1).cloned().unwrap_or(Value::UNDEFINED))
        });
        harness.mock().on("get_view_options", |_| {
            Ok(Value::from(BTreeMap::<String, Value>::new()))
        });

        let relation = harness.relation(
            "test-db",
            "test_schema",
            "v_customers",
            Some(RelationType::View),
        );
        let ctx = BTreeMap::from([
            (
                "relation".to_string(),
                RelationObject::new(relation).into_value(),
            ),
            ("model".to_string(), model),
            ("config".to_string(), Value::from_dyn_object(config)),
            ("dbt_version".to_string(), Value::from("2.0.0")),
        ]);
        let res = harness.render(
            "{{ bigquery__create_view_as(relation, 'select 1 as email') }}",
            ctx,
        );
        if should_err {
            let err = res.expect_err("view with DGT must fail even without persist_docs");
            assert!(
                err.to_string().contains("only supports on table columns"),
                "unexpected error: {err}"
            );
        } else {
            let sql = res.expect("view with empty clear [] must succeed");
            assert!(sql.contains("create or replace view"), "got: {sql}");
        }
    }

    // 2. bigquery__persist_docs rejects non-empty DGT on View, MaterializedView, External
    //    even when persist_column_docs() returns false; empty [] clear succeeds.
    for rel_type in [
        RelationType::View,
        RelationType::MaterializedView,
        RelationType::External,
    ] {
        for (model, should_err) in [(tagged_model.clone(), true), (cleared_model.clone(), false)] {
            let harness = build_harness();
            let config = Arc::new(MockJinjaObject::new());
            config.on("persist_relation_docs", |_| Ok(Value::from(false)));
            config.on("persist_column_docs", |_| Ok(Value::from(false)));

            let relation = harness.relation("test-db", "test_schema", "rel_obj", Some(rel_type));
            let ctx = BTreeMap::from([
                (
                    "relation".to_string(),
                    RelationObject::new(relation).into_value(),
                ),
                ("model".to_string(), model),
                ("config".to_string(), Value::from_dyn_object(config)),
                ("dbt_version".to_string(), Value::from("2.0.0")),
                ("execute".to_string(), Value::from(true)),
            ]);
            let res = harness.render(
                "{{ bigquery__persist_docs(relation, model, false, true) }}",
                ctx,
            );
            if should_err {
                let err = res.expect_err(
                    "non-table relation with DGT must fail even when persist_docs.columns=false",
                );
                assert!(
                    err.to_string().contains("only supports on table columns"),
                    "unexpected error for {rel_type:?}: {err}"
                );
            } else {
                res.expect("non-table relation with empty clear [] must succeed");
            }
        }
    }
}

#[test]
fn data_governance_tags_persist_docs_dgt_only_skips_update_columns_but_preserves_policy_tag_clear()
{
    // Case A: DGT-only column with omitted description ("") skips update_columns (preserves external BQ description).
    {
        let harness = build_harness();
        let config = Arc::new(MockJinjaObject::new());
        config.on("persist_relation_docs", |_| Ok(Value::from(false)));
        config.on("persist_column_docs", |_| Ok(Value::from(true)));
        harness.mock().on("get_columns_in_relation", |_| {
            Ok(Value::from(vec![mock_bq_column(&["email"])]))
        });
        harness.mock().on("quote", |args| {
            Ok(Value::from(format!(
                "`{}`",
                args[0].as_str().expect("column name")
            )))
        });
        harness
            .mock()
            .on("update_columns", |_| Ok(Value::UNDEFINED));
        harness.mock().on("execute", |_| {
            Ok(Value::from_serialize(("SUCCESS", Vec::<Value>::new())))
        });

        let model = Value::from_serialize(BTreeMap::from([(
            "columns",
            column_dict(BTreeMap::from([(
                "email",
                Value::from_serialize(BTreeMap::from([
                    ("description", Value::from("")),
                    (
                        "data_governance_tags",
                        tag_list(&[("my-project/data_class", "email")]),
                    ),
                ])),
            )])),
        )]));
        let relation = harness.relation(
            "test-db",
            "test_schema",
            "customers",
            Some(RelationType::Table),
        );
        let ctx = BTreeMap::from([
            (
                "relation".to_string(),
                RelationObject::new(relation).into_value(),
            ),
            ("model".to_string(), model),
            ("config".to_string(), Value::from_dyn_object(config)),
            ("dbt_version".to_string(), Value::from("2.0.0")),
            ("execute".to_string(), Value::from(true)),
        ]);

        harness
            .render(
                "{{ bigquery__persist_docs(relation, model, false, true) }}",
                ctx,
            )
            .expect("DGT-only persist_docs should succeed");

        harness
            .mock()
            .observed_calls()
            .assert_not_called("update_columns");
        let sql = crate::macro_test_harness::executed_sql(harness.mock())
            .into_iter()
            .collect::<String>();
        assert!(
            sql.contains(r#"alter column `email` set options (data_governance_tags=[("my-project/data_class", "email")])"#),
            "expected ALTER TABLE DGT DDL, got: {sql}"
        );
    }

    // Case B: DGT + explicit policy_tags: [] migration DOES call update_columns first to clear legacy policy tags.
    {
        let harness = build_harness();
        let config = Arc::new(MockJinjaObject::new());
        config.on("persist_relation_docs", |_| Ok(Value::from(false)));
        config.on("persist_column_docs", |_| Ok(Value::from(true)));
        harness.mock().on("get_columns_in_relation", |_| {
            Ok(Value::from(vec![mock_bq_column(&["email"])]))
        });
        harness.mock().on("quote", |args| {
            Ok(Value::from(format!(
                "`{}`",
                args[0].as_str().expect("column name")
            )))
        });
        harness
            .mock()
            .on("update_columns", |_| Ok(Value::UNDEFINED));
        harness.mock().on("execute", |_| {
            Ok(Value::from_serialize(("SUCCESS", Vec::<Value>::new())))
        });

        let model = Value::from_serialize(BTreeMap::from([(
            "columns",
            column_dict(BTreeMap::from([(
                "email",
                Value::from_serialize(BTreeMap::from([
                    ("description", Value::from("")),
                    ("policy_tags", Value::from_serialize(Vec::<String>::new())),
                    (
                        "data_governance_tags",
                        tag_list(&[("my-project/data_class", "email")]),
                    ),
                ])),
            )])),
        )]));
        let relation = harness.relation(
            "test-db",
            "test_schema",
            "customers",
            Some(RelationType::Table),
        );
        let ctx = BTreeMap::from([
            (
                "relation".to_string(),
                RelationObject::new(relation).into_value(),
            ),
            ("model".to_string(), model),
            ("config".to_string(), Value::from_dyn_object(config)),
            ("dbt_version".to_string(), Value::from("2.0.0")),
            ("execute".to_string(), Value::from(true)),
        ]);

        harness
            .render(
                "{{ bigquery__persist_docs(relation, model, false, true) }}",
                ctx,
            )
            .expect("policy_tags: [] + DGT migration should succeed");

        harness
            .mock()
            .observed_calls()
            .assert_called("update_columns");
        let sql = crate::macro_test_harness::executed_sql(harness.mock())
            .into_iter()
            .collect::<String>();
        assert!(
            sql.contains(r#"alter column `email` set options (data_governance_tags=[("my-project/data_class", "email")])"#),
            "expected ALTER TABLE DGT DDL after policy_tags clear, got: {sql}"
        );
    }
}

#[test]
fn data_governance_tags_create_table_as_allows_iceberg_and_handles_missing_contract() {
    // 1. Iceberg / Lakehouse tables keep DGT pass-through under enforced contract.
    {
        let dbt_ns = Arc::new(MockJinjaObject::new());
        dbt_ns.on("default__get_empty_schema_sql", |_| {
            Ok(Value::from("select cast(null as string) as email"))
        });

        let harness = MacroTestHarness::for_adapter(AdapterType::Bigquery)
            .load_all_macros()
            .with_stub_functions()
            .with_global("dbt", Value::from_dyn_object(dbt_ns))
            .build()
            .expect("harness should build");

        let model = Value::from_serialize(BTreeMap::from([
            ("resource_type", Value::from("model")),
            ("constraints", Value::from(Vec::<Value>::new())),
            (
                "columns",
                column_dict(BTreeMap::from([(
                    "email",
                    Value::from_serialize(BTreeMap::from([
                        ("name", Value::from("email")),
                        ("data_type", Value::from("STRING")),
                        (
                            "data_governance_tags",
                            tag_list(&[("my-project/data_class", "email")]),
                        ),
                    ])),
                )])),
            ),
        ]));

        let config = Arc::new(MockJinjaObject::new());
        config.set_attr("model", model.clone());
        config.on("get", |args| {
            let key = args.first().and_then(|v| v.as_str());
            let default = args.get(1).cloned().unwrap_or(Value::UNDEFINED);
            match key {
                Some("contract") => Ok(Value::from_serialize(BTreeMap::from([(
                    "enforced".to_string(),
                    Value::from(true),
                )]))),
                _ => Ok(default),
            }
        });

        let mock = harness.mock();
        mock.on("parse_partition_by", |_| Ok(Value::from(())));
        mock.on("build_catalog_relation", |_| {
            Ok(Value::from_serialize(BTreeMap::from([
                ("table_format", Value::from("iceberg")),
                ("lakehouse_catalog", Value::from(())),
                ("connection_id", Value::from(())),
            ])))
        });
        mock.on("get_table_options", |_| {
            Ok(Value::from_serialize(BTreeMap::from([(
                "table_format",
                "'iceberg'",
            )])))
        });
        mock.on("get_column_schema_from_query", |_| {
            Ok(Value::from_serialize(vec![BTreeMap::from([
                ("name", "email"),
                ("column", "email"),
                ("dtype", "STRING"),
                ("data_type", "STRING"),
            ])]))
        });
        mock.on("nest_column_data_types", |args| {
            Ok(args.first().cloned().unwrap_or(Value::UNDEFINED))
        });
        mock.on("get_struct_select_expression", |args| {
            Ok(args.first().cloned().unwrap_or(Value::UNDEFINED))
        });
        mock.on("render_raw_model_constraints", |_| {
            Ok(Value::from(Vec::<Value>::new()))
        });
        mock.on("render_raw_columns_constraints", |_| {
            Ok(Value::from(vec![
                r#"email STRING options(data_governance_tags=[("my-project/data_class", "email")])"#,
            ]))
        });

        let relation = harness.relation(
            "test-db",
            "test_schema",
            "iceberg_customers",
            Some(RelationType::Table),
        );
        let ctx = BTreeMap::from([
            (
                "relation".to_string(),
                RelationObject::new(relation).into_value(),
            ),
            ("model".to_string(), model),
            ("config".to_string(), Value::from_dyn_object(config)),
            ("dbt_version".to_string(), Value::from("2.0.0")),
            ("execute".to_string(), Value::from(true)),
        ]);

        let sql = harness
            .render(
                "{{ bigquery__create_table_as(false, relation, 'select 1 as email') }}",
                ctx,
            )
            .expect("iceberg table with DGT should render");
        assert!(
            sql.contains(r#"options(data_governance_tags=[("my-project/data_class", "email")])"#)
                && sql.contains("with connection default")
                && sql.contains("table_format='iceberg'"),
            "expected Iceberg DDL with DGT preserved, got: {sql}"
        );
    }

    // 2. Snapshot / caller with missing `contract` config renders cleanly without error.
    {
        let harness = build_harness();
        let model =
            Value::from_serialize(BTreeMap::from([("resource_type", Value::from("snapshot"))]));
        let config = Arc::new(MockJinjaObject::new());
        config.set_attr("model", model.clone());
        config.on("get", |args| {
            Ok(args.get(1).cloned().unwrap_or(Value::UNDEFINED))
        });

        let mock = harness.mock();
        mock.on("parse_partition_by", |_| Ok(Value::from(())));
        mock.on("build_catalog_relation", |_| {
            Ok(Value::from_serialize(BTreeMap::from([(
                "table_format",
                "default",
            )])))
        });
        mock.on("get_table_options", |_| {
            Ok(Value::from(BTreeMap::<String, Value>::new()))
        });

        let relation = harness.relation(
            "test-db",
            "test_schema",
            "snap_customers",
            Some(RelationType::Table),
        );
        let ctx = BTreeMap::from([
            (
                "relation".to_string(),
                RelationObject::new(relation).into_value(),
            ),
            ("model".to_string(), model),
            ("config".to_string(), Value::from_dyn_object(config)),
            ("dbt_version".to_string(), Value::from("2.0.0")),
        ]);

        let sql = harness
            .render(
                "{{ bigquery__create_table_as(false, relation, 'select 1 as id') }}",
                ctx,
            )
            .expect("create_table_as with missing contract config must render cleanly");
        assert!(
            sql.contains("create table") && !sql.contains("or replace"),
            "expected snapshot CREATE TABLE without OR REPLACE, got: {sql}"
        );
    }

    // 3. Lakehouse Iceberg REST Catalog (`lakehouse_catalog` set, 4-part FQN) rejects
    //    non-empty `data_governance_tags` until BigQuery backend adds LRC support, while
    //    allowing explicit empty clear `[]`.
    for (tags, should_err) in [
        (tag_list(&[("my-project/data_class", "email")]), true),
        (tag_list(&[]), false),
    ] {
        let harness = build_harness();
        let model = Value::from_serialize(BTreeMap::from([
            ("resource_type", Value::from("model")),
            (
                "columns",
                column_dict(BTreeMap::from([(
                    "email",
                    Value::from_serialize(BTreeMap::from([
                        ("name", Value::from("email")),
                        ("data_type", Value::from("STRING")),
                        ("data_governance_tags", tags),
                    ])),
                )])),
            ),
        ]));
        let config = Arc::new(MockJinjaObject::new());
        config.set_attr("model", model.clone());
        config.on("get", |args| {
            Ok(args.get(1).cloned().unwrap_or(Value::UNDEFINED))
        });

        let mock = harness.mock();
        mock.on("parse_partition_by", |_| Ok(Value::from(())));
        mock.on("build_catalog_relation", |_| {
            Ok(Value::from_serialize(BTreeMap::from([
                ("table_format", Value::from("iceberg")),
                ("lakehouse_catalog", Value::from("sales_catalog")),
                ("connection_id", Value::from(())),
            ])))
        });
        mock.on("get_table_options", |_| {
            Ok(Value::from(BTreeMap::<String, Value>::new()))
        });

        let relation = harness.relation(
            "test-db",
            "sales_catalog.retail",
            "lrc_customers",
            Some(RelationType::Table),
        );
        let ctx = BTreeMap::from([
            (
                "relation".to_string(),
                RelationObject::new(relation).into_value(),
            ),
            ("model".to_string(), model),
            ("config".to_string(), Value::from_dyn_object(config)),
            ("dbt_version".to_string(), Value::from("2.0.0")),
        ]);

        let res = harness.render(
            "{{ bigquery__create_table_as(false, relation, 'select 1 as email') }}",
            ctx,
        );
        if should_err {
            let err = res.expect_err("LRC table with non-empty DGT must fail at compile time");
            assert!(
                err.to_string().contains("Lakehouse Iceberg REST Catalog")
                    && err.to_string().contains("sales_catalog"),
                "unexpected error: {err}"
            );
        } else {
            let sql = res.expect("LRC table with empty clear [] must succeed");
            assert!(sql.contains("create or replace table"), "got: {sql}");
        }
    }
}
