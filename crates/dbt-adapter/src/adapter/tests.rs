use std::collections::BTreeMap;
use std::path::Path;

use super::*;
use crate::adapter::Adapter;
use crate::adapter::adapter_impl::AdapterImpl;
use crate::sql_types::DefaultTypeOps;
use crate::stmt_splitter::DefaultStmtSplitter;
use dbt_adapter_core::AdapterType;

use dbt_common::cancellation::never_cancels;
use dbt_schemas::schemas::relations::{DEFAULT_DBT_QUOTING, DEFAULT_RESOLVED_QUOTING};
use indexmap::IndexMap;

/// Helper to call [Adapter::call_method_impl] with jinja-valued arguments.
fn dispatch_test(
    adapter: &Arc<Adapter>,
    name: &str,
    args: &[Value],
) -> Result<Value, minijinja::Error> {
    let env = minijinja::Environment::new();
    let state = State::new_for_env(&env);
    adapter.call_method_impl(&state, name, args, &[])
}

/// As `dispatch_test`, but with a `dialect` global standing in for the render
/// context a node that selected an adapter via `+adapter` would carry.
fn dispatch_test_with_dialect(
    adapter: &Arc<Adapter>,
    dialect: &str,
    name: &str,
    args: &[Value],
) -> Result<Value, minijinja::Error> {
    let mut env = minijinja::Environment::new();
    env.add_global(minijinja::constants::DIALECT, Value::from(dialect));
    let state = State::new_for_env(&env);
    adapter.call_method_impl(&state, name, args, &[])
}

/// Minimal listener that opts into introspective-hole rendering, standing in
/// for `dbt_jinja_utils::listener::SymbolicRenderingEventListener` (which
/// this crate doesn't depend on): `Adapter::call_method`'s Parse-mode
/// taint-wrapping is gated on a listener like this being present, so tests
/// asserting a result *is* tainted need one, matching how only
/// `JinjaRenderMode::Symbolic` behaves in production.
#[derive(Debug)]
struct TaintGateListener;

impl RenderingEventListener for TaintGateListener {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn name(&self) -> &str {
        "TaintGateListener"
    }

    fn on_macro_start(&self, _file_path: Option<&Path>, _line: &u32, _col: &u32, _offset: &u32) {}

    fn on_macro_stop(&self, _file_path: Option<&Path>, _line: &u32, _col: &u32, _offset: &u32) {}

    fn on_malicious_return(&self, _location: &minijinja::CodeLocation) {}

    fn on_function_start(&self) {}

    fn on_function_end(&self) {}

    fn wants_introspective_holes(&self) -> bool {
        true
    }
}

/// Create a Typed-phase DuckDB adapter backed by MockEngine.
fn make_duckdb_adapter() -> Arc<Adapter> {
    make_mock_adapter(AdapterType::DuckDB)
}

/// Create a parse-phase DuckDB adapter (returns defaults, no real execution).
fn make_duckdb_parse_adapter() -> Arc<Adapter> {
    let adapter = Adapter::new_parse_phase_adapter(
        AdapterType::DuckDB,
        dbt_yaml::Mapping::new(),
        DEFAULT_DBT_QUOTING,
        Arc::new(DefaultTypeOps::new(AdapterType::DuckDB)),
        None,
    );
    Arc::new(adapter)
}

/// Helper to build a minijinja dict Value from key-value pairs.
fn dict(pairs: &[(&str, &str)]) -> Value {
    let map: IndexMap<String, Value> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), Value::from(*v)))
        .collect();
    Value::from(map)
}

// -- external_root tests --------------------------------------------------

#[test]
fn test_external_root_default() {
    let adapter = make_duckdb_adapter();
    let result = dispatch_test(&adapter, "external_root", &[]).unwrap();
    assert_eq!(result.as_str().unwrap(), ".");
}

#[test]
fn get_csv_data_renders_timestamp_bounds_without_changing_other_columns() {
    use arrow_array::{
        Array, ArrayRef, FixedSizeListArray, Int64Array, RecordBatch, StringArray, StructArray,
        UInt32Array,
    };
    use arrow_schema::{DataType, Field};

    let datetime = chrono::NaiveDate::from_ymd_opt(2500, 1, 2)
        .unwrap()
        .and_hms_nano_opt(3, 4, 5, 123_456_789)
        .unwrap()
        .and_utc();
    let fields = vec![
        Field::new("epoch_second", DataType::Int64, true),
        Field::new("nano_of_second", DataType::UInt32, true),
    ];
    let bounds = Arc::new(StructArray::new(
        fields.into(),
        vec![
            Arc::new(Int64Array::from(vec![datetime.timestamp(), 0])) as ArrayRef,
            Arc::new(UInt32Array::from(vec![123_456_789, 0])) as ArrayRef,
        ],
        None,
    ));
    let timestamps = Arc::new(FixedSizeListArray::new(
        Arc::new(Field::new(
            "timestamp_ntz:9",
            bounds.data_type().clone(),
            true,
        )),
        1,
        bounds,
        Some(arrow::buffer::NullBuffer::from(vec![true, false])),
    )) as ArrayRef;
    let batch = Arc::new(
        RecordBatch::try_from_iter([
            ("created_at", Arc::clone(&timestamps)),
            ("id", Arc::new(Int64Array::from(vec![7, 8])) as ArrayRef),
            (
                "label",
                Arc::new(StringArray::from(vec!["a,b", "c"])) as ArrayRef,
            ),
        ])
        .unwrap(),
    );
    let table = Arc::new(AgateTable::from_record_batch(Arc::clone(&batch)));
    let csv = dispatch_test(&make_duckdb_adapter(), "get_csv_data", &[table.to_value()]).unwrap();
    assert_eq!(
        csv.as_str(),
        Some("2500-01-02T03:04:05.123456789,7,\"a,b\"\n,8,c\n")
    );
    assert!(Arc::ptr_eq(
        table.original_record_batch().column(0),
        &timestamps
    ));

    let nested = Arc::new(StructArray::from(vec![(
        Arc::new(Field::new("n", DataType::Int64, true)),
        Arc::new(Int64Array::from(vec![1])) as ArrayRef,
    )])) as ArrayRef;
    let table = AgateTable::from_record_batch(Arc::new(
        RecordBatch::try_from_iter([("ordinary_struct", nested)]).unwrap(),
    ));
    assert!(
        dispatch_test(
            &make_duckdb_adapter(),
            "get_csv_data",
            &[table.into_value()]
        )
        .is_err()
    );
}

#[test]
fn get_csv_data_keeps_timestamp_session_zone_and_fixed_offset() {
    use arrow_array::{
        Array, ArrayRef, FixedSizeListArray, Int32Array, Int64Array, RecordBatch, StructArray,
        UInt32Array,
    };
    use arrow_schema::{DataType, Field};

    let timestamps = ["ltz", "tz"].map(|kind| {
        let mut fields = vec![
            Field::new("epoch_second", DataType::Int64, true),
            Field::new("nano_of_second", DataType::UInt32, true),
        ];
        let mut values: Vec<ArrayRef> = vec![
            Arc::new(Int64Array::from(vec![1_704_067_200])),
            Arc::new(UInt32Array::from(vec![123_456_789])),
        ];
        if kind == "tz" {
            fields.push(Field::new("offset_seconds", DataType::Int32, true));
            values.push(Arc::new(Int32Array::from(vec![19_800])));
        }
        let values = Arc::new(StructArray::new(fields.into(), values, None));
        let field = Field::new(
            format!("timestamp_{kind}:9"),
            values.data_type().clone(),
            true,
        )
        .with_metadata(HashMap::from([(
            "timezone".to_owned(),
            "America/Los_Angeles".to_owned(),
        )]));
        Arc::new(FixedSizeListArray::new(Arc::new(field), 1, values, None)) as ArrayRef
    });
    let table = AgateTable::from_record_batch(Arc::new(
        RecordBatch::try_from_iter([
            ("local", Arc::clone(&timestamps[0])),
            ("offset", Arc::clone(&timestamps[1])),
        ])
        .unwrap(),
    ));
    let csv = dispatch_test(
        &make_duckdb_adapter(),
        "get_csv_data",
        &[table.into_value()],
    )
    .unwrap();
    assert_eq!(
        csv.as_str(),
        Some("2023-12-31T16:00:00.123456789-08:00,2024-01-01T05:30:00.123456789+05:30\n")
    );
}

// TODO: test external_root with custom config once MockAdapter supports custom AdapterConfig

// -- external_write_options tests (ported from dbt-duckdb test_external_utils.py) --

#[test]
fn test_external_write_options_csv_inferred() {
    let adapter = make_duckdb_adapter();
    let result = dispatch_test(
        &adapter,
        "external_write_options",
        &[Value::from("/tmp/test.csv"), dict(&[])],
    )
    .unwrap();
    assert_eq!(result.as_str().unwrap(), "format csv, header 1");
}

#[test]
fn test_external_write_options_parquet_with_codec() {
    let adapter = make_duckdb_adapter();
    let result = dispatch_test(
        &adapter,
        "external_write_options",
        &[Value::from("./foo.parquet"), dict(&[("codec", "zstd")])],
    )
    .unwrap();
    assert_eq!(result.as_str().unwrap(), "codec zstd, format parquet");
}

#[test]
fn test_external_write_options_delimiter_infers_csv() {
    let adapter = make_duckdb_adapter();
    let result = dispatch_test(
        &adapter,
        "external_write_options",
        &[
            Value::from("bar"),
            dict(&[("delimiter", "|"), ("header", "0")]),
        ],
    )
    .unwrap();
    assert_eq!(
        result.as_str().unwrap(),
        "delimiter '|', header 0, format csv"
    );
}

#[test]
fn test_external_write_options_partition_by_single() {
    let adapter = make_duckdb_adapter();
    let result = dispatch_test(
        &adapter,
        "external_write_options",
        &[Value::from("a.parquet"), dict(&[("partition_by", "ds")])],
    )
    .unwrap();
    assert_eq!(result.as_str().unwrap(), "partition_by ds, format parquet");
}

#[test]
fn test_external_write_options_partition_by_multi_adds_parens() {
    let adapter = make_duckdb_adapter();
    let result = dispatch_test(
        &adapter,
        "external_write_options",
        &[
            Value::from("b.csv"),
            dict(&[("partition_by", "ds,category")]),
        ],
    )
    .unwrap();
    assert_eq!(
        result.as_str().unwrap(),
        "partition_by (ds,category), format csv, header 1"
    );
}

#[test]
fn test_external_write_options_null_quoted() {
    let adapter = make_duckdb_adapter();
    let result = dispatch_test(
        &adapter,
        "external_write_options",
        &[Value::from("/path/to/c.csv"), dict(&[("null", "\\N")])],
    )
    .unwrap();
    assert_eq!(result.as_str().unwrap(), "null '\\N', format csv, header 1");
}

// -- external_read_location tests (ported from dbt-duckdb test_external_utils.py) --

#[test]
fn test_external_read_location_no_partition() {
    let adapter = make_duckdb_adapter();
    let result = dispatch_test(
        &adapter,
        "external_read_location",
        &[
            Value::from("bar"),
            dict(&[("format", "csv"), ("delimiter", "|"), ("header", "0")]),
        ],
    )
    .unwrap();
    assert_eq!(result.as_str().unwrap(), "bar");
}

#[test]
fn test_external_read_location_single_partition() {
    let adapter = make_duckdb_adapter();
    let result = dispatch_test(
        &adapter,
        "external_read_location",
        &[
            Value::from("/tmp/a"),
            dict(&[("partition_by", "ds"), ("format", "parquet")]),
        ],
    )
    .unwrap();
    assert_eq!(result.as_str().unwrap(), "/tmp/a/*/*.parquet");
}

#[test]
fn test_external_read_location_multi_partition() {
    let adapter = make_duckdb_adapter();
    let result = dispatch_test(
        &adapter,
        "external_read_location",
        &[Value::from("b"), dict(&[("partition_by", "ds,category")])],
    )
    .unwrap();
    assert_eq!(result.as_str().unwrap(), "b/*/*/*.parquet");
}

fn make_adapter_with_truthy_nulls(adapter_type: AdapterType) -> Arc<Adapter> {
    let concrete = AdapterImpl::new_mock(
        adapter_type,
        BTreeMap::from([(
            "enable_truthy_nulls_equals_macro".to_string(),
            Value::from(true),
        )]),
        DEFAULT_RESOLVED_QUOTING,
        Arc::new(DefaultTypeOps::new(adapter_type)),
        Arc::new(DefaultStmtSplitter),
    );
    Arc::new(Adapter::new(Arc::new(concrete), None, never_cancels()))
}

