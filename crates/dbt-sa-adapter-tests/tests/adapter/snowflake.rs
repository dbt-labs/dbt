//! Snowflake adapter method and feature tests (see the `adapter` module).

use crate::common::FS_RUNNER;

use dbt_adapter_core::AdapterType;
use dbt_common::{FsResult, current_function_name};
use dbt_test_utils::adapter_record_replay::{
    AdapterRecordReplayTurn, FileOverride, run_fs_record_replay_task_seq,
};

async fn run_fs_record_replay_snowflake(test_name: &str, project_path: &str) -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        test_name,
        project_path,
        AdapterType::Snowflake.as_ref(),
        None,
        &["compile"],
        None,
        &[],
    )
    .await
}

async fn run_fs_record_replay_snowflake_with_flags(
    test_name: &str,
    project_path: &str,
    flags: &str,
) -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        test_name,
        project_path,
        AdapterType::Snowflake.as_ref(),
        None,
        &["compile"],
        Some(flags.to_string()),
        &[],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_create_schema() -> FsResult<()> {
    run_fs_record_replay_snowflake(current_function_name!(), "tests/data/adapter/create_schema")
        .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_drop_schema() -> FsResult<()> {
    run_fs_record_replay_snowflake(current_function_name!(), "tests/data/adapter/drop_schema").await
}

#[dbt_runtime::test]
async fn adapters_snowflake_get_relation() -> FsResult<()> {
    run_fs_record_replay_snowflake(current_function_name!(), "tests/data/adapter/get_relation")
        .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_get_relation_from_cache() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/get_relation_from_cache",
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_get_columns_in_relation() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/get_columns_in_relation",
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_get_columns_in_relation_missing() -> FsResult<()> {
    run_fs_record_replay_snowflake_with_flags(
        current_function_name!(),
        "tests/data/adapter/get_columns_in_relation_missing",
        "--static-analysis off",
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_get_column_schema_from_query() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/get_column_schema_from_query",
    )
    .await
}

#[dbt_runtime::test]
#[ignore = "@harry: this test is ignored because it requires a local query file"]
async fn adapters_snowflake_get_columns_in_relation_local() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/get_columns_in_relation_local",
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_drop_relation() -> FsResult<()> {
    run_fs_record_replay_snowflake(current_function_name!(), "tests/data/adapter/drop_relation")
        .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_equals() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/equals",
        "snowflake",
        None,
        &["run"],
        None,
        &[],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_get_ddl_prefix_for_create() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/get_ddl_prefix_for_create",
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_get_relation_with_schema() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/get_relation_with_schema",
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_needs_to_drop() -> FsResult<()> {
    run_fs_record_replay_snowflake(current_function_name!(), "tests/data/adapter/needs_to_drop")
        .await
}

// TODO: should we run this test in a separate DB for further
// isolation. Note that the test does not fail if db is polluted, but
// result is not stable.
#[dbt_runtime::test]
async fn adapters_snowflake_list_schemas() -> FsResult<()> {
    run_fs_record_replay_snowflake(current_function_name!(), "tests/data/adapter/list_schemas")
        .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_column_datatypes() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/column_datatypes",
        "snowflake",
        None,
        // run_0 creates the relations the test reads.
        &["run-operation seed_snowflake", "compile"],
        None,
        &[],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_metadata_source_freshness() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/metadata_source_freshness",
        "snowflake",
        None,
        // run_0 creates the relations the test reads.
        &["run-operation seed_snowflake", "source freshness"],
        None,
        &[],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_load_relation() -> FsResult<()> {
    run_fs_record_replay_snowflake(current_function_name!(), "tests/data/adapter/load_relation")
        .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_get_missing_columns() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/get_missing_columns",
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_check_schema_exists() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/check_schema_exists",
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_column_methods() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/column_methods",
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_relation_methods() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/relation_methods",
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_api_relation_create() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/api_relation_create",
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_get_incremental_strategy_macro() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/get_incremental_strategy_macro",
    )
    .await
}

#[dbt_runtime::test]
#[ignore = "FIXME: the recordings for this example have a race condition due to concurrent schemas fetch in pre-compile"]
async fn adapters_snowflake_rename_relation() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/rename_relation",
    )
    .await
}

#[dbt_runtime::test]
#[ignore = "TODO: the test example has a race condition so is potentially flaky due to - 'select *' immediately after truncate_relation still returns data"]
async fn adapters_snowflake_truncate_relation() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/truncate_relation",
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_add_query() -> FsResult<()> {
    run_fs_record_replay_snowflake(current_function_name!(), "tests/data/adapter/add_query").await
}

#[dbt_runtime::test]
async fn adapters_snowflake_behavior() -> FsResult<()> {
    run_fs_record_replay_snowflake(current_function_name!(), "tests/data/adapter/behavior").await
}

#[dbt_runtime::test]
async fn adapters_snowflake_snowflake_relation_methods() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/snowflake_relation_methods",
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_quote_as_configured_default() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/quote_as_configured_default",
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_quote_as_configured_provided() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/quote_as_configured_provided",
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_api_relation_object() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/api_relation_object",
    )
    .await
}

