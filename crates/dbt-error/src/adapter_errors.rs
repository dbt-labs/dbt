use std::future::Future;
use std::io::{self};
use std::pin::Pin;
use std::sync::Arc;
use std::{fmt, panic};

use minijinja::{Error as MinijinjaError, ErrorKind as MinijinjaErrorKind};

use dbt_cancel::Cancellable;
use dbt_proc_macros::DebugNoInline;

use super::{ErrorCode, types::FsError};

pub type AdapterResult<T> = Result<T, AdapterError>;

/// A pinned Future that produces a `Result<T, Cancellable<AdapterError>>`.
pub type AsyncAdapterResult<'a, T, E = AdapterError> =
    Pin<Box<dyn Future<Output = Result<T, Cancellable<E>>> + Send + 'a>>;

#[derive(DebugNoInline, Copy, Clone, Eq, PartialEq)]
pub enum AdapterErrorKind {
    /// Internal error
    Internal,
    /// SQL execution error
    SqlExecution,
    /// Configuration-related error
    Configuration,
    /// Authenrication error
    Authentication,
    /// Driver error (mostly ADBC)
    Driver,
    /// Data not found on remote
    NotFound,
    /// Arrow error
    Arrow,
    /// Unexpected result
    UnexpectedResult,
    /// Recorded replay data was missing or invalid
    ReplayDataInvalid,
    /// Recorded replay data missing for requested operation
    ReplayDataMissing,
    /// Replayed call's method name didn't match the next recorded event
    ReplayMethodMismatch,
    /// SQL output did not match expected (conformance/build diff)
    SqlMismatch,
    /// Unexpected Database Ref
    UnexpectedDbReference,
    /// Cancelled operation
    Cancelled,
    /// Unsupported type
    UnsupportedType,
    /// Input/Output error
    Io,
    /// JSON ser/deserialization error
    SerdeJSON,
    /// YAML ser/deserialization error
    SerdeYAML,
    /// Replay of an error
    Replay,
    /// Not supported
    NotSupported,
    /// Python models are not supported in replay mode
    PythonModelsNotSupportedInReplay,
}

impl fmt::Display for AdapterErrorKind {
    /// For a string representation of the error kind
    /// For a description/explanation, use [AdapterErrorKind::description]
    #[inline(never)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}",
            match self {
                AdapterErrorKind::Internal => "Internal Error",
                AdapterErrorKind::SqlExecution => "Sql Execution Error",
                AdapterErrorKind::Configuration => "Configuration Error",
                AdapterErrorKind::Driver => "Driver Error",
                AdapterErrorKind::NotFound => "Not Found",
                AdapterErrorKind::Authentication => "Authentication Error",
                AdapterErrorKind::Arrow => "Arrow Error",
                AdapterErrorKind::UnexpectedResult => "Unexpected Result",
                AdapterErrorKind::ReplayDataInvalid => "Replay Data Invalid",
                AdapterErrorKind::ReplayDataMissing => "Replay Data Missing",
                AdapterErrorKind::ReplayMethodMismatch => "Replay Method Mismatch",
                AdapterErrorKind::SqlMismatch => "SQL Mismatch",
                AdapterErrorKind::UnexpectedDbReference => "Unexpected Database Reference",
                AdapterErrorKind::Cancelled => "Cancelled",
                AdapterErrorKind::UnsupportedType => "Unsupported Type",
                AdapterErrorKind::Io => "IoError",
                AdapterErrorKind::SerdeJSON => "Serde JSON Error",
                AdapterErrorKind::SerdeYAML => "Serde YAML Error",
                AdapterErrorKind::Replay => "Replay Error",
                AdapterErrorKind::NotSupported => "Not Supported",
                AdapterErrorKind::PythonModelsNotSupportedInReplay =>
                    "Python Models Not Supported in Replay",
            }
        )
    }
}

