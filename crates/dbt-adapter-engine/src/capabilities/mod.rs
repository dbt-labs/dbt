//! Server capabilities, probed once per engine.

pub mod clickhouse;
pub mod databricks;
pub mod duckdb;

pub use clickhouse::ClickHouseCapabilities;
