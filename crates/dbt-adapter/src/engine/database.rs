use std::sync::Arc;

use adbc_core::error::{Error, Result, Status};
use adbc_core::options::{AdbcVersion, InfoCode, OptionConnection, OptionDatabase, OptionValue};
use arrow_array::Array;
use dbt_adbc::database::DatabaseInfo;
use dbt_adbc::{Connection, Database};
use dbt_auth::AuthMethod;

use super::connection::AdapterConnection;

/// The database option that holds the [AuthMethod] the database's connections authenticate with.
///
/// [AdapterDatabase] keeps it and never passes it to the driver. Its value is
/// [AuthMethod::as_str]; parse it back with [AuthMethod::parse].
pub(crate) const AUTH_METHOD_OPTION: &str = "dbt.auth_method";

/// The [Database] that [AdbcEngine](super::AdbcEngine) hands out. It delegates every call to the
/// database the driver built, except [AUTH_METHOD_OPTION], which it keeps itself.
pub(crate) struct AdapterDatabase {
    inner: Box<dyn Database>,
    auth_method: Option<AuthMethod>,
}

impl AdapterDatabase {
    pub(crate) fn new(inner: Box<dyn Database>, auth_method: Option<AuthMethod>) -> Self {
        Self { inner, auth_method }
    }
}

impl DatabaseInfo for AdapterDatabase {
    fn get_info(&mut self, info_code: InfoCode) -> Result<Arc<dyn Array>> {
        self.inner.get_info(info_code)
    }

    fn vendor_name(&mut self) -> Result<String> {
        self.inner.vendor_name()
    }

    fn vendor_version(&mut self) -> Result<String> {
        self.inner.vendor_version()
    }

    fn vendor_arrow_version(&mut self) -> Result<String> {
        self.inner.vendor_arrow_version()
    }

    fn vendor_sql(&mut self) -> Result<bool> {
        self.inner.vendor_sql()
    }

    fn vendor_substrait(&mut self) -> Result<bool> {
        self.inner.vendor_substrait()
    }

    fn driver_name(&mut self) -> Result<String> {
        self.inner.driver_name()
    }

    fn driver_version(&mut self) -> Result<String> {
        self.inner.driver_version()
    }

    fn driver_arrow_version(&mut self) -> Result<String> {
        self.inner.driver_arrow_version()
    }
}

impl Database for AdapterDatabase {
    fn new_connection(&self) -> Result<Box<dyn Connection>> {
        let connection = self.inner.new_connection()?;
        Ok(Box::new(AdapterConnection::new(
            connection,
            self.auth_method,
        )))
    }

    fn new_connection_with_opts(
        &self,
        opts: Vec<(OptionConnection, OptionValue)>,
    ) -> Result<Box<dyn Connection>> {
        let connection = self.inner.new_connection_with_opts(opts)?;
        Ok(Box::new(AdapterConnection::new(
            connection,
            self.auth_method,
        )))
    }

    fn set_option(&mut self, key: OptionDatabase, value: OptionValue) -> Result<()> {
        match (key, value) {
            (OptionDatabase::Other(name), OptionValue::String(value))
                if name == AUTH_METHOD_OPTION =>
            {
                let auth_method = AuthMethod::parse(&value).ok_or_else(|| {
                    Error::with_message_and_status(
                        format!("unknown {AUTH_METHOD_OPTION}: {value}"),
                        Status::InvalidArguments,
                    )
                })?;
                self.auth_method = Some(auth_method);
                Ok(())
            }
            (OptionDatabase::Other(name), _) if name == AUTH_METHOD_OPTION => {
                Err(Error::with_message_and_status(
                    format!("{AUTH_METHOD_OPTION} must be a string"),
                    Status::InvalidArguments,
                ))
            }
            (key, value) => self.inner.set_option(key, value),
        }
    }

    fn get_option_string(&self, key: OptionDatabase) -> Result<String> {
        match key {
            OptionDatabase::Other(name) if name == AUTH_METHOD_OPTION => self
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

    fn get_option_bytes(&self, key: OptionDatabase) -> Result<Vec<u8>> {
        self.inner.get_option_bytes(key)
    }

    fn get_option_int(&self, key: OptionDatabase) -> Result<i64> {
        self.inner.get_option_int(key)
    }

    fn get_option_double(&self, key: OptionDatabase) -> Result<f64> {
        self.inner.get_option_double(key)
    }

    fn adbc_version(&mut self) -> Result<AdbcVersion> {
        self.inner.adbc_version()
    }

    fn clone_box(&self) -> Box<dyn Database> {
        Box::new(Self::new(self.inner.clone_box(), self.auth_method))
    }
}