impl From<AdapterErrorKind> for ErrorCode {
    fn from(val: AdapterErrorKind) -> Self {
        match val {
            AdapterErrorKind::Internal => ErrorCode::Unexpected,
            AdapterErrorKind::SqlExecution => ErrorCode::ExecutorFailed,
            AdapterErrorKind::Configuration => ErrorCode::InvalidConfig,
            AdapterErrorKind::Authentication => ErrorCode::DbAuthFailed,
            AdapterErrorKind::NotFound => ErrorCode::DbNotFound,
            AdapterErrorKind::Driver => ErrorCode::DbDriverFailed,
            AdapterErrorKind::Arrow => ErrorCode::ArrowError,
            AdapterErrorKind::UnexpectedResult => ErrorCode::ExecutorFailed,
            AdapterErrorKind::ReplayDataInvalid => ErrorCode::ReplayDataInvalid,
            AdapterErrorKind::ReplayDataMissing => ErrorCode::ReplayDataMissing,
            AdapterErrorKind::ReplayMethodMismatch => ErrorCode::ReplayDataInvalid,
            AdapterErrorKind::SqlMismatch => ErrorCode::SqlMismatch,
            // When DB is configured incorrectly, e.g. RA3
            AdapterErrorKind::UnexpectedDbReference => ErrorCode::InvalidConfig,
            AdapterErrorKind::Cancelled => ErrorCode::TaskCancelled,
            AdapterErrorKind::UnsupportedType => ErrorCode::InvalidType,
            AdapterErrorKind::Io => ErrorCode::IoError,
            AdapterErrorKind::SerdeJSON => ErrorCode::JsonInvalid,
            AdapterErrorKind::SerdeYAML => ErrorCode::YamlInvalid,
            AdapterErrorKind::NotSupported => ErrorCode::DbUnsupportedFeature,
            // Test framework related
            AdapterErrorKind::Replay => ErrorCode::Generic,
            AdapterErrorKind::PythonModelsNotSupportedInReplay => ErrorCode::NotSupported,
        }
    }
}

fn map_sqlstate_to_code(sqlstate: &str) -> Option<ErrorCode> {
    if sqlstate.len() < 2 {
        return None;
    }

    let class = sqlstate[0..2].to_ascii_uppercase();
    match class.as_str() {
        "08" => Some(ErrorCode::DbConnectionFailed),
        "28" => Some(ErrorCode::DbAuthFailed),
        "42" => Some(ErrorCode::DbSyntaxInvalid),
        "53" => Some(ErrorCode::DbResourceExceeded),
        "57" | "58" => Some(ErrorCode::DbUnavailable),
        "40" => Some(ErrorCode::DbTxnConflict),
        "0A" => Some(ErrorCode::DbUnsupportedFeature),
        "HY" => Some(ErrorCode::DbDriverFailed),
        _ => None,
    }
}

/// The error code for `sqlstate`, or `None` if it isn't a Bridge SQLSTATE.
///
/// Bridge owns the `R` subclass of classes `08`, `28`, `HY` and `XX`, so codes
/// are matched by that pattern and a code this version doesn't know still gets
/// its class's code. In class `08`, the last char says whether the call ran:
/// `6` it did not, `7` it may have.
fn bridge_error_code(sqlstate: &str) -> Option<ErrorCode> {
    let state = bridge_sqlstate(sqlstate.as_bytes())?;
    Some(match &state {
        b"08R01" => ErrorCode::BridgeUnavailable,
        [b'0', b'8', _, _, b'6'] => ErrorCode::BridgeSessionLost,
        [b'0', b'8', _, _, b'7'] => ErrorCode::BridgeOutcomeUnknown,
        [b'0', b'8', ..] => ErrorCode::DbConnectionFailed,
        b"HYR00" => ErrorCode::BridgeConfig,
        [b'H', b'Y', ..] => ErrorCode::DbDriverFailed,
        [b'2', b'8', ..] => ErrorCode::DbAuthFailed,
        // XXR
        _ => ErrorCode::BridgeInternal,
    })
}

/// `sqlstate` if it has the Bridge pattern. Bridge always sends upper case.
fn bridge_sqlstate(sqlstate: &[u8]) -> Option<[u8; 5]> {
    let state: [u8; 5] = sqlstate.try_into().ok()?;
    matches!(&state[..3], b"08R" | b"28R" | b"HYR" | b"XXR").then_some(state)
}

/// Whether `sqlstate` is a Bridge SQLSTATE. See [bridge_error_code].
///
/// Callers use this to skip warehouse-specific retries and rewrites: a Bridge
/// error says nothing about the warehouse login itself.
pub fn is_bridge_sqlstate(sqlstate: &[u8; 5]) -> bool {
    bridge_sqlstate(sqlstate).is_some()
}

