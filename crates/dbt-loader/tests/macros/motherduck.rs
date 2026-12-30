use std::collections::BTreeMap;

use dbt_adapter::relation::RelationObject;
use dbt_adapter_core::AdapterType;
use dbt_schemas_core::dbt_types::RelationType;
use minijinja::Value;

use crate::macro_test_harness::{MacroTestHarness, default_mock_config, executed_sql};

fn harness() -> MacroTestHarness {
    MacroTestHarness::for_adapter(AdapterType::MotherDuck)
        .load_all_macros()
        .with_stub_functions()
        .build()
        .expect("MotherDuck macro harness should build")
}

#[test]
fn root_level_partition_by_is_a_config_error() {
    let harness = harness();
    let config = default_mock_config();
    config.on("get", |args| {
        let key = args.first().and_then(Value::as_str);
        let default = args.get(1).cloned().unwrap_or(Value::UNDEFINED);
        Ok(match key {
            Some("partition_by") => Value::from_serialize(BTreeMap::from([
                ("field", Value::from("event_date")),
                ("data_type", Value::from("timestamp")),
                ("granularity", Value::from("day")),
            ])),
            Some("contract") => {
                Value::from_serialize(BTreeMap::from([("enforced", Value::from(false))]))
            }
            _ => default,
        })
    });
    let ctx = harness
        .materialization_context("orders", "select 1 as id")
        .relation_type(RelationType::Table)
        .config(Value::from_dyn_object(config))
        .build();
    let err = harness
        .render("{{ motherduck__get_partitioned_by(this, false) }}", ctx)
        .expect_err("root-level partition_by must fail");
    assert!(err.to_string().contains("root-level partition_by"), "{err}");
}

#[test]
fn dispatch_uses_motherduck_macros_without_duckdb() {
    let harness = harness();
    let batch_size = harness
        .render(
            "{{ adapter.dispatch('get_batch_size', 'dbt')() }}",
            BTreeMap::<String, Value>::new(),
        )
        .expect("MotherDuck seed batch size should resolve");
    assert_eq!(batch_size.trim(), "500");

    let timestamp = harness
        .render(
            "{{ adapter.dispatch('current_timestamp', 'dbt')() }}",
            BTreeMap::<String, Value>::new(),
        )
        .expect("MotherDuck current_timestamp should resolve");
    assert_eq!(timestamp.trim(), "now()");

    let err = harness
        .render(
            "{{ external_location(this, {}) }}",
            BTreeMap::<String, Value>::new(),
        )
        .expect_err("DuckDB external_location must not be inherited");
    let message = err.to_string();
    assert!(
        message.contains("external_location"),
        "expected an unknown external_location, got {message}"
    );
}

#[test]
fn python_create_table_as_writes_the_table_from_python() {
    let harness = harness();
    harness.mock().on("quote", |args| {
        Ok(Value::from(format!("\"{}\"", args[0].as_str().unwrap())))
    });
    let mut ctx = harness
        .materialization_context("orders", "def model(dbt, session): pass")
        .relation_type(RelationType::Table)
        .build();
    let relation = harness.relation("my_db", "team's", "orders", Some(RelationType::Table));
    ctx.insert(
        "relation".to_string(),
        RelationObject::new(relation).into_value(),
    );
    let render = |args: &str| {
        let call = format!(
            "{{{{ motherduck__create_table_as(false, relation, compiled_code, 'python'{args}) }}}}"
        );
        harness.render(&call, ctx.clone())
    };

    let code = render("").expect("Python create_table_as should render");
    assert!(
        code.trim_start()
            .starts_with("def model(dbt, session): pass\n\ndef materialize(df, con):"),
        "{code}"
    );
    let sql = code
        .split_once("con.execute(")
        .and_then(|(_, rest)| rest.split_once(")\n"))
        .map(|(literal, _)| serde_json::from_str::<String>(literal).expect("a quoted string"));
    assert_eq!(
        sql.as_deref(),
        Some(
            "create or replace table \"my_db\".\"team's\".\"orders\" \
             as select * from \"__dbt_python_model_df_orders\""
        ),
        "{code}"
    );

    let err = render(", partitioned_by='cart'").expect_err("a layout must be rejected");
    assert!(err.to_string().contains("partitioned_by"), "{err}");
}

