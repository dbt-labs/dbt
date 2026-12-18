//! Reuse of Fabric Livy sessions across dbt runs (`reuse_session`, Fabric
//! Lakehouse).
//!
//! Starting a Fabric Livy session takes ~20s, which dominates short runs. With
//! `reuse_session: true` sessions outlive their connections (`dbt-auth` sets
//! the driver's `release_session=false`), and dbt finds them again by name
//! through the Fabric API. Nothing is stored locally.
//!
//! - A session is named `dbt-<hash>-<slot>`. The hash covers everything a
//!   session is created with (endpoint, kind, Spark conf), so a session is
//!   only reused by runs with the same settings. Each connection of a run
//!   takes the next slot, so concurrent connections never share a session.
//! - When the first connection opens, one request lists the sessions with
//!   this run's name prefix that belong to the identity dbt runs as. Each
//!   connection attaches to the oldest idle session of its slot, runs `RESET`
//!   and drops the temporary views the last run left, or else creates a
//!   session with its slot's name.
//! - Fabric ends unused sessions at its idle timeout.
//!
//! The driver attaches to the session named by its database's
//! `spark.livy.session_id` when a connection opens, so each session gets a
//! driver database of its own. Whatever stops reuse (no token, the Fabric API
//! failing, a session that can't be attached to) falls back to a session the
//! driver creates and ends with its connection, as without `reuse_session`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use adbc_core::error::{Error, Result, Status};
use adbc_core::options::{AdbcVersion, InfoCode, OptionConnection, OptionDatabase, OptionValue};
use arrow_array::Array as _;
use arrow_array::cast::AsArray;
use dbt_adapter_core::AdapterType;
use dbt_adbc::database::DatabaseInfo;
use dbt_adbc::driver::AdbcDriver;
use dbt_adbc::{Backend, Connection, Database, Driver, LoadStrategy, spark};
use dbt_auth::{AdapterConfig, FabricToken, SessionReuse};
use dbt_common::tracing::dbt_emit::emit_debug_log_message;
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};

type DatabaseOpts = Vec<(OptionDatabase, OptionValue)>;
type ConnectionOpts = Vec<(OptionConnection, OptionValue)>;
type NewDatabase = Box<dyn Fn(DatabaseOpts) -> Result<Box<dyn Database>> + Send + Sync>;

/// The Fabric API returns at most 100 sessions a page (`$top` above is refused).
const PAGE_SIZE: usize = 100;
/// Ended sessions stay listed under their name; stop paging well before a
/// slow start turns into a slow run.
const MAX_LISTED: usize = 2_000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Entra tokens last an hour or more; refresh well before that.
const TOKEN_MAX_AGE: Duration = Duration::from_secs(30 * 60);

/// Creates the database for `opts`: a [`SessionReuseDatabase`] when the
/// profile has `reuse_session`, otherwise the driver's own.
pub(crate) fn new_database(
    adapter_type: AdapterType,
    driver: &mut Box<dyn Driver>,
    opts: DatabaseOpts,
    config: &AdapterConfig,
) -> Result<Box<dyn Database>> {
    // dbt platform credentials load the bridge driver, which doesn't attach
    // to sessions by ID.
    let reuse = match adapter_type {
        AdapterType::Spark => {
            !config.use_dbt_cloud_credentials() && SessionReuse::from_config(config).is_some()
        }
        _ => false,
    };
    let settings = SessionSettings::from_opts(&opts).filter(|_| reuse);
    let Some(settings) = settings else {
        return driver.new_database_with_opts(opts);
    };
    let fallback = driver.new_database_with_opts(released(opts.clone()))?;
    let config = config.clone();
    let api = FabricLivyApi::new(
        settings.base_url.clone(),
        Box::new(move || {
            let reuse = SessionReuse::from_config(&config)
                .ok_or_else(|| "the profile has no reuse_session".to_string())?;
            reuse
                .access_token()
                .map_err(|err| crate::errors::auth_error_to_adapter_error(err).to_string())
        }),
    );
    // `driver` is only lent while this database is created, so the databases
    // of sessions found later load the driver again. Loaded drivers are
    // cached, so this is the driver the engine loaded: Spark without dbt
    // platform credentials always loads with `LoadStrategy::CdnCache` (see
    // `AdbcEngine::load_driver_and_configure_database`).
    let new_database: NewDatabase = Box::new(|opts| {
        AdbcDriver::try_load_dynamic(
            Backend::Spark,
            AdbcVersion::default(),
            LoadStrategy::CdnCache,
        )?
        .new_database_with_opts(opts)
    });
    Ok(Box::new(SessionReuseDatabase::new(
        opts,
        fallback,
        new_database,
        Box::new(api),
        settings,
    )))
}