/// Whether an error with this SQLSTATE and message was raised by Bridge rather
/// than the warehouse.
///
/// The SQLSTATE decides first. Some Bridge errors don't carry one: a local
/// cancel or deadline in the driver, and a failure read from a result stream,
/// which reaches Fusion wrapped in an Arrow error with SQLSTATE `00000`. They
/// all keep the driver's `[Bridge] ` prefix somewhere in the message, and a
/// warehouse error never has it.
pub fn is_bridge_error(sqlstate: &[u8; 5], message: &str) -> bool {
    is_bridge_sqlstate(sqlstate) || message.contains("[Bridge] ")
}

/// What the user can do about a Bridge error, when the message doesn't say.
fn bridge_action(sqlstate: &str) -> Option<&'static str> {
    match &bridge_sqlstate(sqlstate.as_bytes())? {
        b"08R00" | b"08R01" => None,
        [b'0', b'8', _, _, b'6'] => {
            Some("The connection was lost before this statement ran, so it did not run.")
        }
        [b'0', b'8', _, _, b'7'] => Some(
            "The connection was lost while this statement was running, so it may have run. \
Check the warehouse before rerunning.",
        ),
        [b'0', b'8', ..] => Some(
            "The connection failed, so this statement may have run. \
Check the warehouse before rerunning.",
        ),
        [b'2', b'8', ..] => {
            Some("Check that your dbt platform token is valid and can access this project.")
        }
        [b'X', b'X', ..] => Some(
            "This is a Bridge service error. If it persists, contact dbt Labs support \
and include the trace ID from the message, if there is one.",
        ),
        _ => None,
    }
}

/// Adapter error.
#[derive(Clone)]
pub struct AdapterError {
    kind: AdapterErrorKind,
    message: String,
    /// SQLSTATE code from database operations.
    ///
    /// Use [AdapterError::sqlstate()] to get the string representation.
    sqlstate: [u8; 5],
    /// Vendor-specific error code, if applicable.
    vendor_code: Option<i32>,
    /// Source of this error
    source: Option<Arc<dyn std::error::Error + Send + Sync>>,
    /// The SQL statement that was executing when this error was raised, if known.
    ///
    /// Not part of the rendered message; see [AdapterError::failed_sql()].
    failed_sql: Option<Arc<str>>,
}

impl fmt::Debug for AdapterError {
    #[inline(never)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdapterError")
            .field("kind", &self.kind)
            .field("message", &self.message)
            .field("sqlstate", &self.sqlstate)
            .field("vendor_code", &self.vendor_code)
            .field("source", &self.source)
            .field("failed_sql", &self.failed_sql)
            .finish()
    }
}

impl AdapterError {
    /// Create new error.
    pub fn new(kind: AdapterErrorKind, msg: impl Into<String>) -> Self {
        Self {
            kind,
            message: msg.into(),
            sqlstate: [b'0'; 5],
            vendor_code: None,
            source: None,
            failed_sql: None,
        }
    }

