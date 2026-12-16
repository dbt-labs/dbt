use std::borrow::Cow;

use arrow_schema::{DataType, Field};
use dbt_adapter_core::AdapterType;
use dbt_adapter_sql::types::SqlType;

use crate::sql_types::get_field_sql_type_metadata_key;

pub fn field_to_string<'a>(field: &'a Field) -> Option<Cow<'a, str>> {
    let type_key = get_field_sql_type_metadata_key(AdapterType::Bigquery);

    if let Some(original_ctype) = field.metadata().get(type_key) {
        // REPEATED - this is an Array type
        let is_array = field
            .metadata()
            .get("Repeated")
            .is_some_and(|v| v == "true");

        let inner_sql_type = match original_ctype.as_str() {
            "RECORD" => {
                // STRUCT/RECORD type, recurse and build original type.
                let struct_fields = match field.data_type() {
                    DataType::Struct(fields) => Some(fields),
                    DataType::List(element) if is_array => match element.data_type() {
                        DataType::Struct(fields) => Some(fields),
                        _ => None,
                    },
                    _ => None,
                };

                match struct_fields {
                    Some(fields) => {
                        let field_strings: Vec<String> = fields
                            .iter()
                            .map(|nested_field| {
                                let field_name = format!("`{}`", nested_field.name());
                                let field_type = field_to_string(nested_field)?;
                                Some(format!("{field_name} {field_type}"))
                            })
                            .collect::<Option<Vec<_>>>()?;
                        Cow::Owned(format!("STRUCT<{}>", field_strings.join(", ")))
                    }
                    None => Cow::Borrowed(original_ctype.as_str()),
                }
            }
            "INTEGER" => Cow::Borrowed("INT64"),
            "FLOAT" => Cow::Borrowed("FLOAT64"),
            "BOOLEAN" => Cow::Borrowed("BOOL"),
            // Pass through other types as-is
            other => Cow::Borrowed(other),
        };

        let sql_type = if is_array {
            Cow::Owned(format!("ARRAY<{}>", inner_sql_type))
        } else {
            inner_sql_type
        };
        Some(sql_type)
    } else {
        None
    }
}

/// The CAST target for a type parsed from retained metadata, or `None` if the
/// type is incomplete.
pub fn complete_cast_type(parsed: Option<SqlType>) -> Option<SqlType> {
    parsed.filter(SqlType::is_complete)
}

/// STRUCT and GEOGRAPHY columns cannot be cast from a quoted string literal.
pub fn cast_from_quoted_string_literal_unsupported(data_type: &DataType) -> bool {
    let is_struct = matches!(data_type, DataType::Struct(_));
    let is_geography = matches!(
        data_type,
        DataType::FixedSizeList(field, 1) if field.name() == "geography"
    );

    is_struct || is_geography
}
