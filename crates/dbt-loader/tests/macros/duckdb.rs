use std::collections::BTreeMap;
use std::sync::Arc;

use dbt_adapter::Column;
use dbt_adapter::relation::RelationObject;
use dbt_adapter_core::AdapterType;
use dbt_jinja_utils::mock_object::MockJinjaObject;
use dbt_schemas::dbt_types::RelationType;
use minijinja::Value;

use crate::macro_test_harness::{MacroTestHarness, assert_executed_contains, executed_sql};

fn catalog_relation(write_strategy: &str) -> Value {
    let catalog_relation = Arc::new(MockJinjaObject::new());
    catalog_relation.set_attr("catalog_type", Value::from("duckdb"));
    catalog_relation.set_attr("duckdb_write_strategy", Value::from(write_strategy));
    // Some macros may still read supports_stage_create directly; keep it consistent
    // with the strategy (the CTAS strategies stage-create directly from SELECT).
    catalog_relation.set_attr(
        "supports_stage_create",
        Value::from(matches!(
            write_strategy,
            "create_as_select" | "direct_create_as_select"
        )),
    );
    Value::from_dyn_object(catalog_relation)
}

/// The catalog relation of a model in a catalogs.yml `type: athena` catalog attached as
/// `attached_database`.
fn athena_catalog_relation(attached_database: &str) -> Value {
    let catalog_relation = Arc::new(MockJinjaObject::new());
    catalog_relation.set_attr("duckdb_write_strategy", Value::from("direct_create"));
    catalog_relation.set_attr("supports_stage_create", Value::from(false));
    catalog_relation.set_attr("catalog_type", Value::from("athena"));
    catalog_relation.set_attr("attached_database", Value::from(attached_database));
    catalog_relation.set_attr("external_root", Value::from("s3://bucket/dbt/"));
    Value::from_dyn_object(catalog_relation)
}

fn relation_database(arg: Option<&Value>) -> Option<String> {
    arg.and_then(|v| v.get_attr("database").ok())
        .and_then(|v| v.as_str().map(str::to_string))
}

fn build_harness(
    iceberg_database: &'static str,
    ducklake_database: &'static str,
) -> MacroTestHarness {
    let mut harness = MacroTestHarness::for_adapter(AdapterType::DuckDB)
        .load_all_macros()
        .with_stub_functions()
        .build()
        .expect("harness should build");

    let mock = harness.mock().clone();
    mock.on("table_format", move |args| {
        let database = relation_database(args.first());
        let table_format = match database.as_deref() {
            Some(database) if database == iceberg_database => "iceberg",
            Some(database) if database == ducklake_database => "ducklake",
            _ => "default",
        };
        Ok(Value::from(table_format))
    });
    mock.on("commit", |_| Ok(Value::UNDEFINED));
    // No MotherDuck; transactions on.
    mock.on("has_feature", |args| {
        let name = args.first().and_then(|v| v.as_str()).unwrap_or_default();
        Ok(Value::from(name == "transactions"))
    });
    mock.on("quote_as_configured", |args| {
        Ok(args.first().cloned().unwrap_or(Value::UNDEFINED))
    });
    mock.on("build_catalog_relation", |_| {
        Ok(catalog_relation("create_as_select"))
    });
    mock.on("get_column_schema_from_query", |_| {
        Ok(Value::from_serialize(vec![BTreeMap::from([
            ("name", Value::from("id")),
            ("quoted", Value::from("\"id\"")),
            ("dtype", Value::from("integer")),
        ])]))
    });
    mock.on("quote", |args| {
        let name = args
            .first()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        Ok(Value::from(format!("\"{name}\"")))
    });
    harness
        .env_mut()
        .env
        .add_function("load_result", |_name: Value| {
            Ok(Value::from_serialize(BTreeMap::from([(
                "table",
                Vec::<Vec<Value>>::new(),
            )])))
        });
    harness
        .env_mut()
        .env
        .add_global("execute", Value::from(true));
    harness
        .env_mut()
        .env
        .add_global("adapter", Value::from_dyn_object(mock));

    harness
}

