//! Recursive, concurrent traversal of view definitions.
//!
//! `ViewDefinitionTraverser` wraps a `MetadataAdapter` and drives a BFS over
//! the dependency graph implied by view DDL. Each fetched view's SQL is
//! parsed via `SourcesExtractor::extract_upstreams` to extract upstream
//! references; new references become the next BFS frontier.
//!
//! Concurrency: in-flight fetches and parses run as `tokio::task::JoinSet`
//! tasks; the orchestrator awaits one outcome at a time. Within a single call,
//! `seen_fqns` deduplicates queue entries. Across calls, the long-lived
//! `cache` deduplicates work:
//!
//! - A key in the cache is not fetched again. Two concurrent calls that both
//!   miss the cache for the same key may both fetch it; the first lookup
//!   stored wins, and the other call uses it.
//! - Each view's DDL is parsed at most once per cached definition, however
//!   many calls reach it.
//! - Parsing a large view can allocate many times the size of its DDL, so at
//!   most [`MAX_CONCURRENT_VIEW_PARSES`] parses run at a time, on the blocking
//!   pool.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, OnceLock};

use dbt_adapter::AdapterType;
use dbt_adapter::metadata::{MetadataAdapter, ViewDefinition};
use dbt_adapter_engine::error::{AdapterError, AdapterErrorKind, AdapterResult};
use dbt_common::cancellation::{Cancellable, CancellationToken};
use dbt_common::collections::SccHashMap;
use dbt_common::sources_extractor::{ExtractedUpstreams, SourcesExtractor};
use dbt_frontend_common::FullyQualifiedName;
use dbt_frontend_common::table_functions::TableFunctionReference;
use dbt_schemas::schemas::relations::base::BaseRelation;
use futures::FutureExt as _;
use futures::future::{BoxFuture, Shared};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::Instrument as _;

use crate::stage::{StageDependency, stage_dependencies};

/// The most view definitions parsed at the same time by one traverser.
///
/// Parsing is CPU-bound and its peak memory grows with the size and nesting
/// of the SQL: a large view can need gigabytes. Without a bound, every runtime
/// worker can parse a large view at once.
pub const MAX_CONCURRENT_VIEW_PARSES: usize = 2;

/// The result of a recursive view-definition traversal.
#[derive(Debug, Clone)]
pub struct ViewTraversalResult {
    /// Mapping from a fully-qualified view name to the fetched definition.
    /// All keys are quoted, qualified strings produced by
    /// `BaseRelation::semantic_fqn()`.
    pub view_definitions: BTreeMap<String, ViewDefinition>,

    /// All fully-qualified names that were visited during traversal but are
    /// *not* views — e.g. base tables, system metadata objects, or objects
    /// for which the adapter could not retrieve a DDL (missing / permission
    /// denied). These are the leaves of the dependency graph.
    pub seen_tables: BTreeSet<String>,

    /// `BaseRelation` for each entry of `seen_tables`. Callers that need to
    /// fetch `last_modified_epoch` for these leaves (so out-of-band data
    /// changes get reflected in the run-cache request) use this to avoid
    /// re-parsing FQN strings into relations.
    ///
    /// Keyed by `BaseRelation::semantic_fqn()` — the canonical scheme used
    /// by the run-cache request builder's `parser_seen_relations` map.
    pub leaf_relations: BTreeMap<String, Arc<dyn BaseRelation>>,

    /// A subset of `seen_tables` whose view definitions could not be fetched.
    pub unresolvable_tables: BTreeSet<String>,

    /// Raw text of references skipped because they are not tables (Snowflake
    /// user and table stages); nothing can check their freshness.
    pub unsupported_references: BTreeSet<String>,

    /// Table-valued function calls read by the traversed views. They are not
    /// tables; the caller resolves the tables they read, or runs without
    /// State.
    pub table_functions: BTreeSet<TableFunctionReference>,

    /// Snowflake named stages read by the traversed views, keyed by
    /// dependency name. Stages have no view definition; they are leaves, but
    /// are not in `seen_tables` because they are not relations.
    pub stages: BTreeMap<String, StageDependency>,
}

/// Drives recursive, concurrent traversal of view definitions across a
/// `MetadataAdapter`.
///
/// Owns the long-lived deduplication cache. Each call to `traverse()` reuses
/// the cache, so a view fetched on one call is not fetched again on a later
/// one, and a cached view is parsed once.
///
/// A traverser is `MetadataAdapter`-agnostic — pass any adapter that
/// implements `fetch_view_definitions_inner`. Adapters that haven't been
/// ported yet will surface `NotSupported` from the first fetch call.
pub struct ViewDefinitionTraverser {
    /// The metadata adapter used to fetch view definitions.
    adapter: Arc<dyn MetadataAdapter>,

    sources_extractor: Arc<dyn SourcesExtractor>,

    /// Long-lived deduplication cache. Lives for the lifetime of the
    /// traverser; reused across every `traverse()` call.
    cache: Arc<SccHashMap<String, CachedViewLookup>>,

    /// Bounds the number of concurrent view parses.
    parse_permits: Arc<Semaphore>,
}

/// A view definition with its upstream references, parsed on first use.
struct CachedView {
    definition: ViewDefinition,
    /// The parse, once started. It runs as a detached task, so its result is
    /// kept even if every call that awaits it is dropped.
    parse: OnceLock<ParseFuture>,
}

type ParseFuture = Shared<BoxFuture<'static, AdapterResult<Arc<ViewUpstreams>>>>;

impl CachedView {
    fn new(definition: ViewDefinition) -> Arc<Self> {
        Arc::new(Self {
            definition,
            parse: OnceLock::new(),
        })
    }

    /// The parsed upstreams, if the parse is complete.
    fn upstreams(&self) -> Option<&AdapterResult<Arc<ViewUpstreams>>> {
        self.parse.get().and_then(Shared::peek)
    }
}

/// The references parsed from one view definition.
#[derive(Default)]
struct ViewUpstreams {
    /// Upstream tables and views, as relations keyed like seed relations.
    relations: Vec<Arc<dyn BaseRelation>>,
    /// References that are not tables and can't be checked for updates
    /// (user and table stages).
    unsupported_references: BTreeSet<String>,
    /// Table-valued function calls.
    table_functions: BTreeSet<TableFunctionReference>,
    /// Snowflake named stages, keyed by dependency name.
    stages: BTreeMap<String, StageDependency>,
}

#[derive(Clone)]
enum CachedViewLookup {
    View(Arc<CachedView>),
    NotView,
    Unresolvable,
}

/// The outcome of one in-flight task of a `traverse()` call.
enum TaskOutcome {
    /// Lookups from a fetch.
    Resolved(Vec<(String, CachedViewLookup)>),
    /// The view's upstreams are parsed.
    Parsed(Arc<CachedView>),
}

impl ViewDefinitionTraverser {
    /// Create a traverser bound to the given adapter, with an empty cache.
    pub fn new(
        adapter: Arc<dyn MetadataAdapter>,
        sources_extractor: Arc<dyn SourcesExtractor>,
    ) -> Self {
        Self {
            adapter,
            sources_extractor,
            cache: Arc::new(SccHashMap::default()),
            parse_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_VIEW_PARSES)),
        }
    }

    /// Insert a known `ViewDefinition` directly into the cache, bypassing
    /// any remote fetch. The cache is keyed by `view_def.fqn`. Idempotent
    /// overwrite: replaces any prior entry for the same fqn.
    ///
    /// Intended for selected view models in the current run, whose
    /// compiled SQL is locally available and authoritative.
    pub fn insert_view_definition(&self, view_def: ViewDefinition) {
        self.cache.upsert_sync(
            view_def.fqn.clone(),
            CachedViewLookup::View(CachedView::new(view_def)),
        );
    }

    /// Recursively traverse view definitions starting from the given relations.
    ///
    /// For each fetched view definition, parses its SQL via the
    /// `SourcesExtractor` to extract upstream references and continues the
    /// traversal with those as the next BFS frontier.
    ///
    /// Relations whose `semantic_fqn()` is in `terminal_fqns` are recorded as
    /// leaves (in `seen_tables` / `leaf_relations`) without fetching or
    /// expanding their definition, wherever they appear in the traversal.
    /// Terminal status is per call: it is never written to the shared cache.
    ///
    /// Sequential `traverse()` calls reuse the cache, so a view fetched on one
    /// call is not re-fetched on a later one. Two concurrent calls that race
    /// on the same uncached key may both fetch; each cached view is parsed
    /// once.
    pub async fn traverse(
        &self,
        relations: &[Arc<dyn BaseRelation>],
        terminal_fqns: &BTreeSet<String>,
        token: CancellationToken,
    ) -> AdapterResult<ViewTraversalResult> {
        let mut traversal = Traversal {
            traverser: self,
            adapter_type: self.adapter.adapter_type(),
            terminal_fqns,
            token,
            seen_fqns: BTreeSet::new(),
            seen_relations: BTreeMap::new(),
            view_definitions: BTreeMap::new(),
            unresolvable_tables: BTreeSet::new(),
            unsupported_references: BTreeSet::new(),
            table_functions: BTreeSet::new(),
            stages: BTreeMap::new(),
            queue: relations.iter().cloned().collect(),
            to_fetch: Vec::new(),
            inflight: JoinSet::new(),
        };
        traversal.run().await?;
        Ok(traversal.into_result())
    }
}

