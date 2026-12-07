//! Reuse of server-side sessions across dbt invocations (`reuse_session`).
//!
//! Starting a session can dominate short runs (a Fabric Lakehouse Livy session
//! takes ~20s). With `reuse_session: true` the driver keeps each connection's
//! session alive when it closes (see `dbt-auth`), and this module records the
//! session IDs in a small JSON file so the next run reattaches to them:
//!
//! ```json
//! { "sessions": { "<workspace id>/<lakehouse id>": ["<session id>", "..."] } }
//! ```
//!
//! Each connection claims a recorded session that no other connection in this
//! process is using, so `--threads N` reattaches to up to N sessions. A session
//! that has expired or been deleted is dropped from the file and the connection
//! starts a new one. A session that is busy (another dbt process is using it) is
//! kept for later and the connection starts a new one. The file is locked while
//! it is read or written, so concurrent dbt processes don't lose each other's
//! sessions.
//!
//! The file keeps at most `2 × threads` sessions per target. Dropping an ID
//! from the file doesn't end its session: Fabric ends it after its idle timeout.

use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use adbc_core::options::OptionConnection;
use dbt_adapter_core::AdapterType;
use dbt_adbc::{Connection, spark};
use dbt_auth::AdapterConfig;
use dbt_common::tracing::dbt_emit::emit_debug_log_message;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Default location of the session file, relative to the working directory.
pub(crate) const DEFAULT_SESSION_FILE: &str = "target/livy-sessions.json";

/// `threads` when the profile doesn't set it.
const DEFAULT_THREADS: usize = 4;

/// Session IDs in use by connections of this process.
static CLAIMED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

#[derive(Debug, Default, Serialize, Deserialize)]
struct SessionFile {
    #[serde(default)]
    sessions: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionReuse {
    path: PathBuf,
    /// Sessions only make sense for the target they were created on.
    key: String,
    /// Sessions remembered for this target; the oldest are dropped beyond this.
    max_sessions: usize,
}

/// Why an attempt to reattach to a recorded session failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReattachFailure {
    /// Expired, deleted or failed: forget it.
    Gone,
    /// Alive but running another statement: keep it for a later connection.
    Busy,
}

impl SessionReuse {
    /// `Some` when the profile asks for session reuse on a platform that supports it.
    pub(crate) fn for_config(adapter_type: AdapterType, config: &AdapterConfig) -> Option<Self> {
        match adapter_type {
            AdapterType::Spark => {
                let fabric = config.get_str("method") == Some("livy")
                    && config.get_str("platform_hint") == Some("fabric_lakehouse");
                let enabled = config.get_bool("reuse_session").or_else(|| {
                    config
                        .get_str("reuse_session")
                        .map(|v| v.eq_ignore_ascii_case("true"))
                });
                if !fabric || enabled != Some(true) {
                    return None;
                }
                let workspace = config
                    .get_str("workspaceid")
                    .or_else(|| config.get_str("workspace_id"))?;
                let lakehouse = config
                    .get_str("lakehouseid")
                    .or_else(|| config.get_str("lakehouse_id"))?;
                let path = config
                    .get_str_non_empty("session_id_file")
                    .unwrap_or(DEFAULT_SESSION_FILE);
                let threads = config
                    .get_string("threads")
                    .and_then(|t| t.parse::<usize>().ok())
                    .filter(|t| *t > 0)
                    .unwrap_or(DEFAULT_THREADS);
                Some(Self {
                    path: PathBuf::from(path),
                    key: format!("{workspace}/{lakehouse}"),
                    max_sessions: threads * 2,
                })
            }
            _ => None,
        }
    }

    /// The ADBC database option that attaches a new connection to `session_id`.
    pub(crate) fn session_option(session_id: &str) -> (String, String) {
        (spark::livy::SESSION_ID.to_string(), session_id.to_string())
    }

    /// Claims a recorded session that no connection of this process is using.
    pub(crate) fn claim(&self) -> Option<String> {
        let recorded = match self.update(|_| ()) {
            Ok(file) => file.sessions.get(&self.key).cloned().unwrap_or_default(),
            Err(err) => {
                emit_debug_log_message(format!(
                    "reuse_session: can't read {}: {err}",
                    self.path.display()
                ));
                return None;
            }
        };
        let mut claimed = CLAIMED.lock();
        let id = recorded.into_iter().find(|id| !claimed.contains(id))?;
        claimed.insert(id.clone());
        emit_debug_log_message(format!("reuse_session: reattaching to session {id}"));
        Some(id)
    }

