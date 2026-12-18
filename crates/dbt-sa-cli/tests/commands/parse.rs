use dbt_common::constants::DBT_TARGET_DIR_NAME;
use dbt_common::{FsResult, current_function_name};
use dbt_test_utils::task::{ProjectEnv, TaskSeq};

use crate::common::TaskSeqExt;

#[dbt_runtime::test]
async fn parse_hello_world() -> FsResult<()> {
    let env = ProjectEnv::immutable_sa("tests/data/hello_world")?;
    TaskSeq::new(current_function_name!())
        .fs_sa("parse --show progress")
        .execute_in(&env)
        .await?;
    Ok(())
}

/// A source table takes the `+freshness` set for sources in `dbt_project.yml`. A table that
/// sets part of its freshness takes the rest from the project (dbt-labs/dbt#16746).
#[dbt_runtime::test]
async fn parse_source_inherits_project_freshness() -> FsResult<()> {
    let env = ProjectEnv::immutable_sa("tests/data/project_source_freshness")?;
    TaskSeq::new(current_function_name!())
        .fs_sa("parse")
        .task_fn(|_project_env, test_env, _task_index| {
            let path = test_env
                .temp_dir
                .join(DBT_TARGET_DIR_NAME)
                .join("manifest.json");
            let manifest: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let freshness = |table: &str| {
                let id = format!("source.project_source_freshness.raw.{table}");
                let freshness = &manifest["sources"][id.as_str()]["freshness"];
                let rule = |key: &str| {
                    (
                        freshness[key]["count"].as_i64(),
                        freshness[key]["period"].as_str().map(str::to_owned),
                    )
                };
                (rule("warn_after"), rule("error_after"))
            };
            let rule = |count, period: &str| (Some(count), Some(period.to_owned()));

            assert_eq!(
                freshness("inherits_all"),
                (rule(12, "hour"), rule(24, "hour"))
            );
            assert_eq!(
                freshness("sets_warn_after"),
                (rule(1, "day"), rule(24, "hour"))
            );
            Ok(())
        })
        .execute_in(&env)
        .await?;
    Ok(())
}
