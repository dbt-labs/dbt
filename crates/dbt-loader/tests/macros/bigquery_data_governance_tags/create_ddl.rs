//! `bigquery__create_table_as` and `bigquery__create_view_as` on a model whose columns declare
//! `data_governance_tags`.

use super::*;

fn render_create_view_as(model: Value) -> FsResult<String> {
    let harness = build_harness();
    let config = Arc::new(MockJinjaObject::new());
    config.on("get", |args| {
        Ok(args.get(1).cloned().unwrap_or(Value::UNDEFINED))
    });
    harness.mock().on("get_view_options", |_| {
        Ok(Value::from(BTreeMap::<String, Value>::new()))
    });

    let ctx = BTreeMap::from([
        (
            "relation".to_string(),
            customers_relation(&harness, RelationType::View),
        ),
        ("model".to_string(), model),
        ("config".to_string(), Value::from_dyn_object(config)),
        ("dbt_version".to_string(), Value::from("2.0.0")),
    ]);
    harness.render(
        "{{ bigquery__create_view_as(relation, 'select 1 as email') }}",
        ctx,
    )
}

/// A view rejects tags even with `persist_docs.columns: false`, and with no `contract` config.
#[test]
fn data_governance_tags_create_view_as_rejects_tags_even_without_persist_docs() {
    let model = model_with(columns([("email", tagged(&[(DATA_CLASS, "email")]))]));
    let error = render_create_view_as(model)
        .expect_err("view with DGT must fail even without persist_docs")
        .to_string();
    assert!(
        error.contains("only supports on table columns"),
        "unexpected error: {error}"
    );
}

#[test]
fn data_governance_tags_create_view_as_allows_empty_clear() {
    let model = model_with(columns([("email", tagged(&[]))]));
    let sql = render_create_view_as(model).expect("view with empty clear [] must succeed");
    assert!(sql.contains("create or replace view"), "got: {sql}");
}

/// A column of a model with an enforced contract, tagged with a `my-project/data_class` value.
fn contracted_column(name: &str, tag_value: &str) -> Value {
    column([
        ("name", Value::from(name)),
        ("data_type", Value::from("STRING")),
        ("data_governance_tags", tag_list(&[(DATA_CLASS, tag_value)])),
    ])
}

fn contracted_model(columns: Value) -> Value {
    Value::from_serialize(BTreeMap::from([
        ("resource_type", Value::from("model")),
        ("constraints", Value::from(Vec::<Value>::new())),
        ("columns", columns),
    ]))
}

/// A harness whose adapter answers the calls that `bigquery__create_table_as` makes for a model
/// with an enforced contract. `catalog_relation` is what `adapter.build_catalog_relation`
/// returns and `table_options` what `adapter.get_table_options` returns.
fn contracted_table_harness(catalog_relation: Value, table_options: Value) -> MacroTestHarness {
    let dbt_namespace = Arc::new(MockJinjaObject::new());
    dbt_namespace.on("default__get_empty_schema_sql", |_| {
        Ok(Value::from("select cast(null as string) as email"))
    });
    let harness = harness_builder()
        .with_global("dbt", Value::from_dyn_object(dbt_namespace))
        .build()
        .expect("harness should build");

    let mock = harness.mock();
    mock.on("parse_partition_by", |_| Ok(Value::from(())));
    mock.on("build_catalog_relation", move |_| {
        Ok(catalog_relation.clone())
    });
    mock.on("get_table_options", move |_| Ok(table_options.clone()));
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
    harness
}

fn default_catalog_relation() -> Value {
    Value::from_serialize(BTreeMap::from([("table_format", "default")]))
}

fn no_table_options() -> Value {
    Value::from(BTreeMap::<String, Value>::new())
}

/// Renders `bigquery__create_table_as(temporary, relation, 'select 1 as email')`.
fn render_create_table_as(
    harness: &MacroTestHarness,
    temporary: bool,
    model: Value,
    config: Arc<MockJinjaObject>,
) -> FsResult<String> {
    config.set_attr("model", model.clone());
    let ctx = BTreeMap::from([
        (
            "relation".to_string(),
            customers_relation(harness, RelationType::Table),
        ),
        ("temporary".to_string(), Value::from(temporary)),
        ("model".to_string(), model),
        ("config".to_string(), Value::from_dyn_object(config)),
        ("dbt_version".to_string(), Value::from("2.0.0")),
        ("execute".to_string(), Value::from(true)),
    ]);
    harness.render(
        "{{ bigquery__create_table_as(temporary, relation, 'select 1 as email') }}",
        ctx,
    )
}