    /// Records the session `conn` is attached to, so the next run can reuse it.
    pub(crate) fn record(&self, conn: &dyn Connection) {
        let id = match conn
            .get_option_string(OptionConnection::Other(spark::livy::SESSION_ID.to_string()))
        {
            Ok(id) if !id.is_empty() => id,
            Ok(_) => return,
            Err(err) => {
                emit_debug_log_message(format!(
                    "reuse_session: the driver didn't report a session ID: {}",
                    err.message
                ));
                return;
            }
        };
        CLAIMED.lock().insert(id.clone());
        let result = self.update(|file| {
            let ids = file.sessions.entry(self.key.clone()).or_default();
            if !ids.contains(&id) {
                ids.push(id.clone());
            }
            let excess = ids.len().saturating_sub(self.max_sessions);
            ids.drain(..excess);
        });
        if let Err(err) = result {
            emit_debug_log_message(format!(
                "reuse_session: can't record session {id} in {}: {err}",
                self.path.display()
            ));
        }
    }

    /// Drops a session that can no longer be attached to.
    pub(crate) fn forget(&self, session_id: &str) {
        CLAIMED.lock().remove(session_id);
        let result = self.update(|file| {
            if let Some(ids) = file.sessions.get_mut(&self.key) {
                ids.retain(|id| id != session_id);
                if ids.is_empty() {
                    file.sessions.remove(&self.key);
                }
            }
        });
        if let Err(err) = result {
            emit_debug_log_message(format!(
                "reuse_session: can't update {}: {err}",
                self.path.display()
            ));
        }
    }

    /// Whether `err` is a failure to reattach to a recorded session, and why.
    /// `None` means some other connection error, retried as usual.
    pub(crate) fn reattach_failure(err: &adbc_core::error::Error) -> Option<ReattachFailure> {
        // The driver reports any failure to reattach as
        // "[spark] session <id> failed to start: <cause>", and only accepts an
        // idle session: a busy one fails with "unexpected session state: busy".
        let message = err.message.to_ascii_lowercase();
        if !(message.contains("session") && message.contains("failed to start")) {
            return None;
        }
        if message.contains("state: busy") {
            Some(ReattachFailure::Busy)
        } else {
            Some(ReattachFailure::Gone)
        }
    }

    /// Reads the file under an exclusive lock, applies `change`, and writes it
    /// back if anything changed. Returns the file as it is afterwards.
    fn update(&self, change: impl FnOnce(&mut SessionFile)) -> std::io::Result<SessionFile> {
        ensure_parent_dir(&self.path)?;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.path)?;
        file.lock()?;
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        // An unreadable file is treated as empty and rewritten.
        let mut sessions: SessionFile = serde_json::from_str(&text).unwrap_or_default();
        let before = serde_json::to_string(&sessions).unwrap_or_default();
        change(&mut sessions);
        let after = serde_json::to_string_pretty(&sessions).map_err(std::io::Error::other)?;
        if serde_json::to_string(&sessions).unwrap_or_default() != before {
            rewrite(&mut file, &after)?;
        }
        file.unlock()?;
        Ok(sessions)
    }
}

fn ensure_parent_dir(path: &Path) -> std::io::Result<()> {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => std::fs::create_dir_all(dir),
        _ => Ok(()),
    }
}

