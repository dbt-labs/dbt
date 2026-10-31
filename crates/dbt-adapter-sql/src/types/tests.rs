use crate::ident::*;
use crate::types::*;

use dbt_adapter_core::AdapterType;

use AdapterType::*;
use DateTimeField::*;
use SqlType::*;

fn assert_parses_to(line: u32, input: &str, expected: &SqlType, backend: AdapterType) {
    let (parsed, _nullable) = SqlType::parse(backend, input).unwrap();
    let rendered = parsed.to_string(backend);
    let expected_rendered = expected.to_string(backend);
    assert_eq!(
        rendered,
        expected_rendered,
        "input: {input}, expected: {expected:?} ({backend}) from {}:{line}",
        file!()
    );
}

#[test]
fn test_normalize_for_cast() {
    for (backend, input, expected) in [
        (Bigquery, "NUMERIC(10, 2)", "NUMERIC"),
        (Bigquery, "BIGNUMERIC(30, 20)", "BIGNUMERIC"),
        (Bigquery, "ARRAY<NUMERIC(10, 2)>", "ARRAY<NUMERIC>"),
        (Bigquery, "ARRAY<STRING(10)>", "ARRAY<STRING>"),
        (Bigquery, "ARRAY<RANGE<DATETIME>>", "ARRAY<RANGE<DATETIME>>"),
        (
            Bigquery,
            "STRUCT<period RANGE<DATE>, labels ARRAY<STRING(10)>, amount BIGNUMERIC(10, 2)>",
            "STRUCT<period RANGE<DATE>, labels ARRAY<STRING>, amount BIGNUMERIC>",
        ),
        (
            Bigquery,
            "STRUCT<`odd name` BIGNUMERIC(30, 20), items ARRAY<STRUCT<n NUMERIC(10, 2), ts TIMESTAMP>>>",
            "STRUCT<`odd name` BIGNUMERIC, items ARRAY<STRUCT<n NUMERIC, ts TIMESTAMP>>>",
        ),
        (Snowflake, "NUMBER(10, 2)", "NUMBER(10, 2)"),
    ] {
        let (mut sql_type, _) = SqlType::parse(backend, input).unwrap();
        sql_type.normalize_for_cast(backend);
        assert_eq!(sql_type.to_string(backend), expected, "{input}");
    }
}

#[test]
fn duckdb_postfix_arrays_preserve_nested_container_types() {
    for backend in [DuckDB, MotherDuck] {
        for input in [
            "INT[][]",
            "STRUCT(a INT, b VARCHAR)[]",
            "STRUCT(a INT[], b STRUCT(c VARCHAR)[][])",
            "MAP(VARCHAR, STRUCT(a INT[])[])[]",
        ] {
            let (datatype, nullable) = SqlType::parse(backend, input).unwrap();
            assert!(nullable);
            assert!(datatype.is_complete(), "{input}");
            assert_eq!(datatype.to_string(backend), input);
        }
        let (datatype, nullable) = SqlType::parse(backend, "INTEGER[] NOT NULL").unwrap();
        assert!(!nullable);
        assert!(matches!(datatype, Array(Some(element)) if matches!(element.as_ref(), Integer)));
        assert!(SqlType::parse(backend, "STRUCT(a INTEGER[)").is_err());
    }
    for backend in [Postgres, Redshift] {
        let (datatype, nullable) = SqlType::parse(backend, "INTEGER[][] NOT NULL").unwrap();
        assert!(!nullable);
        assert!(matches!(datatype, Array(Some(outer))
            if matches!(outer.as_ref(), Array(Some(inner)) if matches!(inner.as_ref(), Integer))));
    }
}

#[test]
fn container_parser_retains_legacy_angle_delimiters() {
    for backend in [DuckDB, MotherDuck] {
        for (input, expected) in [
            ("STRUCT<a INT[]>", "STRUCT(a INT[])"),
            (
                "MAP<VARCHAR, STRUCT<a INT>[]>",
                "MAP(VARCHAR, STRUCT(a INT)[])",
            ),
        ] {
            let (datatype, _) = SqlType::parse(backend, input).unwrap();
            assert!(datatype.is_complete());
            assert_eq!(datatype.to_string(backend), expected);
        }
    }
    let (datatype, _) = SqlType::parse(Snowflake, "MAP<VARCHAR, INT>").unwrap();
    assert_eq!(datatype.to_string(Snowflake), "MAP(VARCHAR, INT)");
}

#[test]
fn test_bigquery_range_arrow_roundtrip() {
    for input in ["RANGE<DATE>", "RANGE<DATETIME>", "RANGE<TIMESTAMP>"] {
        let (sql_type, _) = SqlType::parse(Bigquery, input).unwrap();
        assert!(matches!(sql_type, Range(_)));
        let arrow_type = sql_type.pick_best_arrow_type(Bigquery);
        assert!(
            matches!(&arrow_type, DataType::FixedSizeList(field, 1) if field.name() == "range")
        );
        assert_eq!(
            SqlType::from_arrow_type(Bigquery, &arrow_type).to_string(Bigquery),
            input
        );
    }
}

#[test]
fn test_range_type_is_bigquery_only() {
    for backend in [Bigquery, Snowflake, DuckDB, Postgres] {
        let (sql_type, nullable) = SqlType::parse(backend, "RANGE<DATE> NOT NULL").unwrap();
        assert!(!nullable);
        assert_eq!(matches!(sql_type, Range(_)), backend == Bigquery);
        if backend != Bigquery {
            assert_eq!(sql_type.to_string(backend), "RANGE < DATE >");
        }
    }
}

#[test]
fn test_sql_type_completeness() {
    for (input, complete) in [
        ("RANGE", false),
        ("ARRAY", false),
        ("RECORD", false),
        ("STRUCT<x SOME_OPAQUE_TYPE>", false),
        ("ARRAY<RANGE<DATE>>", true),
        ("STRUCT<period RANGE<DATE>, amount BIGNUMERIC(10, 2)>", true),
    ] {
        // The opaque-type fallback may consume nested delimiters.
        let complete_type = SqlType::parse(Bigquery, input)
            .ok()
            .is_some_and(|(ty, _)| ty.is_complete());
        assert_eq!(complete_type, complete, "{input}");
    }
}

