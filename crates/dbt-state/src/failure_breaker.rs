//! Fail-open breaker for the State service client.
//!
//! Counts consecutive failed requests and reports a trip once the threshold is
//! reached and the counted failures span a minimum amount of time. Pure state:
//! callers pass in the timestamps, so it is testable without a clock.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How a finished request counts toward the breaker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Resets the consecutive-failure count.
    Success,
    /// A failure that counts toward tripping.
    Counted,
    /// Neither counts nor resets (e.g. a call short-circuited while disabled).
    Ignored,
}

#[derive(Debug, Default)]
struct State {
    consecutive: u32,
    first_counted_start: Option<Instant>,
    last_counted_end: Option<Instant>,
}

#[derive(Debug)]
pub(crate) struct FailureBreaker {
    /// `0` means the breaker never trips.
    max_consecutive_failures: u32,
    min_failure_span: Duration,
    state: Mutex<State>,
}

impl FailureBreaker {
    pub(crate) fn new(max_consecutive_failures: u32, min_failure_span: Duration) -> Self {
        Self {
            max_consecutive_failures,
            min_failure_span,
            state: Mutex::new(State::default()),
        }
    }

    /// Records a finished request. Returns `Some(count)` when this record
    /// reaches the trip threshold.
    pub(crate) fn record(&self, started: Instant, ended: Instant, outcome: Outcome) -> Option<u32> {
        if self.max_consecutive_failures == 0 {
            return None;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match outcome {
            Outcome::Ignored => None,
            Outcome::Success => {
                *state = State::default();
                None
            }
            Outcome::Counted => {
                // Overlapped a failure already counted: concurrent requests
                // hitting the same outage count once.
                if state.last_counted_end.is_some_and(|end| started < end) {
                    return None;
                }
                state.consecutive += 1;
                let first = *state.first_counted_start.get_or_insert(started);
                state.last_counted_end = Some(ended);
                (state.consecutive >= self.max_consecutive_failures
                    && ended.saturating_duration_since(first) >= self.min_failure_span)
                    .then_some(state.consecutive)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPAN: Duration = Duration::from_secs(30);

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    #[test]
    fn trips_at_threshold_over_span() {
        let b = FailureBreaker::new(3, SPAN);
        let t = Instant::now();
        assert_eq!(b.record(at(t, 0), at(t, 10), Outcome::Counted), None);
        assert_eq!(b.record(at(t, 10), at(t, 20), Outcome::Counted), None);
        assert_eq!(b.record(at(t, 20), at(t, 30), Outcome::Counted), Some(3));
    }

    #[test]
    fn does_not_trip_under_span_then_trips_later() {
        let b = FailureBreaker::new(3, SPAN);
        let t = Instant::now();
        assert_eq!(b.record(at(t, 0), at(t, 1), Outcome::Counted), None);
        assert_eq!(b.record(at(t, 1), at(t, 2), Outcome::Counted), None);
        assert_eq!(b.record(at(t, 2), at(t, 3), Outcome::Counted), None);
        assert_eq!(b.record(at(t, 3), at(t, 31), Outcome::Counted), Some(4));
    }

    #[test]
    fn overlapping_failures_count_once() {
        let b = FailureBreaker::new(2, Duration::ZERO);
        let t = Instant::now();
        assert_eq!(b.record(at(t, 0), at(t, 10), Outcome::Counted), None);
        assert_eq!(b.record(at(t, 5), at(t, 12), Outcome::Counted), None);
        assert_eq!(b.record(at(t, 12), at(t, 13), Outcome::Counted), Some(2));
    }

    #[test]
    fn success_resets() {
        let b = FailureBreaker::new(2, Duration::ZERO);
        let t = Instant::now();
        assert_eq!(b.record(at(t, 0), at(t, 1), Outcome::Counted), None);
        assert_eq!(b.record(at(t, 1), at(t, 2), Outcome::Success), None);
        assert_eq!(b.record(at(t, 2), at(t, 3), Outcome::Counted), None);
        assert_eq!(b.record(at(t, 3), at(t, 4), Outcome::Counted), Some(2));
    }

    #[test]
    fn ignored_neither_counts_nor_resets() {
        let b = FailureBreaker::new(2, Duration::ZERO);
        let t = Instant::now();
        assert_eq!(b.record(at(t, 0), at(t, 1), Outcome::Counted), None);
        assert_eq!(b.record(at(t, 1), at(t, 2), Outcome::Ignored), None);
        assert_eq!(b.record(at(t, 2), at(t, 3), Outcome::Counted), Some(2));
    }

    #[test]
    fn zero_max_never_trips() {
        let b = FailureBreaker::new(0, Duration::ZERO);
        let t = Instant::now();
        for i in 0..10 {
            assert_eq!(b.record(at(t, i), at(t, i + 1), Outcome::Counted), None);
        }
    }
}
