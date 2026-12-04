use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use adbc_core::options::{OptionDatabase, OptionValue};
use arrow_array::cast::AsArray;
use arrow_array::{Array, RecordBatch};
use arrow_schema::Schema;
use minijinja::State;
use parking_lot::{Mutex, RwLock};

use dbt_adapter_core::AdapterType;
use dbt_adapter_engine::Options;
use dbt_adapter_engine::behavior::make_behavior;
use dbt_adapter_engine::clickhouse::ClickHouseCapabilities;
use dbt_adapter_engine::databricks;
use dbt_adapter_engine::noop_connection::NoopConnection;
use dbt_adbc::*;
use dbt_agate::hashers::IdentityBuildHasher;
use dbt_auth::{AdapterConfig, Auth, AuthError};
use dbt_common::AdapterResult;
use dbt_common::behavior_flags::Behavior;
use dbt_common::cancellation::CancellationToken;
use dbt_common::tracing::dbt_emit::emit_debug_log_message;
use dbt_common::tracing::emit::{create_info_span, emit_trace_event};
use dbt_common::tracing::layers::tui_layer::TuiSuspendProgressBars;
use dbt_schemas::schemas::common::ResolvedQuoting;
use dbt_telemetry::AdapterConnectionOpen;

use crate::cache::RelationCache;
use crate::engine::adapter_engine::*;
use crate::engine::query_comment::QueryCommentConfig;
use crate::engine::retry::{ConnectionRetryPolicy, QueryRetryPolicy};
use crate::errors::{
    AdapterError, AdapterErrorKind, adbc_error_to_adapter_error, arrow_error_to_adapter_error,
    is_bridge_adbc_error,
};
use crate::sql_types::TypeOps;
use crate::stmt_splitter::StmtSplitter;

#[derive(Default)]
pub struct DatabaseMap {
    inner: HashMap<database::Fingerprint, Box<dyn Database>, IdentityBuildHasher>,
}

/// Database option the Bridge driver reads the platform token from, both when
/// the database is built and on each refresh.
const PLATFORM_TOKEN_OPTION: &str = "dbt_cloud.token";

/// How long before a platform token expires to start pushing a fresh one.
const PLATFORM_TOKEN_REFRESH_SKEW: Duration = Duration::from_secs(5 * 60);

fn is_platform_token_option(key: &OptionDatabase) -> bool {
    matches!(key, OptionDatabase::Other(name) if name == PLATFORM_TOKEN_OPTION)
}

fn platform_token(opts: &[(OptionDatabase, OptionValue)]) -> Option<&str> {
    opts.iter().find_map(|(key, value)| match value {
        OptionValue::String(token) if is_platform_token_option(key) => Some(token.as_str()),
        _ => None,
    })
}

/// Fingerprints database options without the platform token. The token rotates
/// during a run and is pushed into the existing database instead, so a new
/// token must not select a new database or orphan parked connections.
pub(crate) fn config_fingerprint(opts: &[(OptionDatabase, OptionValue)]) -> database::Fingerprint {
    database::Builder::fingerprint(
        opts.iter()
            .filter(|(key, _)| !is_platform_token_option(key)),
    )
}

/// When to resolve the platform credential again. `None` means never, for
/// credentials that don't expire.
///
/// The resolver returns its cached token until that token expires, so a check
/// inside the skew can get the same token back. The next check then waits for
/// the expiry itself, when the resolver must refresh.
fn next_platform_token_refresh(
    expires_at: Option<SystemTime>,
    now: SystemTime,
) -> Option<SystemTime> {
    let expires_at = expires_at?;
    let early = expires_at
        .checked_sub(PLATFORM_TOKEN_REFRESH_SKEW)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    Some(if early > now {
        early
    } else if expires_at > now {
        expires_at
    } else {
        now + PLATFORM_TOKEN_REFRESH_SKEW
    })
}

/// Resolves and pushes a fresh platform token once `refresh_at` is due. State
/// is only advanced after a successful push, so a failure retries on the next
/// call.
fn refresh_platform_token(
    refresh_at: &mut Option<SystemTime>,
    now: SystemTime,
    resolve: impl FnOnce() -> AdapterResult<(String, Option<SystemTime>)>,
    push: impl FnOnce(&str) -> AdapterResult<()>,
) -> AdapterResult<()> {
    if !matches!(*refresh_at, Some(at) if now >= at) {
        return Ok(());
    }
    let (token, expires_at) = resolve()?;
    push(&token)?;
    *refresh_at = next_platform_token_refresh(expires_at, now);
    Ok(())
}

fn set_platform_token<'a>(
    databases: impl IntoIterator<Item = &'a mut Box<dyn Database>>,
    token: &str,
) -> AdapterResult<()> {
    for database in databases {
        database
            .set_option(
                OptionDatabase::Other(PLATFORM_TOKEN_OPTION.to_string()),
                OptionValue::String(token.to_string()),
            )
            .map_err(adbc_error_to_adapter_error)?;
    }
    Ok(())
}

/// Operational mode for [`AdbcEngine`].
///
/// Controls how the engine creates connections and executes queries.
#[derive(Debug)]
pub enum EngineMode {
    /// Normal ADBC execution against a live warehouse.
    Live,
    /// Stubbed connections and execution
    Mock,
}

impl EngineMode {
    pub fn has_real_connections(&self) -> bool {
        matches!(self, EngineMode::Live)
    }
}

pub struct AdbcEngine {
    adapter_type: AdapterType,
    /// Auth configurator
    auth: Arc<dyn Auth>,
    /// Configuration
    config: AdapterConfig,
    /// Lazily initialized databases
    configured_databases: RwLock<DatabaseMap>,
    /// Resolved quoting policy
    quoting: ResolvedQuoting,
    /// Query comment config
    query_comment: QueryCommentConfig,
    /// Retry policy for transient query-execution errors.
    query_retry_policy: QueryRetryPolicy,
    /// Type operations (e.g. parsing, formatting) for the dialect this engine is for
    pub type_ops: Arc<dyn TypeOps>,
    /// Statement splitter
    splitter: Arc<dyn StmtSplitter>,
    /// Relation cache - caches warehouse relation metadata to avoid repeated queries
    relation_cache: Arc<RelationCache>,
    /// User overrides for behavior flags from dbt_project.yml
    behavior_flag_overrides: BTreeMap<String, bool>,
    /// Resolved behavior object with user overrides applied
    behavior: Arc<Behavior>,
    /// Controls connection/execution behaviour.
    mode: EngineMode,
    /// The `threads` configuration value from the dbt profile.
    threads: Option<usize>,
    /// Config fingerprint identifying this engine's connections. Used by the
    /// pool to reuse a connection only among engines with an identical
    /// connection configuration (not merely the same engine instance). Lazily
    /// set: `0` until the first real connection is created, then the config
    /// fingerprint of that connection.
    connection_fingerprint: std::sync::atomic::AtomicU64,
    /// `ResolvedCloudConfig::project_id`, forwarded as the `dbt_cloud.project_id`
    /// bridge-adbc driver option alongside whichever credential is resolved.
    dbt_cloud_project_id: Option<String>,
    /// See [`AdapterEngine::clickhouse_capabilities`].
    clickhouse_capabilities: OnceLock<ClickHouseCapabilities>,
    /// When to resolve the platform credential again and push its token into
    /// `configured_databases`. `None` until a database holds an expiring token.
    /// Lock it before `configured_databases`.
    platform_token_refresh_at: Mutex<Option<SystemTime>>,
}