/// Test that parsing leads to the expected SqlType on every backend.
///
/// Uses [assert_parses_to] for every pair.
#[test]
fn test_parser() {
    let data_for_backend = |backend: AdapterType| {
        vec![
            (line!(), "   boOL ", Boolean),
            (line!(), "boOLEan ", Boolean),
            (line!(), " tinyint", TinyInt),
            (line!(), "smallint", SmallInt),
            (line!(), "int2    ", SmallInt),
            (line!(), "smallserial", SmallInt),
            (line!(), "serial2 ", SmallInt),
            (line!(), "iNTEger ", Integer),
            (line!(), " iNT    ", Integer),
            (line!(), " Int4   ", Integer),
            (line!(), "serial  ", Integer),
            (line!(), " Serial4", Integer),
            (line!(), " bigint ", BigInt),
            (line!(), "bigserial", BigInt),
            (line!(), "serial8 ", BigInt),
            (line!(), " int8   ", BigInt),
            // (line!(), "  real  ", Float(None)), // Real/Float/Double depending on backend
            // (line!(), " float4 ", Double), // Float/Double depending on backend
            (line!(), " float8 ", Double),
            (line!(), "Float64 ", Double),
            (line!(), "  douBLE", Double),
            (line!(), "double PRECIsion", Double),
            (line!(), "DECimal         ", Numeric(None)),
            (line!(), "decimal(20)     ", Numeric(Some((20, None)))),
            (line!(), "deCImal( 60,  2)", Numeric(Some((60, Some(2))))),
            (line!(), "NUMeric         ", Numeric(None)),
            (line!(), "numeric(20)     ", Numeric(Some((20, None)))),
            (line!(), "nuMERic( 60,  2)", Numeric(Some((60, Some(2))))),
            (line!(), "bigDECimal      ", BigNumeric(None)),
            (line!(), "bignumeric(20)  ", BigNumeric(Some((20, None)))),
            (line!(), "bigdeCIMal(60,2)", BigNumeric(Some((60, Some(2))))),
            (line!(), "bigNUMeric      ", BigNumeric(None)),
            (line!(), "bignumeric(20)  ", BigNumeric(Some((20, None)))),
            (line!(), "bignuMERic(60,2)", BigNumeric(Some((60, Some(2))))),
            (line!(), "CHar         ", Char(None)),
            (line!(), "CHar(20)     ", Char(Some(20))),
            (line!(), "chARACter    ", Char(None)),
            (line!(), "chARACter(20)", Char(Some(20))),
            (
                line!(),
                "charaCTER VARying      ",
                Varchar(None, Default::default()),
            ),
            (
                line!(),
                "charaCTER VARying (20 )",
                Varchar(Some(20), Default::default()),
            ),
            (line!(), "natioNAL CHar          ", Char(None)),
            (
                line!(),
                "natioNAL CHar vaRying  ",
                Varchar(None, Default::default()),
            ),
            (
                line!(),
                "VARCHAR COLLATE 'utf8'",
                Varchar(
                    None,
                    StringAttrs {
                        collate_spec: Some("'utf8'".to_string()),
                    },
                ),
            ),
            (
                line!(),
                "STRING COLLATE UNICODE_CI",
                Varchar(
                    None,
                    StringAttrs {
                        collate_spec: Some("UNICODE_CI".to_string()),
                    },
                ),
            ),
            (line!(), "charactER LARge  object", Clob),
            (line!(), "  binaRY   LARge object", Blob),
            (line!(), "binary     ", Binary(None)),
            (line!(), "binary(16) ", Binary(Some(16))),
            (line!(), "binary(255)", Binary(Some(255))),
            (line!(), "varbinary  ", Binary(None)),
            (line!(), "varbinary(32)", Binary(Some(32))),
            (line!(), "bytea      ", Binary(None)),
            (line!(), "bytea(64)  ", Binary(Some(64))),
            (line!(), "date       ", Date(None)),
            (
                line!(),
                "tiME ( 0)  ",
                Time {
                    precision: Some(0),
                    time_zone_spec: TimeZoneSpec::Without,
                },
            ),
            (
                line!(),
                "TIMe(   5) ",
                Time {
                    precision: Some(5),
                    time_zone_spec: TimeZoneSpec::Without,
                },
            ),
            (
                line!(),
                "TIMe(5) without time ZONE",
                Time {
                    precision: Some(5),
                    time_zone_spec: TimeZoneSpec::Without,
                },
            ),
            (
                line!(),
                "TIME(5)   WITH   TIME ZONE",
                Time {
                    precision: Some(5),
                    time_zone_spec: TimeZoneSpec::With,
                },
            ),
            (
                line!(),
                "timESTamp ( 0) ",
                Timestamp {
                    precision: Some(0),
                    time_zone_spec: TimeZoneSpec::Unspecified,
                },
            ),
            (
                line!(),
                "TIMestamp(   5)",
                Timestamp {
                    precision: Some(5),
                    time_zone_spec: TimeZoneSpec::Unspecified,
                },
            ),
            (
                line!(),
                "TIMestamp(9) without TIME ZONE",
                Timestamp {
                    precision: Some(9),
                    time_zone_spec: TimeZoneSpec::Without,
                },
            ),
            (
                line!(),
                "TIMestamp(9) with TIME ZONE",
                Timestamp {
                    precision: Some(9),
                    time_zone_spec: TimeZoneSpec::With,
                },
            ),
            (line!(), "INTERVal", Interval(None)),
            (line!(), "interval (0 )", Interval(Some((Second, None)))),
            (
                line!(),
                "interval ( 3)",
                Interval(Some((Millisecond, None))),
            ),
            (
                line!(),
                "interval second(3)",
                Interval(Some((Millisecond, None))),
            ),
            (
                line!(),
                "interval year to second(6)",
                Interval(Some((Year, Some(Microsecond)))),
            ),
            (
                line!(),
                "interval year to microsecond",
                Interval(Some((Year, Some(Microsecond)))),
            ),
            (line!(), "interval minute", Interval(Some((Minute, None)))),
            (line!(), "jSON", Json),
            (line!(), "jSONb", Jsonb),
            (line!(), "geoMETRY", Geometry(None)),
            (line!(), "geoGRAPHy", Geography(None)),
            (line!(), "geoMETRY(ANy)", Geometry(Some("ANY".to_string()))),
            (
                line!(),
                "geoGRAPHy(ANy)",
                Geography(Some("ANY".to_string())),
            ),
            (line!(), "geoMETRY(123)", Geometry(Some("123".to_string()))),
            (
                line!(),
                "geoGRAPHy(123)",
                Geography(Some("123".to_string())),
            ),
            (line!(), "arrAY", Array(None)),
            (
                line!(),
                if backend == Snowflake {
                    "arrAY(INTeger)"
                } else {
                    "arrAY<INTeger>"
                },
                Array(Some(Box::new(Integer))),
            ),
            (
                line!(),
                if backend == Snowflake {
                    "arrAY(Array(CHARACTER VARYING))"
                } else {
                    "arrAY<Array<CHARACTER VARYING>>"
                },
                Array(Some(Box::new(Array(Some(Box::new(SqlType::varchar(
                    None,
                ))))))),
            ),
            (line!(), "struct", Struct(None)),
            (
                line!(),
                if backend == Snowflake {
                    "object()"
                } else {
                    "struct<>"
                },
                Struct(Some(vec![])),
            ),
            (
                line!(),
                if backend == Snowflake {
                    "OBJECT(name varchar, age int NOT NULL)"
                } else {
                    "STRUCT<name VARchar, age int NOT NULL>"
                },
                Struct(Some(vec![
                    StructField::new(Ident::new("name", backend), SqlType::varchar(None), true),
                    StructField::new(Ident::new("age", backend), Integer, false),
                ])),
            ),
            (
                line!(),
                if backend == Snowflake {
                    r#"objECT(name VARchar, age int NULLABLE)"#
                } else {
                    r#"strUCT<name VARchar, age int NULLABLE>"#
                },
                Struct(Some(vec![
                    StructField::new(Ident::new("name", backend), SqlType::varchar(None), true),
                    StructField::new(Ident::new("age", backend), Integer, true),
                ])),
            ),
            (
                line!(),
                if backend == Snowflake {
                    r#"OBJECT(name VARCHAR COLLATE UNICODE_CI NOT NULL COMMENT 'the comment', age int)"#
                } else {
                    "STRUCT<name STRING COLLATE UNICODE_CI NOT NULL COMMENT 'the comment', age int>"
                },
                Struct(Some(vec![
                    StructField::new(
                        Ident::new("name", backend),
                        Varchar(
                            None,
                            StringAttrs {
                                collate_spec: Some("UNICODE_CI".to_string()),
                            },
                        ),
                        false,
                    )
                    .with_comment("'the comment'".to_string()),
                    StructField::new(Ident::new("age", backend), Integer, true),
                ])),
            ),
            (
                line!(),
                if backend == Snowflake {
                    "object(name varchar, info object(id int, value varchar))"
                } else {
                    "struct<name varchar, info struct<id int, value varchar>>"
                },
                Struct(Some(vec![
                    StructField::new(Ident::new("name", backend), SqlType::varchar(None), true),
                    StructField::new(
                        Ident::new("info", backend),
                        Struct(Some(vec![
                            StructField::new(Ident::new("id", backend), Integer, true),
                            StructField::new(
                                Ident::new("value", backend),
                                SqlType::varchar(None),
                                true,
                            ),
                        ])),
                        true,
                    ),
                ])),
            ),
            (
                line!(),
                "MAP<VARchar, int>",
                Map(Some((Box::new(SqlType::varchar(None)), Box::new(Integer)))),
            ),
            (line!(), "Variant", Variant),
            (line!(), "SUPER", Variant),
            (line!(), " void  ", Void),
            (line!(), "other", Other("other".to_string())),
            (
                line!(),
                "another type that is \"not\" known NOT NULL",
                Other("another type that is \"not\" known".to_string()),
            ),
        ]
    };
    for backend in backends() {
        // Skip ClickHouse since it has different type name semantics
        // (e.g., Int8 is 8-bit, not 64-bit) and has its own dedicated test
        if backend == ClickHouse {
            continue;
        }
        let data = data_for_backend(backend);
        for (line, input, expected) in data.iter() {
            assert_parses_to(*line, input, expected, backend);
        }
    }
}

/// Test parsing of strings that might only be recognized by Bigquery.
#[test]
fn test_bigquery_types() {
    let table = vec![
        (line!(), "BOOL", Boolean),
        (line!(), "BYTES", Binary(None)),
        (line!(), "INT64", BigInt),
        (line!(), "FLOAT64", Double),
        (line!(), "DATETIME", DateTime),
        (line!(), "ARRAY<INT64>", Array(Some(Box::new(BigInt)))),
        (
            line!(),
            "ARRAY<BIGNUMERIC>",
            Array(Some(Box::new(BigNumeric(None)))),
        ),
        (
            line!(),
            "ARRAY<FLOAT64>",
            Array(Some(Box::new(Float(None)))),
        ),
    ];
    for (line, input, expected) in table {
        assert_parses_to(line, input, &expected, Bigquery);
    }
}

#[test]
fn test_clickhouse_types() {
    let table = vec![
        // Boolean
        (line!(), "Boolean", Boolean),
        // Signed integers
        (line!(), "Int8", TinyInt),
        (line!(), "Int16", SmallInt),
        (line!(), "Int32", Integer),
        (line!(), "Int64", BigInt),
        (line!(), "Int128", HugeInt),
        (line!(), "Int256", Int256),
        // Unsigned integers
        (line!(), "UInt8", UTinyInt),
        (line!(), "UInt16", USmallInt),
        (line!(), "UInt32", UInteger),
        (line!(), "UInt64", UBigInt),
        (line!(), "UInt128", UHugeInt),
        (line!(), "UInt256", UInt256),
        // Floating-point
        (line!(), "BFloat16", HalfFloat),
        (line!(), "Float32", Real),
        (line!(), "Float64", Double),
        // Decimal
        (line!(), "Decimal", Numeric(None)),
        (line!(), "Decimal(20)", Numeric(Some((20, None)))),
        (line!(), "Decimal(38, 9)", Numeric(Some((38, Some(9))))),
        // String types
        (line!(), "String", Varchar(None, Default::default())),
        (line!(), "FixedString(100)", Char(Some(100))),
        // Date and time
        (line!(), "Date", Date(None)),
        (line!(), "Date32", Other("Date32".to_string())),
        (
            line!(),
            "DateTime",
            Timestamp {
                precision: None,
                time_zone_spec: TimeZoneSpec::Without,
            },
        ),
        (
            line!(),
            "DateTime('Europe/Berlin')",
            Timestamp {
                precision: None,
                time_zone_spec: TimeZoneSpec::Fixed(TimeZone::Named("Europe/Berlin".to_string())),
            },
        ),
        (
            line!(),
            "DateTime64(3)",
            Timestamp {
                precision: Some(3),
                time_zone_spec: TimeZoneSpec::Without,
            },
        ),
        (
            line!(),
            "DateTime64(6, 'UTC')",
            Timestamp {
                precision: Some(6),
                time_zone_spec: TimeZoneSpec::Fixed(TimeZone::Named("UTC".to_string())),
            },
        ),
        (
            line!(),
            "Time64(9)",
            Time {
                precision: Some(9),
                time_zone_spec: TimeZoneSpec::Without,
            },
        ),
        // Compound types
        (line!(), "Array(Int32)", Array(Some(Box::new(Integer)))),
        (
            line!(),
            "Map(String, Int64)",
            Map(Some((
                Box::new(Varchar(None, Default::default())),
                Box::new(BigInt),
            ))),
        ),
        // Wrappers (unwrapped to the inner type)
        (
            line!(),
            "Nullable(String)",
            Varchar(None, Default::default()),
        ),
        (line!(), "Nullable(Int32)", Integer),
        (
            line!(),
            "LowCardinality(String)",
            Varchar(None, Default::default()),
        ),
        (line!(), "LowCardinality(Int32)", Integer),
        // Enum types
        (
            line!(),
            "Enum8('a' = 1, 'b' = 2)",
            Enum(
                Some(vec![
                    EnumEntry(Ident::plain("'a'"), Some(1)),
                    EnumEntry(Ident::plain("'b'"), Some(2)),
                ]),
                EnumAttrs { bit_width: Some(8) },
            ),
        ),
        (
            line!(),
            "Enum16('x' = 1000, 'y' = 2000)",
            Enum(
                Some(vec![
                    EnumEntry(Ident::plain("'x'"), Some(1000)),
                    EnumEntry(Ident::plain("'y'"), Some(2000)),
                ]),
                EnumAttrs {
                    bit_width: Some(16),
                },
            ),
        ),
        // Other types
        (line!(), "UUID", Uuid),
        (line!(), "JSON", Json),
        (line!(), "Dynamic", Variant),
        (line!(), "IPv4", IPv4),
        (line!(), "IPv6", IPv6),
    ];
    for (line, input, expected) in table {
        assert_parses_to(line, input, &expected, ClickHouse);
    }
}