#[dbt_runtime::test]
/// https://github.com/dbt-labs/fs/issues/4175
/// using repro: https://github.com/dbt-labs/scratch/tree/main/repros/snapshot_timestamp_types
async fn adapters_snowflake_get_relations_by_pattern() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/get_relations_by_pattern",
    )
    .await
}

#[dbt_runtime::test]
/// This `build` step is expected to be successful
/// Test `compile` step is expected to see no outputs from the debug block
async fn adapters_snowflake_debug_snapshot_simple() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/snapshot_simple",
        "snowflake",
        None,
        &[
            // this materializes model and snapshot
            "build",
            "compile --select +snapshot_columns",
        ],
        None,
        &[("DBT_ENGINE_EXPERIMENTAL_SNAPSHOT_COLUMNS", "1")],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_run_filter_flags() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/run_filter_flags",
        "snowflake",
        None,
        &[
            "run --select data",
            "run --select empty_model --empty", // the recorded sql has limit 0
            "run --select empty_ignored_model --empty", // no limit
            "run --select sample_model --sample {{'end': '2025-01-03', 'start': '2025-01-01'}}", // has a time range based filter
            "run --select sample_ignored_model --sample {{'end': '2025-01-03', 'start': '2025-01-01'}}", // no filter
        ],
        None,
        &[],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_udfs() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/snowflake_udfs",
        AdapterType::Snowflake.as_ref(),
        None,
        &["run"],
        None,
        &[("DBT_ENGINE_EXPERIMENTAL_LIST_UDFS", "1")],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_dynamic_table() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/dynamic_table",
        AdapterType::Snowflake.as_ref(),
        None,
        &[
            AdapterRecordReplayTurn::new("run-operation set_up", &[]), //run_0: create source table
            AdapterRecordReplayTurn::new("run", &[]), // run_1: CREATE all dynamic tables
            AdapterRecordReplayTurn::new(
                "run",
                &[FileOverride {
                    original: "dbt_project.yml",
                    overriding_file: "_project_overrides/run_2.yml",
                }],
            ), // run_2: ALTER (config changes via override)
            AdapterRecordReplayTurn::new(
                "run --full-refresh",
                &[FileOverride {
                    original: "dbt_project.yml",
                    overriding_file: "_project_overrides/run_3.yml",
                }],
            ), // run_3: REPLACE (restored config via override)
        ],
        None,
        &[],
    )
    .await
}

