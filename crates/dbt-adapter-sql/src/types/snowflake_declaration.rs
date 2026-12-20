use super::{SqlType, snowflake::decode_snowflake_object_fields};
use crate::ident::Ident;
use arrow_schema::{DataType, Field};
use dbt_adapter_core::AdapterType;

/// Format a declaration without reducing container nullability to a scalar type model.
/// `encoded_members` is only for fields from the matching physical member codec.
pub fn type_declaration(
    field: &Field,
    encoded_members: bool,
    scalar: &dyn Fn(&Field) -> Result<Option<String>, String>,
) -> Result<String, String> {
    let value = if let Some(value) = scalar(field)? {
        value
    } else {
        match field.data_type() {
            DataType::Struct(fields) => {
                let decoded = if encoded_members {
                    decode_snowflake_object_fields(fields).map_err(|error| error.to_string())?
                } else {
                    None
                };
                let fields = decoded.as_ref().unwrap_or(fields);
                let members = fields
                    .iter()
                    .map(|member| {
                        let name = Ident::from_unquoted(member.name(), AdapterType::Snowflake)
                            .into_display(AdapterType::Snowflake);
                        Ok(format!(
                            "{name} {}",
                            type_declaration(member, encoded_members, scalar)?
                        ))
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                format!("OBJECT({})", members.join(", "))
            }
            DataType::List(element) => format!(
                "ARRAY({})",
                type_declaration(element, encoded_members, scalar)?
            ),
            DataType::Map(entries, _) => {
                let DataType::Struct(fields) = entries.data_type() else {
                    return Err("MAP declaration requires key and value fields".into());
                };
                if fields.len() != 2 {
                    return Err("MAP declaration requires two fields".into());
                }
                format!(
                    "MAP({}, {})",
                    type_declaration(&fields[0], encoded_members, scalar)?,
                    type_declaration(&fields[1], encoded_members, scalar)?
                )
            }
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => "VARCHAR".into(),
            DataType::Boolean
            | DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Float16
            | DataType::Float32
            | DataType::Float64
            | DataType::Decimal128(_, _)
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
            | DataType::Date32
            | DataType::Time32(_)
            | DataType::Time64(_)
            | DataType::Timestamp(_, _) => {
                SqlType::from_arrow_type(AdapterType::Snowflake, field.data_type())
                    .to_string(AdapterType::Snowflake)
            }
            unsupported => return Err(format!("Unsupported declaration type: {unsupported}")),
        }
    };
    Ok(if field.is_nullable() {
        value
    } else {
        format!("{value} NOT NULL")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::snowflake::snowflake_structured_physical_type;

    #[test]
    fn declaration_decodes_only_at_the_explicit_physical_boundary() {
        let logical = Field::new(
            "",
            DataType::Struct(
                vec![
                    Field::new("a", DataType::Utf8, false),
                    Field::new("A", DataType::Decimal128(8, 3), true),
                    Field::new("a.b,c\"d", DataType::Boolean, true),
                    Field::new("__sdf_sfobj1_0_61", DataType::Utf8, true),
                ]
                .into(),
            ),
            true,
        );
        let declaration = type_declaration(&logical, false, &|_| Ok(None)).unwrap();
        assert_eq!(
            declaration,
            r#"OBJECT("a" VARCHAR NOT NULL, "A" NUMBER(8, 3), "a.b,c""d" BOOLEAN, "__sdf_sfobj1_0_61" VARCHAR)"#
        );
        let physical = logical
            .clone()
            .with_data_type(snowflake_structured_physical_type(logical.data_type()).unwrap());
        assert_eq!(
            type_declaration(&physical, true, &|_| Ok(None)).unwrap(),
            declaration
        );
    }
}