impl AdbcEngine {
    #[allow(clippy::too_many_arguments)]
    fn build(
        adapter_type: AdapterType,
        auth: Arc<dyn Auth>,
        config: AdapterConfig,
        quoting: ResolvedQuoting,
        query_comment: QueryCommentConfig,
        type_ops: Arc<dyn TypeOps>,
        splitter: Arc<dyn StmtSplitter>,
        relation_cache: Arc<RelationCache>,
        behavior_flag_overrides: BTreeMap<String, bool>,
        mode: EngineMode,
        threads: Option<usize>,
        dbt_cloud_project_id: Option<String>,
    ) -> Self {
        let behavior = make_behavior(adapter_type, &behavior_flag_overrides);
        let query_retry_policy = QueryRetryPolicy::new(adapter_type, &config);
        Self {
            adapter_type,
            auth,
            config,
            quoting,
            configured_databases: RwLock::new(DatabaseMap::default()),
            type_ops,
            splitter,
            query_comment,
            query_retry_policy,
            relation_cache,
            behavior_flag_overrides,
            behavior,
            mode,
            threads,
            connection_fingerprint: std::sync::atomic::AtomicU64::new(0),
            dbt_cloud_project_id,
            clickhouse_capabilities: OnceLock::new(),
            platform_token_refresh_at: Mutex::new(None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        adapter_type: AdapterType,
        auth: Arc<dyn Auth>,
        config: AdapterConfig,
        quoting: ResolvedQuoting,
        query_comment: QueryCommentConfig,
        type_ops: Arc<dyn TypeOps>,
        splitter: Arc<dyn StmtSplitter>,
        relation_cache: Arc<RelationCache>,
        behavior_flag_overrides: BTreeMap<String, bool>,
        threads: Option<usize>,
        dbt_cloud_project_id: Option<String>,
    ) -> Self {
        Self::build(
            adapter_type,
            auth,
            config,
            quoting,
            query_comment,
            type_ops,
            splitter,
            relation_cache,
            behavior_flag_overrides,
            EngineMode::Live,
            threads,
            dbt_cloud_project_id,
        )
    }

    /// Create a mock engine that stubs out connections and execution.
    ///
    /// Used for replay modes and test adapters that must never talk to a
    /// real warehouse.
    #[allow(clippy::too_many_arguments)]
    pub fn new_mock(
        adapter_type: AdapterType,
        auth: Arc<dyn Auth>,
        config: AdapterConfig,
        quoting: ResolvedQuoting,
        type_ops: Arc<dyn TypeOps>,
        splitter: Arc<dyn StmtSplitter>,
        relation_cache: Arc<RelationCache>,
        behavior_flag_overrides: BTreeMap<String, bool>,
    ) -> Self {
        Self::build(
            adapter_type,
            auth,
            config,
            quoting,
            QueryCommentConfig::from_query_comment(None, adapter_type, false, None),
            type_ops,
            splitter,
            relation_cache,
            behavior_flag_overrides,
            EngineMode::Mock,
            None,
            None,
        )
    }

    /// Get the engine mode.
    pub fn mode(&self) -> &EngineMode {
        &self.mode
    }

    fn load_driver_and_configure_database(
        &self,
        config: &AdapterConfig,
    ) -> AdapterResult<(Box<dyn Database>, database::Fingerprint)> {
        assert!(
            self.mode.has_real_connections(),
            "load_driver_and_configure_database called in {:?} mode",
            self.mode,
        );
        let use_cloud_credentials = config.use_dbt_cloud_credentials();
        let backend = self.auth.backend();

        let mut platform_token_expires_at = None;
        let database_builder = config
            .build_connection_builder(self.auth.as_ref(), |backend| {
                let (builder, expires_at) = self.configure_cloud_database(backend)?;
                platform_token_expires_at = expires_at;
                Ok(builder)
            })
            .map_err(crate::errors::auth_error_to_adapter_error)?;
        let load_strategy = match (use_cloud_credentials, self.adapter_type) {
            (true, _) => LoadStrategy::Bridge,
            (false, AdapterType::DuckDB) => LoadStrategy::SystemThenCdnCache,
            (false, _) => LoadStrategy::CdnCache,
        };

        // This will load the "bridge" driver if load_strategy is Remote.
        let mut driver = driver::Builder::new(backend, load_strategy)
            .try_load()
            .map_err(adbc_error_to_adapter_error)?;

        // The database is configured only once even if this runs multiple times,
        // unless a different configuration is provided.
        let opts = database_builder.into_iter().collect::<Vec<_>>();
        let fingerprint = config_fingerprint(&opts);
        let token = platform_token(&opts)
            .filter(|_| use_cloud_credentials)
            .map(str::to_owned);
        let database = self.get_or_create_database(&mut driver, opts, fingerprint, config)?;
        if let Some(token) = token {
            // A cached database still holds the token it was created with.
            self.push_platform_token(&token, platform_token_expires_at)?;
        }
        Ok((database, fingerprint))
    }

    fn get_or_create_database(
        &self,
        driver: &mut Box<dyn Driver>,
        opts: Vec<(OptionDatabase, OptionValue)>,
        fingerprint: database::Fingerprint,
        config: &AdapterConfig,
    ) -> AdapterResult<Box<dyn Database>> {
        {
            let read_guard = self.configured_databases.read();
            if let Some(database) = read_guard.inner.get(&fingerprint) {
                return Ok(database.clone());
            }
        }
        {
            let mut write_guard = self.configured_databases.write();
            if let Some(database) = write_guard.inner.get(&fingerprint) {
                Ok(database.clone())
            } else {
                let database = driver
                    .new_database_with_opts(opts)
                    .map_err(|e| enrich_database_error(self.adapter_type, e, config))?;
                match self.adapter_type {
                    AdapterType::DuckDB => self.apply_duckdb_init_sql(database.as_ref(), config)?,
                    AdapterType::ClickHouse => {
                        // temporary connection with no current schema set
                        let mut conn = database
                            .new_connection()
                            .map_err(adbc_error_to_adapter_error)?;
                        dbt_adapter_engine::clickhouse::bootstrap::ensure_database(
                            conn.as_mut(),
                            config,
                        )?
                    }
                    _ => {}
                }
                write_guard.inner.insert(fingerprint, database.clone());
                Ok(database)
            }
        }
    }

    fn push_platform_token(
        &self,
        token: &str,
        expires_at: Option<SystemTime>,
    ) -> AdapterResult<()> {
        let mut refresh_at = self.platform_token_refresh_at.lock();
        set_platform_token(self.configured_databases.write().inner.values_mut(), token)?;
        *refresh_at = next_platform_token_refresh(expires_at, SystemTime::now());
        Ok(())
    }

    /// Resolves the platform credential and returns its token and expiry.
    fn resolve_platform_token(&self) -> AdapterResult<(String, Option<SystemTime>)> {
        let (builder, expires_at) = self
            .configure_cloud_database(self.auth.backend())
            .map_err(crate::errors::auth_error_to_adapter_error)?;
        let opts = builder.into_iter().collect::<Vec<_>>();
        let token = platform_token(&opts).ok_or_else(|| {
            AdapterError::new(
                AdapterErrorKind::Internal,
                "resolved platform credential has no token",
            )
        })?;
        Ok((token.to_owned(), expires_at))
    }

    /// Build a [database::Builder] configured with dbt platform credentials, resolved via
    /// `dbt-platform-auth`'s credential chain. Platform credentials are only used when the
    /// user has explicitly opted in via configuration (`use_dbt_cloud_credentials`), so a
    /// resolution failure here is a hard configuration error rather than a silent no-op.
    /// Also returns when the resolved token expires, if it does.
    fn configure_cloud_database(
        &self,
        backend: Backend,
    ) -> Result<(database::Builder, Option<SystemTime>), AuthError> {
        Self::configure_cloud_database_with_chain(
            backend,
            dbt_platform_auth::AuthChainBuilder::default().build(),
            self.dbt_cloud_project_id.as_deref(),
        )
    }

    /// Split out of [`Self::configure_cloud_database`] so tests can supply an `AuthChain`
    /// pointed at a fixture instead of the real `~/.dbt/*`.
    fn configure_cloud_database_with_chain(
        backend: Backend,
        chain: dbt_platform_auth::AuthChain,
        project_id: Option<&str>,
    ) -> Result<(database::Builder, Option<SystemTime>), AuthError> {
        let credential: Result<dbt_platform_auth::Credential, dbt_platform_auth::AuthError> =
            dbt_common::tracing::spawn_traced_block_in_place(async move { chain.resolve().await });
        let expires_at = match &credential {
            Ok(dbt_platform_auth::Credential::OAuth(session)) => Some(session.expires_at),
            _ => None,
        };
        let builder = Self::apply_cloud_credential(backend, credential, project_id)?;
        Ok((builder, expires_at))
    }

    /// Pure helper split out of [`Self::configure_cloud_database`] so the credential →
    /// driver-option mapping can be unit tested without needing a real `AuthChain`/
    /// `~/.dbt/*` on disk.
    fn apply_cloud_credential(
        backend: Backend,
        credential: Result<dbt_platform_auth::Credential, dbt_platform_auth::AuthError>,
        project_id: Option<&str>,
    ) -> Result<database::Builder, AuthError> {
        use dbt_platform_auth::Credential;

        let mut builder = database::Builder::new(backend);
        let credential = credential.map_err(|e| {
            let hint = e
                .login_hint()
                .map(|h| format!(" — {h}"))
                .unwrap_or_default();
            AuthError::config(format!("{e}{hint}"))
        })?;

        // See NOTE [bridge-service-token-support] in flock-service/src/flight/handshake.rs:
        // bridge-service doesn't support service-credential fetching yet, so reject this
        // client-side instead of sending a token the server will reject anyway.
        if matches!(credential, Credential::ServiceToken { .. }) {
            return Err(AuthError::config(
                "service token credentials are not yet supported for dbt Cloud/bridge \
                 connections; use a personal access token or run `dbt login` instead",
            ));
        }

        builder.with_named_option(PLATFORM_TOKEN_OPTION, credential.token())?;
        builder.with_named_option("dbt_cloud.host", credential.account_host())?;
        builder.with_named_option("dbt_cloud.account_id", credential.account_id().to_string())?;
        if let Some(project_id) = project_id {
            builder.with_named_option("dbt_cloud.project_id", project_id)?;
        }
        Ok(builder)
    }

    /// Apply DuckDB init SQL (extensions, settings, secrets, attachments)
    /// to a newly created database instance. Uses a temporary connection.
    fn apply_duckdb_init_sql(
        &self,
        database: &dyn Database,
        config: &AdapterConfig,
    ) -> AdapterResult<()> {
        let mut all_stmts = dbt_auth::generate_duckdb_init_sql(config)
            .map_err(crate::errors::auth_error_to_adapter_error)?;

        // Append catalog-driven ATTACH statements for DuckDB REST catalogs, unless the
        // config opts out: a database that runs untrusted SQL must not see them.
        if config.get_bool("attach_catalogs") != Some(false) {
            all_stmts.extend(self.generate_catalog_attach_stmts()?);
        }

        let uses_native_duckdb =
            self.auth.backend() == Backend::DuckDB && !config.use_dbt_cloud_credentials();
        if all_stmts.is_empty() && !uses_native_duckdb {
            return Ok(());
        }
        let mut conn = database
            .new_connection()
            .map_err(adbc_error_to_adapter_error)?;
        for (idx, sql) in all_stmts.iter().enumerate() {
            const LOCK_CONFIGURATION: &str = "SET lock_configuration = ";
            // dbt-auth renders profile settings as `SET {key} = {literal}`. Apply
            // the workaround before a profile setting freezes the configuration.
            if uses_native_duckdb
                && sql
                    .get(..LOCK_CONFIGURATION.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(LOCK_CONFIGURATION))
            {
                disable_buggy_duckdb_window_optimizer(conn.as_mut())?;
            }
            let mut stmt = conn.new_statement().map_err(adbc_error_to_adapter_error)?;
            stmt.set_sql_query(sql)
                .map_err(adbc_error_to_adapter_error)?;
            let _ = stmt.execute_update().map_err(|e| {
                adbc_error_to_adapter_error(adbc_core::error::Error::with_message_and_status(
                    format!("DuckDB init SQL statement {} failed: {e}", idx + 1),
                    adbc_core::error::Status::Internal,
                ))
            })?;
        }
        if uses_native_duckdb {
            disable_buggy_duckdb_window_optimizer(conn.as_mut())?;
        }
        Ok(())
    }

    /// Build catalog-driven `ATTACH IF NOT EXISTS` statements for DuckDB
    /// Horizon, Glue, Iceberg REST, Unity Catalog, and DuckLake catalogs.
    ///
    /// Reads the global catalogs state, extracts every catalog that has a
    /// `config.duckdb` block, and emits one ATTACH per catalog. Duplicate
    /// aliases (after sanitization) are rejected with an error.
    fn generate_catalog_attach_stmts(&self) -> AdapterResult<Vec<String>> {
        use crate::load_catalogs;

        if !load_catalogs::fetch_use_catalogs_v2() {
            return Ok(Vec::new());
        }
        let Some(catalogs) = load_catalogs::fetch_catalogs() else {
            return Ok(Vec::new());
        };
        let Ok(view) = catalogs.view() else {
            return Ok(Vec::new());
        };
        // The compute engine attaches via each catalog's `lake_compute`
        // block when present; the base DuckDB adapter uses the `duckdb` block.
        // Both fall back to `duckdb`.
        let platform = if self.adapter_type == AdapterType::LakeCompute {
            AdapterType::LakeCompute.as_ref()
        } else {
            AdapterType::DuckDB.as_ref()
        };
        dbt_adapter_engine::duckdb::attach::compose_catalog_attach_stmts(&view, platform)
    }
}

/// Ignored under dbt-platform brokered credentials — per-model routing
/// doesn't apply there.
pub(crate) fn resolve_connection_config<'a>(
    adapter_type: AdapterType,
    base_config: &'a AdapterConfig,
    state: Option<&State>,
) -> Cow<'a, AdapterConfig> {
    match adapter_type {
        AdapterType::Databricks if base_config.contains_key("compute") => {
            match state.and_then(databricks::compute_from_state) {
                Some(databricks_compute) => {
                    let mut mapping = base_config.repr().clone();
                    mapping.insert("databricks_compute".into(), databricks_compute.into());
                    Cow::Owned(AdapterConfig::new(mapping))
                }
                None => Cow::Borrowed(base_config),
            }
        }
        _ => Cow::Borrowed(base_config),
    }
}

