//! Microbatch window serialization, retry filtering, and partial-success summary.

use chrono::{DateTime, Utc};
use dbt_common::{ErrorCode, FsResult, fs_err};
use dbt_schemas::schemas::BatchResults;

use super::{BatchContext, MicrobatchBuilder};

/// `(event_time_start, event_time_end)` pair stored in `run_results.json` `batch_results`.
pub fn batch_window(batch: &BatchContext) -> (String, String) {
    let stamp = |ts: DateTime<Utc>| ts.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    (stamp(batch.event_time_start), stamp(batch.event_time_end))
}

/// Sort batch windows the way dbt-core does before writing `batch_results`.
pub fn microbatch_batch_results(
    mut successful: Vec<(String, String)>,
    mut failed: Vec<(String, String)>,
) -> BatchResults {
    successful.sort();
    failed.sort();
    BatchResults { successful, failed }
}

/// Whether `batch_results` has any recorded successful or failed windows.
pub fn has_batch_windows(batch_results: &BatchResults) -> bool {
    if !batch_results.successful.is_empty() {
        return true;
    }
    !batch_results.failed.is_empty()
}

/// Failed windows from a partial-success run.
///
/// `None` when the last run had no successes: retry then rebuilds the normal
/// window, so a full refresh can still start over from `begin`.
pub fn retry_failed_windows(prior: &BatchResults) -> Option<&[(String, String)]> {
    if prior.successful.is_empty() || prior.failed.is_empty() {
        None
    } else {
        Some(prior.failed.as_slice())
    }
}

/// Rebuild batch contexts from `run_results.json` windows.
pub fn batches_from_windows(
    builder: &MicrobatchBuilder,
    windows: &[(String, String)],
) -> FsResult<Vec<BatchContext>> {
    let mut parsed = Vec::with_capacity(windows.len());
    for (start, end) in windows {
        let start = parse_window_timestamp("start", start)?;
        let end = parse_window_timestamp("end", end)?;
        parsed.push((start, end));
    }
    parsed.sort_by_key(|(start, _)| *start);
    let total = parsed.len();
    Ok(parsed
        .into_iter()
        .enumerate()
        .map(|(index, (start, end))| {
            BatchContext::new(builder.batch_id(start), start, end, index, total)
        })
        .collect())
}

fn parse_window_timestamp(bound: &str, value: &str) -> FsResult<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|ts| ts.with_timezone(&Utc))
        .map_err(|error| {
            fs_err!(
                ErrorCode::InvalidConfig,
                "Unable to parse batch {bound} '{value}': {error}"
            )
        })
}

/// Summarized batch results and partial-success message for one invocation.
#[derive(Debug, Clone)]
pub struct MicrobatchRunOutcome {
    /// Sorted windows for `run_results.json`, including carried retry successes.
    pub batch_results: BatchResults,
    /// `Some("PARTIAL SUCCESS (k/n)")` when *this* invocation had both successes
    /// and failures; `None` when every batch in this invocation succeeded or failed.
    pub partial_success_message: Option<String>,
}

/// Summarize this run's batch outcomes, then fold in successes carried from a
/// retried partial run.
///
/// Matches `dbt-core`'s `merge_batch_results`: `PARTIAL SUCCESS (k/n)` counts only
/// the batches executed in *this* invocation, while `batch_results.successful`
/// retains earlier runs' windows so another `dbt retry` does not re-run them.
pub fn finalize_microbatch_results(
    successful: Vec<(String, String)>,
    failed: Vec<(String, String)>,
    carried_successes: Option<&[(String, String)]>,
) -> MicrobatchRunOutcome {
    let mut batch_results = microbatch_batch_results(successful, failed);
    let partial_success_message = microbatch_partial_message(&batch_results);
    if let Some(carried) = carried_successes {
        batch_results.successful.extend(carried.iter().cloned());
        batch_results.successful.sort();
        batch_results.successful.dedup();
    }
    MicrobatchRunOutcome {
        batch_results,
        partial_success_message,
    }
}

