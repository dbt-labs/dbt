use std::sync::LazyLock;

use dbt_adapter_core::AdapterType;
use dbt_adapter_engine::record_batch::RenamedColumn;
use dbt_common::ErrorCode;
use dbt_common::tracing::dbt_emit::emit_warn_log_message;

use crate::errors::{AdapterError, AdapterErrorKind};

use AdapterType::*;

pub(crate) fn warn_duplicate_columns(node_id: Option<String>) -> impl FnOnce(&[RenamedColumn<'_>]) {
    use std::fmt::Write;

    move |renamed: &[RenamedColumn<'_>]| {
        let mut msg = match &node_id {
            Some(id) => format!(
                "Query for node '{}' returned duplicate column names. \
                 Columns were renamed to ensure uniqueness: ",
                id
            ),
            None => "Query returned duplicate column names. \
                     Columns were renamed to ensure uniqueness: "
                .to_string(),
        };

        for (i, r) in renamed.iter().enumerate() {
            if i > 0 {
                msg.push_str(", ");
            }
            write!(msg, "'{}' -> '{}'", r.original, r.renamed).unwrap();
        }

        emit_warn_log_message(ErrorCode::DuplicateColumns, msg);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TransactionBoundary {
    Begin,
    Commit,
    Rollback,
}

/// Whether the warehouse itself rejected the statement, so the session is idle and usable.
/// The driver reports that as a `Driver` error with a SQLSTATE. A cancelled request (SQLSTATE
/// 57014) or an error without a SQLSTATE, such as a dropped connection, leaves the session in an
/// unknown state.
pub(crate) fn is_server_error(err: &AdapterError) -> bool {
    err.kind() == AdapterErrorKind::Driver && err.sqlstate() != "00000"
}

fn strip_leading_comments(mut sql: &str) -> &str {
    loop {
        sql = sql.trim_start();
        if let Some(rest) = sql.strip_prefix("--") {
            sql = match rest.find('\n') {
                Some(i) => &rest[i + 1..],
                None => return "",
            };
        } else if let Some(rest) = sql.strip_prefix("/*") {
            sql = match rest.find("*/") {
                Some(i) => &rest[i + 2..],
                None => return "",
            };
        } else {
            return sql;
        }
    }
}

pub(crate) fn transaction_boundary(sql: &str) -> Option<TransactionBoundary> {
    let sql = strip_leading_comments(sql)
        .trim_end()
        .trim_end_matches(';')
        .trim_end()
        .to_ascii_lowercase();
    let mut words = sql.split_whitespace();
    match (words.next()?, words.next()) {
        ("begin", None | Some("transaction" | "work" | "name"))
        | ("start", Some("transaction")) => Some(TransactionBoundary::Begin),
        ("commit", _) => Some(TransactionBoundary::Commit),
        ("rollback", _) => Some(TransactionBoundary::Rollback),
        _ => None,
    }
}

/// Appended to a failed Snowflake `CREATE OR ALTER`: it declares the whole desired end state in
/// place, and Snowflake rejects the ones it cannot apply (column reorders, type narrowing, a
/// changed `transient` setting, ...). `CREATE OR REPLACE` always can.
const CREATE_OR_ALTER_FAILURE_HINT: &str = "Hint: this statement was a CREATE OR ALTER, which cannot apply every change in place. \
     If the error above is a change CREATE OR ALTER does not support, re-run with `--full-refresh` \
     to rebuild the object with CREATE OR REPLACE.";

/// Whether `sql` is a (Snowflake) `CREATE OR ALTER` statement, ignoring leading comments.
fn is_create_or_alter(sql: &str) -> bool {
    static CREATE_OR_ALTER: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?is)^\s*(?:(?:/\*.*?\*/|--[^\n]*)\s*)*create\s+or\s+alter\b")
            .expect("valid regex")
    });
    CREATE_OR_ALTER.is_match(sql)
}