fn rewrite(file: &mut File, contents: &str) -> std::io::Result<()> {
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(contents.as_bytes())?;
    file.write_all(b"\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbt_yaml::Mapping;

    fn fabric_config(extra: &[(&str, dbt_yaml::Value)]) -> AdapterConfig {
        let mut config = Mapping::from_iter([
            ("method".into(), "livy".into()),
            ("platform_hint".into(), "fabric_lakehouse".into()),
            ("workspaceid".into(), "ws".into()),
            ("lakehouseid".into(), "lh".into()),
            ("schema".into(), "dbo".into()),
        ]);
        for (key, value) in extra {
            config.insert((*key).into(), value.clone());
        }
        AdapterConfig::new(config)
    }

    fn reuse_in(dir: &Path) -> SessionReuse {
        SessionReuse {
            path: dir.join("target").join("sessions.json"),
            key: "ws/lh".to_string(),
            max_sessions: 8,
        }
    }

    #[test]
    fn only_fabric_with_reuse_session() {
        assert_eq!(
            SessionReuse::for_config(AdapterType::Spark, &fabric_config(&[])),
            None
        );
        let on = fabric_config(&[("reuse_session", true.into())]);
        let reuse = SessionReuse::for_config(AdapterType::Spark, &on).expect("enabled");
        assert_eq!(reuse.key, "ws/lh");
        assert_eq!(reuse.path, PathBuf::from(DEFAULT_SESSION_FILE));
        assert_eq!(reuse.max_sessions, DEFAULT_THREADS * 2);
        assert_eq!(SessionReuse::for_config(AdapterType::Databricks, &on), None);

        let custom = fabric_config(&[
            ("reuse_session", "true".into()),
            ("session_id_file", "./livy.json".into()),
            ("threads", 2.into()),
        ]);
        let reuse = SessionReuse::for_config(AdapterType::Spark, &custom).expect("enabled");
        assert_eq!(reuse.path, PathBuf::from("./livy.json"));
        assert_eq!(reuse.max_sessions, 4);
    }

    #[test]
    fn claims_each_recorded_session_once() {
        let dir = tempfile::tempdir().unwrap();
        let reuse = reuse_in(dir.path());
        assert_eq!(reuse.claim(), None);

        reuse
            .update(|file| {
                file.sessions
                    .insert(reuse.key.clone(), vec!["test-a".into(), "test-b".into()]);
            })
            .unwrap();
        let first = reuse.claim().expect("a session");
        let second = reuse.claim().expect("another session");
        assert_ne!(first, second);
        assert_eq!(reuse.claim(), None, "both are in use by this process");

        reuse.forget(&first);
        reuse.forget(&second);
        let file = reuse.update(|_| ()).unwrap();
        assert!(file.sessions.is_empty());
    }

    #[test]
    fn keeps_other_targets_and_survives_a_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let reuse = reuse_in(dir.path());
        std::fs::create_dir_all(reuse.path.parent().unwrap()).unwrap();
        std::fs::write(&reuse.path, "not json").unwrap();
        reuse
            .update(|file| {
                file.sessions
                    .insert("other/target".into(), vec!["x".into()]);
                file.sessions
                    .insert(reuse.key.clone(), vec!["test-c".into()]);
            })
            .unwrap();
        reuse.forget("test-c");
        let file = reuse.update(|_| ()).unwrap();
        assert_eq!(
            file.sessions.get("other/target"),
            Some(&vec!["x".to_string()])
        );
        assert_eq!(file.sessions.get(&reuse.key), None);
    }

    #[test]
    fn keeps_only_the_newest_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let reuse = SessionReuse {
            max_sessions: 2,
            ..reuse_in(dir.path())
        };
        reuse
            .update(|file| {
                file.sessions.insert(
                    reuse.key.clone(),
                    vec!["old-1".into(), "old-2".into(), "old-3".into()],
                );
            })
            .unwrap();
        reuse
            .update(|file| {
                let ids = file.sessions.get_mut(&reuse.key).unwrap();
                let excess = ids.len().saturating_sub(reuse.max_sessions);
                ids.drain(..excess);
            })
            .unwrap();
        let file = reuse.update(|_| ()).unwrap();
        assert_eq!(
            file.sessions.get(&reuse.key),
            Some(&vec!["old-2".to_string(), "old-3".to_string()])
        );
    }

    #[test]
    fn tells_gone_from_busy_sessions() {
        let error = |message: &str| {
            adbc_core::error::Error::with_message_and_status(message, adbc_core::error::Status::IO)
        };
        // Messages as the driver words them (livyimpl/client.go).
        assert_eq!(
            SessionReuse::reattach_failure(&error(
                "[spark] session 0b5c failed to start: session failed with state: dead"
            )),
            Some(ReattachFailure::Gone)
        );
        assert_eq!(
            SessionReuse::reattach_failure(&error(
                "[spark] session 0b5c failed to start: failed to get session status: 404"
            )),
            Some(ReattachFailure::Gone)
        );
        assert_eq!(
            SessionReuse::reattach_failure(&error(
                "[spark] session 0b5c failed to start: unexpected session state: busy"
            )),
            Some(ReattachFailure::Busy)
        );
        assert_eq!(
            SessionReuse::reattach_failure(&error("[spark] failed to acquire Azure token")),
            None
        );
    }
}