/// Format `PARTIAL SUCCESS (k/n)` when `batch_results` mixes successes and failures.
pub fn microbatch_partial_message(batch_results: &BatchResults) -> Option<String> {
    let succeeded = batch_results.successful.len();
    let failed = batch_results.failed.len();
    if succeeded > 0 && failed > 0 {
        let total = succeeded + failed;
        Some(format!("PARTIAL SUCCESS ({succeeded}/{total})"))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use dbt_schemas::schemas::common::DbtBatchSize;

    fn dt(year: i32, month: u32, day: u32) -> DateTime<Utc> {
        DateTime::<Utc>::from_naive_utc_and_offset(
            NaiveDate::from_ymd_opt(year, month, day)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap(),
            Utc,
        )
    }

    #[test]
    fn batch_window_is_the_inclusive_start_and_exclusive_end() {
        let batch = BatchContext::new("20200102".to_string(), dt(2020, 1, 2), dt(2020, 1, 3), 1, 3);
        assert_eq!(
            batch_window(&batch),
            (
                "2020-01-02T00:00:00Z".to_string(),
                "2020-01-03T00:00:00Z".to_string(),
            )
        );
    }

    #[test]
    fn mixed_batch_results_are_partial_success() {
        let outcome = finalize_microbatch_results(
            vec![(
                "2020-01-03T00:00:00Z".to_string(),
                "2020-01-04T00:00:00Z".to_string(),
            )],
            vec![
                (
                    "2020-01-02T00:00:00Z".to_string(),
                    "2020-01-03T00:00:00Z".to_string(),
                ),
                (
                    "2020-01-01T00:00:00Z".to_string(),
                    "2020-01-02T00:00:00Z".to_string(),
                ),
            ],
            None,
        );
        assert_eq!(outcome.batch_results.failed[0].0, "2020-01-01T00:00:00Z");
        assert_eq!(
            outcome.partial_success_message.as_deref(),
            Some("PARTIAL SUCCESS (1/3)")
        );
    }

    #[test]
    fn every_batch_failing_stays_an_error() {
        let outcome = finalize_microbatch_results(
            vec![],
            vec![(
                "2020-01-01T00:00:00Z".to_string(),
                "2020-01-02T00:00:00Z".to_string(),
            )],
            None,
        );
        assert!(outcome.partial_success_message.is_none());
    }

    #[test]
    fn retry_reruns_only_the_failed_window_and_keeps_older_successes() {
        let prior = BatchResults {
            successful: vec![
                (
                    "2024-01-01T00:00:00Z".to_string(),
                    "2024-01-02T00:00:00Z".to_string(),
                ),
                (
                    "2024-01-03T00:00:00Z".to_string(),
                    "2024-01-04T00:00:00Z".to_string(),
                ),
            ],
            failed: vec![(
                "2024-01-02T00:00:00Z".to_string(),
                "2024-01-03T00:00:00Z".to_string(),
            )],
        };
        let windows = retry_failed_windows(&prior).unwrap();
        let builder = MicrobatchBuilder::new(DbtBatchSize::Day, dt(2024, 1, 1), 1);
        let batches = batches_from_windows(&builder, windows).unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].id, "20240102");
        assert!(batches[0].is_first());

        // The retried window succeeds. The January 1 and 3 successes stay in the artifact.
        let outcome = finalize_microbatch_results(
            vec![(
                "2024-01-02T00:00:00Z".to_string(),
                "2024-01-03T00:00:00Z".to_string(),
            )],
            vec![],
            Some(&prior.successful),
        );
        assert!(outcome.partial_success_message.is_none());
        assert!(outcome.batch_results.failed.is_empty());
        assert_eq!(outcome.batch_results.successful.len(), 3);
        assert_eq!(
            outcome.batch_results.successful[0].0,
            "2024-01-01T00:00:00Z"
        );
    }

    #[test]
    fn retry_annotation_counts_only_this_invocations_batches() {
        let carried = vec![
            (
                "2024-01-01T00:00:00Z".to_string(),
                "2024-01-02T00:00:00Z".to_string(),
            ),
            (
                "2024-01-04T00:00:00Z".to_string(),
                "2024-01-05T00:00:00Z".to_string(),
            ),
        ];

        // 0/1 retried window succeeded: status must stay `error` (not `PARTIAL SUCCESS (2/3)`),
        // while keeping carried successes so a second `dbt retry` still skips Jan 1 and Jan 4.
        let all_failed = finalize_microbatch_results(
            vec![],
            vec![(
                "2024-01-02T00:00:00Z".to_string(),
                "2024-01-03T00:00:00Z".to_string(),
            )],
            Some(&carried),
        );
        assert!(all_failed.partial_success_message.is_none());
        assert_eq!(all_failed.batch_results.successful, carried);
        assert_eq!(all_failed.batch_results.failed.len(), 1);

        // 1/2 retried windows succeeded: message reports `(1/2)`, while `batch_results`
        // accumulates all 3 successful windows.
        let half_succeeded = finalize_microbatch_results(
            vec![(
                "2024-01-02T00:00:00Z".to_string(),
                "2024-01-03T00:00:00Z".to_string(),
            )],
            vec![(
                "2024-01-03T00:00:00Z".to_string(),
                "2024-01-04T00:00:00Z".to_string(),
            )],
            Some(&carried),
        );
        assert_eq!(
            half_succeeded.partial_success_message.as_deref(),
            Some("PARTIAL SUCCESS (1/2)")
        );
        assert_eq!(half_succeeded.batch_results.successful.len(), 3);
        assert_eq!(half_succeeded.batch_results.failed.len(), 1);
    }

    #[test]
    fn every_batch_failing_does_not_narrow_the_retry() {
        let prior = BatchResults {
            successful: vec![],
            failed: vec![(
                "2024-01-02T00:00:00Z".to_string(),
                "2024-01-03T00:00:00Z".to_string(),
            )],
        };
        assert!(retry_failed_windows(&prior).is_none());
    }
}
