use super::*;

use strum::IntoEnumIterator;

use dbt_frontend_common::Dialect;

use crate::SUPPORTED_DIALECTS;

#[test]
fn test_sql_split_statements() {
    // Test basic splitting - no filtering happens
    assert_eq!(do_sql_split_statements("", None), Vec::<&str>::new());
    assert_eq!(
        do_sql_split_statements("SELECT 1; SELECT 2; SELECT 3;", None),
        vec!["SELECT 1", " SELECT 2", " SELECT 3"]
    );

    // Empty statements are NOT filtered
    assert_eq!(do_sql_split_statements(";;;", None), vec!["", "", ""]);

    // Comments are NOT filtered (filtering happens in adapter layer)
    assert_eq!(
        do_sql_split_statements("select 1; /* end comment */", None),
        vec!["select 1", " /* end comment */"]
    );
    assert_eq!(
        do_sql_split_statements("select 1; -- line comment", None),
        vec!["select 1", " -- line comment"]
    );

    // Statements with embedded comments are kept as-is
    assert_eq!(
        do_sql_split_statements("/* before */ select 1 /* after */", None),
        vec!["/* before */ select 1 /* after */"]
    );
}

fn is_empty(sql: &str, dialect: Dialect) -> bool {
    let dialect = if SUPPORTED_DIALECTS.contains(&dialect) {
        dialect
    } else {
        Dialect::Trino
    };
    is_empty_or_comment_only(sql, dialect)
}

#[test]
fn test_snowflake_terminal_flow_statement() {
    assert_eq!(
        snowflake_terminal_flow_statement("SHOW TABLES"),
        "SHOW TABLES"
    );
    assert_eq!(
        snowflake_terminal_flow_statement(
            "SHOW TABLES ->> SELECT 'first' ->> SELECT \"name\" FROM $1"
        ),
        " SELECT \"name\" FROM $1"
    );
    assert_eq!(
        snowflake_terminal_flow_statement(
            "SHOW TABLES LIKE '->>' /* ->> SELECT */ ->> SELECT $$->>$$, \"->>\" FROM $1"
        ),
        " SELECT $$->>$$, \"->>\" FROM $1"
    );
    assert_eq!(
        snowflake_terminal_flow_statement("SHOW TABLES LIKE 'café' ->> SELECT \"naïve\" FROM $1"),
        " SELECT \"naïve\" FROM $1"
    );
}

#[test]
fn test_is_empty_or_comment_only() {
    // Test the comment detection helper function across all dialects
    for dialect in Dialect::iter() {
        // These should be considered empty/comment-only
        assert!(is_empty("", dialect));
        assert!(is_empty("   ", dialect));
        assert!(is_empty("/* comment */", dialect));
        assert!(is_empty("-- line comment", dialect));
        assert!(is_empty("  /* comment */  ", dialect));
        assert!(is_empty("  -- comment  ", dialect));
        assert!(is_empty("/* comment */ -- line comment", dialect));
        assert!(is_empty("/* multi\nline\ncomment */", dialect));

        // These should NOT be considered empty - SQL with comments should be preserved
        assert!(!is_empty("select 1", dialect));
        assert!(!is_empty("select /* comment */ 1", dialect));
        assert!(!is_empty("select 1 -- comment", dialect));
        assert!(!is_empty("/* comment */ select 1", dialect));

        // Additional critical cases that should NOT be filtered
        assert!(!is_empty("/* before */ select 1 /* after */", dialect));
        assert!(!is_empty("-- comment\nselect 1", dialect));
        assert!(!is_empty("select 1; select 2", dialect));
        assert!(!is_empty("/* comment */\nselect 1\n-- trailing", dialect));
    }
}

#[test]
fn test_databricks_compound_statement_is_not_split() {
    // SQL scripting compound statement with an exit handler, as used by
    // dbt clone fallbacks. The whole block is a single statement.
    let sql = "begin
        declare exit handler for column_masks_table_clone_source_not_supported
        begin
            create or replace table t as select * from src;
        end;

        create or replace table t shallow clone src;
    end";
    assert_eq!(
        do_sql_split_statements(sql, Some(Dialect::Databricks)),
        vec![sql]
    );

    // Trailing semicolon after the block and following statements still split.
    assert_eq!(
        do_sql_split_statements(
            "begin select 1; select 2; end; select 3",
            Some(Dialect::Databricks)
        ),
        vec!["begin select 1; select 2; end", " select 3"]
    );
}

#[test]
fn test_databricks_compound_statement_nested_constructs() {
    // `CASE ... END` expressions, `IF ... END IF` and `CASE ... END CASE`
    // inside a block must not end the block early.
    let sql = "begin
        declare x int default 0;
        set x = case when 1 = 1 then 1 else 2 end;
        if x = 1 then select 1; end if;
        case x when 1 then select 2; end case;
        while x < 3 do set x = x + 1; end while;
    end";
    assert_eq!(
        do_sql_split_statements(sql, Some(Dialect::Databricks)),
        vec![sql]
    );
}

