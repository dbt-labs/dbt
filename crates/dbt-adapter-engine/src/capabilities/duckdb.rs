//! DuckDB version workarounds, checked against the engine that is loaded.

use arrow_array::Array;
use arrow_array::cast::AsArray;
use dbt_adbc::Connection;

use crate::error::{
    AdapterError, AdapterErrorKind, AdapterResult, adbc_error_to_adapter_error,
    arrow_error_to_adapter_error,
};

pub fn disable_buggy_duckdb_window_optimizer(conn: &mut dyn Connection) -> AdapterResult<()> {
    let mut stmt = conn.new_statement().map_err(adbc_error_to_adapter_error)?;
    // DuckDB #28843 can produce incorrect ROW_NUMBER values. Check the loaded
    // engine because DuckDB can come from the system instead of the pinned CDN.
    stmt.set_sql_query(
        "SELECT version() IN ('v2.0.0', 'v2.0.1')
           AND NOT list_contains(string_split(current_setting('disabled_optimizers'), ','),
                                 'top_n_window_elimination')",
    )
    .map_err(adbc_error_to_adapter_error)?;
    let batch = stmt
        .execute()
        .map_err(adbc_error_to_adapter_error)?
        .next()
        .transpose()
        .map_err(arrow_error_to_adapter_error)?;
    let needs_workaround = batch
        .as_ref()
        .and_then(|batch| batch.columns().first())
        .and_then(|column| column.as_boolean_opt())
        .filter(|column| column.len() == 1 && !column.is_null(0))
        .ok_or_else(|| {
            AdapterError::new(
                AdapterErrorKind::Internal,
                "DuckDB optimizer version check did not return a Boolean",
            )
        })?
        .value(0);
    if needs_workaround {
        stmt.set_sql_query(
            "SET GLOBAL disabled_optimizers = concat_ws(',',
                nullif(current_setting('disabled_optimizers'), ''), 'top_n_window_elimination')",
        )
        .map_err(adbc_error_to_adapter_error)?;
        stmt.execute_update().map_err(adbc_error_to_adapter_error)?;
    }
    Ok(())
}
