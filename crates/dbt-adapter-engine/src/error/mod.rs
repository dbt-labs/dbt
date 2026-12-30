use adbc_core::error::Error as AdbcError;
use adbc_core::options::OptionDatabase;
use arrow_schema::ArrowError;

use dbt_adapter_core::AdapterType;
use dbt_adbc::Database;
use dbt_auth::{AdapterConfig, AuthError, AuthMethod};

pub use dbt_common::error::{
    AdapterError, AdapterErrorKind, AdapterResult, AsyncAdapterResult, Cancellable, into_fs_error,
    is_bridge_error, is_bridge_sqlstate,
};

use crate::AUTH_METHOD_OPTION;

/// Convert [AuthError] to [AdapterError].
///
/// Use with `.map_err(auth_error_to_adapter_error)` where needed.
pub fn auth_error_to_adapter_error(err: AuthError) -> AdapterError {
    match err {
        AuthError::Adbc(adbc_err) => adbc_error_to_adapter_error(adbc_err),
        AuthError::Config(msg) => AdapterError::from_config(msg),
        AuthError::JSON(json_err) => json_err.into(),
        AuthError::YAML(yaml_err) => yaml_err.into(),
        AuthError::Io(io_err) => io_err.into(),
    }
}

/// Convert [ArrowError] to [AdapterError].
///
/// Use with `.map_err(arrow_error_to_adapter_error)` where needed.
pub fn arrow_error_to_adapter_error(err: ArrowError) -> AdapterError {
    AdapterError::new(AdapterErrorKind::Arrow, err.to_string())
}

const BIGQUERY_STORAGE_API_ERROR_MESSAGE: &str = "There was a problem connecting to the BigQuery Storage API.\n\ndbt v2 requires the BigQuery Read Session User role to connect to BigQuery. See https://docs.getdbt.com/docs/platform/connect-data-platform/connect-bigquery?version=2.0&name=Fusion#required-permissions to make sure you have all the required permissions to use BigQuery with v2.";

/// Convert [adbc_core::error::Error] to [AdapterError]
/// This will also chain the given error to the [AdapterError]
pub fn adbc_error_to_adapter_error(err: adbc_core::error::Error) -> AdapterError {
    let sqlstate = adbc_sqlstate(&err);
    // This special vendor code is used to indicate that the error information
    // lives in the `private_data` field and not in the vendor_code.
    const ADBC_ERROR_VENDOR_CODE_PRIVATE_DATA: i32 = -2147483648;
    // XXX: should 0 become Some(0) instead of None?
    let vendor_code = if [0, -1, ADBC_ERROR_VENDOR_CODE_PRIVATE_DATA].contains(&err.vendor_code) {
        None
    } else {
        Some(err.vendor_code)
    };

    if err
        .message
        .contains("Storage API is not available for query")
    {
        return AdapterError::new_with_sqlstate_and_vendor_code(
            AdapterErrorKind::Driver,
            BIGQUERY_STORAGE_API_ERROR_MESSAGE.to_string(),
            sqlstate,
            vendor_code,
        );
    }

    let kind = match err.status {
        adbc_core::error::Status::Cancelled => AdapterErrorKind::Cancelled,
        // The Bridge driver derives the status from the gRPC code, so a lost
        // session arrives as Unauthenticated. The SQLSTATE says what happened.
        _ if is_bridge_sqlstate(&sqlstate) => AdapterErrorKind::Driver,
        adbc_core::error::Status::Unauthenticated => AdapterErrorKind::Authentication,
        adbc_core::error::Status::Unauthorized => AdapterErrorKind::Authentication,
        adbc_core::error::Status::NotFound => AdapterErrorKind::NotFound,
        _ => AdapterErrorKind::Driver,
    };

    AdapterError::new_with_sqlstate_and_vendor_code(kind, err.message, sqlstate, vendor_code)
}

/// SQLSTATE of `err` as ASCII bytes, `00000` when unset.
fn adbc_sqlstate(err: &adbc_core::error::Error) -> [u8; 5] {
    // Transmute SQLSTATE to unsigned bytes. It was mistake to make this i8
    // in ADBC core [1].
    //
    // `err.sqlstate` is `[i8; 5]` with adbc_core's default features but
    // `[u8; 5]` without them, so under `--no-default-features` this transmute
    // is a no-op; allow the lint rather than diverge the two feature configs.
    //
    // [1] https://github.com/apache/arrow-adbc/pull/1725#discussion_r1567531539
    #[allow(clippy::useless_transmute)]
    let unsigned: [u8; 5] = unsafe { std::mem::transmute(err.sqlstate) };
    if unsigned[0] == 0 {
        // If the string is full of '\0' bytes, we set it to "00000" (b'0' is 48).
        [b'0'; 5]
    } else {
        unsigned
    }
}

