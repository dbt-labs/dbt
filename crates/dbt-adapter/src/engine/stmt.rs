use std::sync::{Arc, LazyLock};

use adbc_core::options::OptionValue;
use arrow::array::RecordBatch;
use dbt_adapter_core::AdapterType;
use dbt_adapter_engine::record_batch::{RecordBatchExt, RenamedColumn};
use dbt_adbc::QueryCtx;
use dbt_adbc::salesforce::DATA_TRANSFORM_RUN_TIMEOUT;
use dbt_agate::AgateTable;
use dbt_common::ErrorCode;
use dbt_common::cancellation::CancellationToken;
use dbt_common::tracing::dbt_emit::emit_warn_log_message;
use minijinja::State;

use crate::AdapterResult;
use crate::connection::{
    ConnectionGuard, clear_open_transaction, open_transaction, set_open_transaction,
};
use crate::engine::{AdapterEngine, Options, execute_query_with_retry};
use crate::query_ctx::node_id_from_state;
use crate::record_batch::jsonify_column;
use crate::response::AdapterResponse;
use dbt_adapter_engine::error::{AdapterError, AdapterErrorKind};

use AdapterType::*;

/// One `execute` call: the SQL, the connection it runs on, and how to run it.
///
/// Build it with [`Stmt::new`] and the setters, then call [`Stmt::run`].
pub(crate) struct Stmt<'a, 's, 'e, 'g> {
    engine: Arc<dyn AdapterEngine>,
    state: Option<&'a State<'s, 'e>>,
    conn: &'a mut ConnectionGuard<'g>,
    ctx: &'a QueryCtx,
    sql: &'a str,
    auto_begin: bool,
    fetch: bool,
    options: Options,
    adapter_options: Options,
    manages_transactions: bool,
}

impl<'a, 's, 'e, 'g> Stmt<'a, 's, 'e, 'g> {
    pub(crate) fn new(
        engine: Arc<dyn AdapterEngine>,
        state: Option<&'a State<'s, 'e>>,
        conn: &'a mut ConnectionGuard<'g>,
        ctx: &'a QueryCtx,
        sql: &'a str,
    ) -> Self {
        Self {
            engine,
            state,
            conn,
            ctx,
            sql,
            auto_begin: false,
            fetch: false,
            options: Options::default(),
            adapter_options: Options::default(),
            manages_transactions: false,
        }
    }

    pub(crate) fn auto_begin(mut self, auto_begin: bool) -> Self {
        self.auto_begin = auto_begin;
        self
    }

    pub(crate) fn fetch(mut self, fetch: bool) -> Self {
        self.fetch = fetch;
        self
    }

    /// Statement options from the caller.
    pub(crate) fn options(mut self, options: Options) -> Self {
        self.options = options;
        self
    }

    /// Statement options the adapter sets for every call. They are applied after
    /// [`Stmt::options`].
    pub(crate) fn adapter_options(mut self, options: Options) -> Self {
        self.adapter_options = options;
        self
    }

    /// Whether to wrap the statements in a server transaction, like dbt-redshift.
    pub(crate) fn manages_transactions(mut self, manages_transactions: bool) -> Self {
        self.manages_transactions = manages_transactions;
        self
    }

    pub(crate) fn run(
        mut self,
        token: CancellationToken,
    ) -> AdapterResult<(AdapterResponse, AgateTable)> {
        let result = self.run_statements(&token);
        if let Err(err) = &result {
            let bridge = self.engine.get_config().use_remote_credentials();
            self.conn
                .discard_on_lost_session(self.engine.adapter_type(), bridge, err);
        }
        result
    }

    fn exec(
        &mut self,
        sql: &str,
        fetch: bool,
        token: &CancellationToken,
    ) -> AdapterResult<RecordBatch> {
        execute_query_with_retry(
            Arc::clone(&self.engine),
            self.state,
            self.conn.as_mut(),
            self.ctx,
            sql,
            /* retry_limit = */ 1,
            &self.options,
            fetch,
            token.clone(),
        )
    }

