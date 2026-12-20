use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use adbc_core::options::{OptionConnection, OptionValue};
use dbt_adapter_core::AdapterType;
use dbt_adapter_engine::ConnectionFactory;
use dbt_adbc::Connection;
use dbt_common::AdapterResult;
use dbt_common::cancellation::Cancellable;
use dbt_common::panic::catch_unwind_quietly;
use dbt_common::tracing::dbt_emit::emit_debug_log_message;
use dbt_telemetry::AdapterConnectionClose;
use dbt_tracing::emit::emit_trace_event;
use minijinja::State;

use crate::AdapterEngine;
use crate::errors::AdapterError;

// Thread-local connection.
//
// This implementation provides an efficient connection management strategy:
// 1. Each thread keeps one connection, or one per adapter type with multi-adapter on
// 2. Connections are reused across multiple operations within the same thread
// 3. This approach ensures proper transaction management within a DAG node
// 4. The ConnectionGuard wrapper ensures connections are returned to the thread-local
// 5. A connection stays in the slot after a node finishes, so it is found again
//    by the next node that runs on the same worker
//
// The number of parked connections is therefore bounded by the number of
// `dbt-runtime` blocking-pool worker threads times the number of adapter
// types, because every connection is created by a worker thread (enforced by
// the `is_pool_worker` assertion in `AdbcEngine::new_connection`). Blocking
// I/O on a bounded pool is what limits how much work reaches the warehouse at
// once, so there is no separate connection-admission gate.
thread_local! {
    static CONNECTION: pri::TlsConnectionContainer = pri::TlsConnectionContainer::new();
    // The node that left a transaction open on this thread's Redshift connection, if any. Only
    // Redshift manages transactions (see `AdapterImpl::manages_transactions`), so one marker per
    // thread is enough. A transaction spans several `execute` calls, so it cannot live in the
    // per-call guard. Whoever retires that connection must clear it, otherwise a new session
    // would be treated as inside a transaction.
    static OPEN_TRANSACTION: RefCell<Option<Option<String>>> = const { RefCell::new(None) };
}

/// Bridge driver connection option: no session state from earlier calls is needed by the next
/// call, so the driver may move the connection to a new session before it.
const BRIDGE_SAFE_POINT_OPTION: &str = "adbc.bridge.connection.safe_point";

/// Mark a safe point on the connection parked in this thread's slot. Call it only for Bridge
/// connections (other drivers may reject the option) and only after the node's managed
/// transaction is rolled back.
/// Does nothing when no connection is parked; a new connection starts from a safe point anyway.
pub(crate) fn mark_parked_connection_safe_point(adapter_type: AdapterType) {
    let Some(conn) = CONNECTION.with(|c| c.take(adapter_type)) else {
        return;
    };
    if let Err(err) = ConnectionGuard::new(adapter_type, conn).set_option(
        OptionConnection::Other(BRIDGE_SAFE_POINT_OPTION.to_string()),
        OptionValue::String("true".to_string()),
    ) {
        emit_debug_log_message(format!("failed to mark a safe point: {err}"));
    }
}

/// The node that has a transaction open on this thread's connection (`Some(None)`: a node
/// without an id), or `None` when no transaction is open.
pub(crate) fn open_transaction() -> Option<Option<String>> {
    OPEN_TRANSACTION.with(|t| t.borrow().clone())
}

pub(crate) fn set_open_transaction(node_id: Option<String>) {
    OPEN_TRANSACTION.with(|t| *t.borrow_mut() = Some(node_id));
}

pub(crate) fn clear_open_transaction() {
    OPEN_TRANSACTION.with(|t| *t.borrow_mut() = None);
}

