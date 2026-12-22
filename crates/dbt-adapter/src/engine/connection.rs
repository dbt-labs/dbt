use std::collections::HashSet;
use std::fmt;

use adbc_core::error::{Error, Result, Status};
use adbc_core::options::{InfoCode, ObjectDepth, OptionConnection, OptionValue};
use arrow_array::RecordBatchReader;
use arrow_schema::Schema;
use dbt_adapter_engine::AUTH_METHOD_OPTION;
use dbt_adbc::{Connection, Statement};
use dbt_auth::AuthMethod;

/// The connection option that holds the config fingerprint of the engine that opened the
/// connection, as the 8 little-endian bytes of a `u64`. Only [AdapterConnection] keeps it.
///
/// The connection pool reuses a connection only among engines with an identical connection
/// configuration; a connection whose fingerprint does not match the borrowing engine is discarded
/// rather than reused.
pub(crate) const FINGERPRINT_OPTION: &str = "dbt.fingerprint";

/// The [FINGERPRINT_OPTION] of `conn`, or 0 if it has none.
pub(crate) fn connection_fingerprint(conn: &dyn Connection) -> u64 {
    conn.get_option_bytes(OptionConnection::Other(FINGERPRINT_OPTION.to_owned()))
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .map_or(0, u64::from_le_bytes)
}

/// Sets the [FINGERPRINT_OPTION] of `conn`.
pub(crate) fn set_connection_fingerprint(
    conn: &mut dyn Connection,
    fingerprint: u64,
) -> Result<()> {
    conn.set_option(
        OptionConnection::Other(FINGERPRINT_OPTION.to_owned()),
        OptionValue::Bytes(fingerprint.to_le_bytes().to_vec()),
    )
}

/// The [Connection] that [AdapterDatabase](super::database::AdapterDatabase) hands out. It
/// delegates every call to the connection the driver opened, except [AUTH_METHOD_OPTION], which
/// it answers with the [AuthMethod] of the database it was opened on, and [FINGERPRINT_OPTION],
/// which it keeps itself.
///
/// Many methods of [Connection] have defaults that panic or do nothing, so every method is
/// forwarded explicitly. Forward any method added to [Connection] here too.
pub(crate) struct AdapterConnection {
    inner: Box<dyn Connection>,
    auth_method: Option<AuthMethod>,
    /// 0 until [FINGERPRINT_OPTION] is set.
    fingerprint: u64,
}

impl AdapterConnection {
    pub(crate) fn new(inner: Box<dyn Connection>, auth_method: Option<AuthMethod>) -> Self {
        Self {
            inner,
            auth_method,
            fingerprint: 0,
        }
    }
}

impl Connection for AdapterConnection {
    fn new_statement(&mut self) -> Result<Box<dyn Statement>> {
        self.inner.new_statement()
    }

    fn update_node_id(&mut self, node_id: Option<String>) {
        self.inner.update_node_id(node_id)
    }

    fn cancel(&mut self) -> Result<()> {
        self.inner.cancel()
    }

    fn get_info<'a>(
        &'a self,
        codes: Option<HashSet<InfoCode>>,
    ) -> Result<Box<dyn RecordBatchReader + Send + 'a>> {
        self.inner.get_info(codes)
    }

    fn get_objects<'a>(
        &'a self,
        depth: ObjectDepth,
        catalog: Option<&'a str>,
        db_schema: Option<&'a str>,
        table_name: Option<&'a str>,
        table_type: Option<Vec<&'a str>>,
        column_name: Option<&'a str>,
    ) -> Result<Box<dyn RecordBatchReader + Send + 'a>> {
        self.inner.get_objects(
            depth,
            catalog,
            db_schema,
            table_name,
            table_type,
            column_name,
        )
    }

    fn get_table_schema(
        &self,
        catalog: Option<&str>,
        db_schema: Option<&str>,
        table_name: &str,
    ) -> Result<Schema> {
        self.inner.get_table_schema(catalog, db_schema, table_name)
    }

    fn get_table_types<'a>(&'a self) -> Result<Box<dyn RecordBatchReader + Send + 'a>> {
        self.inner.get_table_types()
    }

    fn get_statistic_names<'a>(&'a self) -> Result<Box<dyn RecordBatchReader + Send + 'a>> {
        self.inner.get_statistic_names()
    }

    fn get_statistics<'a>(
        &'a self,
        catalog: Option<&'a str>,
        db_schema: Option<&'a str>,
        table_name: Option<&'a str>,
        approximate: bool,
    ) -> Result<Box<dyn RecordBatchReader + Send + 'a>> {
        self.inner
            .get_statistics(catalog, db_schema, table_name, approximate)
    }

    fn commit(&mut self) -> Result<()> {
        self.inner.commit()
    }

    fn rollback(&mut self) -> Result<()> {
        self.inner.rollback()
    }

    fn read_partition<'a>(
        &'a self,
        partition: &'a [u8],
    ) -> Result<Box<dyn RecordBatchReader + Send + 'a>> {
        self.inner.read_partition(partition)
    }

    fn set_option(&mut self, key: OptionConnection, value: OptionValue) -> Result<()> {
        match (key, value) {
            // The database owns the auth method; its connections only report it.
            (OptionConnection::Other(name), _) if name == AUTH_METHOD_OPTION => {
                Err(Error::with_message_and_status(
                    format!("{AUTH_METHOD_OPTION} is read-only on a connection"),
                    Status::InvalidArguments,
                ))
            }
            (OptionConnection::Other(name), OptionValue::Bytes(bytes))
                if name == FINGERPRINT_OPTION =>
            {
                let bytes = <[u8; 8]>::try_from(bytes).map_err(|bytes| {
                    Error::with_message_and_status(
                        format!("{FINGERPRINT_OPTION} must be 8 bytes, got {}", bytes.len()),
                        Status::InvalidArguments,
                    )
                })?;
                self.fingerprint = u64::from_le_bytes(bytes);
                Ok(())
            }
            (OptionConnection::Other(name), _) if name == FINGERPRINT_OPTION => {
                Err(Error::with_message_and_status(
                    format!("{FINGERPRINT_OPTION} must be bytes"),
                    Status::InvalidArguments,
                ))
            }
            (key, value) => self.inner.set_option(key, value),
        }
    }

    fn get_option_string(&self, key: OptionConnection) -> Result<String> {
        match key {
            OptionConnection::Other(name) if name == AUTH_METHOD_OPTION => self
                .auth_method
                .map(|auth_method| auth_method.as_str().to_owned())
                .ok_or_else(|| {
                    Error::with_message_and_status(
                        format!("{AUTH_METHOD_OPTION} is not set"),
                        Status::NotFound,
                    )
                }),
            key => self.inner.get_option_string(key),
        }
    }

    fn get_option_bytes(&self, key: OptionConnection) -> Result<Vec<u8>> {
        match key {
            OptionConnection::Other(name) if name == FINGERPRINT_OPTION => {
                Ok(self.fingerprint.to_le_bytes().to_vec())
            }
            key => self.inner.get_option_bytes(key),
        }
    }

    fn get_option_int(&self, key: OptionConnection) -> Result<i64> {
        self.inner.get_option_int(key)
    }

    fn get_option_double(&self, key: OptionConnection) -> Result<f64> {
        self.inner.get_option_double(key)
    }

    fn debug_fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.debug_fmt(f)
    }
}