#[test]
fn flight_name_has_the_place_of_the_model() {
    let model = BTreeMap::from([
        ("package_name", "shop"),
        ("database", "my_db"),
        ("schema", "main"),
        ("name", "orders"),
        ("alias", "orders_v2"),
    ]);
    let ctx = BTreeMap::from([("model".to_string(), Value::from_serialize(model))]);
    let name = harness()
        .render("{{ motherduck__flight_name(model) }}", ctx)
        .expect("flight_name should render");
    assert_eq!(name.trim(), "dbt-shop-my_db-main-orders_v2");
}

/// Renders the incremental materialization of a Python model. Returns the Python code that
/// it submits and the SQL that it executes.
fn render_python_incremental(
    exists: bool,
    full_refresh: bool,
    strategy: &'static str,
) -> Result<(Vec<String>, Vec<String>), String> {
    use std::sync::{Arc, Mutex};

    let harness = harness();
    let existing = RelationObject::new(harness.relation(
        "TEST_DB",
        "TEST_SCHEMA",
        "orders",
        Some(RelationType::Table),
    ))
    .into_value();
    harness.mock().on("quote", |args| {
        Ok(Value::from(format!("\"{}\"", args[0].as_str().unwrap())))
    });
    let mock = harness.mock();
    mock.on("get_relation", move |args| {
        let is_target = args.iter().any(|arg| {
            arg.as_str() == Some("orders")
                || arg
                    .get_attr("identifier")
                    .is_ok_and(|id| id.as_str() == Some("orders"))
        });
        Ok(if exists && is_target {
            existing.clone()
        } else {
            Value::NONE
        })
    });
    for method in [
        "commit",
        "drop_relation",
        "rename_relation",
        "expand_target_column_types",
    ] {
        mock.on(method, |_| Ok(Value::UNDEFINED));
    }
    mock.on("get_columns_in_relation", |_| {
        Ok(Value::from(Vec::<Value>::new()))
    });
    mock.on("standardize_grants_dict", |_| {
        Ok(Value::from_serialize(BTreeMap::<String, Value>::new()))
    });
    mock.on("get_incremental_staging_path", |_| {
        Ok(Value::from_serialize(BTreeMap::from([
            ("database", "TEST_DB"),
            ("schema", "TEST_SCHEMA"),
            ("identifier", "orders__dbt_tmp"),
        ])))
    });
    mock.on("get_incremental_strategy_macro", |_| {
        Ok(Value::from_function(|_: &[Value]| {
            Ok(Value::from("merge the staging table"))
        }))
    });

    let submitted = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&submitted);
    let submit_python_job = Value::from_function(move |args: &[Value]| {
        seen.lock().unwrap().push(args[1].to_string());
        Ok(Value::UNDEFINED)
    });
    let config = default_mock_config();
    config.on("get", move |args| {
        let default = args.get(1).cloned().unwrap_or(Value::UNDEFINED);
        Ok(match args.first().and_then(Value::as_str) {
            Some("full_refresh") => Value::from(full_refresh),
            Some("on_schema_change") => Value::from("ignore"),
            Some("incremental_strategy") => Value::from(strategy),
            Some("indexes") => Value::from(Vec::<Value>::new()),
            Some("contract") => Value::from_serialize(BTreeMap::from([("enforced", false)])),
            Some("meta") => Value::from_serialize(BTreeMap::<String, Value>::new()),
            _ => default,
        })
    });
    let model = BTreeMap::from([
        ("language", "python"),
        ("alias", "orders"),
        ("name", "orders"),
        ("schema", "TEST_SCHEMA"),
        ("database", "TEST_DB"),
    ]);
    let ctx = harness
        .materialization_context("orders", "def model(dbt, session): pass")
        .relation_type(RelationType::Table)
        .config(Value::from_dyn_object(config))
        .with("model", Value::from_serialize(model))
        .with("submit_python_job", submit_python_job)
        .with("dbt_version", Value::from("2.0.0"))
        .build();
    harness
        .render("{{ materialization_incremental_motherduck() }}", ctx)
        .map_err(|err| err.to_string())?;
    let submitted = submitted.lock().unwrap().clone();
    Ok((submitted, executed_sql(harness.mock())))
}