/// The state of one `traverse()` call.
struct Traversal<'a> {
    traverser: &'a ViewDefinitionTraverser,
    adapter_type: AdapterType,
    terminal_fqns: &'a BTreeSet<String>,
    token: CancellationToken,
    seen_fqns: BTreeSet<String>,
    seen_relations: BTreeMap<String, Arc<dyn BaseRelation>>,
    view_definitions: BTreeMap<String, Arc<CachedView>>,
    unresolvable_tables: BTreeSet<String>,
    unsupported_references: BTreeSet<String>,
    table_functions: BTreeSet<TableFunctionReference>,
    stages: BTreeMap<String, StageDependency>,
    queue: VecDeque<Arc<dyn BaseRelation>>,
    /// Cache misses not yet submitted for fetching.
    to_fetch: Vec<Arc<dyn BaseRelation>>,
    inflight: JoinSet<AdapterResult<TaskOutcome>>,
}

impl Traversal<'_> {
    async fn run(&mut self) -> AdapterResult<()> {
        loop {
            // 1. Drain the queue, classifying each relation against the cache.
            while let Some(rel) = self.queue.pop_front() {
                let fqn = rel.semantic_fqn();
                if !self.seen_fqns.insert(fqn.clone()) {
                    continue;
                }
                self.seen_relations
                    .entry(fqn.clone())
                    .or_insert_with(|| Arc::clone(&rel));
                if self.terminal_fqns.contains(&fqn) {
                    continue;
                }
                match self.traverser.cache.read_sync(&fqn, |_, e| e.clone()) {
                    Some(lookup) => self.apply(fqn, lookup)?,
                    None => self.to_fetch.push(rel),
                }
            }

            // 2. Submit one batched fetch task for everything not in cache.
            self.spawn_fetch();

            // 3. Wait for at least one in-flight task; loop until done.
            if self.inflight.is_empty() && self.queue.is_empty() {
                return Ok(());
            }
            let outcome = self
                .inflight
                .join_next()
                .await
                .expect("inflight non-empty due to check above")
                .map_err(|e| {
                    AdapterError::new(
                        AdapterErrorKind::Internal,
                        format!("BFS worker panicked: {e}"),
                    )
                })??;
            match outcome {
                TaskOutcome::Resolved(lookups) => {
                    for (fqn, lookup) in lookups {
                        self.apply(fqn, lookup)?;
                    }
                }
                TaskOutcome::Parsed(view) => self.record_upstreams(&view)?,
            }
        }
    }

    /// Record a resolved lookup. A view's upstreams are enqueued once parsed.
    fn apply(&mut self, fqn: String, lookup: CachedViewLookup) -> AdapterResult<()> {
        match lookup {
            CachedViewLookup::View(view) => {
                self.view_definitions
                    .insert(view.definition.fqn.clone(), Arc::clone(&view));
                if view.upstreams().is_some() {
                    self.record_upstreams(&view)?;
                } else {
                    self.spawn_parse(view);
                }
            }
            CachedViewLookup::NotView => { /* leaf: not a view, skip. */ }
            CachedViewLookup::Unresolvable => {
                self.unresolvable_tables.insert(fqn);
            }
        }
        Ok(())
    }

    /// Enqueue the newly-seen upstream references of a parsed view.
    fn record_upstreams(&mut self, view: &CachedView) -> AdapterResult<()> {
        let upstreams = match view.upstreams() {
            Some(Ok(upstreams)) => Arc::clone(upstreams),
            Some(Err(err)) => return Err(err.clone()),
            None => {
                return Err(AdapterError::new(
                    AdapterErrorKind::Internal,
                    format!("upstreams of view {} are not parsed", view.definition.fqn),
                ));
            }
        };
        self.unsupported_references
            .extend(upstreams.unsupported_references.iter().cloned());
        self.table_functions
            .extend(upstreams.table_functions.iter().cloned());
        self.stages.extend(
            upstreams
                .stages
                .iter()
                .map(|(name, stage)| (name.clone(), stage.clone())),
        );
        for rel in &upstreams.relations {
            if !self.seen_fqns.contains(&rel.semantic_fqn()) {
                self.queue.push_back(Arc::clone(rel));
            }
        }
        Ok(())
    }

    /// Parse the view's upstreams once, under a parse permit, on the
    /// blocking pool. Calls that reach the same view wait for that parse.
    fn spawn_parse(&mut self, view: Arc<CachedView>) {
        let parse = view
            .parse
            .get_or_init(|| {
                let adapter_type = self.adapter_type;
                let sources_extractor = Arc::clone(&self.traverser.sources_extractor);
                let permits = Arc::clone(&self.traverser.parse_permits);
                let parsed = Arc::clone(&view);
                let panicked = |e: tokio::task::JoinError| {
                    Err(AdapterError::new(
                        AdapterErrorKind::Internal,
                        format!("view DDL parse task failed: {e}"),
                    ))
                };
                // Not in the caller's span: the parse is shared by every call
                // that reaches the view and can outlive the caller, and a
                // span stays open until all of its tasks end.
                tokio::spawn(async move {
                    let permit = permits
                        .acquire_owned()
                        .await
                        .expect("parse semaphore is never closed");
                    tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        parse_view_upstreams(
                            adapter_type,
                            &parsed.definition,
                            sources_extractor.as_ref(),
                        )
                    })
                    .await
                    .unwrap_or_else(panicked)
                })
                .map(move |joined| joined.unwrap_or_else(panicked))
                .boxed()
                .shared()
            })
            .clone();
        self.inflight.spawn(
            async move {
                // `record_upstreams` reads the result from the view.
                let _ = parse.await;
                Ok(TaskOutcome::Parsed(view))
            }
            .in_current_span(),
        );
    }

    /// Submit one batched fetch for every cache miss.
    fn spawn_fetch(&mut self) {
        if self.to_fetch.is_empty() {
            return;
        }
        let relations = std::mem::take(&mut self.to_fetch);
        let adapter = Arc::clone(&self.traverser.adapter);
        let cache = Arc::clone(&self.traverser.cache);
        let token = self.token.clone();
        self.inflight.spawn(
            async move {
                let view_defs = adapter
                    .fetch_view_definitions(&relations, token)
                    .await
                    .map_err(|cancellable| match cancellable {
                        Cancellable::Error(e) => e,
                        Cancellable::Cancelled => {
                            AdapterError::new(AdapterErrorKind::Cancelled, "fetch cancelled")
                        }
                    })?;
                let mut by_fqn: HashMap<String, ViewDefinition> = view_defs
                    .definitions
                    .into_iter()
                    .map(|v| (v.fqn.clone(), v))
                    .collect();
                let mut resolved = Vec::with_capacity(relations.len());
                for rel in relations {
                    let fqn = rel.semantic_fqn();
                    let lookup = if let Some(view_def) = by_fqn.remove(&fqn) {
                        CachedViewLookup::View(CachedView::new(view_def))
                    } else if view_defs.unresolvable.contains(&fqn) {
                        CachedViewLookup::Unresolvable
                    } else {
                        CachedViewLookup::NotView
                    };
                    // Keep a lookup another call stored first, such as a
                    // compiled definition inserted during the fetch, so a
                    // cached view is never replaced and parsed again.
                    let lookup = cache
                        .entry_async(fqn.clone())
                        .await
                        .or_insert(lookup)
                        .get()
                        .clone();
                    resolved.push((fqn, lookup));
                }
                Ok(TaskOutcome::Resolved(resolved))
            }
            .in_current_span(),
        );
    }

    fn into_result(self) -> ViewTraversalResult {
        let view_keys: BTreeSet<String> = self.view_definitions.keys().cloned().collect();
        let seen_tables: BTreeSet<String> = self
            .seen_fqns
            .into_iter()
            .filter(|fqn| !view_keys.contains(fqn))
            .collect();
        // `seen_relations` is already keyed by `semantic_fqn()` (the BFS dedup
        // key), which matches `seen_tables` and the request builder's
        // `parser_seen_relations` convention. Filter to non-view leaves.
        let leaf_relations: BTreeMap<String, Arc<dyn BaseRelation>> = self
            .seen_relations
            .into_iter()
            .filter(|(fqn, _)| seen_tables.contains(fqn))
            .collect();
        ViewTraversalResult {
            view_definitions: self
                .view_definitions
                .into_iter()
                .map(|(k, v)| (k, v.definition.clone()))
                .collect(),
            seen_tables,
            leaf_relations,
            unresolvable_tables: self.unresolvable_tables,
            unsupported_references: self.unsupported_references,
            table_functions: self.table_functions,
            stages: self.stages,
        }
    }
}

