# dbt_macro_assets
All adapter macros are currently maintained in:
* [dbt-labs/dbt-adapters](https://github.com/dbt-labs/dbt-adapters)
* [databricks/dbt-databricks](https://github.com/databricks/dbt-databricks)

## Changelog

### [2026-12-02]
  - dbt-duckdb: snapshots on a Quack server stage in `<alias>.dbt_temp`; `duckdb__current_timestamp` returns `current_timestamp` (https://github.com/duckdb/duckdb-quack/issues/374); `get_dbt_valid_to_current` is dispatchable and DuckDB avoids `nullif` (https://github.com/duckdb/duckdb-quack/issues/375). dbt-duckdb stages Quack snapshots in `dbt_temp` too since https://github.com/duckdb/dbt-duckdb/pull/1037 (not in 1.12.0), but still uses `now()` and `nullif`. `build_snapshot_staging_table` is now dispatched, and local DuckDB snapshots stage as before

### [2026-11-12]
  - dbt-bigquery: new shared `get_function_javascript_options` hook (dispatched, renders nothing by default) called after `LANGUAGE js` in `default__get_aggregate_function_create_replace_signature` and `bigquery__scalar_function_create_replace_signature_javascript`; `bigquery__get_function_javascript_options` renders `OPTIONS (library=[...])` from the `external_libraries` config for JavaScript UDFs (Fusion-first; not yet upstream)

### [2026-11-07]
  - dbt-bigquery: `bigquery__scalar_function_create_replace_signature_sql` omits `RETURNS` when a SQL function has no `returns`, so BigQuery infers the type from the body (Fusion-first; not yet upstream)

### [2026-10-11]
  - dbt-databricks: drop no-op create_indexes and commit from the snapshot materialization from PR #1691 (commit d6fefeb6ef601164ed76e2ce7d4049a756fec548)

### [2026-10-06]
  - dbt-databricks: emit constraint ALTER statements in a stable order from PR #1698

### [2026-09-30]
  - dbt-databricks: seed single materialization path from databricks/dbt-databricks#1690 (commit a9e368fa88d5fda1ee0e3eeb34732737ff57162c)

### [2026-09-24]
  - dbt-databricks: gate view/metric_view ALTER on matching relation type from PR #1687

### [2026-09-16]
  - dbt-athena: v1.11.0, vendored from the `dbt-athena` wheel's
    `dbt/include/athena/` (42 files, 2212 SQL LOC). Note the macros ship in the
    `dbt-athena` distribution, NOT `dbt-athena-community`, which is an empty
    shim that merely depends on it.
    No loader change was needed: `internal_package_names` derives the directory
    name as `dbt-{adapter_type}`, and Athena inherits no other adapter's macros.
    `sample_profiles.yml` is not vendored: `is_metadata_file` accepts only
    `dbt_project.yml`, `packages.yml`, `profile_template.yml` and `__init__.py`
    in an internal package, and the sample profile is covered by `dbt init`.

### [2026-08-19]
  - dbt-databricks: view full-refresh precedence from commit 45351e11517d3f37c5ac7a736b5fcba453d3f368

### [2026-03-04]
  - dbt-databricks: v1.11.5 (commit 24325a3195171d36972804e545b2ccf967ab575d)

### [2024-06-10]
  - dbt-databricks: commit ed96fec25ebdcf3f434819b4f15706cebd236a78 (HEAD -> 1.9.latest, origin/1.9.latest)

### [2024-05-19]
  - dbt-adapters: 730ff025e20d79ec26815987b91e4ec48d20910e
  - dbt-snowflake: 13a7ad3f6d0b1fa4b3b05fa238fc6806aaf356eb (excluding `catalog_relations` support)
