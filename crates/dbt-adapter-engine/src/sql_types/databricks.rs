use arrow_schema::DataType;

/// ARRAY, STRUCT and MAP. Excludes the `FixedSizeList(_, 1)` encoding of logical
/// types such as TIMESTAMP_NTZ.
pub fn is_complex_type(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::List(_) | DataType::Struct(_) | DataType::Map(_, _)
    )
}