/// Parse a view definition into its upstream relations and its references
/// that are not tables.
fn parse_view_upstreams(
    adapter_type: AdapterType,
    view_def: &ViewDefinition,
    sources_extractor: &dyn SourcesExtractor,
) -> AdapterResult<Arc<ViewUpstreams>> {
    let extracted = extract_referenced_tables(adapter_type, view_def, sources_extractor)?;
    let table_functions = extracted.table_functions.clone();
    // A stage in a view is qualified with the view's defaults
    let mut unsupported_references = BTreeSet::new();
    let stages = stage_dependencies(
        adapter_type,
        &extracted,
        &view_def.default_catalog,
        &view_def.default_schema,
        &mut unsupported_references,
    );
    let mut upstreams = ViewUpstreams {
        relations: Vec::with_capacity(extracted.tables.len()),
        unsupported_references,
        table_functions,
        stages,
    };
    for ref_fqn in extracted.tables.into_iter().map(|nr| nr.into_inner()) {
        if is_snowflake_stage_reference(adapter_type, &ref_fqn) {
            continue;
        }
        // `ref_fqn` is a `FullyQualifiedName` with separate catalog/schema/table
        // identifiers. Build a synthetic `BaseRelation` from those parts so
        // the cache key derives from `semantic_fqn()`, matching seed relations.
        match synthetic_relation_from_parts(&ref_fqn, adapter_type) {
            Ok(rel) => upstreams.relations.push(rel),
            Err(e) => unreachable!("synthetic relation construction should not fail: {e}"),
        }
    }
    Ok(Arc::new(upstreams))
}

/// Parse `view_def.definition` and return the qualified upstream references.
///
/// Routes through `SourcesExtractor::extract_upstreams`, using `adapter_type`
/// (which carries the dialect) and `view_def.default_catalog` /
/// `view_def.default_schema`. Returns each upstream table reference as a
/// `FullyQualifiedName` (parsed catalog/schema/table parts), not a stringified
/// form.
///
/// Returning the parsed parts (rather than the stringified form) avoids
/// a round-trip mismatch: `FullyQualifiedName::Display` is a naive,
/// non-round-trippable dot-separated format like `DB.S.T`, while
/// `BaseRelation::semantic_fqn()` produces the quoted form `"DB"."S"."T"`.
/// The BFS orchestrator constructs synthetic relations directly from
/// these parts and uses `semantic_fqn()` as the cache key, ensuring
/// byte-identical keys with seed relations.
fn extract_referenced_tables(
    adapter_type: AdapterType,
    view_def: &ViewDefinition,
    sources_extractor: &dyn SourcesExtractor,
) -> AdapterResult<ExtractedUpstreams> {
    sources_extractor
        .extract_upstreams(
            adapter_type,
            &view_def.definition,
            &view_def.default_catalog,
            &view_def.default_schema,
            false,
        )
        .map_err(|e| {
            AdapterError::new(
                AdapterErrorKind::UnexpectedResult,
                format!("failed to extract source tables from view DDL: {e}"),
            )
        })
}

/// Whether `fqn` names a Snowflake stage rather than a table.
///
/// The `SourcesExtractor` boundary returns plain names, so a stage is
/// recognizable only by its leading `@` (an unquoted Snowflake identifier
/// cannot start with `@`). Other engines give `@` other meanings, so only
/// Snowflake references are checked.
pub fn is_snowflake_stage_reference(adapter_type: AdapterType, fqn: &FullyQualifiedName) -> bool {
    adapter_type == AdapterType::Snowflake && fqn.table().name().starts_with('@')
}