#[test]
fn test_databricks_begin_not_followed_by_block_still_splits() {
    // A transaction-style `BEGIN` is not a compound statement.
    assert_eq!(
        do_sql_split_statements("begin; select 1; commit", Some(Dialect::Databricks)),
        vec!["begin", " select 1", " commit"]
    );
    assert_eq!(
        do_sql_split_statements(
            "begin transaction; select 1; commit",
            Some(Dialect::Databricks)
        ),
        vec!["begin transaction", " select 1", " commit"]
    );
    assert_eq!(
        do_sql_split_statements("begin work; select 1; commit", Some(Dialect::Databricks)),
        vec!["begin work", " select 1", " commit"]
    );
}

#[test]
fn test_databricks_labelled_block_is_not_recognised() {
    // Pins the current behavior (known gap): a labelled block still splits at
    // its inner semicolons.
    assert_eq!(
        do_sql_split_statements(
            "lbl: begin select 1; select 2; end lbl",
            Some(Dialect::Databricks)
        ),
        vec!["lbl: begin select 1", " select 2", " end lbl"]
    );
}

#[test]
fn test_databricks_unclosed_block_falls_back_to_plain_splitting() {
    assert_eq!(
        do_sql_split_statements("begin select 1; select 2", Some(Dialect::Databricks)),
        vec!["begin select 1", " select 2"]
    );
    assert_eq!(
        do_sql_split_statements(
            "select 0; begin select 1; select 2; select 3",
            Some(Dialect::Databricks)
        ),
        vec!["select 0", " begin select 1", " select 2", " select 3"]
    );
}

#[test]
fn test_databricks_compound_statement_edge_cases() {
    // Comments and whitespace before `BEGIN`.
    assert_eq!(
        do_sql_split_statements(
            "/* c */ -- x\n  begin select 1; select 2; end; select 3",
            Some(Dialect::Databricks)
        ),
        vec!["/* c */ -- x\n  begin select 1; select 2; end", " select 3"]
    );
    // `IF(...)` as a function is not an `IF ... END IF` block.
    assert_eq!(
        do_sql_split_statements(
            "begin select if(a, 1, 2); select 2; end; select 3",
            Some(Dialect::Databricks)
        ),
        vec!["begin select if(a, 1, 2); select 2; end", " select 3"]
    );
    // A nested block followed by `;` does not end the outer block.
    assert_eq!(
        do_sql_split_statements(
            "begin begin select 1; end; select 2; end; select 3",
            Some(Dialect::Databricks)
        ),
        vec!["begin begin select 1; end; select 2; end", " select 3"]
    );
}

#[test]
fn test_compound_statement_only_applies_to_databricks() {
    // Other dialects keep the plain semicolon behavior.
    assert_eq!(
        do_sql_split_statements("begin select 1; select 2; end", Some(Dialect::Snowflake)),
        vec!["begin select 1", " select 2", " end"]
    );
}

#[test]
fn test_databricks_keywords_inside_identifiers_and_strings_are_ignored() {
    // `begin_date` is not `BEGIN`, and a quoted 'begin' is not a keyword.
    assert_eq!(
        do_sql_split_statements(
            "select begin_date, end_date from t; select 'begin'; select 2",
            Some(Dialect::Databricks)
        ),
        vec![
            "select begin_date, end_date from t",
            " select 'begin'",
            " select 2"
        ]
    );
}

#[test]
fn test_databricks_keywords_inside_comments_and_quoted_identifiers_are_ignored() {
    // Keywords in comments are not seen; they are not on the default channel.
    assert_eq!(
        do_sql_split_statements(
            "select 1 /* begin */; -- begin\nselect 2",
            Some(Dialect::Databricks)
        ),
        vec!["select 1 /* begin */", " -- begin\nselect 2"]
    );
    // An `end` in a comment, backticks or double quotes inside a block must
    // not close it, or the block would split at the next inner semicolon.
    for inner in ["/* end */", "select `end` from t", "select \"end\""] {
        let sql = format!("begin select 1; {inner}; select 2; end; select 3");
        assert_eq!(
            do_sql_split_statements(&sql, Some(Dialect::Databricks)),
            vec![sql.trim_end_matches("; select 3"), " select 3"],
            "inner = {inner}"
        );
    }
}

#[test]
#[ignore = "MaskedInputStream::get_text panics when a token ends with a multi-byte character"]
fn test_jinja_sql_find_statement_spans_non_ascii() {
    for input in ["select café; select 1", "select 1; select ß"] {
        assert_eq!(
            jinja_sql_find_statement_spans(input, None),
            sql_find_statement_spans(input, None),
            "{input:?}"
        );
    }
}