#[test]
fn a_python_incremental_builds_the_table_or_merges_a_staging_table() {
    for (exists, full_refresh, table, merges) in [
        (false, false, "orders", false),
        (false, true, "orders", false),
        (true, true, "orders__dbt_tmp", false),
        (true, false, "orders__dbt_tmp", true),
    ] {
        let case = format!("exists: {exists}, full_refresh: {full_refresh}");
        let (submitted, executed) =
            render_python_incremental(exists, full_refresh, "merge").expect(&case);
        assert_eq!(submitted.len(), 1, "{case}: {submitted:?}");
        // The table name ends in an escaped quote, and a temp name can have a suffix.
        assert!(
            submitted[0].contains(&format!("{table}\\\"")),
            "{case}: {submitted:?}"
        );
        assert_eq!(
            executed
                .iter()
                .any(|sql| sql.contains("merge the staging table")),
            merges,
            "{case}: {executed:?}"
        );
        assert!(
            !executed.iter().any(|sql| sql.contains("def model")),
            "{case}: {executed:?}"
        );
    }
}

#[test]
fn a_python_microbatch_model_is_rejected() {
    let err = render_python_incremental(true, false, "microbatch").expect_err("must be rejected");
    assert!(
        err.contains("do not support the microbatch strategy"),
        "{err}"
    );
}

#[test]
fn sql_create_table_as_renders_a_regular_table() {
    let harness = harness();
    let ctx = harness
        .materialization_context("orders", "select 1 as id")
        .relation_type(RelationType::Table)
        .build();
    let rendered = harness
        .render(
            "{{ motherduck__create_table_as(false, this, compiled_code, 'sql') }}",
            ctx,
        )
        .expect("SQL create_table_as should render");
    let sql = rendered.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(sql.contains("create or replace table"), "{rendered}");
    assert!(!sql.contains("temporary"), "{rendered}");
    assert!(sql.contains("select 1 as id"), "{rendered}");
}

#[test]
fn list_relations_uses_duckdb_functions_and_escapes_quotes() {
    let harness = harness();
    let relation = harness.relation(
        "team's data",
        "Sales'Ops",
        "orders",
        Some(RelationType::Table),
    );
    let mut ctx = harness
        .materialization_context("orders", "")
        .relation_type(RelationType::Table)
        .build();
    ctx.insert(
        "schema_relation".to_string(),
        RelationObject::new(relation).into_value(),
    );
    harness
        .render(
            "{{ motherduck__list_relations_without_caching(schema_relation) }}",
            ctx,
        )
        .expect("list_relations should render");
    let sql = executed_sql(harness.mock()).join("\n");
    assert!(sql.contains("duckdb_tables()"), "{sql}");
    assert!(sql.contains("duckdb_views()"), "{sql}");
    assert!(sql.contains("team''s data"), "{sql}");
    assert!(sql.contains("sales''ops"), "{sql}");
    assert!(!sql.contains("information_schema"), "{sql}");
}