#[cfg(test)]
thread_local! {
    static MULTI_ADAPTER_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_multi_adapter_for_thread(enabled: bool) {
    MULTI_ADAPTER_OVERRIDE.with(|o| o.set(Some(enabled)));
}

fn slot_of(adapter_type: AdapterType) -> Option<AdapterType> {
    #[cfg(test)]
    if let Some(enabled) = MULTI_ADAPTER_OVERRIDE.with(std::cell::Cell::get) {
        return enabled.then_some(adapter_type);
    }
    dbt_common::io_args::multi_adapter_enabled().then_some(adapter_type)
}

fn clear_open_transaction_of(adapter_type: AdapterType) {
    if matches!(slot_of(adapter_type), None | Some(AdapterType::Redshift)) {
        clear_open_transaction();
    }
}

/// Drop every adapter's cached connection on this thread instead of leaving it
/// in the slot, so a connection left in an unknown state or the wrong scope by a
/// failed rollback, `RESET USE` or warehouse restore can't be handed to the next
/// node scheduled on this thread.
pub fn drop_thread_local_connection() {
    for conn in CONNECTION.with(|c| c.take_all()).into_values() {
        emit_connection_close(&*conn);
        drop(conn);
    }
    clear_open_transaction();
}

/// Close this thread's cached connections. Register it as the `dbt-runtime`
/// pool's `on_thread_stop` callback so a worker's connections are released when
/// the worker exits, instead of being leaked by the thread-local destructor.
///
/// A panic while releasing the connection is caught quietly, so a panic hook
/// that exits the process (as the CLI's does) lets the worker exit instead.
pub fn close_thread_local_connection() {
    if let Err(message) = catch_unwind_quietly(drop_thread_local_connection) {
        emit_debug_log_message(format!(
            "panicked while closing a connection on worker exit: {message}"
        ));
    }
}

/// Take this thread's cached `adapter_type` connection, if it can be used with
/// `fingerprint`.
///
/// A cached connection whose config fingerprint doesn't match is dropped, so
/// connections are only reused among identical connection configurations.
fn take_tlocal_connection(
    adapter_type: AdapterType,
    node_id: Option<String>,
    fingerprint: u64,
) -> Option<Box<dyn Connection>> {
    let mut conn = CONNECTION.with(|c| c.take(adapter_type))?;
    if conn.fingerprint() != fingerprint {
        clear_open_transaction_of(adapter_type);
        return None;
    }
    conn.update_node_id(node_id);
    Some(conn)
}

/// Whether this thread's slot currently holds a (parked) connection of any adapter type.
#[cfg(test)]
pub(crate) fn tlocal_slot_occupied() -> bool {
    !CONNECTION.with(|c| c.is_empty())
}

/// Borrow the current thread-local connection or create one if it's not set yet.
///
/// A guard is returned. When destroyed, the guard returns the connection to
/// the thread-local variable. If another connection became the thread-local
/// in the mean time, that connection is dropped and the return proceeds as
/// normal.
#[tracing::instrument(skip(engine, state), level = "trace")]
pub(crate) fn borrow_tlocal_connection<'a>(
    engine: &dyn AdapterEngine,
    state: Option<&State>,
    node_id: Option<String>,
) -> AdapterResult<ConnectionGuard<'a>> {
    engine.refresh_platform_credential();
    let config =
        crate::engine::resolve_connection_config(engine.adapter_type(), engine.get_config(), state);
    // Default (no override): reuse the cached fingerprint instead of a real
    // `Auth::configure()` pass.
    let fingerprint = match &config {
        Cow::Borrowed(_) => engine.fingerprint(),
        Cow::Owned(_) => engine.fingerprint_for_config(config.as_ref())?,
    };
    borrow_tlocal_connection_impl(
        engine.adapter_type(),
        state,
        node_id,
        fingerprint,
        |state, node_id| engine.new_connection(state, node_id),
    )
}

pub(crate) fn borrow_tlocal_connection_impl<'a>(
    adapter_type: AdapterType,
    state: Option<&State>,
    node_id: Option<String>,
    engine_fingerprint: u64,
    new_connection_fn: impl Fn(Option<&State>, Option<String>) -> AdapterResult<Box<dyn Connection>>,
) -> AdapterResult<ConnectionGuard<'a>> {
    let conn = match take_tlocal_connection(adapter_type, node_id.clone(), engine_fingerprint) {
        Some(conn) => conn,
        None => new_connection_fn(state, node_id)?,
    };
    let mut guard = ConnectionGuard::new(adapter_type, conn);
    // DuckDB connection are cheap to create, but if long-lived, prevent other processes (not
    // other threads!) from connecting to the same database file. Set the guard to not persist in
    // this case, so the connection is dropped immediately after use instead of being returned
    // to the thread-local. This gives other processes a chance to acquire a connection to the
    // same database file.
    guard.persist = adapter_type != AdapterType::DuckDB;
    Ok(guard)
}

