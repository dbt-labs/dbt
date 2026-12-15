use std::{collections::HashMap, sync::Arc};

use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, Decimal128Array, FixedSizeListArray, Int16Array,
    StructArray,
};
use arrow_schema::{ArrowError, DataType, Field};

type Result<T> = std::result::Result<T, ArrowError>;
type Components = (Vec<Option<i128>>, Vec<Option<i16>>);

pub const NATIVE_TYPE: &str = "sf_decfloat";
const MAX_COEFFICIENT: i128 = 10_i128.pow(38) - 1;

fn error(message: &str) -> ArrowError {
    ArrowError::SchemaError(message.into())
}

pub fn source_payload_type() -> DataType {
    DataType::Struct(
        vec![
            Field::new("exponent", DataType::Int16, true),
            Field::new("significand", DataType::Binary, true),
        ]
        .into(),
    )
}

pub fn native_payload_type() -> DataType {
    DataType::Struct(
        vec![
            Field::new("coefficient", DataType::Decimal128(38, 0), true),
            Field::new("exponent", DataType::Int16, true),
        ]
        .into(),
    )
}

pub fn logical_type(precision: u8) -> DataType {
    DataType::FixedSizeList(
        Arc::new(
            Field::new("decfloat", source_payload_type(), true)
                .with_metadata(HashMap::from([("precision".into(), precision.to_string())])),
        ),
        1,
    )
}

pub fn precision(datatype: &DataType) -> Option<u8> {
    let DataType::FixedSizeList(field, 1) = datatype else {
        return None;
    };
    if field.name() != "decfloat" {
        return None;
    }
    match field.data_type() {
        DataType::Decimal128(precision, 0) => Some(*precision),
        DataType::Float64 => Some(38),
        datatype if datatype == &source_payload_type() => field
            .metadata()
            .get("precision")?
            .parse::<u8>()
            .ok()
            .filter(|precision| (1..=38).contains(precision)),
        _ => None,
    }
}

// Snowflake's Arrow significand is signed two's-complement, big-endian, at most 16 bytes.
// https://github.com/snowflakedb/gosnowflake/blob/8214f412a3fde7f2d3e196f5bcc00cc54408551a/converter.go#L2490
pub fn coefficient_from_bytes(bytes: &[u8]) -> Result<i128> {
    if bytes.is_empty() || bytes.len() > 16 {
        return Err(error("DECFLOAT significand must contain 1 to 16 bytes"));
    }
    let mut buffer = if bytes[0] & 128 != 0 {
        [255; 16]
    } else {
        [0; 16]
    };
    buffer[16 - bytes.len()..].copy_from_slice(bytes);
    let coefficient = i128::from_be_bytes(buffer);
    if coefficient.unsigned_abs() > MAX_COEFFICIENT as u128 {
        return Err(error("DECFLOAT significand exceeds 38 digits"));
    }
    Ok(coefficient)
}

fn coefficient_bytes(coefficient: i128) -> Vec<u8> {
    let bytes = coefficient.to_be_bytes();
    let mut start = 0;
    while start < 15
        && ((bytes[start] == 0 && bytes[start + 1] & 128 == 0)
            || (bytes[start] == 255 && bytes[start + 1] & 128 != 0))
    {
        start += 1;
    }
    bytes[start..].to_vec()
}