#[test]
fn create_table_as_quotes_only_columns_marked_quote_true() {
    let harness = build_harness("iceberg_demo", "ducklake_demo");
    harness.mock().on("build_catalog_relation", |_| {
        Ok(catalog_relation("direct_create"))
    });
    // `quoted` mirrors real `Column::quoted()` under DuckDB's default resolved
    // quoting (identifier quoting on): always pre-quoted, regardless of any
    // per-column `quote` config.
    harness.mock().on("get_column_schema_from_query", |_| {
        Ok(Value::from_serialize(vec![
            BTreeMap::from([
                ("name", Value::from("id")),
                ("quoted", Value::from("\"id\"")),
                ("dtype", Value::from("integer")),
            ]),
            BTreeMap::from([
                ("name", Value::from("MixedCase")),
                ("quoted", Value::from("\"MixedCase\"")),
                ("dtype", Value::from("varchar")),
            ]),
        ]))
    });
    harness.mock().on("quote", |args| {
        let identifier = args.first().and_then(|v| v.as_str()).unwrap_or_default();
        Ok(Value::from(format!("\"{identifier}\"")))
    });

    let model = Value::from_serialize(BTreeMap::from([
        ("alias".to_string(), Value::from("orders")),
        (
            "unique_id".to_string(),
            Value::from("model.test_project.orders"),
        ),
        (
            "columns".to_string(),
            Value::from_serialize(BTreeMap::from([(
                "MixedCase",
                BTreeMap::from([
                    ("name", Value::from("MixedCase")),
                    ("quote", Value::from(true)),
                ]),
            )])),
        ),
    ]));

    let ctx = harness
        .materialization_context("orders", "select 1 as id, 2 as mixedcase")
        .relation_type(RelationType::Table)
        .with("model", model)
        .with("dbt_version", Value::from("2.0.0"))
        .build();

    let rendered = harness
        .render(
            "{{ duckdb__create_table_as(false, this, compiled_code) }}",
            ctx,
        )
        .expect("render should succeed");

    // `compiled_code` (the select statement) is passed through verbatim by the
    // macro, so assert only on the column lists the macro itself generates
    // (the `create table (...)` and `insert into (...)` clauses), not on
    // anything that could leak in from the query body.
    assert!(
        rendered.contains("\"MixedCase\" varchar"),
        "column configured with quote: true should be quoted in the create-table column list, got: {rendered}"
    );
    assert!(
        rendered.contains("id integer") && !rendered.contains("\"id\" integer"),
        "column without quote: true should remain unquoted in the create-table column list, got: {rendered}"
    );

    let insert_clause = rendered
        .split("insert into")
        .nth(1)
        .expect("rendered SQL should contain an insert into clause");
    assert!(
        insert_clause.contains("\"MixedCase\""),
        "column configured with quote: true should be quoted in the insert column list, got: {insert_clause}"
    );
    assert!(
        !insert_clause.contains("\"id\""),
        "column without quote: true should remain unquoted in the insert column list, got: {insert_clause}"
    );
}

#[test]
fn get_columns_in_relation_uses_describe_for_iceberg_relations() {
    let harness = build_harness("iceberg_demo", "ducklake_demo");
    let relation = harness.relation("iceberg_demo", "main", "orders", Some(RelationType::Table));
    let ctx = BTreeMap::from([(
        "relation".to_string(),
        RelationObject::new(relation).into_value(),
    )]);

    harness
        .render("{{ duckdb__get_columns_in_relation(relation) }}", ctx)
        .expect("render should succeed");

    let executed = executed_sql(harness.mock()).join("\n");
    assert!(
        executed.contains("from (describe"),
        "Iceberg relations should use DESCRIBE, got: {executed}"
    );
    assert!(
        !executed.contains("information_schema.columns"),
        "Iceberg relations should not use information_schema.columns, got: {executed}"
    );
}

#[test]
fn drop_relation_omits_cascade_for_iceberg_relations() {
    let harness = build_harness("iceberg_demo", "ducklake_demo");
    let relation = harness.relation("iceberg_demo", "main", "orders", Some(RelationType::Table));
    let ctx = BTreeMap::from([(
        "relation".to_string(),
        RelationObject::new(relation).into_value(),
    )]);

    harness
        .render("{{ duckdb__drop_relation(relation) }}", ctx)
        .expect("render should succeed");

    assert_executed_contains(harness.mock(), "drop table if exists");
    let executed = executed_sql(harness.mock()).join("\n");
    assert!(
        !executed.contains("cascade"),
        "Iceberg drop should omit CASCADE, got: {executed}"
    );
}

#[test]
fn rename_relation_alters_iceberg_without_committing_connection() {
    let harness = build_harness("iceberg_demo", "ducklake_demo");
    let from_relation = harness.relation(
        "iceberg_demo",
        "main",
        "orders__dbt_tmp",
        Some(RelationType::Table),
    );
    let to_relation = harness.relation("regular_demo", "main", "orders", Some(RelationType::Table));
    let ctx = BTreeMap::from([
        (
            "from_relation".to_string(),
            RelationObject::new(from_relation).into_value(),
        ),
        (
            "to_relation".to_string(),
            RelationObject::new(to_relation).into_value(),
        ),
    ]);

    harness
        .render(
            "{{ duckdb__rename_relation(from_relation, to_relation) }}",
            ctx,
        )
        .expect("render should succeed");

    // Fusion connections are shared across nodes, so the iceberg rename must NOT
    // commit the connection; it relies on DuckDB autocommit (auto_begin=False).
    let calls = harness.mock().observed_calls();
    assert!(
        !calls.iter().any(|call| call.method == "commit"),
        "iceberg rename must not commit the shared connection: {calls:?}"
    );
    drop(calls);

    let executed = executed_sql(harness.mock()).join("\n");
    assert!(
        executed.contains("alter table"),
        "rename should use ALTER TABLE RENAME, got: {executed}"
    );
    assert!(
        !executed.contains("create table") && !executed.contains("drop table"),
        "rename should not use DROP/CREATE fallback, got: {executed}"
    );
}

fn render_table_materialization(write_strategy: &'static str) -> MacroTestHarness {
    render_table_materialization_with_columns(write_strategy, BTreeMap::new())
}

