pub use crate::generated::redshift::*;

// These keywords can't be used in the SELECT <KEYWORD> context
pub static SPECIAL_NON_RESERVED_KEYWORDS: &[&str] = &[
    "ALL",
    "ANALYZE",
    "AND",
    "ANY",
    "AS",
    "ASC",
    "AUTHORIZATION",
    "BETWEEN",
    "BINARY",
    "BOTH",
    "CASE",
    "CAST",
    "COLLATE",
    "COLUMN",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "DATASHARE",
    "DEFAULT",
    "DESC",
    "DISTINCT",
    "ELSE",
    "END",
    "EXCEPT",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "GRANT",
    "GROUP",
    "HAVING",
    "IGNORE",
    "ILIKE",
    "IN",
    "INNER",
    "INTERSECT",
    "INTO",
    "IS",
    "JOIN",
    "LEADING",
    "LEFT",
    "LIKE",
    "LIMIT",
    "NATURAL",
    "NOT",
    "NOTNULL",
    "NULLS",
    "OFFSET",
    "ON",
    "ONLY",
    "OR",
    "ORDER",
    "OUTER",
    "PARTITION",
    "PIVOT",
    "PRIMARY",
    "REFERENCES",
    "RESPECT",
    "RIGHT",
    "SELECT",
    "SIMILAR",
    "SOME",
    "TABLE",
    "THEN",
    "TO",
    "TRAILING",
    "UNION",
    "UNIQUE",
    "UNNEST",
    "UNPIVOT",
    "USING",
    "VERBOSE",
    "WHEN",
    "WHERE",
    "WITH",
    "WITHOUT",
];

// These keywords produce unexpected (but non-error) results in the SELECT <KEYWORD> context
pub static SPECIAL_NON_RESERVED_KEYWORDS2: &[&str] = &["FALSE", "MINUS", "NULL", "TRUE", "USER"];

/// Keywords that can be a bare function name, but not a bare column name.
///
/// Empty: this dialect does not have this keyword category.
pub static FUNC_NAME_KEYWORDS: &[&str] = &[];

/// Keywords that can be a bare type name, but not a bare column name.
///
/// Empty: this dialect does not have this keyword category.
pub static TYPE_NAME_KEYWORDS: &[&str] = &[];
