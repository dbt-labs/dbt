use std::{collections::HashSet, sync::Arc};

use arrow_schema::{ArrowError, DataType, Field, Fields};

pub mod decfloat;

type Result<T> = std::result::Result<T, ArrowError>;

pub use super::snowflake_declaration::type_declaration;

pub const SNOWFLAKE_OBJECT_FIELD_PREFIX: &str = "__sdf_sfobj1_";

/// Physical OBJECT member identity, including only this named member's nullable bit.
pub fn snowflake_object_field_name(field: &Field) -> String {
    let mut name = format!(
        "{SNOWFLAKE_OBJECT_FIELD_PREFIX}{}_",
        u8::from(field.is_nullable())
    );
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in field.name().bytes() {
        name.push(char::from(HEX[usize::from(byte >> 4)]));
        name.push(char::from(HEX[usize::from(byte & 15)]));
    }
    name
}

/// Decode a controlled physical STRUCT. An ordinary STRUCT has no reserved members.
/// Callers rebuilding arrays must validate the recovered NOT NULL fields against data.
pub fn decode_snowflake_object_fields(fields: &Fields) -> Result<Option<Fields>> {
    if !fields
        .iter()
        .any(|field| field.name().starts_with(SNOWFLAKE_OBJECT_FIELD_PREFIX))
    {
        return Ok(None);
    }
    let mut names = HashSet::new();
    let fields = fields
        .iter()
        .map(|field| {
            let Some(token) = field.name().strip_prefix(SNOWFLAKE_OBJECT_FIELD_PREFIX) else {
                return Err(ArrowError::SchemaError(
                    "Mixed controlled Snowflake OBJECT fields".into(),
                ));
            };
            let (nullable, hex) = match token.as_bytes() {
                [b'0', b'_', tail @ ..] => (false, tail),
                [b'1', b'_', tail @ ..] => (true, tail),
                _ => {
                    return Err(ArrowError::SchemaError(
                        "Invalid Snowflake OBJECT field nullability".into(),
                    ));
                }
            };
            if hex.len() % 2 != 0
                || hex
                    .iter()
                    .any(|byte| !matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            {
                return Err(ArrowError::SchemaError(
                    "Invalid Snowflake OBJECT field name encoding".into(),
                ));
            }
            let digit = |byte: u8| {
                if byte <= b'9' {
                    byte - b'0'
                } else {
                    byte - b'a' + 10
                }
            };
            let bytes = hex
                .chunks_exact(2)
                .map(|pair| digit(pair[0]) * 16 + digit(pair[1]))
                .collect();
            let Ok(name) = String::from_utf8(bytes) else {
                return Err(ArrowError::SchemaError(
                    "Invalid UTF-8 in Snowflake OBJECT field name".into(),
                ));
            };
            if !names.insert(name.clone()) {
                return Err(ArrowError::SchemaError(
                    "Duplicate decoded Snowflake OBJECT field name".into(),
                ));
            }
            Ok(Arc::new(
                field
                    .as_ref()
                    .clone()
                    .with_name(name)
                    .with_nullable(nullable),
            ))
        })
        .collect::<Result<Fields>>()?;
    Ok(Some(fields))
}

/// Rename only OBJECT members. LIST/MAP wrapper names and nominal FSL internals stay intact.
pub fn snowflake_structured_physical_type(datatype: &DataType) -> Result<DataType> {
    map_object_type(datatype, true)
}

pub fn snowflake_structured_logical_type(datatype: &DataType) -> Result<DataType> {
    map_object_type(datatype, false)
}

pub fn restore_snowflake_object_sql_type(sql_type: &mut super::SqlType) -> Result<bool> {
    use crate::{ident::Ident, types::SqlType};
    let mut controlled = false;
    match sql_type {
        SqlType::Struct(Some(fields)) => {
            let names = fields
                .iter()
                .map(|field| Field::new(field.name.as_ref(), DataType::Null, field.nullable))
                .collect::<Fields>();
            if let Some(decoded) = decode_snowflake_object_fields(&names)? {
                controlled = true;
                for (field, logical) in fields.iter_mut().zip(decoded.iter()) {
                    field.name = Ident::from_unquoted(
                        logical.name(),
                        dbt_adapter_core::AdapterType::Snowflake,
                    );
                    field.nullable = logical.is_nullable();
                }
            }
            for field in fields {
                controlled |= restore_snowflake_object_sql_type(&mut field.sql_type)?;
            }
        }
        SqlType::Array(Some(element)) => controlled |= restore_snowflake_object_sql_type(element)?,
        SqlType::Map(Some((key, value))) => {
            controlled |= restore_snowflake_object_sql_type(key)?;
            controlled |= restore_snowflake_object_sql_type(value)?;
        }
        _ => {}
    }
    Ok(controlled)
}

/// Rename the existing arrays without copying or interpreting member values.
pub fn snowflake_structured_physical_array(
    array: &arrow_array::ArrayRef,
    logical_type: &DataType,
) -> Result<arrow_array::ArrayRef> {
    fn retag(data: arrow_data::ArrayData, target: DataType) -> Result<arrow_data::ArrayData> {
        let fields = match &target {
            DataType::Struct(fields) => fields.to_vec(),
            DataType::List(field) | DataType::LargeList(field) | DataType::Map(field, _) => {
                vec![Arc::clone(field)]
            }
            _ => return Ok(data),
        };
        if fields.len() != data.child_data().len() {
            return Err(ArrowError::SchemaError(
                "Structured capture changed its member count".into(),
            ));
        }
        let children = data
            .child_data()
            .iter()
            .zip(fields)
            .map(|(child, field)| retag(child.clone(), field.data_type().clone()))
            .collect::<Result<Vec<_>>>()?;
        data.into_builder()
            .data_type(target)
            .child_data(children)
            .build()
    }
    Ok(arrow_array::make_array(retag(
        array.to_data(),
        snowflake_structured_physical_type(logical_type)?,
    )?))
}

fn map_object_type(datatype: &DataType, encode: bool) -> Result<DataType> {
    let child = |field: &Arc<Field>| -> Result<Arc<Field>> {
        Ok(Arc::new(field.as_ref().clone().with_data_type(
            map_object_type(field.data_type(), encode)?,
        )))
    };
    Ok(match datatype {
        DataType::Struct(fields) => {
            let logical = if encode {
                fields.clone()
            } else {
                decode_snowflake_object_fields(fields)?.unwrap_or_else(|| fields.clone())
            };
            let mut names = HashSet::new();
            DataType::Struct(
                logical
                    .iter()
                    .map(|field| {
                        if !names.insert(field.name()) {
                            return Err(ArrowError::SchemaError(
                                "Duplicate logical Snowflake OBJECT field name".into(),
                            ));
                        }
                        let mapped = child(field)?;
                        Ok(if encode {
                            Arc::new(
                                mapped
                                    .as_ref()
                                    .clone()
                                    .with_name(snowflake_object_field_name(field)),
                            )
                        } else {
                            mapped
                        })
                    })
                    .collect::<Result<Fields>>()?,
            )
        }
        DataType::List(field) => DataType::List(child(field)?),
        DataType::LargeList(field) => DataType::LargeList(child(field)?),
        DataType::Map(entries, ordered) => {
            let DataType::Struct(fields) = entries.data_type() else {
                return Err(ArrowError::SchemaError(
                    "Invalid Snowflake MAP entries".into(),
                ));
            };
            let fields = fields.iter().map(child).collect::<Result<Fields>>()?;
            DataType::Map(
                Arc::new(
                    entries
                        .as_ref()
                        .clone()
                        .with_data_type(DataType::Struct(fields)),
                ),
                *ordered,
            )
        }
        _ => datatype.clone(),
    })
}
