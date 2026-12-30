//! Filesystem-backed implementation of the schema store.
//!
//! The `dbt-schema-store` persists canonical schemas and, optionally, materialized
//! data for each dbt node.  This module contains the production implementation,
//! which understands the different entry classes (analyzed, frontier, deferred,
//! external) and maps them to their respective on-disk namespaces.

use crate::{
    CanonicalFqn, CanonicalIdentifier, DataStoreTrait, SchemaChanges, SchemaEntry, SchemaOwner,
    SchemaStoreResult, SchemaStoreTrait, parquet_cache::ParquetSchemaCache,
};
use arrow::array::RecordBatch;
use arrow_schema::{ArrowError, Schema, SchemaRef};
use bimap::BiMap;
use futures::StreamExt;
use parquet::arrow::ArrowWriter as ParquetArrowWriter;
use scc::{HashMap as SccHashMap, HashSet as SccHashSet};
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, RwLock},
    time::{Duration, SystemTime},
};

type UniqueId = String;
type Timestamp = u128;

const DATA_DIR_NAME: &str = "data";
/// Epoch-append parquet dir for compile-time analyzed schemas (no TTL).
const SCHEMAS_ANALYZED_DIR: &str = "private/metadata/compile/schemas";
/// Epoch-append parquet dir for warehouse-fetched remote schemas (has TTL).
const SCHEMAS_REMOTE_DIR: &str = "private/metadata/warehouse/schemas";
const DBT_SCHEMA_ORIGIN_KEY: &str = "DBT:schema_origin";

/// Lookup key representing the origin of a schema entry.
///
/// The entry type encodes the guarantees required by the schema store:
/// * [`LookupEntry::Selected`] – models analyzed during the current invocation.
/// * [`LookupEntry::Frontier`] – sources, frontier nodes, and cross-project
///   references whose schemas come from the remote warehouse.
/// * [`LookupEntry::Deferred`] – nodes deferred to another manifest; they also
///   hydrate from remote storage.
/// * [`LookupEntry::External`] – tables outside of the project graph, discovered
///   lazily as DataFusion resolves them.
/// * [`LookupEntry::Local`] – sources, models and snapshots with
///   `schema_origin: local`, where the schema is the YAML columns of the node
///   and not the remote warehouse or the analysis of the node. A local node
///   that is in the selection has a `Selected` entry too; a lookup gives the
///   `Local` one.
#[derive(Hash, Eq, PartialEq, Clone, Debug)]
pub enum LookupEntry {
    Selected(UniqueId),
    Frontier(CanonicalFqn),
    Deferred(CanonicalFqn),
    External(CanonicalFqn),
    Local(CanonicalFqn),
}

impl std::fmt::Display for LookupEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LookupEntry::Selected(unique_id) => write!(f, "Selected({})", unique_id),
            LookupEntry::Local(cfqn) => write!(f, "Local({})", cfqn),
            LookupEntry::Frontier(cfqn) => write!(f, "Frontier({})", cfqn),
            LookupEntry::Deferred(cfqn) => write!(f, "Deferred({})", cfqn),
            LookupEntry::External(cfqn) => write!(f, "External({})", cfqn),
        }
    }
}

/// Cached schema entry wrapper.
#[derive(Debug, Clone)]
struct SchemaEntryWrapper {
    schema_entry: OnceLock<SchemaEntry>,
    #[allow(dead_code)]
    timestamp: u128,
    from_prior_invocation: bool,
}

impl SchemaEntryWrapper {
    pub fn new(schema_entry: SchemaEntry, timestamp: u128, from_prior_invocation: bool) -> Self {
        let once_lock = OnceLock::new();
        once_lock
            .set(schema_entry)
            .expect("OnceLock should not be already set");
        Self {
            schema_entry: once_lock,
            timestamp,
            from_prior_invocation,
        }
    }

    pub fn timestamp(&self) -> u128 {
        self.timestamp
    }
}

/// Interior mutable state shared by [`SchemaStore`].
#[derive(Debug, Clone)]
#[allow(clippy::type_complexity)]
struct SchemaStoreState {
    cached_entries: SccHashMap<LookupEntry, Arc<SchemaEntryWrapper>>,
    /// Parquet-backed caches:
    /// - First cache covers compile-time analyzed schemas (Selected entries, no TTL).
    /// - Second covers warehouse-fetched remote schemas (all other entries, with TTL).
    parquet_caches: (
        Arc<RwLock<ParquetSchemaCache>>,
        Arc<RwLock<ParquetSchemaCache>>,
    ),
}

