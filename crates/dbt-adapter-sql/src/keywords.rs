use dbt_adapter_core::AdapterType;

/// Returns the reserved keywords of the given adapter type, sorted and uppercase.
///
/// A reserved keyword can never be a bare identifier. Quote it every time you emit
/// it as an identifier. These are mostly the words that start or join clauses:
/// `SELECT`, `FROM`, `WHERE`, `GROUP`, `HAVING`, `UNION`, `AND`, `OR`, `NOT`,
/// `NULL`. Some backends reserve more. Snowflake also reserves `TABLE`, `ROWS`,
/// `LIKE` and `QUALIFY`. Redshift reserves only `AS`, `IDENTITY`, `SNAPSHOT`,
/// `SYSTEM`, `TOP`, `UNLOAD` and `WITHIN`.
///
/// This list does not overlap the strict non-reserved and non-reserved lists,
/// except for DuckDB. The DuckDB reserved list is a copy of the list in the DuckDB
/// source, so 58 DuckDB keywords, such as `SELECT` and `TABLE`, are also in the
/// DuckDB non-reserved list.
pub fn reserved_keywords(backend: AdapterType) -> &'static [&'static str] {
    use AdapterType::*;
    use dbt_sql_keywords::*;
    match backend {
        Snowflake => snowflake::RESERVED_KEYWORDS,
        Bigquery => bigquery::RESERVED_KEYWORDS,
        Databricks => databricks::RESERVED_KEYWORDS,
        Redshift => redshift::RESERVED_KEYWORDS,
        DuckDB | LakeCompute | MotherDuck => duckdb::RESERVED_KEYWORDS,
        Trino => trino::RESERVED_KEYWORDS,
        // TODO: fill in other dialects' keywords and define a default fallback
        _ => &[],
    }
}

/// Returns the strict non-reserved keywords of the given adapter type, sorted and
/// uppercase.
///
/// A strict non-reserved keyword can be a bare identifier only where it cannot be
/// read as the keyword: an explicit alias after `AS`, or a column name in a column
/// definition. In other places it is ambiguous. In `FROM t LEFT JOIN u`, `LEFT`
/// cannot be the alias of `t`, so `LEFT` cannot be a bare alias without `AS`.
///
/// These are mostly the join keywords: `JOIN`, `LEFT`, `RIGHT`, `FULL`, `INNER`,
/// `CROSS`, `NATURAL`, `USING`. Snowflake adds `ASOF`, `LATERAL` and
/// `MATCH_CONDITION`. Databricks adds `ON` and the set operators `UNION`, `INTERSECT`,
/// `EXCEPT` and `MINUS`. BigQuery and Trino have none, because they reserve these
/// words.
///
/// Code that emits an identifier usually does not know where the identifier will
/// go. Treat these keywords as reserved there and quote them.
/// [`is_keyword_ignore_ascii_case`] does this.
pub fn strict_non_reserved_keywords(backend: AdapterType) -> &'static [&'static str] {
    use AdapterType::*;
    use dbt_sql_keywords::*;
    match backend {
        Snowflake => snowflake::STRICT_NON_RESERVED_KEYWORDS,
        Bigquery => bigquery::STRICT_NON_RESERVED_KEYWORDS,
        Databricks => databricks::STRICT_NON_RESERVED_KEYWORDS,
        Redshift => redshift::STRICT_NON_RESERVED_KEYWORDS,
        DuckDB | LakeCompute | MotherDuck => duckdb::STRICT_NON_RESERVED_KEYWORDS,
        Trino => trino::STRICT_NON_RESERVED_KEYWORDS,
        // TODO: fill in other dialects' keywords and define a default fallback
        _ => &[],
    }
}

