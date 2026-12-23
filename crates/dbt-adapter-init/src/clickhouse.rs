//! ClickHouse connection initialization.

use std::borrow::Cow;

use adbc_core::error::{Error, Result, Status};
use dbt_adapter_sql::ident::clickhouse::Ident;
use dbt_adbc::Connection;
use dbt_auth::AdapterConfig;

/// The profile `schema` (a ClickHouse database; the driver maps it to the
/// ADBC schema).
pub fn target_schema(config: &AdapterConfig) -> Option<Cow<'_, str>> {
    config.get_string("schema").filter(|s| !s.is_empty())
}

/// Mirrors dbclient.py `_ensure_database`: the server rejects every request
/// whose default database does not exist, so a fresh target could never
/// bootstrap itself. `conn` must have no current schema set.
pub fn ensure_database(conn: &mut dyn Connection, config: &AdapterConfig) -> Result<()> {
    let Some(db_name) = target_schema(config) else {
        return Ok(());
    };

    let db_exists = |conn: &mut dyn Connection| -> Result<bool> {
        let mut stmt = conn.new_statement()?;
        stmt.set_sql_query(&exists_database_sql(&db_name))?;
        let mut reader = stmt.execute()?;
        let batch = reader
            .next()
            .transpose()
            .map_err(|e| Error::with_message_and_status(e.to_string(), Status::Internal))?;
        // EXISTS DATABASE returns a single UInt8 row.
        let Some(batch) = batch else {
            return Ok(false);
        };
        if batch.num_rows() == 0 {
            return Ok(false);
        }
        let column = batch
            .column(0)
            .as_any()
            .downcast_ref::<arrow_array::UInt8Array>()
            .ok_or_else(|| {
                Error::with_message_and_status(
                    format!(
                        "unexpected EXISTS DATABASE result type: {}",
                        batch.column(0).data_type()
                    ),
                    Status::Internal,
                )
            })?;
        Ok(column.value(0) != 0)
    };

    if db_exists(conn)? {
        return Ok(());
    }
    let create_sql = create_database_sql(
        &db_name,
        config.get_str("database_engine"),
        config.get_str("cluster"),
    );
    let mut stmt = conn.new_statement()?;
    stmt.set_sql_query(&create_sql)?;
    stmt.execute_update().map_err(|e| {
        Error::with_message_and_status(
            format!("Failed to create {db_name} database due to ClickHouse exception: {e}"),
            Status::InvalidArguments,
        )
    })?;
    if !db_exists(conn)? {
        return Err(Error::with_message_and_status(
            format!("Failed to create database {db_name} for unknown reason"),
            Status::InvalidArguments,
        ));
    }
    Ok(())
}

/// dbclient.py `_ensure_database` parity (incl. its clause spacing).
/// Divergence: identifiers are double-quoted via the shared ident helper
/// instead of query.py's backtick quoting — equivalent for ClickHouse.
pub fn exists_database_sql(database: &str) -> String {
    format!("EXISTS DATABASE {}", Ident::from_unquoted(database))
}

/// See [`exists_database_sql`].
pub fn create_database_sql(
    database: &str,
    database_engine: Option<&str>,
    cluster: Option<&str>,
) -> String {
    let engine_clause = match database_engine {
        Some(engine) if !engine.is_empty() => format!(" ENGINE {engine} "),
        _ => String::new(),
    };
    let cluster_clause = match cluster {
        Some(cluster) if !cluster.trim().is_empty() => format!(" ON CLUSTER \"{cluster}\" "),
        _ => String::new(),
    };
    format!(
        "CREATE DATABASE IF NOT EXISTS {}{cluster_clause}{engine_clause}",
        Ident::from_unquoted(database)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ensure_database_sql_mirrors_python() {
        assert_eq!(exists_database_sql("my_db"), "EXISTS DATABASE \"my_db\"");
        // '"' doubling in quoted identifiers verified against ClickHouse 26.3
        assert_eq!(
            exists_database_sql("we\"ird"),
            "EXISTS DATABASE \"we\"\"ird\""
        );
        assert_eq!(
            create_database_sql("my_db", None, None),
            "CREATE DATABASE IF NOT EXISTS \"my_db\""
        );
        assert_eq!(
            create_database_sql("my_db", Some(""), Some("  ")),
            "CREATE DATABASE IF NOT EXISTS \"my_db\""
        );
        assert_eq!(
            create_database_sql("my_db", Some("Replicated"), Some("test_shard")),
            "CREATE DATABASE IF NOT EXISTS \"my_db\" ON CLUSTER \"test_shard\"  ENGINE Replicated "
        );
    }
}