/// Stands in for `adapter.render_raw_columns_constraints`: renders each column with a marker
/// that tells whether the column still carries `data_governance_tags`.
fn render_columns_with_tag_marker(args: &[Value]) -> Result<Value, minijinja::Error> {
    let raw_columns = args
        .first()
        .and_then(|kwargs| kwargs.get_attr("raw_columns").ok())
        .expect("raw_columns kwarg");
    let rendered: Vec<Value> = ["email", "profile.ssn"]
        .into_iter()
        .map(|name| {
            let column = raw_columns
                .get_item(&Value::from(name))
                .expect("column should exist");
            let data_type = column
                .get_item(&Value::from("data_type"))
                .expect("data_type should be preserved");
            let has_tags = column
                .get_item(&Value::from("data_governance_tags"))
                .is_ok_and(|tags| !tags.is_undefined() && !tags.is_none());
            let marker = if has_tags { "WITH_DGT" } else { "NO_DGT" };
            Value::from(format!("{name} {data_type} {marker}"))
        })
        .collect();
    Ok(Value::from(rendered))
}

/// Renders the `CREATE TABLE` of a contracted model with a tagged top-level column and a tagged
/// nested field, as the permanent table or as the temporary table of an incremental run.
fn render_contracted_create_table_as(temporary: bool) -> String {
    let harness = contracted_table_harness(default_catalog_relation(), no_table_options());
    harness.mock().on(
        "render_raw_columns_constraints",
        render_columns_with_tag_marker,
    );
    let model = contracted_model(columns([
        ("email", contracted_column("email", "email")),
        ("profile.ssn", contracted_column("profile.ssn", "ssn")),
    ]));

    render_create_table_as(
        &harness,
        temporary,
        model,
        config_with_contract(contract(true)),
    )
    .expect("create_table_as should render")
}

#[test]
fn data_governance_tags_create_table_as_keeps_tags_on_permanent_table() {
    let sql = render_contracted_create_table_as(false);
    assert!(
        sql.contains("email STRING WITH_DGT") && sql.contains("profile.ssn STRING WITH_DGT"),
        "permanent table must keep data_governance_tags, got: {sql}"
    );
}

#[test]
fn data_governance_tags_create_table_as_omits_tags_on_temporary_table() {
    let sql = render_contracted_create_table_as(true);
    assert!(
        sql.contains("email STRING NO_DGT") && sql.contains("profile.ssn STRING NO_DGT"),
        "temporary table must omit data_governance_tags, got: {sql}"
    );
    assert!(
        !sql.contains("WITH_DGT"),
        "temporary table must not attach data_governance_tags, got: {sql}"
    );
}

/// BigLake Managed Iceberg tables keep the tags under an enforced contract.
#[test]
fn data_governance_tags_create_table_as_keeps_tags_on_managed_iceberg_table() {
    let catalog_relation = Value::from_serialize(BTreeMap::from([
        ("table_format", Value::from("iceberg")),
        ("lakehouse_catalog", Value::from(())),
        ("connection_id", Value::from(())),
    ]));
    let table_options = Value::from_serialize(BTreeMap::from([("table_format", "'iceberg'")]));
    let harness = contracted_table_harness(catalog_relation, table_options);
    harness.mock().on("render_raw_columns_constraints", |_| {
        Ok(Value::from(vec![
            r#"email STRING options(data_governance_tags=[("my-project/data_class", "email")])"#,
        ]))
    });
    let model = contracted_model(columns([("email", contracted_column("email", "email"))]));

    let sql = render_create_table_as(&harness, false, model, config_with_contract(contract(true)))
        .expect("iceberg table with DGT should render");

    assert!(
        sql.contains(r#"options(data_governance_tags=[("my-project/data_class", "email")])"#)
            && sql.contains("with connection default")
            && sql.contains("table_format='iceberg'"),
        "expected Iceberg DDL with DGT preserved, got: {sql}"
    );
}

/// A snapshot, or any caller with no `contract` config, renders cleanly.
#[test]
fn data_governance_tags_create_table_as_handles_missing_contract() {
    let harness = build_harness();
    let mock = harness.mock();
    mock.on("parse_partition_by", |_| Ok(Value::from(())));
    mock.on("build_catalog_relation", |_| Ok(default_catalog_relation()));
    mock.on("get_table_options", |_| Ok(no_table_options()));
    let model = Value::from_serialize(BTreeMap::from([("resource_type", "snapshot")]));
    let config = Arc::new(MockJinjaObject::new());
    config.on("get", |args| {
        Ok(args.get(1).cloned().unwrap_or(Value::UNDEFINED))
    });

    let sql = render_create_table_as(&harness, false, model, config)
        .expect("create_table_as with missing contract config must render cleanly");

    assert!(
        sql.contains("create table") && !sql.contains("or replace"),
        "expected snapshot CREATE TABLE without OR REPLACE, got: {sql}"
    );
}
