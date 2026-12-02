//! Snapshot tests for `compose_catalog_attach_stmts`.
//!
//! Each scenario under `tests/data/duckdb_attach/<scenario>/catalogs.yml` is parsed and the
//! joined ATTACH (and optional `INSTALL ducklake`) statements are snapshotted to a sibling
//! `output.snap` for side-by-side reviewability.
//! Update goldens: `cargo insta review` or `cargo insta accept`.
//! Run: `cargo xtask test --llm --no-external-deps -p dbt-adapter --test duckdb_attach`
use dbt_schemas::schemas::dbt_catalogs_deprecated::DbtCatalogs;

use dbt_adapter_engine::duckdb::attach::compose_catalog_attach_stmts;

const SCENARIOS: &[&str] = &[
    "alias_collision_error",
    "athena_full_options",
    "athena_minimal",
    "ducklake_full_options",
    "ducklake_minimal",
    "empty_alias_error",
    "glue_endpoint_type",
    "glue_explicit_endpoint",
    "horizon_duckdb",
    "horizon_duckdb_user_overrides",
    "iceberg_rest_endpoint_type_glue",
    "iceberg_rest_full_options",
    "iceberg_rest_minimal",
    "iceberg_rest_string_bool_options",
    "local_filesystem_no_attach",
    "multi_catalog_iceberg_rest",
    "multi_catalog_with_ducklake",
    "s3_tables_endpoint_type",
    "unity_duckdb",
];

fn render(yaml: &str) -> String {
    let parsed: dbt_yaml::Value = dbt_yaml::from_str(yaml).expect("valid YAML");
    let dbt_yaml::Value::Mapping(repr, span) = parsed else {
        panic!("fixture must be a top-level mapping");
    };
    let catalogs = DbtCatalogs::new(repr, span);
    let view = catalogs.view().expect("valid v2 catalog view");
    match compose_catalog_attach_stmts(&view, "duckdb") {
        Ok(stmts) => stmts.join("\n"),
        Err(e) => format!("error: {:?}: {}", e.kind(), e),
    }
}

#[test]
fn attach_fixtures() {
    let fixtures_root =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/duckdb_attach");
    for scenario in SCENARIOS {
        let scenario_dir = fixtures_root.join(scenario);
        let yaml = std::fs::read_to_string(scenario_dir.join("catalogs.yml"))
            .unwrap_or_else(|_| panic!("read fixture: {scenario}"));
        insta::with_settings!(
            {
                prepend_module_to_snapshot => false,
                snapshot_path => &scenario_dir,
                snapshot_suffix => "",
                omit_expression => true,
            },
            { insta::assert_snapshot!("output", render(&yaml)) }
        );
    }
}

/// Only the local DuckDB engine loads AWS's `athena` extension: lake compute attaches
/// the other catalogs and leaves Athena out, with no INSTALL/LOAD prelude.
#[test]
fn lake_compute_does_not_attach_athena() {
    let yaml = r#"
catalogs:
  - name: ath
    type: athena
    table_format: iceberg
    config:
      duckdb:
        region: us-west-2
        workgroup: dbt-duckdb
        location_root: s3://my-bucket/dbt/
  - name: lake_demo
    type: ducklake
    table_format: default
    config:
      duckdb:
        metadata_path: "metadata.db"
"#;
    let parsed: dbt_yaml::Value = dbt_yaml::from_str(yaml).expect("valid YAML");
    let dbt_yaml::Value::Mapping(repr, span) = parsed else {
        panic!("fixture must be a top-level mapping");
    };
    let catalogs = DbtCatalogs::new(repr, span);
    let view = catalogs.view().expect("valid v2 catalog view");
    let stmts = compose_catalog_attach_stmts(&view, "lakecompute").expect("composes");
    assert_eq!(
        stmts,
        vec![
            "INSTALL ducklake".to_string(),
            "ATTACH IF NOT EXISTS 'ducklake:metadata.db' AS lake_demo".to_string(),
        ]
    );
}
