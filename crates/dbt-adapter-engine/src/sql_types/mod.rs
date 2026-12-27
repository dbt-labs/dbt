use std::borrow::Cow;
use std::sync::Arc;

use arrow_schema::{DataType, Field};
use dbt_adapter_core::AdapterType;
use dbt_adapter_sql::format_ident;
use dbt_adapter_sql::types::SqlType;

use crate::error::{AdapterError, AdapterErrorKind, AdapterResult};

pub mod bigquery;
pub mod databricks;

// TODO: Add keys here as necessary
pub const REDSHIFT_METADATA_SQL_TYPE_KEY: &str = "Type";
pub const BIGQUERY_METADATA_SQL_TYPE_KEY: &str = "Type";
// XXX: Snowflake does DATA_TYPE for GetTableSchema and SNOWFLAKE_TYPE for other queries...
pub const SNOWFLAKE_METADATA_SQL_TYPE_KEY: &str = "DATA_TYPE";
pub const FABRIC_METADATA_SQL_TYPE_KEY: &str = "DATA_TYPE";
pub const CLICKHOUSE_METADATA_SQL_TYPE_KEY: &str = "data_type";

pub trait TypeOps: Send + Sync {
    fn adapter_type(&self) -> AdapterType;

    /// Picks a SQL type for a given Arrow DataType and renders it as SQL.
    ///
    /// The implementation is dialect-specific.
    fn format_arrow_type_as_sql(
        &self,
        data_type: &DataType,
        nullable: bool,
        out: &mut String,
    ) -> AdapterResult<()>;

    /// Renders a given SqlType as SQL.
    ///
    /// The implementation is dialect-specific.
    fn format_sql_type(&self, sql_type: SqlType, out: &mut String) -> AdapterResult<()>;

    fn parse_into_nullable_arrow_type(&self, s: &str) -> AdapterResult<(DataType, bool)>;

    fn parse_into_arrow_type(&self, s: &str) -> AdapterResult<DataType> {
        self.parse_into_nullable_arrow_type(s).map(|(dt, _)| dt)
    }

    fn get_original_sql_type_from_field<'f>(
        &self,
        field: &'f Field,
    ) -> AdapterResult<Cow<'f, str>> {
        original_type_string(self.adapter_type(), field)
            .map(Ok)
            .unwrap_or_else(|| {
                let mut out = String::new();
                self.format_arrow_type_as_sql(field.data_type(), field.is_nullable(), &mut out)
                    .map(|_| Cow::Owned(out))
            })
    }

    /// Format a CAST target from retained SQL metadata when available.
    fn format_field_as_cast_type(&self, field: &Field, out: &mut String) -> AdapterResult<()> {
        let Some(original) = original_type_string(self.adapter_type(), field) else {
            return self.format_arrow_type_as_sql(field.data_type(), field.is_nullable(), out);
        };
        let parsed = SqlType::parse(self.adapter_type(), original.as_ref()).map(|(ty, _)| ty);
        let mut sql_type = match self.adapter_type() {
            AdapterType::Bigquery => match bigquery::complete_cast_type(parsed.ok()) {
                Some(sql_type) => sql_type,
                // Legacy metadata can omit type arguments. Keep the Arrow fallback
                // used by schema conversion instead of emitting an invalid CAST.
                None => {
                    return self.format_arrow_type_as_sql(
                        field.data_type(),
                        field.is_nullable(),
                        out,
                    );
                }
            },
            _ => {
                parsed.map_err(|error| AdapterError::new(AdapterErrorKind::NotSupported, error))?
            }
        };
        sql_type.normalize_for_cast(self.adapter_type());
        self.format_sql_type(sql_type, out)
    }

    /// Return internal type representation for the given source type inferred from seed data.
    /// The correct mapping is not necessarily the same, or logically the same, as the source type.
    /// The mapping is defined for compatibility with DBT seed files and is determined as follows:
    ///
    /// 1. Create a seed CSV file for which DataFusion listing table provider would return
    ///    the source type.
    /// 2. Run pure-Python `dbt seed` on that file on that file and checking what gets created in
    ///    the remote data warehouse.
    /// 3. Return corresponding internal type for given warehouse's type for given dialect.
    ///
    /// Note that in particular DataFusion listing table provider may return same Arrow DataType
    /// for data that's treated differently by pure-Python `dbt seed`. In such case, the mapping is
    /// not well defined and we have a problem.
    fn adapt_seed_type(&self, _data_type: &DataType) -> Option<DataType>;

    /// A parser for a column description, which is "everything in a column definition, except the
    /// column's name", where column definition is as in CREATE TABLE.
    fn parse_column_description(&self, s: &str) -> AdapterResult<Field>;

    /// Normalize two SQL type strings and compare them for equality.
    fn normalize_and_compare_sql_types(&self, lhs: &str, rhs: &str) -> AdapterResult<bool>;

    /// Check whether a SQL literal is compatible with the given Arrow DataType.
    ///
    /// Returns `Ok(false)` when the literal's precision/scale would overflow the column type
    /// (currently only relevant for Decimal on Snowflake and DuckDB). All other adapters and
    /// all non-Decimal types return `Ok(true)`.
    fn can_cast_literal_to_type(
        &self,
        _literal: &str,
        _data_type: &DataType,
    ) -> AdapterResult<bool> {
        Ok(true)
    }

    fn cast_from_quoted_string_literal_unsupported_for(&self, data_type: &DataType) -> bool {
        use AdapterType::*;

        match self.adapter_type() {
            Bigquery => bigquery::cast_from_quoted_string_literal_unsupported(data_type),
            // String fixtures for ARRAY/STRUCT/MAP columns are SQL expressions injected verbatim,
            // e.g. `named_struct(...)`. Data types: https://docs.databricks.com/aws/en/sql/language-manual/sql-ref-datatypes
            Databricks => databricks::is_complex_type(data_type),
            _ => false,
        }
    }

    /// Format a SQL identifier, quoting it if necessary for this dialect.
    fn format_ident(&self, id: &str) -> String {
        format_ident::format_ident(id, self.adapter_type())
    }

    /// Returns true if the identifier SHOULD be quoted when formatting to
    /// source code to preserve the casing of the provided identifier in this
    /// backend's dialect.
    fn need_quotes_for_ident(&self, id: &str) -> bool {
        let adapter_type = self.adapter_type();
        dbt_adapter_sql::ident::must_be_quoted(id, adapter_type)
            // In Snowflake, unquoted identifiers are normalized to uppercase,
            // therefore if the identifier contains any lowercase characters, it
            // needs to be quoted to preserve the original casing.
            || (matches!(adapter_type, AdapterType::Snowflake) && id.chars().any(|c| c.is_ascii_lowercase()))
            // In Redshift, unquoted identifiers are normalized to lowercase,
            // therefore if the identifier contains any uppercase characters, it
            // needs to be quoted to preserve the original casing.
            || (matches!(adapter_type, AdapterType::Redshift) && id.chars().any(|c| c.is_ascii_uppercase()))
    }
}

