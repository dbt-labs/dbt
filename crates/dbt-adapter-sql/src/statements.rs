use dbt_adapter_core::AdapterType;

use crate::tokenizer::{Token, Tokenizer};

pub fn clean_sql(sql: &str, adapter_type: AdapterType) -> String {
    use AdapterType::*;
    match adapter_type {
        Databricks => {
            let sql = sql.trim();
            sql.strip_suffix(';').unwrap_or(sql).to_string()
        }
        Postgres | Snowflake | Bigquery | Redshift | Salesforce | Spark | DuckDB | LakeCompute
        | Fabric | ClickHouse | Exasol | Starburst | Athena | Trino | Datafusion | Dremio
        | Oracle | MotherDuck | SingleStore => sql.to_string(),
    }
}

fn trim_leading_sql_comments(mut sql: &str) -> &str {
    loop {
        let trimmed = sql.trim_start_matches(char::is_whitespace);
        if let Some(rest) = trimmed.strip_prefix("--") {
            match rest.split_once('\n') {
                Some((_, rest)) => {
                    sql = rest;
                    continue;
                }
                None => return "",
            }
        }
        if let Some(rest) = trimmed.strip_prefix("/*") {
            match rest.split_once("*/") {
                Some((_, rest)) => {
                    sql = rest;
                    continue;
                }
                None => return "",
            }
        }
        return trimmed;
    }
}