/// A connection wrapper that automatically returns the connection to the thread local when dropped.
/// This ensures that for a single thread, a connection is reused across multiple operations.
pub struct ConnectionGuard<'a> {
    conn: Option<Box<dyn Connection>>,
    /// The thread-local entry the connection returns to on drop.
    adapter_type: AdapterType,
    /// Whether to return the connection to the thread-local on drop.
    persist: bool,
    _phantom: PhantomData<&'a ()>,
}

impl ConnectionGuard<'_> {
    pub(crate) fn new(adapter_type: AdapterType, conn: Box<dyn Connection>) -> Self {
        Self {
            conn: Some(conn),
            adapter_type,
            persist: true,
            _phantom: PhantomData,
        }
    }

    /// Do not return the connection to thread-local on drop.
    pub(crate) fn discard_conn_on_drop(&mut self) {
        self.persist = false;
    }

    /// Discard the connection if a class `08` SQLSTATE says its session is gone, so the next
    /// borrow opens a new one: Bridge (#17564) and the Databricks driver, which reports a lost
    /// session as `08003` (dbt-labs/dbt#17219). Later statements run on the new session; the one
    /// that failed is not retried.
    pub(crate) fn discard_on_lost_session(
        &mut self,
        adapter_type: AdapterType,
        bridge: bool,
        err: &AdapterError,
    ) {
        let reports_lost_session = match adapter_type {
            _ if bridge => true,
            AdapterType::Databricks => true,
            _ => false,
        };
        if reports_lost_session && err.sqlstate().starts_with("08") {
            self.discard_conn_on_drop();
        }
    }
}
impl Deref for ConnectionGuard<'_> {
    type Target = Box<dyn Connection>;

    fn deref(&self) -> &Self::Target {
        self.conn.as_ref().unwrap()
    }
}
impl DerefMut for ConnectionGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.conn.as_mut().unwrap()
    }
}
impl Drop for ConnectionGuard<'_> {
    fn drop(&mut self) {
        if self.persist {
            let conn = self.conn.take();
            CONNECTION.with(|c| c.replace(self.adapter_type, conn));
        } else if let Some(conn) = self.conn.as_deref() {
            // The session is closed with the connection, which rolls the transaction back.
            clear_open_transaction_of(self.adapter_type);
            emit_connection_close(conn);
        }
    }
}