/// `user_columns` populates the model's yaml `columns:` block, keyed by column
/// name — this is what the `direct_create` column list consults for `quote:`.
fn render_table_materialization_with_columns(
    write_strategy: &'static str,
    user_columns: BTreeMap<String, Value>,
) -> MacroTestHarness {
    render_table_materialization_inner(user_columns, move || catalog_relation(write_strategy))
}

/// `model_catalog_relation` is what `adapter.build_catalog_relation(model)` returns.
fn render_table_materialization_inner(
    user_columns: BTreeMap<String, Value>,
    model_catalog_relation: impl Fn() -> Value + Send + Sync + 'static,
) -> MacroTestHarness {
    let harness = build_harness("iceberg_demo", "ducklake_demo");
    harness
        .mock()
        .on("table_format", |_| Ok(Value::from("iceberg")));
    harness.mock().on("build_catalog_relation", move |_| {
        Ok(model_catalog_relation())
    });
    harness.mock().on("get_relation", |_| Ok(Value::from(())));
    harness.mock().on("drop_relation", |_| Ok(Value::UNDEFINED));
    harness
        .mock()
        .on("rename_relation", |_| Ok(Value::UNDEFINED));
    harness
        .mock()
        .on("drop_indexes_on_relation", |_| Ok(Value::UNDEFINED));

    let model = Value::from_serialize(BTreeMap::from([
        ("alias", Value::from("orders")),
        ("unique_id", Value::from("model.test_project.orders")),
        ("columns", Value::from_serialize(user_columns)),
        ("language", Value::from("sql")),
        ("compiled_code", Value::from("select 1 as id")),
    ]));
    let config = Arc::new(MockJinjaObject::new());
    config.on("get", |args| {
        let key = args.first().and_then(|v| v.as_str());
        let default = args.get(1).cloned().unwrap_or(Value::UNDEFINED);
        match key {
            Some("contract") => Ok(Value::from_serialize(BTreeMap::from([(
                "enforced".to_string(),
                Value::from(false),
            )]))),
            Some("indexes") => Ok(Value::from(Vec::<Value>::new())),
            _ => Ok(default),
        }
    });
    config.on("persist_column_docs", |_| Ok(Value::from(false)));
    config.on("persist_relation_docs", |_| Ok(Value::from(false)));
    config.set_attr("model", model.clone());

    let ctx = harness
        .materialization_context("orders", "select 1 as id")
        .database("iceberg_demo")
        .schema("main")
        .relation_type(RelationType::Table)
        .config(Value::from_dyn_object(config))
        .with("model", model)
        .build();

    harness
        .render("{{ materialization_table_duckdb() }}", ctx)
        .expect("render should succeed");
    harness
}

#[test]
fn table_materialization_writes_iceberg_target_directly() {
    let harness = render_table_materialization("direct_create");

    harness
        .mock()
        .observed_calls()
        .assert_not_called("rename_relation");
    harness
        .mock()
        .observed_calls()
        .assert_not_called("get_relation");
    let executed = executed_sql(harness.mock()).join("\n");
    assert!(
        executed.contains("create table"),
        "Iceberg table materialization should create the target relation, got: {executed}"
    );
    assert!(
        !executed.contains("__dbt_tmp"),
        "Iceberg table materialization should not use an intermediate relation, got: {executed}"
    );
    assert!(
        executed.contains("insert into"),
        "Iceberg table materialization should create then insert, got: {executed}"
    );
    assert!(
        !executed.contains(" as ("),
        "Iceberg table materialization should not use CTAS, got: {executed}"
    );
}

/// The `direct_create` branch derives its column list from the SELECT via
/// `get_column_schema_from_query`, so those columns carry no `quote:` flag of
/// their own. Undeclared columns must be emitted bare rather than quoted
/// unconditionally, matching every other adapter's DDL.
#[test]
fn table_materialization_does_not_quote_undeclared_column_names() {
    let harness = render_table_materialization("direct_create");
    let executed = executed_sql(harness.mock()).join("\n");

    assert!(
        executed.contains("id integer"),
        "column spec should name the column unquoted, got: {executed}"
    );
    assert!(
        !executed.contains("\"id\""),
        "undeclared column name must not be quoted in generated DDL, got: {executed}"
    );
}

/// Counterpart to the above: the `quote:` flag is looked up by name in the
/// model's yaml `columns:` block, so declaring `quote: true` still quotes.
/// Without this the fix would be indistinguishable from always emitting
/// `col.name`.
#[test]
fn table_materialization_quotes_column_names_flagged_in_yaml() {
    let user_columns = BTreeMap::from([(
        "id".to_string(),
        Value::from_serialize(BTreeMap::from([
            ("name".to_string(), Value::from("id")),
            ("quote".to_string(), Value::from(true)),
        ])),
    )]);
    let harness = render_table_materialization_with_columns("direct_create", user_columns);
    let executed = executed_sql(harness.mock()).join("\n");

    assert!(
        executed.contains("\"id\" integer"),
        "column flagged `quote: true` should be quoted, got: {executed}"
    );
    assert!(
        executed.contains("insert into"),
        "expected the create-then-insert path, got: {executed}"
    );
}