fn backends() -> Vec<AdapterType> {
    vec![
        Postgres, Snowflake, Bigquery, Databricks, Redshift, Athena, ClickHouse,
    ]
}

/// Assert that `ty` renders to `s` on the given backend, and that parsing `s` back
/// to a [SqlType] results in the same type.
fn assert_roundtrip(line: u32, ty: &SqlType, s: &str, backend: AdapterType) {
    let rendered = format!("{} ({backend})", ty.to_string(backend));
    let expected = format!("{s} ({backend})");
    assert_eq!(
        rendered,
        expected,
        "rendered != expected while rendering: {ty:?} ({backend:?}) from {}:{line}",
        file!()
    );

    let (parsed, _nullable) = SqlType::parse(backend, s).unwrap();
    let rendered = format!("{} ({backend})", parsed.to_string(backend));
    assert_eq!(rendered, expected, "parsing: {parsed:?}, expected: {ty:?}");
}

/// Returns a vector of triplets with a line number, SQL type, and its rendering for a given backend.
fn expected_type_rendering_for(backend: AdapterType) -> Vec<(u32, SqlType, &'static str)> {
    // | # | SQLType | - | Bigquery | Snowflake | Postgres | Redshift | Databricks | ClickHouse | generic |
    let sqltype_bg_generic_snow_table = vec![
        (
            line!(),
            Boolean,
            "BOOL",
            "BOOLEAN",
            "BOOLEAN",
            "BOOLEAN",
            "BOOLEAN",
            "Boolean",
            "BOOLEAN",
        ),
        (
            line!(),
            TinyInt,
            "INT64",
            "TINYINT",
            "SMALLINT",
            "SMALLINT",
            "TINYINT",
            "Int8",
            "TINYINT",
        ),
        (
            line!(),
            SmallInt,
            "INT64",
            "SMALLINT",
            "SMALLINT",
            "SMALLINT",
            "SMALLINT",
            "Int16",
            "SMALLINT",
        ),
        (
            line!(),
            Integer,
            "INT64",
            "INT",
            "INT",
            "INT",
            "INT",
            "Int32",
            "INT",
        ),
        (
            line!(),
            BigInt,
            "INT64",
            "BIGINT",
            "BIGINT",
            "BIGINT",
            "BIGINT",
            "Int64",
            "BIGINT",
        ),
        (
            line!(),
            Real,
            "FLOAT64",
            "REAL",
            "REAL",
            "REAL",
            "FLOAT",
            "Float32",
            "REAL",
        ),
        (
            line!(),
            Float(None),
            "FLOAT64",
            "FLOAT",
            "REAL",
            "REAL",
            "FLOAT",
            "Float32",
            "FLOAT",
        ),
        (
            line!(),
            Float(Some(3)),
            "FLOAT64",
            "FLOAT",
            "REAL",
            "REAL",
            "FLOAT",
            "Float32",
            "FLOAT(3)",
        ),
        (
            line!(),
            Double,
            "FLOAT64",
            "DOUBLE PRECISION",
            "DOUBLE PRECISION",
            "DOUBLE PRECISION",
            "DOUBLE",
            "Float64",
            "DOUBLE PRECISION",
        ),
        (
            line!(),
            Numeric(None),
            "NUMERIC",
            "NUMBER",
            "NUMERIC",
            "NUMERIC",
            "DECIMAL",
            "Decimal",
            "NUMERIC",
        ),
        (
            line!(),
            Numeric(Some((20, None))),
            "NUMERIC(20)",
            "NUMBER(20)",
            "NUMERIC(20)",
            "NUMERIC(20)",
            "DECIMAL(20)",
            "Decimal(20)",
            "NUMERIC(20)",
        ),
        (
            line!(),
            Numeric(Some((60, Some(2)))),
            "NUMERIC(60, 2)",
            "NUMBER(60, 2)",
            "NUMERIC(60, 2)",
            "NUMERIC(60, 2)",
            "DECIMAL(60, 2)",
            "Decimal(60, 2)",
            "NUMERIC(60, 2)",
        ),
        (
            line!(),
            SqlType::varchar(None),
            "STRING",
            "VARCHAR",
            "VARCHAR",
            "VARCHAR",
            "STRING",
            "String",
            "VARCHAR",
        ),
        (
            line!(),
            SqlType::varchar(Some(255)),
            "STRING",
            "VARCHAR(255)",
            "VARCHAR(255)",
            "VARCHAR(255)",
            "STRING",
            "String",
            "VARCHAR(255)",
        ),
        (
            line!(),
            Text,
            "STRING",
            "TEXT",
            "TEXT",
            "TEXT",
            "STRING",
            "String",
            "TEXT",
        ),
        (
            line!(),
            Clob,
            "STRING",
            "TEXT",
            "TEXT",
            "TEXT",
            "STRING",
            "String",
            "CLOB",
        ),
        (
            line!(),
            Blob,
            "BYTES",
            "BINARY",
            "BYTEA",
            "BYTEA",
            "BINARY",
            "String",
            "BLOB",
        ),
        (
            line!(),
            Binary(None),
            "BYTES",
            "BINARY",
            "BYTEA",
            "BYTEA",
            "BINARY",
            "String",
            "BINARY",
        ),
        (
            line!(),
            Binary(Some(16)),
            "BYTES",
            "BINARY(16)",
            "BYTEA",
            "BYTEA",
            "BINARY",
            "String",
            "BINARY(16)",
        ),
        (
            line!(),
            Binary(Some(255)),
            "BYTES",
            "BINARY(255)",
            "BYTEA",
            "BYTEA",
            "BINARY",
            "String",
            "BINARY(255)",
        ),
        (
            line!(),
            Date(None),
            "DATE",
            "DATE",
            "DATE",
            "DATE",
            "DATE",
            "Date",
            "DATE",
        ),
        (
            line!(),
            Date(Some(32)),
            "DATE",
            "DATE",
            "DATE",
            "DATE",
            "DATE",
            "Date32",
            "DATE",
        ),
        (
            line!(),
            Time {
                precision: None,
                time_zone_spec: TimeZoneSpec::Without,
            },
            "TIME",
            "TIME",
            "TIME",
            "TIME",
            "TIME WITHOUT TIME ZONE", // Databricks doesn't actually have a TIME type
            "Time",
            "TIME WITHOUT TIME ZONE",
        ),
        (
            line!(),
            Time {
                precision: Some(0),
                time_zone_spec: TimeZoneSpec::Without,
            },
            "TIME",
            "TIME(0)",
            "TIME(0)",
            "TIME(0)",
            "TIME(0) WITHOUT TIME ZONE", // Databricks doesn't actually have a TIME type
            "Time64(0)",
            "TIME(0) WITHOUT TIME ZONE",
        ),
        (
            line!(),
            Time {
                precision: Some(5),
                time_zone_spec: TimeZoneSpec::Without,
            },
            "TIME",
            "TIME(5)",
            "TIME(5)",
            "TIME(5)",
            "TIME(5) WITHOUT TIME ZONE", // Databricks doesn't actually have a TIME type
            "Time64(5)",
            "TIME(5) WITHOUT TIME ZONE",
        ),
        (
            line!(),
            Time {
                precision: Some(9),
                time_zone_spec: TimeZoneSpec::Without,
            },
            "TIME",
            "TIME(9)",
            "TIME(9)",
            "TIME(9)",
            "TIME(9) WITHOUT TIME ZONE", // Databricks doesn't actually have a TIME type
            "Time64(9)",
            "TIME(9) WITHOUT TIME ZONE",
        ),
        (
            line!(),
            Time {
                precision: Some(9),
                time_zone_spec: TimeZoneSpec::With,
            },
            "TIME WITH TIME ZONE",
            "TIME(9) WITH TIME ZONE",
            "TIME(9) WITH TIME ZONE",
            "TIME(9) WITH TIME ZONE",
            "TIME(9) WITH TIME ZONE", // Databricks doesn't actually have a TIME type
            "Time64(9)",
            "TIME(9) WITH TIME ZONE",
        ),
        (
            line!(),
            DateTime,
            "DATETIME",
            "TIMESTAMP_NTZ",
            "TIMESTAMP",
            "TIMESTAMP",
            "TIMESTAMP_NTZ",
            "DateTime",
            "DATETIME",
        ),
        (
            line!(),
            Timestamp {
                precision: None,
                time_zone_spec: TimeZoneSpec::Without,
            },
            "TIMESTAMP",
            "TIMESTAMP_NTZ",
            "TIMESTAMP",
            "TIMESTAMP",
            "TIMESTAMP_NTZ",
            "DateTime",
            "TIMESTAMP WITHOUT TIME ZONE",
        ),
        (
            line!(),
            Timestamp {
                precision: None,
                time_zone_spec: TimeZoneSpec::With,
            },
            "TIMESTAMP WITH TIME ZONE",
            "TIMESTAMP_TZ",
            "TIMESTAMPTZ",
            "TIMESTAMPTZ",
            "TIMESTAMP",
            "DateTime",
            "TIMESTAMP WITH TIME ZONE",
        ),
        (
            line!(),
            Timestamp {
                precision: Some(3),
                time_zone_spec: TimeZoneSpec::Without,
            },
            "TIMESTAMP",
            "TIMESTAMP_NTZ(3)",
            "TIMESTAMP(3)",
            "TIMESTAMP(3)",
            "TIMESTAMP_NTZ",
            "DateTime64(3)",
            "TIMESTAMP(3) WITHOUT TIME ZONE",
        ),
        (
            line!(),
            Timestamp {
                precision: Some(3),
                time_zone_spec: TimeZoneSpec::With,
            },
            "TIMESTAMP WITH TIME ZONE",
            "TIMESTAMP_TZ(3)",
            "TIMESTAMP(3) WITH TIME ZONE",
            "TIMESTAMP(3) WITH TIME ZONE",
            "TIMESTAMP",
            "DateTime64(3)",
            "TIMESTAMP(3) WITH TIME ZONE",
        ),
        (
            line!(),
            Interval(None),
            "INTERVAL",
            "INTERVAL",
            "INTERVAL",
            "INTERVAL",
            "INTERVAL",
            "INTERVAL",
            "INTERVAL",
        ),
        (
            line!(),
            Interval(Some((Second, None))),
            "INTERVAL SECOND",
            "INTERVAL SECOND",
            "INTERVAL SECOND",
            "INTERVAL SECOND",
            "INTERVAL SECOND",
            "INTERVAL SECOND",
            "INTERVAL SECOND",
        ),
        (
            line!(),
            Interval(Some((Millisecond, None))),
            "INTERVAL MILLISECOND",
            "INTERVAL MILLISECOND",
            "INTERVAL SECOND(3)",
            "INTERVAL SECOND(3)",
            "INTERVAL MILLISECOND",
            "INTERVAL MILLISECOND",
            "INTERVAL MILLISECOND",
        ),
        (
            line!(),
            Interval(Some((Day, Some(Microsecond)))),
            "INTERVAL DAY TO MICROSECOND",
            "INTERVAL DAY TO MICROSECOND",
            "INTERVAL DAY TO SECOND(6)",
            "INTERVAL DAY TO SECOND(6)",
            "INTERVAL DAY TO MICROSECOND",
            "INTERVAL DAY TO MICROSECOND",
            "INTERVAL DAY TO MICROSECOND",
        ),
        (
            line!(),
            Interval(Some((Year, None))),
            "INTERVAL YEAR",
            "INTERVAL YEAR",
            "INTERVAL YEAR",
            "INTERVAL YEAR",
            "INTERVAL YEAR",
            "INTERVAL YEAR",
            "INTERVAL YEAR",
        ),
        (
            line!(),
            Interval(Some((Day, Some(Hour)))),
            "INTERVAL DAY TO HOUR",
            "INTERVAL DAY TO HOUR",
            "INTERVAL DAY TO HOUR",
            "INTERVAL DAY TO HOUR",
            "INTERVAL DAY TO HOUR",
            "INTERVAL DAY TO HOUR",
            "INTERVAL DAY TO HOUR",
        ),
        (
            line!(),
            Interval(Some((Day, Some(Minute)))),
            "INTERVAL DAY TO MINUTE",
            "INTERVAL DAY TO MINUTE",
            "INTERVAL DAY TO MINUTE",
            "INTERVAL DAY TO MINUTE",
            "INTERVAL DAY TO MINUTE",
            "INTERVAL DAY TO MINUTE",
            "INTERVAL DAY TO MINUTE",
        ),
        (
            line!(),
            Interval(Some((Day, Some(Second)))),
            "INTERVAL DAY TO SECOND",
            "INTERVAL DAY TO SECOND",
            "INTERVAL DAY TO SECOND",
            "INTERVAL DAY TO SECOND",
            "INTERVAL DAY TO SECOND",
            "INTERVAL DAY TO SECOND",
            "INTERVAL DAY TO SECOND",
        ),
        (
            line!(),
            Interval(Some((Hour, Some(Minute)))),
            "INTERVAL HOUR TO MINUTE",
            "INTERVAL HOUR TO MINUTE",
            "INTERVAL HOUR TO MINUTE",
            "INTERVAL HOUR TO MINUTE",
            "INTERVAL HOUR TO MINUTE",
            "INTERVAL HOUR TO MINUTE",
            "INTERVAL HOUR TO MINUTE",
        ),
        (
            line!(),
            Interval(Some((Hour, Some(Second)))),
            "INTERVAL HOUR TO SECOND",
            "INTERVAL HOUR TO SECOND",
            "INTERVAL HOUR TO SECOND",
            "INTERVAL HOUR TO SECOND",
            "INTERVAL HOUR TO SECOND",
            "INTERVAL HOUR TO SECOND",
            "INTERVAL HOUR TO SECOND",
        ),
        (
            line!(),
            Interval(Some((Minute, Some(Second)))),
            "INTERVAL MINUTE TO SECOND",
            "INTERVAL MINUTE TO SECOND",
            "INTERVAL MINUTE TO SECOND",
            "INTERVAL MINUTE TO SECOND",
            "INTERVAL MINUTE TO SECOND",
            "INTERVAL MINUTE TO SECOND",
            "INTERVAL MINUTE TO SECOND",
        ),
        (
            line!(),
            Interval(Some((Month, Some(Day)))),
            "INTERVAL MONTH TO DAY",
            "INTERVAL MONTH TO DAY",
            "INTERVAL MONTH TO DAY",
            "INTERVAL MONTH TO DAY",
            "INTERVAL MONTH TO DAY",
            "INTERVAL MONTH TO DAY",
            "INTERVAL MONTH TO DAY",
        ),
        (
            line!(),
            Interval(Some((Month, Some(Hour)))),
            "INTERVAL MONTH TO HOUR",
            "INTERVAL MONTH TO HOUR",
            "INTERVAL MONTH TO HOUR",
            "INTERVAL MONTH TO HOUR",
            "INTERVAL MONTH TO HOUR",
            "INTERVAL MONTH TO HOUR",
            "INTERVAL MONTH TO HOUR",
        ),
        (
            line!(),
            Interval(Some((Month, Some(Minute)))),
            "INTERVAL MONTH TO MINUTE",
            "INTERVAL MONTH TO MINUTE",
            "INTERVAL MONTH TO MINUTE",
            "INTERVAL MONTH TO MINUTE",
            "INTERVAL MONTH TO MINUTE",
            "INTERVAL MONTH TO MINUTE",
            "INTERVAL MONTH TO MINUTE",
        ),
        (
            line!(),
            Interval(Some((Month, Some(Second)))),
            "INTERVAL MONTH TO SECOND",
            "INTERVAL MONTH TO SECOND",
            "INTERVAL MONTH TO SECOND",
            "INTERVAL MONTH TO SECOND",
            "INTERVAL MONTH TO SECOND",
            "INTERVAL MONTH TO SECOND",
            "INTERVAL MONTH TO SECOND",
        ),
        (
            line!(),
            Interval(Some((Year, Some(Day)))),
            "INTERVAL YEAR TO DAY",
            "INTERVAL YEAR TO DAY",
            "INTERVAL YEAR TO DAY",
            "INTERVAL YEAR TO DAY",
            "INTERVAL YEAR TO DAY",
            "INTERVAL YEAR TO DAY",
            "INTERVAL YEAR TO DAY",
        ),
        (
            line!(),
            Interval(Some((Year, Some(Hour)))),
            "INTERVAL YEAR TO HOUR",
            "INTERVAL YEAR TO HOUR",
            "INTERVAL YEAR TO HOUR",
            "INTERVAL YEAR TO HOUR",
            "INTERVAL YEAR TO HOUR",
            "INTERVAL YEAR TO HOUR",
            "INTERVAL YEAR TO HOUR",
        ),
        (
            line!(),
            Interval(Some((Year, Some(Minute)))),
            "INTERVAL YEAR TO MINUTE",
            "INTERVAL YEAR TO MINUTE",
            "INTERVAL YEAR TO MINUTE",
            "INTERVAL YEAR TO MINUTE",
            "INTERVAL YEAR TO MINUTE",
            "INTERVAL YEAR TO MINUTE",
            "INTERVAL YEAR TO MINUTE",
        ),
        (
            line!(),
            Interval(Some((Year, Some(Month)))),
            "INTERVAL YEAR TO MONTH",
            "INTERVAL YEAR TO MONTH",
            "INTERVAL YEAR TO MONTH",
            "INTERVAL YEAR TO MONTH",
            "INTERVAL YEAR TO MONTH",
            "INTERVAL YEAR TO MONTH",
            "INTERVAL YEAR TO MONTH",
        ),
        (
            line!(),
            Interval(Some((Year, Some(Second)))),
            "INTERVAL YEAR TO SECOND",
            "INTERVAL YEAR TO SECOND",
            "INTERVAL YEAR TO SECOND",
            "INTERVAL YEAR TO SECOND",
            "INTERVAL YEAR TO SECOND",
            "INTERVAL YEAR TO SECOND",
            "INTERVAL YEAR TO SECOND",
        ),
        (
            line!(),
            Array(Some(Box::new(Json))),
            "ARRAY<JSON>",
            "ARRAY(VARIANT)",
            "JSON[]",
            "JSON[]",
            "ARRAY<JSON>",
            "Array(JSON)",
            "ARRAY<JSON>",
        ),
        (
            line!(),
            Struct(Some(vec![StructField::new(
                Ident::plain("a"),
                Float(None),
                true,
            )])),
            "STRUCT<a FLOAT64>",
            "OBJECT(a FLOAT)",
            "(a REAL)",
            "(a REAL)",
            "STRUCT<a: FLOAT>",
            "(a Float32)",
            "STRUCT<a FLOAT>",
        ),
        (
            line!(),
            Struct(Some(vec![
                StructField::new(Ident::plain("name"), SqlType::varchar(None), true),
                StructField::new(Ident::plain("age"), Integer, false),
            ])),
            "STRUCT<name STRING, age INT64 NOT NULL>",
            "OBJECT(name VARCHAR, age INT NOT NULL)",
            "(name VARCHAR, age INT NOT NULL)",
            "(name VARCHAR, age INT NOT NULL)",
            "STRUCT<name: STRING, age: INT NOT NULL>",
            "(name String, age Int32 NOT NULL)",
            "STRUCT<name VARCHAR, age INT NOT NULL>",
        ),
        (
            line!(),
            Struct(Some(vec![
                StructField::new(
                    Ident::plain("last_completion_time"),
                    Timestamp {
                        precision: None,
                        time_zone_spec: TimeZoneSpec::Without,
                    },
                    true,
                ),
                StructField::new(
                    Ident::plain("error_time"),
                    Timestamp {
                        precision: None,
                        time_zone_spec: TimeZoneSpec::Without,
                    },
                    true,
                ),
                StructField::new(
                    Ident::plain("error"),
                    Struct(Some(vec![
                        StructField::new(Ident::plain("reason"), SqlType::varchar(None), true),
                        StructField::new(Ident::plain("location"), SqlType::varchar(None), true),
                        StructField::new(Ident::plain("message"), SqlType::varchar(None), true),
                    ])),
                    true,
                ),
            ])),
            "STRUCT<last_completion_time TIMESTAMP, error_time TIMESTAMP, error STRUCT<reason STRING, location STRING, message STRING>>",
            "OBJECT(last_completion_time TIMESTAMP_NTZ, error_time TIMESTAMP_NTZ, error OBJECT(reason VARCHAR, location VARCHAR, message VARCHAR))",
            "(last_completion_time TIMESTAMP, error_time TIMESTAMP, error (reason VARCHAR, location VARCHAR, message VARCHAR))",
            "(last_completion_time TIMESTAMP, error_time TIMESTAMP, error (reason VARCHAR, location VARCHAR, message VARCHAR))",
            "STRUCT<last_completion_time: TIMESTAMP_NTZ, error_time: TIMESTAMP_NTZ, error: STRUCT<reason: STRING, location: STRING, message: STRING>>",
            "(last_completion_time DateTime, error_time DateTime, error (reason String, location String, message String))",
            "STRUCT<last_completion_time TIMESTAMP WITHOUT TIME ZONE, error_time TIMESTAMP WITHOUT TIME ZONE, error STRUCT<reason VARCHAR, location VARCHAR, message VARCHAR>>",
        ),
        (
            line!(),
            Array(Some(Box::new(Struct(Some(vec![
                StructField::new(Ident::plain("date"), Date(None), true),
                StructField::new(Ident::plain("value"), SqlType::varchar(None), true),
            ]))))),
            "ARRAY<STRUCT<date DATE, value STRING>>",
            "ARRAY(OBJECT(date DATE, value VARCHAR))",
            "(date DATE, value VARCHAR)[]",
            "(date DATE, value VARCHAR)[]",
            "ARRAY<STRUCT<date: DATE, value: STRING>>",
            "Array((date Date, value String))",
            "ARRAY<STRUCT<date DATE, value VARCHAR>>",
        ),
        (
            line!(),
            Struct(Some(vec![StructField::new(
                Ident::plain("elements"),
                Array(Some(Box::new(Struct(Some(vec![
                    StructField::new(Ident::plain("date"), Date(None), true),
                    StructField::new(Ident::plain("value"), SqlType::varchar(None), true),
                ]))))),
                true,
            )])),
            "STRUCT<elements ARRAY<STRUCT<date DATE, value STRING>>>",
            "OBJECT(elements ARRAY(OBJECT(date DATE, value VARCHAR)))",
            "(elements (date DATE, value VARCHAR)[])",
            "(elements (date DATE, value VARCHAR)[])",
            "STRUCT<elements: ARRAY<STRUCT<date: DATE, value: STRING>>>",
            "(elements Array((date Date, value String)))",
            "STRUCT<elements ARRAY<STRUCT<date DATE, value VARCHAR>>>",
        ),
        (
            line!(),
            Map(Some((Box::new(SqlType::varchar(None)), Box::new(Integer)))),
            "MAP<STRING, INT64>",
            "MAP(VARCHAR, INT)",
            "MAP<VARCHAR, INT>",
            "MAP<VARCHAR, INT>",
            "MAP<STRING, INT>",
            "Map(String, Int32)",
            "MAP<VARCHAR, INT>",
        ),
        (
            line!(),
            Variant,
            "VARIANT",
            "VARIANT",
            "VARIANT",
            "SUPER", // https://docs.aws.amazon.com/redshift/latest/dg/r_SUPER_type.html
            "VARIANT",
            "Dynamic",
            "VARIANT",
        ),
        (
            line!(),
            Void,
            "VOID",
            "VOID",
            "VOID",
            "VOID",
            "VOID",
            "VOID",
            "VOID",
        ),
        (
            line!(),
            Other("ANY OTHER TYPE".to_string()),
            "ANY OTHER TYPE",
            "ANY OTHER TYPE",
            "ANY OTHER TYPE",
            "ANY OTHER TYPE",
            "ANY OTHER TYPE",
            "ANY OTHER TYPE",
            "ANY OTHER TYPE",
        ),
    ];
    let zipped = sqltype_bg_generic_snow_table
        .into_iter()
        .map(|(line, t, bq, snow, pq, rs, dbx, ch, generic)| {
            let s = match backend {
                Bigquery => bq,
                Snowflake => snow,
                Postgres | Salesforce => pq,
                Redshift => rs,
                Databricks => dbx,
                DuckDB => todo!("DuckDB tests not implemented yet"),
                ClickHouse => ch,
                Exasol => todo!("Exasol tests not implemented yet"),
                Spark => todo!("Spark tests not implemented yet"),
                Fabric => todo!("Fabric tests not implemented yet"),
                MotherDuck => todo!("MotherDuck tests not implemented yet"),
                _ => generic,
            };
            (line, t, s)
        })
        .collect::<Vec<_>>();
    zipped
}

