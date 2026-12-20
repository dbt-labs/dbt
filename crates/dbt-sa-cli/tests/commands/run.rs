use dbt_common::constants::{
    DBT_COMPILED_DIR_NAME, DBT_EPHEMERAL_DIR_NAME, DBT_RUN_DIR_NAME, DBT_TARGET_DIR_NAME,
};
use dbt_common::{FsResult, current_function_name};
use dbt_test_utils::task::{ProjectEnv, TaskSeq};

use crate::common::TaskSeqExt;

/// A model alias can contain a path separator. The run file of such a model is named
/// after the file of the model and stays in its directory, so two aliases that end in the
/// same component do not share a file. An ephemeral model with such an alias does not
/// replace the file of another ephemeral model.
#[dbt_runtime::test]
async fn run_keeps_files_of_alias_with_path_separator_in_place() -> FsResult<()> {
    let env = ProjectEnv::immutable_sa("tests/data/alias_with_path_separator")?;

    TaskSeq::new(current_function_name!())
        .fs_sa("run")
        .task_fn(|_project_env, test_env, _task_index| {
            let target = test_env.temp_dir.join(DBT_TARGET_DIR_NAME);
            let file_names = |dir: std::path::PathBuf| {
                let mut names = std::fs::read_dir(&dir)
                    .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .collect::<Vec<_>>();
                names.sort();
                names
            };
            let models = "alias_with_path_separator/models";

            assert_eq!(
                file_names(target.join(DBT_EPHEMERAL_DIR_NAME)),
                ["plain_ephemeral.sql"]
            );
            assert_eq!(
                file_names(target.join(DBT_RUN_DIR_NAME).join(models)),
                [
                    "other_separator_table.sql",
                    "reads_plain_ephemeral.sql",
                    "reads_separator_table.sql",
                    "separator_table.sql"
                ]
            );
            // The file of `plain_ephemeral` and the model that reads it hold its own SQL,
            // whichever ephemeral model is rendered last.
            for file in [
                target
                    .join(DBT_EPHEMERAL_DIR_NAME)
                    .join("plain_ephemeral.sql"),
                target
                    .join(DBT_COMPILED_DIR_NAME)
                    .join(models)
                    .join("reads_plain_ephemeral.sql"),
            ] {
                let sql = std::fs::read_to_string(&file)
                    .unwrap_or_else(|e| panic!("{}: {e}", file.display()));
                assert!(
                    sql.contains("__dbt__cte__plain_ephemeral as (")
                        && sql.contains("select 1 as id"),
                    "{}: {sql}",
                    file.display()
                );
            }
            Ok(())
        })
        .execute_in(&env)
        .await?;

    Ok(())
}

/// A model that refers to an ephemeral model whose alias has a path separator fails, and
/// the error says why.
#[dbt_runtime::test]
async fn run_explains_reference_to_ephemeral_alias_with_path_separator() -> FsResult<()> {
    let env = ProjectEnv::immutable_sa("tests/data/ephemeral_alias_with_path_separator")?;

    TaskSeq::new(current_function_name!())
        .fs_sa("run")
        .execute_in(&env)
        .await?;

    Ok(())
}
