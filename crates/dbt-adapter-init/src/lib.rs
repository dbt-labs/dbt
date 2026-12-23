//! Initialization of an ADBC connection.
//!
//! This crate makes a new ADBC database or connection ready for use. For
//! example, it runs the initial SQL statements of a platform: it loads
//! extensions, creates secrets, applies settings, attaches databases or
//! creates the target database.
//!
//! It does not depend on `dbt-adapter` or `dbt-adapter-engine`, so a caller
//! that only opens connections can use it without them.
//!
//! The functions return ADBC errors. A configuration problem has the status
//! [`adbc_core::error::Status::InvalidArguments`].

use adbc_core::error::Result;
use dbt_adapter_core::AdapterType;
use dbt_adbc::Connection;
use dbt_auth::AdapterConfig;

pub mod clickhouse;
pub mod duckdb;

/// Make a new connection of `adapter_type` ready for use.
pub fn initialize(
    adapter_type: AdapterType,
    conn: &mut dyn Connection,
    config: &AdapterConfig,
) -> Result<()> {
    match adapter_type {
        AdapterType::ClickHouse => clickhouse::ensure_database(conn, config),
        AdapterType::DuckDB => duckdb::initialize(conn, config),
        _ => Ok(()),
    }
}