#[test]
fn table_materialization_ctas_in_place_for_staged_create_opt_in() {
    // `stage_create_tables: true` (duckdb-iceberg#1017) → direct_create_as_select:
    // CTAS straight into the target, still no temp-table + rename dance.
    let harness = render_table_materialization("direct_create_as_select");

    harness
        .mock()
        .observed_calls()
        .assert_not_called("rename_relation");
    harness
        .mock()
        .observed_calls()
        .assert_not_called("get_relation");
    let executed = executed_sql(harness.mock()).join("\n");
    assert!(
        !executed.contains("__dbt_tmp"),
        "staged-create opt-in should not use an intermediate relation, got: {executed}"
    );
    assert!(
        executed.contains(" as ("),
        "staged-create opt-in should CTAS the target, got: {executed}"
    );
    assert!(
        !executed.contains("insert into"),
        "staged-create opt-in should not create-then-insert, got: {executed}"
    );
}

/// Amazon Athena has no RENAME and no CREATE OR REPLACE TABLE, and its CREATE TABLE
/// needs `WITH (type, location)`: drop the target, then one CTAS with the properties.
/// The location comes from the catalog's `location_root`.
#[test]
fn table_materialization_athena_drops_then_ctas_with_table_properties() {
    let harness = render_table_materialization_inner(BTreeMap::new(), || {
        athena_catalog_relation("iceberg_demo")
    });

    harness
        .mock()
        .observed_calls()
        .assert_not_called("rename_relation");
    let executed = executed_sql(harness.mock()).join("\n");
    assert!(
        !executed.contains("__dbt_tmp"),
        "Athena tables must not use an intermediate relation, got: {executed}"
    );
    assert!(
        executed.contains("type = 'ICEBERG'"),
        "Athena CTAS must set the table type, got: {executed}"
    );
    assert!(
        executed.contains("location = 's3://bucket/dbt/main/orders/"),
        "Athena CTAS must write under <location_root>/<schema>/<identifier>/, got: {executed}"
    );
    assert!(
        executed.contains(" as (") && !executed.contains("insert into"),
        "Athena tables must be one CTAS, not create-then-insert, got: {executed}"
    );
}

/// A relation outside the model's Athena catalog keeps the normal Iceberg path: no
/// Athena table properties.
#[test]
fn table_materialization_outside_the_athena_catalog_keeps_the_iceberg_path() {
    let harness =
        render_table_materialization_inner(BTreeMap::new(), || athena_catalog_relation("ath"));

    let executed = executed_sql(harness.mock()).join("\n");
    assert!(
        !executed.contains("type = 'ICEBERG'"),
        "a relation outside the Athena catalog must not get Athena table properties, got: {executed}"
    );
}

const SEED_FILE_PATH: &str = "/tmp/jobs/run/seeds/raw_orders.csv";

fn render_load_csv_rows(dbt_version: &str, fast: bool) -> (MacroTestHarness, String) {
    let harness = build_harness("iceberg_demo", "ducklake_demo");
    harness
        .mock()
        .on("get_seed_file_path", |_| Ok(Value::from(SEED_FILE_PATH)));
    harness
        .mock()
        .on("load_dataframe", |_| Ok(Value::UNDEFINED));
    harness.mock().on("add_query", |_| Ok(Value::UNDEFINED));
    harness
        .mock()
        .on("convert_datetimes_to_strs", |args| Ok(args[0].clone()));
    harness
        .mock()
        .on("get_binding_char", |_| Ok(Value::from("?")));
    harness.mock().on("quote_seed_column", |args| {
        Ok(args.first().cloned().unwrap_or(Value::UNDEFINED))
    });

    let model = Value::from_serialize(BTreeMap::from([
        ("database", "md_db"),
        ("schema", "main"),
        ("alias", "raw_orders"),
    ]));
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
    let config = Arc::new(MockJinjaObject::new());
    config.on("get", move |args| {
        let key = args.first().and_then(|v| v.as_str());
        let default = args.get(1).cloned().unwrap_or(Value::UNDEFINED);
        match key {
            Some("fast") => Ok(Value::from(fast)),
            Some("column_types") => Ok(Value::from_serialize(BTreeMap::from([
                ("id", "varchar"),
                ("amount", "decimal(10,2)"),
            ]))),
            _ => Ok(default),
        }
    });
    config.set_attr("model", model.clone());

    let ctx = harness
        .materialization_context("raw_orders", "")
        .relation_type(RelationType::Table)
        .config(Value::from_dyn_object(config))
        .with("model", model)
        .with("agate_table", agate_table)
        .with("dbt_version", Value::from(dbt_version))
        .build();

    let rendered = harness
        .render("{{ duckdb__load_csv_rows(model, agate_table) }}", ctx)
        .expect("render should succeed");
    (harness, rendered)
}