/// Asserts that the caller is running on a dbt-runtime pool worker, as every
/// connection-opening path must.
///
/// When this assertion is violated, it means that a database connection
/// (consequently database work) is being performed in code that is not
/// triggered by a `dbt_runtime::spawn_blocking` call and this is a BUG.
///
/// This is a bug because to enforce `--threads` and in general, not overload
/// the databases with dbt work, we must run all the jinja and database work
/// in the dbt-runtime thread-pool.
pub(super) fn assert_connection_on_pool_worker() {
    if cfg!(debug_assertions) && !dbt_runtime::is_pool_worker() {
        off_pool_connection_bug();
    }
}

/// Reports the off-pool connection bug detected in [`AdbcEngine::new_connection`]
/// and unwinds.
///
/// Panics rather than aborts so the report survives a test harness: the dbt-cli
/// suite `dup2`s both stdout and stderr to files while the CLI runs, so an
/// `abort()` here left nothing behind but `signal 6 (SIGABRT)` -- the message
/// went to a file the harness only dumps when it catches a panic. Unwinding
/// gets that dump *and* carries the reason as the panic payload.
#[cold]
#[inline(never)]
fn off_pool_connection_bug() -> ! {
    let thread = std::thread::current();
    let name = thread.name().unwrap_or("<unnamed>").to_owned();
    let report = format!(
        "database connections MUST only be created by dbt-runtime worker threads, \
         but this one was created on thread `{name}` ({:?}).\n\
         \n\
         All jinja and database work has to run on the dbt-runtime blocking pool: \
         connections are thread-locals of its workers, which is what makes \
         `--threads` bound the work reaching the warehouse. Fix the caller, not \
         this assertion -- and see the frame below the adapter for which caller \
         that is:\n\
         \n\
         - production code in an `async fn`: move the call into \
         `dbt_runtime::spawn_blocking(..)` and await it\n\
         - a synchronous `#[test]`: use `#[dbt_runtime::worker_test]`\n\
         - an `async` test: keep `#[dbt_runtime::test]` and dispatch the adapter \
         call with `dbt_runtime::spawn_blocking(..).await`\n\
         - a test helper that already hops threads: have the *helper* call \
         `dbt_runtime::testing::block_on_worker`",
        thread.id()
    );
    // Written here as well as raised: a `catch_unwind` between this frame and
    // the top would otherwise be free to swallow the whole report.
    let bt = std::backtrace::Backtrace::force_capture();
    eprintln!("FATAL: {report}\n{bt}");
    panic!("{report}");
}