#[test]
fn list_schemas_strips_a_quoted_catalog() {
    let harness = harness();
    let ctx = harness.materialization_context("orders", "").build();
    harness
        .render(r#"{{ motherduck__list_schemas('"my_db"') }}"#, ctx.clone())
        .expect("list_schemas should render");
    let sql = executed_sql(harness.mock()).join("\n");
    assert!(sql.contains("duckdb_schemas()"), "{sql}");
    assert!(sql.contains("= 'my_db'"), "{sql}");
    assert!(!sql.contains("\"my_db\""), "{sql}");

    harness
        .render(
            r#"{{ motherduck__list_schemas('"team' ~ "'" ~ 's data"') }}"#,
            ctx,
        )
        .expect("quoted catalog with an apostrophe should render");
    let sql = executed_sql(harness.mock()).join("\n");
    assert!(sql.contains("= 'team''s data'"), "{sql}");
}

#[test]
fn get_columns_uses_describe() {
    let harness = harness();
    let ctx = harness
        .materialization_context("orders", "")
        .relation_type(RelationType::Table)
        .build();
    harness
        .render("{{ motherduck__get_columns_in_relation(this) }}", ctx)
        .expect("get_columns_in_relation should render");
    let sql = executed_sql(harness.mock()).join("\n").to_lowercase();
    assert!(sql.contains("describe"), "{sql}");
    assert!(!sql.contains("information_schema"), "{sql}");
}

#[test]
fn staging_relation_is_persistent() {
    let harness = harness();
    harness.mock().on("get_incremental_staging_path", |_| {
        Ok(Value::from_serialize(BTreeMap::from([
            ("database", Value::from("TEST_DB")),
            ("schema", Value::from("main")),
            ("identifier", Value::from("orders__dbt_tmp")),
        ])))
    });
    let ctx = harness
        .materialization_context("orders", "")
        .relation_type(RelationType::Table)
        .build();
    let rendered = harness
        .render(
            "{{ motherduck__dispatch_temporary_relation(this).temporary }}",
            ctx,
        )
        .expect("dispatch_temporary_relation should render");
    assert_eq!(rendered.trim(), "False");
}

#[test]
fn seed_insert_uses_the_adapter_binding_char() {
    let harness = harness();
    harness.mock().on("add_query", |_| Ok(Value::UNDEFINED));
    harness
        .mock()
        .on("get_binding_char", |_| Ok(Value::from("?")));
    harness.mock().on("quote_seed_column", |args| {
        Ok(args.first().cloned().unwrap_or(Value::UNDEFINED))
    });
    let model = Value::from_serialize(BTreeMap::from([(
        "config",
        BTreeMap::<String, String>::new(),
    )]));
    let agate_table = Value::from_serialize(BTreeMap::from([
        ("column_names", Value::from_serialize(["id", "status"])),
        (
            "rows",
            Value::from_serialize(vec![
                vec![Value::from(1), Value::from("placed")],
                vec![Value::from(2), Value::from("shipped")],
            ]),
        ),
    ]));
    let ctx = harness
        .materialization_context("raw_orders", "")
        .relation_type(RelationType::Table)
        .with("model", model)
        .with("agate_table", agate_table)
        .build();
    let rendered = harness
        .render("{{ motherduck__load_csv_rows(model, agate_table) }}", ctx)
        .expect("seed insert should render");
    let sql = rendered.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(sql.contains("(?,?),(?,?)"), "{rendered}");
    assert!(!sql.contains("%s"), "{rendered}");
}

/// The `batch_id` keyword the macro passed to `get_incremental_staging_path`.
fn batch_id_kwarg(args: &[Value]) -> String {
    args.last()
        .and_then(|kwargs| kwargs.get_item(&Value::from("batch_id")).ok())
        .map(|v| v.to_string())
        .unwrap_or_default()
}

/// Renders `motherduck__drop_incremental_staging` with `model` and returns the batch id it asked
/// the staging path for and the relations it dropped.
fn render_drop_staging(model: Value) -> (Vec<String>, Vec<String>) {
    use std::sync::{Arc, Mutex};

    let harness = harness();
    let batch_ids = Arc::new(Mutex::new(Vec::new()));
    let dropped = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&batch_ids);
    harness
        .mock()
        .on("get_incremental_staging_path", move |args| {
            seen.lock().unwrap().push(batch_id_kwarg(args));
            Ok(Value::from_serialize(BTreeMap::from([
                ("database", Value::from("TEST_DB")),
                ("schema", Value::from("main")),
                ("identifier", Value::from("orders__dbt_tmp")),
            ])))
        });
    let seen = Arc::clone(&dropped);
    harness.mock().on("drop_relation", move |args| {
        seen.lock()
            .unwrap()
            .push(args.first().map(|v| v.to_string()).unwrap_or_default());
        Ok(Value::UNDEFINED)
    });
    let ctx = harness
        .materialization_context("orders", "")
        .relation_type(RelationType::Table)
        .with("model", model)
        .build();
    let rendered = harness
        .render("{{ motherduck__drop_incremental_staging() }}", ctx)
        .expect("drop_incremental_staging should render");
    assert_eq!(rendered, "");
    let batch_ids = batch_ids.lock().unwrap().clone();
    let dropped = dropped.lock().unwrap().clone();
    (batch_ids, dropped)
}

