//! DuckDB connection initialization.

use adbc_core::error::{Error, Result, Status};
use arrow_array::Array;
use arrow_array::cast::AsArray;
use dbt_adbc::Connection;
use dbt_auth::{AdapterConfig, AuthError};

/// Run the init SQL of the profile (extensions, secrets, settings and
/// attachments) on `conn`, and work around a known DuckDB bug.
pub fn initialize(conn: &mut dyn Connection, config: &AdapterConfig) -> Result<()> {
    let all_stmts = dbt_auth::generate_duckdb_init_sql(config).map_err(auth_error_to_adbc_error)?;
    // With dbt platform credentials, DuckDB runs behind Bridge, not in this
    // process, so the workaround does not apply.
    let uses_native_duckdb = !config.use_remote_credentials();

    for (idx, sql) in all_stmts.iter().enumerate() {
        const LOCK_CONFIGURATION: &str = "SET lock_configuration = ";
        // dbt-auth renders profile settings as `SET {key} = {literal}`. Apply
        // the workaround before a profile setting freezes the configuration.
        if uses_native_duckdb
            && sql
                .get(..LOCK_CONFIGURATION.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(LOCK_CONFIGURATION))
        {
            disable_buggy_duckdb_window_optimizer(conn)?;
        }
        let mut stmt = conn.new_statement()?;
        stmt.set_sql_query(sql)?;
        let _ = stmt.execute_update().map_err(|mut e| {
            e.message = format!("DuckDB init SQL statement {} failed: {e}", idx + 1);
            e.status = Status::Internal;
            e
        })?;
    }
    if uses_native_duckdb {
        disable_buggy_duckdb_window_optimizer(conn)?;
    }
    Ok(())
}

fn disable_buggy_duckdb_window_optimizer(conn: &mut dyn Connection) -> Result<()> {
    let mut stmt = conn.new_statement()?;
    // DuckDB #28843 can produce incorrect ROW_NUMBER values. Check the loaded
    // engine because DuckDB can come from the system instead of the pinned CDN.
    stmt.set_sql_query(
        "SELECT version() IN ('v2.0.0', 'v2.0.1')
           AND NOT list_contains(string_split(current_setting('disabled_optimizers'), ','),
                                 'top_n_window_elimination')",
    )?;
    let batch = stmt
        .execute()?
        .next()
        .transpose()
        .map_err(|e| Error::with_message_and_status(e.to_string(), Status::Internal))?;
    let needs_workaround = batch
        .as_ref()
        .and_then(|batch| batch.columns().first())
        .and_then(|column| column.as_boolean_opt())
        .filter(|column| column.len() == 1 && !column.is_null(0))
        .ok_or_else(|| {
            Error::with_message_and_status(
                "DuckDB optimizer version check did not return a Boolean",
                Status::Internal,
            )
        })?
        .value(0);
    if needs_workaround {
        stmt.set_sql_query(
            "SET GLOBAL disabled_optimizers = concat_ws(',',
                nullif(current_setting('disabled_optimizers'), ''), 'top_n_window_elimination')",
        )?;
        stmt.execute_update()?;
    }
    Ok(())
}

/// A configuration problem becomes `InvalidArguments`, as the crate documents.
fn auth_error_to_adbc_error(err: AuthError) -> Error {
    let internal = |message: String| Error::with_message_and_status(message, Status::Internal);
    match err {
        AuthError::Adbc(err) => err,
        AuthError::Config(message) => {
            Error::with_message_and_status(message, Status::InvalidArguments)
        }
        AuthError::JSON(err) => internal(err.to_string()),
        AuthError::YAML(err) => internal(err.to_string()),
        AuthError::Io(err) => internal(err.to_string()),
    }
}