impl AdapterEngine for AdbcEngine {
    #[inline]
    fn adapter_type(&self) -> AdapterType {
        self.adapter_type
    }

    fn backend(&self) -> Backend {
        self.auth.backend()
    }

    fn threads(&self) -> Option<usize> {
        self.threads
    }

    fn fingerprint(&self) -> u64 {
        self.connection_fingerprint
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn is_mock(&self) -> bool {
        matches!(self.mode, EngineMode::Mock)
    }

    fn quoting(&self) -> ResolvedQuoting {
        self.quoting
    }

    fn splitter(&self) -> &dyn StmtSplitter {
        self.splitter.as_ref()
    }

    fn type_ops(&self) -> &Arc<dyn TypeOps> {
        &self.type_ops
    }

    fn query_comment(&self) -> &QueryCommentConfig {
        &self.query_comment
    }

    fn config(&self, key: &str) -> Option<Cow<'_, str>> {
        self.config.get_string(key)
    }

    fn get_config(&self) -> &AdapterConfig {
        &self.config
    }

    fn query_retry_policy(&self) -> &QueryRetryPolicy {
        &self.query_retry_policy
    }

    fn relation_cache(&self) -> &Arc<RelationCache> {
        &self.relation_cache
    }

    fn clickhouse_capabilities(&self) -> Option<&OnceLock<ClickHouseCapabilities>> {
        Some(&self.clickhouse_capabilities)
    }

    fn new_connection(
        &self,
        state: Option<&State>,
        _node_id: Option<String>,
    ) -> AdapterResult<Box<dyn Connection>> {
        assert_connection_on_pool_worker();

        match &self.mode {
            EngineMode::Mock => {
                emit_trace_event(|| {
                    (
                        AdapterConnectionOpen {
                            adapter_type: self.adapter_type().as_ref().to_owned(),
                            adapter_backend: self.backend().to_string(),
                        }
                        .into(),
                        None,
                    )
                });
                Ok(Box::new(NoopConnection))
            }
            EngineMode::Live => {
                let config = resolve_connection_config(self.adapter_type, &self.config, state);
                self.new_connection_with_config(config.as_ref())
            }
        }
    }

    /// Fingerprints `config` without opening a connection, so the pool can
    /// decide reuse before creating one. Must stay I/O-free.
    fn fingerprint_for_config(&self, config: &AdapterConfig) -> AdapterResult<u64> {
        match self.mode {
            // Mock mode never connects, so mock configs don't need real auth data.
            EngineMode::Mock => Ok(self.fingerprint()),
            EngineMode::Live => {
                let builder = config
                    .build_connection_builder(self.auth.as_ref(), |backend| {
                        self.configure_cloud_database(backend)
                            .map(|(builder, _)| builder)
                    })
                    .map_err(crate::errors::auth_error_to_adapter_error)?;
                let opts = builder.into_iter().collect::<Vec<_>>();
                Ok(config_fingerprint(&opts).as_u64())
            }
        }
    }

    fn refresh_platform_credential(&self) {
        if !self.mode.has_real_connections() || !self.config.use_dbt_cloud_credentials() {
            return;
        }
        let mut refresh_at = self.platform_token_refresh_at.lock();
        let result = refresh_platform_token(
            &mut refresh_at,
            SystemTime::now(),
            || self.resolve_platform_token(),
            |token| set_platform_token(self.configured_databases.write().inner.values_mut(), token),
        );
        // Parked connections stay usable, and a new connection resolves the
        // credential itself and reports the error.
        if let Err(err) = result {
            emit_debug_log_message(format!("failed to refresh the platform token: {err}"));
        }
    }