/// Build a synthetic `Arc<dyn BaseRelation>` from the parsed parts of a
/// `FullyQualifiedName` so its `semantic_fqn()` round-trips to the same
/// cache key seed relations use.
///
/// Returns the underlying `do_create_relation` error if construction fails,
/// so callers can include it in diagnostics.
fn synthetic_relation_from_parts(
    fqn: &FullyQualifiedName,
    adapter_type: AdapterType,
) -> Result<Arc<dyn BaseRelation>, minijinja::Error> {
    let q = dbt_schemas::schemas::common::ResolvedQuoting {
        database: true,
        schema: true,
        identifier: true,
    };
    let b = dbt_adapter::relation::do_create_relation(
        adapter_type,
        fqn.catalog().name().to_string(),
        fqn.schema().name().to_string(),
        Some(fqn.table().name().to_string()),
        None,
        q,
    )?;
    Ok(Arc::from(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbt_adapter::AdapterType;
    use dbt_adapter::metadata::{
        CatalogAndSchema, MetadataAdapter, MetadataFreshness, RelationSchemaPair, RelationVec,
    };
    use dbt_adapter_core::ExecutionPhase;
    use dbt_adapter_engine::error::AdapterResult;
    use dbt_common::AsyncAdapterResult;
    use dbt_common::cancellation::CancellationToken;
    use dbt_common::sources_extractor::ExtractedUpstreams;
    use dbt_frontend_common::error::FrontendResult;
    use dbt_frontend_common::named_reference::NamedReference;
    use dbt_frontend_common::stage_ref::StageReference;
    use dbt_schemas::schemas::common::ResolvedQuoting;
    use dbt_schemas::schemas::legacy_catalog::{CatalogTable, ColumnMetadata};
    use dbt_schemas::schemas::relations::base::{BaseRelation, RelationPattern};
    use dbt_tasks_sa::sources_extractor::DefaultSourcesExtractor;
    use parking_lot::Mutex as PlMutex;
    use std::collections::{BTreeMap, BTreeSet, HashMap};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockAdapter {
        graph: HashMap<String, Option<String>>,
        unresolvable: BTreeSet<String>,
        call_counts: Arc<PlMutex<HashMap<String, usize>>>,
        latency_ms: u64,
        errors: HashMap<String, String>,
        /// Fetches of this key wait here until the barrier is full.
        barrier: Option<(String, Arc<tokio::sync::Barrier>)>,
    }

    impl MockAdapter {
        fn new(graph: HashMap<String, Option<String>>) -> Self {
            Self {
                graph,
                unresolvable: BTreeSet::new(),
                call_counts: Arc::new(PlMutex::new(HashMap::new())),
                latency_ms: 0,
                errors: HashMap::new(),
                barrier: None,
            }
        }

        /// Hold each fetch of `fqn` until `n` fetches of it are running.
        fn with_barrier(mut self, fqn: String, n: usize) -> Self {
            self.barrier = Some((fqn, Arc::new(tokio::sync::Barrier::new(n))));
            self
        }

        #[allow(dead_code)]
        fn with_latency(mut self, ms: u64) -> Self {
            self.latency_ms = ms;
            self
        }

        #[allow(dead_code)]
        fn count_for(&self, fqn: &str) -> usize {
            self.call_counts.lock().get(fqn).copied().unwrap_or(0)
        }

        #[allow(dead_code)]
        fn with_error(mut self, fqn: String, msg: &str) -> Self {
            self.errors.insert(fqn, msg.to_string());
            self
        }

        fn with_unresolvable(mut self, fqn: String) -> Self {
            self.unresolvable.insert(fqn);
            self
        }
    }

    impl MetadataAdapter for MockAdapter {
        fn adapter_type(&self) -> AdapterType {
            AdapterType::Snowflake
        }

        fn build_schemas_from_stats_sql(
            &self,
            _: Arc<arrow_array::RecordBatch>,
        ) -> AdapterResult<BTreeMap<String, CatalogTable>> {
            Ok(Default::default())
        }
        fn build_columns_from_get_columns(
            &self,
            _: Arc<arrow_array::RecordBatch>,
        ) -> AdapterResult<BTreeMap<String, BTreeMap<String, ColumnMetadata>>> {
            Ok(Default::default())
        }
        fn create_schemas_if_not_exists(
            &self,
            _: &minijinja::State<'_, '_>,
            _: Vec<(String, String, String)>,
        ) -> AdapterResult<Vec<(String, String, String, AdapterResult<()>)>> {
            Ok(vec![])
        }
        fn list_relations_schemas_inner(
            &self,
            _: Option<String>,
            _: Option<ExecutionPhase>,
            _: &[Arc<dyn BaseRelation>],
            _: Option<&str>,
            _: CancellationToken,
        ) -> AsyncAdapterResult<'_, HashMap<String, AdapterResult<Arc<arrow_schema::Schema>>>>
        {
            Box::pin(async { Ok(Default::default()) })
        }
        fn list_relations_schemas_by_patterns_inner(
            &self,
            _: &[RelationPattern],
            _: CancellationToken,
        ) -> AsyncAdapterResult<'_, Vec<(String, AdapterResult<RelationSchemaPair>)>> {
            Box::pin(async { Ok(vec![]) })
        }
        fn freshness_inner(
            &self,
            _: &[Arc<dyn BaseRelation>],
            _: CancellationToken,
        ) -> AsyncAdapterResult<'_, BTreeMap<String, MetadataFreshness>> {
            Box::pin(async { Ok(Default::default()) })
        }
        fn list_relations_in_parallel_inner(
            &self,
            _: &[CatalogAndSchema],
            _: CancellationToken,
            _: bool,
        ) -> AsyncAdapterResult<'_, BTreeMap<CatalogAndSchema, AdapterResult<RelationVec>>>
        {
            Box::pin(async { Ok(Default::default()) })
        }

        fn fetch_view_definitions_inner<'a>(
            &'a self,
            relations: &'a [Arc<dyn BaseRelation>],
            _token: CancellationToken,
        ) -> AsyncAdapterResult<'a, dbt_adapter::metadata::ViewDefinitionFetchResult> {
            let latency = self.latency_ms;
            let counts = Arc::clone(&self.call_counts);
            let graph = self.graph.clone();
            let errors = self.errors.clone();
            let unresolvable = self.unresolvable.clone();
            let fqns: Vec<String> = relations.iter().map(|r| r.semantic_fqn()).collect();
            let barrier = self
                .barrier
                .as_ref()
                .filter(|(fqn, _)| fqns.contains(fqn))
                .map(|(_, barrier)| Arc::clone(barrier));

            Box::pin(async move {
                if let Some(barrier) = barrier {
                    barrier.wait().await;
                }
                if latency > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(latency)).await;
                }
                {
                    let mut counts = counts.lock();
                    for fqn in &fqns {
                        *counts.entry(fqn.clone()).or_default() += 1;
                    }
                }
                for fqn in &fqns {
                    if let Some(msg) = errors.get(fqn) {
                        return Err(Cancellable::Error(AdapterError::new(
                            AdapterErrorKind::Driver,
                            msg.clone(),
                        )));
                    }
                }
                let mut out = Vec::new();
                for fqn in &fqns {
                    if let Some(Some(sql)) = graph.get(fqn) {
                        out.push(ViewDefinition {
                            fqn: fqn.clone(),
                            definition: sql.clone(),
                            dialect: AdapterType::Snowflake,
                            default_catalog: "DB".to_string(),
                            default_schema: "S".to_string(),
                        });
                    }
                }
                let unresolvable = fqns
                    .into_iter()
                    .filter(|fqn| unresolvable.contains(fqn))
                    .collect();
                Ok(dbt_adapter::metadata::ViewDefinitionFetchResult {
                    definitions: out,
                    unresolvable,
                })
            })
        }
    }

    fn rel(name: &str) -> Arc<dyn BaseRelation> {
        let q = ResolvedQuoting {
            database: true,
            schema: true,
            identifier: true,
        };
        let b = dbt_adapter::relation::do_create_relation(
            AdapterType::Snowflake,
            "DB".to_string(),
            "S".to_string(),
            Some(name.to_string()),
            None,
            q,
        )
        .expect("create_relation");
        Arc::from(b)
    }

    #[dbt_runtime::test]
    async fn extract_referenced_tables_returns_empty_for_constant_select() {
        let v = ViewDefinition {
            fqn: r#""DB"."S"."V""#.to_string(),
            definition: "CREATE VIEW v AS SELECT 1 AS x".to_string(),
            dialect: AdapterType::Snowflake,
            default_catalog: "DB".to_string(),
            default_schema: "S".to_string(),
        };
        let refs = extract_referenced_tables(AdapterType::Snowflake, &v, &DefaultSourcesExtractor)
            .expect("parse ok")
            .tables;
        assert!(refs.is_empty(), "expected no upstream refs, got {refs:?}");
    }

    #[dbt_runtime::test]
    async fn extract_referenced_tables_finds_qualified_ref() {
        let v = ViewDefinition {
            fqn: r#""DB"."S"."V""#.to_string(),
            definition: "CREATE VIEW v AS SELECT * FROM upstream_t".to_string(),
            dialect: AdapterType::Snowflake,
            default_catalog: "DB".to_string(),
            default_schema: "S".to_string(),
        };
        let refs = extract_referenced_tables(AdapterType::Snowflake, &v, &DefaultSourcesExtractor)
            .expect("parse ok")
            .tables;
        // The unqualified `upstream_t` must come back qualified against the
        // view's default catalog/schema. Snowflake normalizes unquoted
        // identifiers to uppercase.
        assert_eq!(refs.len(), 1);
        let only = refs.into_iter().next().unwrap();
        assert_eq!(only.catalog().name(), "DB");
        assert_eq!(only.schema().name(), "S");
        assert_eq!(only.table().name(), "UPSTREAM_T");
    }

    #[dbt_runtime::test]
    async fn single_view_no_deps_yields_one_view_zero_tables() {
        let mut graph = HashMap::new();
        let v_fqn = rel("V").semantic_fqn();
        graph.insert(v_fqn.clone(), Some("SELECT 1 AS x".to_string()));

        let adapter = Arc::new(MockAdapter::new(graph)) as Arc<dyn MetadataAdapter>;
        let traverser =
            ViewDefinitionTraverser::new(Arc::clone(&adapter), Arc::new(DefaultSourcesExtractor));

        let result = traverser
            .traverse(
                &[rel("V")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");

        assert_eq!(result.view_definitions.len(), 1);
        assert!(result.view_definitions.contains_key(&v_fqn));
        assert!(
            result.seen_tables.is_empty(),
            "got: {:?}",
            result.seen_tables
        );
    }

    #[dbt_runtime::test]
    async fn linear_chain_v1_to_v2_to_t1() {
        let v1 = rel("V1").semantic_fqn();
        let v2 = rel("V2").semantic_fqn();
        let t1 = rel("T1").semantic_fqn();

        let mut graph = HashMap::new();
        graph.insert(v1.clone(), Some("SELECT * FROM V2".to_string()));
        graph.insert(v2.clone(), Some("SELECT * FROM T1".to_string()));
        graph.insert(t1.clone(), None); // table, not a view

        let adapter = Arc::new(MockAdapter::new(graph)) as Arc<dyn MetadataAdapter>;
        let traverser =
            ViewDefinitionTraverser::new(Arc::clone(&adapter), Arc::new(DefaultSourcesExtractor));

        let result = traverser
            .traverse(
                &[rel("V1")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");

        assert_eq!(result.view_definitions.len(), 2);
        assert!(result.view_definitions.contains_key(&v1));
        assert!(result.view_definitions.contains_key(&v2));
        assert_eq!(result.seen_tables.len(), 1);
        assert!(result.seen_tables.contains(&t1));
    }

    #[dbt_runtime::test]
    async fn synthetic_relation_round_trips_through_fqn_parts() {
        // Build a relation, parse a SQL "SELECT * FROM <its-name>", and
        // assert that the synthetic relation built from the parsed FQN parts
        // produces a `semantic_fqn()` byte-equal to the original.
        let r1 = rel("X");
        let original_fqn = r1.semantic_fqn();
        let v = ViewDefinition {
            fqn: r#""DB"."S"."V""#.to_string(),
            definition: format!("SELECT * FROM {}", original_fqn),
            dialect: AdapterType::Snowflake,
            default_catalog: "DB".to_string(),
            default_schema: "S".to_string(),
        };
        let refs = extract_referenced_tables(AdapterType::Snowflake, &v, &DefaultSourcesExtractor)
            .expect("parse ok")
            .tables;
        assert_eq!(refs.len(), 1);
        let parsed = refs.into_iter().next().unwrap().into_inner();
        let r2 =
            synthetic_relation_from_parts(&parsed, AdapterType::Snowflake).expect("synthetic ok");
        assert_eq!(original_fqn, r2.semantic_fqn());
    }

    #[dbt_runtime::test]
    async fn diamond_t1_fetched_once() {
        let v1 = rel("V1").semantic_fqn();
        let v2 = rel("V2").semantic_fqn();
        let v3 = rel("V3").semantic_fqn();
        let t1 = rel("T1").semantic_fqn();

        let mut graph = HashMap::new();
        graph.insert(
            v1.clone(),
            Some("SELECT * FROM V2 UNION ALL SELECT * FROM V3".to_string()),
        );
        graph.insert(v2.clone(), Some("SELECT * FROM T1".to_string()));
        graph.insert(v3.clone(), Some("SELECT * FROM T1".to_string()));
        graph.insert(t1.clone(), None);

        let mock = Arc::new(MockAdapter::new(graph));
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let traverser = ViewDefinitionTraverser::new(adapter, Arc::new(DefaultSourcesExtractor));

        let result = traverser
            .traverse(
                &[rel("V1")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");

        assert_eq!(result.view_definitions.len(), 3);
        assert!(result.seen_tables.contains(&t1));

        // T1 fetched at most once.
        assert_eq!(mock.count_for(&t1), 1, "t1 fetched more than once");
    }

    #[dbt_runtime::test]
    async fn cycle_v1_to_v2_to_v1_terminates() {
        let v1 = rel("V1").semantic_fqn();
        let v2 = rel("V2").semantic_fqn();

        let mut graph = HashMap::new();
        graph.insert(v1.clone(), Some("SELECT * FROM V2".to_string()));
        graph.insert(v2.clone(), Some("SELECT * FROM V1".to_string()));

        let mock = Arc::new(MockAdapter::new(graph));
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let traverser = ViewDefinitionTraverser::new(adapter, Arc::new(DefaultSourcesExtractor));

        // If the cycle isn't terminated, this test hangs forever.
        // Wrap in a timeout to fail fast.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            traverser.traverse(
                &[rel("V1")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            ),
        )
        .await
        .expect("traverse timed out — cycle not terminated")
        .expect("traverse error");

        assert_eq!(result.view_definitions.len(), 2);
        assert_eq!(mock.count_for(&v1), 1);
        assert_eq!(mock.count_for(&v2), 1);
    }

    #[dbt_runtime::test]
    async fn cross_call_dedup() {
        let v1 = rel("V1").semantic_fqn();

        let mut graph = HashMap::new();
        graph.insert(v1.clone(), Some("SELECT 1".to_string()));

        let mock = Arc::new(MockAdapter::new(graph));
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let traverser = ViewDefinitionTraverser::new(adapter, Arc::new(DefaultSourcesExtractor));

        traverser
            .traverse(
                &[rel("V1")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");
        traverser
            .traverse(
                &[rel("V1")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");

        // V1 fetched exactly once across both calls.
        assert_eq!(mock.count_for(&v1), 1);
    }

    #[dbt_runtime::test]
    async fn unresolvable_relation_is_preserved_on_cache_hit() {
        let secure_view = rel("SECURE_VIEW").semantic_fqn();
        let graph = HashMap::new();

        let mock = Arc::new(MockAdapter::new(graph).with_unresolvable(secure_view.clone()));
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let traverser = ViewDefinitionTraverser::new(adapter, Arc::new(DefaultSourcesExtractor));

        let first = traverser
            .traverse(
                &[rel("SECURE_VIEW")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("first traversal");
        assert!(first.seen_tables.contains(&secure_view));
        assert!(first.unresolvable_tables.contains(&secure_view));

        let second = traverser
            .traverse(
                &[rel("SECURE_VIEW")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("second traversal");
        assert!(second.seen_tables.contains(&secure_view));
        assert!(second.unresolvable_tables.contains(&secure_view));
        assert_eq!(mock.count_for(&secure_view), 1);
    }

    #[dbt_runtime::test]
    async fn fetch_error_propagates() {
        let v1 = rel("V1").semantic_fqn();
        let mut graph = HashMap::new();
        graph.insert(v1.clone(), Some("SELECT 1".to_string()));

        let mock = Arc::new(MockAdapter::new(graph).with_error(v1.clone(), "boom"));
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let traverser = ViewDefinitionTraverser::new(adapter, Arc::new(DefaultSourcesExtractor));

        let err = traverser
            .traverse(
                &[rel("V1")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect_err("expected error");

        assert!(err.to_string().contains("boom"), "got: {err}");
    }

    #[dbt_runtime::test]
    async fn insert_view_definition_skips_remote_fetch() {
        let v1 = rel("V1").semantic_fqn();
        let mock =
            Arc::new(MockAdapter::new(HashMap::new()).with_error(v1.clone(), "must not fetch"));
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let traverser = ViewDefinitionTraverser::new(adapter, Arc::new(DefaultSourcesExtractor));

        traverser.insert_view_definition(ViewDefinition {
            fqn: v1.clone(),
            definition: "SELECT 1".to_string(),
            dialect: AdapterType::Snowflake,
            default_catalog: "DB".to_string(),
            default_schema: "S".to_string(),
        });

        let result = traverser
            .traverse(
                &[rel("V1")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");

        assert_eq!(result.view_definitions.len(), 1);
        assert!(result.view_definitions.contains_key(&v1));
        assert_eq!(mock.count_for(&v1), 0, "must not fetch primed view");
    }

    #[dbt_runtime::test]
    async fn insert_view_definition_overrides_existing_entry() {
        let v1 = rel("V1").semantic_fqn();
        let mut graph = HashMap::new();
        graph.insert(v1.clone(), Some("SELECT 'remote'".to_string()));

        let mock = Arc::new(MockAdapter::new(graph));
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let traverser = ViewDefinitionTraverser::new(adapter, Arc::new(DefaultSourcesExtractor));

        traverser
            .traverse(
                &[rel("V1")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");
        assert_eq!(mock.count_for(&v1), 1);

        traverser.insert_view_definition(ViewDefinition {
            fqn: v1.clone(),
            definition: "SELECT 'compiled'".to_string(),
            dialect: AdapterType::Snowflake,
            default_catalog: "DB".to_string(),
            default_schema: "S".to_string(),
        });

        let result = traverser
            .traverse(
                &[rel("V1")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");
        assert_eq!(result.view_definitions[&v1].definition, "SELECT 'compiled'");
        assert_eq!(mock.count_for(&v1), 1, "must not refetch after insert");
    }

    #[dbt_runtime::test]
    async fn insert_view_definition_supplies_upstreams_to_downstream_traverse() {
        let v = rel("V").semantic_fqn();
        let t = rel("T").semantic_fqn();
        let downstream = rel("D").semantic_fqn();

        let mut graph = HashMap::new();
        graph.insert(downstream.clone(), Some(format!("SELECT * FROM {}", v)));
        graph.insert(t.clone(), None);

        let mock = Arc::new(MockAdapter::new(graph));
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let traverser = ViewDefinitionTraverser::new(adapter, Arc::new(DefaultSourcesExtractor));

        traverser.insert_view_definition(ViewDefinition {
            fqn: v.clone(),
            definition: format!("SELECT * FROM {}", t),
            dialect: AdapterType::Snowflake,
            default_catalog: "DB".to_string(),
            default_schema: "S".to_string(),
        });

        let result = traverser
            .traverse(
                &[rel("D")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");

        assert_eq!(result.view_definitions.len(), 2);
        assert!(result.view_definitions.contains_key(&downstream));
        assert!(result.view_definitions.contains_key(&v));
        assert!(result.seen_tables.contains(&t));
        assert_eq!(mock.count_for(&v), 0, "V must not be fetched");
        assert_eq!(mock.count_for(&t), 1, "T fetched once as leaf");
    }

    #[dbt_runtime::test]
    async fn terminal_view_is_a_leaf_and_not_fetched() {
        let v = rel("V").semantic_fqn();
        let t = rel("T").semantic_fqn();

        let mut graph = HashMap::new();
        graph.insert(v.clone(), Some("SELECT * FROM T".to_string()));
        graph.insert(t.clone(), None);

        let mock = Arc::new(MockAdapter::new(graph));
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let traverser = ViewDefinitionTraverser::new(adapter, Arc::new(DefaultSourcesExtractor));

        let result = traverser
            .traverse(
                &[rel("V")],
                &BTreeSet::from([v.clone()]),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");

        assert!(result.view_definitions.is_empty());
        assert_eq!(result.seen_tables, BTreeSet::from([v.clone()]));
        assert!(result.leaf_relations.contains_key(&v));
        assert_eq!(mock.count_for(&v), 0, "terminal V must not be fetched");
        assert_eq!(
            mock.count_for(&t),
            0,
            "T behind terminal V must not be visited"
        );
    }

    #[dbt_runtime::test]
    async fn nested_terminal_view_is_a_leaf_and_not_expanded() {
        let v1 = rel("V1").semantic_fqn();
        let v2 = rel("V2").semantic_fqn();
        let t1 = rel("T1").semantic_fqn();
        let t2 = rel("T2").semantic_fqn();

        let mut graph = HashMap::new();
        graph.insert(
            v1.clone(),
            Some("SELECT * FROM V2 JOIN T1 ON TRUE".to_string()),
        );
        graph.insert(v2.clone(), Some("SELECT * FROM T2".to_string()));
        graph.insert(t1.clone(), None);
        graph.insert(t2.clone(), None);

        let mock = Arc::new(MockAdapter::new(graph));
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let traverser = ViewDefinitionTraverser::new(adapter, Arc::new(DefaultSourcesExtractor));

        let result = traverser
            .traverse(
                &[rel("V1")],
                &BTreeSet::from([v2.clone()]),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");

        assert_eq!(
            result
                .view_definitions
                .keys()
                .cloned()
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([v1.clone()])
        );
        assert_eq!(result.seen_tables, BTreeSet::from([v2.clone(), t1.clone()]));
        assert_eq!(mock.count_for(&v2), 0, "terminal V2 must not be fetched");
        assert_eq!(
            mock.count_for(&t2),
            0,
            "T2 behind terminal V2 must not be visited"
        );
    }

    #[dbt_runtime::test]
    async fn terminal_status_is_not_cached_across_calls() {
        let v = rel("V").semantic_fqn();
        let t = rel("T").semantic_fqn();

        let mut graph = HashMap::new();
        graph.insert(v.clone(), Some("SELECT * FROM T".to_string()));
        graph.insert(t.clone(), None);

        let mock = Arc::new(MockAdapter::new(graph));
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let traverser = ViewDefinitionTraverser::new(adapter, Arc::new(DefaultSourcesExtractor));

        traverser
            .traverse(
                &[rel("V")],
                &BTreeSet::from([v.clone()]),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");
        let result = traverser
            .traverse(
                &[rel("V")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");

        // Without the terminal set, V is expanded as usual.
        assert!(result.view_definitions.contains_key(&v));
        assert_eq!(result.seen_tables, BTreeSet::from([t.clone()]));
    }

    #[dbt_runtime::test]
    async fn cached_view_is_still_terminal() {
        let v = rel("V").semantic_fqn();
        let t = rel("T").semantic_fqn();

        let mut graph = HashMap::new();
        graph.insert(v.clone(), Some("SELECT * FROM T".to_string()));
        graph.insert(t.clone(), None);

        let mock = Arc::new(MockAdapter::new(graph));
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let traverser = ViewDefinitionTraverser::new(adapter, Arc::new(DefaultSourcesExtractor));

        // A traversal without terminals caches V's definition.
        traverser
            .traverse(
                &[rel("V")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");
        let result = traverser
            .traverse(
                &[rel("V")],
                &BTreeSet::from([v.clone()]),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");

        assert!(result.view_definitions.is_empty());
        assert_eq!(result.seen_tables, BTreeSet::from([v.clone()]));
    }

    #[dbt_runtime::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_returns_promptly() {
        let v1 = rel("V1").semantic_fqn();
        let mut graph = HashMap::new();
        graph.insert(v1.clone(), Some("SELECT 1".to_string()));

        // Big latency so we have time to cancel.
        let mock = Arc::new(MockAdapter::new(graph).with_latency(2000));
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let traverser = ViewDefinitionTraverser::new(adapter, Arc::new(DefaultSourcesExtractor));

        // CancellationTokenSource lets us actually cancel.
        let source = dbt_common::cancellation::CancellationTokenSource::new();
        let token = source.token();
        let handle = tokio::spawn(async move {
            traverser
                .traverse(&[rel("V1")], &BTreeSet::new(), token)
                .await
        });

        // Give the task a moment to spawn the fetch, then cancel.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        source.cancel();

        let start = std::time::Instant::now();
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), handle)
            .await
            .expect("did not return after cancellation");
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "elapsed: {elapsed:?}"
        );
        let _ = result; // either Err(cancelled) or Ok depending on timing — both acceptable
    }

    /// Returns a stage only as a table named by its location, without stage
    /// details, like an extractor that doesn't report stages.
    struct StageExtractor;

    impl SourcesExtractor for StageExtractor {
        fn extract_upstreams(
            &self,
            _adapter_type: AdapterType,
            _sql: &str,
            _default_catalog: &str,
            _default_schema: &str,
            _quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            Ok(vec![NamedReference::new(
                FullyQualifiedName::new("DB", "S", "@S.STG"),
                false,
            )]
            .into())
        }

        fn extract_standalone_expression_upstreams(
            &self,
            adapter_type: AdapterType,
            sql: &str,
            default_catalog: &str,
            default_schema: &str,
            quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            self.extract_upstreams(
                adapter_type,
                sql,
                default_catalog,
                default_schema,
                quoted_name_ignore_case,
            )
        }
    }

    #[test]
    fn is_snowflake_stage_reference_detects_leading_at_on_snowflake_only() {
        let stage = FullyQualifiedName::new("DB", "S", "@S.STG");
        assert!(is_snowflake_stage_reference(AdapterType::Snowflake, &stage));
        assert!(!is_snowflake_stage_reference(
            AdapterType::Snowflake,
            &FullyQualifiedName::new("DB", "S", "STG")
        ));
        assert!(!is_snowflake_stage_reference(
            AdapterType::Databricks,
            &stage
        ));
    }

    fn stage_graph() -> (String, Arc<MockAdapter>) {
        let v1 = rel("V1").semantic_fqn();
        let mut graph = HashMap::new();
        graph.insert(v1.clone(), Some("SELECT $1 FROM @s.stg".to_string()));
        (v1, Arc::new(MockAdapter::new(graph)))
    }

    #[dbt_runtime::test]
    async fn view_over_stage_reports_unsupported_reference() {
        let (_, mock) = stage_graph();
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let traverser = ViewDefinitionTraverser::new(adapter, Arc::new(StageExtractor));

        let result = traverser
            .traverse(
                &[rel("V1")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");

        assert_eq!(
            result.unsupported_references,
            BTreeSet::from(["@S.STG".to_string()])
        );
        assert!(result.seen_tables.is_empty());
        assert!(result.unresolvable_tables.is_empty());
        assert!(
            mock.call_counts.lock().keys().all(|k| !k.contains('@')),
            "stage reference was fetched"
        );
    }

    #[dbt_runtime::test]
    async fn stage_in_cached_view_is_reported_again() {
        let (v1, mock) = stage_graph();
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let traverser = ViewDefinitionTraverser::new(adapter, Arc::new(StageExtractor));

        for _ in 0..2 {
            let result = traverser
                .traverse(
                    &[rel("V1")],
                    &BTreeSet::new(),
                    CancellationToken::never_cancels(),
                )
                .await
                .expect("ok");
            assert_eq!(
                result.unsupported_references,
                BTreeSet::from(["@S.STG".to_string()])
            );
        }
        assert_eq!(mock.count_for(&v1), 1, "V1 fetched more than once");
    }

    /// Returns the given stages, each also as a table named by its location,
    /// like the SQL frontend does.
    struct StageDetailsExtractor(Vec<StageReference>);

    impl SourcesExtractor for StageDetailsExtractor {
        fn extract_upstreams(
            &self,
            _adapter_type: AdapterType,
            _sql: &str,
            default_catalog: &str,
            default_schema: &str,
            _quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            Ok(ExtractedUpstreams {
                tables: self
                    .0
                    .iter()
                    .map(|stage| {
                        NamedReference::new(
                            FullyQualifiedName::new(
                                default_catalog,
                                default_schema,
                                &stage.location,
                            ),
                            false,
                        )
                    })
                    .collect(),
                stages: self.0.iter().cloned().collect(),
                ..Default::default()
            })
        }

        fn extract_standalone_expression_upstreams(
            &self,
            adapter_type: AdapterType,
            sql: &str,
            default_catalog: &str,
            default_schema: &str,
            quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            self.extract_upstreams(
                adapter_type,
                sql,
                default_catalog,
                default_schema,
                quoted_name_ignore_case,
            )
        }
    }

    #[dbt_runtime::test]
    async fn view_over_named_stage_reports_stage_dependency() {
        let (v1, mock) = stage_graph();
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let traverser = ViewDefinitionTraverser::new(
            adapter,
            Arc::new(StageDetailsExtractor(vec![StageReference {
                location: "@stg/2024/".to_string(),
                pattern: Some(".*csv".to_string()),
            }])),
        );

        for _ in 0..2 {
            let result = traverser
                .traverse(
                    &[rel("V1")],
                    &BTreeSet::new(),
                    CancellationToken::never_cancels(),
                )
                .await
                .expect("ok");

            // An unqualified stage in a view is qualified with the view's defaults
            let stage = r#"@"DB"."S"."STG"/2024/ (PATTERN => '.*csv')"#;
            assert_eq!(result.stages.keys().collect::<Vec<_>>(), [stage]);
            assert_eq!(
                result.stages[stage].list_sql,
                r#"LIST @"DB"."S"."STG"/2024/ PATTERN = '.*csv'"#
            );
            assert!(result.unsupported_references.is_empty());
            assert!(result.seen_tables.is_empty());
        }
        assert_eq!(mock.count_for(&v1), 1, "V1 fetched more than once");
        assert!(
            mock.call_counts.lock().keys().all(|k| !k.contains('@')),
            "stage reference was fetched"
        );
    }

    #[dbt_runtime::test]
    async fn view_over_user_stage_reports_unsupported_reference() {
        let (_, mock) = stage_graph();
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let traverser = ViewDefinitionTraverser::new(
            adapter,
            Arc::new(StageDetailsExtractor(vec![StageReference {
                location: "@~/f.csv".to_string(),
                pattern: None,
            }])),
        );

        let result = traverser
            .traverse(
                &[rel("V1")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");

        assert!(result.stages.is_empty());
        assert_eq!(
            result.unsupported_references,
            BTreeSet::from(["@~/f.csv".to_string()])
        );
    }

    /// Returns one table-valued function and no tables.
    struct TableFunctionExtractor(TableFunctionReference);

    impl SourcesExtractor for TableFunctionExtractor {
        fn extract_upstreams(
            &self,
            _adapter_type: AdapterType,
            _sql: &str,
            _default_catalog: &str,
            _default_schema: &str,
            _quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            Ok(ExtractedUpstreams {
                table_functions: BTreeSet::from([self.0.clone()]),
                ..Default::default()
            })
        }

        fn extract_standalone_expression_upstreams(
            &self,
            adapter_type: AdapterType,
            sql: &str,
            default_catalog: &str,
            default_schema: &str,
            quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            self.extract_upstreams(
                adapter_type,
                sql,
                default_catalog,
                default_schema,
                quoted_name_ignore_case,
            )
        }
    }

    #[dbt_runtime::test]
    async fn view_over_table_function_reports_its_call() {
        let (_, mock) = stage_graph();
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let reference = TableFunctionReference {
            name: "table_changes".to_string(),
            sql: Some("table_changes('t', 1)".to_string()),
        };
        let traverser = ViewDefinitionTraverser::new(
            adapter,
            Arc::new(TableFunctionExtractor(reference.clone())),
        );

        let result = traverser
            .traverse(
                &[rel("V1")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");

        assert!(result.unsupported_references.is_empty());
        assert_eq!(result.table_functions, BTreeSet::from([reference]));
    }

    #[dbt_runtime::test]
    async fn view_over_pure_generator_has_no_unsupported_reference() {
        let v1 = rel("V1").semantic_fqn();
        let mut graph = HashMap::new();
        graph.insert(
            v1,
            Some("SELECT * FROM TABLE(GENERATOR(ROWCOUNT => 10))".to_string()),
        );
        let adapter: Arc<dyn MetadataAdapter> = Arc::new(MockAdapter::new(graph));
        let traverser = ViewDefinitionTraverser::new(adapter, Arc::new(DefaultSourcesExtractor));

        let result = traverser
            .traverse(
                &[rel("V1")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("ok");

        assert!(result.unsupported_references.is_empty());
    }

    /// Counts parses, and the most parses running at once.
    #[derive(Default)]
    struct CountingExtractor {
        calls: AtomicUsize,
        running: AtomicUsize,
        max_running: AtomicUsize,
    }

    impl SourcesExtractor for CountingExtractor {
        fn extract_upstreams(
            &self,
            adapter_type: AdapterType,
            sql: &str,
            default_catalog: &str,
            default_schema: &str,
            quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let running = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_running.fetch_max(running, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(20));
            self.running.fetch_sub(1, Ordering::SeqCst);
            DefaultSourcesExtractor.extract_upstreams(
                adapter_type,
                sql,
                default_catalog,
                default_schema,
                quoted_name_ignore_case,
            )
        }

        fn extract_standalone_expression_upstreams(
            &self,
            adapter_type: AdapterType,
            sql: &str,
            default_catalog: &str,
            default_schema: &str,
            quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            self.extract_upstreams(
                adapter_type,
                sql,
                default_catalog,
                default_schema,
                quoted_name_ignore_case,
            )
        }
    }

    /// V1 -> V2 -> T1, as a graph and the fqns of V1, V2 and T1.
    fn chain_graph() -> (HashMap<String, Option<String>>, [String; 3]) {
        let v1 = rel("V1").semantic_fqn();
        let v2 = rel("V2").semantic_fqn();
        let t1 = rel("T1").semantic_fqn();
        let mut graph = HashMap::new();
        graph.insert(v1.clone(), Some("SELECT * FROM V2".to_string()));
        graph.insert(v2.clone(), Some("SELECT * FROM T1".to_string()));
        graph.insert(t1.clone(), None);
        (graph, [v1, v2, t1])
    }

    #[dbt_runtime::test(flavor = "multi_thread", worker_threads = 4)]
    async fn each_view_is_parsed_once_across_concurrent_and_later_calls() {
        let (graph, fqns) = chain_graph();
        // The barrier holds every fetch of V1 until all 8 calls fetch it, so
        // the calls fetch V1 concurrently; they must still share one parse.
        let mock = Arc::new(MockAdapter::new(graph).with_barrier(fqns[0].clone(), 8));
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let extractor = Arc::new(CountingExtractor::default());
        let traverser = Arc::new(ViewDefinitionTraverser::new(adapter, extractor.clone()));

        let calls = (0..8).map(|_| {
            let traverser = Arc::clone(&traverser);
            tokio::spawn(async move {
                traverser
                    .traverse(
                        &[rel("V1")],
                        &BTreeSet::new(),
                        CancellationToken::never_cancels(),
                    )
                    .await
            })
        });
        for result in futures::future::join_all(calls).await {
            assert_eq!(
                result
                    .expect("join")
                    .expect("traverse")
                    .view_definitions
                    .len(),
                2
            );
        }
        traverser
            .traverse(
                &[rel("V1")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("traverse");
        assert_eq!(mock.count_for(&fqns[0]), 8, "V1 fetched by every call");
        assert_eq!(
            extractor.calls.load(Ordering::SeqCst),
            2,
            "V1 and V2 once each"
        );
    }

    #[dbt_runtime::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parses_are_bounded() {
        let mut graph = HashMap::new();
        let roots: Vec<_> = (0..12).map(|i| rel(&format!("V{i}"))).collect();
        for root in &roots {
            graph.insert(root.semantic_fqn(), Some("SELECT 1".to_string()));
        }
        let adapter: Arc<dyn MetadataAdapter> = Arc::new(MockAdapter::new(graph));
        let extractor = Arc::new(CountingExtractor::default());
        let traverser = Arc::new(ViewDefinitionTraverser::new(adapter, extractor.clone()));

        // The bound is per traverser, across concurrent calls: split the
        // views over 4 calls.
        let calls = roots.chunks(3).map(|chunk| {
            spawn_traverse(
                &traverser,
                chunk.to_vec(),
                CancellationToken::never_cancels(),
            )
        });
        for result in futures::future::join_all(calls).await {
            assert_eq!(
                result
                    .expect("join")
                    .expect("traverse")
                    .view_definitions
                    .len(),
                3
            );
        }

        assert_eq!(extractor.calls.load(Ordering::SeqCst), roots.len());
        let max_running = extractor.max_running.load(Ordering::SeqCst);
        assert!(
            max_running <= MAX_CONCURRENT_VIEW_PARSES,
            "{max_running} parses ran at once"
        );
    }

    #[dbt_runtime::test(flavor = "multi_thread", worker_threads = 2)]
    async fn insert_during_fetch_is_kept() {
        let v1 = rel("V1").semantic_fqn();
        let mut graph = HashMap::new();
        graph.insert(v1.clone(), Some("SELECT 'remote'".to_string()));
        let mock = Arc::new(MockAdapter::new(graph).with_latency(1000));
        let adapter: Arc<dyn MetadataAdapter> = mock.clone();
        let traverser = Arc::new(ViewDefinitionTraverser::new(
            adapter,
            Arc::new(DefaultSourcesExtractor),
        ));

        let fetching = {
            let traverser = Arc::clone(&traverser);
            tokio::spawn(async move {
                traverser
                    .traverse(
                        &[rel("V1")],
                        &BTreeSet::new(),
                        CancellationToken::never_cancels(),
                    )
                    .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        traverser.insert_view_definition(ViewDefinition {
            fqn: v1.clone(),
            definition: "SELECT 'compiled'".to_string(),
            dialect: AdapterType::Snowflake,
            default_catalog: "DB".to_string(),
            default_schema: "S".to_string(),
        });
        let fetched = fetching.await.expect("join").expect("traverse");
        assert_eq!(
            fetched.view_definitions[&v1].definition,
            "SELECT 'compiled'"
        );

        let result = traverser
            .traverse(
                &[rel("V1")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("traverse");
        assert_eq!(result.view_definitions[&v1].definition, "SELECT 'compiled'");
        assert_eq!(mock.count_for(&v1), 1);
    }

    /// Spawn a `traverse()` of `roots` on its own task.
    fn spawn_traverse(
        traverser: &Arc<ViewDefinitionTraverser>,
        roots: Vec<Arc<dyn BaseRelation>>,
        token: CancellationToken,
    ) -> tokio::task::JoinHandle<AdapterResult<ViewTraversalResult>> {
        let traverser = Arc::clone(traverser);
        tokio::spawn(async move { traverser.traverse(&roots, &BTreeSet::new(), token).await })
    }

    #[dbt_runtime::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parse_survives_an_aborted_call() {
        let v1 = rel("V1").semantic_fqn();
        let mut graph = HashMap::new();
        graph.insert(v1.clone(), Some("SELECT 1".to_string()));
        let adapter: Arc<dyn MetadataAdapter> = Arc::new(MockAdapter::new(graph));
        let extractor = Arc::new(CountingExtractor::default());
        let traverser = Arc::new(ViewDefinitionTraverser::new(adapter, extractor.clone()));

        // `CountingExtractor` sleeps 20 ms per parse: abort during it.
        let first = spawn_traverse(
            &traverser,
            vec![rel("V1")],
            CancellationToken::never_cancels(),
        );
        while extractor.calls.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        first.abort();

        let result = traverser
            .traverse(
                &[rel("V1")],
                &BTreeSet::new(),
                CancellationToken::never_cancels(),
            )
            .await
            .expect("traverse");
        assert!(result.view_definitions.contains_key(&v1));
        assert_eq!(extractor.calls.load(Ordering::SeqCst), 1, "V1 parsed again");
    }

    /// Fails every parse, and counts them.
    #[derive(Default)]
    struct FailingExtractor {
        calls: AtomicUsize,
    }

    impl SourcesExtractor for FailingExtractor {
        fn extract_upstreams(
            &self,
            _adapter_type: AdapterType,
            _sql: &str,
            _default_catalog: &str,
            _default_schema: &str,
            _quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(Box::new(
                dbt_frontend_common::error::FrontendError::new_unexpected("bad ddl".to_string()),
            ))
        }

        fn extract_standalone_expression_upstreams(
            &self,
            adapter_type: AdapterType,
            sql: &str,
            default_catalog: &str,
            default_schema: &str,
            quoted_name_ignore_case: bool,
        ) -> FrontendResult<ExtractedUpstreams> {
            self.extract_upstreams(
                adapter_type,
                sql,
                default_catalog,
                default_schema,
                quoted_name_ignore_case,
            )
        }
    }

    #[dbt_runtime::test]
    async fn parse_error_is_returned_to_later_calls() {
        let v1 = rel("V1").semantic_fqn();
        let mut graph = HashMap::new();
        graph.insert(v1.clone(), Some("SELECT 1".to_string()));
        let adapter: Arc<dyn MetadataAdapter> = Arc::new(MockAdapter::new(graph));
        let extractor = Arc::new(FailingExtractor::default());
        let traverser = ViewDefinitionTraverser::new(adapter, extractor.clone());

        for _ in 0..2 {
            let err = traverser
                .traverse(
                    &[rel("V1")],
                    &BTreeSet::new(),
                    CancellationToken::never_cancels(),
                )
                .await
                .expect_err("expected parse error");
            assert!(
                err.to_string()
                    .contains("failed to extract source tables from view DDL"),
                "got: {err}"
            );
        }
        assert_eq!(extractor.calls.load(Ordering::SeqCst), 1);
    }
}
