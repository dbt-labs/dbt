//! Implement a no-op `EventReplayer` that will get dropped as dead
//! code when the feature `time-machine-replay` is disabled

use minijinja::Value;

use dbt_adapter_core::AdapterType;
use dbt_schemas::schemas::common::ResolvedQuoting;

use super::engine::{ReplayCallError, ReplayerStats};
use super::event::{MetadataCallArgs, RecordingHeader, RunCacheCloneEvent, SaoEvent};
use super::replay_types::{ReplayError, ReplayMode};

pub enum EventReplayer {}

impl EventReplayer {
    pub fn load(_path: impl AsRef<std::path::Path>) -> Result<Self, ReplayError> {
        Err(ReplayError::Disabled)
    }

    pub(crate) fn adapter_type(&self) -> AdapterType {
        match *self {}
    }

    pub fn with_replay_mode(self, _mode: ReplayMode) -> Self {
        match self {}
    }

    pub fn replay_mode(&self) -> ReplayMode {
        match *self {}
    }

    pub fn with_quoting(self, _quoting: ResolvedQuoting) -> Self {
        match self {}
    }

    pub fn header(&self) -> &RecordingHeader {
        match *self {}
    }

    pub fn get_result(
        &self,
        _node_id: &str,
        _method: &str,
        _args: &[Value],
    ) -> Result<Value, ReplayCallError> {
        match *self {}
    }

    pub fn get_metadata_result(
        &self,
        _caller_id: &str,
        _method: &str,
        _args: &MetadataCallArgs,
    ) -> Option<Result<serde_json::Value, ReplayCallError>> {
        match *self {}
    }

    pub fn has_metadata_events(&self) -> bool {
        match *self {}
    }

    pub fn get_sao_event(&self, _node_id: &str) -> Option<&SaoEvent> {
        match *self {}
    }

    pub fn has_sao_event(&self, _node_id: &str) -> bool {
        match *self {}
    }

    pub fn get_run_cache_clone_event(&self, _node_id: &str) -> Option<&RunCacheCloneEvent> {
        match *self {}
    }

    pub fn get_run_cache_clone_event_for_phase(
        &self,
        _node_id: &str,
        _dev_clone: bool,
    ) -> Option<&RunCacheCloneEvent> {
        match *self {}
    }

    pub fn total_sao_events(&self) -> usize {
        match *self {}
    }

    pub fn get_run_remote_adhoc_result(
        &self,
    ) -> Option<Result<(Vec<arrow::array::RecordBatch>, arrow_schema::SchemaRef), ReplayCallError>>
    {
        match *self {}
    }

    pub fn get_cache_invalidations(&self) -> Option<Vec<String>> {
        match *self {}
    }

    pub fn reset(&self) {
        match *self {}
    }

    pub fn stats(&self) -> ReplayerStats {
        match *self {}
    }
}
