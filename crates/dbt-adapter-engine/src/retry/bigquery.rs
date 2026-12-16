use dbt_adbc::bigquery::ERROR_DETAIL_JOB_ERROR_REASON;

/// True for a job that BigQuery itself failed with a transient reason.
///
/// Mirrors `_job_should_retry` of dbt-bigquery. Only the job error reason that
/// the driver attaches counts: an error without it may be a request error whose
/// job is still running, and resubmitting would run the query twice.
pub(super) fn is_retryable_bigquery_job_error(err: &adbc_core::error::Error) -> bool {
    err.details.as_ref().is_some_and(|details| {
        details.iter().any(|(key, value)| {
            key == ERROR_DETAIL_JOB_ERROR_REASON
                && matches!(
                    value.as_slice(),
                    b"backendError"
                        | b"internalError"
                        | b"badGateway"
                        | b"rateLimitExceeded"
                        | b"jobBackendError"
                        | b"jobInternalError"
                        | b"jobRateLimitExceeded"
                )
        })
    })
}
