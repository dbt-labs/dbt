use std::time::Duration;

use adbc_core::error::{Error, Status};
use adbc_core::options::OptionValue;
use dbt_adbc::bigquery::{
    ERROR_DETAIL_JOB_CREATION_TIMEOUT_JOB_ID, ERROR_DETAIL_JOB_ERROR_REASON, QUERY_JOB_ID,
};
use dbt_common::Cancellable;

use super::{BackoffStrategy, retry_loop};
use crate::error::is_bridge_adbc_error;

// Python's BigQuery client gives jobs.insert its own retry budget (DEFAULT_RETRY).
pub(super) const SUBMISSION_RETRY_DEADLINE: Duration = Duration::from_secs(600);

/// A timed-out submission may have succeeded. Resend it with the same ID without
/// spending a job retry. Only a confirmed failed job can be retried with a new ID.
pub(super) fn submit_job<T>(
    mut query_fn: impl FnMut(&[(String, OptionValue)]) -> Result<T, Cancellable<Error>>,
    deadline: Duration,
) -> Result<T, Cancellable<Error>> {
    retry_loop(
        u32::MAX,
        Some(deadline),
        |option| query_fn(option.as_slice()),
        submission_retry_option,
        |attempt| BackoffStrategy::Exponential.delay_before_next_attempt(attempt),
        |_, _, _| {},
    )
}

/// True for a job that BigQuery itself failed with a transient reason.
///
/// Mirrors `_job_should_retry` of dbt-bigquery. Only the job error reason that
/// the driver attaches counts: an error without it may be a request error whose
/// job is still running, and resubmitting would run the query twice.
pub(super) fn is_retryable_bigquery_job_error(err: &Error) -> bool {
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

fn submission_retry_option(err: &Cancellable<Error>) -> Option<(String, OptionValue)> {
    let Cancellable::Error(err) = err else {
        return None;
    };
    if err.status != Status::Timeout || is_bridge_adbc_error(err) {
        return None;
    }
    let (_, id) = err.details.as_ref()?.iter().find(|(key, value)| {
        key == ERROR_DETAIL_JOB_CREATION_TIMEOUT_JOB_ID && !value.is_empty()
    })?;
    let job_id = std::str::from_utf8(id).ok()?;
    Some((
        QUERY_JOB_ID.to_string(),
        OptionValue::String(job_id.to_owned()),
    ))
}