fn parts(
    array: &ArrayRef,
    parent: Option<&dyn Array>,
    reachable: Option<&BooleanArray>,
) -> Result<Components> {
    if reachable.is_some_and(|mask| mask.len() != array.len() || mask.null_count() != 0) {
        return Err(error(
            "DECFLOAT reachability must be non-NULL and match the payload length",
        ));
    }
    let input = array
        .as_any()
        .downcast_ref::<StructArray>()
        .ok_or_else(|| error("DECFLOAT requires an Arrow STRUCT payload"))?;
    let native = input.column_by_name("coefficient").is_some();
    let names = if native {
        ["coefficient", "exponent"]
    } else {
        ["exponent", "significand"]
    };
    if input.num_columns() != 2
        || input
            .fields()
            .iter()
            .map(|field| field.name().as_str())
            .ne(names)
    {
        return Err(error("DECFLOAT payload has incompatible field names"));
    }
    let exponents = input
        .column_by_name("exponent")
        .and_then(|array| array.as_any().downcast_ref::<Int16Array>())
        .ok_or_else(|| error("DECFLOAT exponent must be INT16"))?;
    let numbers = if native {
        if input.column(0).data_type() != &DataType::Decimal128(38, 0) {
            return Err(error("DECFLOAT coefficient must be DECIMAL(38,0)"));
        }
        Some(
            input
                .column(0)
                .as_any()
                .downcast_ref::<Decimal128Array>()
                .ok_or_else(|| error("DECFLOAT coefficient must be DECIMAL(38,0)"))?,
        )
    } else {
        None
    };
    let significands = if native {
        None
    } else {
        Some(
            input
                .column(1)
                .as_any()
                .downcast_ref::<BinaryArray>()
                .ok_or_else(|| error("DECFLOAT significand must be BINARY"))?,
        )
    };
    let mut coefficients = Vec::with_capacity(input.len());
    let mut output_exponents = Vec::with_capacity(input.len());
    for row in 0..input.len() {
        if input.is_null(row) || parent.is_some_and(|parent| parent.is_null(row)) {
            coefficients.push(None);
            output_exponents.push(None);
            continue;
        }
        if reachable.is_some_and(|mask| !mask.value(row)) {
            coefficients.push(Some(0));
            output_exponents.push(Some(0));
            continue;
        }
        if exponents.is_null(row) {
            return Err(error("Non-NULL DECFLOAT has a NULL exponent"));
        }
        if !(-16383..=16384).contains(&exponents.value(row)) {
            return Err(error("DECFLOAT stored exponent is out of range"));
        }
        let coefficient = if let Some(values) = numbers {
            if values.is_null(row) {
                return Err(error("Non-NULL DECFLOAT has a NULL coefficient"));
            }
            values.value(row)
        } else {
            let values = significands.expect("source significand type checked");
            if values.is_null(row) {
                return Err(error("Non-NULL DECFLOAT has a NULL significand"));
            }
            coefficient_from_bytes(values.value(row))?
        };
        if coefficient.unsigned_abs() > MAX_COEFFICIENT as u128 {
            return Err(error("DECFLOAT significand exceeds 38 digits"));
        }
        coefficients.push(Some(coefficient));
        output_exponents.push(Some(exponents.value(row)));
    }
    Ok((coefficients, output_exponents))
}

pub fn restore(array: &ArrayRef, datatype: &DataType) -> Result<ArrayRef> {
    restore_reachable(array, datatype, None)
}

/// Unreachable valid rows use a canonical zero without changing SQL NULL validity.
pub fn restore_reachable(
    array: &ArrayRef,
    datatype: &DataType,
    reachable: Option<&BooleanArray>,
) -> Result<ArrayRef> {
    if precision(datatype) != Some(38)
        || !matches!(datatype, DataType::FixedSizeList(field, 1)
            if field.data_type() == &source_payload_type())
    {
        return Err(error("Local DECFLOAT conversion requires precision 38"));
    }
    let nominal = if array.data_type() == datatype {
        Some(
            array
                .as_any()
                .downcast_ref::<FixedSizeListArray>()
                .ok_or_else(|| error("DECFLOAT requires its nominal array"))?,
        )
    } else {
        None
    };
    let input = nominal.map_or_else(|| Arc::clone(array), |value| Arc::clone(value.values()));
    let (coefficients, exponents) =
        parts(&input, nominal.map(|value| value as &dyn Array), reachable)?;
    let all_reachable = reachable.is_none_or(|mask| mask.values().count_set_bits() == mask.len());
    if nominal.is_some() && all_reachable {
        return Ok(Arc::clone(array));
    }
    let DataType::Struct(fields) = source_payload_type() else {
        unreachable!()
    };
    let columns: Vec<ArrayRef> = if all_reachable
        && input
            .as_any()
            .downcast_ref::<StructArray>()
            .is_some_and(|input| input.column_by_name("significand").is_some())
    {
        input
            .as_any()
            .downcast_ref::<StructArray>()
            .expect("STRUCT checked")
            .columns()
            .to_vec()
    } else {
        let significands = coefficients
            .iter()
            .map(|value| value.map(coefficient_bytes))
            .collect::<Vec<_>>();
        vec![
            Arc::new(Int16Array::from(exponents)),
            Arc::new(BinaryArray::from_iter(
                significands.iter().map(|v| v.as_deref()),
            )),
        ]
    };
    let payload = Arc::new(StructArray::try_new(
        fields,
        columns,
        input.logical_nulls(),
    )?) as ArrayRef;
    let DataType::FixedSizeList(field, 1) = datatype else {
        unreachable!()
    };
    Ok(Arc::new(FixedSizeListArray::try_new(
        Arc::clone(field),
        1,
        payload,
        array.logical_nulls(),
    )?))
}