/// Create a Typed-phase mock adapter for the given adapter type (no behavior flags).
fn make_mock_adapter(adapter_type: AdapterType) -> Arc<Adapter> {
    let concrete = AdapterImpl::new_mock(
        adapter_type,
        BTreeMap::new(),
        DEFAULT_RESOLVED_QUOTING,
        Arc::new(DefaultTypeOps::new(adapter_type)),
        Arc::new(DefaultStmtSplitter),
    );
    Arc::new(Adapter::new(Arc::new(concrete), None, never_cancels()))
}

#[dbt_runtime::worker_test]
fn test_completed_routine_listing_is_reused() {
    use crate::relation::do_create_relation;
    use dbt_schemas_core::dbt_types::RelationType;

    let adapter = make_mock_adapter(AdapterType::Bigquery);
    let Typed { adapter: concrete } = &adapter.inner else {
        unreachable!();
    };
    let cache = concrete.engine().relation_cache();
    cache.set_project_has_functions(true);
    let routine: Arc<dyn BaseRelation> = do_create_relation(
        AdapterType::Bigquery,
        "my_project".to_string(),
        "my_dataset".to_string(),
        Some("add_one".to_string()),
        Some(RelationType::Function),
        DEFAULT_RESOLVED_QUOTING,
    )
    .unwrap()
    .into();
    let schema = CatalogAndSchema::from(routine.as_ref());
    let env = minijinja::Environment::new();
    let state = State::new_for_env(&env);

    for routines in [vec![], vec![routine.clone()]] {
        let has_routine = !routines.is_empty();
        cache.insert_schema(schema.clone(), vec![]);
        assert!(cache.get_relation(routine.as_ref()).is_none());

        cache.insert_routines(&schema, routines);
        let result = adapter
            .cache_routines_and_get_relation(&state, routine.as_ref())
            .unwrap();
        if has_routine {
            let value = result.expect("the completed listing must return the requested routine");
            let cached = downcast_value_to_dyn_base_relation(&value).unwrap();
            assert_eq!(cached.relation_type(), Some(RelationType::Function));
            assert_eq!(cached.identifier(), routine.identifier());
        } else {
            assert!(result.is_none());
        }
    }
}

#[test]
fn test_render_equals_flag_off_returns_simple_eq() {
    let adapter = make_duckdb_adapter();
    let result = dispatch_test(
        &adapter,
        "render_equals",
        &[Value::from("a"), Value::from("b")],
    )
    .unwrap();
    assert_eq!(result.as_str().unwrap(), "(a = b)");
}

#[test]
fn test_render_equals_parse_mode_returns_simple_eq() {
    let adapter = make_duckdb_parse_adapter();
    let result = dispatch_test(
        &adapter,
        "render_equals",
        &[Value::from("a"), Value::from("b")],
    )
    .unwrap();
    assert_eq!(result.as_str().unwrap(), "(a = b)");
}

#[test]
fn test_render_equals_flag_on_snowflake_is_not_distinct_from() {
    let adapter = make_adapter_with_truthy_nulls(AdapterType::Snowflake);
    let result = dispatch_test(
        &adapter,
        "render_equals",
        &[Value::from("a"), Value::from("b")],
    )
    .unwrap();
    assert_eq!(result.as_str().unwrap(), "(a IS NOT DISTINCT FROM b)");
}

#[test]
fn test_render_equals_flag_on_bigquery_is_not_distinct_from() {
    let adapter = make_adapter_with_truthy_nulls(AdapterType::Bigquery);
    let result = dispatch_test(
        &adapter,
        "render_equals",
        &[Value::from("a"), Value::from("b")],
    )
    .unwrap();
    assert_eq!(result.as_str().unwrap(), "(a IS NOT DISTINCT FROM b)");
}

#[test]
fn test_render_equals_flag_on_postgres_is_not_distinct_from() {
    let adapter = make_adapter_with_truthy_nulls(AdapterType::Postgres);
    let result = dispatch_test(
        &adapter,
        "render_equals",
        &[Value::from("a"), Value::from("b")],
    )
    .unwrap();
    assert_eq!(result.as_str().unwrap(), "(a IS NOT DISTINCT FROM b)");
}

#[test]
fn test_render_equals_flag_on_redshift_is_not_distinct_from() {
    let adapter = make_adapter_with_truthy_nulls(AdapterType::Redshift);
    let result = dispatch_test(
        &adapter,
        "render_equals",
        &[Value::from("a"), Value::from("b")],
    )
    .unwrap();
    assert_eq!(result.as_str().unwrap(), "(a IS NOT DISTINCT FROM b)");
}

#[test]
fn test_render_equals_flag_on_duckdb_is_not_distinct_from() {
    let adapter = make_adapter_with_truthy_nulls(AdapterType::DuckDB);
    let result = dispatch_test(
        &adapter,
        "render_equals",
        &[Value::from("a"), Value::from("b")],
    )
    .unwrap();
    assert_eq!(result.as_str().unwrap(), "(a IS NOT DISTINCT FROM b)");
}

#[test]
fn test_render_equals_flag_on_databricks_is_not_distinct_from() {
    let adapter = make_adapter_with_truthy_nulls(AdapterType::Databricks);
    let result = dispatch_test(
        &adapter,
        "render_equals",
        &[Value::from("a"), Value::from("b")],
    )
    .unwrap();
    assert_eq!(result.as_str().unwrap(), "(a IS NOT DISTINCT FROM b)");
}

/// `LakeCompute` defines no null-comparison form of its own, so it must answer as
/// DuckDB. It previously fell into the `_` arm and emitted the verbose
/// `case when ... end = 0` form.
#[test]
fn test_render_equals_flag_on_lake_compute_matches_duckdb() {
    let adapter = make_adapter_with_truthy_nulls(AdapterType::LakeCompute);
    let result = dispatch_test(
        &adapter,
        "render_equals",
        &[Value::from("a"), Value::from("b")],
    )
    .unwrap();
    assert_eq!(result.as_str().unwrap(), "(a IS NOT DISTINCT FROM b)");
}

// -- location_exists tests ------------------------------------------------

#[test]
fn test_location_exists_parse_mode_returns_false() {
    let adapter = make_duckdb_parse_adapter();
    let result = dispatch_test(
        &adapter,
        "location_exists",
        &[Value::from("/nonexistent/path")],
    )
    .unwrap();
    assert_eq!(result, Value::from(false));
}

// -- parse-mode arg permissiveness ----------------------------------------
//
// Python `@available.parse_*` decorators short-circuit at parse time without
// inspecting argument types; macros that pass the "wrong" thing should still
// receive the canned value. These tests pin that invariant: at parse time,
// mistyped args do not raise — the Parse arm returns the canned response.

#[test]
fn test_parse_mode_accepts_mistyped_args_drop_relation() {
    let adapter = make_duckdb_parse_adapter();
    // drop_relation expects a BaseRelation; passing an integer would error at
    // dispatch time pre-refactor. Parse mode must now ignore arg types.
    let result = dispatch_test(&adapter, "drop_relation", &[Value::from(42)]).unwrap();
    assert!(result.is_none());
}

#[test]
fn test_parse_mode_accepts_mistyped_args_check_schema_exists() {
    let adapter = make_duckdb_parse_adapter();
    // check_schema_exists expects two strings; passing an int + list should not
    // error at parse time — Parse arm returns the canned `true`.
    let result = dispatch_test(
        &adapter,
        "check_schema_exists",
        &[Value::from(42), Value::from(vec![Value::from("oops")])],
    )
    .unwrap();
    assert_eq!(result, Value::from(true));
}

#[test]
fn test_parse_mode_accepts_mistyped_args_list_relations_without_caching() {
    let adapter = make_duckdb_parse_adapter();
    // list_relations_without_caching expects a BaseRelation; pass a string instead.
    let result = dispatch_test(
        &adapter,
        "list_relations_without_caching",
        &[Value::from("oops")],
    )
    .unwrap();
    // Parse-mode returns an empty list
    assert!(result.try_iter().unwrap().next().is_none());
}

#[dbt_runtime::worker_test]
fn test_get_relation_dispatch_spark_absent_database() {
    // Exercises the full `"get_relation"` arm of `call_method_impl` (arg parsing + per-adapter
    // database resolution + handoff to `get_relation`) for the absent-database (`none`) case,
    // covering every branch of the inline resolution. An absent database is tolerated for every
    // adapter, matching dbt-core: `adapter.get_relation(database=none, ...)` returns a relation
    // rather than raising (verified against dbt-core / dbt-duckdb, which returns `None`).
    let args = [
        Value::from(()), // database: none
        Value::from("my_schema"),
        Value::from("my_table"),
    ];

    // Spark: no catalog -> resolves to the empty default and a relation is still returned.
    let result = dispatch_test(
        &make_mock_adapter(AdapterType::Spark),
        "get_relation",
        &args,
    )
    .unwrap();
    assert!(!result.is_none() && !result.is_undefined());

    // Databricks: substitutes its default catalog -> a relation is returned.
    let result = dispatch_test(
        &make_mock_adapter(AdapterType::Databricks),
        "get_relation",
        &args,
    )
    .unwrap();
    assert!(!result.is_none() && !result.is_undefined());

    // Every other adapter tolerates an absent database (defaults to `""`) rather than erroring,
    // matching dbt-core's duck-typed `get_relation`.
    let result = dispatch_test(
        &make_mock_adapter(AdapterType::DuckDB),
        "get_relation",
        &args,
    )
    .unwrap();
    assert!(!result.is_none() && !result.is_undefined());
}

// -- introspective taint wiring --------------------------------------------
//
// `Adapter::call_method` (the `Object` trait method, as opposed to
// `call_method_impl` which `dispatch_test` above calls directly and which
// bypasses this wrapping) taints the return value of every method in
// `INTROSPECTIVE_METHODS` when running in `Parse` mode. This is what lets
// `JinjaRenderMode::Symbolic` hole-punch introspective results instead of
// silently rendering the Parse-mode stub as if it were real.

fn call_method_test(
    adapter: &Arc<Adapter>,
    name: &str,
    args: &[Value],
) -> Result<Value, minijinja::Error> {
    let env = minijinja::Environment::new();
    let state = State::new_for_env(&env);
    let listener: Rc<dyn RenderingEventListener> = Rc::new(TaintGateListener);
    adapter.call_method(&state, name, args, &[listener])
}

#[test]
fn test_parse_mode_execute_result_is_tainted() {
    let adapter = make_duckdb_parse_adapter();
    let result = call_method_test(&adapter, "execute", &[Value::from("select 1")]).unwrap();
    assert!(result.is_introspective_stub());
}

#[test]
fn test_parse_mode_execute_result_is_not_tainted_without_an_opted_in_listener() {
    // Regression test: taint-wrapping is gated on a listener actually
    // wanting introspective holes (only `JinjaRenderMode::Symbolic`'s does).
    // Wrapping unconditionally changes the value's `ValueRepr` from
    // whatever primitive it really is (e.g. `None`) to `Object` for *every*
    // render mode, which silently broke plain `{% if not
    // adapter.get_relation(...) %}`/`is none`-style checks that never touch
    // taint at all -- `Value::is_none()` can't see through an `Object`
    // wrapper no matter what `IntrospectiveValue` overrides.
    let adapter = make_duckdb_parse_adapter();
    let env = minijinja::Environment::new();
    let state = State::new_for_env(&env);
    let result = adapter
        .call_method(&state, "execute", &[Value::from("select 1")], &[])
        .unwrap();
    assert!(!result.is_introspective_stub());
}

#[test]
fn test_parse_mode_get_columns_in_relation_result_is_tainted() {
    let adapter = make_duckdb_parse_adapter();
    let relation = dispatch_test(
        &adapter,
        "get_relation",
        &[
            Value::from("db"),
            Value::from("schema"),
            Value::from("my_table"),
        ],
    )
    .unwrap();
    let result = call_method_test(&adapter, "get_columns_in_relation", &[relation]).unwrap();
    assert!(result.is_introspective_stub());
}

#[test]
fn test_parse_mode_get_columns_in_relation_accepts_string() {
    let adapter = make_duckdb_parse_adapter();
    let result = call_method_test(
        &adapter,
        "get_columns_in_relation",
        &[Value::from("relation_name")],
    )
    .unwrap();
    assert!(result.is_introspective_stub());
}