/// `opts` for sessions that end with their connection: without
/// `release_session=false`, the driver's default.
fn released(opts: DatabaseOpts) -> DatabaseOpts {
    opts.into_iter()
        .filter(|(key, _)| !is_other(key, spark::livy::RELEASE_SESSION))
        .collect()
}

fn is_other(key: &OptionDatabase, name: &str) -> bool {
    matches!(key, OptionDatabase::Other(key) if key == name)
}

/// What a session is created with: what the driver itself would send.
#[derive(Debug, Clone, PartialEq)]
struct SessionSettings {
    /// The Livy API of the lakehouse, like the driver's `host + base_url`.
    base_url: String,
    kind: String,
    /// The `spark.opt.*` options, without the prefix.
    conf: BTreeMap<String, String>,
}

impl SessionSettings {
    fn from_opts(opts: &DatabaseOpts) -> Option<Self> {
        let get = |name: &str| {
            opts.iter().rev().find_map(|(key, value)| match value {
                OptionValue::String(value) if is_other(key, name) => Some(value.as_str()),
                _ => None,
            })
        };
        let base_url = format!(
            "{}{}",
            get(spark::HOST)?,
            get(spark::livy::BASE_URL).unwrap_or_default()
        );
        let conf = opts
            .iter()
            .filter_map(|(key, value)| match (key, value) {
                (OptionDatabase::Other(key), OptionValue::String(value)) => key
                    .strip_prefix(spark::SESSION_CONFIG_PREFIX)
                    .map(|key| (key.to_string(), value.clone())),
                _ => None,
            })
            .collect();
        Some(Self {
            base_url,
            kind: get(spark::livy::SESSION_KIND)?.to_string(),
            conf,
        })
    }

    /// `dbt-<hash>-`, the start of the name of every session these settings
    /// create. The hash has a fixed length, so no prefix starts another. It
    /// only tells settings apart (MD5 is not used for security here).
    fn name_prefix(&self) -> String {
        let mut key = format!("{}\n{}\n", self.base_url, self.kind);
        for (name, value) in &self.conf {
            key.push_str(&format!("{name}={value}\n"));
        }
        let hash = format!("{:x}", md5::compute(key));
        format!("dbt-{}-", &hash[..12])
    }

    /// The body of a session create, like the driver's own (`openSession` in
    /// adbc-spark `go/internal/livyimpl/client.go`), with a name. `None` when
    /// a core count isn't a number, which the driver refuses too.
    fn create_body(&self, name: &str) -> Option<Value> {
        let mut body = json!({ "name": name, "kind": self.kind });
        if !self.conf.is_empty() {
            body["conf"] = json!(self.conf);
        }
        for (conf, field) in [
            ("spark.executor.cores", "executorCores"),
            ("spark.driver.cores", "driverCores"),
        ] {
            if let Some(cores) = self.conf.get(conf) {
                body[field] = json!(cores.parse::<u16>().ok()?);
            }
        }
        for (conf, field) in [
            ("spark.executor.memory", "executorMemory"),
            ("spark.driver.memory", "driverMemory"),
        ] {
            if let Some(memory) = self.conf.get(conf) {
                body[field] = json!(memory);
            }
        }
        Some(body)
    }
}

/// A Livy session, as the Fabric API lists it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LivySession {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    livy_state: String,
    /// ISO 8601 in UTC, so its text sorts by time.
    #[serde(default)]
    submitted_at: String,
}

/// The Fabric API calls session reuse makes: a trait so tests can fake Fabric.
trait LivyApi: Send + Sync {
    /// The sessions whose name starts with `prefix` and that belong to the
    /// identity dbt runs as.
    fn list(&self, prefix: &str) -> std::result::Result<Vec<LivySession>, String>;
    /// Creates a session and returns its ID.
    fn create(&self, body: &Value) -> std::result::Result<String, String>;
    fn delete(&self, session_id: &str) -> std::result::Result<(), String>;
}

