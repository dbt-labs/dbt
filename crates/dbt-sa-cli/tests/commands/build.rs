use dbt_common::{FsResult, current_function_name};
use dbt_test_utils::task::{ProjectEnv, TaskSeq};

use crate::common::TaskSeqExt;

/// `warn_error_options` set under `flags` in `dbt_project.yml` upgrades a data test with
/// `severity: warn` to an error, like the CLI option does.
#[dbt_runtime::test]
async fn build_applies_project_warn_error_options_to_data_tests() -> FsResult<()> {
    let env = ProjectEnv::immutable_sa("tests/data/project_warn_error_options")?;

    TaskSeq::new(current_function_name!())
        .fs_sa("build")
        .execute_in(&env)
        .await?;

    Ok(())
}