#[test]
fn test_runtime_get_columns_in_relation_rejects_string() {
    let adapter = make_duckdb_adapter();
    let err = dispatch_test(
        &adapter,
        "get_columns_in_relation",
        &[Value::from("relation_name")],
    )
    .unwrap_err();
    assert_eq!(err.detail(), Some("relation must be an object"));
}

#[test]
fn fixture_columns_are_scoped_to_each_render() {
    let adapter = make_duckdb_adapter();
    let relation = dispatch_test(
        &make_duckdb_parse_adapter(),
        "get_relation",
        &[
            Value::from("db"),
            Value::from("schema"),
            Value::from("input"),
        ],
    )
    .unwrap();
    let key = downcast_value_to_dyn_base_relation(&relation)
        .unwrap()
        .semantic_fqn();
    let environments = ["ALPHA", "BETA"].map(|name| {
        let mut env = minijinja::Environment::new();
        let column = crate::Column::new(
            AdapterType::DuckDB,
            name.to_string(),
            "text".to_string(),
            Some(256),
            None,
            None,
        );
        let columns = Value::from(vec![Value::from_object(column)]);
        env.add_global(
            UNIT_TEST_FIXTURE_COLUMNS,
            Value::from_iter([(
                key.clone(),
                fixture_columns::lazy_fixture_columns(move || Ok(columns.clone())),
            )]),
        );
        env
    });
    for index in [0, 1, 0] {
        let state = State::new_for_env(&environments[index]);
        let columns = adapter
            .call_method_impl(
                &state,
                "get_columns_in_relation",
                std::slice::from_ref(&relation),
                &[],
            )
            .unwrap();
        assert_eq!(
            columns
                .get_item(&Value::from(0))
                .unwrap()
                .get_attr("name")
                .unwrap()
                .as_str(),
            Some(["ALPHA", "BETA"][index])
        );
    }
    // Neither render may overwrite the adapter's ordinary metadata lookup.
    let columns = dispatch_test(&adapter, "get_columns_in_relation", &[relation]).unwrap();
    assert_eq!(
        columns
            .get_item(&Value::from(0))
            .unwrap()
            .get_attr("name")
            .unwrap()
            .as_str(),
        Some("one")
    );
}

#[test]
fn test_parse_mode_get_relation_result_is_tainted() {
    let adapter = make_duckdb_parse_adapter();
    let result = call_method_test(
        &adapter,
        "get_relation",
        &[
            Value::from("db"),
            Value::from("schema"),
            Value::from("my_table"),
        ],
    )
    .unwrap();
    assert!(result.is_introspective_stub());
}

#[test]
fn test_parse_mode_non_introspective_method_is_not_tainted() {
    let adapter = make_duckdb_parse_adapter();
    let result = call_method_test(
        &adapter,
        "check_schema_exists",
        &[Value::from("db"), Value::from("schema")],
    )
    .unwrap();
    assert!(!result.is_introspective_stub());
}

#[dbt_runtime::worker_test]
fn test_typed_mode_execute_result_is_not_tainted() {
    let adapter = make_duckdb_adapter();
    let result = call_method_test(&adapter, "execute", &[Value::from("select 1")]).unwrap();
    assert!(!result.is_introspective_stub());
}

/// `adapter.type()` must report the adapter the *node* runs on. Model bodies
/// branch on it, so a node that selected a `lakecompute` adapter seeing the
/// target's default would take the wrong branch.
#[test]
fn adapter_type_follows_the_nodes_selected_dialect() {
    let adapter = make_duckdb_adapter();

    // No selection: the adapter's own type.
    let default = dispatch_test(&adapter, "type", &[]).unwrap();
    assert_eq!(default.as_str().unwrap(), "duckdb");

    // Selection: the node's dialect wins.
    let selected = dispatch_test_with_dialect(&adapter, "lakecompute", "type", &[]).unwrap();
    assert_eq!(selected.as_str().unwrap(), "lakecompute");
}

/// An unparseable or absent dialect must fall back to the adapter's own type
/// rather than erroring or silently reporting something else.
#[test]
fn adapter_type_falls_back_on_an_unknown_dialect() {
    let adapter = make_duckdb_adapter();

    let result = dispatch_test_with_dialect(&adapter, "not_an_adapter", "type", &[]).unwrap();
    assert_eq!(result.as_str().unwrap(), "duckdb");
}

#[test]
fn adapter_quote_follows_the_nodes_selected_dialect() {
    let adapter = make_duckdb_parse_adapter();
    for (dialect, expected) in [
        ("bigquery", "`x`"),
        ("databricks", "`x`"),
        ("snowflake", "\"x\""),
        ("not_an_adapter", "\"x\""),
    ] {
        let quoted =
            dispatch_test_with_dialect(&adapter, dialect, "quote", &[Value::from("x")]).unwrap();
        assert_eq!(quoted.as_str(), Some(expected), "{dialect}");
    }
}

#[test]
fn test_statement_macro_does_not_crash_in_symbolic_lint_mode() {
    // Regression test: `JinjaRenderMode::Symbolic` forces `execute = true` so
    // macros guarded by `{% if not execute %}`/`{% if execute %}` take their
    // real (introspective) branch instead of a hardcoded default -- relying
    // on `Adapter::call_method`'s Parse-mode taint-wrapping (see
    // `test_parse_mode_execute_result_is_tainted`) plus tuple-unpack taint
    // propagation (`IntrospectiveValue::unpack`) to keep that branch safe.
    // dbt's own `statement()` macro is the canonical case this must handle:
    // `{% set res, table = adapter.execute(...) %}` inside a real
    // `{% if execute %}` block, invoked via `{% call statement() %}`.
    // Before the taint/unpack fix, this failed with "cannot unpack: sequence
    // of wrong length (expected 2, got 1)".
    let adapter = make_duckdb_parse_adapter();
    let env = minijinja::Environment::new();
    let listener: Rc<dyn RenderingEventListener> = Rc::new(TaintGateListener);
    let source = "\
{%- macro statement(name=None, fetch_result=False, auto_begin=True, language='sql') -%}
  {%- if execute -%}
    {%- set compiled_code = caller() -%}
    {%- if language == 'sql' -%}
      {%- set res, table = adapter.execute(compiled_code, auto_begin=auto_begin, fetch=fetch_result) -%}
    {%- endif -%}
  {%- endif -%}
{%- endmacro -%}
{%- call statement('run_query_statement', fetch_result=true) -%}
select 1
{%- endcall -%}";
    let result = env.render_str(
        source,
        minijinja::context! {
            execute => true,
            adapter => Value::from_object(adapter.as_ref().clone()),
        },
        &[listener],
    );

    assert!(result.is_ok(), "{:?}", result.err());
}

#[test]
fn test_parse_mode_call_with_tainted_argument_short_circuits_instead_of_erroring() {
    // Regression test: `quote()` isn't itself introspective (it's a pure
    // string transform, not in `INTROSPECTIVE_METHODS`), but it's commonly
    // called with an identifier drawn from an already-tainted result (e.g. a
    // column name from `get_columns_in_relation()`). Before this fix,
    // `call_method_impl`'s `ArgsIter::next_arg::<&str>()` hard-failed with
    // "argument 'identifier' to quote() has incompatible type
    // IntrospectiveValue; value is not a string" because the tainted arg is
    // an `Object`, not a real `&str`, and `Adapter::call_method` called the
    // real impl regardless of argument taint.
    let adapter = make_duckdb_parse_adapter();
    let tainted_relation = call_method_test(
        &adapter,
        "get_relation",
        &[
            Value::from("db"),
            Value::from("schema"),
            Value::from("my_table"),
        ],
    )
    .unwrap();
    assert!(tainted_relation.is_introspective_stub());

    let result = call_method_test(&adapter, "quote", &[tainted_relation]).unwrap();
    assert!(result.is_introspective_stub());
}

#[test]
fn test_check_schema_exists_tolerates_none_database() {
    let adapter = make_duckdb_adapter();
    let err = dispatch_test(
        &adapter,
        "check_schema_exists",
        &[Value::from(()), Value::from("main")],
    )
    .unwrap_err();
    let message = err.to_string();
    assert!(
        !message.contains("incompatible type"),
        "database=none should not fail argument type conversion, got: {message}"
    );
    assert!(
        message.contains("template not found") || message.contains("check_schema_exists"),
        "expected a macro-lookup failure past arg parsing, got: {message}"
    );
}

/// A statement that fails after `BEGIN` leaves the session's transaction state unknown, so the
/// connection must be discarded instead of being parked in the thread-local for the next node.
mod stmt_txn {
    use std::cell::RefCell;
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use adbc_core::PartitionedResult;
    use adbc_core::error::{Error, Result, Status};
    use adbc_core::options::{ObjectDepth, OptionConnection, OptionStatement, OptionValue};
    use arrow_array::{Int64Array, RecordBatch, RecordBatchIterator, RecordBatchReader};
    use arrow_schema::{ArrowError, DataType, Field, Schema, SchemaRef};
    use dbt_adapter_core::AdapterType;
    use dbt_adbc::bigquery::{
        ERROR_DETAIL_JOB_CREATION_TIMEOUT_JOB_ID, QUERY_JOB_CREATION_TIMEOUT, QUERY_JOB_ID,
    };
    use dbt_adbc::{Connection, QueryCtx, Statement};
    use dbt_auth::auth_for_backend;
    use dbt_common::cancellation::CancellationToken;
    use dbt_common::{AdapterResult, FsResult};
    use dbt_yaml::Mapping;
    use minijinja::{State, Value};

    use std::collections::HashMap;

    use dbt_adbc as adbc;
    use dbt_agate::AgateTable;

    use crate::adapter::{Adapter, NodeOverride};
    use crate::response::AdapterResponse;

    use crate::adapter::adapter_factory::backend_of;
    use crate::adapter::adapter_impl::AdapterImpl;
    use crate::cache::RelationCache;
    use crate::config::AdapterConfig;
    use crate::connection::{
        ConnectionGuard, borrow_tlocal_connection_impl, drop_thread_local_connection,
        open_transaction, tlocal_slot_occupied,
    };
    use crate::engine::query_comment::QueryCommentConfig;
    use crate::engine::{AdapterEngine, AdbcEngine, CloudProjectIds, execute_query_with_retry};
    use crate::sql_types::DefaultTypeOps;
    use crate::stmt_splitter::DefaultStmtSplitter;
    use dbt_schemas::schemas::relations::SNOWFLAKE_RESOLVED_QUOTING;

    /// What the driver reports once the client gives up on a request.
    const TIMEOUT_MESSAGE: &str = "timeout after 10m0s and 8 attempts. HTTP Status: 503";

    /// SQL that makes [`ScriptedConnection`] fail with [`TIMEOUT_MESSAGE`].
    const FAILING_SQL: &str = "select 'times out'";

    /// Rows [`ScriptedConnection`] reports for an `insert`.
    const INSERTED_ROWS: i64 = 3;

    /// Query ids [`ScriptedConnection`] reports for an `insert` and for any other statement.
    const INSERT_QUERY_ID: &str = "insert-query-id";
    const OTHER_QUERY_ID: &str = "other-query-id";

    /// What Redshift reports for a missing schema. The query retry treats it as transient.
    const MISSING_SCHEMA_MESSAGE: &str = "ERROR: schema \"s\" does not exist (SQLSTATE 3F000)";

    /// SQL that makes [`ScriptedConnection`] fail with [`MISSING_SCHEMA_MESSAGE`].
    const RETRYABLE_SQL: &str = "select 'missing schema'";