pub fn for_native_storage(array: &ArrayRef) -> Result<ArrayRef> {
    let (coefficients, exponents) = parts(array, None, None)?;
    let DataType::Struct(fields) = native_payload_type() else {
        unreachable!()
    };
    Ok(Arc::new(StructArray::try_new(
        fields,
        vec![
            Arc::new(Decimal128Array::from(coefficients).with_precision_and_scale(38, 0)?),
            Arc::new(Int16Array::from(exponents)),
        ],
        array.logical_nulls(),
    )?))
}

pub fn scientific_text(array: &ArrayRef, row: usize) -> Result<Option<String>> {
    if precision(array.data_type()) != Some(38) {
        return Err(error("DECFLOAT display requires its nominal type"));
    }
    let input = array
        .as_any()
        .downcast_ref::<FixedSizeListArray>()
        .ok_or_else(|| error("DECFLOAT display requires its nominal type"))?;
    if input.is_null(row) {
        return Ok(None);
    }
    let payload = input.value(row);
    let (coefficients, exponents) = parts(&payload, None, None)?;
    let coefficient =
        coefficients[0].ok_or_else(|| error("DECFLOAT display has a NULL significand"))?;
    if coefficient == 0 {
        return Ok(Some("0".into()));
    }
    let mut digits = coefficient.unsigned_abs().to_string();
    let exponent = i32::from(exponents[0].unwrap()) + digits.len() as i32 - 1;
    if digits.len() > 1 {
        digits.insert(1, '.');
    }
    Ok(Some(format!(
        "{}{digits}{}",
        if coefficient < 0 { "-" } else { "" },
        if exponent == 0 {
            String::new()
        } else {
            format!("e{exponent}")
        }
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn native(
        coefficients: Vec<Option<i128>>,
        exponents: Vec<Option<i16>>,
        validity: Option<Vec<bool>>,
    ) -> ArrayRef {
        let DataType::Struct(fields) = native_payload_type() else {
            unreachable!()
        };
        Arc::new(
            StructArray::try_new(
                fields,
                vec![
                    Arc::new(
                        Decimal128Array::from(coefficients)
                            .with_precision_and_scale(38, 0)
                            .unwrap(),
                    ),
                    Arc::new(Int16Array::from(exponents)),
                ],
                validity.map(Into::into),
            )
            .unwrap(),
        )
    }

    #[test]
    fn decfloat_significands_keep_sign_and_decimal_precision() {
        for value in [
            0,
            1,
            -1,
            127,
            128,
            -128,
            -129,
            MAX_COEFFICIENT,
            -MAX_COEFFICIENT,
        ] {
            let bytes = coefficient_bytes(value);
            assert_eq!(coefficient_from_bytes(&bytes).unwrap(), value);
            assert!((1..=16).contains(&bytes.len()));
        }
        assert_eq!(coefficient_bytes(128), [0, 128]);
        assert_eq!(coefficient_bytes(-129), [255, 127]);
        for bytes in [
            vec![],
            vec![0; 17],
            i128::MAX.to_be_bytes().to_vec(),
            i128::MIN.to_be_bytes().to_vec(),
        ] {
            assert!(coefficient_from_bytes(&bytes).is_err());
        }
    }

    #[test]
    fn decfloat_restores_sliced_native_values_and_stored_components() {
        let coefficient = 12345678901234567890123456789012345678_i128;
        let input = native(
            vec![Some(99), Some(coefficient), Some(1), Some(-1), None],
            vec![Some(0), Some(-37), Some(7002), Some(-7002), None],
            Some(vec![true, true, true, true, false]),
        )
        .slice(1, 4);
        let restored = restore(&input, &logical_type(38)).unwrap();
        assert_eq!(restored.len(), 4);
        assert_eq!(
            scientific_text(&restored, 0).unwrap().as_deref(),
            Some("1.2345678901234567890123456789012345678")
        );
        assert_eq!(
            scientific_text(&restored, 1).unwrap().as_deref(),
            Some("1e7002")
        );
        assert_eq!(
            scientific_text(&restored, 2).unwrap().as_deref(),
            Some("-1e-7002")
        );
        assert_eq!(scientific_text(&restored, 3).unwrap(), None);
        let restored = restored
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .unwrap();
        let stored = for_native_storage(restored.values()).unwrap();
        assert_eq!(stored.to_data(), input.to_data());
    }

    #[test]
    fn decfloat_source_bytes_are_retained_and_null_parents_hide_payloads() {
        let DataType::Struct(fields) = source_payload_type() else {
            unreachable!()
        };
        let bytes: ArrayRef = Arc::new(BinaryArray::from_iter([
            Some(&[0, 1][..]),
            Some(&[0; 17][..]),
        ]));
        let source: ArrayRef = Arc::new(
            StructArray::try_new(
                fields.clone(),
                vec![
                    Arc::new(Int16Array::from(vec![0, i16::MAX])),
                    Arc::clone(&bytes),
                ],
                Some(vec![true, false].into()),
            )
            .unwrap(),
        );
        let restored = restore(&source, &logical_type(38)).unwrap();
        let nominal = restored
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .unwrap();
        let payload = nominal
            .values()
            .as_any()
            .downcast_ref::<StructArray>()
            .unwrap();
        assert!(Arc::ptr_eq(payload.column(1), &bytes));
        assert_eq!(scientific_text(&restored, 0).unwrap().as_deref(), Some("1"));
        assert_eq!(scientific_text(&restored, 1).unwrap(), None);

        let raw: ArrayRef = Arc::new(
            StructArray::try_new(
                fields,
                source
                    .as_any()
                    .downcast_ref::<StructArray>()
                    .unwrap()
                    .columns()
                    .to_vec(),
                None,
            )
            .unwrap(),
        );
        let DataType::FixedSizeList(field, 1) = logical_type(38) else {
            unreachable!()
        };
        let nominal: ArrayRef = Arc::new(
            FixedSizeListArray::try_new(field, 1, raw, Some(vec![true, false].into())).unwrap(),
        );
        assert!(Arc::ptr_eq(
            &nominal,
            &restore(&nominal, nominal.data_type()).unwrap()
        ));
    }

    #[test]
    fn decfloat_rejects_malformed_components_and_legacy_payloads() {
        let expected = logical_type(38);
        for input in [
            native(vec![None], vec![Some(0)], None),
            native(vec![Some(1)], vec![None], None),
            native(vec![Some(1)], vec![Some(i16::MAX)], None),
        ] {
            assert!(restore(&input, &expected).is_err());
        }
        let input = native(vec![Some(1)], vec![Some(0)], None);
        assert!(restore(&input, &logical_type(10)).is_err());
        assert!(restore(&input, input.data_type()).is_err());
        let legacy = DataType::FixedSizeList(
            Arc::new(Field::new("decfloat", DataType::Decimal128(38, 0), true)),
            1,
        );
        assert!(restore(&input, &legacy).is_err());
        assert_eq!(precision(&legacy), Some(38));
    }

    #[test]
    fn decfloat_reachability_preserves_nulls_and_replaces_only_hidden_valid_rows() {
        let input = native(
            vec![None, Some(1), None],
            vec![Some(i16::MAX), Some(0), None],
            Some(vec![true, true, false]),
        );
        let visible = BooleanArray::from(vec![false, true, true]);
        assert!(restore(&input, &logical_type(38)).is_err());
        let output = restore_reachable(&input, &logical_type(38), Some(&visible)).unwrap();
        assert_eq!(scientific_text(&output, 0).unwrap().as_deref(), Some("0"));
        assert_eq!(scientific_text(&output, 1).unwrap().as_deref(), Some("1"));
        assert!(output.is_null(2));
        assert!(
            restore_reachable(
                &input,
                &logical_type(38),
                Some(&BooleanArray::from(vec![true]))
            )
            .is_err()
        );
        let invalid_mask = BooleanArray::from(vec![Some(false), None, Some(true)]);
        assert!(restore_reachable(&input, &logical_type(38), Some(&invalid_mask)).is_err());
        let all_visible = BooleanArray::from(vec![true; output.len()]);
        assert!(Arc::ptr_eq(
            &output,
            &restore_reachable(&output, &logical_type(38), Some(&all_visible)).unwrap()
        ));
    }
}
