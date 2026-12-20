use std::sync::Arc;

use adbc_core::error::Result;
use adbc_core::options::{AdbcVersion, InfoCode, OptionConnection, OptionDatabase, OptionValue};
use arrow_array::Array;
use dbt_adbc::database::DatabaseInfo;
use dbt_adbc::{Connection, Database};

/// The [Database] that [AdbcEngine](super::AdbcEngine) hands out. It delegates every call to the
/// database the driver built.
pub(crate) struct AdapterDatabase {
    inner: Box<dyn Database>,
}

impl AdapterDatabase {
    pub(crate) fn new(inner: Box<dyn Database>) -> Self {
        Self { inner }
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
        self.inner.new_connection()
    }

    fn new_connection_with_opts(
        &self,
        opts: Vec<(OptionConnection, OptionValue)>,
    ) -> Result<Box<dyn Connection>> {
        self.inner.new_connection_with_opts(opts)
    }

    fn set_option(&mut self, key: OptionDatabase, value: OptionValue) -> Result<()> {
        self.inner.set_option(key, value)
    }

    fn get_option_string(&self, key: OptionDatabase) -> Result<String> {
        self.inner.get_option_string(key)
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
        Box::new(Self::new(self.inner.clone_box()))
    }
}