/// Whether Bridge raised `err`. See [is_bridge_error].
pub fn is_bridge_adbc_error(err: &adbc_core::error::Error) -> bool {
    is_bridge_error(&adbc_sqlstate(err), &err.message)
}

/// Enrich connection errors with adapter-specific hints where possible.
///
/// `database` is the database that failed to open the connection.
pub fn enrich_connection_error(
    adapter_type: AdapterType,
    mut err: adbc_core::error::Error,
    database: &dyn Database,
    config: &AdapterConfig,
) -> AdbcError {
    use AdapterType::*;
    if is_bridge_adbc_error(&err) {
        return err;
    }
    // `None` if the engine that created the database did not set the option.
    let _auth_method = database
        .get_option_string(OptionDatabase::Other(AUTH_METHOD_OPTION.to_owned()))
        .ok()
        .and_then(|method| AuthMethod::parse(&method));
    let alt_message = match adapter_type {
        Snowflake => {
            // If `err` looks like a Snowflake HTTP 403 connection failure, replace
            // its message with one that hints at a misconfigured account identifier.
            // Other errors are returned unchanged.
            //
            // We key off HTTP 403 in the error message because that is the specific
            // status Snowflake returns when the account subdomain is not recognized.
            // The Go ADBC driver does not expose a dedicated vendor code for this
            // case (the error arrives as a raw HTTP failure, not a typed
            // SnowflakeError), so substring matching on the status code is the most
            // reliable signal available.
            //
            // A Bridge 403 comes from the gateway, not from the Snowflake account.
            if err.message.contains(": 403") {
                let account_display = config
                    .get_string("account")
                    .map(|a| format!("'{a}'"))
                    .unwrap_or_else(|| "<unknown>".to_string());
                let message = format!(
                    "Could not connect to Snowflake. One possible cause is an incorrect \
account identifier ({account_display}).\n\n\
If the 'account' field in your profile is wrong, the value should be \
in the format '<orgname>-<account_name>' (e.g. 'myorg-myaccount') and \
must not include '.snowflakecomputing.com'.\n\n\
You can find your account identifier in Snowsight under \
Admin > Accounts, or by running:\n  \
SELECT CURRENT_ORGANIZATION_NAME() || '-' || CURRENT_ACCOUNT_NAME()\n\n\
See: https://docs.snowflake.com/en/user-guide/admin-account-identifier#requirements-for-account-identifiers",
                );
                Some(message)
            } else {
                None
            }
        }
        _ => None,
    };

    match alt_message {
        Some(mut message) => {
            message += "\n\nOriginal error: ";
            message += &err.message;
            err.message = message;
            err
        }
        None => err,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adbc_core::error::{Result as AdbcResult, Status};
    use adbc_core::options::{InfoCode, OptionConnection, OptionValue};
    use arrow_array::Array;
    use dbt_adbc::Connection;
    use dbt_adbc::database::DatabaseInfo;
    use std::sync::Arc;

    /// A database that opens no connections. Every string option is its auth method.
    struct StubDatabase(AuthMethod);

    fn unsupported<T>() -> AdbcResult<T> {
        Err(AdbcError::with_message_and_status(
            "StubDatabase",
            Status::NotImplemented,
        ))
    }

    impl DatabaseInfo for StubDatabase {
        fn get_info(&mut self, _: InfoCode) -> AdbcResult<Arc<dyn Array>> {
            unsupported()
        }
    }

    impl Database for StubDatabase {
        fn new_connection(&self) -> AdbcResult<Box<dyn Connection>> {
            unsupported()
        }

        fn new_connection_with_opts(
            &self,
            _: Vec<(OptionConnection, OptionValue)>,
        ) -> AdbcResult<Box<dyn Connection>> {
            unsupported()
        }

        fn set_option(&mut self, _: OptionDatabase, _: OptionValue) -> AdbcResult<()> {
            unsupported()
        }

        fn get_option_string(&self, _: OptionDatabase) -> AdbcResult<String> {
            Ok(self.0.as_str().to_owned())
        }

        fn get_option_bytes(&self, _: OptionDatabase) -> AdbcResult<Vec<u8>> {
            unsupported()
        }

        fn get_option_int(&self, _: OptionDatabase) -> AdbcResult<i64> {
            unsupported()
        }

        fn get_option_double(&self, _: OptionDatabase) -> AdbcResult<f64> {
            unsupported()
        }

        fn clone_box(&self) -> Box<dyn Database> {
            Box::new(StubDatabase(self.0))
        }
    }

    fn with_sqlstate(status: Status, sqlstate: &[u8; 5]) -> AdbcError {
        let mut err = AdbcError::with_message_and_status("[Bridge] session not found", status);
        err.sqlstate = sqlstate.map(|b| b as _);
        err
    }

    #[test]
    fn bridge_sqlstate_ignores_adbc_status_for_kind() {
        for status in [Status::Unauthenticated, Status::NotFound, Status::IO] {
            let err = adbc_error_to_adapter_error(with_sqlstate(status, b"08R06"));
            assert_eq!(err.kind(), AdapterErrorKind::Driver);
            assert_eq!(err.sqlstate(), "08R06");
            for sqlstate in [b"08R16", b"28R07", b"XXR05"] {
                let err = adbc_error_to_adapter_error(with_sqlstate(status, sqlstate));
                assert_eq!(err.kind(), AdapterErrorKind::Driver);
            }
        }
    }

    #[test]
    fn bridge_prefix_without_sqlstate_is_bridge() {
        let cancel = AdbcError::with_message_and_status(
            "[Bridge] handshake was cancelled",
            Status::Cancelled,
        );
        assert!(is_bridge_adbc_error(&cancel));
        assert_eq!(
            adbc_error_to_adapter_error(cancel).kind(),
            AdapterErrorKind::Cancelled
        );
        let deadline = AdbcError::with_message_and_status(
            "[Bridge] the query did not finish before the deadline; it may have run",
            Status::Timeout,
        );
        assert!(is_bridge_adbc_error(&deadline));
        assert_eq!(
            adbc_error_to_adapter_error(deadline).kind(),
            AdapterErrorKind::Driver
        );
        let stream = AdbcError::from(ArrowError::CDataInterface(
            "[Bridge] the result stream ended early; it may have run".to_string(),
        ));
        assert!(is_bridge_adbc_error(&stream), "{}", stream.message);
        assert!(!is_bridge_adbc_error(&AdbcError::with_message_and_status(
            "[Snowflake] 390114 (08001): Authentication token has expired.",
            Status::IO,
        )));
    }

    #[test]
    fn storage_api_rewrite_keeps_sqlstate_and_vendor_code() {
        let mut err = AdbcError::with_message_and_status(
            "Storage API is not available for query",
            Status::Unauthorized,
        );
        err.sqlstate = b"42501".map(|b| b as _);
        err.vendor_code = 403;
        let err = adbc_error_to_adapter_error(err);
        assert_eq!(err.kind(), AdapterErrorKind::Driver);
        assert_eq!(err.message(), BIGQUERY_STORAGE_API_ERROR_MESSAGE);
        assert_eq!(err.sqlstate(), "42501");
        assert_eq!(err.vendor_code(), Some(403));
    }

    #[test]
    fn other_sqlstates_keep_status_derived_kind() {
        let err = adbc_error_to_adapter_error(with_sqlstate(Status::Unauthenticated, b"28000"));
        assert_eq!(err.kind(), AdapterErrorKind::Authentication);
        let err = adbc_error_to_adapter_error(with_sqlstate(Status::NotFound, b"08P01"));
        assert_eq!(err.kind(), AdapterErrorKind::NotFound);
    }

    #[test]
    fn snowflake_403_hint_keeps_sqlstate_and_vendor_code() {
        let mut err = AdbcError::with_message_and_status(
            "[Snowflake] 261000 (08001): 403 Forbidden: 403",
            Status::IO,
        );
        err.sqlstate = b"08001".map(|b| b as _);
        err.vendor_code = 261000;
        let config = AdapterConfig::new(dbt_yaml::from_str("account: myorg-myaccount").unwrap());
        let err = enrich_connection_error(
            AdapterType::Snowflake,
            err,
            &StubDatabase(AuthMethod::Password),
            &config,
        );
        let err = adbc_error_to_adapter_error(err);
        assert!(err.message().contains("'myorg-myaccount'"), "{err}");
        assert!(
            err.message().contains("Original error: [Snowflake]"),
            "{err}"
        );
        assert_eq!(err.sqlstate(), "08001");
        assert_eq!(err.vendor_code(), Some(261000));
    }
}