/// Merge custom incremental dynamic tables with `snowflake_dynamic_table_create_or_alter` off, one
/// model per scenario (see the project's README): merges across two rounds of source changes,
/// `append_only`, an ephemeral upstream, `--empty`, dynamic table attributes and ALTER, a switch to a
/// regular dynamic table and back, and `--full-refresh`. `verify` prints [PASS]/[FAIL] lines.
#[dbt_runtime::test]
async fn adapters_snowflake_custom_incremental_dynamic_table() -> FsResult<()> {
    const PROJECT: &str = "dbt_project.yml";
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/custom_incremental_dynamic_table",
        AdapterType::Snowflake.as_ref(),
        None,
        &[
            AdapterRecordReplayTurn::new("run-operation set_up", &[]), // run_0: sources, tag, policy
            AdapterRecordReplayTurn::new("run --empty --select orders_empty", &[]), // run_1
            AdapterRecordReplayTurn::new("run", &[]), // run_2: create, columns discovered
            AdapterRecordReplayTurn::new("run-operation apply_changes", &[]), // run_3: round 1, a grant
            AdapterRecordReplayTurn::new(
                "run",
                &[FileOverride {
                    original: PROJECT,
                    overriding_file: "_project_overrides/round_1.yml",
                }],
            ), // run_4: refreshes; orders_attrs altered; orders_switch to a regular DT
            AdapterRecordReplayTurn::new(
                "run-operation verify --args {{\"stage\":\"after_round_1\"}}",
                &[],
            ), // run_5
            AdapterRecordReplayTurn::new("run-operation apply_more_changes", &[]), // run_6: round 2
            AdapterRecordReplayTurn::new(
                "run",
                &[FileOverride {
                    original: PROJECT,
                    overriding_file: "_project_overrides/round_2.yml",
                }],
            ), // run_7: refreshes; orders_switch back to a CI DT
            AdapterRecordReplayTurn::new(
                "run-operation verify --args {{\"stage\":\"after_round_2\"}}",
                &[],
            ), // run_8
            AdapterRecordReplayTurn::new("run --full-refresh", &[]), // run_9: CREATE OR REPLACE
            AdapterRecordReplayTurn::new(
                "run-operation verify --args {{\"stage\":\"after_full_refresh\"}}",
                &[],
            ), // run_10
        ],
        None,
        &[],
    )
    .await
}

/// Custom incremental dynamic tables with `snowflake_dynamic_table_create_or_alter` on, one model per
/// change (see the project's README): a body edit and a `cluster_by` change sync in place, a widened
/// or dropped column is applied in place, and a reorder, a narrowed type or a type change fails
/// with dbt's `--full-refresh` hint, which recovers. `verify` prints [PASS]/[FAIL] lines.
#[dbt_runtime::test]
async fn adapters_snowflake_custom_incremental_dynamic_table_create_or_alter() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/custom_incremental_dynamic_table_create_or_alter",
        AdapterType::Snowflake.as_ref(),
        None,
        &[
            AdapterRecordReplayTurn::new("run-operation set_up", &[]), // run_0
            AdapterRecordReplayTurn::new("run", &[]),                  // run_1: create
            AdapterRecordReplayTurn::new("run-operation prepare", &[]), // run_2: created_on, attributes out of band
            AdapterRecordReplayTurn::new(
                "run",
                &[FileOverride {
                    original: "dbt_project.yml",
                    overriding_file: "_project_overrides/evolved.yml",
                }],
            ), // run_3: the evolved models; the three err_ models fail with the hint
            AdapterRecordReplayTurn::new("run-operation apply_changes", &[]), // run_4
            AdapterRecordReplayTurn::new(
                "run --exclude err_reorder err_type_narrow err_type_change",
                &[],
            ), // run_5: the edited body merges the changes
            AdapterRecordReplayTurn::new(
                "run --full-refresh --select err_reorder err_type_narrow err_type_change",
                &[],
            ), // run_6: --full-refresh recovers
            AdapterRecordReplayTurn::new("run-operation verify", &[]),  // run_7
        ],
        None,
        &[],
    )
    .await
}

/// Snowflake behaviors a CI DT runs into, one model each (see the project's README): no change
/// tracking, `{{ this }}`, changes not deduplicated per key, a widened source column, an upstream
/// `table` model dbt replaces. The goldies pin the errors.
#[dbt_runtime::test]
async fn adapters_snowflake_custom_incremental_dynamic_table_edge_cases() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/custom_incremental_dynamic_table_edge_cases",
        AdapterType::Snowflake.as_ref(),
        None,
        &[
            "run-operation set_up",
            "run", // run_1: no_change_tracking and self_reference fail at discovery
            "run-operation apply_changes", // run_2
            "run --exclude no_change_tracking self_reference", // run_3: two refreshes fail; stg_orders replaced
            "run-operation verify",                            // run_4
        ],
        None,
        &[],
    )
    .await
}