#[test]
fn load_csv_rows_fast_path_calls_load_dataframe() {
    // The seed CSV lives on the dbt host's disk; a remote/sandboxed database
    // (MotherDuck with saas_mode) can't `COPY ... FROM` it, so Fusion hands the
    // parsed rows to `adapter.load_dataframe`. The Rust side binds these
    // arguments by position, so this test pins the whole positional contract.
    // The rows and the ingest itself are covered by the Rust tests in
    // `dbt-adapter` (`seed::tests`, `duckdb_seed_ingest_*`).
    let (harness, rendered) = render_load_csv_rows("2.0.0", true);

    let calls = harness.mock().observed_calls();
    let load = calls
        .to("load_dataframe")
        .next()
        .expect("fast seed load should call adapter.load_dataframe");
    assert_eq!(load.args.len(), 7, "load_dataframe takes 7 positional args");
    let arg = |i: usize| load.args[i].to_string();
    assert_eq!(arg(0), "md_db", "database");
    assert_eq!(arg(1), "main", "schema");
    assert_eq!(arg(2), "raw_orders", "table_name");
    assert_eq!(arg(3), SEED_FILE_PATH, "file_path");
    // args[4] is the agate table; its rows are checked by the Rust ingest tests.
    let column_types = &load.args[5];
    for (column, dtype) in [("id", "varchar"), ("amount", "decimal(10,2)")] {
        let got = column_types
            .get_item(&Value::from(column))
            .expect("column_types should be a mapping");
        assert_eq!(got.as_str(), Some(dtype), "column_types[{column}]");
    }
    assert_eq!(arg(6), ",", "field_delimiter");
    calls.assert_not_called("add_query");
    assert!(
        !rendered.contains(SEED_FILE_PATH),
        "Fusion must not reference the local seed file in generated SQL, got: {rendered}"
    );
}

#[test]
fn load_csv_rows_fast_path_keeps_copy_outside_fusion() {
    let (harness, rendered) = render_load_csv_rows("1.10.0", true);

    let calls = harness.mock().observed_calls();
    calls.assert_not_called("load_dataframe");
    calls.assert_called("add_query");
    assert!(
        rendered.contains("COPY") && rendered.contains(SEED_FILE_PATH),
        "Python dbt-core should keep upstream's COPY, got: {rendered}"
    );
}

#[test]
fn create_csv_table_types_every_column_varchar_when_all_varchar_is_set() {
    let harness = build_harness("iceberg_demo", "ducklake_demo");
    harness
        .mock()
        .on("convert_type", |_| Ok(Value::from("bigint")));
    harness.mock().on("quote_seed_column", |args| {
        let name = args.first().and_then(|v| v.as_str()).unwrap_or_default();
        Ok(Value::from(format!("\"{name}\"")))
    });

    let model = Value::from_serialize(BTreeMap::from([(
        "config",
        BTreeMap::from([("all_varchar", true)]),
    )]));
    let agate_table = Value::from_serialize(BTreeMap::from([(
        "column_names",
        Value::from_serialize(["id", "status"]),
    )]));

    let ctx = harness
        .materialization_context("raw_orders", "")
        .relation_type(RelationType::Table)
        .with("model", model)
        .with("agate_table", agate_table)
        .build();

    let rendered = harness
        .render("{{ duckdb__create_csv_table(model, agate_table) }}", ctx)
        .expect("render should succeed");

    assert!(
        rendered.contains("\"id\" VARCHAR") && rendered.contains("\"status\" VARCHAR"),
        "all_varchar should type every column VARCHAR, got: {rendered}"
    );
    assert!(
        !rendered.contains("bigint"),
        "all_varchar should replace the inferred type, got: {rendered}"
    );
}

#[test]
fn create_csv_table_column_types_win_over_all_varchar() {
    let harness = build_harness("iceberg_demo", "ducklake_demo");
    harness
        .mock()
        .on("convert_type", |_| Ok(Value::from("bigint")));
    harness.mock().on("quote_seed_column", |args| {
        let name = args.first().and_then(|v| v.as_str()).unwrap_or_default();
        Ok(Value::from(format!("\"{name}\"")))
    });

    // `column_types` and `all_varchar` together: the listed column keeps its
    // explicit type and the rest become VARCHAR.
    let model = Value::from_serialize(BTreeMap::from([(
        "config",
        BTreeMap::from([
            ("all_varchar", Value::from(true)),
            (
                "column_types",
                Value::from_serialize(BTreeMap::from([("id", "integer")])),
            ),
        ]),
    )]));
    let agate_table = Value::from_serialize(BTreeMap::from([(
        "column_names",
        Value::from_serialize(["id", "status"]),
    )]));

    let ctx = harness
        .materialization_context("raw_orders", "")
        .relation_type(RelationType::Table)
        .with("model", model)
        .with("agate_table", agate_table)
        .build();

    let rendered = harness
        .render("{{ duckdb__create_csv_table(model, agate_table) }}", ctx)
        .expect("render should succeed");

    assert!(
        rendered.contains("\"id\" integer"),
        "column_types should win for the column it names, got: {rendered}"
    );
    assert!(
        rendered.contains("\"status\" VARCHAR"),
        "all_varchar should type the unnamed column VARCHAR, got: {rendered}"
    );
    assert!(
        !rendered.contains("bigint"),
        "all_varchar should replace the inferred type, got: {rendered}"
    );
}