    fn new_connection_with_config(
        &self,
        config: &AdapterConfig,
    ) -> AdapterResult<Box<dyn Connection>> {
        if !self.mode.has_real_connections() {
            emit_trace_event(|| {
                (
                    AdapterConnectionOpen {
                        adapter_type: self.adapter_type().as_ref().to_owned(),
                        adapter_backend: self.backend().to_string(),
                    }
                    .into(),
                    None,
                )
            });
            return Ok(Box::new(NoopConnection));
        }
        // A browser login prints a link and waits for a pasted reply. Keep progress bars off
        // the terminal until this connection is open, or they redraw over the prompt.
        let _suspend_progress_bars = self
            .auth
            .is_interactive_auth(config)
            .then(|| create_info_span(TuiSuspendProgressBars));
        let (mut database, fingerprint) = self.load_driver_and_configure_database(config)?;
        let connect = || {
            let mut builder = connection::Builder::default();
            // dbclient.py `_set_client_database` parity; ensure_database
            // guarantees it exists.
            if self.adapter_type == AdapterType::ClickHouse
                && let Some(schema) =
                    dbt_adapter_engine::clickhouse::bootstrap::target_schema(config)
            {
                builder.with_option(
                    adbc_core::options::OptionConnection::CurrentSchema,
                    schema.as_ref(),
                )?;
            }
            builder.build(&mut database)
        };
        let retry_policy = ConnectionRetryPolicy::new(self.adapter_type(), config);
        let mut conn = retry_policy
            .execute(config, connect)
            .map_err(|e| enrich_connection_error(self.adapter_type(), e, config))?;
        // Relation listing only needs table names and types. We're also not using
        // wildcards.
        if self.adapter_type == AdapterType::Bigquery && !config.use_dbt_cloud_credentials() {
            for key in [
                bigquery::GET_OBJECTS_SKIP_TABLE_METADATA,
                bigquery::GET_OBJECTS_DISABLE_WILDCARDS,
            ] {
                let _ = conn.set_option(
                    adbc_core::options::OptionConnection::Other(key.to_string()),
                    OptionValue::String("true".to_string()),
                );
            }
        }
        // Tag the connection with its config fingerprint and cache it on the
        // engine, so the pool reuses a connection only among engines with an
        // identical connection configuration.
        let fp = fingerprint.as_u64();
        conn.set_fingerprint(fp);
        self.connection_fingerprint
            .store(fp, std::sync::atomic::Ordering::Relaxed);
        emit_trace_event(|| {
            (
                AdapterConnectionOpen {
                    adapter_type: self.adapter_type().as_ref().to_owned(),
                    adapter_backend: self.backend().to_string(),
                }
                .into(),
                None,
            )
        });
        Ok(conn)
    }

    fn execute_with_options(
        &self,
        state: Option<&State>,
        ctx: &QueryCtx,
        conn: &'_ mut dyn Connection,
        sql: &str,
        options: Options,
        fetch: bool,
        token: CancellationToken,
    ) -> AdapterResult<RecordBatch> {
        if matches!(self.mode, EngineMode::Mock) {
            return Ok(RecordBatch::new_empty(Arc::new(Schema::empty())));
        }
        adbc_execute_with_options(self, state, ctx, conn, sql, options, fetch, token)
    }

    fn behavior(&self) -> &Arc<Behavior> {
        &self.behavior
    }