/// Append custom incremental dynamic tables, one model per scenario (see the project's README): the
/// design doc's stream-static join, audit log of deletes and snapshot, `full_refresh=false`, and a
/// merge -> append switch through CREATE OR ALTER. `verify` prints [PASS]/[FAIL] lines.
#[dbt_runtime::test]
async fn adapters_snowflake_custom_incremental_dynamic_table_append() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/custom_incremental_dynamic_table_append",
        AdapterType::Snowflake.as_ref(),
        None,
        &[
            AdapterRecordReplayTurn::new("run-operation set_up", &[]), // run_0
            AdapterRecordReplayTurn::new("run", &[]), // run_1: create, columns discovered
            AdapterRecordReplayTurn::new("run-operation apply_changes", &[]), // run_2: round 1
            AdapterRecordReplayTurn::new("run", &[]), // run_3: no-op builds, refreshes
            AdapterRecordReplayTurn::new(
                "run-operation verify --args {{\"stage\":\"after_refresh\"}}",
                &[],
            ), // run_4
            AdapterRecordReplayTurn::new("run --full-refresh", &[]), // run_5: full_refresh=false models kept
            AdapterRecordReplayTurn::new(
                "run-operation verify --args {{\"stage\":\"after_full_refresh\"}}",
                &[],
            ), // run_6
            AdapterRecordReplayTurn::new("run-operation apply_more_changes", &[]), // run_7: round 2
            AdapterRecordReplayTurn::new(
                "run",
                &[FileOverride {
                    original: "dbt_project.yml",
                    overriding_file: "_project_overrides/switched.yml",
                }],
            ), // run_8: CREATE OR ALTER; events_switch merge -> append
            AdapterRecordReplayTurn::new(
                "run-operation verify --args {{\"stage\":\"after_switch\"}}",
                &[],
            ), // run_9
        ],
        None,
        &[],
    )
    .await
}

