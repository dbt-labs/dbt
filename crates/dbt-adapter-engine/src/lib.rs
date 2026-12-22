//! The dbt Adapter Engine.

#![allow(clippy::let_and_return)]
#![allow(clippy::single_match)]

use adbc_core::options::OptionValue;

pub mod behavior;
pub mod capabilities;

pub mod clickhouse;
pub mod databricks;
pub mod duckdb;

pub mod concat_batches;

/// Cow module for managing copy-on-write data structures (mostly strings).
pub mod cow;

pub mod error;
pub mod load_catalogs;

pub mod map_reduce;
pub use map_reduce::ConnectionFactory;
pub use map_reduce::MapReduce;

pub mod noop_connection;
pub mod query_comment;
pub mod record_batch;
pub mod retry;
pub mod sidecar_client;
pub mod sql_types;
pub mod statement;
pub mod stmt_splitter;

pub type Options = Vec<(String, OptionValue)>;

/// The database option that holds the [AuthMethod](dbt_auth::AuthMethod) the database's connections authenticate with.
///
/// The adapter layer keeps it and never passes it to the driver. Its value is
/// [AuthMethod::as_str](dbt_auth::AuthMethod::as_str); parse it back with [AuthMethod::parse](dbt_auth::AuthMethod::parse).
pub const AUTH_METHOD_OPTION: &str = "dbt.auth_method";