#[test]
fn drop_incremental_staging_drops_the_staging_table() {
    let model = Value::from_serialize(BTreeMap::<String, String>::new());
    let (batch_ids, dropped) = render_drop_staging(model);
    assert_eq!(batch_ids, [""]);
    assert_eq!(dropped.len(), 1, "{dropped:?}");
    assert!(dropped[0].contains("orders__dbt_tmp"), "{dropped:?}");
    assert!(!dropped[0].contains("\"orders\""), "{dropped:?}");
}

#[test]
fn drop_incremental_staging_names_the_microbatch_batch() {
    let model = Value::from_serialize(BTreeMap::from([(
        "batch",
        BTreeMap::from([
            ("id", "20250101"),
            ("event_time_start", "2025-01-01 00:00:00+00:00"),
        ]),
    )]));
    let (batch_ids, dropped) = render_drop_staging(model);
    assert_eq!(batch_ids, ["20250101"]);
    assert_eq!(dropped.len(), 1, "{dropped:?}");
}

#[test]
fn drop_relation_cascades_except_on_ducklake() {
    for (is_ducklake, cascades) in [(true, false), (false, true)] {
        let harness = harness();
        harness
            .mock()
            .on("is_ducklake", move |_| Ok(Value::from(is_ducklake)));
        let ctx = harness
            .materialization_context("orders", "")
            .relation_type(RelationType::Table)
            .build();
        harness
            .render("{{ motherduck__drop_relation(this) }}", ctx)
            .expect("drop_relation should render");
        let sql = executed_sql(harness.mock()).join("\n");
        assert!(sql.contains("drop table if exists"), "{sql}");
        assert_eq!(sql.contains("cascade"), cascades, "{sql}");
    }
}

#[test]
fn partitioned_by_and_sorted_by_apply_only_to_ducklake() {
    for (is_ducklake, partitioned_by, sorted_by) in [
        (true, "day(sold_at), cart", "\"sold_at\", \"sale_id\""),
        (false, "None", "None"),
    ] {
        let harness = harness();
        harness
            .mock()
            .on("is_ducklake", move |_| Ok(Value::from(is_ducklake)));
        harness.mock().on("quote", |args| {
            Ok(Value::from(format!("\"{}\"", args[0].as_str().unwrap())))
        });
        let config = default_mock_config();
        config.on("get", |args| {
            let default = args.get(1).cloned().unwrap_or(Value::UNDEFINED);
            Ok(match args.first().and_then(Value::as_str) {
                Some("meta") => Value::from_serialize(BTreeMap::from([
                    ("partitioned_by", vec!["day(sold_at)", "cart"]),
                    ("sorted_by", vec!["sold_at", "sale_id"]),
                ])),
                _ => default,
            })
        });
        let ctx = harness
            .materialization_context("orders", "")
            .relation_type(RelationType::Table)
            .config(Value::from_dyn_object(config))
            .build();
        let render = |macro_name: &str| {
            harness
                .render(&format!("{{{{ {macro_name}(this, false) }}}}"), ctx.clone())
                .expect("layout config should render")
                .trim()
                .to_string()
        };
        assert_eq!(render("motherduck__get_partitioned_by"), partitioned_by);
        assert_eq!(render("motherduck__get_sorted_by"), sorted_by);
    }
}