/// `execute_as_user` (with `use_secondary_roles`) and `row_timestamp` on dynamic tables, a
/// custom incremental dynamic table, a table and an incremental model: CREATE, a no-op run, the
/// in-place ALTERs, and a CREATE OR ALTER run that re-declares them. The last turn prints what
/// Snowflake reports, which the stdout goldie pins.
#[dbt_runtime::test]
async fn adapters_snowflake_dynamic_table_execute_as_user_row_timestamp() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/dynamic_table_execute_as_user_row_timestamp",
        AdapterType::Snowflake.as_ref(),
        None,
        &[
            AdapterRecordReplayTurn::new("run-operation set_up", &[]), // run_0: source table
            AdapterRecordReplayTurn::new("run", &[]),                  // run_1: CREATE everything
            AdapterRecordReplayTurn::new("run", &[]), // run_2: no change reads back as no change
            AdapterRecordReplayTurn::new(
                "run",
                &[FileOverride {
                    original: "dbt_project.yml",
                    overriding_file: "_project_overrides/changed.yml",
                }],
            ), // run_3: ALTER ... SET ROW_TIMESTAMP and SET EXECUTE AS USER ... USE SECONDARY ROLES NONE
            AdapterRecordReplayTurn::new(
                "run",
                &[FileOverride {
                    original: "dbt_project.yml",
                    overriding_file: "_project_overrides/create_or_alter.yml",
                }],
            ), // run_4: CREATE OR ALTER re-declares the clauses
            AdapterRecordReplayTurn::new("run-operation verify", &[]), // run_5: print the end state
        ],
        None,
        &[],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_dynamic_table_backfill_from() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/dynamic_table_backfill_from",
        AdapterType::Snowflake.as_ref(),
        None,
        &[
            AdapterRecordReplayTurn::new("run-operation set_up", &[]), // run_0: source tables
            AdapterRecordReplayTurn::new("run", &[]),                  // run_1: CREATE everything
            AdapterRecordReplayTurn::new("run", &[]), // run_2: no change reads back as no change
            AdapterRecordReplayTurn::new(
                "run",
                &[FileOverride {
                    original: "dbt_project.yml",
                    overriding_file: "_project_overrides/changed.yml",
                }],
            ), // run_3: a changed source replaces, a removed one is ignored, SET FROZEN WHERE
            AdapterRecordReplayTurn::new(
                "run",
                &[FileOverride {
                    original: "dbt_project.yml",
                    overriding_file: "_project_overrides/create_or_alter.yml",
                }],
            ), // run_4: CREATE OR ALTER restates the backfill, and rejects the removed one
            AdapterRecordReplayTurn::new("run-operation verify", &[]), // run_5: print the end state
        ],
        None,
        &[],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_seed_datatypes() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/seed_datatypes/snowflake",
        AdapterType::Snowflake.as_ref(),
        None,
        &["seed"],
        None,
        &[],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_seed_empty() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/seed_empty",
        AdapterType::Snowflake.as_ref(),
        None,
        &["seed"],
        Some("--empty".to_string()),
        &[],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_sql_with_trailing_comments() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/sql_with_trailing_comments",
        AdapterType::Snowflake.as_ref(),
        None,
        &["run"],
        None,
        &[],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_query_comment() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/query_comment",
        "snowflake",
        None,
        &["run"],
        None,
        &[],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_query_comment_with_split() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/query_comment_with_split",
        "snowflake",
        None,
        &["run"],
        None,
        &[],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_legacy_iceberg_materializations() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/iceberg_tables_legacy",
        AdapterType::Snowflake.as_ref(),
        None,
        &["run"],
        None,
        &[],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_iceberg_builtin() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/snowflake_iceberg_builtin_catalog",
        AdapterType::Snowflake.as_ref(),
        Some("icebergBuiltinTestSchema".to_string()),
        &["run"],
        None,
        &[],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_iceberg_grants_tags() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/snowflake_iceberg_grants_tags",
        AdapterType::Snowflake.as_ref(),
        Some("icebergrestschemafusion".to_string()),
        &["run"],
        None,
        &[],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_catalog_v2_format_change_drop() -> FsResult<()> {
    // Regression test: with catalogs.yml v2 active, a table model that
    // switches format (Iceberg-REST -> plain native Snowflake) across runs,
    // against the same physical relation, must go through the shared
    // `drop.sql` -> `snowflake__drop_table` path, which calls
    // `adapter.build_catalog_relation(relation.database)` with a bare
    // database-name string. This previously panicked a `debug_assert!` in
    // `from_model_config_and_catalogs_v2` because the v1/v2 dispatch branch
    // was checked before the bare-string special case. See
    // `from_linked_database_name` in `catalog_relation.rs`.
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/snowflake_catalog_v2_format_change_drop",
        AdapterType::Snowflake.as_ref(),
        None,
        &[
            AdapterRecordReplayTurn::new("run", &[]), // run_1: CREATE as Iceberg-REST table
            AdapterRecordReplayTurn::new(
                "run",
                &[FileOverride {
                    original: "dbt_project.yml",
                    overriding_file: "_project_overrides/run_2.yml",
                }],
            ), // run_2: format change -> DROP + CREATE as native table
        ],
        None,
        &[],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_expand_collated_columns() -> FsResult<()> {
    run_fs_record_replay_snowflake(
        current_function_name!(),
        "tests/data/adapter/snowflake_expand_collated_columns",
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_store_failures() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/store_failures",
        AdapterType::Snowflake.as_ref(),
        None,
        &[
            // Make sure `one` exists
            "run --select one",
            // Run a test that does _not_ store failures
            "test --select not_null_one_id",
            // Run a test that _does_ store failures
            "test",
        ],
        None,
        &[],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_copy_tags() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/snowflake_copy_tags",
        AdapterType::Snowflake.as_ref(),
        None,
        &["run"],
        None,
        &[],
    )
    .await
}

#[dbt_runtime::test]
async fn adapters_snowflake_dynamic_table_create_or_alter() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/dynamic_table_create_or_alter",
        AdapterType::Snowflake.as_ref(),
        None,
        &[
            AdapterRecordReplayTurn::new("run-operation set_up", &[]), // run_0: source table, governance objects
            AdapterRecordReplayTurn::new("run", &[]), // run_1: CREATE all dynamic tables
            AdapterRecordReplayTurn::new("run-operation prepare", &[]), // run_2: record created_on, set attributes out of band
            AdapterRecordReplayTurn::new(
                "run",
                &[FileOverride {
                    original: "dbt_project.yml",
                    overriding_file: "_project_overrides/run_3.yml",
                }],
            ), // run_3: SQL edits + config changes, deployed via CREATE OR ALTER
            AdapterRecordReplayTurn::new("run-operation verify", &[]), // run_4: read back and print PASS/FAIL per expectation
        ],
        None,
        &[],
    )
    .await
}