/// Return true when a CTE's main statement is a SELECT with no data-modifying CTE
fn is_read_only_cte_sql(sql: &str, _adapter_type: AdapterType) -> bool {
    let mut tokenizer = Tokenizer::new_skipping_comments(sql);
    let Some(Token::Word(first)) = tokenizer.next() else {
        return false;
    };
    if !first.eq_ignore_ascii_case("WITH") {
        return false;
    }
    let mut token = tokenizer.next();
    if matches!(&token, Some(Token::Word(word)) if word.eq_ignore_ascii_case("RECURSIVE")) {
        token = tokenizer.next();
    }
    loop {
        // Each CTE is `name [(column, ...)] AS (body)`.
        if !matches!(token, Some(Token::Word(_))) {
            return false;
        }
        token = tokenizer.next();
        if matches!(token, Some(Token::LParen)) {
            loop {
                match tokenizer.next() {
                    Some(Token::RParen) => break,
                    Some(Token::Word(_) | Token::Comma) => {}
                    _ => return false,
                }
            }
            token = tokenizer.next();
        }
        if !matches!(&token, Some(Token::Word(word)) if word.eq_ignore_ascii_case("AS"))
            || !matches!(tokenizer.next(), Some(Token::LParen))
        {
            return false;
        }
        token = tokenizer.next();
        // A body that starts with a nested WITH can end in DML (Postgres), so
        // it stays a write too.
        if matches!(&token, Some(Token::Word(word)) if ["INSERT", "UPDATE", "DELETE", "MERGE", "WITH"].iter().any(|keyword| word.eq_ignore_ascii_case(keyword)))
        {
            return false;
        }

        // The first body token is already read. Count it too, for example the
        // `(` in `as ((select 1) union all (select 2))`.
        let mut depth = 1usize;
        loop {
            let Some(current) = token else {
                return false;
            };
            token = tokenizer.next();
            match current {
                Token::LParen => depth += 1,
                Token::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
        match token {
            Some(Token::Comma) => token = tokenizer.next(),
            Some(Token::Word(word)) => return word.eq_ignore_ascii_case("SELECT"),
            _ => return false,
        }
    }
}

const CLICKHOUSE_READ_KEYWORDS: [&str; 10] = [
    "SELECT", "WITH", "SHOW", "DESCRIBE", "DESC", "EXPLAIN", "EXISTS", "CHECK", "WATCH", "KILL",
];

// NOTE: I (@serramatutu) manually validated on 2026-09-08 that statements beginning with each
// of the following keywords don't return any rows themselves.
const BIGQUERY_UPDATE_KEYWORDS: [&str; 14] = [
    "INSERT", "UPDATE", "DELETE", "MERGE", "TRUNCATE", "CREATE", "ALTER", "DROP", "UNDROP",
    "GRANT", "REVOKE", "EXPORT", "LOAD", "ASSERT",
];

/// Detect whether `sql` is an UPDATE statement
///
/// One important thing to note is that this is only based on the first keyword in a query.
/// If that query is a SCRIPT or contains multiple statements, then this could accidentally
/// classify something as an update.
pub fn is_update_statement(sql: &str, adapter_type: AdapterType) -> bool {
    let sql = trim_leading_sql_comments(sql);
    let mut tokenizer = Tokenizer::new(sql);
    let Some(Token::Word(first_keyword)) = tokenizer.next() else {
        return false;
    };

    match adapter_type {
        AdapterType::ClickHouse => !CLICKHOUSE_READ_KEYWORDS
            .iter()
            .any(|keyword| keyword.eq_ignore_ascii_case(first_keyword)),
        AdapterType::Bigquery => BIGQUERY_UPDATE_KEYWORDS
            .iter()
            .any(|keyword| keyword.eq_ignore_ascii_case(first_keyword)),
        AdapterType::Snowflake
        | AdapterType::Databricks
        | AdapterType::Redshift
        | AdapterType::Postgres
        | AdapterType::Salesforce
        | AdapterType::Spark
        | AdapterType::DuckDB
        | AdapterType::Fabric
        | AdapterType::Exasol
        | AdapterType::Starburst
        | AdapterType::Athena
        | AdapterType::Trino
        | AdapterType::Datafusion
        | AdapterType::Dremio
        | AdapterType::Oracle
        | AdapterType::LakeCompute
        | AdapterType::MotherDuck
        | AdapterType::SingleStore => false,
    }
}

/// Returns true if the SQL string is read-only and cannot mutate DB state, include CTEs
pub fn is_readonly_statement(sql: &str, adapter_type: AdapterType) -> bool {
    // Only check the first 8 chars to keep this O(1) for non-CTE SQL.
    let prefix: String = sql
        .trim()
        .chars()
        .take(8)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if prefix.starts_with("WITH") {
        return !["\\", "$", "//", "'''", "\"\"\""]
            .iter()
            .any(|syntax| sql.contains(syntax))
            && is_read_only_cte_sql(sql, adapter_type);
    }
    prefix.starts_with("SELECT")
        || prefix.starts_with("SHOW")
        || prefix.starts_with("EXPLAIN")
        || prefix.starts_with("DESCRIBE")
}

#[cfg(test)]
mod tests {
    use super::{clean_sql, is_readonly_statement, is_update_statement};
    use dbt_adapter_core::AdapterType;

    #[test]
    fn clean_sql_applies_adapter_specific_normalization() {
        assert_eq!(
            clean_sql(" select 1; ", AdapterType::Databricks),
            "select 1"
        );
        assert_eq!(
            clean_sql("select 1;;", AdapterType::Databricks),
            "select 1;"
        );
        assert_eq!(clean_sql(" select 1; ", AdapterType::DuckDB), " select 1; ");
    }

    #[test]
    fn bigquery_dml_and_ddl_are_updates() {
        for sql in [
            "INSERT INTO `proj`.`ds`.`target` (id) VALUES (1)",
            "/* metadata */\ninsert into `proj`.`ds`.`target` values (1)",
            "UPDATE t SET x = 1 WHERE true",
            "DELETE FROM t WHERE true",
            "MERGE t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET x = 1",
            "TRUNCATE TABLE t",
            "CREATE TABLE t AS SELECT 1 AS x",
            "ALTER TABLE t SET OPTIONS (labels = [('a','b')])",
            "DROP TABLE t",
            "UNDROP TABLE t",
            "GRANT `roles/bigquery.dataViewer` ON SCHEMA ds TO 'user:a@b.com'",
            "REVOKE `roles/bigquery.dataViewer` ON SCHEMA ds FROM 'user:a@b.com'",
            "EXPORT DATA OPTIONS (uri = 'gs://bucket/*.csv') AS SELECT 1",
            "LOAD DATA INTO t FROM FILES (uris = ['gs://bucket/f.csv'])",
            "ASSERT (SELECT COUNT(*) FROM t) > 0",
        ] {
            assert!(
                is_update_statement(sql, AdapterType::Bigquery),
                "expected update statement: {sql}"
            );
        }
    }

    #[test]
    fn update_detection_with_comments() {
        let sql = "-- c\nUPDATE t SET a = 1";
        assert!(is_update_statement(sql, AdapterType::Bigquery));
        assert!(!is_update_statement(sql, AdapterType::Snowflake));
        // The default tokenizer does not split a word at `--`.
        assert!(!is_update_statement(
            "UPDATE-- c\nt SET a = 1",
            AdapterType::Bigquery
        ));
    }

    #[test]
    fn bigquery_procedural_statements_are_not_updates() {
        for sql in [
            "DECLARE cutoff DATE DEFAULT CURRENT_DATE()",
            "SET cutoff = CURRENT_DATE()",
            "IF true THEN SELECT 1; END IF",
            "CASE WHEN true THEN SELECT 1; END CASE",
            "LOOP BREAK; END LOOP",
            "WHILE true DO BREAK; END WHILE",
            "REPEAT SET x = 1; UNTIL true END REPEAT",
            "FOR row IN (SELECT 1 AS x) DO BREAK; END FOR",
            "BREAK",
            "LEAVE",
            "CONTINUE",
            "ITERATE",
            "BEGIN SELECT 1; END",
            "END",
            "RETURN",
            "RAISE USING MESSAGE = 'boom'",
            "COMMIT TRANSACTION",
            "ROLLBACK TRANSACTION",
        ] {
            assert!(
                !is_update_statement(sql, AdapterType::Bigquery),
                "expected update statement: {sql}"
            );
        }
    }

    #[test]
    fn bigquery_queries_are_not_updates() {
        for sql in [
            "SELECT 1",
            "/* comment */\nSELECT table_name FROM `proj`.`ds`.INFORMATION_SCHEMA.TABLES",
            "-- comment\nselect 1",
            "WITH cte AS (SELECT 1 AS x) SELECT * FROM cte",
            "FROM `proj`.`ds`.`target` |> SELECT id",
            "(SELECT 1) UNION ALL (SELECT 2)",
            "EXECUTE IMMEDIATE 'SELECT 1'",
            "CALL ds.my_proc()",
        ] {
            assert!(
                !is_update_statement(sql, AdapterType::Bigquery),
                "expected query, not update statement: {sql}"
            );
        }
    }

    #[test]
    fn bigquery_unrecognized_input_is_not_an_update() {
        assert!(!is_update_statement("VACUUM t", AdapterType::Bigquery));
        assert!(!is_update_statement("", AdapterType::Bigquery));
        assert!(!is_update_statement("/* dbt */", AdapterType::Bigquery));
    }

    #[test]
    fn clickhouse_reads_are_not_updates() {
        for sql in [
            "/* dbt */\nSELECT 1",
            "SHOW TABLES",
            "DESC TABLE foo",
            "DESCRIBE TABLE foo",
            "WATCH live_view",
            "KILL QUERY WHERE query_id = 'abc'",
        ] {
            assert!(
                !is_update_statement(sql, AdapterType::ClickHouse),
                "expected read statement: {sql}"
            );
        }
    }

    #[test]
    fn clickhouse_writes_are_updates() {
        for sql in [
            "/* dbt */\nCREATE TABLE foo (id Int32)",
            "-- dbt\nINSERT INTO foo VALUES (1)",
            "ALTER TABLE foo DELETE WHERE id = 1",
            "DROP TABLE foo",
        ] {
            assert!(
                is_update_statement(sql, AdapterType::ClickHouse),
                "expected update statement: {sql}"
            );
        }
    }

    #[test]
    fn other_adapters_never_report_update_statements() {
        for adapter_type in [
            AdapterType::Snowflake,
            AdapterType::Databricks,
            AdapterType::Postgres,
            AdapterType::DuckDB,
            AdapterType::MotherDuck,
        ] {
            assert!(!is_update_statement(
                "CREATE TABLE foo (id int)",
                adapter_type
            ));
            assert!(!is_update_statement(
                "INSERT INTO t VALUES (1)",
                adapter_type
            ));
        }
    }

    #[test]
    fn test_read_only_sql_classifies_ctes_and_plain_select() {
        for sql in [
            "select * from tables",
            "select 'C:\\' as p",
            "with tables as (select * from information_schema.tables) select * from tables",
            " WITH tables as (select 1) select * from tables",
            "with a as ((select 1) union all (select 2)) select * from a",
            "with a as (/* ) */ select 1 -- )\n), b as (select 2) select * from a, b",
            "with tables as (select * from information_schema.tables where (table_schema = 'x) as')), columns as (select column_name from information_schema.columns where table_schema = 'x' and column_name = 'as)') select * from tables join columns using (table_schema)",
            "with recursive numbers (n) as (select 1 union all select n + 1 from numbers where n < 2) select * from numbers",
            "with cte(\"as\") as (select 'as)' as \"as\") select \"as\" from cte",
        ] {
            assert!(is_readonly_statement(sql, AdapterType::Snowflake), "{sql}");
        }

        for sql in [
            "with rows_to_delete as (select id from t) delete from t where id in (select id from rows_to_delete)",
            "with rows_to_insert as (select 1 as id) insert into t select id from rows_to_insert",
            "with rows_to_update as (select id from t) update t set x = 1",
            "with rows_to_merge as (select id from s) merge into t using rows_to_merge on t.id = rows_to_merge.id when matched then update set x = 1",
            "with deleted as (delete from t returning *) select count(*) from deleted",
            "create table t as with rows as (select 1) select * from rows",
            "with a as ((select 1) union all (select 2)) delete from t",
            // A nested WITH body can end in DML, so any nested WITH body is a write.
            "with d as (with x as (select 1) delete from t where id in (select * from x) returning *) select * from d",
            "with d as (with x as (select 1) insert into t select * from x returning *) select * from d",
            "with d as (with x as (select 1) select * from x) select * from d",
            // A CTE needs AS after its name and optional column list.
            "with t (select 1) insert into x with u as (select 2) select * from u",
            "with t as materialized (select 1) select * from t",
            // The tokenizer does not know these strings or comments, so it would see a SELECT.
            "with a as (select 'x\\' ) select 1 --') delete from t",
            "with a as (select $$ ) select 1 $$) delete from t",
            "with a as (select $q$ ) select 1 $q$) delete from t",
            "with a as (select 1 // ) select 1\n) delete from t",
            "with a as (select '''it's ) select 1 --''') delete from t",
            // Leading comments are not trimmed.
            "/* c */ select 1",
            "-- c\nshow parameters",
            "/* catalog probe */ with tables as (select 1) select * from tables",
        ] {
            assert!(!is_readonly_statement(sql, AdapterType::Snowflake), "{sql}");
        }
    }
}
