use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::event::RecordingHeader;

/// Replay ordering mode.
///
/// Controls how events are matched during replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayMode {
    /// Events must match in exact recorded sequence order.
    ///
    /// This is the most restrictive mode and enforces deterministic replay.
    /// Used if calls must all strictly be in the same order.
    #[default]
    Strict,

    /// Events are matched based on semantic constraints.
    ///
    /// Write operations act as barriers and must match in strict order.
    /// Read operations can match flexibly within a "segment" (between writes).
    ///
    /// This mode is useful when:
    /// - The code version being tested may have minor reordering of reads
    /// - You want to test semantic equivalence rather than exact call sequence
    Semantic,
}

impl ReplayMode {
    pub fn allows_flexible_reads(&self) -> bool {
        matches!(self, Self::Semantic)
    }
}

impl std::fmt::Display for ReplayMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Strict => write!(f, "strict"),
            Self::Semantic => write!(f, "semantic"),
        }
    }
}

/// Read `header.json` from a recording directory.
pub(crate) fn read_recording_header(recording_dir: &Path) -> Result<RecordingHeader, ReplayError> {
    let header_path = recording_dir.join("header.json");
    let header_content = std::fs::read_to_string(&header_path)
        .map_err(|e| ReplayError::InvalidFormat(format!("Failed to read header.json: {}", e)))?;
    Ok(serde_json::from_str(&header_content)?)
}

/// Errors that can occur during replay.
#[derive(Debug)]
pub enum ReplayError {
    /// IO error
    Io(io::Error),
    /// JSON parse error
    Json(serde_json::Error),
    /// Recording not found
    NotFound(String),
    /// Invalid recording format
    InvalidFormat(String),
    /// Method mismatch
    MethodMismatch {
        expected: String,
        actual: String,
    },
    /// No recorded event found
    NoRecordedEvent {
        node_id: String,
        method: String,
        seq: u32,
    },
    /// Recorded call failed
    RecordedFailure(String),
    Disabled,
}

impl std::fmt::Display for ReplayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "IO error: {}", e),
            Self::Json(e) => write!(f, "JSON parse error: {}", e),
            Self::NotFound(path) => write!(f, "Recording not found at: {}", path),
            Self::InvalidFormat(msg) => write!(f, "Invalid recording format: {}", msg),
            Self::MethodMismatch { expected, actual } => {
                write!(
                    f,
                    "Method mismatch: expected '{}', got '{}'",
                    expected, actual
                )
            }
            Self::NoRecordedEvent {
                node_id,
                method,
                seq,
            } => {
                write!(
                    f,
                    "No recorded event for node '{}' method '{}' (seq {})",
                    node_id, method, seq
                )
            }
            Self::RecordedFailure(msg) => write!(f, "Recorded call failed: {}", msg),
            Self::Disabled => write!(f, "Time machine replay is not available in this build"),
        }
    }
}

impl std::error::Error for ReplayError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Json(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for ReplayError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<serde_json::Error> for ReplayError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}