/// Returns the non-reserved keywords of the given adapter type, sorted and uppercase.
///
/// A non-reserved keyword has a meaning in some statements, but it can also be a
/// bare identifier wherever an identifier is accepted. A column called `comment`
/// or `key` does not need quotes. This is the largest list, with 250 to 370
/// keywords per backend. All backends with lists agree on words such as `COMMENT`,
/// `KEY`, `FIRST`, `LAST`, `DAY`, `MONTH`, `DATABASE`, `FORMAT` and `REPLACE`.
///
/// Do not use this list to prove that a bare identifier is safe. The warehouse can
/// reject a word that is in this list. For example, `AUTHORIZATION` is in the
/// DuckDB non-reserved list, but DuckDB rejects it as a bare column name.
#[allow(dead_code)]
pub fn non_reserved_keywords(backend: AdapterType) -> &'static [&'static str] {
    use AdapterType::*;
    use dbt_sql_keywords::*;
    match backend {
        Snowflake => snowflake::NON_RESERVED_KEYWORDS,
        Bigquery => bigquery::NON_RESERVED_KEYWORDS,
        Databricks => databricks::NON_RESERVED_KEYWORDS,
        Redshift => redshift::NON_RESERVED_KEYWORDS,
        DuckDB | LakeCompute | MotherDuck => duckdb::NON_RESERVED_KEYWORDS,
        Trino => trino::NON_RESERVED_KEYWORDS,
        _ => &[],
    }
}

/// Returns the function-name keywords of the given adapter type, sorted and
/// uppercase.
///
/// A function-name keyword can be a bare function name, but not a bare column
/// name. Only DuckDB has them, for example `AUTHORIZATION`, `LIKE`, `MAP`,
/// `STRUCT` and `JOIN`. DuckDB accepts `map(...)` as a function call, but rejects
/// `SELECT authorization AS y FROM t`. The list is empty for other backends.
pub fn func_name_keywords(backend: AdapterType) -> &'static [&'static str] {
    use AdapterType::*;
    use dbt_sql_keywords::*;
    match backend {
        Snowflake => snowflake::FUNC_NAME_KEYWORDS,
        Bigquery => bigquery::FUNC_NAME_KEYWORDS,
        Databricks => databricks::FUNC_NAME_KEYWORDS,
        Redshift => redshift::FUNC_NAME_KEYWORDS,
        DuckDB | LakeCompute | MotherDuck => duckdb::FUNC_NAME_KEYWORDS,
        Trino => trino::FUNC_NAME_KEYWORDS,
        _ => &[],
    }
}

/// Returns the type-name keywords of the given adapter type, sorted and uppercase.
///
/// A type-name keyword can be a bare type name, but not a bare column name. Only
/// DuckDB has them, for example `AUTHORIZATION`, `BINARY`, `TRY_CAST`, `ANTI` and
/// `SEMI`. Most of them are also function-name keywords. The list is empty for
/// other backends.
pub fn type_name_keywords(backend: AdapterType) -> &'static [&'static str] {
    use AdapterType::*;
    use dbt_sql_keywords::*;
    match backend {
        Snowflake => snowflake::TYPE_NAME_KEYWORDS,
        Bigquery => bigquery::TYPE_NAME_KEYWORDS,
        Databricks => databricks::TYPE_NAME_KEYWORDS,
        Redshift => redshift::TYPE_NAME_KEYWORDS,
        DuckDB | LakeCompute | MotherDuck => duckdb::TYPE_NAME_KEYWORDS,
        Trino => trino::TYPE_NAME_KEYWORDS,
        _ => &[],
    }
}

/// What an identifier names, as far as the caller knows.
///
/// Some keywords can be bare in one kind of name but not in another. For example,
/// DuckDB accepts a bare `map` as a function name, but not as a column name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentContext {
    /// The caller does not know what the identifier names, or it names a column,
    /// a table or another object.
    Unknown,
    /// The identifier names a type.
    Type,
    /// The identifier names a function.
    Func,
}