    fn failure_message(sql: &str) -> Option<&'static str> {
        match sql {
            FAILING_SQL => Some(TIMEOUT_MESSAGE),
            RETRYABLE_SQL => Some(MISSING_SCHEMA_MESSAGE),
            _ => None,
        }
    }

    /// What a [`ScriptedConnection`] does with its next statement, in order.
    #[derive(Clone)]
    enum Step {
        Ok,
        Batch {
            sql: String,
            batch: RecordBatch,
        },
        /// The statement is rejected with this SQLSTATE.
        Fail(&'static [u8; 5]),
        /// The statement is rejected with this vendor code.
        FailVendorCode(i32),
        /// The statement is accepted but reading its result fails.
        StreamFail,
        JobCreationTimeout,
        /// `execute_update` reports this many affected rows.
        Rows(i64),
    }

    #[derive(Default)]
    struct Session {
        /// The SQL received and the safe points marked, in order.
        executed: Vec<String>,
        options: Vec<Vec<(String, OptionValue)>>,
        /// How many statements the connection made.
        statements: usize,
        execute_update_calls: usize,
        /// Keys passed to `Statement::get_option_string`, in call order.
        get_option_string_calls: Vec<OptionStatement>,
        discarded: bool,
        script: VecDeque<Step>,
        /// Make a safe point mark fail after recording the attempt.
        fail_safe_point: bool,
    }

    fn scripted_error(sqlstate: &[u8; 5]) -> Error {
        let mut err = Error::with_message_and_status("boom", Status::Internal);
        err.sqlstate = sqlstate.map(|b| b as _);
        err
    }

    fn vendor_code_error(vendor_code: i32) -> Error {
        let mut err = Error::with_message_and_status("boom", Status::IO);
        err.vendor_code = vendor_code;
        err
    }

    struct FailingReader(SchemaRef);

    impl Iterator for FailingReader {
        type Item = std::result::Result<RecordBatch, ArrowError>;

        fn next(&mut self) -> Option<Self::Item> {
            Some(Err(ArrowError::IoError(
                "stream broke".to_string(),
                std::io::Error::other("stream broke"),
            )))
        }
    }

    impl RecordBatchReader for FailingReader {
        fn schema(&self) -> SchemaRef {
            self.0.clone()
        }
    }

    fn query_id_metadata(query_id: &str) -> HashMap<String, String> {
        HashMap::from([(
            adbc::snowflake::schema_metadata::QUERY_ID.to_string(),
            query_id.to_string(),
        )])
    }

    /// A connection that records the SQL it receives and the safe points marked on it.
    struct ScriptedConnection(Arc<Mutex<Session>>);

    /// How [`ScriptedConnection`] records a safe point.
    const SAFE_POINT: &str = "<safe point>";

    struct ScriptedStatement {
        session: Arc<Mutex<Session>>,
        sql: String,
        options: Vec<(String, OptionValue)>,
    }

    impl Statement for ScriptedStatement {
        fn execute<'a>(&'a mut self) -> Result<Box<dyn RecordBatchReader + Send + 'a>> {
            let mut session = self.session.lock().unwrap();
            session.executed.push(self.sql.clone());
            session.options.push(std::mem::take(&mut self.options));
            if let Some(message) = failure_message(&self.sql) {
                return Err(Error::with_message_and_status(message, Status::IO));
            }
            if self.sql.starts_with("insert") {
                // What Snowflake answers a DML statement with: one row of counts.
                let schema = Arc::new(Schema::new_with_metadata(
                    vec![Field::new(
                        "number of rows inserted",
                        DataType::Int64,
                        false,
                    )],
                    query_id_metadata(INSERT_QUERY_ID),
                ));
                let batch = RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![Arc::new(Int64Array::from(vec![INSERTED_ROWS]))],
                )
                .expect("column matches the schema");
                return Ok(Box::new(RecordBatchIterator::new([Ok(batch)], schema)));
            }
            let schema = Arc::new(Schema::new_with_metadata(
                Vec::<Field>::new(),
                query_id_metadata(OTHER_QUERY_ID),
            ));
            match session.script.pop_front().unwrap_or(Step::Ok) {
                Step::Ok | Step::Rows(_) => Ok(Box::new(RecordBatchIterator::new(
                    std::iter::empty(),
                    schema,
                ))),
                Step::Batch { sql, batch } => {
                    assert_eq!(self.sql, sql, "SQL for scripted batch");
                    let schema = batch.schema();
                    Ok(Box::new(RecordBatchIterator::new([Ok(batch)], schema)))
                }
                Step::Fail(sqlstate) => Err(scripted_error(sqlstate)),
                Step::FailVendorCode(code) => Err(vendor_code_error(code)),
                Step::StreamFail => Ok(Box::new(FailingReader(schema))),
                Step::JobCreationTimeout => {
                    let mut err =
                        Error::with_message_and_status("job creation timed out", Status::Timeout);
                    err.details = Some(vec![(
                        ERROR_DETAIL_JOB_CREATION_TIMEOUT_JOB_ID.to_string(),
                        b"adbc-1".to_vec(),
                    )]);
                    Err(err)
                }
            }
        }

        fn set_sql_query(&mut self, sql: &str) -> Result<()> {
            self.sql = sql.trim().to_string();
            Ok(())
        }

        fn set_option(&mut self, key: OptionStatement, value: OptionValue) -> Result<()> {
            if let OptionStatement::Other(key) = key {
                self.options.push((key, value));
            }
            Ok(())
        }

        fn get_option_string(&self, key: OptionStatement) -> Result<String> {
            // Records the key, so a test can check which options were read.
            let mut session = self.session.lock().unwrap();
            session.get_option_string_calls.push(key);
            // XXX: a mechanism to script the return value can be implemented if a test needs it
            Ok("a random string".to_string())
        }

        fn cancel(&mut self) -> Result<()> {
            Ok(())
        }

        fn bind(&mut self, _batch: RecordBatch) -> Result<()> {
            unimplemented!()
        }
        fn bind_stream(&mut self, _reader: Box<dyn RecordBatchReader + Send>) -> Result<()> {
            unimplemented!()
        }
        fn execute_update(&mut self) -> Result<Option<i64>> {
            let mut session = self.session.lock().unwrap();
            session.executed.push(self.sql.clone());
            session.execute_update_calls += 1;
            if let Some(message) = failure_message(&self.sql) {
                return Err(Error::with_message_and_status(message, Status::IO));
            }
            match session.script.pop_front() {
                Some(Step::Fail(sqlstate)) => Err(scripted_error(sqlstate)),
                Some(Step::FailVendorCode(code)) => Err(vendor_code_error(code)),
                Some(Step::Rows(rows)) => Ok(Some(rows)),
                _ => Ok(Some(0)),
            }
        }
        fn execute_schema(&mut self) -> Result<Schema> {
            unimplemented!()
        }
        fn execute_partitions(&mut self) -> Result<PartitionedResult> {
            unimplemented!()
        }
        fn get_parameter_schema(&self) -> Result<Schema> {
            unimplemented!()
        }
        fn prepare(&mut self) -> Result<()> {
            unimplemented!()
        }
        fn set_substrait_plan(&mut self, _plan: &[u8]) -> Result<()> {
            unimplemented!()
        }
    }

    impl Connection for ScriptedConnection {
        fn get_option_bytes(&self, _key: OptionConnection) -> Result<Vec<u8>> {
            Err(Error::with_message_and_status(
                "no connection options",
                Status::NotImplemented,
            ))
        }

        fn new_statement(&mut self) -> Result<Box<dyn Statement>> {
            self.0.lock().unwrap().statements += 1;
            Ok(Box::new(ScriptedStatement {
                session: Arc::clone(&self.0),
                sql: String::new(),
                options: Vec::new(),
            }))
        }

        fn set_option(&mut self, key: OptionConnection, _value: OptionValue) -> Result<()> {
            let mut session = self.0.lock().unwrap();
            assert_eq!(
                key,
                OptionConnection::Other("adbc.bridge.connection.safe_point".to_string())
            );
            session.executed.push(SAFE_POINT.to_string());
            if session.fail_safe_point {
                return Err(Error::with_message_and_status(
                    "mark failed",
                    Status::Internal,
                ));
            }
            Ok(())
        }

        fn cancel(&mut self) -> Result<()> {
            Ok(())
        }

        fn commit(&mut self) -> Result<()> {
            unimplemented!()
        }

        fn rollback(&mut self) -> Result<()> {
            unimplemented!()
        }

        fn get_table_schema(
            &self,
            _catalog: Option<&str>,
            _db_schema: Option<&str>,
            _table_name: &str,
        ) -> Result<Schema> {
            unimplemented!()
        }

        fn get_objects<'a>(
            &'a self,
            _depth: ObjectDepth,
            _catalog: Option<&'a str>,
            _db_schema: Option<&'a str>,
            _table_name: Option<&'a str>,
            _table_type: Option<Vec<&'a str>>,
            _column_name: Option<&'a str>,
        ) -> Result<Box<dyn RecordBatchReader + Send + 'a>> {
            unimplemented!()
        }
    }

    fn snowflake_engine() -> Arc<dyn AdapterEngine> {
        snowflake_engine_with(false)
    }

    fn snowflake_engine_with(bridge: bool) -> Arc<dyn AdapterEngine> {
        let config = Mapping::from_iter([
            ("user".into(), "U".into()),
            ("password".into(), "P".into()),
            ("account".into(), "A".into()),
            ("database".into(), "D".into()),
            ("schema".into(), "S".into()),
            ("role".into(), "role".into()),
            ("warehouse".into(), "warehouse".into()),
        ]);
        let adapter_type = AdapterType::Snowflake;
        Arc::new(AdbcEngine::new(
            adapter_type,
            auth_for_backend(backend_of(adapter_type)).into(),
            AdapterConfig::new(config).with_remote_credentials(bridge),
            SNOWFLAKE_RESOLVED_QUOTING,
            QueryCommentConfig::from_query_comment(None, adapter_type, false, None),
            Arc::new(DefaultTypeOps::new(adapter_type)),
            Arc::new(DefaultStmtSplitter),
            Arc::new(RelationCache::default()),
            BTreeMap::new(),
            None,
            CloudProjectIds::default(),
        ))
    }

    /// Runs `sql` through a [`Stmt`](crate::engine::stmt::Stmt) on a fresh [`ScriptedConnection`] and returns the result
    /// together with the connection's final state.
    fn run(sql: &str) -> (AdapterResult<()>, Session) {
        let (result, session) = run_for_response(sql);
        (result.map(|_| ()), session)
    }

    /// Like [`run`], but keeps the response and table the [`Stmt`](crate::engine::stmt::Stmt) built.
    fn run_for_response(sql: &str) -> (AdapterResult<(AdapterResponse, AgateTable)>, Session) {
        run_on(snowflake_engine(), sql)
    }

    fn run_on(
        engine: Arc<dyn AdapterEngine>,
        sql: &str,
    ) -> (AdapterResult<(AdapterResponse, AgateTable)>, Session) {
        run_scripted(engine, sql, &[])
    }

    /// Like [`run_on`], with the connection following `script`.
    fn run_scripted(
        engine: Arc<dyn AdapterEngine>,
        sql: &str,
        script: &[Step],
    ) -> (AdapterResult<(AdapterResponse, AgateTable)>, Session) {
        let adapter = AdapterImpl::new(Arc::clone(&engine), None);
        let session = Arc::new(Mutex::new(Session {
            script: script.iter().cloned().collect(),
            ..Session::default()
        }));
        drop_thread_local_connection();
        let mut conn = ConnectionGuard::new(
            AdapterType::Snowflake,
            Box::new(ScriptedConnection(Arc::clone(&session))),
        );
        let ctx = QueryCtx::new("test");
        let result = adapter
            .stmt(Arc::clone(&engine), None, &mut conn, &ctx, sql)
            .auto_begin(true)
            .run(CancellationToken::never_cancels());
        drop(conn);
        let mut session = std::mem::take(&mut *session.lock().unwrap());
        session.discarded = !tlocal_slot_occupied();
        (result, session)
    }

    // The response is built from the last statement of a split script. For a materialization's
    // `begin; insert ...; commit;` that is `commit`, which carries no count (#16519).
    #[test]
    fn response_of_a_transaction_reports_the_inserted_rows() {
        let (result, session) = run_for_response("begin; insert into t select 1; commit;");

        assert_eq!(
            session.executed,
            ["begin", "insert into t select 1", "commit"]
        );
        let (response, _) = result.expect("the script succeeds");
        assert_eq!(response.known_rows_affected(), Some(INSERTED_ROWS));
    }

    #[test]
    fn response_of_a_transaction_keeps_the_query_id_of_the_statement() {
        let (result, _) = run_for_response("begin; insert into t select 1; commit;");

        let (response, _) = result.expect("the script succeeds");
        assert_eq!(response.query_id().as_deref(), Some(INSERT_QUERY_ID));
    }

    #[test]
    fn response_of_a_script_of_only_boundaries_keeps_the_first_query_id() {
        let (result, _) = run_for_response("begin; commit;");

        let (response, _) = result.expect("the script succeeds");
        assert_eq!(response.query_id().as_deref(), Some(OTHER_QUERY_ID));
    }

    #[test]
    fn response_of_a_rolled_back_transaction_does_not_report_rolled_back_rows() {
        let (result, _) = run_for_response("begin; insert into t select 1; rollback;");

        let (response, _) = result.expect("the script succeeds");
        assert_eq!(response.known_rows_affected(), None);
        assert_eq!(response.query_id().as_deref(), Some(OTHER_QUERY_ID));
    }

    #[test]
    fn response_of_a_transaction_with_commented_commit_reports_the_inserted_rows() {
        let (result, _) = run_for_response("begin; insert into t select 1; /* done */ commit;");

        let (response, _) = result.expect("the script succeeds");
        assert_eq!(response.known_rows_affected(), Some(INSERTED_ROWS));
        assert_eq!(response.query_id().as_deref(), Some(INSERT_QUERY_ID));
    }

    #[test]
    fn response_skips_only_transaction_boundaries() {
        let (result, _) = run_for_response("insert into t select 1; select 1");

        let (response, _) = result.expect("the script succeeds");
        assert_eq!(response.known_rows_affected(), None);
    }

    #[test]
    fn response_of_a_script_of_only_boundaries_falls_back_to_the_first() {
        let (result, session) = run_for_response("begin; commit;");

        assert_eq!(session.executed, ["begin", "commit"]);
        let (response, _) = result.expect("the script succeeds");
        assert_eq!(response.known_rows_affected(), None);
    }

    #[test]
    fn table_comes_from_the_statement_not_from_the_commit() {
        let (result, _) = run_for_response("begin; insert into t select 1; commit;");

        // `commit` returns no columns, while the `insert` returns its count column.
        let (_, table) = result.expect("the script succeeds");
        assert_eq!(table.num_columns(), 1);
    }

    #[test]
    fn statement_failing_inside_a_transaction_discards_the_connection() {
        let (result, session) = run(&format!("begin; {FAILING_SQL}; commit;"));

        let err = result.expect_err("the failing statement's error must still propagate");
        assert!(
            session.discarded,
            "connection was parked for reuse inside an open transaction; executed: {:?}",
            session.executed
        );
        assert!(err.message().contains(TIMEOUT_MESSAGE), "{}", err.message());
        assert!(
            err.message().contains("left uncommitted"),
            "{}",
            err.message()
        );
    }

    #[test]
    fn failing_commit_discards_the_connection() {
        let (result, session) = run(&format!("begin; select 1; {FAILING_SQL}"));

        assert!(result.is_err());
        assert!(session.discarded);
    }

    #[test]
    fn committed_transaction_keeps_the_connection() {
        let (result, session) = run("begin; select 1; commit;");

        assert!(result.is_ok());
        assert!(!session.discarded);
        assert_eq!(session.executed, ["begin", "select 1", "commit"]);
    }

    #[test]
    fn failure_after_a_finished_transaction_keeps_the_connection() {
        let (result, session) = run(&format!("begin; select 1; rollback; {FAILING_SQL}"));

        assert!(result.is_err());
        assert!(!session.discarded);
    }

    #[test]
    fn failure_outside_a_transaction_keeps_the_connection() {
        let (result, session) = run(FAILING_SQL);

        assert!(result.is_err());
        assert!(!session.discarded);
        assert_eq!(session.executed, [FAILING_SQL]);
    }

    #[test]
    fn failed_statement_returns_its_error_without_waiting() {
        let engine = snowflake_engine();
        let started = Instant::now();
        let (result, session) = run_on(engine, FAILING_SQL);
        let elapsed = started.elapsed();

        assert!(result.is_err());
        assert_eq!(session.executed, [FAILING_SQL], "the statement was retried");
        assert!(
            elapsed < Duration::from_secs(1),
            "the error took {elapsed:?} to come back"
        );
    }

    #[test]
    fn retry_waits_only_between_attempts() {
        let engine = snowflake_engine();
        let session = Arc::new(Mutex::new(Session::default()));
        let mut conn = ScriptedConnection(Arc::clone(&session));
        let started = Instant::now();
        let result = execute_query_with_retry(
            engine,
            None,
            &mut conn,
            &QueryCtx::new("test"),
            FAILING_SQL,
            /* retry_limit = */ 2,
            &Vec::new(),
            false,
            CancellationToken::never_cancels(),
        );
        let elapsed = started.elapsed();

        assert!(result.is_err());
        assert_eq!(session.lock().unwrap().executed, [FAILING_SQL, FAILING_SQL]);
        assert!(
            (Duration::from_secs(1)..Duration::from_secs(2)).contains(&elapsed),
            "expected one 1s wait between the two attempts, took {elapsed:?}"
        );
    }

    #[test]
    fn bigquery_resends_a_timed_out_job_submission_with_its_job_id_and_the_same_timeout() {
        let engine = engine_with(AdapterType::Bigquery, false, &[]);
        let adapter = AdapterImpl::new(Arc::clone(&engine), None);
        let session = Arc::new(Mutex::new(Session {
            script: [Step::JobCreationTimeout, Step::Ok].into(),
            ..Session::default()
        }));
        drop_thread_local_connection();
        let mut conn = ConnectionGuard::new(
            AdapterType::Bigquery,
            Box::new(ScriptedConnection(Arc::clone(&session))),
        );
        let timeout = 60_000;
        let ctx = QueryCtx::new("test");
        let result = adapter
            .stmt(engine, None, &mut conn, &ctx, "select 1")
            .options(vec![(
                QUERY_JOB_CREATION_TIMEOUT.to_string(),
                OptionValue::Int(timeout),
            )])
            .run(CancellationToken::never_cancels());
        drop(conn);

        assert!(
            result.is_ok(),
            "{:?}",
            result.err().map(|e| e.message().to_string())
        );
        let session = session.lock().unwrap();
        let job_creation_timeout = |options: &[(String, OptionValue)]| {
            options.iter().find_map(|(key, value)| match value {
                OptionValue::Int(timeout) if key == QUERY_JOB_CREATION_TIMEOUT => Some(*timeout),
                _ => None,
            })
        };
        let job_id = |options: &[(String, OptionValue)]| {
            options.iter().find_map(|(key, value)| match value {
                OptionValue::String(job_id) if key == QUERY_JOB_ID => Some(job_id.clone()),
                _ => None,
            })
        };
        assert_eq!(session.executed, ["select 1", "select 1"]);
        assert_eq!(job_id(&session.options[0]), None);
        assert_eq!(job_creation_timeout(&session.options[0]), Some(timeout));
        assert_eq!(job_id(&session.options[1]).as_deref(), Some("adbc-1"));
        assert_eq!(job_creation_timeout(&session.options[1]), Some(timeout));
    }

    #[test]
    fn clickhouse_runs_unfetched_statements_with_execute_update() {
        let engine = engine_with(AdapterType::ClickHouse, false, &[]);
        let (result, session) = run_on(engine, "select 1");

        let (response, _) = result.expect("the statement should succeed");
        assert_eq!(session.execute_update_calls, 1);
        assert_eq!(
            session.get_option_string_calls,
            [OptionStatement::Other(
                dbt_adbc::clickhouse::QUERY_ID.to_string()
            )]
        );
        assert_eq!(response.query_id().as_deref(), Some("a random string"));
    }

    #[test]
    fn lake_compute_retries_execute_on_the_same_statement() {
        let engine = engine_with(AdapterType::LakeCompute, false, &[]);
        // 5003: the connection to the API was lost.
        let (result, session) = run_scripted(engine, "select 1", &[Step::FailVendorCode(5003)]);

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(session.executed, ["select 1", "select 1"]);
        assert_eq!(
            session.statements, 1,
            "a new statement would submit the query again"
        );
    }

    #[test]
    fn lake_compute_does_not_retry_an_unknown_submission_outcome() {
        let engine = engine_with(AdapterType::LakeCompute, false, &[]);
        let (result, session) = run_scripted(engine, "select 1", &[Step::FailVendorCode(5006)]);

        assert!(result.is_err());
        assert_eq!(session.executed, ["select 1"]);
    }

    #[test]
    fn motherduck_sends_scripts_as_one_call_and_uses_execute_update() {
        // The `\';` makes the client-side splitter cut the script in the
        // wrong place; the driver must receive it whole.
        let script = "create table t as select 'a\\';b' as c; select 1";
        let engine = engine_with(AdapterType::MotherDuck, false, &[]);
        let (result, session) = run_on(engine, script);

        assert!(result.is_ok());
        assert_eq!(session.executed, ["begin", script]);
        assert_eq!(session.execute_update_calls, 2);
    }

    #[test]
    fn motherduck_reports_rows_affected_from_execute_update() {
        let engine = engine_with(AdapterType::MotherDuck, false, &[]);
        let (result, session) = run_scripted(
            engine,
            "delete from t where id < 3",
            &[Step::Ok, Step::Rows(2)],
        );

        let (response, _) = result.expect("delete should succeed");
        // The first call is the transaction's `begin`.
        assert_eq!(session.execute_update_calls, 2);
        assert_eq!(response.known_rows_affected(), Some(2));
    }

    const USE_TRANSACTIONS: &str = "redshift_use_transactions";
    const SKIP_TRANSACTIONS: &str = "redshift_skip_autocommit_transaction_statements";

    fn redshift_engine_with(bridge: bool, flags: &[(&str, bool)]) -> Arc<dyn AdapterEngine> {
        engine_with(AdapterType::Redshift, bridge, flags)
    }

    pub(super) fn engine_with(
        adapter_type: AdapterType,
        bridge: bool,
        flags: &[(&str, bool)],
    ) -> Arc<dyn AdapterEngine> {
        let mut config = Mapping::from_iter([
            ("host".into(), "H".into()),
            ("user".into(), "U".into()),
            ("password".into(), "P".into()),
            ("database".into(), "D".into()),
            ("schema".into(), "S".into()),
        ]);
        if adapter_type == AdapterType::Databricks {
            config.insert("http_path".into(), "/sql/1.0/warehouses/test".into());
        }
        let overrides = flags
            .iter()
            .map(|(name, value)| (name.to_string(), *value))
            .collect();
        Arc::new(AdbcEngine::new(
            adapter_type,
            auth_for_backend(backend_of(adapter_type)).into(),
            AdapterConfig::new(config).with_remote_credentials(bridge),
            dbt_schemas::schemas::relations::DEFAULT_RESOLVED_QUOTING,
            QueryCommentConfig::from_query_comment(None, adapter_type, false, None),
            Arc::new(DefaultTypeOps::new(adapter_type)),
            Arc::new(DefaultStmtSplitter),
            Arc::new(RelationCache::default()),
            overrides,
            None,
            CloudProjectIds::default(),
        ))
    }

    /// Runs each `(sql, auto_begin)` in order on one connection, as consecutive `execute` calls of
    /// the same node would. Returns the last result and the session's final state.
    fn run_redshift(
        flags: &[(&str, bool)],
        calls: &[(&str, bool)],
    ) -> (AdapterResult<()>, Session) {
        run_calls(AdapterType::Redshift, flags, calls)
    }

    /// [`run_redshift`] for any adapter type.
    fn run_calls(
        adapter_type: AdapterType,
        flags: &[(&str, bool)],
        calls: &[(&str, bool)],
    ) -> (AdapterResult<()>, Session) {
        let engine = engine_with(adapter_type, false, flags);
        let adapter = AdapterImpl::new(Arc::clone(&engine), None);
        let session = Arc::new(Mutex::new(Session::default()));
        drop_thread_local_connection();
        let mut result = Ok(());
        let mut conn = ConnectionGuard::new(
            adapter_type,
            Box::new(ScriptedConnection(Arc::clone(&session))),
        );
        for (sql, auto_begin) in calls {
            let ctx = QueryCtx::new("test");
            result = adapter
                .stmt(Arc::clone(&engine), None, &mut conn, &ctx, sql)
                .auto_begin(*auto_begin)
                .run(CancellationToken::never_cancels())
                .map(|_| ());
            if result.is_err() {
                break;
            }
        }
        drop(conn);
        let mut session = std::mem::take(&mut *session.lock().unwrap());
        session.discarded = !tlocal_slot_occupied();
        (result, session)
    }

    #[test]
    fn redshift_statements_stay_unwrapped_by_default() {
        let (result, session) = run_redshift(&[], &[("select 1", true), ("commit", false)]);

        assert!(result.is_ok());
        assert_eq!(session.executed, ["select 1", "commit"]);
    }

    #[test]
    fn redshift_opens_one_transaction_for_auto_begin_statements() {
        let (result, session) = run_redshift(
            &[(USE_TRANSACTIONS, true)],
            &[
                ("select 1", true),
                ("select 2", true),
                ("select 3", false),
                ("commit", false),
                ("select 4", false),
            ],
        );

        assert!(result.is_ok());
        assert_eq!(
            session.executed,
            [
                "begin", "select 1", "select 2", "select 3", "commit", "select 4"
            ]
        );
        assert!(open_transaction().is_none());
    }

    #[test]
    fn redshift_statement_without_auto_begin_does_not_open_a_transaction() {
        let (_, session) = run_redshift(&[(USE_TRANSACTIONS, true)], &[("select 1", false)]);

        assert_eq!(session.executed, ["select 1"]);
        assert!(open_transaction().is_none());
    }

    #[test]
    fn redshift_keeps_the_transaction_open_between_calls() {
        let (_, session) = run_redshift(&[(USE_TRANSACTIONS, true)], &[("select 1", true)]);

        assert_eq!(session.executed, ["begin", "select 1"]);
        assert!(open_transaction().is_some());
        drop_thread_local_connection();
    }

    #[test]
    fn redshift_failure_inside_the_transaction_discards_the_connection() {
        let (result, session) = run_redshift(&[(USE_TRANSACTIONS, true)], &[(FAILING_SQL, true)]);

        let err = result.expect_err("the failing statement's error must still propagate");
        assert!(session.discarded);
        assert!(open_transaction().is_none());
        assert!(
            err.message().contains("left uncommitted"),
            "{}",
            err.message()
        );
        assert_eq!(session.executed, ["begin", FAILING_SQL]);
    }

    #[test]
    fn redshift_use_transactions_set_to_false_leaves_statements_unwrapped() {
        let (_, session) = run_redshift(&[(USE_TRANSACTIONS, false)], &[("select 1", true)]);

        assert_eq!(session.executed, ["select 1"]);
    }

    #[test]
    fn redshift_skip_flag_overrides_use_transactions() {
        let (_, session) = run_redshift(
            &[(USE_TRANSACTIONS, true), (SKIP_TRANSACTIONS, true)],
            &[("select 1", true)],
        );

        assert_eq!(session.executed, ["select 1"]);
    }

    #[test]
    fn redshift_skip_flag_alone_changes_nothing() {
        for skip in [false, true] {
            let (_, session) = run_redshift(&[(SKIP_TRANSACTIONS, skip)], &[("select 1", true)]);

            assert_eq!(session.executed, ["select 1"], "skip flag = {skip}");
        }
    }

    #[test]
    fn redshift_failure_inside_the_transaction_is_not_retried() {
        let (result, session) = run_redshift(&[(USE_TRANSACTIONS, true)], &[(RETRYABLE_SQL, true)]);

        let err = result.expect_err("the failing statement's error must still propagate");
        // A retry would run in the aborted transaction and replace this message with
        // "current transaction is aborted".
        assert!(
            err.message().contains("does not exist"),
            "{}",
            err.message()
        );
        assert_eq!(session.executed, ["begin", RETRYABLE_SQL]);
    }

    #[test]
    fn redshift_failure_outside_a_transaction_is_still_retried() {
        let (result, session) = run_redshift(&[], &[(RETRYABLE_SQL, true)]);

        assert!(result.is_err());
        assert_eq!(session.executed, [RETRYABLE_SQL, RETRYABLE_SQL]);
        assert_eq!(session.statements, 2, "each attempt makes a new statement");
    }

    fn run_motherduck(calls: &[(&str, bool)]) -> (AdapterResult<()>, Session) {
        run_calls(AdapterType::MotherDuck, &[], calls)
    }

    #[test]
    fn motherduck_opens_one_transaction_for_auto_begin_statements() {
        let (result, session) = run_motherduck(&[
            ("delete from t", true),
            ("insert into t select 1", true),
            ("commit", false),
            ("select 1", false),
        ]);

        assert!(result.is_ok());
        assert_eq!(
            session.executed,
            [
                "begin",
                "delete from t",
                "insert into t select 1",
                "commit",
                "select 1"
            ]
        );
        assert!(open_transaction().is_none());
    }

    #[test]
    fn motherduck_statement_without_auto_begin_does_not_open_a_transaction() {
        let (_, session) = run_motherduck(&[("select 1", false)]);

        assert_eq!(session.executed, ["select 1"]);
        assert!(open_transaction().is_none());
    }

    #[test]
    fn motherduck_failure_inside_the_transaction_is_not_retried() {
        let (result, session) = run_motherduck(&[(RETRYABLE_SQL, true)]);

        assert!(result.is_err());
        assert_eq!(session.executed, ["begin", RETRYABLE_SQL]);
        assert!(open_transaction().is_none());
    }

    /// What [`run_then_reborrow`] observed.
    struct ReborrowOutcome {
        result: AdapterResult<()>,
        /// The SQL the first connection received.
        executed: Vec<String>,
        /// Whether the borrow after the calls got a new connection.
        reopened: bool,
    }

    /// Runs `sql` as a fetching `execute` call with `auto_begin`, from the Jinja context of node
    /// `node_id`.
    fn execute_as_node(
        adapter: &AdapterImpl,
        engine: &Arc<dyn AdapterEngine>,
        conn: &mut ConnectionGuard<'_>,
        node_id: Option<&str>,
        sql: &str,
    ) -> AdapterResult<()> {
        let mut env = minijinja::Environment::new();
        if let Some(node_id) = node_id {
            env.add_global(
                "model",
                Value::from_serialize(BTreeMap::from([
                    ("unique_id", node_id),
                    ("package_name", "test"),
                    ("name", "test"),
                ])),
            );
        }
        let state = State::new_for_env(&env);
        let ctx = QueryCtx::new("test");
        adapter
            .stmt(Arc::clone(engine), Some(&state), conn, &ctx, sql)
            .auto_begin(true)
            .fetch(true)
            .run(CancellationToken::never_cancels())
            .map(|_| ())
    }

    /// Runs each `(node_id, sql)` as a fetching `execute` call with `auto_begin` on one borrowed
    /// connection, stopping at the first error, then borrows again as the next node would.
    fn run_then_reborrow(
        engine: Arc<dyn AdapterEngine>,
        script: &[Step],
        calls: &[(Option<&str>, &str)],
    ) -> ReborrowOutcome {
        let adapter = AdapterImpl::new(Arc::clone(&engine), None);
        drop_thread_local_connection();
        let sessions = RefCell::new(Vec::new());
        let open = |_: Option<&State>, _: Option<String>| {
            let session = Arc::new(Mutex::new(Session {
                script: script.iter().cloned().collect(),
                ..Session::default()
            }));
            sessions.borrow_mut().push(Arc::clone(&session));
            Ok(Box::new(ScriptedConnection(session)) as Box<dyn Connection>)
        };
        let borrow = || {
            borrow_tlocal_connection_impl(
                engine.adapter_type(),
                None,
                None,
                engine.fingerprint(),
                open,
            )
            .unwrap()
        };

        let mut conn = borrow();
        let mut result = Ok(());
        for (node_id, sql) in calls {
            result = execute_as_node(&adapter, &engine, &mut conn, *node_id, sql);
            if result.is_err() {
                break;
            }
        }
        drop(conn);
        drop(borrow());
        drop_thread_local_connection();

        let sessions = sessions.into_inner();
        let executed = sessions[0].lock().unwrap().executed.clone();
        ReborrowOutcome {
            result,
            executed,
            reopened: sessions.len() == 2,
        }
    }

    const LOST: Step = Step::Fail(b"08R06");

    #[dbt_runtime::worker_test]
    fn bridge_connection_error_discards_the_connection_without_a_rerun() {
        for sqlstate in [b"08R06", b"08R07", b"08R01", b"08R00", b"08006"] {
            let outcome = run_then_reborrow(
                snowflake_engine_with(true),
                &[Step::Fail(sqlstate)],
                &[(None, "select 1")],
            );

            let err = outcome.result.expect_err("the error must propagate");
            assert_eq!(err.sqlstate().as_bytes(), sqlstate);
            assert_eq!(outcome.executed, ["select 1"], "{sqlstate:?}");
            assert!(outcome.reopened, "{sqlstate:?}");
        }
    }

    #[dbt_runtime::worker_test]
    fn bridge_error_without_a_sqlstate_keeps_the_connection() {
        let outcome = run_then_reborrow(
            snowflake_engine_with(true),
            &[Step::StreamFail],
            &[(None, "select 1")],
        );

        let err = outcome.result.expect_err("the error must propagate");
        assert_eq!(err.sqlstate(), "00000");
        assert!(!outcome.reopened);
    }

    #[dbt_runtime::worker_test]
    fn bridge_non_connection_errors_keep_the_connection() {
        for sqlstate in [b"28R00", b"HYR00", b"XXR00", b"42000"] {
            let outcome = run_then_reborrow(
                snowflake_engine_with(true),
                &[Step::Fail(sqlstate)],
                &[(None, "select 1")],
            );

            assert!(outcome.result.is_err(), "{sqlstate:?}");
            assert!(!outcome.reopened, "{sqlstate:?}");
        }
    }

    #[dbt_runtime::worker_test]
    fn non_bridge_connection_error_keeps_the_connection() {
        let outcome =
            run_then_reborrow(snowflake_engine_with(false), &[LOST], &[(None, "select 1")]);

        assert!(outcome.result.is_err());
        assert!(!outcome.reopened);
    }

    #[dbt_runtime::worker_test]
    fn bridge_failed_begin_discards_the_connection() {
        let engine = redshift_engine_with(true, &[(USE_TRANSACTIONS, true)]);
        let outcome = run_then_reborrow(engine, &[LOST], &[(None, "select 1")]);

        let err = outcome.result.expect_err("the error must propagate");
        assert_eq!(err.sqlstate(), "08R06");
        assert_eq!(outcome.executed, ["begin"]);
        assert!(outcome.reopened);
    }

    #[dbt_runtime::worker_test]
    fn bridge_failed_rollback_of_the_previous_node_discards_the_connection() {
        let engine = redshift_engine_with(true, &[(USE_TRANSACTIONS, true)]);
        let outcome = run_then_reborrow(
            engine,
            &[Step::Ok, Step::Ok, LOST],
            &[(Some("model.a"), "select 1"), (Some("model.b"), "select 2")],
        );

        let err = outcome.result.expect_err("the error must propagate");
        assert_eq!(err.sqlstate(), "08R06");
        assert_eq!(outcome.executed, ["begin", "select 1", "rollback"]);
        assert!(outcome.reopened);
    }

    #[dbt_runtime::worker_test]
    fn databricks_lost_session_discards_the_connection_without_a_rerun() {
        let engine = engine_with(AdapterType::Databricks, false, &[]);
        let outcome = run_then_reborrow(engine, &[Step::Fail(b"08003")], &[(None, "select 1")]);

        let err = outcome.result.expect_err("the error must propagate");
        assert_eq!(err.sqlstate(), "08003");
        assert_eq!(outcome.executed, ["select 1"]);
        assert!(outcome.reopened);
    }

    /// What a node does on this thread's connection in [`run_nodes`].
    enum NodeStep {
        /// Execute this SQL as a fetching `execute` call of the node, with `auto_begin`.
        Execute(&'static str, &'static str),
        /// End the node and reset these overrides, as `materialize::end_node_transaction` does.
        Finish(&'static str, &'static [NodeOverride]),
    }

    /// A [`ScriptedConnection`] parked in this thread's slot, behind an [`Adapter`].
    struct ParkedNodes {
        engine: Arc<dyn AdapterEngine>,
        imp: Arc<AdapterImpl>,
        adapter: Adapter,
        session: Arc<Mutex<Session>>,
    }

    impl ParkedNodes {
        fn new(engine: Arc<dyn AdapterEngine>, session: Session) -> Self {
            let imp = Arc::new(AdapterImpl::new(Arc::clone(&engine), None));
            let adapter = Adapter::new(Arc::clone(&imp), None, CancellationToken::never_cancels());
            drop_thread_local_connection();
            let session = Arc::new(Mutex::new(session));
            drop(ConnectionGuard::new(
                engine.adapter_type(),
                Box::new(ScriptedConnection(Arc::clone(&session))),
            ));
            assert!(tlocal_slot_occupied());
            Self {
                engine,
                imp,
                adapter,
                session,
            }
        }

        fn run(&self, step: &NodeStep) -> FsResult<()> {
            match step {
                NodeStep::Execute(node_id, sql) => {
                    let mut conn = self
                        .imp
                        .borrow_tlocal_connection(None, Some(node_id.to_string()))
                        .unwrap();
                    execute_as_node(&self.imp, &self.engine, &mut conn, Some(node_id), sql)
                        .unwrap();
                    Ok(())
                }
                NodeStep::Finish(node_id, overrides) => {
                    self.adapter.end_node_transaction(node_id, overrides)
                }
            }
        }

        fn executed(&self) -> Vec<String> {
            std::mem::take(&mut self.session.lock().unwrap().executed)
        }
    }

    #[dbt_runtime::worker_test]
    fn databricks_relation_hydration_uses_fresh_types() {
        use arrow_array::{ArrayRef, StringArray};
        use dbt_schemas_core::dbt_types::RelationType::{MaterializedView, StreamingTable, Table};

        const DESCRIBE: &str = "DESCRIBE TABLE EXTENDED `catalog`.`schema`.`relation`";
        let env = minijinja::Environment::new();
        let state = State::new_for_env(&env);
        for (cached_type, warehouse_type, expected_type, use_json) in [
            (
                MaterializedView,
                "MATERIALIZED_VIEW",
                MaterializedView,
                false,
            ),
            (MaterializedView, "MANAGED", Table, false),
            (Table, "MANAGED", Table, true),
            (StreamingTable, "STREAMING_TABLE", StreamingTable, true),
        ] {
            let (sql, batch) = if use_json {
                let metadata = serde_json::json!({"type": warehouse_type, "provider": "delta"});
                let batch = RecordBatch::try_from_iter([(
                    "json_metadata",
                    Arc::new(StringArray::from(vec![metadata.to_string()])) as ArrayRef,
                )]);
                (format!("{DESCRIBE} AS JSON"), batch)
            } else {
                let batch = RecordBatch::try_from_iter([
                    (
                        "col_name",
                        Arc::new(StringArray::from(vec!["", "Type", "Provider"])) as ArrayRef,
                    ),
                    (
                        "data_type",
                        Arc::new(StringArray::from(vec!["", warehouse_type, "delta"])) as ArrayRef,
                    ),
                ]);
                (DESCRIBE.to_string(), batch)
            };
            let engine = engine_with(AdapterType::Databricks, false, &[]);
            let relation = crate::relation::Relation::new(
                AdapterType::Databricks,
                "catalog".to_string(),
                "schema".to_string(),
                "relation".to_string(),
            )
            .with_relation_type(cached_type)
            .with_quoting(engine.quoting());
            engine
                .relation_cache()
                .insert_relation(Arc::new(relation), None);
            let parked = ParkedNodes::new(
                engine,
                Session {
                    script: [Step::Batch {
                        sql: sql.clone(),
                        batch: batch.unwrap(),
                    }]
                    .into(),
                    ..Session::default()
                },
            );
            let lookup = |hydrate| {
                parked
                    .adapter
                    .get_relation(&state, "catalog", "schema", "relation", hydrate)
            };
            let hydrated = lookup(true);
            assert_eq!(
                parked.executed(),
                [sql],
                "{cached_type:?} to {warehouse_type}"
            );
            let expected_type = expected_type.to_string();
            for relation in [hydrated.unwrap(), lookup(false).unwrap()] {
                assert_eq!(
                    relation.get_attr("type").unwrap().as_str(),
                    Some(expected_type.as_str())
                );
                assert!(relation.get_attr("is_delta").unwrap().is_true());
            }
            assert!(parked.executed().is_empty());
            drop_thread_local_connection();
        }
    }

    /// Runs `steps` on one parked [`ScriptedConnection`] and returns what it received.
    fn run_nodes(
        engine: Arc<dyn AdapterEngine>,
        session: Session,
        steps: &[NodeStep],
    ) -> Vec<String> {
        let parked = ParkedNodes::new(engine, session);
        for step in steps {
            parked.run(step).unwrap();
        }
        assert!(tlocal_slot_occupied(), "the connection was replaced");
        drop_thread_local_connection();
        parked.executed()
    }

    /// A macro can make a checkout look like it belongs to another node, so only a node's end
    /// marks a safe point.
    #[dbt_runtime::worker_test]
    fn bridge_never_marks_a_safe_point_when_the_node_id_changes_at_checkout() {
        let executed = run_nodes(
            redshift_engine_with(true, &[]),
            Session::default(),
            &[
                NodeStep::Execute("model.a", "select 1"),
                NodeStep::Execute("model.b", "select 2"),
                NodeStep::Execute("model.a", "select 3"),
            ],
        );

        assert_eq!(executed, ["select 1", "select 2", "select 3"]);
    }

    #[dbt_runtime::worker_test]
    fn bridge_failed_safe_point_mark_does_not_fail_the_node_or_retry() {
        let executed = run_nodes(
            redshift_engine_with(true, &[]),
            Session {
                fail_safe_point: true,
                ..Session::default()
            },
            &[
                NodeStep::Execute("model.a", "select 1"),
                NodeStep::Finish("model.a", &[NodeOverride::Database]),
                NodeStep::Execute("model.b", "select 2"),
            ],
        );

        assert_eq!(executed, ["select 1", "RESET USE", SAFE_POINT, "select 2"]);
    }

    #[dbt_runtime::worker_test]
    fn bridge_marks_a_safe_point_after_the_node_transaction_ends() {
        let executed = run_nodes(
            redshift_engine_with(true, &[(USE_TRANSACTIONS, true)]),
            Session::default(),
            &[
                NodeStep::Execute("model.a", "select 1"),
                NodeStep::Finish("model.a", &[NodeOverride::Database]),
                NodeStep::Execute("model.b", "select 2"),
            ],
        );

        assert_eq!(
            executed,
            [
                "begin",
                "select 1",
                "rollback",
                "RESET USE",
                SAFE_POINT,
                "begin",
                "select 2"
            ]
        );
    }

    /// The common Bridge case: nothing to roll back or reset, so the mark needs no borrow.
    #[dbt_runtime::worker_test]
    fn bridge_marks_a_safe_point_when_a_node_ends_with_nothing_to_reset() {
        let executed = run_nodes(
            snowflake_engine_with(true),
            Session::default(),
            &[
                NodeStep::Execute("model.a", "select 1"),
                NodeStep::Finish("model.a", &[]),
                NodeStep::Execute("model.b", "select 2"),
            ],
        );

        assert_eq!(executed, ["select 1", SAFE_POINT, "select 2"]);
    }

    #[dbt_runtime::worker_test]
    fn bridge_marks_a_safe_point_when_a_node_without_overrides_ends() {
        let executed = run_nodes(
            redshift_engine_with(true, &[(USE_TRANSACTIONS, true)]),
            Session::default(),
            &[
                NodeStep::Execute("model.a", "select 1"),
                NodeStep::Finish("model.a", &[]),
                NodeStep::Execute("model.b", "select 2"),
            ],
        );

        assert_eq!(
            executed,
            [
                "begin", "select 1", "rollback", SAFE_POINT, "begin", "select 2"
            ]
        );
    }

    #[dbt_runtime::worker_test]
    fn non_bridge_adapter_never_marks_a_safe_point() {
        let executed = run_nodes(
            redshift_engine_with(false, &[]),
            Session::default(),
            &[
                NodeStep::Execute("model.a", "select 1"),
                NodeStep::Finish("model.a", &[NodeOverride::Database]),
                NodeStep::Execute("model.b", "select 2"),
            ],
        );

        assert_eq!(executed, ["select 1", "RESET USE", "select 2"]);
    }

    /// A failed reset leaves the session in the wrong scope, so the connection is dropped
    /// instead of being marked and handed to the next node.
    #[dbt_runtime::worker_test]
    fn bridge_failed_reset_drops_the_connection_without_a_safe_point() {
        let parked = ParkedNodes::new(
            redshift_engine_with(true, &[]),
            Session {
                script: [Step::Ok, Step::Fail(b"42601")].into(),
                ..Session::default()
            },
        );

        parked
            .run(&NodeStep::Execute("model.a", "select 1"))
            .unwrap();
        let err = parked
            .run(&NodeStep::Finish("model.a", &[NodeOverride::Database]))
            .expect_err("the failed reset must propagate");

        assert!(err.to_string().contains("RESET USE"), "{err}");
        assert!(!tlocal_slot_occupied(), "the connection was kept");
        assert_eq!(parked.executed(), ["select 1", "RESET USE"]);
    }
}