impl SchemaStoreState {
    /// Pre-populates the state with any schemas already persisted on disk.
    ///
    /// Entries older than their configured interval are considered stale and
    /// will not be registered, forcing a re-fetch.
    ///
    /// Each entry is paired with its optional refresh interval. `None` means
    /// no expiration (cached indefinitely).
    pub fn init(
        target_dir: &Path,
        entries_with_intervals: &[(LookupEntry, Option<Duration>)],
    ) -> Self {
        let cached_schemas = SccHashMap::new();

        // Build interval maps for each dir (analyzed has no TTL; remote has TTL).
        // Only snapshot Selected entries are pre-loaded from the analyzed cache at init.
        // Non-snapshot Selected entries get their schemas computed fresh during compilation;
        // pre-loading them would cause schema_store.exists() to return true prematurely,
        // preventing incremental models from fetching their warehouse schema.
        let analyzed_intervals: Vec<(String, Option<Duration>)> = entries_with_intervals
            .iter()
            .filter_map(|(entry, _)| {
                if let LookupEntry::Selected(uid) = entry {
                    if uid.starts_with("snapshot") {
                        Some((entry.to_string(), None))
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
            .collect();

        let remote_intervals: Vec<(String, Option<Duration>)> = entries_with_intervals
            .iter()
            .filter_map(|(entry, interval)| {
                if matches!(entry, LookupEntry::Selected(_)) {
                    None // selected entries live in analyzed, not remote
                } else {
                    Some((entry.to_string(), *interval))
                }
            })
            .collect();

        let analyzed_dir = target_dir.join(SCHEMAS_ANALYZED_DIR);
        let remote_dir = target_dir.join(SCHEMAS_REMOTE_DIR);

        // analyzed: key filter ON — full set of Selected uids is known at startup.
        // remote: key filter OFF — External entries are not in entries_with_intervals.
        let analyzed = ParquetSchemaCache::load(&analyzed_dir, &analyzed_intervals, false);
        let remote = ParquetSchemaCache::load(&remote_dir, &remote_intervals, true);

        // Pre-populate the SCC map so exists()/get_schema() work normally.
        // Only snapshot Selected entries and all non-Selected entries are pre-loaded.
        let now_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_millis();
        for (entry, interval) in entries_with_intervals {
            if matches!(entry, LookupEntry::Frontier(_)) {
                dbt_common::tracing::dbt_emit::emit_debug_log_message(format!(
                    "Initializing schema store with entry: {:?} and interval: {:?}",
                    entry, interval
                ));
            }

            let key = entry.to_string();
            let maybe = if let LookupEntry::Selected(uid) = entry {
                if uid.starts_with("snapshot") {
                    analyzed.get(&key)
                } else {
                    continue;
                }
            } else {
                remote.get(&key)
            };
            if let Some(schema_entry) = maybe {
                let wrapper = Arc::new(SchemaEntryWrapper::new(schema_entry.clone(), now_ms, true));
                let _ = cached_schemas.upsert_sync(entry.clone(), wrapper);
            }
        }

        let parquet_caches = (
            Arc::new(RwLock::new(analyzed)),
            Arc::new(RwLock::new(remote)),
        );

        Self {
            cached_entries: cached_schemas,
            parquet_caches,
        }
    }

    /// Returns `true` if the requested lookup entry already exists on disk.
    pub fn exists(&self, entry: &LookupEntry) -> bool {
        self.cached_entries.contains_sync(entry)
    }

    /// Async equivalent of [`SchemaStoreState::exists`].
    async fn exists_async(&self, entry: &LookupEntry) -> bool {
        self.cached_entries.contains_async(entry).await
    }

    /// Ensures the given lookup entry is tracked by the cache without eagerly
    /// hydrating the underlying schema.
    pub fn try_register_entry(&self, entry: &LookupEntry) -> Option<Arc<SchemaEntryWrapper>> {
        let (_analyzed, remote) = &self.parquet_caches;
        let key = entry.to_string();
        let guard = remote.read().expect("parquet_cache lock poisoned");
        if guard.contains(&key) {
            let now_ms = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or(Duration::ZERO)
                .as_millis();
            let schema_entry = guard.get(&key)?.clone();
            drop(guard);
            let wrapper = Arc::new(SchemaEntryWrapper::new(schema_entry, now_ms, true));
            let _ = self
                .cached_entries
                .upsert_sync(entry.clone(), wrapper.clone());
            return Some(wrapper);
        }
        None
    }

    /// Retrieves the schema from the cache.
    pub fn get_schema(&self, entry: &LookupEntry) -> Option<SchemaEntry> {
        self.cached_entries
            .read_sync(entry, |_, v| Arc::clone(v))
            .and_then(|wrapper| wrapper.schema_entry.get().cloned())
    }

    /// Async variant of [`SchemaStoreState::get_schema`].
    pub async fn get_schema_async(&self, entry: &LookupEntry) -> Option<SchemaEntry> {
        self.cached_entries
            .read_async(entry, |_, v| Arc::clone(v))
            .await
            .and_then(|wrapper| wrapper.schema_entry.get().cloned())
    }

    /// Writes the canonical schema to the parquet cache and updates the in-memory map.
    pub fn register_schema(
        &self,
        entry: &LookupEntry,
        original_schema: Option<SchemaRef>,
        schema: SchemaRef,
        overwrite: bool,
    ) -> SchemaStoreResult<SchemaEntry> {
        if !overwrite && self.exists(entry) {
            return Ok(self.get_schema(entry).expect("Entry should exist"));
        }

        let (analyzed, remote) = &self.parquet_caches;

        // For External entries, `exists()` only checks `cached_entries`, which
        // is empty for entries not in entries_with_intervals at startup (Externals).
        // Check the parquet cache directly here so `overwrite=false` honours a
        // schema loaded from a previous run's epoch file.
        if !overwrite && !matches!(entry, LookupEntry::Local(_)) {
            let cache = if matches!(entry, LookupEntry::Selected(_)) {
                analyzed
            } else {
                remote
            };
            let guard = cache.read().expect("parquet_cache lock poisoned");
            if let Some(existing) = guard.get(&entry.to_string()).cloned() {
                drop(guard);
                let now_ms = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or(Duration::ZERO)
                    .as_millis();
                let wrapper = Arc::new(SchemaEntryWrapper::new(existing.clone(), now_ms, true));
                let _ = self.cached_entries.upsert_sync(entry.clone(), wrapper);
                return Ok(existing);
            }
        }

        let schema_entry = SchemaEntry::from_sdf_arrow_schema(original_schema, schema);

        // Local entries are always re-derived from YAML column definitions at
        // startup — never persist them to the epoch files. We still insert into
        // cached_entries so the rest of the store machinery works normally.
        if !matches!(entry, LookupEntry::Local(_)) {
            let cache = if matches!(entry, LookupEntry::Selected(_)) {
                analyzed
            } else {
                remote
            };
            let mut guard = cache.write().expect("parquet_cache lock poisoned");
            guard.upsert(entry.to_string(), schema_entry.clone())?;
        }

        let now_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_millis();
        let wrapper = Arc::new(SchemaEntryWrapper::new(schema_entry.clone(), now_ms, false));
        let _ = self.cached_entries.upsert_sync(entry.clone(), wrapper);
        Ok(schema_entry)
    }

    /// Evicts stale entries from the cache based on their refresh intervals.
    ///
    /// Returns the number of entries evicted.
    pub fn evict_stale_entries(
        &self,
        entries_with_intervals: &[(LookupEntry, Option<Duration>)],
    ) -> usize {
        let mut evicted_count = 0;

        for (entry, interval) in entries_with_intervals {
            // Skip entries without a refresh interval (cached indefinitely)
            if interval.is_none() {
                continue;
            }

            // Skip selected entries (they're compiled, not cached remotely)
            if matches!(entry, LookupEntry::Selected(_)) {
                continue;
            }

            // Check if entry exists in cache and if it's stale (logs if stale)
            if let Some(wrapper) = self.cached_entries.read_sync(entry, |_, v| Arc::clone(v))
                && Self::is_entry_stale(entry, wrapper.timestamp(), *interval)
            {
                self.cached_entries.remove_sync(entry);
                let (_analyzed, remote) = &self.parquet_caches;
                remote
                    .write()
                    .expect("parquet_cache lock poisoned")
                    .remove(&entry.to_string());
                evicted_count += 1;
            }
        }

        evicted_count
    }

    /// Checks if a cached entry is stale based on its timestamp and refresh interval.
    fn is_entry_stale(
        entry: &LookupEntry,
        timestamp: u128,
        refresh_interval: Option<Duration>,
    ) -> bool {
        if let Some(interval) = refresh_interval {
            let now_millis = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or(Duration::ZERO)
                .as_millis();
            let age = Duration::from_millis(now_millis.saturating_sub(timestamp) as u64);
            if age > interval {
                dbt_common::tracing::dbt_emit::emit_debug_log_message(format!(
                    "Schema cache entry {:?} is stale (age: {:?}, refresh_interval: {:?})",
                    entry, age, interval
                ));
                return true;
            }
        }
        false
    }
}

/// The most changes [`ChangeLog`] keeps. A reader further behind gets every
/// entry instead, so a long-lived store's log stays bounded.
const CHANGE_LOG_CAP: usize = 16 * 1024;

/// One change [`SchemaStore::changes_since`] reports.
#[derive(Debug, Clone)]
enum Change {
    Registered(CanonicalFqn),
    LookupError(CanonicalFqn, String),
}

/// The changes made after the store was built, newest last.
///
/// Generation `g` means "has seen the first `g - 1` changes": 0 is a reader
/// that has seen nothing, and 1 is the store as built, whose entries were
/// not logged.
#[derive(Debug)]
struct ChangeLog {
    /// The generation before `changes[0]`.
    base: u64,
    changes: VecDeque<Change>,
}

impl Default for ChangeLog {
    fn default() -> Self {
        Self {
            base: 1,
            changes: VecDeque::new(),
        }
    }
}

impl ChangeLog {
    fn generation(&self) -> u64 {
        self.base + self.changes.len() as u64
    }

    fn push(&mut self, change: Change) {
        if self.changes.len() == CHANGE_LOG_CAP {
            self.changes.pop_front();
            self.base += 1;
        }
        self.changes.push_back(change);
    }

    /// The changes after `generation`, or `None` when the log no longer
    /// holds them all (or never did).
    fn since(&self, generation: u64) -> Option<Vec<Change>> {
        if generation < self.base || generation > self.generation() {
            return None;
        }
        let skip = (generation - self.base) as usize;
        Some(self.changes.iter().skip(skip).cloned().collect())
    }
}

/// Primary filesystem-backed implementation of [`SchemaStoreTrait`].
#[derive(Debug)]
pub struct SchemaStore {
    selected: BiMap<CanonicalFqn, UniqueId>,
    /// Behind a lock, because [`SchemaStore::set_local_nodes`] adds a node
    /// that is no longer local.
    frontier: RwLock<BiMap<CanonicalFqn, UniqueId>>,
    deferred: RwLock<BiMap<CanonicalFqn, UniqueId>>,
    external: SccHashSet<CanonicalFqn>,
    /// Behind a lock, because [`SchemaStore::set_local_nodes`] replaces it.
    ///
    /// Lock order: a thread that holds the lock of `deferred` can take this
    /// one. A thread that holds this one does not take another lock.
    local: RwLock<BiMap<CanonicalFqn, UniqueId>>,
    state: SchemaStoreState,
    lookup_errors: RwLock<HashMap<CanonicalFqn, String>>,
    /// Every insert into `state.cached_entries` and `lookup_errors` after
    /// construction, logged once it is visible to readers.
    changes: RwLock<ChangeLog>,
}

impl SchemaStore {
    /// Creates a new filesystem-backed schema store rooted at `cache_dir`.
    ///
    /// `refresh_intervals` maps unique_id -> refresh interval for per-source TTL.
    /// Sources not in the map or with `None` value use no expiration (cached indefinitely).
    ///
    /// `local` maps cfqn -> unique_id for sources with `schema_origin=local`.
    /// `local_schemas` contains the Arrow schemas derived from YAML column definitions.
    /// Schemas are registered during construction.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cache_dir: PathBuf,
        selected: HashMap<CanonicalFqn, UniqueId>,
        frontier: HashMap<CanonicalFqn, UniqueId>,
        local: HashMap<CanonicalFqn, UniqueId>,
        local_schemas: Vec<crate::LocalSchemaEntry>,
        refresh_intervals: HashMap<String, Option<Duration>>,
    ) -> Self {
        // Helper to get refresh interval for a unique_id
        let get_interval = |uid: &String| refresh_intervals.get(uid).copied().flatten();

        // Build entries with their refresh intervals
        let entries_with_intervals: Vec<(LookupEntry, Option<Duration>)> = selected
            .values()
            .map(|uid| (LookupEntry::Selected(uid.clone()), uid))
            .chain(
                frontier
                    .iter()
                    .map(|(cfqn, uid)| (LookupEntry::Frontier(cfqn.clone()), uid)),
            )
            .chain(
                local
                    .iter()
                    .map(|(cfqn, uid)| (LookupEntry::Local(cfqn.clone()), uid)),
            )
            .map(|(entry, uid)| (entry, get_interval(uid)))
            .collect();

        let state = SchemaStoreState::init(&cache_dir, &entries_with_intervals);

        let store = Self {
            selected: selected.into_iter().collect(),
            frontier: RwLock::new(frontier.into_iter().collect()),
            deferred: RwLock::new(BiMap::new()),
            external: SccHashSet::new(),
            local: RwLock::new(local.into_iter().collect()),
            state,
            lookup_errors: RwLock::new(HashMap::new()),
            changes: RwLock::new(ChangeLog::default()),
        };

        // Register local schemas during construction
        for ls in local_schemas {
            store.register_local_schema(&ls);
        }

        store
    }

    fn register_local_schema(&self, local_schema: &crate::LocalSchemaEntry) {
        let entry = LookupEntry::Local(local_schema.cfqn.clone());
        let schema_with_origin = add_schema_origin_metadata(local_schema.schema.clone(), "local");
        let _ = self
            .state
            .register_schema(&entry, None, schema_with_origin, true);
    }

    /// The node of the selection that has the relation `cfqn`.
    pub fn selected_node(&self, cfqn: &CanonicalFqn) -> Option<&UniqueId> {
        self.selected.get_by_left(cfqn)
    }

    fn is_local(&self, cfqn: &CanonicalFqn) -> bool {
        self.local
            .read()
            .expect("local lock poisoned")
            .contains_left(cfqn)
    }

    fn is_local_node(&self, unique_id: &str) -> bool {
        self.local
            .read()
            .expect("local lock poisoned")
            .contains_right(unique_id)
    }

    /// The relation of the local node `unique_id`.
    fn local_relation(&self, unique_id: &str) -> Option<CanonicalFqn> {
        self.local
            .read()
            .expect("local lock poisoned")
            .get_by_right(unique_id)
            .cloned()
    }

    fn is_frontier(&self, cfqn: &CanonicalFqn) -> bool {
        self.frontier
            .read()
            .expect("frontier lock poisoned")
            .contains_left(cfqn)
    }

    /// The relation of the frontier node `unique_id`.
    fn frontier_relation(&self, unique_id: &str) -> Option<CanonicalFqn> {
        self.frontier
            .read()
            .expect("frontier lock poisoned")
            .get_by_right(unique_id)
            .cloned()
    }

    /// The relation that the run defers `unique_id` to.
    fn deferred_relation(&self, unique_id: &str) -> Option<CanonicalFqn> {
        self.deferred
            .read()
            .expect("deferred lock poisoned")
            .get_by_right(unique_id)
            .cloned()
    }

    /// Makes the nodes of `local_schemas` the local nodes of the store, with
    /// these schemas.
    ///
    /// The store reads which nodes have `schema_origin: local`, and their YAML
    /// columns, when it is made. A store that is kept between compiles is
    /// given them again, because the project can be different now:
    ///
    /// * A node that is still local gets its YAML columns as they are now.
    /// * A node that became local gets a `Local` entry. Its `Selected` or
    ///   `Frontier` entry stays, and a lookup gives the `Local` one.
    /// * A node that is no longer local loses its `Local` entry. A lookup
    ///   then gives its `Selected` entry or, for a node that is not in the
    ///   selection, a `Frontier` entry: the schema that the analysis of the
    ///   node registers, or the schema that is fetched for it.
    pub fn set_local_nodes(&self, local_schemas: Vec<crate::LocalSchemaEntry>) {
        // The schemas first: a relation that a lookup finds in `local` then
        // always has its YAML columns.
        for local_schema in &local_schemas {
            self.register_local_schema(local_schema);
        }

        let no_longer_local: Vec<(CanonicalFqn, UniqueId)> = {
            let mut local = self.local.write().expect("local lock poisoned");
            let now_local: HashSet<&CanonicalFqn> = local_schemas
                .iter()
                .map(|local_schema| &local_schema.cfqn)
                .collect();
            let no_longer_local: Vec<_> = local
                .iter()
                .filter(|(cfqn, _)| !now_local.contains(cfqn))
                .map(|(cfqn, unique_id)| (cfqn.clone(), unique_id.clone()))
                .collect();
            for (cfqn, _) in &no_longer_local {
                local.remove_by_left(cfqn);
            }
            for local_schema in &local_schemas {
                local.insert(local_schema.cfqn.clone(), local_schema.unique_id.clone());
            }
            no_longer_local
        };

        for (cfqn, unique_id) in &no_longer_local {
            self.state
                .cached_entries
                .remove_sync(&LookupEntry::Local(cfqn.clone()));
            // A node that is local when the store is made, and that is not in
            // the selection, is in `local` only. Without a `Frontier` entry
            // it is now a relation that the store does not know. A node that
            // is local under another relation now needs no entry.
            if !self.selected.contains_left(cfqn) && !self.is_local_node(unique_id) {
                let _ = self
                    .frontier
                    .write()
                    .expect("frontier lock poisoned")
                    .insert_no_overwrite(cfqn.clone(), unique_id.clone());
            }
        }

        // Last, so a reader of the log can resolve the entries. A local node
        // also answers for the relation that the run defers it to.
        for local_schema in local_schemas {
            if let Some(deferred) = self.deferred_relation(&local_schema.unique_id) {
                self.log(Change::Registered(deferred));
            }
            self.log(Change::Registered(local_schema.cfqn));
        }
        // A relation that has no schema until one is registered for it is not
        // in the log: that registration logs it.
        for (cfqn, unique_id) in no_longer_local {
            for cfqn in [Some(cfqn), self.deferred_relation(&unique_id)]
                .into_iter()
                .flatten()
            {
                if self.exists(&cfqn) {
                    self.log(Change::Registered(cfqn));
                }
            }
        }
    }

    /// Retains a metadata lookup failure for this invocation only.
    pub fn register_lookup_error(&self, cfqn: CanonicalFqn, message: String) {
        self.lookup_errors
            .write()
            .expect("lookup errors lock poisoned")
            .insert(cfqn.clone(), message.clone());
        self.log(Change::LookupError(cfqn, message));
    }

    fn log(&self, change: Change) {
        self.changes
            .write()
            .expect("changes lock poisoned")
            .push(change);
    }

    /// Every entry and lookup error the store holds, as of `generation`.
    fn all_changes(&self, generation: u64) -> SchemaChanges {
        let mut seen = HashSet::new();
        let mut registered = Vec::new();
        self.state.cached_entries.iter_sync(|entry, _| {
            let cfqn = match entry {
                LookupEntry::Selected(unique_id) => self.selected.get_by_right(unique_id).cloned(),
                LookupEntry::Frontier(cfqn)
                | LookupEntry::Deferred(cfqn)
                | LookupEntry::External(cfqn)
                | LookupEntry::Local(cfqn) => Some(cfqn.clone()),
            };
            if let Some(cfqn) = cfqn
                && seen.insert(cfqn.clone())
            {
                registered.push(cfqn);
            }
            true
        });
        // The deferred relation of a local node has no entry of its own: it
        // is answered with the local entry of the node
        // (`resolve_lookup_entry_by_cfqn`).
        for (cfqn, unique_id) in self.deferred.read().expect("deferred lock poisoned").iter() {
            if self.is_local_node(unique_id) && seen.insert(cfqn.clone()) {
                registered.push(cfqn.clone());
            }
        }
        let lookup_errors = self
            .lookup_errors
            .read()
            .expect("lookup errors lock poisoned")
            .iter()
            .map(|(cfqn, message)| (cfqn.clone(), message.clone()))
            .collect();
        SchemaChanges {
            generation,
            registered,
            lookup_errors,
        }
    }

    /// Finds the [`LookupEntry`] corresponding to a canonical FQN.
    ///
    /// `local` is first: the schema of a node with `schema_origin: local` is
    /// its YAML columns for every node that reads it, also when the node is
    /// in the selection and its SQL is analyzed.
    pub fn resolve_lookup_entry_by_cfqn(&self, cfqn: &CanonicalFqn) -> Option<LookupEntry> {
        if self.is_local(cfqn) {
            Some(LookupEntry::Local(cfqn.clone()))
        } else if let Some(unique_id) = self.selected.get_by_left(cfqn) {
            Some(LookupEntry::Selected(unique_id.clone()))
        } else if self.is_frontier(cfqn) {
            Some(LookupEntry::Frontier(cfqn.clone()))
        } else if let Some(unique_id) = self
            .deferred
            .read()
            .expect("deferred lock poisoned")
            .get_by_left(cfqn)
        {
            // `cfqn` is the relation of a node in the environment that the
            // run defers to, for example `prod.stg_orders`. The check of
            // `local` at the top does not find it: `local` has the relation
            // of the node in this environment, `dev.stg_orders`. The two
            // relations are one node, so the node is looked up by its id. A
            // local node declares the schema of both relations, so the entry
            // is its local one.
            match self.local_relation(unique_id) {
                Some(local_cfqn) => Some(LookupEntry::Local(local_cfqn)),
                None => Some(LookupEntry::Deferred(cfqn.clone())),
            }
        } else if self.external.contains_sync(cfqn) {
            Some(LookupEntry::External(cfqn.clone()))
        } else {
            None
        }
    }

    /// Finds the [`LookupEntry`] corresponding to a dbt `unique_id`.
    pub fn resolve_lookup_entry_by_unique_id(&self, unique_id: &str) -> Option<LookupEntry> {
        if let Some(cfqn) = self.local_relation(unique_id) {
            Some(LookupEntry::Local(cfqn))
        } else if self.selected.contains_right(unique_id) {
            Some(LookupEntry::Selected(unique_id.to_string()))
        } else if let Some(cfqn) = self.frontier_relation(unique_id) {
            Some(LookupEntry::Frontier(cfqn))
        } else if self
            .deferred
            .read()
            .expect("deferred lock poisoned")
            .get_by_right(unique_id)
            .is_some()
        {
            debug_assert!(
                false,
                "Deferred entry should be found in either selected or frontier"
            );
            None
        } else {
            None
        }
    }

    /// Registers deferred nodes whose schemas must be sourced from remote storage.
    pub fn set_deferred(&self, deferred: HashMap<CanonicalFqn, UniqueId>) -> bool {
        let mut guard = self.deferred.write().expect("deferred lock poisoned");
        let mut changed = false;
        for (cfqn, uid) in deferred {
            if !guard.contains_left(&cfqn) {
                // A local node answers for its deferred relation with its
                // YAML columns (`resolve_lookup_entry_by_cfqn`), so that
                // relation has a schema from here on.
                let is_local = self.is_local_node(&uid);
                guard.insert(cfqn.clone(), uid);
                let entry = LookupEntry::Deferred(cfqn.clone());
                let cached = self.state.try_register_entry(&entry).is_some();
                if is_local || cached {
                    self.log(Change::Registered(cfqn));
                }
                changed = true;
            }
        }
        changed
    }

    /// Evicts stale entries from the schema store cache.
    ///
    /// Returns the number of entries evicted.
    pub fn evict_stale_entries(
        &self,
        refresh_intervals: &HashMap<String, Option<Duration>>,
    ) -> usize {
        use std::time::Duration;

        let get_interval = |uid: &String| refresh_intervals.get(uid).copied().flatten();

        let frontier = self.frontier.read().expect("frontier lock poisoned");
        let entries_with_intervals: Vec<(LookupEntry, Option<Duration>)> = self
            .selected
            .iter()
            .map(|(_, uid)| (LookupEntry::Selected(uid.clone()), uid))
            .chain(
                frontier
                    .iter()
                    .map(|(cfqn, uid)| (LookupEntry::Frontier(cfqn.clone()), uid)),
            )
            .map(|(entry, uid)| (entry, get_interval(uid)))
            .collect();
        drop(frontier);

        // A local entry is not in the list. It is the YAML columns of its
        // node, so it does not get old, and nothing would read it again.
        self.state.evict_stale_entries(&entries_with_intervals)
    }

    fn visit_cfqn<F>(&self, mut f: F)
    where
        F: FnMut(&CanonicalFqn),
    {
        for (cfqn, _) in self.selected.iter() {
            f(cfqn);
        }
        for (cfqn, _) in self.frontier.read().expect("frontier lock poisoned").iter() {
            f(cfqn);
        }
        for (cfqn, _) in self.deferred.read().expect("deferred lock poisoned").iter() {
            f(cfqn);
        }
        self.external.iter_sync(|cfqn| {
            f(cfqn);
            true
        });
        for (cfqn, _) in self.local.read().expect("local lock poisoned").iter() {
            f(cfqn);
        }
    }

    /// Checks if a schema exists for a specific lookup entry type.
    pub fn exists_by_lookup(&self, entry: &LookupEntry) -> bool {
        self.state.exists(entry)
    }

    /// Re-registers a `Selected` schema as a `Frontier` entry in the remote cache.
    ///
    /// Called after a local model executes so downstream models in the same run
    /// can find the upstream schema as a Frontier cache hit.
    pub fn promote_to_frontier(&self, cfqn: &CanonicalFqn) -> SchemaStoreResult<()> {
        let (_analyzed, remote) = &self.state.parquet_caches;

        let selected_entry = match self.selected.get_by_left(cfqn) {
            Some(uid) => LookupEntry::Selected(uid.clone()),
            None => return Ok(()), // not a selected node; nothing to promote
        };

        let schema_entry = match self.state.get_schema(&selected_entry) {
            Some(s) => s,
            None => return Ok(()), // schema not yet registered; nothing to promote
        };

        let frontier_entry = LookupEntry::Frontier(cfqn.clone());
        let frontier_key = frontier_entry.to_string();
        remote
            .write()
            .expect("remote cache lock poisoned")
            .upsert(frontier_key, schema_entry.clone())?;

        // Also insert into cached_entries so exists()/get_schema() see the entry
        // immediately within the same run.
        let now_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_millis();
        let wrapper = Arc::new(SchemaEntryWrapper::new(schema_entry, now_ms, false));
        let _ = self
            .state
            .cached_entries
            .upsert_sync(frontier_entry, wrapper);
        self.log(Change::Registered(cfqn.clone()));

        Ok(())
    }

    /// Flushes all in-memory parquet-cache entries to disk as new epoch files.
    pub fn save(&self, target_dir: &Path) -> SchemaStoreResult<()> {
        let (analyzed, remote) = &self.state.parquet_caches;

        let mut analyzed_guard = analyzed.write().expect("analyzed cache lock poisoned");
        if !analyzed_guard.is_empty() {
            let analyzed_dir = target_dir.join(SCHEMAS_ANALYZED_DIR);
            analyzed_guard.save_to(&analyzed_dir)?;
        }
        drop(analyzed_guard);

        let mut remote_guard = remote.write().expect("remote cache lock poisoned");
        if !remote_guard.is_empty() {
            let remote_dir = target_dir.join(SCHEMAS_REMOTE_DIR);
            remote_guard.save_to(&remote_dir)?;
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl SchemaStoreTrait for SchemaStore {
    fn lookup_error(&self, cfqn: &CanonicalFqn) -> Option<String> {
        self.lookup_errors
            .read()
            .expect("lookup errors lock poisoned")
            .get(cfqn)
            .cloned()
    }

    fn exists(&self, cfqn: &CanonicalFqn) -> bool {
        let entry = self.resolve_lookup_entry_by_cfqn(cfqn);
        entry.as_ref().is_some_and(|entry| self.state.exists(entry))
    }

    async fn exists_async(&self, cfqn: &CanonicalFqn) -> bool {
        if let Some(entry) = self.resolve_lookup_entry_by_cfqn(cfqn) {
            self.state.exists_async(&entry).await
        } else {
            false
        }
    }

    fn local_relation_of(&self, unique_id: &str) -> Option<CanonicalFqn> {
        self.local_relation(unique_id)
    }

    fn schema_owner(&self, cfqn: &CanonicalFqn) -> Option<SchemaOwner> {
        match self.resolve_lookup_entry_by_cfqn(cfqn)? {
            LookupEntry::Selected(unique_id) => Some(SchemaOwner::Current(unique_id)),
            LookupEntry::Local(cfqn) => self
                .local
                .read()
                .expect("local lock poisoned")
                .get_by_left(&cfqn)
                .cloned()
                .map(SchemaOwner::Current),
            LookupEntry::Frontier(cfqn) => self
                .frontier
                .read()
                .expect("frontier lock poisoned")
                .get_by_left(&cfqn)
                .cloned()
                .map(SchemaOwner::Current),
            LookupEntry::Deferred(cfqn) => self
                .deferred
                .read()
                .expect("deferred lock poisoned")
                .get_by_left(&cfqn)
                .cloned()
                .map(SchemaOwner::Deferred),
            LookupEntry::External(_) => None,
        }
    }

    fn exists_by_unique_id(&self, unique_id: &str) -> bool {
        self.resolve_lookup_entry_by_unique_id(unique_id)
            .is_some_and(|entry| self.state.exists(&entry))
    }

    fn get_schema(&self, cfqn: &CanonicalFqn) -> Option<SchemaEntry> {
        let entry = self.resolve_lookup_entry_by_cfqn(cfqn)?;
        self.state.get_schema(&entry)
    }

    async fn get_schema_async(&self, cfqn: &CanonicalFqn) -> Option<SchemaEntry> {
        let entry = self.resolve_lookup_entry_by_cfqn(cfqn)?;
        self.state.get_schema_async(&entry).await
    }

    fn schema_is_from_prior_invocation(&self, cfqn: &CanonicalFqn) -> bool {
        let Some(entry) = self.resolve_lookup_entry_by_cfqn(cfqn) else {
            return false;
        };
        self.state
            .cached_entries
            .read_sync(&entry, |_, wrapper| wrapper.from_prior_invocation)
            .unwrap_or(false)
    }

    fn get_schema_by_unique_id(&self, unique_id: &str) -> Option<SchemaEntry> {
        let entry = self.resolve_lookup_entry_by_unique_id(unique_id)?;
        self.state.get_schema(&entry)
    }

    async fn get_schema_by_unique_id_async(&self, unique_id: &str) -> Option<SchemaEntry> {
        let entry = self.resolve_lookup_entry_by_unique_id(unique_id)?;
        self.state.get_schema_async(&entry).await
    }

    fn register_schema(
        &self,
        cfqn: &CanonicalFqn,
        original_schema: Option<SchemaRef>,
        schema: SchemaRef,
        overwrite: bool,
    ) -> SchemaStoreResult<SchemaEntry> {
        let entry = if let Some(entry) = self.resolve_lookup_entry_by_cfqn(cfqn) {
            entry
        } else {
            LookupEntry::External(cfqn.clone())
        };
        // The schema of a local node is its YAML columns, registered when the
        // store is made. Nothing replaces it: not the result of the analysis
        // of the node, and not a schema that is read from the warehouse.
        //
        // The rule is here and not at each caller, because the callers do not
        // all know the node: a schema that is fetched for a relation is
        // registered by its name only. The caller gets the schema that the
        // relation has, as it does with `overwrite: false`, and nothing is
        // logged as a change.
        if matches!(entry, LookupEntry::Local(_))
            && let Some(declared) = self.state.get_schema(&entry)
        {
            return Ok(declared);
        }
        let result = self
            .state
            .register_schema(&entry, original_schema, schema, overwrite)?;
        self.lookup_errors
            .write()
            .expect("lookup errors lock poisoned")
            .remove(cfqn);
        if let LookupEntry::External(cfqn) = entry {
            let _ = self.external.insert_sync(cfqn);
        }
        // Last, so a reader of the log can resolve the entry.
        self.log(Change::Registered(cfqn.clone()));
        Ok(result)
    }

    fn promote_to_frontier(&self, cfqn: &CanonicalFqn) -> SchemaStoreResult<()> {
        self.promote_to_frontier(cfqn)
    }

    fn catalog_names(&self) -> Vec<CanonicalIdentifier> {
        let mut catalogs = BTreeSet::new();
        self.visit_cfqn(|cfqn| {
            catalogs.insert(cfqn.catalog().clone());
        });
        catalogs.into_iter().collect()
    }

    fn schema_names(&self, catalog: &CanonicalIdentifier) -> Vec<CanonicalIdentifier> {
        let mut schemas = BTreeSet::new();
        self.visit_cfqn(|cfqn| {
            if cfqn.catalog() == catalog {
                schemas.insert(cfqn.schema().clone());
            }
        });
        schemas.into_iter().collect()
    }

    fn table_names(
        &self,
        catalog: &CanonicalIdentifier,
        schema: &CanonicalIdentifier,
    ) -> Vec<CanonicalIdentifier> {
        let mut tables = BTreeSet::new();
        self.visit_cfqn(|cfqn| {
            if cfqn.catalog() == catalog && cfqn.schema() == schema {
                tables.insert(cfqn.table().clone());
            }
        });
        tables.into_iter().collect()
    }

    /// Reads the generation before the entries, so a change made meanwhile
    /// is at worst reported twice, never lost: each change is logged only
    /// after it is visible.
    fn changes_since(&self, generation: u64) -> SchemaChanges {
        let (current, logged) = {
            let log = self.changes.read().expect("changes lock poisoned");
            let logged = (generation > 0).then(|| log.since(generation)).flatten();
            (log.generation(), logged)
        };
        let Some(logged) = logged else {
            return self.all_changes(current);
        };
        let mut seen = HashSet::new();
        let mut registered = Vec::new();
        let mut lookup_errors = Vec::new();
        for change in logged {
            match change {
                Change::Registered(cfqn) => {
                    if seen.insert(cfqn.clone()) {
                        registered.push(cfqn);
                    }
                }
                Change::LookupError(cfqn, message) => {
                    // Only an error the store still holds: a later
                    // registration clears it, and a later error replaces it.
                    if self.lookup_error(&cfqn).as_ref() == Some(&message)
                        && !lookup_errors.iter().any(|(seen, _)| seen == &cfqn)
                    {
                        lookup_errors.push((cfqn, message));
                    }
                }
            }
        }
        SchemaChanges {
            generation: current,
            registered,
            lookup_errors,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DataStore {
    store_dir: PathBuf,
}

impl DataStore {
    pub fn new(target_dir: PathBuf) -> Self {
        let store_dir = target_dir.join(DATA_DIR_NAME);
        Self { store_dir }
    }
}

#[async_trait::async_trait]
impl DataStoreTrait for DataStore {
    fn persist_data(
        &self,
        cfqn: &CanonicalFqn,
        schema: SchemaRef,
        batches: Vec<RecordBatch>,
    ) -> SchemaStoreResult<usize> {
        let path = self.get_path_to_data(cfqn);
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| {
            ArrowError::IoError(format!("Failed to create directory: {}", path.display()), e)
        })?;
        persist_data_as_parquet_file(schema, true, batches, &path)
    }

    async fn persist_data_async(
        &self,
        cfqn: &CanonicalFqn,
        schema: SchemaRef,
        stream: std::pin::Pin<
            Box<dyn futures::Stream<Item = SchemaStoreResult<RecordBatch>> + Send + 'static>,
        >,
    ) -> SchemaStoreResult<usize> {
        let path = self.get_path_to_data(cfqn);
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| {
            ArrowError::IoError(format!("Failed to create directory: {}", path.display()), e)
        })?;
        persist_data_as_parquet_file_async(schema, true, stream, &path).await
    }

    fn get_path_to_data(&self, cfqn: &CanonicalFqn) -> PathBuf {
        // XXX: Normalize to lowercase to ensure case-insensitive lookups work on
        // case-sensitive filesystems. Using file paths to encode case sensitivity is volatile
        self.store_dir
            .join(cfqn.catalog().to_ascii_lowercase())
            .join(cfqn.schema().to_ascii_lowercase())
            .join(cfqn.table().to_ascii_lowercase())
            .join("output.parquet")
    }
}

fn make_parquet_writer(
    schema: SchemaRef,
    delete_on_error: bool,
    output_path: &Path,
) -> SchemaStoreResult<parquet::arrow::ArrowWriter<std::fs::File>> {
    let parquet_file = std::fs::File::create(output_path).map_err(|e| {
        ArrowError::IoError(
            format!("Failed to create file: {}", output_path.display()),
            e,
        )
    })?;
    match ParquetArrowWriter::try_new(parquet_file, schema, None) {
        Ok(writer) => Ok(writer),
        Err(e) => {
            if delete_on_error {
                std::fs::remove_file(output_path).map_err(|e| {
                    ArrowError::IoError(
                        format!("Failed to remove file: {}", output_path.display()),
                        e,
                    )
                })?;
            }
            Err(ArrowError::ParquetError(format!(
                "Failed to create ParquetArrowWriter: {}",
                e
            )))
        }
    }
}

/// Adds schema origin metadata to an Arrow schema.
fn add_schema_origin_metadata(schema: SchemaRef, origin: &str) -> SchemaRef {
    let mut metadata: HashMap<String, String> = schema.metadata().clone();
    metadata.insert(DBT_SCHEMA_ORIGIN_KEY.to_string(), origin.to_string());
    Arc::new(Schema::new_with_metadata(schema.fields().clone(), metadata))
}

/// Writes the provided record batches to disk using the canonical schema.
fn persist_data_as_parquet_file(
    schema: SchemaRef,
    delete_on_error: bool,
    batches: Vec<RecordBatch>,
    output_path: &Path,
) -> SchemaStoreResult<usize> {
    let mut parquet_writer = make_parquet_writer(schema, delete_on_error, output_path)?;
    let mut num_rows = 0;
    for batch in batches {
        num_rows += batch.num_rows();
        parquet_writer.write(&batch)?;
    }
    parquet_writer.close().map_err(|e| {
        ArrowError::ParquetError(format!(
            "Failed to close ParquetArrowWriter at {}: {}",
            output_path.display(),
            e,
        ))
    })?;
    Ok(num_rows)
}

/// Async variant of [`persist_data_as_parquet_file`].
async fn persist_data_as_parquet_file_async(
    schema: SchemaRef,
    delete_on_error: bool,
    mut stream: std::pin::Pin<
        Box<dyn futures::Stream<Item = SchemaStoreResult<RecordBatch>> + Send + 'static>,
    >,
    output_path: &Path,
) -> SchemaStoreResult<usize> {
    let mut parquet_writer = make_parquet_writer(schema, delete_on_error, output_path)?;
    let mut num_rows = 0;
    while let Some(res) = stream.next().await {
        let batch = match res {
            Ok(batch) => batch,
            Err(e) => {
                parquet_writer.close().map_err(|e| {
                    ArrowError::ParquetError(format!(
                        "Failed to close ParquetArrowWriter at {}: {}",
                        output_path.display(),
                        e,
                    ))
                })?;
                return Err(ArrowError::ParquetError(format!(
                    "Failed to read record batch: {}",
                    e,
                )));
            }
        };
        num_rows += batch.num_rows();
        parquet_writer.write(&batch)?;
    }
    parquet_writer.close().map_err(|e| {
        ArrowError::ParquetError(format!(
            "Failed to close ParquetArrowWriter at {}: {}",
            output_path.display(),
            e,
        ))
    })?;
    Ok(num_rows)
}

/// Reads the Arrow schema embedded in a parquet file and returns it as a
/// [`SchemaEntry`] along with the file's modification timestamp (millis since
/// epoch).
pub fn read_cached_schema_from_parquet(
    table_path: &Path,
) -> SchemaStoreResult<(SchemaEntry, Timestamp)> {
    use parquet::arrow::arrow_reader::{ArrowReaderOptions, ParquetRecordBatchReaderBuilder};

    let file = std::fs::File::open(table_path).map_err(|e| {
        ArrowError::IoError(format!("Failed to open file: {}", table_path.display()), e)
    })?;
    let options = ArrowReaderOptions::new().with_skip_arrow_metadata(false);
    let reader_builder = ParquetRecordBatchReaderBuilder::try_new_with_options(file, options)?;
    let arrow_schema = reader_builder.schema().clone();

    let timestamp = std::fs::metadata(table_path)
        .and_then(|m| m.modified())
        .unwrap_or_else(|_| SystemTime::now())
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or(Duration::from_secs(0))
        .as_millis();

    Ok((
        SchemaEntry::from_sdf_arrow_schema(None, arrow_schema),
        timestamp,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LocalSchemaEntry;
    use arrow_schema::{DataType, Field};
    use std::collections::HashSet;
    use tempfile::TempDir;

    fn schema(column: &str) -> SchemaRef {
        Arc::new(Schema::new(vec![Field::new(column, DataType::Utf8, false)]))
    }

    fn cfqn(table: &str) -> CanonicalFqn {
        CanonicalFqn::new(
            &CanonicalIdentifier::new("db"),
            &CanonicalIdentifier::new("s"),
            &CanonicalIdentifier::new(table),
        )
    }

    fn empty_store(dir: &TempDir) -> SchemaStore {
        SchemaStore::new(
            dir.path().to_path_buf(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            vec![],
            HashMap::new(),
        )
    }

    #[test]
    fn changes_since_zero_lists_every_entry() {
        let dir = TempDir::new().unwrap();
        let local = cfqn("local_src");
        let frontier = cfqn("frontier_src");
        let external = cfqn("external_t");
        let deferred = cfqn("deferred_t");
        let frontier_ids = HashMap::from([(frontier.clone(), "source.pkg.frontier_src".into())]);
        let deferred_ids = HashMap::from([(deferred.clone(), "model.pkg.deferred_t".into())]);

        // A previous run leaves a frontier and a deferred entry in the remote epoch.
        {
            let previous = SchemaStore::new(
                dir.path().to_path_buf(),
                HashMap::new(),
                frontier_ids.clone(),
                HashMap::new(),
                vec![],
                HashMap::new(),
            );
            previous
                .register_schema(&frontier, None, schema("f"), true)
                .unwrap();
            previous.set_deferred(deferred_ids.clone());
            previous
                .register_schema(&deferred, None, schema("d"), true)
                .unwrap();
            previous.save(dir.path()).unwrap();
        }

        let store = SchemaStore::new(
            dir.path().to_path_buf(),
            HashMap::new(),
            frontier_ids,
            HashMap::from([(local.clone(), "source.pkg.local_src".into())]),
            vec![LocalSchemaEntry {
                cfqn: local.clone(),
                unique_id: "source.pkg.local_src".into(),
                schema: schema("l"),
            }],
            HashMap::new(),
        );
        store
            .register_schema(&external, None, schema("e"), true)
            .unwrap();
        store.set_deferred(deferred_ids);

        let changes = store.changes_since(0);
        let registered: HashSet<_> = changes.registered.iter().cloned().collect();
        assert_eq!(
            registered.len(),
            changes.registered.len(),
            "no duplicates: {:?}",
            changes.registered
        );
        assert_eq!(
            registered,
            HashSet::from([local, frontier, external, deferred])
        );
        for cfqn in &changes.registered {
            assert!(store.get_schema(cfqn).is_some(), "{cfqn}");
        }
        assert!(changes.lookup_errors.is_empty());
    }

    #[test]
    fn changes_since_lists_only_later_registrations_and_errors() {
        let dir = TempDir::new().unwrap();
        let store = empty_store(&dir);
        let (earlier, later, missing) = (cfqn("earlier"), cfqn("later"), cfqn("missing"));
        store
            .register_schema(&earlier, None, schema("a"), true)
            .unwrap();

        let generation = store.changes_since(0).generation;
        store
            .register_schema(&later, None, schema("b"), true)
            .unwrap();
        store.register_lookup_error(missing.clone(), "the pull failed".into());

        let changes = store.changes_since(generation);
        assert_eq!(changes.registered, vec![later.clone()]);
        assert_eq!(
            changes.lookup_errors,
            vec![(missing.clone(), "the pull failed".to_string())]
        );

        let none = store.changes_since(changes.generation);
        assert!(none.registered.is_empty(), "{:?}", none.registered);
        assert!(none.lookup_errors.is_empty(), "{:?}", none.lookup_errors);
        assert_eq!(none.generation, changes.generation);

        // A new consumer gets the errors recorded so far, too.
        let everything = store.changes_since(0);
        assert_eq!(
            everything.registered.iter().collect::<HashSet<_>>(),
            HashSet::from([&earlier, &later])
        );
        assert_eq!(
            everything.lookup_errors,
            vec![(missing, "the pull failed".to_string())]
        );
    }

    #[test]
    fn a_reader_behind_the_log_gets_everything() {
        let dir = TempDir::new().unwrap();
        let store = empty_store(&dir);
        // Two past the cap, so the log has dropped generation 1 and its tail
        // (at most the cap) is shorter than the full enumeration.
        let count = CHANGE_LOG_CAP + 2;
        for i in 0..count {
            store
                .register_schema(&cfqn(&format!("t{i}")), None, schema("c"), true)
                .unwrap();
        }
        let changes = store.changes_since(1);
        assert_eq!(changes.registered.len(), count);
        assert_eq!(
            changes.registered.iter().collect::<HashSet<_>>().len(),
            count
        );
    }

    /// A store with one local node, `model.pkg.stg_orders`, that declares the
    /// column `declared`. `selected` says whether the node is in the
    /// selection too.
    fn store_with_a_local_node(dir: &TempDir, selected: bool) -> (SchemaStore, CanonicalFqn) {
        let relation = cfqn("stg_orders");
        let unique_id = "model.pkg.stg_orders";
        let owner = HashMap::from([(relation.clone(), unique_id.to_string())]);
        let store = SchemaStore::new(
            dir.path().to_path_buf(),
            if selected {
                owner.clone()
            } else {
                HashMap::new()
            },
            HashMap::new(),
            owner,
            vec![LocalSchemaEntry {
                cfqn: relation.clone(),
                unique_id: unique_id.to_string(),
                schema: schema("declared"),
            }],
            HashMap::new(),
        );
        (store, relation)
    }

    fn column_of(store: &SchemaStore, cfqn: &CanonicalFqn) -> String {
        let entry = store.get_schema(cfqn).expect("the relation has a schema");
        entry.inner().field(0).name().clone()
    }

    /// A local node that is in the selection is in `selected` and in `local`.
    /// The lookup by relation and the lookup by node both give the local
    /// entry, which is the YAML columns.
    #[test]
    fn a_local_node_in_the_selection_resolves_to_its_local_entry() {
        let dir = TempDir::new().unwrap();
        let (store, relation) = store_with_a_local_node(&dir, true);

        assert_eq!(
            store.resolve_lookup_entry_by_cfqn(&relation),
            Some(LookupEntry::Local(relation.clone()))
        );
        assert_eq!(
            store.resolve_lookup_entry_by_unique_id("model.pkg.stg_orders"),
            Some(LookupEntry::Local(relation.clone()))
        );
        assert_eq!(column_of(&store, &relation), "declared");
    }

    /// The schema of a local node is its YAML columns. The result of its
    /// analysis does not replace it, and neither does a schema that is read
    /// from the warehouse: every caller registers through this function.
    #[test]
    fn a_registration_does_not_replace_the_schema_of_a_local_node() {
        for selected in [true, false] {
            for overwrite in [true, false] {
                let dir = TempDir::new().unwrap();
                let (store, relation) = store_with_a_local_node(&dir, selected);

                let returned = store
                    .register_schema(&relation, None, schema("inferred"), overwrite)
                    .unwrap();

                assert_eq!(returned.inner().field(0).name(), "declared");
                assert_eq!(
                    column_of(&store, &relation),
                    "declared",
                    "selected={selected} overwrite={overwrite}"
                );
            }
        }
    }

    /// With `--defer`, a `ref()` to a node outside the selection names the
    /// relation of the other environment. A local node answers for that
    /// relation with its YAML columns. The relation is also a change: a
    /// reader that follows the log must learn that it has a schema.
    #[test]
    fn the_deferred_relation_of_a_local_node_has_its_yaml_columns() {
        let dir = TempDir::new().unwrap();
        let (store, _) = store_with_a_local_node(&dir, false);
        let deferred = cfqn("prod_stg_orders");
        let generation = store.changes_since(0).generation;

        store.set_deferred(HashMap::from([(
            deferred.clone(),
            "model.pkg.stg_orders".to_string(),
        )]));

        assert_eq!(column_of(&store, &deferred), "declared");
        assert_eq!(
            store.changes_since(generation).registered,
            vec![deferred.clone()]
        );
        // A reader that starts from nothing lists it too.
        assert!(store.changes_since(0).registered.contains(&deferred));
    }

    /// A store that is kept between compiles is given its local nodes again
    /// (`set_local_nodes`). The relation that the run defers a local node to
    /// follows the node: it has the YAML columns as they are now, and it is a
    /// change. When the node is no longer local, the relation does not answer
    /// with the YAML columns.
    #[test]
    fn the_deferred_relation_of_a_local_node_follows_set_local_nodes() {
        let dir = TempDir::new().unwrap();
        let (store, relation) = store_with_a_local_node(&dir, false);
        let unique_id = "model.pkg.stg_orders";
        let deferred = cfqn("prod_stg_orders");
        store.set_deferred(HashMap::from([(deferred.clone(), unique_id.to_string())]));
        let generation = store.changes_since(0).generation;

        store.set_local_nodes(vec![LocalSchemaEntry {
            cfqn: relation.clone(),
            unique_id: unique_id.to_string(),
            schema: schema("declared_now"),
        }]);

        assert_eq!(column_of(&store, &deferred), "declared_now");
        let registered = store.changes_since(generation).registered;
        assert!(registered.contains(&deferred), "{registered:?}");
        assert!(registered.contains(&relation), "{registered:?}");

        store.set_local_nodes(vec![]);

        assert_eq!(
            store.resolve_lookup_entry_by_cfqn(&deferred),
            Some(LookupEntry::Deferred(deferred.clone()))
        );
        assert!(store.get_schema(&deferred).is_none());
        assert!(store.get_schema(&relation).is_none());
    }

    /// The YAML columns of a local node are built again each time a store is
    /// made, and they are never written to disk. So a node that stops being
    /// local has no schema left over from the run in which it was local.
    #[test]
    fn the_schema_of_a_local_node_is_not_kept_on_disk() {
        let dir = TempDir::new().unwrap();
        let relation = {
            let (store, relation) = store_with_a_local_node(&dir, true);
            assert_eq!(column_of(&store, &relation), "declared");
            store.save(dir.path()).unwrap();
            relation
        };

        // The next run: the node sets no origin, and is outside the selection.
        let next = SchemaStore::new(
            dir.path().to_path_buf(),
            HashMap::new(),
            HashMap::from([(relation.clone(), "model.pkg.stg_orders".to_string())]),
            HashMap::new(),
            vec![],
            HashMap::new(),
        );
        assert_eq!(
            next.resolve_lookup_entry_by_cfqn(&relation),
            Some(LookupEntry::Frontier(relation.clone()))
        );
        assert!(next.get_schema(&relation).is_none());
    }

    /// The other direction. An earlier run fetched the table of the node, and
    /// the table of its relation in the environment that the run defers to,
    /// and kept both on disk. Then the node is made local. Both relations are
    /// answered with the YAML columns: `local` is before the frontier and
    /// before the deferred relations, so a schema that was fetched earlier is
    /// not read.
    #[test]
    fn a_fetched_schema_on_disk_does_not_answer_for_a_node_that_is_now_local() {
        let dir = TempDir::new().unwrap();
        let (relation, deferred) = (cfqn("stg_orders"), cfqn("prod_stg_orders"));
        let unique_id = "model.pkg.stg_orders".to_string();
        let owner = HashMap::from([(relation.clone(), unique_id.clone())]);
        let deferred_owner = HashMap::from([(deferred.clone(), unique_id.clone())]);
        {
            let earlier = SchemaStore::new(
                dir.path().to_path_buf(),
                HashMap::new(),
                owner.clone(),
                HashMap::new(),
                vec![],
                HashMap::new(),
            );
            earlier.set_deferred(deferred_owner.clone());
            for fetched in [&relation, &deferred] {
                earlier
                    .register_schema(fetched, None, schema("fetched"), true)
                    .unwrap();
            }
            earlier.save(dir.path()).unwrap();
        }

        let store = SchemaStore::new(
            dir.path().to_path_buf(),
            HashMap::new(),
            HashMap::new(),
            owner,
            vec![LocalSchemaEntry {
                cfqn: relation.clone(),
                unique_id,
                schema: schema("declared"),
            }],
            HashMap::new(),
        );
        store.set_deferred(deferred_owner);

        assert_eq!(column_of(&store, &relation), "declared");
        assert_eq!(column_of(&store, &deferred), "declared");
    }
}
