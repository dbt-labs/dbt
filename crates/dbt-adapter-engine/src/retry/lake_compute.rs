use adbc_core::error::Status;

// Vendor codes of the LakeCompute ADBC driver (`adbc_driver_dbt/src/core/vendor_code.rs`).
//
// They are part of the driver's interface and are never renumbered.
// Its README ("Errors and retries") says which are worth retrying.

/// The caller is at its concurrency or rate limit (HTTP 429). Nothing was started.
const API_TOO_MANY_REQUESTS: i32 = 4200;
/// The API was unreachable. The request was never sent.
const API_UNREACHABLE: i32 = 5000;
/// The connection failed after the request was, or may have been, sent.
const API_CONNECTION_LOST: i32 = 5003;
/// The API, or a token endpoint, could not take the request right now (HTTP 503
/// or 408). Nothing was started.
const API_UNAVAILABLE: i32 = 5004;
/// A gateway in front of the API, or of a token endpoint, failed (HTTP 502 or 504).
const API_GATEWAY_ERROR: i32 = 5005;
/// The bucket was unreachable.
const STORAGE_UNREACHABLE: i32 = 5205;
/// A response body of the bucket could not be read to the end.
const STORAGE_READ: i32 = 5208;
/// The bucket answered 429 or 5xx.
const STORAGE_UNAVAILABLE: i32 = 5209;
/// The bucket rejected the credentials that the API vended. New ones are vended
/// on the next attempt.
const STORAGE_CREDENTIALS_REJECTED: i32 = 5210;

/// Default for the `retries` profile field of LakeCompute, which `connect_retries`
/// and `query_retries` fall back to.
pub(super) const LAKE_COMPUTE_DEFAULT_RETRIES: u32 = 5;

/// Classifies by the driver's vendor code.
///
/// Every code that the driver documents as transient is safe to retry:
/// - Opening a connection runs no query.
/// - `execute()` called again on the same statement waits on the query that the
///   statement submitted. It never runs the query twice.
///
/// A `Timeout` status without a vendor code is retried too: the driver stopped
/// waiting, and the query keeps running.
///
/// `API_SUBMIT_OUTCOME_UNKNOWN` (5006) is not retried: the query may be running,
/// and the statement has no id for it.
pub(super) fn is_retryable_lake_compute_error(err: &adbc_core::error::Error) -> bool {
    let vendor_code = vendor_code(err);
    if vendor_code == 0 {
        // Without a vendor code, the status says why. Only a timeout is transient.
        // The others fail the same way again:
        // - `InvalidArguments`: invalid SQL, options or configuration.
        // - `Unauthenticated`: the API answered 401. The driver has already sent
        //   the request again with a new token.
        // - `Unauthorized`, `NotFound`, `NotImplemented`.
        // - `IO`: a local file (the token cache) could not be read or written.
        return err.status == Status::Timeout;
    }
    matches!(
        vendor_code,
        API_TOO_MANY_REQUESTS
            | API_UNREACHABLE
            | API_CONNECTION_LOST
            | API_UNAVAILABLE
            | API_GATEWAY_ERROR
            | STORAGE_UNREACHABLE
            | STORAGE_READ
            | STORAGE_UNAVAILABLE
            | STORAGE_CREDENTIALS_REJECTED
    )
}

/// The driver's vendor code for `err`.
///
/// An error from reading a result stream crosses the C interface as text only,
/// so its `vendor_code` is 0. The driver ends that text with the codes:
/// `... (sqlstate: 08S01, vendor_code: 5003)`.
fn vendor_code(err: &adbc_core::error::Error) -> i32 {
    if err.vendor_code != 0 {
        return err.vendor_code;
    }
    err.message
        .trim_end()
        .strip_suffix(')')
        .and_then(|msg| msg.rsplit_once("vendor_code: "))
        .and_then(|(_, code)| code.parse().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retry::tests::adbc_err;

    fn vendor_err(status: Status, vendor_code: i32) -> adbc_core::error::Error {
        let mut err = adbc_err(status, "x");
        err.vendor_code = vendor_code;
        err
    }

    #[test]
    fn lake_compute_retries_transient_vendor_codes() {
        for code in [4200, 5000, 5003, 5004, 5005, 5205, 5208, 5209, 5210] {
            assert!(
                is_retryable_lake_compute_error(&vendor_err(Status::IO, code)),
                "{code}"
            );
        }
    }

    #[test]
    fn lake_compute_skips_other_errors() {
        // 5006: the query may be running. 41xx, 51xx: the query ended in failure.
        // 5001: unexpected HTTP status. 5002: undecodable answer. Other 52xx: bad
        // vended configuration.
        for code in [
            4100, 5001, 5002, 5006, 5100, 5101, 5108, 5200, 5201, 5206, 5207,
        ] {
            assert!(
                !is_retryable_lake_compute_error(&vendor_err(Status::Internal, code)),
                "{code}"
            );
        }
        // No vendor code: the status says why.
        for status in [
            Status::Unauthenticated,
            Status::Unauthorized,
            Status::InvalidArguments,
            Status::NotFound,
            Status::NotImplemented,
            Status::IO,
            Status::Internal,
            Status::Cancelled,
        ] {
            assert!(
                !is_retryable_lake_compute_error(&vendor_err(status, 0)),
                "{status:?}"
            );
        }
    }

    #[test]
    fn lake_compute_retries_a_driver_timeout() {
        // The driver stopped waiting. The query keeps running.
        assert!(is_retryable_lake_compute_error(&vendor_err(
            Status::Timeout,
            0
        )));
        // 5102: the query itself timed out. It ended in failure.
        assert!(!is_retryable_lake_compute_error(&vendor_err(
            Status::Timeout,
            5102
        )));
    }

    #[test]
    fn lake_compute_reads_the_vendor_code_of_a_result_stream_error() {
        let stream_err = |msg: &str| adbc_err(Status::IO, msg);
        assert!(is_retryable_lake_compute_error(&stream_err(
            "External error: query_id=q: failed to read result: lost connection to \
             LakeCompute API: reset (sqlstate: 08S01, vendor_code: 5003)"
        )));
        assert!(is_retryable_lake_compute_error(&stream_err(
            "External error: Unauthorized: query_id=q: failed to read result: S3 GetObject \
             failed with HTTP 403 (sqlstate: 28000, vendor_code: 5210)\n"
        )));
        for msg in [
            "External error: query_id=q: failed to read result: decode error: corrupt \
             footer (sqlstate: 00000, vendor_code: 5002)",
            "External error: NotFound: query_id=q: NoSuchBucket (sqlstate: 00000, vendor_code: 0)",
            // Not at the end of the text.
            "(sqlstate: 08S01, vendor_code: 5003) and more",
            "vendor_code: 5003",
            "",
        ] {
            assert!(!is_retryable_lake_compute_error(&stream_err(msg)), "{msg}");
        }
    }
}