#[test]
fn test_string_roundtrip_for_all_types_on_all_backends() {
    for backend in backends() {
        for (line, t, s) in expected_type_rendering_for(backend) {
            assert_roundtrip(line, &t, s, backend);
        }
    }
}

#[test]
fn test_roundtrip_struct_with_quoted_field() {
    // the quote style carried on the SqlType depends on the backend
    let expected_ty = |backend| {
        Struct(Some(vec![
            StructField::new(Ident::plain("name"), SqlType::varchar(None), true),
            StructField::new(
                Ident::unquoted(canonical_quote(backend), "age"),
                Integer,
                true,
            ),
        ]))
    };
    let table = vec![
        (line!(), Bigquery, r#"STRUCT<name VARCHAR, `age` INT>"#),
        (line!(), Snowflake, r#"OBJECT(name VARCHAR, "age" INT)"#),
        (line!(), Postgres, r#"STRUCT<name VARCHAR, "age" INT>"#),
        (line!(), Databricks, r#"STRUCT<name VARCHAR, `age` INT>"#),
    ];
    for (line, backend, input) in table {
        let ty = expected_ty(backend);
        assert_parses_to(line, input, &ty, backend);
    }
}

/// This test makes it easier to attach a debugger and step through
/// a specific function call compared to `test_string_roundtrip_for_all_types_on_all_backends`.
#[test]
fn test_timestamp_on_databricks() {
    let s = "TIMESTAMP";
    let t = Timestamp {
        precision: None,
        time_zone_spec: TimeZoneSpec::With,
    };
    assert_roundtrip(line!(), &t, s, Databricks);
}

/// This test makes it easier to attach a debugger and step through
/// a specific function call compared to `test_string_roundtrip_for_all_types_on_all_backends`.
#[test]
fn test_struct_on_snowflake() {
    let s = r#"OBJECT(name VARCHAR, "age" INT)"#;
    let t = Struct(Some(vec![
        StructField::new(Ident::new("name", Snowflake), SqlType::varchar(None), true),
        StructField::new(
            Ident::unquoted(canonical_quote(Snowflake), "age"),
            Integer,
            true,
        ),
    ]));
    assert_roundtrip(line!(), &t, s, Snowflake);
}

#[test]
fn test_struct_on_databricks() {
    let s = "STRUCT<`name`: STRING, `age`: INT, `active`: BOOLEAN>";
    let t = Struct(Some(vec![
        StructField::new(
            Ident::unquoted(canonical_quote(Databricks), "name"),
            SqlType::varchar(None),
            true,
        ),
        StructField::new(
            Ident::unquoted(canonical_quote(Databricks), "age"),
            Integer,
            true,
        ),
        StructField::new(
            Ident::unquoted(canonical_quote(Databricks), "active"),
            Boolean,
            true,
        ),
    ]));
    assert_roundtrip(line!(), &t, s, Databricks);

    let dt = t.pick_best_arrow_type(Databricks);
    assert!(matches!(dt, DataType::Struct(_)));
    if let DataType::Struct(fields) = dt {
        assert_eq!(fields.len(), 3);
        assert_eq!(fields[0].name(), "name");
        assert_eq!(fields[1].name(), "age");
        assert_eq!(fields[2].name(), "active");
    }
}

#[test]
fn test_bigquery_logical_types_preserve_identity() {
    for (sql_type, expected_name) in [(Json, "json"), (Geography(None), "geography")] {
        assert_eq!(
            sql_type.pick_best_arrow_type(Bigquery),
            DataType::FixedSizeList(Arc::new(Field::new(expected_name, DataType::Utf8, true)), 1,),
        );
    }

    let nested = Struct(Some(vec![
        StructField::new(Ident::plain("payload"), Json, true),
        StructField::new(Ident::plain("location"), Geography(None), true),
    ]))
    .pick_best_arrow_type(Bigquery);
    let logical_type =
        |name| DataType::FixedSizeList(Arc::new(Field::new(name, DataType::Utf8, true)), 1);
    let field = |name: &str, data_type: DataType, sql_type: &str| {
        Field::new(name, data_type, true).with_metadata(HashMap::from([(
            metadata_sql_type_key(Bigquery).to_string(),
            sql_type.to_string(),
        )]))
    };
    assert_eq!(
        nested,
        DataType::Struct(
            vec![
                field("payload", logical_type("json"), "JSON"),
                field("location", logical_type("geography"), "GEOGRAPHY"),
            ]
            .into(),
        ),
    );
}

// Athena-specific type behavior tests
// Athena is Presto/Trino-based; see https://docs.aws.amazon.com/athena/latest/ug/data-types.html

#[test]
fn test_athena_timestamp_uses_millisecond_precision() {
    use arrow_schema::TimeUnit;
    // default_time_unit for Athena should be Millisecond
    assert_eq!(default_time_unit(Athena), TimeUnit::Millisecond);

    // TIMESTAMP without precision → arrow Timestamp(Millisecond, None)
    let t = Timestamp {
        precision: None,
        time_zone_spec: TimeZoneSpec::Without,
    };
    let arrow = t.pick_best_arrow_type(Athena);
    assert_eq!(
        arrow,
        DataType::Timestamp(TimeUnit::Millisecond, None),
        "Athena TIMESTAMP should map to Timestamp(Millisecond, None)"
    );
}

#[test]
fn test_athena_time_uses_millisecond_precision() {
    use arrow_schema::TimeUnit;
    // TIME without precision → Time32(Millisecond)
    let t = Time {
        precision: None,
        time_zone_spec: TimeZoneSpec::Without,
    };
    let arrow = t.pick_best_arrow_type(Athena);
    assert_eq!(
        arrow,
        DataType::Time32(TimeUnit::Millisecond),
        "Athena TIME should map to Time32(Millisecond)"
    );
}

#[test]
fn test_athena_decimal_defaults_to_38_0() {
    // DECIMAL / NUMERIC without precision/scale → Decimal128(38, 0)
    let arrow_numeric = Numeric(None).pick_best_arrow_type(Athena);
    assert_eq!(
        arrow_numeric,
        DataType::Decimal128(38, 0),
        "Athena NUMERIC without precision/scale should default to DECIMAL(38, 0)"
    );

    let arrow_bignumeric = BigNumeric(None).pick_best_arrow_type(Athena);
    assert_eq!(
        arrow_bignumeric,
        DataType::Decimal128(38, 0),
        "Athena BIGNUMERIC without precision/scale should default to DECIMAL(38, 0)"
    );
}

#[test]
fn test_athena_struct_rendering() {
    // Athena uses STRUCT<...> with backtick-quoted names (Presto-based).
    // Note: Athena uses VARCHAR (not STRING) and no colon separator, unlike Databricks.
    let s = "STRUCT<`name` VARCHAR, `age` INT>";
    let t = Struct(Some(vec![
        StructField::new(
            Ident::unquoted(canonical_quote(Athena), "name"),
            SqlType::varchar(None),
            true,
        ),
        StructField::new(
            Ident::unquoted(canonical_quote(Athena), "age"),
            Integer,
            true,
        ),
    ]));
    assert_roundtrip(line!(), &t, s, Athena);
}

// Exasol-specific type behavior tests
//
// Exasol represents large strings as VARCHAR up to the 2,000,000-character
// maximum (TEXT/CLOB map to VARCHAR(2000000)); an unbounded VARCHAR defaults to
// that maximum, while a bounded VARCHAR keeps its explicit length.

#[test]
fn test_exasol_text_renders_as_max_varchar() {
    assert_eq!(Text.to_string(Exasol), "VARCHAR(2000000)");
}

#[test]
fn test_exasol_clob_renders_as_max_varchar() {
    assert_eq!(Clob.to_string(Exasol), "VARCHAR(2000000)");
}

#[test]
fn test_exasol_unbounded_varchar_renders_as_max_varchar() {
    assert_eq!(
        Varchar(None, Default::default()).to_string(Exasol),
        "VARCHAR(2000000)"
    );
    assert_eq!(SqlType::varchar(None).to_string(Exasol), "VARCHAR(2000000)");
}

#[test]
fn test_exasol_bounded_varchar_keeps_length() {
    assert_eq!(
        Varchar(Some(50), Default::default()).to_string(Exasol),
        "VARCHAR(50)"
    );
    assert_eq!(SqlType::varchar(Some(50)).to_string(Exasol), "VARCHAR(50)");
}

#[test]
fn test_exasol_hashtype_parse_and_render() {
    // Bare HASHTYPE (server default is 16 bytes)
    let (ty, _) = SqlType::parse(Exasol, "HASHTYPE").unwrap();
    assert!(matches!(ty, HashType(None)));
    assert_eq!(ty.to_string(Exasol), "HASHTYPE");

    // Explicit byte size round-trips
    let (ty, _) = SqlType::parse(Exasol, "HASHTYPE(16 BYTE)").unwrap();
    assert!(matches!(ty, HashType(Some(16))));
    assert_eq!(ty.to_string(Exasol), "HASHTYPE(16 BYTE)");

    // BIT sizes normalize to bytes
    let (ty, _) = SqlType::parse(Exasol, "HASHTYPE(128 BIT)").unwrap();
    assert!(matches!(ty, HashType(Some(16))));

    // exarrow-rs maps HASHTYPE values to Arrow Binary
    assert_eq!(
        HashType(Some(16)).pick_best_arrow_type(Exasol),
        DataType::Binary
    );
}

#[test]
fn test_exasol_float_types_render_as_double_precision() {
    // Exasol's float type is DOUBLE PRECISION; FLOAT/REAL are aliases with no precision.
    assert_eq!(Real.to_string(Exasol), "DOUBLE PRECISION");
    assert_eq!(Double.to_string(Exasol), "DOUBLE PRECISION");
    assert_eq!(Float(None).to_string(Exasol), "DOUBLE PRECISION");
    assert_eq!(Float(Some(53)).to_string(Exasol), "DOUBLE PRECISION");
    assert_eq!(HalfFloat.to_string(Exasol), "DOUBLE PRECISION");
}

#[test]
fn test_exasol_timestamp_uses_only_valid_exasol_forms() {
    // Bare TIMESTAMP for no-tz / unspecified.
    assert_eq!(
        Timestamp {
            precision: None,
            time_zone_spec: TimeZoneSpec::Without
        }
        .to_string(Exasol),
        "TIMESTAMP"
    );
    assert_eq!(
        Timestamp {
            precision: None,
            time_zone_spec: TimeZoneSpec::Unspecified
        }
        .to_string(Exasol),
        "TIMESTAMP"
    );
    // Precision preserved.
    assert_eq!(
        Timestamp {
            precision: Some(6),
            time_zone_spec: TimeZoneSpec::Without
        }
        .to_string(Exasol),
        "TIMESTAMP(6)"
    );
    // Any tz-aware spec -> WITH LOCAL TIME ZONE (Exasol's tz-aware timestamp form).
    assert_eq!(
        Timestamp {
            precision: None,
            time_zone_spec: TimeZoneSpec::Local
        }
        .to_string(Exasol),
        "TIMESTAMP WITH LOCAL TIME ZONE"
    );
    assert_eq!(
        Timestamp {
            precision: Some(3),
            time_zone_spec: TimeZoneSpec::With
        }
        .to_string(Exasol),
        "TIMESTAMP(3) WITH LOCAL TIME ZONE"
    );
    // Never emit the invalid 'WITHOUT TIME ZONE' keyword form.
    for tz in [
        TimeZoneSpec::Without,
        TimeZoneSpec::With,
        TimeZoneSpec::Local,
        TimeZoneSpec::Unspecified,
    ] {
        let rendered = Timestamp {
            precision: None,
            time_zone_spec: tz,
        }
        .to_string(Exasol);
        assert!(
            !rendered.contains("WITHOUT TIME ZONE"),
            "Exasol timestamp must not use WITHOUT TIME ZONE, got: {rendered}"
        );
    }
}

#[test]
fn test_exasol_time_renders_as_timestamp() {
    // Exasol renders a time-of-day as TIMESTAMP.
    assert_eq!(
        Time {
            precision: None,
            time_zone_spec: TimeZoneSpec::Without
        }
        .to_string(Exasol),
        "TIMESTAMP"
    );
    assert_eq!(
        Time {
            precision: Some(6),
            time_zone_spec: TimeZoneSpec::Without
        }
        .to_string(Exasol),
        "TIMESTAMP(6)"
    );
}

#[test]
fn test_exasol_binary_renders_as_max_varchar() {
    // Exasol stores arbitrary bytes as VARCHAR (text/hex).
    assert_eq!(Blob.to_string(Exasol), "VARCHAR(2000000)");
    assert_eq!(Binary(None).to_string(Exasol), "VARCHAR(2000000)");
    assert_eq!(Binary(Some(16)).to_string(Exasol), "VARCHAR(2000000)");
}

#[test]
fn test_exasol_datetime_renders_as_timestamp() {
    // Exasol uses TIMESTAMP for datetime values.
    assert_eq!(DateTime.to_string(Exasol), "TIMESTAMP");
}

#[test]
fn test_exasol_interval_normalizes_to_two_supported_forms() {
    // Year/Month qualifier -> INTERVAL YEAR TO MONTH.
    assert_eq!(
        Interval(Some((Year, Some(Month)))).to_string(Exasol),
        "INTERVAL YEAR TO MONTH"
    );
    assert_eq!(
        Interval(Some((Month, None))).to_string(Exasol),
        "INTERVAL YEAR TO MONTH"
    );
    // Any day/time qualifier (and a bare interval) -> INTERVAL DAY TO SECOND.
    assert_eq!(
        Interval(Some((Day, Some(Second)))).to_string(Exasol),
        "INTERVAL DAY TO SECOND"
    );
    assert_eq!(
        Interval(Some((Day, Some(Hour)))).to_string(Exasol),
        "INTERVAL DAY TO SECOND"
    );
    assert_eq!(Interval(None).to_string(Exasol), "INTERVAL DAY TO SECOND");
}

#[test]
fn test_exasol_geometry_uses_native_geometry_type() {
    // Exasol has a native GEOMETRY(srid) type (handled by the shared path).
    assert_eq!(Geometry(None).to_string(Exasol), "GEOMETRY");
    assert_eq!(
        Geometry(Some("4326".to_string())).to_string(Exasol),
        "GEOMETRY(4326)"
    );
}

#[test]
fn test_parse_column_description() {
    let col = SqlType::parse_column_description(Snowflake, "id INTEGER NOT NULL", false).unwrap();
    assert_eq!(col.name.unwrap().as_ref(), "id");
    assert!(matches!(col.sql_type, Integer));
    assert!(!col.nullable);
    assert!(col.comment.is_none());

    let col = SqlType::parse_column_description(Snowflake, "age FLOAT NULL", false).unwrap();
    assert_eq!(col.name.unwrap().as_ref(), "age");
    assert!(matches!(col.sql_type, Float(None)));
    assert!(col.nullable);

    let col = SqlType::parse_column_description(Snowflake, "price NUMBER(10,2)", false).unwrap();
    assert_eq!(col.name.unwrap().as_ref(), "price");
    assert!(matches!(col.sql_type, Numeric(Some((10, Some(2))))));
    assert!(col.nullable);

    let col =
        SqlType::parse_column_description(Snowflake, "data VARIANT COMMENT 'json data'", false)
            .unwrap();
    assert_eq!(col.name.unwrap().as_ref(), "data");
    assert_eq!(col.comment.as_deref(), Some("'json data'"));

    let col = SqlType::parse_column_description(
        Snowflake,
        "name VARCHAR(50) NOT NULL COLLATE 'en-ci' COMMENT 'full name'",
        false,
    )
    .unwrap();
    assert_eq!(col.name.unwrap().as_ref(), "name");
    assert!(!col.nullable);
    assert_eq!(col.comment.as_deref(), Some("'full name'"));

    let col = SqlType::parse_column_description(Databricks, "col: STRING NOT NULL", false).unwrap();
    assert_eq!(col.name.unwrap().as_ref(), "col");
    assert!(matches!(col.sql_type, Varchar(..)));
    assert!(!col.nullable);

    let col = SqlType::parse_column_description(Snowflake, "\"quoted_col\" STRING NOT NULL", false)
        .unwrap();
    assert_eq!(col.name.unwrap().as_ref(), "quoted_col");
    assert!(!col.nullable);

    // identifier_optional = true: parse type directly when no identifier present
    let col = SqlType::parse_column_description(Snowflake, "INTEGER NOT NULL", true).unwrap();
    assert!(col.name.is_none());
    assert!(matches!(col.sql_type, Integer));
    assert!(!col.nullable);

    let col =
        SqlType::parse_column_description(Snowflake, "VARCHAR(100) COMMENT 'hi'", true).unwrap();
    assert!(col.name.is_none());
    assert!(matches!(col.sql_type, Varchar(Some(100), ..)));
    assert_eq!(col.comment.as_deref(), Some("'hi'"));

    // identifier_optional = true: still parses identifier when present
    let col = SqlType::parse_column_description(Snowflake, "id INTEGER NOT NULL", true).unwrap();
    assert_eq!(col.name.unwrap().as_ref(), "id");
    assert!(matches!(col.sql_type, Integer));
    assert!(!col.nullable);

    let col = SqlType::parse_column_description(Snowflake, "price NUMBER(10,2)", true).unwrap();
    assert_eq!(col.name.unwrap().as_ref(), "price");
    assert!(matches!(col.sql_type, Numeric(Some((10, Some(2))))));
}

#[test]
fn duckdb_renders_arrow_timestamp_units_as_its_own_types() {
    use arrow_schema::{DataType, TimeUnit};

    let render =
        |data_type: DataType| SqlType::from_arrow_type(DuckDB, &data_type).to_string(DuckDB);
    assert_eq!(
        render(DataType::Timestamp(TimeUnit::Second, None)),
        "TIMESTAMP_S"
    );
    assert_eq!(
        render(DataType::Timestamp(TimeUnit::Millisecond, None)),
        "TIMESTAMP_MS"
    );
    assert_eq!(
        render(DataType::Timestamp(TimeUnit::Microsecond, None)),
        "TIMESTAMP"
    );
    assert_eq!(
        render(DataType::Timestamp(TimeUnit::Nanosecond, None)),
        "TIMESTAMP_NS"
    );
    assert_eq!(
        render(DataType::Timestamp(
            TimeUnit::Microsecond,
            Some("UTC".into())
        )),
        "TIMESTAMP WITH TIME ZONE"
    );
}

#[test]
fn duckdb_timestamp_precision_names_parse_inside_containers() {
    for (input, precision) in [("TIMESTAMP_S", 0), ("TIMESTAMP_MS", 3), ("TIMESTAMP_NS", 9)] {
        let expected = Timestamp {
            precision: Some(precision),
            time_zone_spec: TimeZoneSpec::Without,
        };
        for backend in [DuckDB, LakeCompute, MotherDuck] {
            assert_eq!(
                SqlType::parse(backend, input)
                    .unwrap()
                    .0
                    .pick_best_arrow_type(backend),
                expected.pick_best_arrow_type(backend)
            );
            assert_eq!(
                SqlType::parse(backend, &input.to_ascii_lowercase())
                    .unwrap()
                    .0
                    .pick_best_arrow_type(backend),
                expected.pick_best_arrow_type(backend)
            );
        }
        for backend in [DuckDB, MotherDuck] {
            for container in [
                format!("STRUCT(\"n\" BIGINT, \"t\" {input})"),
                format!("STRUCT(a {input}[], b BOOLEAN)"),
                format!("MAP(VARCHAR, STRUCT(a {input}))[]"),
            ] {
                let (parsed, nullable) = SqlType::parse(backend, &container).unwrap();
                assert!(nullable, "{container}");
                assert!(parsed.is_complete(), "{container}");
                let rendered = parsed.to_string(backend);
                assert!(rendered.contains(input), "{rendered}");
                assert_eq!(
                    SqlType::parse(backend, &rendered)
                        .unwrap()
                        .0
                        .pick_best_arrow_type(backend),
                    parsed.pick_best_arrow_type(backend)
                );
            }
        }
    }
}

#[test]
fn duckdb_nanosecond_time_parses_inside_containers() {
    let is_nanosecond_time = |datatype: &SqlType| {
        matches!(
            datatype,
            Time {
                precision: Some(9),
                time_zone_spec: TimeZoneSpec::Without
            }
        )
    };
    for backend in [DuckDB, LakeCompute, MotherDuck] {
        for input in ["TIME_NS", "time_ns"] {
            assert!(is_nanosecond_time(
                &SqlType::parse(backend, input).unwrap().0
            ));
        }
    }
    for backend in [DuckDB, MotherDuck] {
        let (nested, _) = SqlType::parse(backend, "TIME_NS[][]").unwrap();
        assert!(matches!(nested, Array(Some(outer))
            if matches!(outer.as_ref(), Array(Some(inner)) if is_nanosecond_time(inner))));
        let (nested, _) = SqlType::parse(backend, "MAP(VARCHAR, TIME_NS[])").unwrap();
        assert!(matches!(nested, Map(Some((_, value)))
                if matches!(value.as_ref(), Array(Some(element)) if is_nanosecond_time(element))));
    }
    assert!(matches!(
        SqlType::parse(Snowflake, "TIME_NS").unwrap().0,
        Other(_)
    ));
}

#[test]
fn duckdb_nanosecond_time_renders_as_its_native_type() {
    use arrow_schema::{DataType, TimeUnit};

    for backend in [DuckDB, LakeCompute, MotherDuck] {
        let datatype = DataType::Time64(TimeUnit::Nanosecond);
        assert_eq!(
            SqlType::from_arrow_type(backend, &datatype).to_string(backend),
            "TIME_NS"
        );
        assert_eq!(
            Time {
                precision: Some(9),
                time_zone_spec: TimeZoneSpec::Unspecified
            }
            .to_string(backend),
            "TIME_NS"
        );
    }
    for backend in [DuckDB, MotherDuck] {
        for input in ["TIME_NS", "TIME_NS[][]", "MAP(VARCHAR, TIME_NS[])"] {
            let (parsed, _) = SqlType::parse(backend, input).unwrap();
            let rendered = parsed.to_string(backend);
            assert_eq!(rendered, input);
            let (roundtrip, _) = SqlType::parse(backend, &rendered).unwrap();
            assert_eq!(
                roundtrip.pick_best_arrow_type(backend),
                parsed.pick_best_arrow_type(backend)
            );
        }
    }
}

#[test]
fn typed_container_backends_from_arrow_keep_the_list_element_type() {
    use arrow_schema::{DataType, Field};
    use std::sync::Arc;

    let item = Arc::new(Field::new("item", DataType::Int64, true));
    for list in [
        DataType::List(item.clone()),
        DataType::LargeList(item.clone()),
        DataType::ListView(item.clone()),
        DataType::LargeListView(item),
    ] {
        for backend in [DuckDB, MotherDuck, Snowflake] {
            let sql_type = SqlType::from_arrow_type(backend, &list);
            assert!(
                matches!(&sql_type, Array(Some(element)) if matches!(**element, BigInt)),
                "{backend}: {list} -> {sql_type:?}"
            );
        }
    }
}

#[test]
fn from_arrow_type_keeps_untyped_lists_for_other_backends() {
    use arrow_schema::{DataType, Field};
    use std::sync::Arc;

    let item = Arc::new(Field::new("item", DataType::Int64, true));
    for backend in [Postgres, Bigquery, Databricks, Redshift] {
        for list in [
            DataType::List(item.clone()),
            DataType::LargeList(item.clone()),
            DataType::ListView(item.clone()),
            DataType::LargeListView(item.clone()),
        ] {
            let sql_type = SqlType::from_arrow_type(backend, &list);
            assert!(
                matches!(sql_type, Array(None)),
                "{backend}: {list} -> {sql_type:?}"
            );
        }
    }
}

#[test]
fn duckdb_from_arrow_type_keeps_tinyint_and_unsigned_integers() {
    use arrow_schema::DataType;

    let render =
        |data_type: DataType| SqlType::from_arrow_type(DuckDB, &data_type).to_string(DuckDB);
    assert_eq!(render(DataType::Int8), "TINYINT");
    assert_eq!(render(DataType::UInt8), "UTINYINT");
    assert_eq!(render(DataType::UInt16), "USMALLINT");
    assert_eq!(render(DataType::UInt32), "UINTEGER");
    assert_eq!(render(DataType::UInt64), "UBIGINT");
}

#[test]
fn motherduck_from_arrow_type_matches_duckdb() {
    use arrow_schema::{DataType, Field, TimeUnit};
    use std::sync::Arc;

    let item = Arc::new(Field::new("item", DataType::Int64, true));
    for data_type in [
        DataType::Int8,
        DataType::UInt8,
        DataType::UInt16,
        DataType::UInt32,
        DataType::UInt64,
        DataType::Timestamp(TimeUnit::Second, None),
        DataType::Timestamp(TimeUnit::Millisecond, None),
        DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
        DataType::Timestamp(TimeUnit::Nanosecond, None),
        DataType::List(item),
    ] {
        assert_eq!(
            SqlType::from_arrow_type(MotherDuck, &data_type).to_string(MotherDuck),
            SqlType::from_arrow_type(DuckDB, &data_type).to_string(DuckDB),
            "{data_type}"
        );
    }
}

#[test]
fn from_arrow_type_keeps_signed_integer_mapping() {
    use arrow_schema::DataType;

    let render =
        |data_type: DataType| SqlType::from_arrow_type(DuckDB, &data_type).to_string(DuckDB);
    assert_eq!(render(DataType::Int16), "SMALLINT");
    assert_eq!(render(DataType::Int32), "INT");
    assert_eq!(render(DataType::Int64), "BIGINT");

    // Backends without unsigned or 8-bit integer types widen them.
    for backend in [Postgres, Snowflake, Redshift] {
        let from_arrow = |data_type: DataType| SqlType::from_arrow_type(backend, &data_type);
        assert!(matches!(from_arrow(DataType::Int8), SmallInt), "{backend}");
        assert!(matches!(from_arrow(DataType::UInt8), SmallInt), "{backend}");
        assert!(matches!(from_arrow(DataType::UInt16), Integer), "{backend}");
        assert!(matches!(from_arrow(DataType::UInt32), BigInt), "{backend}");
        assert!(matches!(from_arrow(DataType::UInt64), BigInt), "{backend}");
    }
}

#[test]
fn duckdb_renders_lists_with_postfix_brackets() {
    let list = |element: SqlType| Array(Some(Box::new(element)));
    assert_eq!(list(Integer).to_string(DuckDB), "INT[]");
    assert_eq!(
        list(list(SqlType::varchar(None))).to_string(DuckDB),
        "VARCHAR[][]"
    );
}

#[test]
fn other_backends_keep_their_list_rendering() {
    let list = Array(Some(Box::new(Integer)));
    assert_eq!(list.to_string(Bigquery), "ARRAY<INT64>");
    assert_eq!(list.to_string(Snowflake), "ARRAY(INT)");
    assert_eq!(list.to_string(Postgres), "INT[]");
    assert_eq!(list.to_string(ClickHouse), "Array(Int32)");
    assert_eq!(list.to_string(Databricks), "ARRAY<INT>");
}

#[test]
fn duckdb_renders_structs_with_struct_keyword_and_no_field_constraints() {
    let fields = vec![
        StructField::new(Ident::plain("name"), SqlType::varchar(None), true),
        StructField::new(Ident::plain("age"), Integer, false),
    ];
    assert_eq!(
        Struct(Some(fields.clone())).to_string(DuckDB),
        "STRUCT(name VARCHAR, age INT)"
    );
    assert_eq!(
        Array(Some(Box::new(Struct(Some(fields))))).to_string(DuckDB),
        "STRUCT(name VARCHAR, age INT)[]"
    );
}

#[test]
fn other_backends_keep_their_struct_rendering() {
    let fields = vec![
        StructField::new(Ident::plain("name"), SqlType::varchar(None), true),
        StructField::new(Ident::plain("age"), Integer, false),
    ];
    let sql_type = Struct(Some(fields));
    assert_eq!(
        sql_type.to_string(Postgres),
        "(name VARCHAR, age INT NOT NULL)"
    );
    assert_eq!(
        sql_type.to_string(Snowflake),
        "OBJECT(name VARCHAR, age INT NOT NULL)"
    );
    assert_eq!(
        sql_type.to_string(Bigquery),
        "STRUCT<name STRING, age INT64 NOT NULL>"
    );
}

#[test]
fn nested_struct_array_map_roundtrip_uses_backend_delimiters() {
    for backend in [Snowflake, DuckDB, MotherDuck] {
        let source = match backend {
            Snowflake => "OBJECT(\"a\" ARRAY(MAP(VARCHAR, OBJECT(\"A\" BOOLEAN NOT NULL))))",
            _ => "STRUCT(\"a\" MAP(VARCHAR, STRUCT(\"A\" BOOLEAN))[])",
        };
        let (datatype, _) = SqlType::parse(backend, source).unwrap();
        let rendered = datatype.to_string(backend);
        let (roundtrip, _) = SqlType::parse(backend, &rendered).unwrap();
        assert_eq!(roundtrip.to_string(backend), rendered);
        assert!(rendered.contains("MAP("), "{rendered}");
    }
}
#[test]
fn decimal_float_alias_roundtrip_retains_nominal_type_without_struct_shape_guessing() {
    let (native, _) = SqlType::parse(DuckDB, "sf_decfloat").unwrap();
    assert_eq!(native.to_string(Snowflake), "DECFLOAT(38)");
    let (source, _) = SqlType::parse(Snowflake, "DECFLOAT(38)").unwrap();
    assert_eq!(source.to_string(DuckDB), "sf_decfloat");
    let datatype = source.pick_best_arrow_type(Snowflake);
    assert_eq!(super::snowflake::decfloat::precision(&datatype), Some(38));
    let (ordinary, _) =
        SqlType::parse(DuckDB, "STRUCT(coefficient HUGEINT,exponent SMALLINT)").unwrap();
    assert!(ordinary.to_string(Snowflake).starts_with("OBJECT("));
}

#[test]
fn native_alias_array_suffixes_remain_structural() {
    for alias in [
        "sf_period_bound_ntz",
        "sf_period_bound_ltz",
        "sf_period_bound_tz",
        "sf_snowflake_value_v1",
        "sf_snowflake_object_v1",
    ] {
        let input = format!("{alias}[]");
        let (datatype, _) = SqlType::parse(DuckDB, &input).unwrap();
        let Array(Some(element)) = datatype else {
            panic!("array suffix was consumed as part of {input}")
        };
        assert!(matches!(element.as_ref(), Other(name) if name == alias));
    }
}

// Pull stamps a semi-structured Snowflake OBJECT column with this rendering as its Source
// declaration. Snowflake has no STRUCT type, and the stamped "STRUCT" never matched the
// "OBJECT" a reading model asserts (internal-analytics
// stg_snowflake__cortex_agent_usage_history METADATA: "Missing or mismatched Source type
// provenance").
#[test]
fn snowflake_semi_structured_object_renders_as_object() {
    let (parsed, _) = SqlType::parse(Snowflake, "OBJECT").unwrap();
    assert_eq!(parsed.to_string(Snowflake), "OBJECT");
    assert_eq!(Struct(None).to_string(Snowflake), "OBJECT");
    assert_eq!(Struct(None).to_string(DuckDB), "STRUCT");
    assert_eq!(Struct(None).to_string(Bigquery), "STRUCT");
}

#[test]
fn duckdb_family_parses_struct_fields_fixed_arrays_and_timestamp_us() {
    for backend in [DuckDB, LakeCompute, MotherDuck] {
        let (sql_type, _) = SqlType::parse(backend, "STRUCT(a INTEGER, b VARCHAR[])[]").unwrap();
        let Array(Some(element)) = sql_type else {
            panic!("expected a list, got {sql_type:?}");
        };
        let Struct(Some(fields)) = *element else {
            panic!("expected a struct with fields, got {element:?}");
        };
        let names: Vec<_> = fields
            .iter()
            .map(|field| field.name.display(backend).to_string())
            .collect();
        assert_eq!(names, ["a", "b"]);
        assert!(matches!(fields[1].sql_type, Array(Some(_))));
        assert_eq!(
            SqlType::parse(backend, "STRUCT(a INTEGER, b VARCHAR[])[]")
                .unwrap()
                .0
                .to_string(Bigquery),
            "ARRAY<STRUCT<a INT64, b ARRAY<STRING>>>"
        );
        assert_eq!(
            SqlType::parse(backend, "INTEGER[3]")
                .unwrap()
                .0
                .to_string(Bigquery),
            "ARRAY<INT64>"
        );
        assert_eq!(
            SqlType::parse(backend, "MAP(VARCHAR, INTEGER[2])")
                .unwrap()
                .0
                .to_string(backend),
            "MAP(VARCHAR, INT[])"
        );
        assert!(matches!(
            SqlType::parse(backend, "TIMESTAMP_US").unwrap().0,
            Timestamp {
                precision: Some(6),
                time_zone_spec: TimeZoneSpec::Without,
            }
        ));
    }
}

#[test]
fn struct_field_names_requote_and_quote_target_keywords() {
    let (sql_type, _) = SqlType::parse(DuckDB, r#"STRUCT("name" VARCHAR, plain INTEGER)"#).unwrap();
    assert_eq!(
        sql_type.to_string(Bigquery),
        "STRUCT<`name` STRING, plain INT64>"
    );
    assert_eq!(
        sql_type.to_string(DuckDB),
        r#"STRUCT("name" VARCHAR, plain INT)"#
    );

    let (sql_type, _) = SqlType::parse(Bigquery, "STRUCT<`name` STRING>").unwrap();
    assert_eq!(sql_type.to_string(Bigquery), "STRUCT<`name` STRING>");
    assert_eq!(sql_type.to_string(DuckDB), r#"STRUCT("name" VARCHAR)"#);

    // Escaped double quotes inside DuckDB quoted struct field names unescape cleanly.
    let (escaped, _) = SqlType::parse(DuckDB, r#"STRUCT("a""b" VARCHAR)"#).unwrap();
    assert_eq!(escaped.to_string(Bigquery), r#"STRUCT<`a"b` STRING>"#);
    assert_eq!(escaped.to_string(DuckDB), r#"STRUCT("a""b" VARCHAR)"#);

    // Plain identifiers that are reserved keywords in the target dialect get quoted.
    let (bq_keywords, _) = SqlType::parse(
        DuckDB,
        "STRUCT(define VARCHAR, unnest INTEGER, match_recognize BOOLEAN)",
    )
    .unwrap();
    assert_eq!(
        bq_keywords.to_string(Bigquery),
        "STRUCT<`define` STRING, `unnest` INT64, `match_recognize` BOOL>"
    );

    let (duckdb_keywords, _) = SqlType::parse(
        Bigquery,
        "STRUCT<describe STRING, summarize INT64, map BOOL>",
    )
    .unwrap();
    assert_eq!(
        duckdb_keywords.to_string(DuckDB),
        r#"STRUCT("describe" VARCHAR, "summarize" BIGINT, "map" BOOLEAN)"#
    );
}

// PostGIS writes a geometry or geography type with its subtype and, optionally, its SRID.
#[test]
fn test_parse_postgis_subtype_and_srid() {
    for (type_text, modifier) in [
        ("geometry(Point,4326)", "Point,4326"),
        ("geometry(MultiPolygonZ,3857)", "MultiPolygonZ,3857"),
        ("geography(Point)", "Point"),
    ] {
        let (sql_type, _) = SqlType::parse(Postgres, type_text).unwrap();
        let parsed_modifier = match &sql_type {
            Geometry(m) | Geography(m) => m.as_deref(),
            _ => panic!("{type_text} parsed as neither geometry nor geography"),
        };
        assert_eq!(parsed_modifier, Some(modifier), "{type_text}");
        assert!(
            sql_type.to_string(Postgres).eq_ignore_ascii_case(type_text),
            "{type_text} round-trips"
        );
    }
}