type TokenSource = Box<dyn Fn() -> std::result::Result<FabricToken, String> + Send + Sync>;

/// The Fabric Livy API, called with a token for the driver's identity.
struct FabricLivyApi {
    base_url: String,
    /// Gets a new token, for the same identity as the driver's.
    new_token: TokenSource,
    agent: ureq::Agent,
    token: Mutex<Option<(FabricToken, Instant)>>,
}

impl FabricLivyApi {
    fn new(base_url: String, new_token: TokenSource) -> Self {
        let agent = ureq::Agent::config_builder()
            .tls_config(dbt_adbc::install::build_tls_config())
            .http_status_as_error(false)
            .timeout_global(Some(REQUEST_TIMEOUT))
            .build()
            .into();
        Self {
            base_url,
            new_token,
            agent,
            token: Mutex::new(None),
        }
    }

    fn token(&self) -> std::result::Result<FabricToken, String> {
        let mut cached = self.token.lock();
        match &*cached {
            Some((token, at)) if at.elapsed() < TOKEN_MAX_AGE => return Ok(token.clone()),
            _ => {}
        }
        let token = (self.new_token)()?;
        *cached = Some((token.clone(), Instant::now()));
        Ok(token)
    }

    fn send(
        &self,
        request: ureq::RequestBuilder<ureq::typestate::WithoutBody>,
        token: &FabricToken,
    ) -> std::result::Result<Value, String> {
        let response = request
            .header("Authorization", &format!("Bearer {}", token.access_token))
            .call();
        read_json(response)
    }
}