/// Schema changes CREATE OR ALTER cannot express (column reorder, type narrowing, an incompatible
/// type change) and a transient flip it cannot make surface Snowflake's error; `--full-refresh` recovers. `on_configuration_change: fail`
/// aborts the run. The failing turns' stderr goldies pin the errors.
#[dbt_runtime::test]
async fn adapters_snowflake_dynamic_table_create_or_alter_errors() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/dynamic_table_create_or_alter_errors",
        AdapterType::Snowflake.as_ref(),
        None,
        &[
            AdapterRecordReplayTurn::new("run-operation set_up", &[]), // run_0: source table
            AdapterRecordReplayTurn::new("run", &[]), // run_1: CREATE all dynamic tables
            AdapterRecordReplayTurn::new(
                "run --select err_reorder err_transient_drift err_type_narrow err_type_change ok_evolve",
                &[FileOverride {
                    original: "dbt_project.yml",
                    overriding_file: "_project_overrides/run_3.yml",
                }],
            ), // run_2: column reorder and transient drift error, the sibling deploys
            AdapterRecordReplayTurn::new("run --select err_fail_fast", &[]), // run_3: fail-fast on a config change
            AdapterRecordReplayTurn::new(
                "run --full-refresh --select err_reorder err_transient_drift err_type_narrow err_type_change",
                &[],
            ), // run_4: --full-refresh recovers
            AdapterRecordReplayTurn::new("run-operation verify", &[]),       // run_5: read back
        ],
        None,
        &[],
    )
    .await
}

/// Managed dynamic Iceberg tables: a query and target lag edit syncs in place via
/// `CREATE OR ALTER DYNAMIC ICEBERG TABLE`; `refresh_mode` changes and native <-> Iceberg
/// conversions are rebuilt with `CREATE OR REPLACE`; a changed Iceberg base location is rejected by
/// Snowflake and recovered with `--full-refresh`. Recorded against a Snowflake account with an
/// external volume (`EXVOL`).
#[dbt_runtime::test]
async fn adapters_snowflake_dynamic_table_create_or_alter_iceberg() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/dynamic_table_create_or_alter_iceberg",
        AdapterType::Snowflake.as_ref(),
        None,
        &[
            AdapterRecordReplayTurn::new("run-operation set_up", &[]), // run_0: source table
            AdapterRecordReplayTurn::new("run", &[]), // run_1: CREATE the dynamic tables
            AdapterRecordReplayTurn::new("run-operation prepare", &[]), // run_2: record created_on
            AdapterRecordReplayTurn::new(
                "run",
                &[FileOverride {
                    original: "dbt_project.yml",
                    overriding_file: "_project_overrides/run_3.yml",
                }],
            ), // run_3: evolve; the base location change errors, the siblings deploy
            AdapterRecordReplayTurn::new("run --full-refresh --select ice_identity_change", &[]), // run_4: recover
            AdapterRecordReplayTurn::new("run-operation verify", &[]), // run_5: read back
        ],
        None,
        &[],
    )
    .await
}

/// Control: with the flag off, a SQL-only edit is still a no-op and `--full-refresh` deploys it.
#[dbt_runtime::test]
async fn adapters_snowflake_dynamic_table_create_or_alter_flag_off() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/dynamic_table_create_or_alter_flag_off",
        AdapterType::Snowflake.as_ref(),
        None,
        &[
            AdapterRecordReplayTurn::new("run-operation set_up", &[]), // run_0: source table
            AdapterRecordReplayTurn::new("run", &[]), // run_1: CREATE the dynamic table
            AdapterRecordReplayTurn::new(
                "run",
                &[FileOverride {
                    original: "dbt_project.yml",
                    overriding_file: "_project_overrides/run_2.yml",
                }],
            ), // run_2: SQL-only edit, no-op
            AdapterRecordReplayTurn::new("run-operation verify_noop", &[]), // run_3
            AdapterRecordReplayTurn::new("run --full-refresh", &[]), // run_4: deploys the edit
            AdapterRecordReplayTurn::new("run-operation verify_refreshed", &[]), // run_5
        ],
        None,
        &[],
    )
    .await
}

/// Grants on a function name the object as a function
/// (https://github.com/dbt-labs/fs/issues/17585). Snowflake also needs the
/// argument types: `grant usage on function <name>(integer) to public`.
#[dbt_runtime::test]
async fn adapters_snowflake_function_grants() -> FsResult<()> {
    run_fs_record_replay_task_seq(
        env!("CARGO_MANIFEST_DIR"),
        &FS_RUNNER,
        current_function_name!(),
        "tests/data/adapter/function_grants",
        AdapterType::Snowflake.as_ref(),
        None,
        &["build"],
        None,
        &[],
    )
    .await
}
