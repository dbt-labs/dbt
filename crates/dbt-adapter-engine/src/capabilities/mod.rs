//! Server capabilities, probed once per engine.

pub mod clickhouse;
pub mod databricks;

pub use clickhouse::ClickHouseCapabilities;