#[test]
fn load_csv_rows_without_fast_inserts_in_batches() {
    let (harness, rendered) = render_load_csv_rows("2.0.0", false);

    let calls = harness.mock().observed_calls();
    calls.assert_not_called("load_dataframe");
    let insert = calls
        .to("add_query")
        .next()
        .expect("fast: false should insert through add_query");
    assert!(
        insert.args[0].to_string().contains("insert into"),
        "expected a batched insert, got: {}",
        insert.args[0]
    );
    assert!(
        rendered.contains("values") && rendered.contains("(?,?)"),
        "each row should use the adapter's binding char, got: {rendered}"
    );
}

mod on_schema_change {
    use super::*;

    fn harness() -> MacroTestHarness {
        MacroTestHarness::for_adapter(AdapterType::DuckDB)
            .load_all_macros()
            .build()
            .expect("harness should build")
    }

    fn column(name: &str, data_type: &str) -> Value {
        Value::from_object(Column::new(
            AdapterType::DuckDB,
            name.to_string(),
            data_type.to_string(),
            None,
            None,
            None,
        ))
    }

    fn render_diff(source: Vec<Value>, target: Vec<Value>) -> String {
        let ctx = BTreeMap::from([
            ("source".to_string(), Value::from(source)),
            ("target".to_string(), Value::from(target)),
        ]);
        harness()
            .render(
                "{{ diff_column_data_types(source, target) | map(attribute='column_name') | list }}",
                ctx,
            )
            .expect("diff should render")
    }

    /// https://github.com/dbt-labs/dbt/issues/16353
    #[test]
    fn same_types_in_different_spellings_are_not_changes() {
        let source = vec![
            column("id", "integer"),
            column("big", "bigint"),
            column("dbl", "double"),
            column("dec", "decimal(18, 3)"),
            column("txt", "VARCHAR"),
            column("dt", "date"),
            column("ts", "timestamp"),
            column("flg", "boolean"),
        ];
        let target = vec![
            column("id", "INTEGER"),
            column("big", "BIGINT"),
            column("dbl", "DOUBLE"),
            column("dec", "DECIMAL(18,3)"),
            column("txt", "VARCHAR"),
            column("dt", "DATE"),
            column("ts", "TIMESTAMP"),
            column("flg", "BOOLEAN"),
        ];
        assert_eq!(render_diff(source, target).trim(), "[]");
    }

    #[test]
    fn real_type_changes_are_still_reported() {
        let source = vec![
            column("id", "bigint"),
            column("dec", "decimal(18, 4)"),
            column("ts", "timestamptz"),
            column("same", "integer"),
        ];
        let target = vec![
            column("id", "INTEGER"),
            column("dec", "DECIMAL(18,3)"),
            column("ts", "TIMESTAMP"),
            column("same", "INTEGER"),
        ];
        assert_eq!(render_diff(source, target).trim(), "['id', 'dec', 'ts']");
    }

    fn render_name_diff(source: Vec<Value>, target: Vec<Value>) -> String {
        let ctx = BTreeMap::from([
            ("source".to_string(), Value::from(source)),
            ("target".to_string(), Value::from(target)),
        ]);
        harness()
            .render(
                "{{ diff_columns(source, target) | map(attribute='name') | list }}",
                ctx,
            )
            .expect("diff should render")
    }

    #[test]
    fn column_names_differing_only_in_ascii_case_are_the_same_column() {
        let source = vec![column("id", "integer"), column("Amount", "integer")];
        let target = vec![column("ID", "INTEGER"), column("amount", "INTEGER")];
        assert_eq!(
            render_name_diff(source.clone(), target.clone()).trim(),
            "[]"
        );
        assert_eq!(render_diff(source, target).trim(), "[]");
    }

    #[test]
    fn column_names_differing_in_non_ascii_case_are_different_columns() {
        let source = vec![column("É", "integer")];
        let target = vec![column("é", "INTEGER")];
        assert_eq!(render_name_diff(source, target).trim(), "['É']");
    }

    #[test]
    fn columns_really_missing_are_still_reported() {
        let source = vec![column("id", "integer"), column("newcol", "integer")];
        let target = vec![column("ID", "INTEGER"), column("flg", "BOOLEAN")];
        assert_eq!(
            render_name_diff(source.clone(), target.clone()).trim(),
            "['newcol']"
        );
        assert_eq!(render_name_diff(target, source).trim(), "['flg']");
    }

    #[test]
    fn columns_missing_on_either_side_are_not_type_changes() {
        let source = vec![column("only_source", "integer")];
        let target = vec![column("only_target", "VARCHAR")];
        assert_eq!(render_diff(source, target).trim(), "[]");
    }
}

// ---------------------------------------------------------------------------
// Amazon Athena catalog (catalogs.yml `type: athena`)
// ---------------------------------------------------------------------------