pub trait TypeOpsFactory: Send + Sync {
    fn create(&self, adapter_type: AdapterType) -> Arc<dyn TypeOps>;
}

pub const fn get_field_sql_type_metadata_key(adapter_type: AdapterType) -> &'static str {
    match adapter_type {
        AdapterType::Bigquery => BIGQUERY_METADATA_SQL_TYPE_KEY,
        AdapterType::Redshift => REDSHIFT_METADATA_SQL_TYPE_KEY,
        AdapterType::Snowflake => SNOWFLAKE_METADATA_SQL_TYPE_KEY,
        AdapterType::Databricks => todo!(),
        AdapterType::Postgres => todo!(),
        AdapterType::Salesforce => todo!(),
        AdapterType::Spark => todo!(),
        AdapterType::DuckDB | AdapterType::LakeCompute | AdapterType::MotherDuck => todo!(),
        AdapterType::Fabric => FABRIC_METADATA_SQL_TYPE_KEY,
        AdapterType::ClickHouse => CLICKHOUSE_METADATA_SQL_TYPE_KEY,
        AdapterType::Exasol => "DATA_TYPE",
        AdapterType::Starburst => todo!(),
        // Emitted by adbc_driver_athena (dbt-labs/athena#6).
        AdapterType::Athena => "ATHENA:type",
        AdapterType::Trino => todo!(),
        AdapterType::Dremio => todo!(),
        AdapterType::Oracle => todo!(),
        AdapterType::Datafusion => todo!(),
    }
}

pub fn original_type_string<'a>(
    adapter_type: AdapterType,
    field: &'a Field,
) -> Option<Cow<'a, str>> {
    // The first step is trying to the original SQL type from the `Field` by
    // probing the `<VENDOR>::type` metadata key as proposed in [1].
    //
    // [1]: https://github.com/apache/arrow-adbc/issues/3449
    let sql_type_string = dbt_adapter_sql::types::original_type_string(adapter_type, field)
        .map(|s| Cow::Borrowed(s.as_str()));

    match (adapter_type, sql_type_string) {
        (_, s @ Some(_)) => s,
        (AdapterType::Bigquery, None) => {
            // this can build a SQL type from the "Type" metadata key
            bigquery::field_to_string(field)
        }
        (_, s) => s,
    }
}
