use std::collections::BTreeMap;

use dbt_adapter_core::AdapterType;
use minijinja::Value;

use crate::macro_test_harness::MacroTestHarness;

fn format_column(name: &str, dtype: &str) -> String {
    let sql = include_str!(
        "../../src/dbt_macro_assets/dbt-databricks/macros/relations/column/columns_spec_ddl.sql"
    );
    let harness = MacroTestHarness::for_adapter(AdapterType::Databricks)
        .with_macro_at_path(
            "dbt_databricks",
            "databricks__format_column",
            sql,
            "dbt_macro_assets/dbt-databricks/macros/relations/column/columns_spec_ddl.sql",
        )
        .build()
        .expect("harness should build");
    let column = Value::from(BTreeMap::from([
        ("name", Value::from(name)),
        ("column", Value::from(name)),
        ("dtype", Value::from(dtype)),
    ]));
    harness
        .render(
            "{{ databricks__format_column(col)['formatted'] }}",
            BTreeMap::from([("col".to_string(), column)]),
        )
        .expect("render should succeed")
        .trim()
        .to_string()
}

/// From https://github.com/dbt-labs/dbt/issues/17569
#[test]
fn test_struct_field_case_does_not_change_the_type() {
    assert_eq!(
        format_column("size", "struct<Width:int,Height:int>"),
        format_column("size", "struct<width:int,height:int>")
    );
}

/// From https://github.com/dbt-labs/dbt/issues/17569
#[test]
fn test_nested_not_null_does_not_change_the_type() {
    assert_eq!(
        format_column("size", "struct<width:int not null,height:int not null>"),
        "size struct<width:int,height:int>"
    );
    assert_eq!(
        format_column("labels", "array<string not null>"),
        "labels array<string>"
    );
    assert_eq!(
        format_column("sizes", "array<struct<Width:int not null> not null>"),
        "sizes array<struct<width:int>>"
    );
}

#[test]
fn test_different_types_stay_different() {
    let expected = format_column("size", "struct<width:int>");
    for other in [
        "struct<width:string>",
        "struct<depth:int>",
        "struct<width:int,height:int>",
        "array<int>",
    ] {
        assert_ne!(expected, format_column("size", other), "{other}");
    }
}

#[test]
fn test_not_null_in_a_quoted_field_name_stays() {
    assert_eq!(
        format_column("size", "struct<`x not null y`:int not null,z:int not null>"),
        "size struct<`x not null y`:int,z:int>"
    );
    assert_ne!(
        format_column("size", "struct<`x not null y`:int not null>"),
        format_column("size", "struct<`x y`:int>")
    );
}