fn read_json(
    response: std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> std::result::Result<Value, String> {
    let mut response = response.map_err(|err| err.to_string())?;
    let status = response.status();
    let body = response
        .body_mut()
        .read_to_string()
        .map_err(|err| err.to_string())?;
    if !status.is_success() {
        return Err(format!("HTTP {status}: {body}"));
    }
    if body.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&body).map_err(|err| err.to_string())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionPage {
    #[serde(default)]
    items: Vec<LivySession>,
    #[serde(default)]
    total_count_of_matched_items: usize,
}

impl LivyApi for FabricLivyApi {
    fn list(&self, prefix: &str) -> std::result::Result<Vec<LivySession>, String> {
        let token = self.token()?;
        // `livyState` can only be filtered on alone, so dbt checks it.
        let filter = format!(
            "startswith(name,'{prefix}') and submitterId eq '{}'",
            token.object_id
        );
        let mut sessions = Vec::new();
        loop {
            let url = format!(
                "{}/sessions?$filter={}&$top={PAGE_SIZE}&$skip={}",
                self.base_url,
                percent_encode(&filter),
                sessions.len()
            );
            let page: SessionPage =
                serde_json::from_value(self.send(self.agent.get(&url), &token)?)
                    .map_err(|err| err.to_string())?;
            let listed = page.items.len();
            sessions.extend(page.items);
            if listed == 0
                || sessions.len() >= page.total_count_of_matched_items
                || sessions.len() >= MAX_LISTED
            {
                return Ok(sessions);
            }
        }
    }

    fn create(&self, body: &Value) -> std::result::Result<String, String> {
        let token = self.token()?;
        let response = self
            .agent
            .post(&format!("{}/sessions", self.base_url))
            .header("Authorization", &format!("Bearer {}", token.access_token))
            .send_json(body);
        let created = read_json(response)?;
        created["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| format!("no session ID in {created}"))
    }

    fn delete(&self, session_id: &str) -> std::result::Result<(), String> {
        let token = self.token()?;
        let url = format!("{}/sessions/{}", self.base_url, percent_encode(session_id));
        self.send(self.agent.delete(&url), &token).map(|_| ())
    }
}

/// Percent-encodes everything but the URL-safe characters.
fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// The idle sessions of each slot, oldest first.
fn idle_by_slot(sessions: Vec<LivySession>, prefix: &str) -> BTreeMap<usize, Vec<String>> {
    let mut by_slot: BTreeMap<usize, Vec<LivySession>> = BTreeMap::new();
    for session in sessions {
        let slot = session
            .name
            .strip_prefix(prefix)
            .and_then(|slot| slot.parse().ok());
        if let Some(slot) = slot.filter(|_| session.livy_state == "idle") {
            by_slot.entry(slot).or_default().push(session);
        }
    }
    by_slot
        .into_iter()
        .map(|(slot, mut sessions)| {
            sessions.sort_by(|a, b| a.submitted_at.cmp(&b.submitted_at));
            (
                slot,
                sessions.into_iter().map(|session| session.id).collect(),
            )
        })
        .collect()
}

/// A database whose connections attach to idle sessions of earlier runs, one
/// session per connection, or create named sessions. Clones share the
/// sessions, like clones of a driver database.
#[derive(Clone)]
pub(crate) struct SessionReuseDatabase(Arc<Inner>);

struct Inner {
    /// The driver's options, which keep sessions alive (`release_session=false`).
    opts: DatabaseOpts,
    /// Options set on this database since, for the databases created later.
    set_opts: Mutex<DatabaseOpts>,
    /// Starts a session that ends with its connection, when reuse fails.
    fallback: Box<dyn Database>,
    /// Creates a driver database from options.
    new_database: NewDatabase,
    api: Box<dyn LivyApi>,
    settings: SessionSettings,
    name_prefix: String,
    next_slot: AtomicUsize,
    found: Mutex<Found>,
}

/// The sessions found when the first connection opened.
enum Found {
    NotYet,
    /// Idle sessions by slot, oldest first. A connection takes its slot's.
    Idle(BTreeMap<usize, Vec<String>>),
    /// Fabric couldn't be asked: no session is reused or created this run.
    Unavailable,
}

impl SessionReuseDatabase {
    fn new(
        opts: DatabaseOpts,
        fallback: Box<dyn Database>,
        new_database: NewDatabase,
        api: Box<dyn LivyApi>,
        settings: SessionSettings,
    ) -> Self {
        let name_prefix = settings.name_prefix();
        Self(Arc::new(Inner {
            opts,
            set_opts: Mutex::new(Vec::new()),
            fallback,
            new_database,
            api,
            settings,
            name_prefix,
            next_slot: AtomicUsize::new(0),
            found: Mutex::new(Found::NotYet),
        }))
    }
}

impl Inner {
    /// The idle sessions of `slot`, oldest first, or `None` if Fabric
    /// couldn't be asked. The first call lists the sessions.
    fn idle_sessions(&self, slot: usize) -> Option<Vec<String>> {
        let mut found = self.found.lock();
        if matches!(*found, Found::NotYet) {
            *found = match self.api.list(&self.name_prefix) {
                Ok(sessions) => {
                    let listed: Vec<String> = sessions
                        .iter()
                        .map(|s| format!("{} {} {}", s.id, s.name, s.livy_state))
                        .collect();
                    emit_debug_log_message(format!(
                        "reuse_session: found {} sessions named {}*: [{}]",
                        listed.len(),
                        self.name_prefix,
                        listed.join(", ")
                    ));
                    Found::Idle(idle_by_slot(sessions, &self.name_prefix))
                }
                Err(err) => {
                    emit_debug_log_message(format!(
                        "reuse_session: can't list the Fabric Livy sessions, \
                         so this run doesn't reuse sessions: {err}"
                    ));
                    Found::Unavailable
                }
            };
        }
        match &mut *found {
            Found::Idle(by_slot) => Some(by_slot.remove(&slot).unwrap_or_default()),
            Found::NotYet | Found::Unavailable => None,
        }
    }

    /// A connection to `session_id`, through a driver database of its own.
    fn attach(&self, session_id: &str, opts: ConnectionOpts) -> Result<Box<dyn Connection>> {
        let mut db_opts = self.opts.clone();
        db_opts.extend(self.set_opts.lock().iter().cloned());
        db_opts.push((
            OptionDatabase::Other(spark::livy::SESSION_ID.to_string()),
            OptionValue::String(session_id.to_string()),
        ));
        (self.new_database)(db_opts)?.new_connection_with_opts(opts)
    }

    /// Creates a session named for `slot` and connects to it.
    fn create(
        &self,
        slot: usize,
        opts: ConnectionOpts,
    ) -> std::result::Result<Box<dyn Connection>, String> {
        let name = format!("{}{slot}", self.name_prefix);
        let body = self
            .settings
            .create_body(&name)
            .ok_or_else(|| "a Spark core count is not a number".to_string())?;
        let session_id = self.api.create(&body)?;
        emit_debug_log_message(format!(
            "reuse_session: created session {session_id} ({name})"
        ));
        self.attach(&session_id, opts).map_err(|err| {
            // Don't leave a session no run will find idle.
            if let Err(delete_err) = self.api.delete(&session_id) {
                emit_debug_log_message(format!(
                    "reuse_session: can't delete session {session_id}: {delete_err}"
                ));
            }
            format!("can't attach to new session {session_id}: {}", err.message)
        })
    }
}

impl Database for SessionReuseDatabase {
    fn new_connection(&self) -> Result<Box<dyn Connection>> {
        self.new_connection_with_opts(Vec::new())
    }

    fn new_connection_with_opts(&self, opts: ConnectionOpts) -> Result<Box<dyn Connection>> {
        let inner = &self.0;
        let slot = inner.next_slot.fetch_add(1, Ordering::Relaxed);
        let Some(idle) = inner.idle_sessions(slot) else {
            return inner.fallback.new_connection_with_opts(opts);
        };
        for session_id in idle {
            match inner.attach(&session_id, opts.clone()) {
                Ok(mut conn) => {
                    emit_debug_log_message(format!(
                        "reuse_session: reusing idle session {session_id} (slot {slot})"
                    ));
                    reset_session(conn.as_mut());
                    return Ok(conn);
                }
                // Busy in another process, or ended since it was listed.
                Err(err) => emit_debug_log_message(format!(
                    "reuse_session: can't attach to session {session_id}: {}",
                    err.message
                )),
            }
        }
        match inner.create(slot, opts.clone()) {
            Ok(conn) => Ok(conn),
            Err(err) => {
                emit_debug_log_message(format!(
                    "reuse_session: can't create a named session, starting one that \
                     ends with the connection: {err}"
                ));
                inner.fallback.new_connection_with_opts(opts)
            }
        }
    }

    /// Applies to the databases created after too.
    fn set_option(&mut self, key: OptionDatabase, value: OptionValue) -> Result<()> {
        {
            let mut set_opts = self.0.set_opts.lock();
            set_opts.retain(|(set, _)| set != &key);
            set_opts.push((key.clone(), value.clone()));
        }
        self.0.fallback.clone().set_option(key, value)
    }

    // Options and info come from the fallback database: the others differ
    // only in the session they attach to.
    fn get_option_string(&self, key: OptionDatabase) -> Result<String> {
        self.0.fallback.get_option_string(key)
    }
    fn get_option_bytes(&self, key: OptionDatabase) -> Result<Vec<u8>> {
        self.0.fallback.get_option_bytes(key)
    }
    fn get_option_int(&self, key: OptionDatabase) -> Result<i64> {
        self.0.fallback.get_option_int(key)
    }
    fn get_option_double(&self, key: OptionDatabase) -> Result<f64> {
        self.0.fallback.get_option_double(key)
    }
    fn adbc_version(&mut self) -> Result<AdbcVersion> {
        self.0.fallback.clone().adbc_version()
    }

    fn clone_box(&self) -> Box<dyn Database> {
        Box::new(self.clone())
    }
}

impl DatabaseInfo for SessionReuseDatabase {
    fn get_info(&mut self, info_code: InfoCode) -> Result<Arc<dyn arrow_array::Array>> {
        self.0.fallback.clone().get_info(info_code)
    }
}

/// A reused session still has the Spark settings and temporary views of the
/// run that used it last. Best effort: a failure is logged, not returned.
fn reset_session(conn: &mut dyn Connection) {
    let reset = execute_update(conn, "RESET").and_then(|()| {
        for view in temporary_views(conn)? {
            let view = view.replace('`', "``");
            execute_update(conn, &format!("DROP VIEW IF EXISTS `{view}`"))?;
        }
        Ok(())
    });
    if let Err(err) = reset {
        emit_debug_log_message(format!(
            "reuse_session: can't reset a reused session: {}",
            err.message
        ));
    }
}

fn execute_update(conn: &mut dyn Connection, sql: &str) -> Result<()> {
    let mut statement = conn.new_statement()?;
    statement.set_sql_query(sql)?;
    statement.execute_update().map(|_| ())
}

/// The temporary views of the session: `SHOW VIEWS` lists them with any
/// current schema.
fn temporary_views(conn: &mut dyn Connection) -> Result<Vec<String>> {
    let mut statement = conn.new_statement()?;
    statement.set_sql_query("SHOW VIEWS")?;
    let mut views = Vec::new();
    for batch in statement.execute()? {
        let batch =
            batch.map_err(|err| Error::with_message_and_status(err.to_string(), Status::IO))?;
        let names = batch
            .column_by_name("viewName")
            .and_then(|names| names.as_string_opt::<i32>());
        let temporary = batch
            .column_by_name("isTemporary")
            .and_then(|temporary| temporary.as_boolean_opt());
        let (Some(names), Some(temporary)) = (names, temporary) else {
            continue;
        };
        for row in 0..batch.num_rows() {
            if temporary.is_valid(row) && temporary.value(row) && names.is_valid(row) {
                views.push(names.value(row).to_string());
            }
        }
    }
    Ok(views)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::NoopConnection;

    fn settings() -> SessionSettings {
        SessionSettings {
            base_url: "https://api.fabric.microsoft.com/v1/workspaces/ws/lakehouses/lh/livyapi/versions/2023-12-01".into(),
            kind: "sql".into(),
            conf: BTreeMap::from([("spark.sql.shuffle.partitions".into(), "8".into())]),
        }
    }

    fn session(id: &str, name: &str, state: &str, submitted_at: &str) -> LivySession {
        LivySession {
            id: id.into(),
            name: name.into(),
            livy_state: state.into(),
            submitted_at: submitted_at.into(),
        }
    }

    /// Fabric with `sessions` listed; creates return `created-<n>`.
    #[derive(Default)]
    struct FakeFabric {
        sessions: Option<Vec<LivySession>>,
        create_fails: bool,
        created: Mutex<Vec<Value>>,
        deleted: Mutex<Vec<String>>,
    }

    impl LivyApi for Arc<FakeFabric> {
        fn list(&self, _prefix: &str) -> std::result::Result<Vec<LivySession>, String> {
            self.sessions.clone().ok_or_else(|| "no token".to_string())
        }
        fn create(&self, body: &Value) -> std::result::Result<String, String> {
            if self.create_fails {
                return Err("HTTP 500".into());
            }
            let mut created = self.created.lock();
            created.push(body.clone());
            Ok(format!("created-{}", created.len()))
        }
        fn delete(&self, session_id: &str) -> std::result::Result<(), String> {
            self.deleted.lock().push(session_id.to_string());
            Ok(())
        }
    }

    /// A connection to session `.0`.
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

    /// Connects to session `.0`, or fails if it's `None`.
    #[derive(Clone)]
    struct FakeDatabase(Option<String>);

    impl DatabaseInfo for FakeDatabase {
        fn get_info(&mut self, _: InfoCode) -> Result<Arc<dyn arrow_array::Array>> {
            unimplemented!()
        }
    }

    impl Database for FakeDatabase {
        fn new_connection(&self) -> Result<Box<dyn Connection>> {
            self.new_connection_with_opts(Vec::new())
        }
        fn new_connection_with_opts(&self, _: ConnectionOpts) -> Result<Box<dyn Connection>> {
            match &self.0 {
                Some(session) => Ok(Box::new(SessionConnection(session.clone()))),
                None => Err(Error::with_message_and_status(
                    "[spark] session failed to start: unexpected session state: busy",
                    Status::IO,
                )),
            }
        }
        fn set_option(&mut self, _: OptionDatabase, _: OptionValue) -> Result<()> {
            Ok(())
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

    /// A database whose driver databases attach to any session but those in
    /// `unattachable`.
    fn database(
        fabric: &Arc<FakeFabric>,
        unattachable: &'static [&'static str],
    ) -> SessionReuseDatabase {
        let new_database: NewDatabase = Box::new(move |opts| {
            let session = opts.iter().find_map(|(key, value)| match value {
                OptionValue::String(id) if is_other(key, spark::livy::SESSION_ID) => {
                    Some(id.clone())
                }
                _ => None,
            });
            let session = session.expect("a session ID");
            let attachable = !unattachable.contains(&session.as_str());
            Ok(Box::new(FakeDatabase(attachable.then_some(session))))
        });
        SessionReuseDatabase::new(
            Vec::new(),
            Box::new(FakeDatabase(Some("fallback".into()))),
            new_database,
            Box::new(fabric.clone()),
            settings(),
        )
    }

    fn session_of(conn: Result<Box<dyn Connection>>) -> String {
        conn.unwrap()
            .get_option_string(OptionConnection::Other(String::new()))
            .unwrap()
    }

    #[test]
    fn connections_take_the_oldest_idle_session_of_their_slot() {
        let prefix = settings().name_prefix();
        let fabric = Arc::new(FakeFabric {
            sessions: Some(vec![
                session(
                    "slot0-new",
                    &format!("{prefix}0"),
                    "idle",
                    "2026-12-18T09:40:22.73+00:00",
                ),
                session(
                    "slot0-old",
                    &format!("{prefix}0"),
                    "idle",
                    "2026-12-18T09:23:23.98+00:00",
                ),
                session(
                    "slot0-ended",
                    &format!("{prefix}0"),
                    "killed",
                    "2026-12-17T01:00:00.00+00:00",
                ),
                session(
                    "slot1",
                    &format!("{prefix}1"),
                    "idle",
                    "2026-12-18T09:00:00.00+00:00",
                ),
                session(
                    "other",
                    "dbt-0123456789ab-2",
                    "idle",
                    "2026-12-18T09:00:00.00+00:00",
                ),
            ]),
            ..Default::default()
        });
        let database = database(&fabric, &[]);
        assert_eq!(session_of(database.new_connection()), "slot0-old");
        assert_eq!(session_of(database.new_connection()), "slot1");
        // Slot 2 has no idle session: create one with the slot's name.
        assert_eq!(session_of(database.new_connection()), "created-1");
        let created = fabric.created.lock();
        assert_eq!(created[0]["name"], json!(format!("{prefix}2")));
        assert_eq!(created[0]["kind"], json!("sql"));
        assert_eq!(
            created[0]["conf"]["spark.sql.shuffle.partitions"],
            json!("8")
        );
    }

    #[test]
    fn a_session_that_cant_be_attached_to_is_skipped() {
        let prefix = settings().name_prefix();
        let fabric = Arc::new(FakeFabric {
            sessions: Some(vec![
                session(
                    "busy",
                    &format!("{prefix}0"),
                    "idle",
                    "2026-12-18T09:00:00+00:00",
                ),
                session(
                    "free",
                    &format!("{prefix}0"),
                    "idle",
                    "2026-12-18T09:10:00+00:00",
                ),
            ]),
            ..Default::default()
        });
        let database = database(&fabric, &["busy"]);
        assert_eq!(session_of(database.new_connection()), "free");
    }

    #[test]
    fn falls_back_to_a_session_that_ends_with_its_connection() {
        // Fabric can't be asked (no token): no session is created either.
        let fabric = Arc::new(FakeFabric::default());
        let database = database(&fabric, &[]);
        assert_eq!(session_of(database.new_connection()), "fallback");
        assert!(fabric.created.lock().is_empty());

        // Creating fails.
        let fabric = Arc::new(FakeFabric {
            sessions: Some(Vec::new()),
            create_fails: true,
            ..Default::default()
        });
        assert_eq!(session_of(database_new(&fabric, &[])), "fallback");

        // The new session can't be attached to: it is deleted.
        let fabric = Arc::new(FakeFabric {
            sessions: Some(Vec::new()),
            ..Default::default()
        });
        assert_eq!(
            session_of(database_new(&fabric, &["created-1"])),
            "fallback"
        );
        assert_eq!(*fabric.deleted.lock(), ["created-1"]);
    }

    fn database_new(
        fabric: &Arc<FakeFabric>,
        unattachable: &'static [&'static str],
    ) -> Result<Box<dyn Connection>> {
        database(fabric, unattachable).new_connection()
    }

    #[test]
    fn settings_come_from_the_driver_options() {
        let other = |key: &str, value: &str| {
            (
                OptionDatabase::Other(key.into()),
                OptionValue::String(value.into()),
            )
        };
        let opts = vec![
            other(spark::HOST, "https://api.fabric.microsoft.com"),
            other(
                spark::livy::BASE_URL,
                "/v1/workspaces/ws/lakehouses/lh/livyapi/versions/2023-12-01",
            ),
            other(spark::livy::SESSION_KIND, "sql"),
            other(spark::livy::RELEASE_SESSION, "false"),
            other("spark.opt.spark.executor.cores", "4"),
            other("spark.opt.spark.executor.memory", "28g"),
        ];
        let settings = SessionSettings::from_opts(&opts).unwrap();
        assert_eq!(
            settings.base_url,
            "https://api.fabric.microsoft.com/v1/workspaces/ws/lakehouses/lh/livyapi/versions/2023-12-01"
        );
        let body = settings.create_body("dbt-x-0").unwrap();
        assert_eq!(body["executorCores"], json!(4));
        assert_eq!(body["executorMemory"], json!("28g"));
        assert_eq!(body["conf"]["spark.executor.cores"], json!("4"));
        // Sessions that end with their connection: the driver's default.
        assert!(
            !released(opts)
                .iter()
                .any(|(key, _)| is_other(key, spark::livy::RELEASE_SESSION))
        );
    }

    #[test]
    fn the_name_prefix_follows_the_settings() {
        let prefix = settings().name_prefix();
        assert!(prefix.starts_with("dbt-") && prefix.ends_with('-'));
        assert_eq!(prefix.len(), "dbt-".len() + 12 + 1);
        assert_eq!(prefix, settings().name_prefix());
        let mut changed = settings();
        changed
            .conf
            .insert("spark.sql.shuffle.partitions".into(), "16".into());
        assert_ne!(changed.name_prefix(), prefix);
    }

    /// Answers one request per connection with `responses`, in order, and
    /// returns the requests (head and body) it got.
    fn serve(responses: Vec<(u16, String)>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut request = String::new();
                let mut content_length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        content_length = length.trim().parse().unwrap();
                    }
                    request.push_str(&line);
                }
                let mut request_body = vec![0; content_length];
                reader.read_exact(&mut request_body).unwrap();
                request.push_str(&String::from_utf8(request_body).unwrap());
                requests.push(request);
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
            requests
        });
        (base_url, server)
    }

    fn api(base_url: String) -> FabricLivyApi {
        FabricLivyApi::new(
            base_url,
            Box::new(|| {
                Ok(FabricToken {
                    access_token: "token".into(),
                    object_id: "owner-oid".into(),
                })
            }),
        )
    }

    #[test]
    fn lists_every_page_of_the_owners_sessions() {
        let page = |ids: std::ops::Range<usize>| {
            let items: Vec<Value> = ids
                .map(|i| json!({ "id": format!("s{i}"), "name": "dbt-x-0", "livyState": "killed" }))
                .collect();
            json!({ "items": items, "totalCountOfMatchedItems": 101, "pageSize": 100 }).to_string()
        };
        let (base_url, server) = serve(vec![(200, page(0..100)), (200, page(100..101))]);
        let sessions = api(base_url).list("dbt-x-").unwrap();
        assert_eq!(sessions.len(), 101);
        assert_eq!(sessions[100].id, "s100");
        let requests = server.join().unwrap();
        let filter = "$filter=startswith%28name%2C%27dbt-x-%27%29%20and%20submitterId%20eq%20%27owner-oid%27";
        assert!(requests[0].starts_with(&format!("GET /sessions?{filter}&$top=100&$skip=0 ")));
        assert!(requests[1].starts_with(&format!("GET /sessions?{filter}&$top=100&$skip=100 ")));
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains("authorization: bearer token")
        );
    }

    #[test]
    fn creates_a_session_and_reports_fabric_errors() {
        let (base_url, server) = serve(vec![
            (
                202,
                json!({ "id": "new-id", "artifactId": "lh" }).to_string(),
            ),
            (401, json!({ "errorCode": "Unauthorized" }).to_string()),
        ]);
        let api = api(base_url);
        let body = json!({ "name": "dbt-x-0", "kind": "sql" });
        assert_eq!(api.create(&body).unwrap(), "new-id");
        let err = api.list("dbt-x-").unwrap_err();
        assert!(err.starts_with("HTTP 401"), "{err}");
        let requests = server.join().unwrap();
        assert!(requests[0].starts_with("POST /sessions "));
        let sent = &requests[0][requests[0].find('{').unwrap()..];
        assert_eq!(serde_json::from_str::<Value>(sent).unwrap(), body);
    }

    #[test]
    fn percent_encodes_a_filter() {
        assert_eq!(
            percent_encode("startswith(name,'dbt-ab-') and submitterId eq 'x'"),
            "startswith%28name%2C%27dbt-ab-%27%29%20and%20submitterId%20eq%20%27x%27"
        );
    }
}