    fn behavior_flag_overrides(&self) -> &BTreeMap<String, bool> {
        &self.behavior_flag_overrides
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Add profile context at database initialization, where drivers validate options.
fn enrich_database_error(
    adapter_type: AdapterType,
    mut err: adbc_core::error::Error,
    config: &AdapterConfig,
) -> AdapterError {
    match (adapter_type, config.get("config_options")) {
        (AdapterType::DuckDB, Some(dbt_yaml::Value::Mapping(options, _)))
            if !options.is_empty() && !config.use_dbt_cloud_credentials() =>
        {
            err.message = format!(
                "DuckDB database initialization failed with profile config_options applied: {}",
                err.message
            );
        }
        _ => {}
    }
    adbc_error_to_adapter_error(err)
}

fn disable_buggy_duckdb_window_optimizer(conn: &mut dyn Connection) -> AdapterResult<()> {
    let mut stmt = conn.new_statement().map_err(adbc_error_to_adapter_error)?;
    // DuckDB #28843 can produce incorrect ROW_NUMBER values. Check the loaded
    // engine because DuckDB can come from the system instead of the pinned CDN.
    stmt.set_sql_query(
        "SELECT version() IN ('v2.0.0', 'v2.0.1')
           AND NOT list_contains(string_split(current_setting('disabled_optimizers'), ','),
                                 'top_n_window_elimination')",
    )
    .map_err(adbc_error_to_adapter_error)?;
    let batch = stmt
        .execute()
        .map_err(adbc_error_to_adapter_error)?
        .next()
        .transpose()
        .map_err(arrow_error_to_adapter_error)?;
    let needs_workaround = batch
        .as_ref()
        .and_then(|batch| batch.columns().first())
        .and_then(|column| column.as_boolean_opt())
        .filter(|column| column.len() == 1 && !column.is_null(0))
        .ok_or_else(|| {
            AdapterError::new(
                AdapterErrorKind::Internal,
                "DuckDB optimizer version check did not return a Boolean",
            )
        })?
        .value(0);
    if needs_workaround {
        stmt.set_sql_query(
            "SET GLOBAL disabled_optimizers = concat_ws(',',
                nullif(current_setting('disabled_optimizers'), ''), 'top_n_window_elimination')",
        )
        .map_err(adbc_error_to_adapter_error)?;
        stmt.execute_update().map_err(adbc_error_to_adapter_error)?;
    }
    Ok(())
}

/// Enrich connection errors with adapter-specific hints where possible.
fn enrich_connection_error(
    adapter_type: AdapterType,
    err: adbc_core::error::Error,
    config: &AdapterConfig,
) -> AdapterError {
    use AdapterType::*;
    match adapter_type {
        // If `err` looks like a Snowflake HTTP 403 connection failure, replace
        // its message with one that hints at a misconfigured account identifier.
        // Other errors are returned unchanged.
        //
        // We key off HTTP 403 in the error message because that is the specific
        // status Snowflake returns when the account subdomain is not recognized.
        // The Go ADBC driver does not expose a dedicated vendor code for this
        // case (the error arrives as a raw HTTP failure, not a typed
        // SnowflakeError), so substring matching on the status code is the most
        // reliable signal available.
        //
        // A Bridge 403 comes from the gateway, not from the Snowflake account.
        Snowflake if err.message.contains(": 403") && !is_bridge_adbc_error(&err) => {
            let account_display = config
                .get_string("account")
                .map(|a| format!("'{a}'"))
                .unwrap_or_else(|| "<unknown>".to_string());
            let message = format!(
                "Could not connect to Snowflake. One possible cause is an incorrect \
account identifier ({account_display}).\n\n\
If the 'account' field in your profile is wrong, the value should be \
in the format '<orgname>-<account_name>' (e.g. 'myorg-myaccount') and \
must not include '.snowflakecomputing.com'.\n\n\
You can find your account identifier in Snowsight under \
Admin > Accounts, or by running:\n  \
SELECT CURRENT_ORGANIZATION_NAME() || '-' || CURRENT_ACCOUNT_NAME()\n\n\
See: https://docs.snowflake.com/en/user-guide/admin-account-identifier#requirements-for-account-identifiers\n\n\
Original error: {}",
                err.message
            );
            AdapterError::new(adbc_error_to_adapter_error(err).kind(), message)
        }
        _ => adbc_error_to_adapter_error(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql_types::DefaultTypeOps;
    use crate::stmt_splitter::DefaultStmtSplitter;
    use arrow_array::types::Int64Type;
    use dbt_yaml::Mapping;
    use minijinja::Environment;
    use minijinja::value::Value;
    use std::collections::BTreeMap;

    #[test]
    fn database_error_context_is_limited_to_nonempty_duckdb_config_options() {
        for (adapter_type, yaml, has_context) in [
            (AdapterType::DuckDB, "config_options: {threads: 2}", true),
            (
                AdapterType::DuckDB,
                "use_dbt_cloud_credentials: true\nconfig_options: {threads: 2}",
                false,
            ),
            (AdapterType::DuckDB, "config_options: {}", false),
            (AdapterType::DuckDB, "config_options: null", false),
            (AdapterType::DuckDB, "path: dev.duckdb", false),
            (
                AdapterType::Snowflake,
                "config_options: {threads: 2}",
                false,
            ),
        ] {
            let config = AdapterConfig::new(dbt_yaml::from_str(yaml).unwrap());
            let mut err = adbc_core::error::Error::with_message_and_status(
                "original driver error",
                adbc_core::error::Status::Unauthenticated,
            );
            err.sqlstate = [50, 56, 48, 48, 48]; // 28000
            err.vendor_code = 42;
            let err = enrich_database_error(adapter_type, err, &config);
            assert_eq!(err.message().contains("config_options"), has_context);
            assert!(err.message().ends_with("original driver error"));
            assert_eq!(err.kind(), AdapterErrorKind::Authentication);
            assert_eq!(err.sqlstate(), "28000");
            assert_eq!(err.vendor_code(), Some(42));
        }
    }

    #[test]
    #[ignore = "loads the DuckDB ADBC driver from the system, local cache, or CDN"]
    fn duckdb_config_options_driver_errors_include_profile_context() {
        let mut driver = driver::Builder::new(Backend::DuckDB, LoadStrategy::SystemThenCdnCache)
            .try_load()
            .unwrap();
        let auth = dbt_auth::auth_for_backend(Backend::DuckDB);
        for options in ["{not_a_duckdb_option: true}", "{threads: not_an_integer}"] {
            let config = AdapterConfig::new(
                dbt_yaml::from_str(&format!("config_options: {options}")).unwrap(),
            );
            let builder = auth.configure(&config).unwrap();
            let err = match builder.build(&mut driver) {
                Ok(_) => panic!("invalid config_options must fail database initialization"),
                Err(err) => err,
            };
            let original_message = err.message.clone();
            let err = enrich_database_error(AdapterType::DuckDB, err, &config);
            assert!(err.message().contains("config_options"));
            assert!(err.message().ends_with(&original_message));
        }
    }

    #[dbt_runtime::worker_test]
    fn duckdb_initialization_preserves_row_numbers_and_profile_optimizers() {
        let config: Mapping = dbt_yaml::from_str(
            "path: ':memory:'
attach_catalogs: false
settings:
  disabled_optimizers: join_order
  lock_configuration: true
",
        )
        .unwrap();
        let config = AdapterConfig::new(config);
        let adapter_type = AdapterType::DuckDB;
        let engine = AdbcEngine::new(
            adapter_type,
            dbt_auth::auth_for_backend(Backend::DuckDB).into(),
            config.clone(),
            dbt_schemas::schemas::relations::DEFAULT_RESOLVED_QUOTING,
            QueryCommentConfig::from_query_comment(None, adapter_type, false, None),
            Arc::new(DefaultTypeOps::new(adapter_type)),
            Arc::new(DefaultStmtSplitter),
            Arc::new(RelationCache::default()),
            BTreeMap::new(),
            None,
            None,
        );
        let mut driver = driver::Builder::new(Backend::DuckDB, LoadStrategy::CdnCache)
            .try_load()
            .unwrap();
        let database = engine
            .auth
            .configure(&config)
            .unwrap()
            .build(&mut driver)
            .unwrap();
        engine
            .apply_duckdb_init_sql(database.as_ref(), &config)
            .unwrap();

        let mut connection = database.new_connection().unwrap();
        let mut statement = connection.new_statement().unwrap();
        statement
            .set_sql_query(
                "SELECT current_setting('disabled_optimizers'),
                        current_setting('lock_configuration')",
            )
            .unwrap();
        let optimizers = statement.execute().unwrap().next().unwrap().unwrap();
        assert!(
            optimizers
                .column(0)
                .as_string::<i32>()
                .value(0)
                .split(',')
                .any(|optimizer| optimizer == "join_order")
        );
        assert!(optimizers.column(1).as_boolean().value(0));

        // DuckDB #28843 returns 0-based row numbers for the unpartitioned window.
        for sql in [
            "CREATE TABLE keys AS SELECT i AS k FROM range(4) AS t(i)",
            "CREATE TABLE matches AS SELECT k, x FROM keys CROSS JOIN range(3) AS t(x)",
        ] {
            statement.set_sql_query(sql).unwrap();
            statement.execute_update().unwrap();
        }
        statement
            .set_sql_query(
                "SELECT m.k, m.x, w.n
                 FROM matches AS m
                 JOIN (SELECT k, ROW_NUMBER() OVER (ORDER BY k) AS n FROM keys) AS w
                   ON m.k = w.k
                 QUALIFY ROW_NUMBER() OVER (PARTITION BY m.k ORDER BY m.x) = 1
                 ORDER BY m.k",
            )
            .unwrap();
        let rows = statement.execute().unwrap().next().unwrap().unwrap();
        assert_eq!(
            rows.column(2).as_primitive::<Int64Type>().values(),
            &[1, 2, 3, 4]
        );
    }

    fn config_with_compute_block() -> AdapterConfig {
        AdapterConfig::new(Mapping::from_iter([("compute".into(), true.into())]))
    }

    /// dbt_yaml's dunder-key flatten mechanism wants `databricks_attr` as a
    /// sibling at the model's top level, not nested under `__adapter_attr__`.
    fn model_with_databricks_compute(compute: &str) -> Value {
        let databricks_attr = BTreeMap::from([("databricks_compute", compute)]);
        let model = BTreeMap::from([("databricks_attr", databricks_attr)]);
        Value::from_serialize(&model)
    }

    #[test]
    fn resolve_connection_config_non_databricks_ignores_compute_override() {
        let config = config_with_compute_block();
        let mut env = Environment::new();
        env.add_global("model", model_with_databricks_compute("large_warehouse"));
        let state = State::new_for_env(&env);

        let resolved = resolve_connection_config(AdapterType::Snowflake, &config, Some(&state));

        assert!(matches!(resolved, Cow::Borrowed(_)));
    }

    #[test]
    fn resolve_connection_config_databricks_without_compute_block_returns_borrowed() {
        let config = AdapterConfig::new(Mapping::new());
        let mut env = Environment::new();
        env.add_global("model", model_with_databricks_compute("large_warehouse"));
        let state = State::new_for_env(&env);

        let resolved = resolve_connection_config(AdapterType::Databricks, &config, Some(&state));

        assert!(matches!(resolved, Cow::Borrowed(_)));
    }

    #[test]
    fn resolve_connection_config_databricks_with_compute_block_no_state_returns_borrowed() {
        let config = config_with_compute_block();

        let resolved = resolve_connection_config(AdapterType::Databricks, &config, None);

        assert!(matches!(resolved, Cow::Borrowed(_)));
    }

    #[test]
    fn resolve_connection_config_databricks_with_compute_override_returns_owned() {
        let config = config_with_compute_block();
        let mut env = Environment::new();
        env.add_global("model", model_with_databricks_compute("large_warehouse"));
        let state = State::new_for_env(&env);

        let resolved = resolve_connection_config(AdapterType::Databricks, &config, Some(&state));

        match resolved {
            Cow::Owned(overridden) => {
                assert_eq!(
                    overridden.get_string("databricks_compute").as_deref(),
                    Some("large_warehouse")
                );
            }
            Cow::Borrowed(_) => {
                panic!("expected an overridden config with the compute override applied")
            }
        }
    }
}

#[cfg(test)]
mod cloud_credential_tests {
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use adbc_core::options::{InfoCode, OptionConnection, OptionDatabase, OptionValue};
    use dbt_platform_auth::resolver::{AuthResolver, OAuthPassiveResolver};
    use dbt_platform_auth::{AuthChain, AuthError, Credential, OAuthSession, OAuthSessionCache};
    use parking_lot::Mutex;

    use super::{
        AdbcEngine, PLATFORM_TOKEN_REFRESH_SKEW, config_fingerprint, next_platform_token_refresh,
        refresh_platform_token, set_platform_token,
    };
    use dbt_adbc::database::DatabaseInfo;
    use dbt_adbc::{Backend, Connection, Database};

    fn opt_string(opts: &[(OptionDatabase, OptionValue)], name: &str) -> Option<String> {
        opts.iter().find_map(|(key, value)| {
            let matches_name = matches!(key, OptionDatabase::Other(n) if n == name);
            if !matches_name {
                return None;
            }
            match value {
                OptionValue::String(s) => Some(s.clone()),
                _ => None,
            }
        })
    }

    fn oauth_credential() -> Credential {
        Credential::OAuth(OAuthSession {
            access_token: "access-token-123".to_string(),
            refresh_token: None,
            scopes: vec![],
            id_token: None,
            expires_at: SystemTime::now() + Duration::from_secs(3600),
            account_host: "ab123.us1.dbt.com".to_string(),
            account_id: 42,
            user_id: 7,
            client_id: "test-client".to_string(),
        })
    }

    #[test]
    fn oauth_credential_sets_token_host_account_id_and_project_id() {
        let builder = AdbcEngine::apply_cloud_credential(
            Backend::Snowflake,
            Ok(oauth_credential()),
            Some("proj-1"),
        )
        .expect("should succeed");
        let opts: Vec<_> = builder.into_iter().collect();
        assert_eq!(
            opt_string(&opts, "dbt_cloud.token"),
            Some("access-token-123".to_string())
        );
        assert_eq!(
            opt_string(&opts, "dbt_cloud.host"),
            Some("ab123.us1.dbt.com".to_string())
        );
        assert_eq!(
            opt_string(&opts, "dbt_cloud.account_id"),
            Some("42".to_string())
        );
        assert_eq!(
            opt_string(&opts, "dbt_cloud.project_id"),
            Some("proj-1".to_string())
        );
    }

    #[test]
    fn pat_credential_sets_token_host_account_id_with_no_project_id() {
        let credential = Credential::Pat {
            token: "dbtu_pat_token".to_string(),
            account_host: "ab123.us1.dbt.com".to_string(),
            account_id: 99,
        };
        let builder = AdbcEngine::apply_cloud_credential(Backend::Snowflake, Ok(credential), None)
            .expect("should succeed");
        let opts: Vec<_> = builder.into_iter().collect();
        assert_eq!(
            opt_string(&opts, "dbt_cloud.token"),
            Some("dbtu_pat_token".to_string())
        );
        assert_eq!(opt_string(&opts, "dbt_cloud.project_id"), None);
    }

    #[test]
    fn pat_credential_dbt_cloud_host_uses_account_host_as_is() {
        let credential = Credential::Pat {
            token: "dbtu_pat_token".to_string(),
            account_host: "ab123.us1.dbt.com".to_string(),
            account_id: 99,
        };
        let builder = AdbcEngine::apply_cloud_credential(Backend::Snowflake, Ok(credential), None)
            .expect("should succeed");
        let opts: Vec<_> = builder.into_iter().collect();
        assert_eq!(
            opt_string(&opts, "dbt_cloud.host"),
            Some("ab123.us1.dbt.com".to_string())
        );
    }

    #[test]
    fn service_token_credential_is_rejected() {
        let credential = Credential::ServiceToken {
            token: "dbtc_service_token".to_string(),
            account_host: "ab123.us1.dbt.com".to_string(),
            account_id: 99,
        };
        let err = AdbcEngine::apply_cloud_credential(Backend::Snowflake, Ok(credential), None)
            .expect_err("service tokens must be rejected");
        let message = err.msg();
        assert!(message.contains("service token"));
        assert!(message.contains("dbt login") || message.contains("personal access token"));
    }

    #[test]
    fn not_authenticated_surfaces_login_hint() {
        let err = AdbcEngine::apply_cloud_credential(
            Backend::Snowflake,
            Err(AuthError::NotAuthenticated),
            None,
        )
        .expect_err("no credentials must be a hard error, not a silent no-op");
        assert!(err.msg().contains("dbt login"));
    }

    #[test]
    fn malformed_error_propagates_without_a_login_hint() {
        let err = AdbcEngine::apply_cloud_credential(
            Backend::Snowflake,
            Err(AuthError::Malformed("bad yaml".to_string())),
            None,
        )
        .expect_err("malformed config must error");
        let message = err.msg();
        assert!(message.contains("bad yaml"));
        assert!(!message.contains("dbt login"));
    }

    fn oauth_opts(token: &str, account_host: &str) -> Vec<(OptionDatabase, OptionValue)> {
        let credential = Credential::OAuth(OAuthSession {
            access_token: token.to_string(),
            account_host: account_host.to_string(),
            ..match oauth_credential() {
                Credential::OAuth(session) => session,
                _ => unreachable!(),
            }
        });
        AdbcEngine::apply_cloud_credential(Backend::Snowflake, Ok(credential), None)
            .expect("should succeed")
            .into_iter()
            .collect()
    }

    #[test]
    fn fingerprint_ignores_the_platform_token() {
        let host = "ab123.us1.dbt.com";
        assert_eq!(
            config_fingerprint(&oauth_opts("token-a", host)),
            config_fingerprint(&oauth_opts("token-b", host)),
        );
        assert_ne!(
            config_fingerprint(&oauth_opts("token-a", host)),
            config_fingerprint(&oauth_opts("token-a", "cd456.us1.dbt.com")),
            "other options still select the database"
        );
    }

    #[test]
    fn next_refresh_starts_a_skew_before_expiry_then_waits_for_expiry() {
        let now = SystemTime::now();
        let hour = Duration::from_secs(3600);
        assert_eq!(next_platform_token_refresh(None, now), None);
        assert_eq!(
            next_platform_token_refresh(Some(now + hour), now),
            Some(now + hour - PLATFORM_TOKEN_REFRESH_SKEW)
        );
        // Inside the skew the resolver hands back the same token, so wait for
        // the expiry, when it must refresh.
        let soon = now + PLATFORM_TOKEN_REFRESH_SKEW / 2;
        assert_eq!(next_platform_token_refresh(Some(soon), now), Some(soon));
        assert_eq!(
            next_platform_token_refresh(Some(now - hour), now),
            Some(now + PLATFORM_TOKEN_REFRESH_SKEW)
        );
    }

    /// Records the tokens pushed into it. Clones share the record, like
    /// clones of a real database share its handle.
    #[derive(Clone, Default)]
    struct FakeDatabase {
        tokens: Arc<Mutex<Vec<String>>>,
    }

    impl DatabaseInfo for FakeDatabase {
        fn get_info(
            &mut self,
            _: InfoCode,
        ) -> adbc_core::error::Result<Arc<dyn arrow_array::Array>> {
            unimplemented!()
        }
    }

    impl Database for FakeDatabase {
        fn new_connection(&self) -> adbc_core::error::Result<Box<dyn Connection>> {
            unimplemented!()
        }
        fn new_connection_with_opts(
            &self,
            _: Vec<(OptionConnection, OptionValue)>,
        ) -> adbc_core::error::Result<Box<dyn Connection>> {
            unimplemented!()
        }
        fn set_option(
            &mut self,
            key: OptionDatabase,
            value: OptionValue,
        ) -> adbc_core::error::Result<()> {
            match (key, value) {
                (OptionDatabase::Other(name), OptionValue::String(token))
                    if name == "dbt_cloud.token" =>
                {
                    self.tokens.lock().push(token);
                    Ok(())
                }
                _ => unimplemented!(),
            }
        }
        fn get_option_string(&self, _: OptionDatabase) -> adbc_core::error::Result<String> {
            unimplemented!()
        }
        fn get_option_bytes(&self, _: OptionDatabase) -> adbc_core::error::Result<Vec<u8>> {
            unimplemented!()
        }
        fn get_option_int(&self, _: OptionDatabase) -> adbc_core::error::Result<i64> {
            unimplemented!()
        }
        fn get_option_double(&self, _: OptionDatabase) -> adbc_core::error::Result<f64> {
            unimplemented!()
        }
        fn clone_box(&self) -> Box<dyn Database> {
            Box::new(self.clone())
        }
    }

    #[test]
    fn platform_token_is_not_resolved_before_it_is_due() {
        let now = SystemTime::now();
        let fake = FakeDatabase::default();
        let mut databases: Vec<Box<dyn Database>> = vec![fake.clone_box()];
        let due = now + Duration::from_secs(60);
        let mut refresh_at = Some(due);

        refresh_platform_token(
            &mut refresh_at,
            now,
            || panic!("must not resolve before the refresh time"),
            |token| set_platform_token(databases.iter_mut(), token),
        )
        .unwrap();

        assert!(fake.tokens.lock().is_empty());
        assert_eq!(refresh_at, Some(due));
    }

    #[test]
    fn platform_token_is_resolved_and_pushed_into_every_database_once_due() {
        let now = SystemTime::now();
        let (a, b) = (FakeDatabase::default(), FakeDatabase::default());
        let mut databases: Vec<Box<dyn Database>> = vec![a.clone_box(), b.clone_box()];
        let mut refresh_at = Some(now);
        let expires_at = now + Duration::from_secs(3600);

        refresh_platform_token(
            &mut refresh_at,
            now,
            || Ok(("fresh-token".to_string(), Some(expires_at))),
            |token| set_platform_token(databases.iter_mut(), token),
        )
        .unwrap();

        assert_eq!(*a.tokens.lock(), ["fresh-token"]);
        assert_eq!(*b.tokens.lock(), ["fresh-token"]);
        assert_eq!(refresh_at, Some(expires_at - PLATFORM_TOKEN_REFRESH_SKEW));
    }

    #[test]
    fn failed_platform_token_resolve_stays_due() {
        let now = SystemTime::now();
        let mut refresh_at = Some(now);

        let result = refresh_platform_token(
            &mut refresh_at,
            now,
            || {
                Err(crate::errors::auth_error_to_adapter_error(
                    dbt_auth::AuthError::config("no session"),
                ))
            },
            |_| panic!("nothing to push"),
        );

        assert!(result.is_err());
        assert_eq!(refresh_at, Some(now), "the next checkout retries");
    }

    #[dbt_runtime::test(flavor = "multi_thread")]
    async fn configure_cloud_database_with_chain_reads_seeded_oauth_session() {
        // No dbt_cloud.yml involved in this test — the OAuth session file is the only
        // credential source, and project_id is passed in directly.
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("oauth_sessions.json");
        let session = OAuthSession {
            access_token: "seeded-access-token".to_string(),
            refresh_token: None,
            scopes: vec![],
            id_token: None,
            expires_at: SystemTime::now() + Duration::from_secs(3600),
            account_host: "seeded.us1.dbt.com".to_string(),
            account_id: 555,
            user_id: 1,
            client_id: dbt_platform_auth::OAUTH_CLIENT_ID.to_string(),
        };
        let cache = OAuthSessionCache {
            version: 1,
            sessions: vec![session],
        };
        std::fs::write(&cache_path, serde_json::to_vec(&cache).unwrap()).unwrap();

        let mut resolver = OAuthPassiveResolver::new(dbt_platform_auth::OAUTH_CLIENT_ID);
        resolver.cache_path = Some(cache_path);
        let chain = AuthChain::new(vec![AuthResolver::OAuthPassive(resolver)]);

        let (builder, expires_at) = AdbcEngine::configure_cloud_database_with_chain(
            Backend::Snowflake,
            chain,
            Some("proj-999"),
        )
        .expect("should resolve the seeded OAuth session");
        assert!(expires_at.is_some(), "an OAuth token reports its expiry");
        let opts: Vec<_> = builder.into_iter().collect();
        assert_eq!(
            opt_string(&opts, "dbt_cloud.token"),
            Some("seeded-access-token".to_string())
        );
        assert_eq!(
            opt_string(&opts, "dbt_cloud.host"),
            Some("seeded.us1.dbt.com".to_string())
        );
        assert_eq!(
            opt_string(&opts, "dbt_cloud.account_id"),
            Some("555".to_string())
        );
        assert_eq!(
            opt_string(&opts, "dbt_cloud.project_id"),
            Some("proj-999".to_string())
        );
    }
}