/// Adds [`CREATE_OR_ALTER_FAILURE_HINT`] to a database error raised by a Snowflake `CREATE OR ALTER`.
///
/// Only errors whose own text names `CREATE OR ALTER` get the hint, so a failure that has nothing
/// to do with the statement form (permissions, a suspended warehouse, a dropped connection)
/// is passed through unchanged.
pub(crate) fn with_create_or_alter_hint(
    adapter_type: AdapterType,
    sql: &str,
    err: AdapterError,
) -> AdapterError {
    if adapter_type != Snowflake || err.kind() != AdapterErrorKind::Driver {
        return err;
    }
    if !is_create_or_alter(sql) {
        return err;
    }
    if !err
        .message()
        .to_ascii_lowercase()
        .contains("create or alter")
    {
        return err;
    }
    AdapterError::new_with_sqlstate_and_vendor_code(
        err.kind(),
        format!("{}\n{CREATE_OR_ALTER_FAILURE_HINT}", err.message()),
        err.sqlstate().as_bytes().try_into().unwrap_or([b'0'; 5]),
        err.vendor_code(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn driver_error(message: &str) -> AdapterError {
        AdapterError::new_with_sqlstate_and_vendor_code(
            AdapterErrorKind::Driver,
            message.to_string(),
            *b"22000",
            Some(2108),
        )
    }

    #[test]
    fn is_create_or_alter_matches_the_statement_header_only() {
        let cases = [
            ("create or alter dynamic table t as (select 1)", true),
            ("  CREATE   OR\n ALTER TABLE t (id int)", true),
            (
                "/* {\"app\": \"dbt\"} */ -- note\ncreate or alter table t (id int)",
                true,
            ),
            ("create or replace dynamic table t as (select 1)", false),
            ("create dynamic table t as (select 1)", false),
            ("select 'create or alter' from t -- create or alter", false),
        ];
        for (sql, expected) in cases {
            assert_eq!(is_create_or_alter(sql), expected, "for {sql:?}");
        }
    }

    const CREATE_OR_ALTER_SQL: &str = "create or alter dynamic table t as (select 1)";

    /// Whether the hint was added to `err` for a `sql` statement run on `adapter_type`.
    fn gets_hint(adapter_type: AdapterType, sql: &str, err: AdapterError) -> bool {
        with_create_or_alter_hint(adapter_type, sql, err)
            .message()
            .contains("--full-refresh")
    }

    #[test]
    fn create_or_alter_failure_gets_a_full_refresh_hint() {
        let msg = "[Snowflake] 002108 (22000): CREATE OR ALTER execution failed.";
        let hinted = with_create_or_alter_hint(Snowflake, CREATE_OR_ALTER_SQL, driver_error(msg));
        assert!(hinted.message().starts_with(msg) && hinted.message().contains("--full-refresh"));
        let code = (hinted.kind(), hinted.sqlstate(), hinted.vendor_code());
        assert_eq!(code, (AdapterErrorKind::Driver, "22000", Some(2108)));
    }

    #[test]
    fn unrelated_failures_are_not_given_the_hint() {
        let named = "[Snowflake] CREATE OR ALTER execution failed";
        // The error says nothing about CREATE OR ALTER: permissions, warehouse, network, ...
        let permission = driver_error("[Snowflake] 003001 (42501): Insufficient privileges");
        assert!(!gets_hint(Snowflake, CREATE_OR_ALTER_SQL, permission));
        // Not a CREATE OR ALTER statement, even if the error text mentions it.
        let replace = "create or replace dynamic table t as (select 1)";
        assert!(!gets_hint(Snowflake, replace, driver_error(named)));
        // Not Snowflake.
        assert!(!gets_hint(
            Postgres,
            CREATE_OR_ALTER_SQL,
            driver_error(named)
        ));
        // Not a driver (database) error.
        let config = AdapterError::new(AdapterErrorKind::Configuration, "CREATE OR ALTER");
        assert!(!gets_hint(Snowflake, CREATE_OR_ALTER_SQL, config));
    }

    #[test]
    fn is_server_error_needs_a_sqlstate_that_is_not_a_connection_failure() {
        let err = |kind, sqlstate: &[u8; 5]| {
            AdapterError::new_with_sqlstate_and_vendor_code(
                kind,
                "boom".to_string(),
                *sqlstate,
                None,
            )
        };
        // The warehouse rejected the statement: the session is idle and can be rolled back.
        assert!(is_server_error(&err(AdapterErrorKind::Driver, b"22012")));
        // A cancelled request, or an error without a SQLSTATE, leaves the session in an unknown
        // state.
        assert!(!is_server_error(&err(
            AdapterErrorKind::Cancelled,
            b"57014"
        )));
        assert!(!is_server_error(&err(AdapterErrorKind::Driver, b"00000")));
    }

    #[test]
    fn transaction_boundary_recognises_explicit_transaction_statements() {
        use TransactionBoundary::{Begin, Commit, Rollback};
        let cases = [
            ("begin", Some(Begin)),
            (" BEGIN;", Some(Begin)),
            ("begin transaction", Some(Begin)),
            ("begin work", Some(Begin)),
            ("begin name t1", Some(Begin)),
            ("start transaction", Some(Begin)),
            ("commit", Some(Commit)),
            ("COMMIT;", Some(Commit)),
            ("/* Foo Bar */ COMMIT;", Some(Commit)),
            ("-- comment\n/* block */ BEGIN;", Some(Begin)),
            ("-- comment\nrollback work", Some(Rollback)),
            ("rollback work", Some(Rollback)),
            ("begin\n  select 1;\nend", None),
            ("select 'begin'", None),
            ("insert into t select 1", None),
        ];
        for (sql, expected) in cases {
            assert_eq!(
                transaction_boundary(sql),
                expected,
                "unexpected classification for {sql:?}"
            );
        }
    }
}