    /// Attaches another error as source to this error.
    pub fn with_source<E: std::error::Error + Send + Sync + 'static>(mut self, source: E) -> Self {
        self.source = Some(Arc::new(source));
        self
    }

    /// Records the SQL statement that was executing when this error was raised.
    ///
    /// The first statement recorded wins, so an error that passes through several
    /// execution layers keeps the statement closest to the failure.
    pub fn with_failed_sql(mut self, sql: &str) -> Self {
        if self.failed_sql.is_none() {
            self.failed_sql = Some(Arc::from(sql));
        }
        self
    }

    /// The SQL statement that was executing when this error was raised, if known.
    pub fn failed_sql(&self) -> Option<&Arc<str>> {
        self.failed_sql.as_ref()
    }

    pub fn new_with_sqlstate_and_vendor_code(
        kind: AdapterErrorKind,
        message: String,
        sqlstate: [u8; 5],
        vendor_code: Option<i32>,
    ) -> Self {
        AdapterError {
            kind,
            message,
            sqlstate,
            vendor_code,
            source: None,
            failed_sql: None,
        }
    }

    /// Create an AdapterError from a configuration message
    pub fn from_config(msg: impl Into<String>) -> Self {
        AdapterError::new(AdapterErrorKind::Configuration, msg)
    }

    pub fn kind(&self) -> AdapterErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        let stripped_message = if matches!(self.kind, AdapterErrorKind::Driver) {
            // Remove prefixes like "Unknown: " or "Internal: " which don't
            // add any informational value to the error message.
            self.message
                .strip_prefix("Unknown: ")
                .or_else(|| self.message.strip_prefix("Internal: "))
        } else {
            None
        };
        stripped_message.unwrap_or(&self.message)
    }

    /// Get SQLSTATE as an ASCII string.
    ///
    /// Error codes defined by the SQL standard and vendor implementations [1][2].
    ///
    /// [1] https://en.wikipedia.org/wiki/SQLSTATE
    /// [2] https://learn.microsoft.com/en-us/sql/odbc/reference/appendixes/appendix-a-odbc-error-codes
    pub fn sqlstate(&self) -> &str {
        // SQLSTATE is an ASCII string, so we can convert
        // it to a str without allocating a new string.
        let res = std::str::from_utf8(&self.sqlstate);
        debug_assert!(
            res.is_ok(),
            "SQLSTATE is not valid ASCII: {:?}",
            &self.sqlstate
        );
        res.unwrap_or("")
    }

    pub fn vendor_code(&self) -> Option<i32> {
        self.vendor_code
    }

    /// Whether Bridge raised this error. See [is_bridge_error].
    pub fn is_bridge(&self) -> bool {
        is_bridge_error(&self.sqlstate, &self.message)
    }
}

impl fmt::Display for AdapterError {
    #[inline(never)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = self.message();
        if message.is_empty() {
            write!(f, "{}", self.kind)?;
        } else {
            // Some error kinds do not have to be part of the message because the error
            // message is already descriptive enough and prefixed with context like
            // "[Snowflake] ...".
            match self.kind {
                AdapterErrorKind::Driver | AdapterErrorKind::NotFound => write!(f, "{message}")?,
                _ => write!(f, "{}: {message}", self.kind)?,
            }
        }
        // Driver errors should already contain SQL State and Vendor codes,
        // except Bridge ones: its driver leaves them out of the message.
        if !matches!(self.kind, AdapterErrorKind::Driver) || self.is_bridge() {
            let sqlstate: &str = self.sqlstate();
            // A driver error mapped to another kind (a missing table is `NotFound`) can
            // already name its SQLSTATE, as Databricks messages do.
            let in_message =
                self.vendor_code.is_none() && message.contains(&format!("SQLSTATE: {sqlstate}"));
            if (sqlstate != "00000" || self.vendor_code.is_some()) && !in_message {
                write!(f, " (SQLSTATE: {sqlstate}")?;
                if let Some(vendor_code) = self.vendor_code {
                    write!(f, ", Vendor code: {vendor_code}")?;
                }
                write!(f, ")")?;
            }
        }
        if let Some(action) = bridge_action(self.sqlstate()) {
            write!(f, "\n{action}")?;
        }
        // If we contain a Jinja source, we should try to grab the stack trace
        if let Some(jinja_err) = self
            .source
            .as_ref()
            .and_then(|e| e.downcast_ref::<MinijinjaError>())
        {
            let _ = jinja_err.stack_trace(f);
        }
        Ok(())
    }
}

impl std::error::Error for AdapterError {}

// Convert AdapterError to MinijinjaError to enable bridge to report
// errors easily
impl From<AdapterError> for MinijinjaError {
    fn from(err: AdapterError) -> Self {
        MinijinjaError::new(MinijinjaErrorKind::Execution, format!("{err}")).with_source(err)
    }
}

impl From<MinijinjaError> for AdapterError {
    fn from(err: MinijinjaError) -> Self {
        AdapterError::new(AdapterErrorKind::Configuration, err.to_string()).with_source(err)
    }
}

impl From<io::Error> for AdapterError {
    fn from(err: io::Error) -> Self {
        AdapterError::new(AdapterErrorKind::Io, err.to_string())
    }
}

impl From<parquet::errors::ParquetError> for AdapterError {
    fn from(err: parquet::errors::ParquetError) -> Self {
        AdapterError::new(AdapterErrorKind::Io, err.to_string())
    }
}

