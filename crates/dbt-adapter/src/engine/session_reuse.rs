//! Reuse of Livy sessions across dbt runs (`reuse_session`, Fabric Lakehouse).
//!
//! Starting a Fabric Livy session takes ~20s, which dominates short runs. With
//! `reuse_session: true` sessions outlive their connections (see `dbt-auth`)
//! and their IDs are recorded in a JSON file, so the next run attaches to them:
//!
//! ```json
//! { "sessions": { "<workspace id>/<lakehouse id>": ["<session id>", "..."] } }
//! ```
//!
//! The driver attaches to a session when its database is created, so
//! [`SessionReuseDatabase`] holds one driver database per recorded session and
//! hands each to one connection, which keeps one session per dbt thread. A
//! session the driver can't attach to (expired, or busy in another dbt
//! process) is dropped from the file, and the connection starts a new session,
//! which is recorded. Fabric ends unused sessions at its idle timeout. dbt
//! processes take turns to read or write the file (`dbt-lease`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use adbc_core::error::{Result, Status};
use adbc_core::options::{InfoCode, OptionConnection, OptionDatabase, OptionValue};
use dbt_adapter_core::AdapterType;
use dbt_adbc::database::DatabaseInfo;
use dbt_adbc::{Connection, Database, Driver, spark};
use dbt_auth::{AdapterConfig, SessionReuse};
use dbt_common::tracing::dbt_emit::emit_debug_log_message;
use dbt_lease::LeaseHandler;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Reading or writing the file takes milliseconds; another process may hold it
/// for as long, so give up (and skip the reuse) only well after that.
const LEASE_TTL: Duration = Duration::from_secs(10);
const LEASE_TIMEOUT: Duration = Duration::from_secs(10);

/// Creates the database for `opts`: a [`SessionReuseDatabase`] when the
/// profile has `reuse_session`, otherwise the driver's own.
pub(crate) fn new_database(
    adapter_type: AdapterType,
    driver: &mut Box<dyn Driver>,
    opts: Vec<(OptionDatabase, OptionValue)>,
    config: &AdapterConfig,
) -> Result<Box<dyn Database>> {
    let reuse = match adapter_type {
        AdapterType::Spark => SessionReuse::from_config(config),
        _ => None,
    };
    let Some(reuse) = reuse else {
        return driver.new_database_with_opts(opts);
    };
    let file = SessionFile::new(reuse);
    let mut recorded = Vec::new();
    for session_id in file.recorded() {
        let mut opts = opts.clone();
        opts.push((
            OptionDatabase::Other(spark::livy::SESSION_ID.to_string()),
            OptionValue::String(session_id.clone()),
        ));
        recorded.push((session_id, driver.new_database_with_opts(opts)?));
    }
    let new_sessions = driver.new_database_with_opts(opts)?;
    Ok(Box::new(SessionReuseDatabase::new(
        file,
        new_sessions,
        recorded,
    )))
}

/// A database whose connections attach to sessions recorded by earlier runs,
/// one session per connection, then start new sessions. Clones share the
/// sessions, like clones of a driver database.
#[derive(Clone)]
pub(crate) struct SessionReuseDatabase(Arc<Inner>);

struct Inner {
    file: SessionFile,
    /// Starts a new session for each connection.
    new_sessions: Box<dyn Database>,
    /// Recorded sessions no connection has taken yet.
    recorded: Mutex<Vec<(String, Box<dyn Database>)>>,
}

impl SessionReuseDatabase {
    fn new(
        file: SessionFile,
        new_sessions: Box<dyn Database>,
        recorded: Vec<(String, Box<dyn Database>)>,
    ) -> Self {
        Self(Arc::new(Inner {
            file,
            new_sessions,
            recorded: Mutex::new(recorded),
        }))
    }
}

impl Database for SessionReuseDatabase {
    fn new_connection(&self) -> Result<Box<dyn Connection>> {
        self.new_connection_with_opts(Vec::new())
    }

    fn new_connection_with_opts(
        &self,
        opts: Vec<(OptionConnection, OptionValue)>,
    ) -> Result<Box<dyn Connection>> {
        let inner = &self.0;
        let recorded = inner.recorded.lock().pop();
        if let Some((session_id, database)) = recorded {
            match database.new_connection_with_opts(opts.clone()) {
                Ok(conn) => return Ok(conn),
                // The driver reports a session it can't attach to as an I/O
                // error: expired, failed, or busy in another process.
                Err(err) if err.status == Status::IO => {
                    emit_debug_log_message(format!(
                        "reuse_session: can't attach to session {session_id}, \
                         starting a new one: {}",
                        err.message
                    ));
                    inner.file.forget(&session_id);
                }
                Err(err) => return Err(err),
            }
        }
        let conn = inner.new_sessions.new_connection_with_opts(opts)?;
        inner.file.record(conn.as_ref());
        Ok(conn)
    }