    fn run_statements(
        &mut self,
        token: &CancellationToken,
    ) -> AdapterResult<(AdapterResponse, AgateTable)> {
        let engine = Arc::clone(&self.engine);
        let splitter = engine.splitter();
        let adapter_type = engine.adapter_type();
        let sql = self.sql;
        let all_stmts = match adapter_type {
            // BigQuery, DuckDB, and lake compute support multi-statement execution.
            //
            // BigQuery: https://cloud.google.com/bigquery/docs/reference/standard-sql/procedural-language
            //
            // DuckDB: temp tables are connection-scoped; batching CREATE TEMP + DML in one
            // execute() call avoids the need for cross-call connection caching.
            //
            // Lake compute: also supports batching
            //
            // ClickHouse and MotherDuck: the script is not split on the client side.
            // - CH: server rejects multi-statement requests. dbt-clickhouse 1.x sends
            //   every SQL string as one statement.
            // - MD: the ADBC driver splits the script itself, using the connection's
            //   backslash-escape setting. The client-side splitter lexes `\'` as an escape,
            //   which DuckDB does not.
            Bigquery | DuckDB | LakeCompute | ClickHouse | MotherDuck => vec![sql],
            _ => splitter.split(sql, adapter_type),
        };
        // Filter out empty and comment-only statements.
        let statements = all_stmts
            .into_iter()
            .filter(|stmt| !splitter.is_empty(stmt, adapter_type))
            .collect::<Vec<_>>();
        if statements.is_empty() {
            return Ok((AdapterResponse::default(), AgateTable::default()));
        }

        let adapter_options = std::mem::take(&mut self.adapter_options);
        self.options.extend(adapter_options);

        // Configure warehouse specific options
        #[allow(clippy::single_match)]
        match adapter_type {
            Salesforce => {
                if let Some(timeout) = engine.config("data_transform_run_timeout") {
                    let timeout = timeout.parse::<i64>().map_err(|e| {
                        AdapterError::new(
                            AdapterErrorKind::Configuration,
                            format!("data_transform_run_timeout must be an integer string: {e}",),
                        )
                    })?;
                    self.options.push((
                        DATA_TRANSFORM_RUN_TIMEOUT.to_string(),
                        OptionValue::Int(timeout),
                    ));
                }
            }
            _ => {}
        }

        let mut response_batch = None;
        let mut transaction_open = false;
        let manages_transactions = self.manages_transactions;
        let node_id = self.state.and_then(node_id_from_state);
        if manages_transactions && let Some(owner) = open_transaction() {
            if owner.is_some() && node_id.is_some() && owner != node_id {
                // shortcut: a node that never called `adapter.commit()` is rolled back when the
                // next node reaches this connection, not when it finishes; revisit if that
                // holds locks too long.
                if let Err(err) = self.exec("rollback", false, token) {
                    self.conn.discard_conn_on_drop();
                    return Err(err);
                }
                clear_open_transaction();
            } else {
                transaction_open = true;
            }
        }
        for sql in statements {
            // dbt-redshift opens a transaction before the first statement that asks for one
            // (`auto_begin`) and `adapter.commit()` ends it.
            if manages_transactions
                && self.auto_begin
                && !transaction_open
                && transaction_boundary(sql).is_none()
            {
                self.exec("begin", false, token)?;
                transaction_open = true;
                set_open_transaction(node_id.clone());
            }
            match self.exec(sql, self.fetch, token) {
                Ok(batch) => {
                    let boundary = transaction_boundary(sql);
                    match boundary {
                        Some(TransactionBoundary::Begin) => {
                            transaction_open = true;
                            if manages_transactions {
                                set_open_transaction(node_id.clone());
                            }
                        }
                        Some(TransactionBoundary::Commit | TransactionBoundary::Rollback) => {
                            transaction_open = false;
                            if manages_transactions {
                                clear_open_transaction();
                            }
                        }
                        None => {}
                    }
                    // `begin` and `commit` carry no result, so they must not replace the
                    // result of the statement they wrap. `rollback` undoes the preceding
                    // statements, so it does replace the response.
                    if !matches!(
                        boundary,
                        Some(TransactionBoundary::Begin | TransactionBoundary::Commit)
                    ) || response_batch.is_none()
                    {
                        response_batch = Some(batch);
                    }
                }
                Err(err) => {
                    if transaction_open {
                        // The warehouse answered with an error, so the session is idle and its
                        // transaction is aborted. Roll it back and keep the connection, as
                        // dbt-adapters does (`rollback_if_open` in its exception handler):
                        // closing it would also drop the session's state.
                        if manages_transactions
                            && is_server_error(&err)
                            && self.exec("rollback", false, token).is_ok()
                        {
                            clear_open_transaction();
                            return Err(with_create_or_alter_hint(adapter_type, sql, err));
                        }
                        // Any other failure (a cancelled or abandoned request, a lost
                        // connection, or a failed rollback): the driver may have given up on a
                        // request the warehouse is still running, so the session's transaction
                        // state is unknown. Retire the connection (closing its session) instead
                        // of recycling it.
                        self.conn.discard_conn_on_drop();
                        return Err(AdapterError::new_with_sqlstate_and_vendor_code(
                            err.kind(),
                            format!(
                                "{} (the open transaction was left uncommitted and its \
                                 connection was closed)",
                                err.message()
                            ),
                            err.sqlstate().as_bytes().try_into().unwrap_or([b'0'; 5]),
                            err.vendor_code(),
                        ));
                    }
                    return Err(with_create_or_alter_hint(adapter_type, sql, err));
                }
            }
        }

        let response_batch = response_batch.expect("response_batch should never be None");
        let response = AdapterResponse::from_record_batch(&response_batch, adapter_type)
            .with_connection_info(adapter_type, engine.as_ref());

        // Deduplicate column names to match dbt-core's behavior, which renames
        // duplicate columns to `col_2`, `col_3`, etc.
        // BigQuery is the exception to this deduping
        let response_batch = match adapter_type {
            Bigquery => response_batch,
            _ => response_batch.disambiguate_column_names(Some(warn_duplicate_columns(node_id))),
        };

        // Keep native query values when the display uses JSON strings.
        let table = match adapter_type {
            Databricks => {
                let original = Arc::new(response_batch);
                let display = original
                    .as_ref()
                    .clone()
                    .jsonify_nested_columns(jsonify_column);
                AgateTable::from_record_batch_impl(Arc::new(display), Some(original), None)
            }
            _ => AgateTable::from_record_batch(Arc::new(response_batch)),
        };

        Ok((response, table))
    }
}

fn warn_duplicate_columns(node_id: Option<String>) -> impl FnOnce(&[RenamedColumn<'_>]) {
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
enum TransactionBoundary {
    Begin,
    Commit,
    Rollback,
}

/// Whether the warehouse itself rejected the statement, so the session is idle and usable.
/// The driver reports that as a `Driver` error with a SQLSTATE. A cancelled request (SQLSTATE
/// 57014) or an error without a SQLSTATE, such as a dropped connection, leaves the session in an
/// unknown state.
fn is_server_error(err: &AdapterError) -> bool {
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

fn transaction_boundary(sql: &str) -> Option<TransactionBoundary> {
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
fn with_create_or_alter_hint(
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