impl From<serde_json::Error> for AdapterError {
    fn from(err: serde_json::Error) -> Self {
        AdapterError::new(AdapterErrorKind::SerdeJSON, err.to_string())
    }
}

impl From<dbt_yaml::Error> for AdapterError {
    fn from(err: dbt_yaml::Error) -> Self {
        AdapterError::new(AdapterErrorKind::SerdeYAML, err.to_string())
    }
}

impl From<tokio::task::JoinError> for AdapterError {
    fn from(err: tokio::task::JoinError) -> Self {
        if err.is_cancelled() {
            AdapterError::new(AdapterErrorKind::Cancelled, "")
        } else if err.is_panic() {
            panic::resume_unwind(err.into_panic());
        } else {
            // as of today, this is unreachable, but we keep it for future-proofing
            AdapterError::new(AdapterErrorKind::Internal, err.to_string())
        }
    }
}

impl From<dbt_runtime::JoinError> for AdapterError {
    fn from(err: dbt_runtime::JoinError) -> Self {
        if err.is_cancelled() {
            AdapterError::new(AdapterErrorKind::Cancelled, "")
        } else if err.is_panic() {
            panic::resume_unwind(err.into_panic());
        } else {
            // as of today, this is unreachable, but we keep it for future-proofing
            AdapterError::new(AdapterErrorKind::Internal, err.to_string())
        }
    }
}

impl From<AdapterError> for Box<FsError> {
    fn from(err: AdapterError) -> Self {
        // NotFound and Authentication come from the driver's status, which is more specific
        // than the SQLSTATE class: class 42 is "Syntax Error or Access Rule Violation"
        // (https://docs.databricks.com/aws/en/error-messages/sqlstates), so it also covers
        // missing objects and privilege failures.
        //
        // Bridge SQLSTATEs win over both: the driver derives the status from
        // the gRPC code, so a lost session arrives as Unauthenticated.
        let bridge_code = bridge_error_code(err.sqlstate());
        let err_code = match (bridge_code, err.kind()) {
            (Some(code), _) => code,
            (None, AdapterErrorKind::NotFound | AdapterErrorKind::Authentication) => {
                err.kind().into()
            }
            (None, kind) => map_sqlstate_to_code(err.sqlstate()).unwrap_or_else(|| kind.into()),
        };
        let mut fs_err = FsError::new(err_code, format!("{err}"));
        fs_err.set_failed_sql(err.failed_sql().cloned());
        Box::new(fs_err)
    }
}

