//! Unified time machine engine for recording and replay.
//!
//! The `TimeMachine` enum provides a single abstraction for both:
//! - Recording adapter calls during execution
//! - Replaying recorded calls for compatibility testing

use std::sync::Arc;

use minijinja::Value;

use super::event_recorder::EventRecorder;
use super::replayer::EventReplayer;

/// Unified time machine for recording or replaying adapter calls.
#[derive(Clone)]
pub enum TimeMachine {
    /// Recording mode - capture adapter calls
    Record(Arc<EventRecorder>),
    /// Replay mode - return recorded results
    Replay(Arc<EventReplayer>),
}

impl TimeMachine {
    /// Create a time machine in recording mode.
    pub fn recorder(recorder: Arc<EventRecorder>) -> Self {
        Self::Record(recorder)
    }

    /// Create a time machine in replay mode.
    pub fn replayer(replayer: Arc<EventReplayer>) -> Self {
        Self::Replay(replayer)
    }

    pub fn is_recording(&self) -> bool {
        matches!(self, Self::Record(_))
    }

    pub fn is_replaying(&self) -> bool {
        matches!(self, Self::Replay(_))
    }

    pub fn try_replay(
        &self,
        node_id: &str,
        method: &str,
        args: &[Value],
    ) -> Option<Result<Value, ReplayCallError>> {
        match self {
            Self::Record(_) => None, // Recording mode doesn't intercept
            Self::Replay(replayer) => Some(replayer.get_result(node_id, method, args)),
        }
    }

    /// Record an adapter call result.
    ///
    /// Only does something in recording mode.
    pub fn record_call(
        &self,
        node_id: impl Into<String>,
        method: impl Into<String>,
        args: serde_json::Value,
        result: serde_json::Value,
        success: bool,
        error: Option<String>,
    ) {
        if let Self::Record(recorder) = self {
            recorder.record_adapter_call(node_id, method, args, result, success, error);
        }
    }
}

/// Error returned when a replayed call fails.
#[derive(Debug, Clone)]
pub struct ReplayCallError {
    pub message: String,
    pub recorded_error: Option<String>,
    /// True when this error is specifically a recorded-vs-requested method name
    /// mismatch (strict-mode metadata replay), as opposed to any other replay
    /// failure. Callers use this to identify recordings made before an event was
    /// split or renamed, without depending on `message`'s wording.
    pub is_method_mismatch: bool,
}

impl std::fmt::Display for ReplayCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(ref err) = self.recorded_error {
            write!(f, "Recorded call failed: {}", err)
        } else {
            write!(f, "{}", self.message)
        }
    }
}

impl std::error::Error for ReplayCallError {}

/// Statistics about a replayer's recording.
#[derive(Debug, Clone)]
pub struct ReplayerStats {
    pub total_events: usize,
    pub adapter_events: usize,
    pub metadata_events: usize,
    pub sao_events: usize,
    pub node_count: usize,
    pub metadata_caller_count: usize,
}