    /// Applies to every database not yet connected, so connections to recorded
    /// sessions see the option too.
    fn set_option(&mut self, key: OptionDatabase, value: OptionValue) -> Result<()> {
        for (_, database) in self.0.recorded.lock().iter_mut() {
            database.set_option(key.clone(), value.clone())?;
        }
        self.0.new_sessions.clone().set_option(key, value)
    }

    // Options and info come from the database that starts new sessions: the
    // others differ only in the session they attach to.
    fn get_option_string(&self, key: OptionDatabase) -> Result<String> {
        self.0.new_sessions.get_option_string(key)
    }
    fn get_option_bytes(&self, key: OptionDatabase) -> Result<Vec<u8>> {
        self.0.new_sessions.get_option_bytes(key)
    }
    fn get_option_int(&self, key: OptionDatabase) -> Result<i64> {
        self.0.new_sessions.get_option_int(key)
    }
    fn get_option_double(&self, key: OptionDatabase) -> Result<f64> {
        self.0.new_sessions.get_option_double(key)
    }
    fn adbc_version(&mut self) -> Result<adbc_core::options::AdbcVersion> {
        self.0.new_sessions.clone().adbc_version()
    }

    fn clone_box(&self) -> Box<dyn Database> {
        Box::new(self.clone())
    }
}