pub fn into_fs_error(err: Cancellable<AdapterError>) -> Box<FsError> {
    match err {
        Cancellable::Cancelled => {
            let e = FsError::new(
                ErrorCode::OperationCanceled,
                "Adapter operation was cancelled",
            );
            Box::new(e)
        }
        Cancellable::Error(err) => err.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code_for(kind: AdapterErrorKind, sqlstate: &str) -> ErrorCode {
        let bytes = sqlstate.as_bytes();
        assert_eq!(bytes.len(), 5, "SQLSTATE must be 5 bytes, got {sqlstate:?}");
        let mut state = [b'0'; 5];
        state.copy_from_slice(bytes);
        let err =
            AdapterError::new_with_sqlstate_and_vendor_code(kind, "boom".to_string(), state, None);
        Box::<FsError>::from(err).code
    }

    #[test]
    fn not_found_and_authentication_win_over_sqlstate_class() {
        assert_eq!(
            code_for(AdapterErrorKind::NotFound, "42P01"),
            ErrorCode::DbNotFound
        );
        assert_eq!(
            code_for(AdapterErrorKind::Authentication, "42501"),
            ErrorCode::DbAuthFailed
        );
        assert_eq!(
            code_for(AdapterErrorKind::NotFound, "28000"),
            ErrorCode::DbNotFound
        );
        assert_eq!(
            code_for(AdapterErrorKind::NotFound, "08006"),
            ErrorCode::DbNotFound
        );
        assert_eq!(
            code_for(AdapterErrorKind::Authentication, "08006"),
            ErrorCode::DbAuthFailed
        );
    }

    #[test]
    fn bridge_sqlstates_win_over_kind_and_class() {
        let cases = [
            ("08R00", ErrorCode::DbConnectionFailed),
            ("08R01", ErrorCode::BridgeUnavailable),
            ("08R06", ErrorCode::BridgeSessionLost),
            ("08R07", ErrorCode::BridgeOutcomeUnknown),
            ("28R00", ErrorCode::DbAuthFailed),
            ("HYR00", ErrorCode::BridgeConfig),
            ("HYR01", ErrorCode::DbDriverFailed),
            ("XXR00", ErrorCode::BridgeInternal),
            // Codes this version doesn't know take their class's treatment.
            ("08R16", ErrorCode::BridgeSessionLost),
            ("08R17", ErrorCode::BridgeOutcomeUnknown),
            ("08R12", ErrorCode::DbConnectionFailed),
            ("28R07", ErrorCode::DbAuthFailed),
            ("HYR09", ErrorCode::DbDriverFailed),
            ("XXR05", ErrorCode::BridgeInternal),
        ];
        for (sqlstate, code) in cases {
            for kind in [
                AdapterErrorKind::Driver,
                AdapterErrorKind::Authentication,
                AdapterErrorKind::NotFound,
            ] {
                assert_eq!(code_for(kind, sqlstate), code, "{kind:?} {sqlstate}");
            }
        }
    }

    #[test]
    fn unknown_r_subclass_is_bridge() {
        let err = AdapterError::new_with_sqlstate_and_vendor_code(
            AdapterErrorKind::NotFound,
            "boom".to_string(),
            *b"08R99",
            None,
        );
        assert!(err.is_bridge());
        assert_eq!(
            code_for(AdapterErrorKind::NotFound, "08R99"),
            ErrorCode::DbConnectionFailed
        );
        // Other subclasses and classes are not Bridge.
        for sqlstate in [b"08P01", b"08006", b"42R01", b"HY000"] {
            assert!(!is_bridge_sqlstate(sqlstate));
        }
        assert_eq!(
            code_for(AdapterErrorKind::NotFound, "42R01"),
            ErrorCode::DbNotFound
        );
    }

    #[test]
    fn bridge_prefix_marks_errors_without_a_bridge_sqlstate() {
        let err = |kind, message: &str| {
            AdapterError::new_with_sqlstate_and_vendor_code(
                kind,
                message.to_string(),
                *b"00000",
                None,
            )
        };
        let stream = err(
            AdapterErrorKind::Driver,
            "C Data interface error: [Bridge] the result stream ended early; it may have run",
        );
        assert!(stream.is_bridge());
        let deadline = err(
            AdapterErrorKind::Driver,
            "[Bridge] the query did not finish before the deadline; it may have run",
        );
        assert!(deadline.is_bridge());
        assert_eq!(
            Box::<FsError>::from(deadline).code,
            ErrorCode::DbDriverFailed
        );
        let cancel = err(
            AdapterErrorKind::Cancelled,
            "[Bridge] handshake was cancelled",
        );
        assert!(cancel.is_bridge());
        assert_eq!(Box::<FsError>::from(cancel).code, ErrorCode::TaskCancelled);

        assert!(!err(AdapterErrorKind::Driver, "[Snowflake] 390114 (08001)").is_bridge());
        let warehouse = AdapterError::new_with_sqlstate_and_vendor_code(
            AdapterErrorKind::Driver,
            "server closed the connection unexpectedly".to_string(),
            *b"08006",
            None,
        );
        assert!(!warehouse.is_bridge());
    }

    #[test]
    fn bridge_error_code_follows_the_rule() {
        let cases = [
            ("08R01", Some(ErrorCode::BridgeUnavailable)),
            ("08R06", Some(ErrorCode::BridgeSessionLost)),
            ("08R16", Some(ErrorCode::BridgeSessionLost)),
            ("08R07", Some(ErrorCode::BridgeOutcomeUnknown)),
            ("08R17", Some(ErrorCode::BridgeOutcomeUnknown)),
            ("08R00", Some(ErrorCode::DbConnectionFailed)),
            ("08R18", Some(ErrorCode::DbConnectionFailed)),
            ("HYR00", Some(ErrorCode::BridgeConfig)),
            ("HYR09", Some(ErrorCode::DbDriverFailed)),
            ("28R07", Some(ErrorCode::DbAuthFailed)),
            ("XXR05", Some(ErrorCode::BridgeInternal)),
            ("08P01", None),
            ("08R0", None),
            ("", None),
        ];
        for (sqlstate, expected) in cases {
            assert_eq!(bridge_error_code(sqlstate), expected, "{sqlstate}");
        }
    }

    #[test]
    fn bridge_display_shows_sqlstate_and_action() {
        let display = |sqlstate: &[u8; 5]| {
            AdapterError::new_with_sqlstate_and_vendor_code(
                AdapterErrorKind::Driver,
                "[Bridge] session not found".to_string(),
                *sqlstate,
                None,
            )
            .to_string()
        };
        assert_eq!(
            display(b"08R06"),
            "[Bridge] session not found (SQLSTATE: 08R06)\n\
The connection was lost before this statement ran, so it did not run."
        );
        assert!(display(b"08R07").ends_with("Check the warehouse before rerunning."));
        assert_eq!(
            display(b"08R01"),
            "[Bridge] session not found (SQLSTATE: 08R01)"
        );
        assert_eq!(
            display(b"08R16"),
            "[Bridge] session not found (SQLSTATE: 08R16)\n\
The connection was lost before this statement ran, so it did not run."
        );
        assert!(display(b"08R17").ends_with(
            "while this statement was running, so it may have run. \
Check the warehouse before rerunning."
        ));
        assert_eq!(
            display(b"08R12"),
            "[Bridge] session not found (SQLSTATE: 08R12)\n\
The connection failed, so this statement may have run. \
Check the warehouse before rerunning."
        );
        assert_eq!(
            display(b"08R00"),
            "[Bridge] session not found (SQLSTATE: 08R00)"
        );
        assert_eq!(
            display(b"HYR09"),
            "[Bridge] session not found (SQLSTATE: HYR09)"
        );
        assert_eq!(
            display(b"28R00"),
            "[Bridge] session not found (SQLSTATE: 28R00)\n\
Check that your dbt platform token is valid and can access this project."
        );
        assert!(
            display(b"XXR05").ends_with("include the trace ID from the message, if there is one.")
        );
        // Warehouse driver errors already carry the SQLSTATE in their message.
        let warehouse = AdapterError::new_with_sqlstate_and_vendor_code(
            AdapterErrorKind::Driver,
            "server closed the connection (SQLSTATE 08006)".to_string(),
            *b"08006",
            None,
        );
        assert_eq!(
            warehouse.to_string(),
            "server closed the connection (SQLSTATE 08006)"
        );
    }

    #[test]
    fn other_kinds_still_use_sqlstate_class() {
        assert_eq!(
            code_for(AdapterErrorKind::Driver, "42601"),
            ErrorCode::DbSyntaxInvalid
        );
        assert_eq!(
            code_for(AdapterErrorKind::Driver, "99999"),
            ErrorCode::DbDriverFailed
        );
    }

    #[test]
    fn failed_sql_is_kept_but_not_rendered() {
        let err = AdapterError::new(AdapterErrorKind::Driver, "boom");
        assert!(err.failed_sql().is_none());
        let rendered = err.to_string();

        // The first statement recorded wins: it is the one closest to the failure.
        let err = err.with_failed_sql("select 1").with_failed_sql("select 2");
        assert_eq!(err.failed_sql().map(|sql| sql.as_ref()), Some("select 1"));
        assert_eq!(err.to_string(), rendered);

        let fs_err = Box::<FsError>::from(err);
        assert_eq!(fs_err.failed_sql(), Some("select 1"));
        assert_eq!(fs_err.to_string(), rendered);
    }

    #[test]
    fn sqlstate_suffix_is_not_repeated() {
        let display = |msg: &str, vendor_code| {
            AdapterError::new_with_sqlstate_and_vendor_code(
                AdapterErrorKind::NotFound,
                msg.to_string(),
                *b"42P01",
                vendor_code,
            )
            .to_string()
        };
        let named = "[TABLE_OR_VIEW_NOT_FOUND] The table cannot be found. SQLSTATE: 42P01";
        assert_eq!(display(named, None), named);
        assert_eq!(
            display("table not found", None),
            "table not found (SQLSTATE: 42P01)"
        );
        assert_eq!(
            display(named, Some(2003)),
            format!("{named} (SQLSTATE: 42P01, Vendor code: 2003)")
        );
    }
}