/// Regression tests for the BigQuery run-start existence check, which asks the
/// warehouse about each wanted dataset instead of listing the whole project.
mod bigquery_missing_schemas_tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use adbc_core::PartitionedResult;
    use adbc_core::error::{Error, Result, Status};
    use adbc_core::options::{ObjectDepth, OptionConnection, OptionStatement, OptionValue};
    use arrow::buffer::OffsetBuffer;
    use arrow_array::{
        Array, ArrayRef, ListArray, RecordBatch, RecordBatchIterator, RecordBatchReader,
        StringArray, StructArray,
    };
    use arrow_schema::{DataType, Field, Schema};
    use dbt_adapter_core::AdapterType;
    use dbt_adbc::bigquery::GET_DATASET_LOCATION;
    use dbt_common::behavior_flags::Behavior;
    use dbt_common::cancellation::{CancellationToken, CancellationTokenSource, never_cancels};
    use dbt_schemas::schemas::common::ResolvedQuoting;
    use dbt_schemas::schemas::relations::DEFAULT_RESOLVED_QUOTING;
    use minijinja::State;

    use super::stmt_txn::engine_with;
    use crate::adapter::Adapter;
    use crate::adapter::adapter_factory::backend_of;
    use crate::adapter::adapter_impl::AdapterImpl;
    use crate::cache::RelationCache;
    use crate::connection::{ConnectionGuard, drop_thread_local_connection};
    use crate::engine::AdapterEngine;
    use crate::engine::query_comment::QueryCommentConfig;
    use crate::engine::retry::QueryRetryPolicy;
    use crate::sql_types::{DefaultTypeOps, TypeOps};
    use crate::stmt_splitter::{DefaultStmtSplitter, StmtSplitter};
    use crate::time_machine::{EventRecorder, TimeMachine};
    use dbt_adapter_engine::error::{AdapterErrorKind, AdapterResult};
    use dbt_adbc::{Backend, Connection, Statement};
    use dbt_auth::AdapterConfig;

    /// What a [`DatasetConnection`] answers, and what it was asked.
    #[derive(Default)]
    struct Datasets {
        existing: &'static [&'static str],
        failing: Vec<(&'static str, Error)>,
        /// The lookup of the statement being built.
        payload: Option<String>,
        /// `project.dataset` of every lookup, in order.
        asked: Vec<String>,
        listings: usize,
    }

    /// Answers the way BigQuery does: a lookup returns a `location` row for a
    /// dataset in `existing`, no row for any other, and the error of a dataset in
    /// `failing`; a listing returns `existing`. Records every lookup and listing.
    #[derive(Clone)]
    struct DatasetConnection(Arc<Mutex<Datasets>>);

    impl DatasetConnection {
        fn new(existing: &'static [&'static str]) -> Self {
            Self(Arc::new(Mutex::new(Datasets {
                existing,
                ..Datasets::default()
            })))
        }

        fn failing(self, dataset: &'static str, error: Error) -> Self {
            self.0.lock().unwrap().failing.push((dataset, error));
            self
        }

        fn asked(&self) -> Vec<String> {
            self.0.lock().unwrap().asked.clone()
        }

        fn listings(&self) -> usize {
            self.0.lock().unwrap().listings
        }
    }

    impl Connection for DatasetConnection {
        fn get_option_bytes(&self, _key: OptionConnection) -> Result<Vec<u8>> {
            Err(Error::with_message_and_status(
                "no connection options",
                Status::NotImplemented,
            ))
        }

        fn new_statement(&mut self) -> Result<Box<dyn Statement>> {
            Ok(Box::new(self.clone()))
        }

        fn cancel(&mut self) -> Result<()> {
            Ok(())
        }

        fn commit(&mut self) -> Result<()> {
            unimplemented!()
        }

        fn rollback(&mut self) -> Result<()> {
            unimplemented!()
        }

        fn get_objects<'a>(
            &'a self,
            _depth: ObjectDepth,
            _catalog: Option<&'a str>,
            _db_schema: Option<&'a str>,
            _table_name: Option<&'a str>,
            _table_type: Option<Vec<&'a str>>,
            _column_name: Option<&'a str>,
        ) -> Result<Box<dyn RecordBatchReader + Send + 'a>> {
            let mut datasets = self.0.lock().unwrap();
            datasets.listings += 1;
            // One catalog row whose `catalog_db_schemas` holds every dataset.
            let names: ArrayRef = Arc::new(StringArray::from(datasets.existing.to_vec()));
            let schemas = StructArray::from(vec![(
                Arc::new(Field::new("db_schema_name", DataType::Utf8, true)),
                names,
            )]);
            let catalog_db_schemas = ListArray::new(
                Arc::new(Field::new_list_field(schemas.data_type().clone(), true)),
                OffsetBuffer::from_lengths([schemas.len()]),
                Arc::new(schemas),
                None,
            );
            let batch = RecordBatch::try_from_iter([(
                "catalog_db_schemas",
                Arc::new(catalog_db_schemas) as ArrayRef,
            )])
            .unwrap();
            let schema = batch.schema();
            Ok(Box::new(RecordBatchIterator::new([Ok(batch)], schema)))
        }
    }

    impl Statement for DatasetConnection {
        fn set_option(&mut self, key: OptionStatement, value: OptionValue) -> Result<()> {
            if let (OptionStatement::Other(key), OptionValue::String(payload)) = (key, value)
                && key == GET_DATASET_LOCATION
            {
                self.0.lock().unwrap().payload = Some(payload);
            }
            Ok(())
        }

        fn set_sql_query(&mut self, _sql: &str) -> Result<()> {
            Ok(())
        }

        fn execute(&mut self) -> Result<Box<dyn RecordBatchReader + Send + '_>> {
            let mut datasets = self.0.lock().unwrap();
            let payload = datasets
                .payload
                .take()
                .expect("only dataset lookups reach the warehouse");
            let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
            let dataset = payload["dataset"].as_str().unwrap();
            let asked = format!("{}.{dataset}", payload["project"].as_str().unwrap());
            datasets.asked.push(asked);
            if let Some((_, error)) = datasets.failing.iter().find(|(name, _)| *name == dataset) {
                return Err(error.clone());
            }
            let schema = Arc::new(Schema::new(vec![Field::new(
                "location",
                DataType::Utf8,
                true,
            )]));
            let batch = if datasets.existing.contains(&dataset) {
                let location: ArrayRef = Arc::new(StringArray::from(vec!["us-east4"]));
                RecordBatch::try_new(Arc::clone(&schema), vec![location]).unwrap()
            } else {
                RecordBatch::new_empty(Arc::clone(&schema))
            };
            Ok(Box::new(RecordBatchIterator::new([Ok(batch)], schema)))
        }

        fn cancel(&mut self) -> Result<()> {
            Ok(())
        }

        fn bind(&mut self, _batch: RecordBatch) -> Result<()> {
            unimplemented!()
        }

        fn bind_stream(&mut self, _reader: Box<dyn RecordBatchReader + Send>) -> Result<()> {
            unimplemented!()
        }

        fn execute_update(&mut self) -> Result<Option<i64>> {
            unimplemented!()
        }

        fn execute_schema(&mut self) -> Result<Schema> {
            unimplemented!()
        }

        fn execute_partitions(&mut self) -> Result<PartitionedResult> {
            unimplemented!()
        }

        fn get_parameter_schema(&self) -> Result<Schema> {
            unimplemented!()
        }

        fn prepare(&mut self) -> Result<()> {
            unimplemented!()
        }

        fn set_substrait_plan(&mut self, _plan: &[u8]) -> Result<()> {
            unimplemented!()
        }
    }

    fn warehouse_error(message: &str) -> Error {
        Error::with_message_and_status(message, Status::Internal)
    }

    /// A lost Bridge session: the lookup never reached BigQuery.
    fn bridge_error() -> Error {
        let mut err = Error::with_message_and_status("session lost", Status::IO);
        err.sqlstate = b"08R06".map(|b| b as _);
        err
    }

    /// The engine-level mode a [`FakeBigQueryEngine`] reports.
    enum Mode {
        RecordReplay,
        Sidecar,
    }

    /// A BigQuery engine that reports `mode` and forwards everything else to a
    /// mock engine.
    struct FakeBigQueryEngine {
        mode: Mode,
        inner: Arc<dyn AdapterEngine>,
    }

    impl FakeBigQueryEngine {
        fn with_mode(mode: Mode) -> Arc<dyn AdapterEngine> {
            let mock = AdapterImpl::new_mock(
                AdapterType::Bigquery,
                BTreeMap::default(),
                DEFAULT_RESOLVED_QUOTING,
                Arc::new(DefaultTypeOps::new(AdapterType::Bigquery)),
                Arc::new(DefaultStmtSplitter),
            );
            Arc::new(Self {
                mode,
                inner: Arc::clone(mock.engine()),
            })
        }
    }

    impl AdapterEngine for FakeBigQueryEngine {
        fn adapter_type(&self) -> AdapterType {
            AdapterType::Bigquery
        }

        fn backend(&self) -> Backend {
            backend_of(AdapterType::Bigquery)
        }

        fn quoting(&self) -> ResolvedQuoting {
            self.inner.quoting()
        }

        fn splitter(&self) -> &dyn StmtSplitter {
            self.inner.splitter()
        }

        fn type_ops(&self) -> &Arc<dyn TypeOps> {
            self.inner.type_ops()
        }

        fn query_comment(&self) -> &QueryCommentConfig {
            self.inner.query_comment()
        }

        fn config(&self, key: &str) -> Option<std::borrow::Cow<'_, str>> {
            self.inner.config(key)
        }

        fn get_config(&self) -> &AdapterConfig {
            self.inner.get_config()
        }

        fn query_retry_policy(&self) -> &QueryRetryPolicy {
            self.inner.query_retry_policy()
        }

        fn relation_cache(&self) -> &Arc<RelationCache> {
            self.inner.relation_cache()
        }

        fn behavior(&self) -> &Arc<Behavior> {
            self.inner.behavior()
        }

        fn behavior_flag_overrides(&self) -> &BTreeMap<String, bool> {
            self.inner.behavior_flag_overrides()
        }

        fn is_record_replay(&self) -> bool {
            matches!(self.mode, Mode::RecordReplay)
        }

        fn is_sidecar(&self) -> bool {
            matches!(self.mode, Mode::Sidecar)
        }

        fn fingerprint(&self) -> u64 {
            0
        }

        fn fingerprint_for_config(&self, _config: &AdapterConfig) -> AdapterResult<u64> {
            Ok(self.fingerprint())
        }

        fn new_connection(
            &self,
            state: Option<&State>,
            node_id: Option<String>,
        ) -> AdapterResult<Box<dyn Connection>> {
            self.inner.new_connection(state, node_id)
        }

        fn new_connection_with_config(
            &self,
            config: &AdapterConfig,
        ) -> AdapterResult<Box<dyn Connection>> {
            self.inner.new_connection_with_config(config)
        }
    }

    fn live_engine() -> Arc<dyn AdapterEngine> {
        engine_with(AdapterType::Bigquery, false, &[])
    }

    /// Drives the check through [`Adapter`], the entry point the run-start
    /// registration uses, on `conn`. The catalog is quoted, the way
    /// `filter_missing_schemas` passes it.
    fn missing_schemas_on(
        engine: Arc<dyn AdapterEngine>,
        time_machine: Option<TimeMachine>,
        token: CancellationToken,
        conn: &DatasetConnection,
        wanted: &[&str],
    ) -> AdapterResult<Vec<String>> {
        let adapter_type = engine.adapter_type();
        let adapter = Adapter::new(
            Arc::new(AdapterImpl::new(engine, None)),
            time_machine,
            token,
        );
        drop_thread_local_connection();
        // Parks `conn` in this thread's slot, so the adapter borrows it instead of connecting.
        drop(ConnectionGuard::new(adapter_type, Box::new(conn.clone())));
        let env = minijinja::Environment::new();
        let state = State::new_for_env(&env);
        let missing = adapter
            .missing_schemas(&state, "`my-project`", wanted)
            .map(|missing| missing.into_iter().map(str::to_string).collect());
        drop_thread_local_connection();
        missing
    }

    fn missing_schemas(conn: &DatasetConnection, wanted: &[&str]) -> AdapterResult<Vec<String>> {
        missing_schemas_on(live_engine(), None, never_cancels(), conn, wanted)
    }

    #[dbt_runtime::worker_test]
    fn asks_for_each_wanted_dataset_by_its_exact_name() {
        // BigQuery resolves dataset names case-sensitively, so `Analytics`
        // existing says nothing about `analytics`: it has to be created.
        let conn = DatasetConnection::new(&["Analytics"]);
        let missing = missing_schemas(&conn, &["Analytics", "analytics"]).unwrap();
        assert_eq!(missing, ["analytics"]);
        // The lookup unquotes the catalog.
        assert_eq!(
            conn.asked(),
            ["my-project.Analytics", "my-project.analytics"]
        );
    }

    #[dbt_runtime::worker_test]
    fn reports_hidden_datasets_missing_without_asking() {
        let conn = DatasetConnection::new(&["_scratch"]);
        let missing = missing_schemas(&conn, &["_scratch"]).unwrap();
        assert_eq!(missing, ["_scratch"]);
        assert!(conn.asked().is_empty(), "{:?}", conn.asked());
    }

    #[dbt_runtime::worker_test]
    fn a_failed_lookup_counts_as_missing_for_that_dataset_only() {
        let conn = DatasetConnection::new(&["analytics"])
            .failing(
                "secret",
                warehouse_error("googleapi: Error 403: Access Denied: Dataset: accessDenied"),
            )
            .failing(
                "busy",
                warehouse_error("googleapi: Error 403: Quota exceeded: quotaExceeded"),
            );
        let missing = missing_schemas(&conn, &["secret", "busy", "analytics"]).unwrap();
        assert_eq!(missing, ["secret", "busy"]);
        assert_eq!(
            conn.asked(),
            [
                "my-project.secret",
                "my-project.busy",
                "my-project.analytics"
            ]
        );
    }

    #[dbt_runtime::worker_test]
    fn a_bridge_error_stops_the_check() {
        let conn = DatasetConnection::new(&["analytics"]).failing("lost", bridge_error());
        let err = missing_schemas(&conn, &["lost", "analytics"]).unwrap_err();
        assert!(err.is_bridge(), "{err}");
        assert_eq!(conn.asked(), ["my-project.lost"]);
    }

    #[dbt_runtime::worker_test]
    fn a_cancelled_run_stops_the_check() {
        let source = CancellationTokenSource::new();
        let token = source.token();
        source.cancel();
        let conn = DatasetConnection::new(&["analytics"]);
        let err =
            missing_schemas_on(live_engine(), None, token, &conn, &["analytics"]).unwrap_err();
        assert_eq!(err.kind(), AdapterErrorKind::Cancelled, "{err}");
        assert!(conn.asked().is_empty(), "{:?}", conn.asked());
    }

    #[dbt_runtime::worker_test]
    fn recorded_replayed_and_sidecar_runs_list_instead_of_asking() {
        // Time Machine record runs on a real engine, so only the adapter's time
        // machine marks it.
        let (recorder, _events) = EventRecorder::new();
        let runs = [
            (
                "record/replay",
                FakeBigQueryEngine::with_mode(Mode::RecordReplay),
                None,
            ),
            (
                "sidecar",
                FakeBigQueryEngine::with_mode(Mode::Sidecar),
                None,
            ),
            (
                "Time Machine",
                live_engine(),
                Some(TimeMachine::recorder(Arc::new(recorder))),
            ),
        ];
        for (run, engine, time_machine) in runs {
            let conn = DatasetConnection::new(&["Analytics", "marts"]);
            let wanted = ["analytics", "MARTS", "staging"];
            let missing =
                missing_schemas_on(engine, time_machine, never_cancels(), &conn, &wanted).unwrap();
            // The listing compares lowercased names on both sides.
            assert_eq!(missing, ["staging"], "{run}");
            assert_eq!(conn.listings(), 1, "{run}");
            assert!(conn.asked().is_empty(), "{run}: {:?}", conn.asked());
        }
    }
}