impl DatabaseInfo for SessionReuseDatabase {
    fn get_info(&mut self, info_code: InfoCode) -> Result<Arc<dyn arrow_array::Array>> {
        self.0.new_sessions.clone().get_info(info_code)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Sessions {
    #[serde(default)]
    sessions: BTreeMap<String, Vec<String>>,
}

/// The recorded sessions of one lakehouse.
struct SessionFile {
    path: PathBuf,
    key: String,
}

impl SessionFile {
    fn new(reuse: SessionReuse<'_>) -> Self {
        Self {
            path: PathBuf::from(reuse.file),
            key: format!("{}/{}", reuse.workspace_id, reuse.lakehouse_id),
        }
    }

    fn recorded(&self) -> Vec<String> {
        let recorded = self
            .update(|_| ())
            .map(|mut file| file.sessions.remove(&self.key));
        self.log_err("read", recorded).flatten().unwrap_or_default()
    }

    /// Records the session `conn` started, so a later run can attach to it.
    fn record(&self, conn: &dyn Connection) {
        let key = OptionConnection::Other(spark::livy::SESSION_ID.to_string());
        let session_id = match conn.get_option_string(key) {
            Ok(session_id) if !session_id.is_empty() => session_id,
            Ok(_) => return,
            Err(err) => {
                emit_debug_log_message(format!(
                    "reuse_session: the driver didn't report a session ID: {}",
                    err.message
                ));
                return;
            }
        };
        let result = self.update(|file| {
            let ids = file.sessions.entry(self.key.clone()).or_default();
            if !ids.contains(&session_id) {
                ids.push(session_id.clone());
            }
        });
        self.log_err("update", result);
    }

    /// Drops a session that can't be attached to any more.
    fn forget(&self, session_id: &str) {
        let result = self.update(|file| {
            if let Some(ids) = file.sessions.get_mut(&self.key) {
                ids.retain(|id| id != session_id);
                if ids.is_empty() {
                    file.sessions.remove(&self.key);
                }
            }
        });
        self.log_err("update", result);
    }

    /// Reads the file under a lease (`<file>.lease`, shared by dbt processes),
    /// applies `change` and writes the file back if it changed. Returns the
    /// sessions as they are afterwards.
    fn update(&self, change: impl FnOnce(&mut Sessions)) -> std::io::Result<Sessions> {
        if let Some(dir) = self.path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let mut lease_path = self.path.clone().into_os_string();
        lease_path.push(".lease");
        let _lease = LeaseHandler::try_new(Path::new(&lease_path), LEASE_TIMEOUT)?
            .acquire(LEASE_TTL)
            .map_err(std::io::Error::other)?;
        let text = match std::fs::read_to_string(&self.path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            result => result?,
        };
        // An unreadable file is treated as empty and rewritten.
        let mut sessions: Sessions = serde_json::from_str(&text).unwrap_or_default();
        let before = serde_json::to_string_pretty(&sessions).map_err(std::io::Error::other)?;
        change(&mut sessions);
        let after = serde_json::to_string_pretty(&sessions).map_err(std::io::Error::other)?;
        if after != before {
            std::fs::write(&self.path, after + "\n")?;
        }
        Ok(sessions)
    }

    fn log_err<T>(&self, action: &str, result: std::io::Result<T>) -> Option<T> {
        result
            .inspect_err(|err| {
                emit_debug_log_message(format!(
                    "reuse_session: can't {action} {}: {err}",
                    self.path.display()
                ))
            })
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::NoopConnection;
    use adbc_core::error::Error;

    fn session_file_in(dir: &Path) -> SessionFile {
        SessionFile {
            path: dir.join("target").join("sessions.json"),
            key: "ws/lh".to_string(),
        }
    }

    fn write(file: &SessionFile, ids: &[&str]) {
        file.update(|sessions| {
            sessions.sessions.insert(
                file.key.clone(),
                ids.iter().map(|id| id.to_string()).collect(),
            );
        })
        .unwrap();
    }

    /// A connection attached to session `.0`.
    struct SessionConnection(String);

    impl Connection for SessionConnection {
        fn get_option_string(&self, _: OptionConnection) -> Result<String> {
            Ok(self.0.clone())
        }
        fn new_statement(&mut self) -> Result<Box<dyn dbt_adbc::Statement>> {
            NoopConnection.new_statement()
        }
        fn cancel(&mut self) -> Result<()> {
            Ok(())
        }
        fn commit(&mut self) -> Result<()> {
            Ok(())
        }
        fn rollback(&mut self) -> Result<()> {
            Ok(())
        }
    }

    /// Connects to session `.0`, or fails with status `.1`.
    #[derive(Clone)]
    struct FakeDatabase(&'static str, Option<Status>);

    impl DatabaseInfo for FakeDatabase {
        fn get_info(&mut self, _: InfoCode) -> Result<Arc<dyn arrow_array::Array>> {
            unimplemented!()
        }
    }

    impl Database for FakeDatabase {
        fn new_connection(&self) -> Result<Box<dyn Connection>> {
            self.new_connection_with_opts(Vec::new())
        }
        fn new_connection_with_opts(
            &self,
            _: Vec<(OptionConnection, OptionValue)>,
        ) -> Result<Box<dyn Connection>> {
            match self.1 {
                Some(status) => Err(Error::with_message_and_status("failed", status)),
                None => Ok(Box::new(SessionConnection(self.0.to_string()))),
            }
        }
        fn set_option(&mut self, _: OptionDatabase, _: OptionValue) -> Result<()> {
            unimplemented!()
        }
        fn get_option_string(&self, _: OptionDatabase) -> Result<String> {
            unimplemented!()
        }
        fn get_option_bytes(&self, _: OptionDatabase) -> Result<Vec<u8>> {
            unimplemented!()
        }
        fn get_option_int(&self, _: OptionDatabase) -> Result<i64> {
            unimplemented!()
        }
        fn get_option_double(&self, _: OptionDatabase) -> Result<f64> {
            unimplemented!()
        }
        fn clone_box(&self) -> Box<dyn Database> {
            Box::new(self.clone())
        }
    }

    fn session_of(conn: Result<Box<dyn Connection>>) -> String {
        conn.unwrap()
            .get_option_string(OptionConnection::Other(String::new()))
            .unwrap()
    }

    #[test]
    fn connections_take_recorded_sessions_then_start_new_ones() {
        let dir = tempfile::tempdir().unwrap();
        let file = session_file_in(dir.path());
        write(&file, &["kept", "expired", "alive"]);
        let database = SessionReuseDatabase::new(
            session_file_in(dir.path()),
            Box::new(FakeDatabase("new", None)),
            vec![
                (
                    "expired".into(),
                    Box::new(FakeDatabase("", Some(Status::IO))),
                ),
                ("alive".into(), Box::new(FakeDatabase("alive", None))),
            ],
        );

        assert_eq!(session_of(database.new_connection()), "alive");
        // An expired session is forgotten, and a new one recorded instead.
        assert_eq!(session_of(database.new_connection()), "new");
        assert_eq!(file.recorded(), ["kept", "alive", "new"]);
        // Every recorded session is taken: start new ones.
        assert_eq!(session_of(database.new_connection()), "new");
    }

    #[test]
    fn other_errors_are_returned_and_keep_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let file = session_file_in(dir.path());
        write(&file, &["s-1"]);
        let database = SessionReuseDatabase::new(
            session_file_in(dir.path()),
            Box::new(FakeDatabase("new", None)),
            vec![(
                "s-1".into(),
                Box::new(FakeDatabase("", Some(Status::Unauthenticated))),
            )],
        );
        assert!(database.new_connection().is_err());
        assert_eq!(file.recorded(), ["s-1"]);
    }

    #[test]
    fn keeps_other_lakehouses_and_survives_a_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = session_file_in(dir.path());
        std::fs::create_dir_all(file.path.parent().unwrap()).unwrap();
        std::fs::write(&file.path, "not json").unwrap();
        assert!(file.recorded().is_empty());
        file.update(|sessions| {
            sessions
                .sessions
                .insert("other/lh".into(), vec!["x".into()]);
        })
        .unwrap();
        write(&file, &["s-1"]);
        file.forget("s-1");
        let sessions = file.update(|_| ()).unwrap().sessions;
        assert_eq!(sessions.get("other/lh"), Some(&vec!["x".to_string()]));
        assert_eq!(sessions.get(&file.key), None);
    }
}