/// A harness and context for model `ath.main.orders` in an Athena catalog attached as
/// `ath`, with `location_root` `s3://bucket/dbt/`. `configs` answers `config.get`.
fn athena_harness(
    configs: BTreeMap<&'static str, Value>,
    relation_type: RelationType,
    extras: Vec<(&'static str, Value)>,
) -> (MacroTestHarness, BTreeMap<String, Value>) {
    let harness = build_harness("ath", "ducklake_demo");
    harness.mock().on("build_catalog_relation", |_| {
        Ok(athena_catalog_relation("ath"))
    });
    harness.mock().on("drop_relation", |_| Ok(Value::UNDEFINED));
    harness.mock().on("get_relation", |_| Ok(Value::from(())));

    let model = Value::from_serialize(BTreeMap::from([
        ("alias", Value::from("orders")),
        ("unique_id", Value::from("model.test_project.orders")),
        ("columns", Value::from(BTreeMap::<String, Value>::new())),
        ("language", Value::from("sql")),
        ("compiled_code", Value::from("select 1 as id")),
        ("config", Value::from(BTreeMap::<String, Value>::new())),
    ]));
    let config = Arc::new(MockJinjaObject::new());
    config.on("get", move |args| {
        let key = args.first().and_then(|v| v.as_str()).unwrap_or_default();
        let default = args.get(1).cloned().unwrap_or(Value::UNDEFINED);
        match key {
            "contract" => Ok(Value::from_serialize(BTreeMap::from([(
                "enforced".to_string(),
                Value::from(false),
            )]))),
            _ => Ok(configs.get(key).cloned().unwrap_or(default)),
        }
    });
    config.on("persist_column_docs", |_| Ok(Value::from(false)));
    config.on("persist_relation_docs", |_| Ok(Value::from(false)));
    config.set_attr("model", model.clone());

    let mut builder = harness
        .materialization_context("orders", "select 1 as id")
        .database("ath")
        .schema("main")
        .relation_type(relation_type)
        .config(Value::from_dyn_object(config))
        .with("model", model);
    for (key, value) in extras {
        builder = builder.with(key, value);
    }
    let ctx = builder.build();
    (harness, ctx)
}

#[test]
fn athena_table_properties_hive_table_with_format() {
    let (harness, ctx) = athena_harness(
        BTreeMap::from([
            ("table_type", Value::from("hive")),
            ("format", Value::from("textfile")),
        ]),
        RelationType::Table,
        vec![],
    );
    let rendered = harness
        .render("{{ duckdb__athena_table_properties(this) }}", ctx)
        .expect("render should succeed");
    assert!(rendered.contains("type = 'HIVE'"), "got: {rendered}");
    assert!(rendered.contains("format = 'textfile'"), "got: {rendered}");
    assert!(
        rendered.contains("location = 's3://bucket/dbt/main/orders/"),
        "got: {rendered}"
    );
}

/// `location` is the model's own table location: the incremental staging table must
/// not write there.
#[test]
fn athena_table_properties_location_applies_only_to_the_model_table() {
    let harness_relation = build_harness("ath", "ducklake_demo");
    let staging = harness_relation.relation(
        "ath",
        "dbt_temp",
        "orders__dbt_tmp",
        Some(RelationType::Table),
    );
    let (harness, ctx) = athena_harness(
        BTreeMap::from([("location", Value::from("s3://bucket/custom/orders/"))]),
        RelationType::Table,
        vec![("staging", RelationObject::new(staging).into_value())],
    );
    let rendered = harness
        .render(
            "{{ duckdb__athena_table_properties(this) }}|{{ duckdb__athena_table_properties(staging) }}",
            ctx,
        )
        .expect("render should succeed");
    let (model_table, staging_table) = rendered.split_once('|').unwrap();
    assert!(
        model_table.contains("location = 's3://bucket/custom/orders/'"),
        "got: {model_table}"
    );
    assert!(
        staging_table.contains("location = 's3://bucket/dbt/dbt_temp/orders__dbt_tmp/")
            && !staging_table.contains("custom"),
        "got: {staging_table}"
    );
}

#[test]
fn athena_table_properties_rejects_an_unknown_table_type() {
    let (harness, ctx) = athena_harness(
        BTreeMap::from([("table_type", Value::from("delta"))]),
        RelationType::Table,
        vec![],
    );
    let err = harness
        .render("{{ duckdb__athena_table_properties(this) }}", ctx)
        .expect_err("render should fail");
    assert!(
        format!("{err:?}").contains("Athena table_type must be 'iceberg' or 'hive'"),
        "got: {err:?}"
    );
}

/// Athena cannot rename a view: the shared create_or_replace_view() replaces it in
/// place and drops a table that is in the way. Like dbt-snowflake and dbt-bigquery, it
/// runs only the hooks inside the transaction.
#[test]
fn athena_view_materialization_replaces_in_place() {
    let hook = |sql: &str, transaction: bool| {
        Value::from_serialize(BTreeMap::from([
            ("sql", Value::from(sql)),
            ("transaction", Value::from(transaction)),
        ]))
    };
    let (mut harness, ctx) = athena_harness(
        BTreeMap::new(),
        RelationType::View,
        vec![
            (
                "pre_hooks",
                Value::from(vec![
                    hook("select 'pre outside'", false),
                    hook("select 'pre inside'", true),
                ]),
            ),
            (
                "post_hooks",
                Value::from(vec![
                    hook("select 'post inside'", true),
                    hook("select 'post outside'", false),
                ]),
            ),
        ],
    );
    let existing_table = harness.relation("ath", "main", "orders", Some(RelationType::Table));
    let existing_table = RelationObject::new(existing_table).into_value();
    harness
        .mock()
        .on("get_relation", move |_| Ok(existing_table.clone()));
    // Hooks render their SQL through `render`; these hooks hold plain SQL.
    harness
        .env_mut()
        .env
        .add_function("render", |sql: Value| Ok(sql));

    harness
        .render("{{ materialization_view_duckdb() }}", ctx)
        .expect("render should succeed");

    harness
        .mock()
        .observed_calls()
        .assert_not_called("rename_relation");
    assert_eq!(
        harness.mock().observed_calls().to("drop_relation").count(),
        1,
        "the table in the way must be dropped"
    );
    let executed = executed_sql(harness.mock()).join("\n");
    assert!(
        executed.contains("create or replace view"),
        "got: {executed}"
    );
    for hook in ["pre inside", "post inside"] {
        assert!(
            executed.contains(hook),
            "hook '{hook}' did not run, got: {executed}"
        );
    }
}

fn athena_seed_ctx(rows: Vec<Vec<Value>>) -> (MacroTestHarness, BTreeMap<String, Value>) {
    let (harness, mut ctx) = athena_harness(BTreeMap::new(), RelationType::Table, vec![]);
    for (method, value) in [
        ("get_seed_file_path", Value::from(SEED_FILE_PATH)),
        ("convert_type", Value::from("varchar")),
        ("get_binding_char", Value::from("?")),
    ] {
        harness.mock().on(method, move |_| Ok(value.clone()));
    }
    harness
        .mock()
        .on("load_dataframe", |_| Ok(Value::UNDEFINED));
    harness.mock().on("add_query", |_| Ok(Value::UNDEFINED));
    harness
        .mock()
        .on("convert_datetimes_to_strs", |args| Ok(args[0].clone()));
    harness.mock().on("quote_seed_column", |args| {
        Ok(args.first().cloned().unwrap_or(Value::UNDEFINED))
    });
    ctx.insert(
        "agate_table".to_string(),
        Value::from_serialize(BTreeMap::from([
            ("column_names", Value::from_serialize(["id", "note"])),
            ("rows", Value::from_serialize(rows)),
        ])),
    );
    (harness, ctx)
}

/// An Athena seed table is created with its table properties, so an empty CSV (for
/// which the seed materialization skips `load_csv_rows`) still gets its table.
#[test]
fn athena_seed_table_is_created_with_table_properties() {
    let (harness, ctx) = athena_seed_ctx(vec![]);
    harness
        .render("{{ duckdb__create_csv_table(model, agate_table) }}", ctx)
        .expect("render should succeed");

    let executed = executed_sql(harness.mock()).join("\n");
    assert!(
        executed.contains("create table") && executed.contains("type = 'ICEBERG'"),
        "an Athena seed table needs its table properties, got: {executed}"
    );
}

/// Athena refuses COPY and Arrow ingest into its tables, so seeds use batched INSERTs
/// even with `fast: true` (the default).
#[test]
fn athena_seed_rows_load_with_inserts_not_bulk_ingest() {
    let (harness, ctx) = athena_seed_ctx(vec![
        vec![Value::from(1), Value::from("a")],
        vec![Value::from(2), Value::from("b")],
    ]);
    harness
        .render("{{ duckdb__load_csv_rows(model, agate_table) }}", ctx)
        .expect("render should succeed");

    harness
        .mock()
        .observed_calls()
        .assert_not_called("load_dataframe");
    let inserts = harness.mock().observed_calls().to("add_query").count();
    assert_eq!(inserts, 1, "two narrow rows fit in one INSERT");
}

/// Athena rejects a query over 262144 bytes and the extension inlines bind values,
/// so wide rows get smaller batches.
#[test]
fn athena_seed_batches_wide_rows_under_the_query_length_limit() {
    let wide = "x".repeat(60_000);
    let rows = (0..3)
        .map(|i| vec![Value::from(i), Value::from(wide.as_str())])
        .collect();
    let (harness, ctx) = athena_seed_ctx(rows);
    harness
        .render("{{ duckdb__load_csv_rows(model, agate_table) }}", ctx)
        .expect("render should succeed");

    let inserts = harness.mock().observed_calls().to("add_query").count();
    assert_eq!(
        inserts, 3,
        "each 120k-character row must go in its own INSERT"
    );
}

/// The limit counts UTF-8 bytes, so a row of 4-byte characters is sized by its bytes:
/// four 80 KB rows would exceed it in one INSERT.
#[test]
fn athena_seed_batches_multibyte_rows_by_utf8_bytes() {
    let wide = "\u{1F600}".repeat(20_000);
    let rows = (0..4)
        .map(|i| vec![Value::from(i), Value::from(wide.as_str())])
        .collect();
    let (harness, ctx) = athena_seed_ctx(rows);
    harness
        .render("{{ duckdb__load_csv_rows(model, agate_table) }}", ctx)
        .expect("render should succeed");

    let inserts = harness.mock().observed_calls().to("add_query").count();
    assert_eq!(inserts, 2, "two 80 KB rows per INSERT stay under the limit");
}