/// Returns the uppercase version of the given token if it is a keyword.
///
/// This function makes no string allocations and callers don't need to allocate
/// a new uppercase string for every token they want to check.
///
/// IMPORTANT: Being a "keyword" here means being present in the reserved,
/// strict non-reserved, function-name or type-name list of the given backend. But
/// NOT the non-reserved list. A token in any of these four lists cannot be a bare
/// column name everywhere, so callers that emit identifiers quote it.
///
/// `ctx` removes the keywords that can be bare in the given context:
///
/// - [`IdentContext::Type`]: a type-name keyword is not a keyword, even if it is
///   also a function-name keyword. DuckDB accepts `authorization` as a bare type
///   name.
/// - [`IdentContext::Func`]: a function-name keyword is not a keyword, even if it
///   is also a type-name keyword. DuckDB accepts `map(...)` as a function call.
/// - [`IdentContext::Unknown`]: nothing is removed.
///
/// Reserved and strict non-reserved keywords are keywords in every context.
pub fn is_keyword_ignore_ascii_case(
    token: &str,
    backend: AdapterType,
    ctx: IdentContext,
) -> Option<&'static str> {
    let in_list = |list| dbt_sql_keywords::is_keyword_ignore_ascii_case(token, list);
    in_list(reserved_keywords(backend))
        .or_else(|| in_list(strict_non_reserved_keywords(backend)))
        .or_else(|| {
            let bare_in_ctx = match ctx {
                IdentContext::Unknown => None,
                IdentContext::Type => in_list(type_name_keywords(backend)),
                IdentContext::Func => in_list(func_name_keywords(backend)),
            };
            if bare_in_ctx.is_some() {
                return None;
            }
            in_list(func_name_keywords(backend)).or_else(|| in_list(type_name_keywords(backend)))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_duckdb_func_and_type_name_keywords_are_keywords() {
        for backend in [
            AdapterType::DuckDB,
            AdapterType::LakeCompute,
            AdapterType::MotherDuck,
        ] {
            let is_kw = |token| is_keyword_ignore_ascii_case(token, backend, IdentContext::Unknown);
            // Function-name and type-name keywords: not bare column names.
            assert_eq!(is_kw("authorization"), Some("AUTHORIZATION"));
            assert_eq!(is_kw("Map"), Some("MAP"));
            assert_eq!(is_kw("TRY_CAST"), Some("TRY_CAST"));
            assert_eq!(is_kw("semi"), Some("SEMI"));
            // Bare column names in DuckDB stay unquoted.
            assert_eq!(is_kw("grouping"), None);
            assert_eq!(is_kw("header"), None);
            assert_eq!(is_kw("my_column"), None);
        }
        // Other backends have no function-name or type-name keywords.
        assert!(func_name_keywords(AdapterType::Snowflake).is_empty());
        assert!(type_name_keywords(AdapterType::Snowflake).is_empty());
    }

    #[test]
    fn test_duckdb_keywords_by_ident_context() {
        use IdentContext::*;
        let is_kw = |token, ctx| is_keyword_ignore_ascii_case(token, AdapterType::DuckDB, ctx);

        // In both lists: bare as a type name and as a function name.
        assert_eq!(is_kw("authorization", Unknown), Some("AUTHORIZATION"));
        assert_eq!(is_kw("authorization", Type), None);
        assert_eq!(is_kw("authorization", Func), None);

        // Only a function-name keyword.
        assert_eq!(is_kw("map", Type), Some("MAP"));
        assert_eq!(is_kw("map", Func), None);

        // Only a type-name keyword.
        assert_eq!(is_kw("try_cast", Type), None);
        assert_eq!(is_kw("try_cast", Func), Some("TRY_CAST"));

        // Reserved and strict non-reserved keywords stay keywords in every context.
        for ctx in [Unknown, Type, Func] {
            assert_eq!(is_kw("select", ctx), Some("SELECT"));
            assert_eq!(is_kw("left", ctx), Some("LEFT"));
            assert_eq!(is_kw("my_column", ctx), None);
        }
    }

    #[test]
    fn test_is_keyword_ignore_ascii_case() {
        fn is_kw(ident: &str) -> Option<&'static str> {
            is_keyword_ignore_ascii_case(ident, AdapterType::Bigquery, IdentContext::Unknown)
        }

        assert_eq!(is_kw("select"), Some("SELECT"));
        assert_eq!(is_kw("SeLeCt"), Some("SELECT"));
        assert_eq!(is_kw("SELECTED"), None);
        assert_eq!(is_kw("SEL"), None);
        assert_eq!(is_kw("ASELECT"), None);
        assert_eq!(is_kw("ZSELECT"), None);
        assert_eq!(is_kw("null"), Some("NULL"));
        assert_eq!(is_kw("NULLs"), Some("NULLS"));
        assert_eq!(is_kw("nulos"), None);
        for kw in dbt_sql_keywords::bigquery::RESERVED_KEYWORDS {
            assert_eq!(is_kw(kw), Some(*kw));
            assert_eq!(is_kw(kw.to_ascii_lowercase().as_str()), Some(*kw));
            let not_kw = format!("X{kw}");
            assert_eq!(is_kw(&not_kw), None);
            let not_kw = format!("{kw}X");
            assert_eq!(is_kw(&not_kw), None);
            let not_kw = format!("☃{kw}☃");
            assert_eq!(is_kw(&not_kw), None);
        }
    }
}