fn emit_connection_close(conn: &(dyn Connection + 'static)) {
    emit_trace_event(|| {
        (
            AdapterConnectionClose {
                repr: format!("{conn:?}"),
            }
            .into(),
            None,
        )
    });
}

mod pri {
    use super::*;

    /// A wrapper around the [Connection]s stored in thread-local storage: one,
    /// or one per adapter type with multi-adapter on
    ///
    /// The point of this struct is to avoid calling the `Drop` destructor on
    /// the wrapped [Connection]s during process exit, which dead locks on
    /// Windows. Pool workers that run [`close_thread_local_connection`] on
    /// exit close their connections before that, so this is only a backstop for
    /// a connection still parked when the thread-local is destroyed.
    pub(super) struct TlsConnectionContainer(
        RefCell<HashMap<Option<AdapterType>, Box<dyn Connection>>>,
    );

    impl TlsConnectionContainer {
        pub(super) fn new() -> Self {
            TlsConnectionContainer(RefCell::new(HashMap::new()))
        }

        pub(super) fn replace(&self, adapter_type: AdapterType, conn: Option<Box<dyn Connection>>) {
            let prev = self.take(adapter_type);
            if let Some(conn) = conn {
                self.0.borrow_mut().insert(slot_of(adapter_type), conn);
            }
            if let Some(prev_conn) = prev {
                // We should avoid nested borrows because they mean we are creating more
                // than one connection when one would be sufficient. But if we reached
                // this branch, we did exactly that (!).
                //
                //     {
                //       let outer_guard = adapter.borrow_tlocal_connection()?;
                //       f(outer_guard.as_mut());  // Pass the conn as ref. GOOD.
                //       {
                //         // We tried to borrow, but a new connection had to
                //         // be created. BAD.
                //         let inner_guard = adapter.borrow_tlocal_connection()?;
                //         ...
                //       }  // Connection from inner_guard returns to CONNECTION.
                //     }  // Connection from outer_guard is returning to CONNECTION,
                //        // but one was already there -- the one from inner_guard.
                //
                // We hope to not reach this branch, but if we do, just close the
                // previous connection and move on.
                drop(prev_conn);
                // An assert could be added here to help finding code that creates
                // a connection instead of taking one as a parameter so that the
                // outermost caller can pass the thread-local one by reference.
                too_many_tlocal_connections();
            }
        }

        pub(super) fn take(&self, adapter_type: AdapterType) -> Option<Box<dyn Connection>> {
            self.0.borrow_mut().remove(&slot_of(adapter_type))
        }

        pub(super) fn take_all(&self) -> HashMap<Option<AdapterType>, Box<dyn Connection>> {
            std::mem::take(&mut *self.0.borrow_mut())
        }

        #[cfg(test)]
        pub(super) fn is_empty(&self) -> bool {
            self.0.borrow().is_empty()
        }
    }

    impl Drop for TlsConnectionContainer {
        fn drop(&mut self) {
            std::mem::forget(std::mem::take(self.0.get_mut()));
        }
    }

    #[inline(never)]
    fn too_many_tlocal_connections() {
        // set a breakpoint on this function to find where nested connections guards are created
        debug_assert!(false, "nested connection guards detected");
    }
}

/// Connection factory that hands a worker thread its cached connection, or
/// creates one via an [`AdapterEngine`] if that thread has none.
///
/// [`MapReduce`] calls both methods from the same worker thread, so a
/// connection returned by `recycle_connection` is the one the next task on that
/// worker picks up.
///
/// How many connections are created concurrently is decided by [MapReduce]
/// from the number of keys and the parallelism of the `dbt_runtime` pool.
pub struct AdapterConnectionFactory {
    engine: Arc<dyn AdapterEngine>,
}

impl AdapterConnectionFactory {
    pub fn new(engine: Arc<dyn AdapterEngine>) -> Self {
        Self { engine }
    }
}

impl ConnectionFactory for AdapterConnectionFactory {
    type Error = Cancellable<AdapterError>;
    type Connection = ConnectionGuard<'static>;

    fn new_connection(&self, node_id: Option<&str>) -> Result<Self::Connection, Self::Error> {
        self.engine.refresh_platform_credential();
        borrow_tlocal_connection_impl(
            self.engine.adapter_type(),
            None,
            node_id.map(|s| s.to_string()),
            self.engine.fingerprint(),
            |state, node_id| self.engine.new_connection(state, node_id),
        )
        .map_err(Cancellable::Error)
    }

    fn recycle_connection(&self, conn_guard: Self::Connection) {
        // Dropping the guard parks the connection in this thread's slot, or closes it
        // if it was discarded (or must not be cached, e.g. DuckDB).
        drop(conn_guard);
    }
}

/// A [`ConnectionFactory`] of [`ConnectionGuard`]s, as used by the metadata adapters.
pub(crate) type DynConnectionFactory =
    dyn ConnectionFactory<Error = Cancellable<AdapterError>, Connection = ConnectionGuard<'static>>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::adapter_impl::AdapterImpl;
    use crate::engine::NoopConnection;
    use crate::sql_types::DefaultTypeOps;
    use crate::stmt_splitter::DefaultStmtSplitter;
    use adbc_core::options::{OptionDatabase, OptionValue};
    use dbt_schemas::schemas::relations::DEFAULT_RESOLVED_QUOTING;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    fn make_conn() -> Box<dyn Connection> {
        Box::new(NoopConnection)
    }

    fn mock_engine(adapter_type: AdapterType) -> Arc<dyn AdapterEngine> {
        let adapter = AdapterImpl::new_mock(
            adapter_type,
            BTreeMap::new(),
            DEFAULT_RESOLVED_QUOTING,
            Arc::new(DefaultTypeOps::new(adapter_type)),
            Arc::new(DefaultStmtSplitter),
        );
        Arc::clone(adapter.engine())
    }

    #[test]
    fn borrow_tlocal_connection_no_override_uses_cached_fingerprint() {
        run_on_fresh_thread(|| {
            CONNECTION.with(|c| assert!(c.take(AdapterType::Databricks).is_none()));
            let engine = mock_engine(AdapterType::Databricks);

            let guard = borrow_tlocal_connection(engine.as_ref(), None, None).unwrap();
            drop(guard);
            drop_thread_local_connection();
        });
    }

    #[test]
    fn borrow_tlocal_connection_databricks_override_uses_fingerprint_for_config() {
        run_on_fresh_thread(|| {
            CONNECTION.with(|c| assert!(c.take(AdapterType::Databricks).is_none()));
            let backend = crate::adapter::adapter_factory::backend_of(AdapterType::Databricks);
            let auth: Arc<dyn dbt_auth::Auth> = dbt_auth::auth_for_backend(backend).into();
            let config = dbt_auth::AdapterConfig::new(dbt_yaml::Mapping::from_iter([(
                "compute".into(),
                true.into(),
            )]));
            let engine: Arc<dyn AdapterEngine> = Arc::new(crate::engine::AdbcEngine::new_mock(
                AdapterType::Databricks,
                auth,
                config,
                DEFAULT_RESOLVED_QUOTING,
                Arc::new(DefaultTypeOps::new(AdapterType::Databricks)),
                Arc::new(DefaultStmtSplitter),
                Arc::new(crate::cache::RelationCache::default()),
                BTreeMap::new(),
            ));

            let mut env = minijinja::Environment::new();
            let databricks_attr = BTreeMap::from([("databricks_compute", "large_warehouse")]);
            let model = BTreeMap::from([("databricks_attr", databricks_attr)]);
            env.add_global("model", minijinja::value::Value::from_serialize(&model));
            let state = State::new_for_env(&env);

            // `compute` block + matching override: exercises `fingerprint_for_config`,
            // which must short-circuit in mock mode (no real auth data in `config`).
            let guard = borrow_tlocal_connection(engine.as_ref(), Some(&state), None).unwrap();
            drop(guard);
            drop_thread_local_connection();
        });
    }

    #[test]
    fn tls_container_stores_tlocal_connections() {
        let c = pri::TlsConnectionContainer::new();
        assert!(c.take(AdapterType::Snowflake).is_none());
        c.replace(AdapterType::Snowflake, Some(make_conn()));
        assert!(c.take(AdapterType::Snowflake).is_some());
        assert!(c.take(AdapterType::Snowflake).is_none());
    }

    // A fresh worker thread isolates TLS state, and is also the only place a
    // connection may be created: `new_connection` asserts it. Nothing else is
    // shared between these cases now that connections live only in the slot of
    // the thread that opened them, so they need no lock against each other.
    fn run_on_fresh_thread(f: impl FnOnce() + Send + 'static) {
        dbt_runtime::testing::block_on_worker(f);
    }

    #[test]
    fn tlocal_connection_lifecycle() {
        run_on_fresh_thread(|| {
            // Ensure thread-local starts empty
            CONNECTION.with(|c| {
                let conn = c.take(AdapterType::Snowflake);
                assert!(conn.is_none());
            });

            let new_connection_calls = AtomicU64::new(0);
            let new_connection_fn = |_: Option<&State>, _: Option<String>| {
                new_connection_calls.fetch_add(1, Ordering::Relaxed);
                Ok(make_conn())
            };
            let guard = borrow_tlocal_connection_impl(
                AdapterType::Snowflake,
                None,
                None,
                0,
                new_connection_fn,
            );
            assert_eq!(new_connection_calls.load(Ordering::Relaxed), 1);
            CONNECTION.with(|c| {
                // Connection is taken, so thread-local should be empty
                assert!(c.take(AdapterType::Snowflake).is_none());
            });
            drop(guard);
            CONNECTION.with(|c| {
                // Connection should be returned to thread-local after guard is dropped
                let conn = c.take(AdapterType::Snowflake);
                assert!(conn.is_some());
                c.replace(AdapterType::Snowflake, conn); // put it back for the next borrow
            });

            // The connection stays in the slot once the node that used it is
            // done, so the next node scheduled on this thread borrows it
            // instead of opening another one.
            let _guard = borrow_tlocal_connection_impl(
                AdapterType::Snowflake,
                None,
                None,
                0,
                new_connection_fn,
            );
            assert_eq!(
                new_connection_calls.load(Ordering::Relaxed),
                1,
                "connection should be reused from the thread-local slot"
            );
        });
    }

    fn borrow_noop() -> ConnectionGuard<'static> {
        borrow_tlocal_connection_impl(
            AdapterType::Snowflake,
            None,
            None,
            0,
            |_, _| Ok(make_conn()),
        )
        .unwrap()
    }

    #[test]
    fn discarded_guard_closes_the_connection_instead_of_returning_it_to_the_slot() {
        run_on_fresh_thread(|| {
            let mut guard = borrow_noop();
            guard.discard_conn_on_drop();
            drop(guard);

            assert!(!tlocal_slot_occupied());
        });
    }

    #[test]
    fn undiscarded_guard_returns_the_connection_to_the_slot() {
        run_on_fresh_thread(|| {
            drop(borrow_noop());

            assert!(tlocal_slot_occupied());
        });
    }

    #[test]
    fn duckdb_guard_is_discarded_on_drop() {
        run_on_fresh_thread(|| {
            let guard =
                borrow_tlocal_connection_impl(AdapterType::DuckDB, None, None, 0, |_, _| {
                    Ok(make_conn())
                })
                .unwrap();
            drop(guard);

            assert!(!tlocal_slot_occupied());
        });
    }

    #[test]
    fn factory_recycle_parks_the_connection_unless_discarded() {
        run_on_fresh_thread(|| {
            let factory = AdapterConnectionFactory::new(mock_engine(AdapterType::Snowflake));

            let mut conn = factory.new_connection(None).unwrap();
            conn.discard_conn_on_drop();
            factory.recycle_connection(conn);
            assert!(!tlocal_slot_occupied());

            let conn = factory.new_connection(None).unwrap();
            factory.recycle_connection(conn);
            assert!(tlocal_slot_occupied());
        });
    }

    #[test]
    fn drop_thread_local_connection_empties_the_slot() {
        run_on_fresh_thread(|| {
            set_multi_adapter_for_thread(true);
            CONNECTION.with(|c| {
                c.replace(AdapterType::Snowflake, Some(make_conn()));
                c.replace(AdapterType::LakeCompute, Some(make_conn()));
            });
            assert!(tlocal_slot_occupied());

            drop_thread_local_connection();

            assert!(!tlocal_slot_occupied());
        });
    }

    /// Counts its drops, and panics in `drop` if asked to.
    struct DropCountingConnection {
        closed: Arc<AtomicUsize>,
        panic_on_drop: bool,
    }

    impl Drop for DropCountingConnection {
        fn drop(&mut self) {
            self.closed.fetch_add(1, Ordering::SeqCst);
            if self.panic_on_drop {
                panic!("driver release failed");
            }
        }
    }

    impl Connection for DropCountingConnection {
        fn new_statement(&mut self) -> adbc_core::error::Result<Box<dyn dbt_adbc::Statement>> {
            NoopConnection.new_statement()
        }

        fn cancel(&mut self) -> adbc_core::error::Result<()> {
            Ok(())
        }

        fn commit(&mut self) -> adbc_core::error::Result<()> {
            Ok(())
        }

        fn rollback(&mut self) -> adbc_core::error::Result<()> {
            Ok(())
        }
    }

    /// Test helper: parks two connections on the only worker of a pool that closes
    /// connections on thread stop, shuts the pool down, and returns how many
    /// were closed. Fails the test if the worker doesn't exit in time.
    fn park_then_shut_down(panic_on_drop: bool) -> usize {
        let closed = Arc::new(AtomicUsize::new(0));
        let rt = dbt_runtime::builder::Builder::new()
            .max_blocking_threads(1)
            // Long enough that the worker can't idle out before shutdown.
            .keep_alive(std::time::Duration::from_secs(600))
            .on_thread_stop(close_thread_local_connection)
            .build();

        let conn = DropCountingConnection {
            closed: Arc::clone(&closed),
            panic_on_drop,
        };
        let other = DropCountingConnection {
            closed: Arc::clone(&closed),
            panic_on_drop: false,
        };
        futures::executor::block_on(rt.spawn_blocking(move || {
            set_multi_adapter_for_thread(true);
            CONNECTION.with(|c| {
                c.replace(AdapterType::Snowflake, Some(Box::new(conn)));
                c.replace(AdapterType::LakeCompute, Some(Box::new(other)));
            });
        }))
        .unwrap();
        assert_eq!(closed.load(Ordering::SeqCst), 0, "parked, not closed");

        assert!(rt.shutdown_timeout(std::time::Duration::from_secs(10)));
        closed.load(Ordering::SeqCst)
    }

    #[test]
    fn worker_exit_closes_the_parked_connection() {
        assert_eq!(park_then_shut_down(false), 2);
    }

    #[test]
    fn a_panicking_connection_close_does_not_break_shutdown() {
        assert_eq!(park_then_shut_down(true), 2);
    }

    #[test]
    fn retiring_another_adapters_connection_keeps_the_open_transaction() {
        run_on_fresh_thread(|| {
            set_multi_adapter_for_thread(true);
            set_open_transaction(None);
            for (adapter_type, still_open) in [
                (AdapterType::Snowflake, true),
                (AdapterType::Redshift, false),
            ] {
                let mut guard = ConnectionGuard::new(adapter_type, make_conn());
                guard.discard_conn_on_drop();
                drop(guard);
                assert_eq!(open_transaction().is_some(), still_open);
            }
        });
    }

    /// A connection tagged with its config fingerprint, like a live one.
    struct FingerprintedConnection(u64);

    impl Connection for FingerprintedConnection {
        fn fingerprint(&self) -> u64 {
            self.0
        }

        fn set_fingerprint(&mut self, fingerprint: u64) {
            self.0 = fingerprint;
        }

        fn new_statement(&mut self) -> adbc_core::error::Result<Box<dyn dbt_adbc::Statement>> {
            NoopConnection.new_statement()
        }

        fn cancel(&mut self) -> adbc_core::error::Result<()> {
            Ok(())
        }

        fn commit(&mut self) -> adbc_core::error::Result<()> {
            Ok(())
        }

        fn rollback(&mut self) -> adbc_core::error::Result<()> {
            Ok(())
        }
    }

    fn platform_opts(token: &str) -> Vec<(OptionDatabase, OptionValue)> {
        let mut builder = dbt_adbc::database::Builder::new(dbt_adbc::Backend::Snowflake);
        builder.with_named_option("dbt_cloud.token", token).unwrap();
        builder
            .with_named_option("dbt_cloud.host", "ab123.us1.dbt.com")
            .unwrap();
        builder
            .with_named_option("dbt_cloud.account_id", "42")
            .unwrap();
        builder.into_iter().collect()
    }

    #[dbt_runtime::worker_test]
    fn platform_token_change_keeps_the_parked_connection() {
        let parked = crate::engine::config_fingerprint(&platform_opts("old-token")).as_u64();
        CONNECTION.with(|c| {
            c.replace(
                AdapterType::Snowflake,
                Some(Box::new(FingerprintedConnection(parked))),
            )
        });

        let after_rotation =
            crate::engine::config_fingerprint(&platform_opts("new-token")).as_u64();
        let calls = AtomicU64::new(0);
        let guard = borrow_tlocal_connection_impl(
            AdapterType::Snowflake,
            None,
            None,
            after_rotation,
            |_, _| {
                calls.fetch_add(1, Ordering::Relaxed);
                Ok(make_conn())
            },
        )
        .unwrap();

        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "parked connection was dropped"
        );
        assert_eq!(guard.fingerprint(), parked);
        drop(guard);
        drop_thread_local_connection();
    }

    // A fingerprint mismatch must discard and recreate the connection — this is
    // what routes a model to a different `databricks_compute`.
    #[test]
    fn mismatched_fingerprint_forces_new_connection() {
        run_on_fresh_thread(|| {
            CONNECTION.with(|c| assert!(c.take(AdapterType::Databricks).is_none()));

            let calls = AtomicU64::new(0);
            let new_connection_fn = |_: Option<&State>, _: Option<String>| {
                calls.fetch_add(1, Ordering::Relaxed);
                Ok(make_conn())
            };
            // `make_conn()` fingerprints as 0, so any non-zero value here is a
            // deliberate mismatch — reused across both scenarios below.
            let mismatched_fingerprint = 42;

            CONNECTION.with(|c| c.replace(AdapterType::Databricks, Some(make_conn())));
            let guard = borrow_tlocal_connection_impl(
                AdapterType::Databricks,
                None,
                None,
                mismatched_fingerprint,
                new_connection_fn,
            )
            .unwrap();
            assert_eq!(
                calls.load(Ordering::Relaxed),
                1,
                "non-matching thread-local connection should be discarded"
            );
            drop(guard);
            drop_thread_local_connection();

            // A matching fingerprint (0) reuses the cached connection instead.
            CONNECTION.with(|c| c.replace(AdapterType::Databricks, Some(make_conn())));
            let guard = borrow_tlocal_connection_impl(
                AdapterType::Databricks,
                None,
                None,
                0,
                new_connection_fn,
            )
            .unwrap();
            assert_eq!(
                calls.load(Ordering::Relaxed),
                1,
                "matching thread-local connection should be reused, not recreated"
            );
            drop(guard);
        });
    }

    fn adapter_switches_open(multi_adapter: bool) -> Vec<AdapterType> {
        dbt_runtime::testing::block_on_worker(move || {
            set_multi_adapter_for_thread(multi_adapter);
            let opened = RefCell::new(Vec::new());
            for (adapter_type, fingerprint) in [
                (AdapterType::Snowflake, 1),
                (AdapterType::DuckDB, 2),
                (AdapterType::Snowflake, 1),
                (AdapterType::LakeCompute, 3),
                (AdapterType::Snowflake, 1),
                (AdapterType::LakeCompute, 3),
            ] {
                let guard =
                    borrow_tlocal_connection_impl(adapter_type, None, None, fingerprint, |_, _| {
                        opened.borrow_mut().push(adapter_type);
                        Ok(Box::new(FingerprintedConnection(fingerprint)))
                    })
                    .unwrap();
                assert_eq!(
                    guard.fingerprint(),
                    fingerprint,
                    "{adapter_type:?} got another adapter's connection"
                );
            }
            drop_thread_local_connection();
            opened.into_inner()
        })
    }

    // Switching adapters on a worker must not close the other adapter's parked connection.
    #[test]
    fn a_worker_keeps_one_connection_per_adapter_type() {
        assert_eq!(
            adapter_switches_open(true),
            [
                AdapterType::Snowflake,
                AdapterType::DuckDB,
                AdapterType::LakeCompute
            ]
        );
    }

    #[test]
    fn without_multi_adapter_a_worker_keeps_one_connection() {
        assert_eq!(
            adapter_switches_open(false),
            [
                AdapterType::Snowflake,
                AdapterType::DuckDB,
                AdapterType::Snowflake,
                AdapterType::LakeCompute,
                AdapterType::Snowflake,
                AdapterType::LakeCompute
            ]
        );
    }

    #[test]
    fn without_multi_adapter_retiring_any_connection_clears_the_open_transaction() {
        run_on_fresh_thread(|| {
            set_multi_adapter_for_thread(false);
            for adapter_type in [AdapterType::Snowflake, AdapterType::Redshift] {
                set_open_transaction(None);
                let mut guard = ConnectionGuard::new(adapter_type, make_conn());
                guard.discard_conn_on_drop();
                drop(guard);
                assert!(open_transaction().is_none());
            }
        });
    }
}
