//! The parse metadata on disk: parquet files that the index, the information schema and the
//! parse-time checks read. This module writes them. Nothing reads them back to skip a parse.
//!
//! # Layout
//!
//! ```text
//! target/private/metadata/parse/
//!   generation.parquet           — one row, written when every node is saved
//!   resolver_state.parquet       — one row: vars, env vars, git state, packages, quoting
//!   alive.parquet                — snapshot of all currently-alive unique_ids
//!   nodes/v1_0.parquet           — base epoch (or compacted)
//!   nodes/v1_1.parquet           — delta epoch
//!   nodes/v1_2.parquet           …
//!   columns/, test_metadata/     — epochs of the columns and the test metadata
//! ```
//!
//! # Epoch append strategy for nodes
//!
//! - Cold start (`changed_nodes = None`) or full-rewrite: write `nodes/0.parquet`,
//!   delete all other epoch files. The CLI always saves this way.
//! - Incremental (`changed_nodes = Some(set)`): write a new `nodes/N.parquet`
//!   with only the changed rows. Only the LSP saves this way.
//! - Read: collect all epoch files in order, latest epoch wins by `unique_id`.
//! - Compact: when delta row count > 10% of alive nodes OR file count > 8,
//!   merge all into `nodes/0.parquet` and delete the rest.
//!
//! # Liveness
//!
//! `alive.parquet` lists the nodes that exist. A node that is in an epoch file and not in
//! `alive.parquet` was deleted.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

// ── timing helper (enabled via DBT_PP_TIMING=1) ───────────────────────────────
fn t(label: &str, start: Instant) {
    if std::env::var_os("DBT_PP_TIMING").is_some() {
        eprintln!(
            "[pp] {:>7.2}ms  {label}",
            start.elapsed().as_secs_f64() * 1000.0
        );
    }
}

use arrow::datatypes::{DataType, Field, FieldRef, TimeUnit};
use parquet::arrow::{ProjectionMask, arrow_reader::ParquetRecordBatchReaderBuilder};
use serde::{Deserialize, Serialize};

use dbt_schemas::{
    schemas::{
        DbtSource, DbtTest, Nodes,
        common::ConstraintType,
        macros::{DbtDocsMacro, DbtMacro},
        manifest::DbtOperation,
        nodes::{DbtGroup, InternalDbtNodeAttributes},
    },
    state::{DbtPackage, Macros, Operations},
};
use dbt_schemas_core::packages::{DbtPackageLock, DbtPackagesLock};

// ── constants ─────────────────────────────────────────────────────────────────

pub const CACHE_DIR_NAME: &str = "private/metadata/parse";

const SCHEMA_VERSION: u32 = 1;

// ── path helpers ──────────────────────────────────────────────────────────────

pub fn cache_dir(out_dir: &Path) -> PathBuf {
    out_dir.join(CACHE_DIR_NAME)
}

/// Path to the generation token: written only on cold start (changed_nodes == None).
/// Its `ingested_at` is the timestamp of the last cold start; compile rows are stale
/// when their `ingested_at` is older than this value.
pub fn generation_path(dir: &Path) -> PathBuf {
    dir.join("generation.parquet")
}

pub(crate) fn resolver_state_path(dir: &Path) -> PathBuf {
    dir.join("resolver_state.parquet")
}

pub(crate) fn nodes_dir(dir: &Path) -> PathBuf {
    dir.join("nodes")
}

fn version_prefix() -> String {
    format!("v{}_", SCHEMA_VERSION)
}

fn node_epoch_path(dir: &Path, epoch: u32) -> PathBuf {
    nodes_dir(dir).join(format!("{}{epoch}.parquet", version_prefix()))
}

/// Return sorted list of existing epoch numbers from the nodes/ subdirectory.
fn existing_epochs(dir: &Path) -> Vec<u32> {
    let prefix = version_prefix();
    dbt_metadata_parquet::epoch_io::existing_epochs(&nodes_dir(dir), &prefix)
        .into_iter()
        .map(|(n, _)| n)
        .collect()
}

fn next_epoch(dir: &Path) -> u32 {
    let prefix = version_prefix();
    dbt_metadata_parquet::epoch_io::next_epoch(&nodes_dir(dir), &prefix)
}

// ── row types (Serialize + Deserialize → serde_arrow) ────────────────────────

/// Single-row record written only on cold start. Its `ingested_at` is the timestamp
/// of the last cold start; compile rows with an older `ingested_at` are stale.
/// The other fields record what triggered the cold start — they don't change between
/// cold starts, so dbt-index ignores them and reads only `ingested_at`.
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct GenerationRow {
    pub ingested_at: i64,
    pub dbt_version: String,
    pub project_name: String,
    pub adapter_type: String,
    pub vars_json: String,
    pub env_vars_json: String,
}

/// Single-row record written every parse (cold and incremental). Contains resolver
/// output — data that may change on any parse, not just cold starts.
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct ResolverStateRow {
    pub ingested_at: i64,
    pub vars_json: String,
    pub env_vars_json: String,
    pub git_sha: String,
    pub git_branch: String,
    pub git_is_dirty: i32,
    pub pkg_kinds_json: String,
    #[serde(default)]
    pub pkg_lock_json: String,
    /// The root project's resolved `quoting`, as JSON. Empty for state written before it was recorded.
    #[serde(default)]
    pub quoting_json: String,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub(crate) struct NodeRow {
    pub unique_id: String,
    pub is_disabled: i32,
    pub resource_type: String,
    pub name: String,
    pub package_name: String,
    pub original_path: String,
    pub fqn: Vec<String>,
    pub tags: Vec<String>,
    pub depends_on: Vec<String>,
    pub materialization: String,
    pub payload: String,
    pub ingested_at: i64,
    // Promoted fields: redundant indexes into payload for DuckDB filter pushdown.
    // Nullable (Option) — backward-compatible with old epoch files (serde_arrow reads NULL).
    pub description: Option<String>,
    pub database: Option<String>,
    pub schema: Option<String>,
    pub alias: Option<String>,
    pub relation_name: Option<String>,
    pub access: Option<String>,
    pub group_name: Option<String>,
    pub source_name: Option<String>,
    pub identifier: Option<String>,
}

// ── parquet read/write helpers ─────────────────────────────────────────────────

fn str_field(name: &str) -> FieldRef {
    Arc::new(Field::new(name, DataType::Utf8, false))
}

fn i32_field(name: &str) -> FieldRef {
    Arc::new(Field::new(name, DataType::Int32, false))
}

fn timestamp_micros_field(name: &str) -> FieldRef {
    Arc::new(Field::new(
        name,
        DataType::Timestamp(TimeUnit::Microsecond, Some(Arc::from("UTC"))),
        false,
    ))
}

fn write_rows_with_fields<T: Serialize>(path: &Path, fields: &[FieldRef], rows: &[T]) -> bool {
    let plain_fields: Vec<Field> = fields.iter().map(|f| f.as_ref().clone()).collect();
    dbt_metadata_parquet::epoch_io::write_rows(path, &plain_fields, rows).is_ok()
}

fn read_rows<T: serde::de::DeserializeOwned>(path: &Path) -> Vec<T> {
    dbt_metadata_parquet::epoch_io::read_rows(path)
}

fn generation_fields() -> Vec<FieldRef> {
    vec![
        timestamp_micros_field("ingested_at"),
        str_field("dbt_version"),
        str_field("project_name"),
        str_field("adapter_type"),
        str_field("vars_json"),
        str_field("env_vars_json"),
    ]
}

fn resolver_state_fields() -> Vec<FieldRef> {
    vec![
        timestamp_micros_field("ingested_at"),
        str_field("vars_json"),
        str_field("env_vars_json"),
        str_field("git_sha"),
        str_field("git_branch"),
        i32_field("git_is_dirty"),
        str_field("pkg_kinds_json"),
        str_field("pkg_lock_json"),
        str_field("quoting_json"),
    ]
}

fn nullable_str_field(name: &str) -> FieldRef {
    Arc::new(Field::new(name, DataType::Utf8, true))
}

fn list_str_field(name: &str) -> FieldRef {
    Arc::new(Field::new(
        name,
        DataType::List(Arc::new(Field::new("item", DataType::Utf8, false))),
        false,
    ))
}

fn node_fields() -> Vec<FieldRef> {
    vec![
        str_field("unique_id"),
        i32_field("is_disabled"),
        str_field("resource_type"),
        str_field("name"),
        str_field("package_name"),
        str_field("original_path"),
        list_str_field("fqn"),
        list_str_field("tags"),
        list_str_field("depends_on"),
        str_field("materialization"),
        str_field("payload"),
        timestamp_micros_field("ingested_at"),
        nullable_str_field("description"),
        nullable_str_field("database"),
        nullable_str_field("schema"),
        nullable_str_field("alias"),
        nullable_str_field("relation_name"),
        nullable_str_field("access"),
        nullable_str_field("group_name"),
        nullable_str_field("source_name"),
        nullable_str_field("identifier"),
    ]
}

// ── node row builders ─────────────────────────────────────────────────────────

fn node_row_from_trait<N>(uid: &str, node: &N, kind: &str, is_disabled: i32) -> NodeRow
where
    N: dbt_schemas::schemas::nodes::InternalDbtNode + InternalDbtNodeAttributes + Serialize,
{
    let c = node.common();
    let b = node.base();
    let fqn = c.fqn.clone();
    let tags = c.tags.clone();
    let depends_on = b.depends_on.nodes.clone();
    let materialization = b.materialized.to_string();
    let mut payload = serde_json::to_value(node).unwrap_or_default();
    if let Some(subject) = node
        .as_any()
        .downcast_ref::<DbtTest>()
        .and_then(|test| test.__test_attr__.test_subject_unique_id.as_ref())
        && let Some(test_attr) = payload
            .get_mut("__test_attr__")
            .and_then(serde_json::Value::as_object_mut)
    {
        test_attr.insert(
            "test_subject_unique_id".to_string(),
            serde_json::Value::String(subject.clone()),
        );
    }
    let payload = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into());
    let description = c.description.clone();
    let database = if b.database.is_empty() {
        None
    } else {
        Some(b.database.clone())
    };
    let schema = if b.schema.is_empty() {
        None
    } else {
        Some(b.schema.clone())
    };
    let alias = if b.alias.is_empty() {
        None
    } else {
        Some(b.alias.clone())
    };
    let group_name = node.get_group();
    let access = node.get_access().map(|a| a.to_string());
    let source = node.as_any().downcast_ref::<DbtSource>();
    let identifier = source
        .map(|s| s.__source_attr__.identifier.clone())
        .or_else(|| alias.clone());
    let source_name = source.map(|s| s.__source_attr__.source_name.clone());
    NodeRow {
        unique_id: uid.to_string(),
        is_disabled,
        resource_type: kind.to_string(),
        name: c.name.clone(),
        package_name: c.package_name.clone(),
        original_path: c.original_file_path.display().to_string(),
        fqn,
        tags,
        depends_on,
        materialization,
        payload,
        description,
        database,
        schema,
        alias,
        relation_name: b.relation_name.clone(),
        access,
        group_name,
        source_name,
        identifier,
        ..Default::default()
    }
}

fn append_operation_rows(rows: &mut Vec<NodeRow>, operations_json: &str) {
    let Ok(ops) = serde_json::from_str::<Operations>(operations_json) else {
        return;
    };
    for op in ops.on_run_start.iter().chain(ops.on_run_end.iter()) {
        let node: &DbtOperation = op;
        rows.push(node_row_from_trait(
            &node.__common_attr__.unique_id,
            node,
            "operation",
            0,
        ));
    }
}

fn append_operation_alive(
    rows: &mut Vec<dbt_metadata_parquet::parse_alive::AliveRow>,
    operations_json: &str,
    ingested_at: i64,
) {
    let Ok(ops) = serde_json::from_str::<Operations>(operations_json) else {
        return;
    };
    for op in ops.on_run_start.iter().chain(ops.on_run_end.iter()) {
        let node: &DbtOperation = op;
        rows.push(dbt_metadata_parquet::parse_alive::AliveRow {
            unique_id: node.__common_attr__.unique_id.clone(),
            resource_type: "operation".to_string(),
            ingested_at,
        });
    }
}

fn node_row_from_group(uid: &str, node: &DbtGroup, is_disabled: i32) -> NodeRow {
    let c = &node.__common_attr__;
    let fqn = c.fqn.clone();
    let tags = c.tags.clone();
    let depends_on = node.__base_attr__.depends_on.nodes.clone();
    let payload = serde_json::to_string(node).unwrap_or_else(|_| "{}".into());
    NodeRow {
        unique_id: uid.to_string(),
        is_disabled,
        resource_type: "group".into(),
        name: c.name.clone(),
        package_name: c.package_name.clone(),
        original_path: c.original_file_path.display().to_string(),
        fqn,
        tags,
        depends_on,
        payload,
        ..Default::default()
    }
}

fn node_row_from_macro(uid: &str, node: &DbtMacro, is_disabled: i32) -> NodeRow {
    let depends_on = node.depends_on.macros.clone();
    let payload = serde_json::to_string(node).unwrap_or_else(|_| "{}".into());
    NodeRow {
        unique_id: uid.to_string(),
        is_disabled,
        resource_type: "macro".into(),
        name: node.name.clone(),
        package_name: node.package_name.clone(),
        original_path: node.original_file_path.display().to_string(),
        fqn: vec![],
        tags: vec![],
        depends_on,
        payload,
        ..Default::default()
    }
}

fn node_row_from_docs_macro(uid: &str, node: &DbtDocsMacro, is_disabled: i32) -> NodeRow {
    let payload = serde_json::to_string(node).unwrap_or_else(|_| "{}".into());
    NodeRow {
        unique_id: uid.to_string(),
        is_disabled,
        resource_type: "docs_macro".into(),
        name: node.name.clone(),
        package_name: node.package_name.clone(),
        original_path: node.original_file_path.display().to_string(),
        fqn: vec![],
        tags: vec![],
        depends_on: vec![],
        payload,
        ..Default::default()
    }
}

#[allow(clippy::cognitive_complexity)]
fn collect_all_rows(
    nodes: &Nodes,
    disabled_nodes: &Nodes,
    macros: &Macros,
    operations_json: &str,
) -> Vec<NodeRow> {
    let mut rows = Vec::new();
    macro_rules! push_trait {
        ($map:expr, $kind:literal, $dis:expr) => {
            for (uid, node) in $map.iter() {
                rows.push(node_row_from_trait(uid, node.as_ref(), $kind, $dis));
            }
        };
    }
    push_trait!(&nodes.models, "model", 0);
    push_trait!(&nodes.seeds, "seed", 0);
    push_trait!(&nodes.tests, "test", 0);
    push_trait!(&nodes.unit_tests, "unit_test", 0);
    push_trait!(&nodes.sources, "source", 0);
    push_trait!(&nodes.snapshots, "snapshot", 0);
    push_trait!(&nodes.analyses, "analysis", 0);
    push_trait!(&nodes.checks, "check", 0);
    push_trait!(&nodes.exposures, "exposure", 0);
    push_trait!(&nodes.semantic_models, "semantic_model", 0);
    push_trait!(&nodes.metrics, "metric", 0);
    push_trait!(&nodes.saved_queries, "saved_query", 0);
    push_trait!(&nodes.functions, "function", 0);
    for (uid, node) in nodes.groups.iter() {
        rows.push(node_row_from_group(uid, node.as_ref(), 0));
    }
    for (uid, node) in nodes.macros.iter() {
        rows.push(node_row_from_macro(uid, node.as_ref(), 0));
    }
    push_trait!(&disabled_nodes.models, "model", 1);
    push_trait!(&disabled_nodes.seeds, "seed", 1);
    push_trait!(&disabled_nodes.tests, "test", 1);
    push_trait!(&disabled_nodes.unit_tests, "unit_test", 1);
    push_trait!(&disabled_nodes.sources, "source", 1);
    push_trait!(&disabled_nodes.snapshots, "snapshot", 1);
    push_trait!(&disabled_nodes.analyses, "analysis", 1);
    push_trait!(&disabled_nodes.checks, "check", 1);
    push_trait!(&disabled_nodes.exposures, "exposure", 1);
    push_trait!(&disabled_nodes.semantic_models, "semantic_model", 1);
    push_trait!(&disabled_nodes.metrics, "metric", 1);
    push_trait!(&disabled_nodes.saved_queries, "saved_query", 1);
    push_trait!(&disabled_nodes.functions, "function", 1);
    for (uid, node) in disabled_nodes.groups.iter() {
        rows.push(node_row_from_group(uid, node.as_ref(), 1));
    }
    for (uid, node) in disabled_nodes.macros.iter() {
        rows.push(node_row_from_macro(uid, node.as_ref(), 1));
    }
    for (uid, node) in macros.docs_macros.iter() {
        rows.push(node_row_from_docs_macro(uid, node, 0));
    }
    append_operation_rows(&mut rows, operations_json);
    rows
}

#[allow(clippy::cognitive_complexity)]
fn collect_delta_rows(
    nodes: &Nodes,
    disabled_nodes: &Nodes,
    macros: &Macros,
    changed: &HashSet<String>,
) -> Vec<NodeRow> {
    let mut rows = Vec::new();
    macro_rules! push_if_changed {
        ($map:expr, $kind:literal, $dis:expr) => {
            for (uid, node) in $map.iter() {
                if changed.contains(uid.as_str()) {
                    rows.push(node_row_from_trait(uid, node.as_ref(), $kind, $dis));
                }
            }
        };
    }
    push_if_changed!(&nodes.models, "model", 0);
    push_if_changed!(&nodes.seeds, "seed", 0);
    push_if_changed!(&nodes.tests, "test", 0);
    push_if_changed!(&nodes.unit_tests, "unit_test", 0);
    push_if_changed!(&nodes.sources, "source", 0);
    push_if_changed!(&nodes.snapshots, "snapshot", 0);
    push_if_changed!(&nodes.analyses, "analysis", 0);
    push_if_changed!(&nodes.checks, "check", 0);
    push_if_changed!(&nodes.exposures, "exposure", 0);
    push_if_changed!(&nodes.semantic_models, "semantic_model", 0);
    push_if_changed!(&nodes.metrics, "metric", 0);
    push_if_changed!(&nodes.saved_queries, "saved_query", 0);
    push_if_changed!(&nodes.functions, "function", 0);
    for (uid, node) in nodes.groups.iter() {
        if changed.contains(uid.as_str()) {
            rows.push(node_row_from_group(uid, node.as_ref(), 0));
        }
    }
    for (uid, node) in nodes.macros.iter() {
        if changed.contains(uid.as_str()) {
            rows.push(node_row_from_macro(uid, node.as_ref(), 0));
        }
    }
    push_if_changed!(&disabled_nodes.models, "model", 1);
    push_if_changed!(&disabled_nodes.seeds, "seed", 1);
    push_if_changed!(&disabled_nodes.tests, "test", 1);
    push_if_changed!(&disabled_nodes.unit_tests, "unit_test", 1);
    push_if_changed!(&disabled_nodes.sources, "source", 1);
    push_if_changed!(&disabled_nodes.snapshots, "snapshot", 1);
    push_if_changed!(&disabled_nodes.analyses, "analysis", 1);
    push_if_changed!(&disabled_nodes.checks, "check", 1);
    push_if_changed!(&disabled_nodes.exposures, "exposure", 1);
    push_if_changed!(&disabled_nodes.semantic_models, "semantic_model", 1);
    push_if_changed!(&disabled_nodes.metrics, "metric", 1);
    push_if_changed!(&disabled_nodes.saved_queries, "saved_query", 1);
    push_if_changed!(&disabled_nodes.functions, "function", 1);
    for (uid, node) in disabled_nodes.groups.iter() {
        if changed.contains(uid.as_str()) {
            rows.push(node_row_from_group(uid, node.as_ref(), 1));
        }
    }
    for (uid, node) in disabled_nodes.macros.iter() {
        if changed.contains(uid.as_str()) {
            rows.push(node_row_from_macro(uid, node.as_ref(), 1));
        }
    }
    for (uid, node) in macros.docs_macros.iter() {
        if changed.contains(uid.as_str()) {
            rows.push(node_row_from_docs_macro(uid, node, 0));
        }
    }
    rows
}

// ── alive collection ─────────────────────────────────────────────────────────

#[allow(clippy::cognitive_complexity)]
fn collect_alive_rows(
    nodes: &Nodes,
    disabled_nodes: &Nodes,
    macros: &Macros,
    operations_json: &str,
    ingested_at: i64,
) -> Vec<dbt_metadata_parquet::parse_alive::AliveRow> {
    use dbt_metadata_parquet::parse_alive::AliveRow;
    let mut rows = Vec::new();
    macro_rules! push_alive {
        ($map:expr, $kind:literal) => {
            for uid in $map.keys() {
                rows.push(AliveRow {
                    unique_id: uid.clone(),
                    resource_type: $kind.to_string(),
                    ingested_at,
                });
            }
        };
    }
    push_alive!(&nodes.models, "model");
    push_alive!(&nodes.seeds, "seed");
    push_alive!(&nodes.tests, "test");
    push_alive!(&nodes.unit_tests, "unit_test");
    push_alive!(&nodes.sources, "source");
    push_alive!(&nodes.snapshots, "snapshot");
    push_alive!(&nodes.analyses, "analysis");
    push_alive!(&nodes.checks, "check");
    push_alive!(&nodes.exposures, "exposure");
    push_alive!(&nodes.semantic_models, "semantic_model");
    push_alive!(&nodes.metrics, "metric");
    push_alive!(&nodes.saved_queries, "saved_query");
    push_alive!(&nodes.groups, "group");
    push_alive!(&nodes.functions, "function");
    push_alive!(&nodes.macros, "macro");
    push_alive!(&disabled_nodes.models, "model");
    push_alive!(&disabled_nodes.seeds, "seed");
    push_alive!(&disabled_nodes.tests, "test");
    push_alive!(&disabled_nodes.unit_tests, "unit_test");
    push_alive!(&disabled_nodes.sources, "source");
    push_alive!(&disabled_nodes.snapshots, "snapshot");
    push_alive!(&disabled_nodes.analyses, "analysis");
    push_alive!(&disabled_nodes.checks, "check");
    push_alive!(&disabled_nodes.exposures, "exposure");
    push_alive!(&disabled_nodes.semantic_models, "semantic_model");
    push_alive!(&disabled_nodes.metrics, "metric");
    push_alive!(&disabled_nodes.saved_queries, "saved_query");
    push_alive!(&disabled_nodes.functions, "function");
    push_alive!(&disabled_nodes.groups, "group");
    push_alive!(&disabled_nodes.macros, "macro");
    for uid in macros.docs_macros.keys() {
        rows.push(AliveRow {
            unique_id: uid.clone(),
            resource_type: "doc".to_string(),
            ingested_at,
        });
    }
    append_operation_alive(&mut rows, operations_json, ingested_at);
    rows
}

// ── epoch compaction ──────────────────────────────────────────────────────────

/// Merge all epoch files into `nodes/0.parquet`, delete the rest.
fn compact(dir: &Path) {
    let epochs = existing_epochs(dir);
    if epochs.len() <= 1 {
        return;
    }
    // Read all epochs in order; latest epoch wins by unique_id.
    // We build a HashMap keyed by unique_id; later epochs overwrite earlier ones.
    let mut by_id: HashMap<String, NodeRow> = HashMap::new();
    for epoch in &epochs {
        for row in read_rows::<NodeRow>(&node_epoch_path(dir, *epoch)) {
            by_id.insert(row.unique_id.clone(), row);
        }
    }
    let merged: Vec<NodeRow> = by_id.into_values().collect();
    // Write to epoch 0. ingested_at of each winning row is preserved naturally.
    if write_rows_with_fields(&node_epoch_path(dir, 0), &node_fields(), &merged) {
        // Delete all other epoch files.
        for epoch in epochs.iter().filter(|&&e| e != 0) {
            fs::remove_file(node_epoch_path(dir, *epoch)).ok();
        }
    }
}

// ── read all node rows (latest-epoch wins) ────────────────────────────────────

/// Minimal projected read: just unique_id + ingested_at, no payload.
fn read_ingested_at(dir: &Path) -> HashMap<String, i64> {
    #[derive(Deserialize)]
    struct Row {
        unique_id: String,
        ingested_at: i64,
    }
    let mut out: HashMap<String, i64> = HashMap::new();
    for epoch in existing_epochs(dir) {
        let path = node_epoch_path(dir, epoch);
        let Ok(file) = fs::File::open(&path) else {
            continue;
        };
        let Ok(builder) = ParquetRecordBatchReaderBuilder::try_new(file) else {
            continue;
        };
        let schema_desc = builder.parquet_schema();
        let col_indices: Vec<usize> = ["unique_id", "ingested_at"]
            .iter()
            .filter_map(|name| {
                (0..schema_desc.num_columns()).find(|&i| schema_desc.column(i).name() == *name)
            })
            .collect();
        let mask = ProjectionMask::leaves(schema_desc, col_indices);
        let Ok(reader) = builder.with_projection(mask).build() else {
            continue;
        };
        for batch in reader {
            let Ok(batch) = batch else { break };
            if let Ok(rows) = serde_arrow::from_record_batch::<Vec<Row>>(&batch) {
                for r in rows {
                    out.insert(r.unique_id, r.ingested_at);
                }
            }
        }
    }
    out
}

// ── save ──────────────────────────────────────────────────────────────────────

pub struct SaveArgs<'a> {
    pub out_dir: &'a Path,
    pub dbt_version: &'a str,
    pub project_name: &'a str,
    pub adapter_type: &'a str,
    pub vars_json: &'a str,
    pub env_vars_json: &'a str,
    /// The on-run-start and on-run-end operations. Their rows are written with the nodes'.
    pub operations_json: &'a str,
    /// [`pkg_kinds_json`] of the project's packages.
    pub pkg_kinds_json: &'a str,
    /// [`pkg_lock_json`] of `package-lock.yml`.
    pub pkg_lock_json: &'a str,
    /// The root project's resolved `quoting`, as JSON.
    pub quoting_json: &'a str,
    pub nodes: &'a Nodes,
    pub disabled_nodes: &'a Nodes,
    pub macros: &'a Macros,
    pub changed_nodes: Option<&'a HashSet<String>>,
    pub ingested_at: i64,
    pub git_sha: &'a str,
    pub git_branch: &'a str,
    pub git_is_dirty: bool,
}

// ── SaveArgs default (for tests) ─────────────────────────────────────────────

static EMPTY_NODES: std::sync::OnceLock<Nodes> = std::sync::OnceLock::new();
static EMPTY_MACROS: std::sync::OnceLock<Macros> = std::sync::OnceLock::new();

impl<'a> SaveArgs<'a> {
    /// Returns a `SaveArgs` with all fields set to safe empty/zero defaults.
    /// Use with struct-update syntax in tests: `SaveArgs { version: 9999, ..SaveArgs::test_default(out_dir) }`.
    pub fn test_default(out_dir: &'a Path) -> Self {
        SaveArgs {
            out_dir,
            dbt_version: "",
            project_name: "",
            adapter_type: "",
            vars_json: "{}",
            env_vars_json: "{}",
            operations_json: "{\"on_run_start\":[],\"on_run_end\":[]}",
            pkg_kinds_json: "{}",
            pkg_lock_json: "{}",
            quoting_json: "",
            git_sha: "",
            git_branch: "",
            git_is_dirty: false,
            nodes: EMPTY_NODES.get_or_init(Nodes::default),
            disabled_nodes: EMPTY_NODES.get_or_init(Nodes::default),
            macros: EMPTY_MACROS.get_or_init(Macros::default),
            changed_nodes: None,
            ingested_at: 0,
        }
    }
}

fn push_column_rows(
    uid: &str,
    cols: &[Arc<dbt_schemas::schemas::dbt_column::DbtColumn>],
    ingested_at: i64,
    rows: &mut Vec<dbt_metadata_parquet::parse_columns::ParseColumnRow>,
) {
    use dbt_metadata_parquet::parse_columns::ParseColumnRow;
    for col in cols {
        let is_primary_key = col
            .constraints
            .iter()
            .any(|c| matches!(c.type_, ConstraintType::PrimaryKey));
        rows.push(ParseColumnRow {
            unique_id: uid.to_string(),
            column_name: col.name.clone(),
            description: col.description.clone(),
            declared_type: col.data_type.clone(),
            is_primary_key,
            constraints: if col.constraints.is_empty() {
                None
            } else {
                serde_json::to_string(&col.constraints).ok()
            },
            meta: if col.meta.is_empty() {
                None
            } else {
                serde_json::to_string(&col.meta).ok()
            },
            tags: col.tags.clone(),
            granularity: col.granularity.as_ref().map(|g| g.to_string()),
            quote: col.quote,
            ingested_at,
        });
    }
}

fn collect_parse_column_rows(
    nodes: &Nodes,
    changed_nodes: Option<&HashSet<String>>,
    ingested_at: i64,
) -> Vec<dbt_metadata_parquet::parse_columns::ParseColumnRow> {
    let mut rows = Vec::new();
    for (uid, model) in &nodes.models {
        if changed_nodes.is_some_and(|s| !s.contains(uid.as_str())) {
            continue;
        }
        push_column_rows(uid, &model.__base_attr__.columns, ingested_at, &mut rows);
    }
    for (uid, src) in &nodes.sources {
        if changed_nodes.is_some_and(|s| !s.contains(uid.as_str())) {
            continue;
        }
        push_column_rows(uid, &src.__base_attr__.columns, ingested_at, &mut rows);
    }
    for (uid, seed) in &nodes.seeds {
        if changed_nodes.is_some_and(|s| !s.contains(uid.as_str())) {
            continue;
        }
        push_column_rows(uid, &seed.__base_attr__.columns, ingested_at, &mut rows);
    }
    for (uid, snapshot) in &nodes.snapshots {
        if changed_nodes.is_some_and(|s| !s.contains(uid.as_str())) {
            continue;
        }
        push_column_rows(uid, &snapshot.__base_attr__.columns, ingested_at, &mut rows);
    }
    rows
}

fn collect_parse_test_metadata_rows(
    nodes: &Nodes,
    changed_nodes: Option<&HashSet<String>>,
    ingested_at: i64,
) -> Vec<dbt_metadata_parquet::parse_test_metadata::ParseTestMetadataRow> {
    use dbt_metadata_parquet::parse_test_metadata::ParseTestMetadataRow;
    let mut rows = Vec::new();

    for (uid, test) in &nodes.tests {
        if changed_nodes.is_some_and(|s| !s.contains(uid.as_str())) {
            continue;
        }
        if let Some(tm) = &test.__test_attr__.test_metadata {
            let severity = test
                .deprecated_config
                .severity
                .as_ref()
                .and_then(|v| serde_json::to_value(v).ok())
                .and_then(|v| v.as_str().map(String::from));
            rows.push(ParseTestMetadataRow {
                unique_id: uid.clone(),
                test_name: Some(tm.name.clone()),
                test_namespace: tm.namespace.clone(),
                kwargs: serde_json::to_string(&tm.kwargs)
                    .ok()
                    .filter(|s| s != "null"),
                column_name: test.__test_attr__.column_name.clone(),
                attached_node: test
                    .__test_attr__
                    .test_subject_unique_id
                    .clone()
                    .or_else(|| test.__test_attr__.attached_node.clone()),
                severity,
                warn_if: test.deprecated_config.warn_if.clone(),
                error_if: test.deprecated_config.error_if.clone(),
                fail_calc: test.deprecated_config.fail_calc.clone(),
                store_failures: test.deprecated_config.store_failures,
                store_failures_as: test
                    .deprecated_config
                    .store_failures_as
                    .as_ref()
                    .and_then(|v| serde_json::to_value(v).ok())
                    .and_then(|v| v.as_str().map(String::from)),
                ingested_at,
            });
        }
    }
    rows
}

pub fn save(args: &SaveArgs<'_>) -> Result<(), String> {
    // Nothing changed — skip all I/O.
    if let Some(set) = args.changed_nodes {
        if set.is_empty() {
            return Ok(());
        }
    }

    let t0 = Instant::now();
    let dir = cache_dir(args.out_dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    // ── nodes ─────────────────────────────────────────────────────────────────
    let nf_fields = node_fields();

    match args.changed_nodes {
        None => {
            // Cold start: write epoch 0, remove any delta epochs.
            let tc = Instant::now();
            let mut all_rows = collect_all_rows(
                args.nodes,
                args.disabled_nodes,
                args.macros,
                args.operations_json,
            );
            for r in &mut all_rows {
                r.ingested_at = args.ingested_at;
            }
            t(&format!("collect_all_rows ({} rows)", all_rows.len()), tc);
            let total = all_rows.len();
            let tw = Instant::now();
            write_rows_with_fields(&node_epoch_path(&dir, 0), &nf_fields, &all_rows);
            t(&format!("write nodes/0.parquet ({total} rows, cold)"), tw);
            for epoch in existing_epochs(&dir).into_iter().filter(|&e| e != 0) {
                fs::remove_file(node_epoch_path(&dir, epoch)).ok();
            }

            // Stamp this cold start with a generation token. dbt-index uses this
            // to surface compile-row staleness: a compile row with ingested_at older
            // than generation.ingested_at was produced before the last cold start.
            // The decision of what to do with stale rows is left to the query layer
            // (dbt.generation join) — we never delete compile data here.
            write_rows_with_fields(
                &generation_path(&dir),
                &generation_fields(),
                &[GenerationRow {
                    ingested_at: args.ingested_at,
                    dbt_version: args.dbt_version.to_string(),
                    project_name: args.project_name.to_string(),
                    adapter_type: args.adapter_type.to_string(),
                    vars_json: args.vars_json.to_string(),
                    env_vars_json: args.env_vars_json.to_string(),
                }],
            );
        }
        Some(changed) => {
            // Approximate total rows (excludes groups/macros in nodes, but close enough for a threshold).
            let total_nodes = args.nodes.iter().count()
                + args.disabled_nodes.iter().count()
                + args.nodes.macros.len()
                + args.disabled_nodes.macros.len()
                + args.nodes.groups.len()
                + args.disabled_nodes.groups.len()
                + args.macros.macros.len()
                + args.macros.docs_macros.len();
            let threshold = (total_nodes / 10).max(10);
            let exceeds_threshold = changed.len() > threshold;

            if exceeds_threshold {
                // Full rewrite as epoch 0. Read back existing ingested_at values (projected,
                // no payload) so unchanged rows keep their original timestamp; only rows in
                // `changed` get the current invocation timestamp.
                let prior_ingested = read_ingested_at(&dir);
                let tc = Instant::now();
                let mut all_rows = collect_all_rows(
                    args.nodes,
                    args.disabled_nodes,
                    args.macros,
                    args.operations_json,
                );
                for r in &mut all_rows {
                    r.ingested_at = if changed.contains(&r.unique_id) {
                        args.ingested_at
                    } else {
                        prior_ingested
                            .get(&r.unique_id)
                            .copied()
                            .unwrap_or(args.ingested_at)
                    };
                }
                t(&format!("collect_all_rows ({} rows)", all_rows.len()), tc);
                let total = all_rows.len();
                let tw = Instant::now();
                write_rows_with_fields(&node_epoch_path(&dir, 0), &nf_fields, &all_rows);
                t(
                    &format!("write nodes/0.parquet ({total} rows, full-rewrite)"),
                    tw,
                );
                for epoch in existing_epochs(&dir).into_iter().filter(|&e| e != 0) {
                    fs::remove_file(node_epoch_path(&dir, epoch)).ok();
                }
            } else {
                let tc = Instant::now();
                let mut delta =
                    collect_delta_rows(args.nodes, args.disabled_nodes, args.macros, changed);
                let epoch = next_epoch(&dir);
                for r in &mut delta {
                    r.ingested_at = args.ingested_at;
                }
                t(&format!("collect_delta_rows ({} rows)", delta.len()), tc);
                let tw = Instant::now();
                write_rows_with_fields(&node_epoch_path(&dir, epoch), &nf_fields, &delta);
                t(
                    &format!("write nodes/{epoch}.parquet ({} rows, delta)", delta.len()),
                    tw,
                );

                // Periodic compaction: row-count (delta > 10% of alive) OR file-count (>8).
                if dbt_metadata_parquet::epoch_io::should_compact(
                    delta.len(),
                    total_nodes,
                    existing_epochs(&dir).len(),
                ) {
                    compact(&dir);
                }
            }
        }
    }
    // ── resolver_state ────────────────────────────────────────────────────────
    let tr = Instant::now();
    write_rows_with_fields(
        &resolver_state_path(&dir),
        &resolver_state_fields(),
        &[ResolverStateRow {
            ingested_at: args.ingested_at,
            vars_json: args.vars_json.to_string(),
            env_vars_json: args.env_vars_json.to_string(),
            git_sha: args.git_sha.to_string(),
            git_branch: args.git_branch.to_string(),
            git_is_dirty: args.git_is_dirty as i32,
            pkg_kinds_json: args.pkg_kinds_json.to_string(),
            pkg_lock_json: args.pkg_lock_json.to_string(),
            quoting_json: args.quoting_json.to_string(),
        }],
    );
    t("write resolver_state.parquet", tr);

    // ── alive ────────────────────────────────────────────────────────────────
    let ta = Instant::now();
    let alive_rows = collect_alive_rows(
        args.nodes,
        args.disabled_nodes,
        args.macros,
        args.operations_json,
        args.ingested_at,
    );
    let alive_path = dir.join("alive.parquet");
    // Delta saves may contain only a selector's dependency closure. Preserve
    // other live nodes, and remove prior rows only for ids this delta replaces.
    let alive_rows = if let Some(changed) = args.changed_nodes {
        dbt_metadata_parquet::parse_alive::read_alive_snapshot(&alive_path)
            .map_err(|error| error.to_string())?
            .map(|prior| {
                let mut by_id: BTreeMap<_, _> = prior
                    .into_iter()
                    .filter(|row| !changed.contains(&row.unique_id))
                    .map(|row| (row.unique_id.clone(), row))
                    .collect();
                by_id.extend(
                    alive_rows
                        .into_iter()
                        .map(|row| (row.unique_id.clone(), row)),
                );
                by_id.into_values().collect::<Vec<_>>()
            })
    } else {
        Some(alive_rows)
    };
    if let Some(alive_rows) = alive_rows {
        dbt_metadata_parquet::parse_alive::write_alive(&alive_path, &alive_rows)
            .map_err(|error| error.to_string())?;
        t(
            &format!("write alive.parquet ({} rows)", alive_rows.len()),
            ta,
        );
    }

    // ── parse/columns ─────────────────────────────────────────────────────────
    let tc = Instant::now();
    let parse_cols_dir = dir.join("columns");
    fs::create_dir_all(&parse_cols_dir).ok();
    let parse_col_rows =
        collect_parse_column_rows(args.nodes, args.changed_nodes, args.ingested_at);
    let alive_node_count = args.nodes.iter().count() + args.disabled_nodes.iter().count();
    if let Err(e) = dbt_metadata_parquet::parse_columns::write_parse_columns(
        &parse_cols_dir,
        parse_col_rows,
        args.changed_nodes,
        Some(alive_node_count),
        None,
    ) {
        eprintln!("[warning] Failed to write parse/columns: {e}");
    }
    t("write parse/columns", tc);

    // ── parse/test_metadata ────────────────────────────────────────────────────
    let tt = Instant::now();
    let test_meta_dir = dir.join("test_metadata");
    fs::create_dir_all(&test_meta_dir).ok();
    let test_meta_rows =
        collect_parse_test_metadata_rows(args.nodes, args.changed_nodes, args.ingested_at);
    if let Err(e) = dbt_metadata_parquet::parse_test_metadata::write_parse_test_metadata(
        &test_meta_dir,
        test_meta_rows,
        args.changed_nodes,
        Some(alive_node_count),
        None,
    ) {
        eprintln!("[warning] Failed to write parse/test_metadata: {e}");
    }
    t("write parse/test_metadata", tt);

    // Clean up files that are not written any more, if still present.
    let _ = fs::remove_file(dir.join("pkg_deps.parquet"));
    let _ = fs::remove_file(dir.join("pkg_kinds.parquet"));
    let _ = fs::remove_file(dir.join("filestamps.parquet"));

    t("save total", t0);
    Ok(())
}

// ── package-lock.yml ─────────────────────────────────────────────────────────

/// Where one locked package comes from, named by its `dbt.packages` column.
#[derive(Serialize, Default, Debug, PartialEq)]
struct PackageLockDetails {
    package_source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_path: Option<String>,
}

impl From<&DbtPackageLock> for PackageLockDetails {
    fn from(lock: &DbtPackageLock) -> Self {
        let mut details = PackageLockDetails {
            package_source: lock.entry_type(),
            ..Default::default()
        };
        match lock {
            DbtPackageLock::Hub(hub) => details.version = Some(hub.version.to_string()),
            DbtPackageLock::Git(git) => {
                details.git_url = Some(git.git.to_string());
                details.git_revision = Some(git.revision.clone());
            }
            DbtPackageLock::Private(private) => {
                details.git_revision = Some(private.revision.clone());
            }
            DbtPackageLock::Local(local) => {
                details.local_path = Some(local.local.to_string_lossy().into_owned());
            }
            DbtPackageLock::Tarball(_) => {}
        }
        details
    }
}

/// `{package_name: details}` for every entry of the `package-lock.yml` at `path`.
///
/// Read from disk rather than from the resolved lock: the file is written with
/// secret env vars scrubbed from git and tarball URLs, the resolved lock is not.
/// A missing or unreadable lock is `{}`.
pub fn pkg_lock_json(path: &Path) -> String {
    let lock: DbtPackagesLock = fs::read_to_string(path)
        .ok()
        .and_then(|s| dbt_yaml::from_str(&s).ok())
        .unwrap_or_default();
    let details: BTreeMap<String, PackageLockDetails> = lock
        .packages
        .iter()
        .map(|p| (p.package_name(), PackageLockDetails::from(p)))
        .collect();
    serde_json::to_string(&details).unwrap_or_else(|_| "{}".into())
}

// ── the kinds of files of each package ───────────────────────────────────────

/// `{package_name: [kind of path]}` for every package that is installed or the project's own.
pub fn pkg_kinds_json(packages: &[DbtPackage]) -> String {
    let kinds: BTreeMap<&str, BTreeSet<String>> = packages
        .iter()
        .filter(|pkg| {
            // Internal packages are embedded in the binary, and the inline ("") package
            // holds the transient `--inline` SQL: neither is a package of the project.
            !pkg.package_root_path
                .components()
                .any(|c| c.as_os_str() == "dbt_internal_packages")
                && !pkg.dbt_project.name.is_empty()
        })
        .map(|pkg| {
            let kinds = pkg
                .all_paths
                .keys()
                .map(|kind| {
                    serde_json::to_string(kind)
                        .unwrap_or_default()
                        .trim_matches('"')
                        .to_string()
                })
                .collect();
            (pkg.dbt_project.name.as_str(), kinds)
        })
        .collect();
    serde_json::to_string(&kinds).unwrap_or_else(|_| "{}".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbt_schemas::schemas::nodes::TestMetadata;
    use dbt_schemas::schemas::{DbtModel, DbtSeed, DbtSnapshot};
    use dbt_schemas::state::ResourcePathKind;
    use std::time::SystemTime;
    use tempfile::TempDir;

    fn make_row(uid: &str, payload: &str) -> NodeRow {
        NodeRow {
            unique_id: uid.to_string(),
            resource_type: "model".to_string(),
            name: uid.to_string(),
            package_name: "pkg".to_string(),
            original_path: format!("models/{uid}.sql"),
            fqn: vec!["pkg".to_string(), uid.to_string()],
            tags: vec![],
            depends_on: vec![],
            materialization: "table".to_string(),
            payload: payload.to_string(),
            ..Default::default()
        }
    }

    /// Columns declared in YAML reach `parse/columns` (and so `dbt.node_columns`)
    /// for every node type that declares them, not only models and sources.
    #[test]
    fn parse_columns_cover_models_sources_seeds_and_snapshots() {
        fn column(name: &str) -> Vec<Arc<dbt_schemas::schemas::dbt_column::DbtColumn>> {
            vec![Arc::new(dbt_schemas::schemas::dbt_column::DbtColumn {
                name: name.to_string(),
                description: Some(format!("{name} description")),
                ..Default::default()
            })]
        }

        let mut nodes = Nodes::default();
        let mut model = DbtModel::default();
        model.__base_attr__.columns = column("model_col");
        nodes
            .models
            .insert("model.pkg.m".to_string(), Arc::new(model));
        let mut source = DbtSource::default();
        source.__base_attr__.columns = column("source_col");
        nodes
            .sources
            .insert("source.pkg.raw.s".to_string(), Arc::new(source));
        let mut seed = DbtSeed::default();
        seed.__base_attr__.columns = column("seed_col");
        nodes
            .seeds
            .insert("seed.pkg.sd".to_string(), Arc::new(seed));
        let mut snapshot = DbtSnapshot::default();
        snapshot.__base_attr__.columns = column("snapshot_col");
        nodes
            .snapshots
            .insert("snapshot.pkg.sn".to_string(), Arc::new(snapshot));

        let mut rows: Vec<(String, String, Option<String>)> =
            collect_parse_column_rows(&nodes, None, 1)
                .into_iter()
                .map(|r| (r.unique_id, r.column_name, r.description))
                .collect();
        rows.sort();

        assert_eq!(
            rows,
            vec![
                (
                    "model.pkg.m".into(),
                    "model_col".into(),
                    Some("model_col description".into())
                ),
                (
                    "seed.pkg.sd".into(),
                    "seed_col".into(),
                    Some("seed_col description".into())
                ),
                (
                    "snapshot.pkg.sn".into(),
                    "snapshot_col".into(),
                    Some("snapshot_col description".into())
                ),
                (
                    "source.pkg.raw.s".into(),
                    "source_col".into(),
                    Some("source_col description".into())
                ),
            ]
        );

        // A delta parse only re-emits the nodes that changed.
        let changed: HashSet<String> = ["snapshot.pkg.sn".to_string()].into();
        let delta: Vec<String> = collect_parse_column_rows(&nodes, Some(&changed), 1)
            .into_iter()
            .map(|r| r.unique_id)
            .collect();
        assert_eq!(delta, vec!["snapshot.pkg.sn".to_string()]);
    }

    /// Write epoch 0 with 3 rows, then 9 delta epochs each updating row "a".
    /// After the 9th delta save() triggers compaction; only epoch 0 must remain,
    /// and "a" must carry the payload from the last delta.
    #[test]
    fn compaction_merges_epochs_and_latest_wins() {
        let tmp = TempDir::new().unwrap();
        let dir = cache_dir(tmp.path());
        fs::create_dir_all(nodes_dir(&dir)).unwrap();

        // Write base epoch: rows a, b, c.
        let base = vec![
            make_row("a", r#"{"v":0}"#),
            make_row("b", r#"{"v":0}"#),
            make_row("c", r#"{"v":0}"#),
        ];
        write_rows_with_fields(&node_epoch_path(&dir, 0), &node_fields(), &base);

        // Write 9 delta epochs, each updating "a" with an incrementing payload.
        // The 9th delta triggers compact() (file-count > 8).
        for i in 1u32..=9 {
            let delta = vec![make_row("a", &format!(r#"{{"v":{i}}}"#))];
            write_rows_with_fields(&node_epoch_path(&dir, i), &node_fields(), &delta);
        }
        // Manually trigger compact (save() does this internally; here we call directly).
        compact(&dir);

        // Only epoch 0 must remain.
        let epochs = existing_epochs(&dir);
        assert_eq!(
            epochs,
            vec![0],
            "expected only epoch 0 after compaction, got {epochs:?}"
        );

        // Read back and verify latest-wins: "a" has v=9, "b" and "c" have v=0.
        let rows: Vec<NodeRow> = read_rows(&node_epoch_path(&dir, 0));
        let mut by_id: HashMap<String, String> =
            rows.into_iter().map(|r| (r.unique_id, r.payload)).collect();
        assert_eq!(
            by_id.remove("a").unwrap(),
            r#"{"v":9}"#,
            "a should carry last delta"
        );
        assert_eq!(
            by_id.remove("b").unwrap(),
            r#"{"v":0}"#,
            "b should be unchanged"
        );
        assert_eq!(
            by_id.remove("c").unwrap(),
            r#"{"v":0}"#,
            "c should be unchanged"
        );
        assert!(by_id.is_empty(), "unexpected extra rows: {by_id:?}");
    }

    /// A node row as a version before the removal of partial parse wrote it: the columns of
    /// [`NodeRow`], and the six that only rebuilt a node.
    #[derive(Serialize)]
    struct EarlierNodeRow {
        unique_id: String,
        is_disabled: i32,
        resource_type: String,
        name: String,
        package_name: String,
        original_path: String,
        fqn: Vec<String>,
        tags: Vec<String>,
        depends_on: Vec<String>,
        uses_graph: i32,
        materialization: String,
        payload: String,
        ingested_at: i64,
        extended_model: i32,
        macro_arguments_json: String,
        macro_span_json: String,
        macro_name_span_json: String,
        macro_absolute_path: String,
        description: Option<String>,
        database: Option<String>,
        schema: Option<String>,
        alias: Option<String>,
        relation_name: Option<String>,
        access: Option<String>,
        group_name: Option<String>,
        source_name: Option<String>,
        identifier: Option<String>,
    }

    fn earlier_node_fields() -> Vec<FieldRef> {
        let i32_field = |name: &str| Arc::new(Field::new(name, DataType::Int32, false));
        let mut fields = node_fields();
        fields.extend([
            i32_field("uses_graph"),
            i32_field("extended_model"),
            str_field("macro_arguments_json"),
            str_field("macro_span_json"),
            str_field("macro_name_span_json"),
            str_field("macro_absolute_path"),
        ]);
        fields
    }

    /// The base epoch is from an earlier version, with more columns. A delta of this version
    /// lands beside it, as the LSP writes one after an upgrade. Compaction keeps the rows of
    /// both: a reader that could not read the earlier file would drop every node it holds.
    #[test]
    fn compaction_reads_an_epoch_of_an_earlier_version() {
        let tmp = TempDir::new().unwrap();
        let dir = cache_dir(tmp.path());
        fs::create_dir_all(nodes_dir(&dir)).unwrap();

        let earlier = |uid: &str| {
            let row = make_row(uid, r#"{"v":0}"#);
            EarlierNodeRow {
                unique_id: row.unique_id,
                is_disabled: row.is_disabled,
                resource_type: row.resource_type,
                name: row.name,
                package_name: row.package_name,
                original_path: row.original_path,
                fqn: row.fqn,
                tags: row.tags,
                depends_on: row.depends_on,
                uses_graph: 1,
                materialization: row.materialization,
                payload: row.payload,
                ingested_at: row.ingested_at,
                extended_model: 1,
                macro_arguments_json: "[]".to_string(),
                macro_span_json: String::new(),
                macro_name_span_json: String::new(),
                macro_absolute_path: "/p/macros/m.sql".to_string(),
                description: row.description,
                database: row.database,
                schema: row.schema,
                alias: row.alias,
                relation_name: row.relation_name,
                access: row.access,
                group_name: row.group_name,
                source_name: row.source_name,
                identifier: row.identifier,
            }
        };
        assert!(write_rows_with_fields(
            &node_epoch_path(&dir, 0),
            &earlier_node_fields(),
            &[earlier("a"), earlier("b")],
        ));
        assert!(write_rows_with_fields(
            &node_epoch_path(&dir, 1),
            &node_fields(),
            &[make_row("a", r#"{"v":1}"#)],
        ));

        compact(&dir);

        assert_eq!(existing_epochs(&dir), vec![0]);
        let mut rows: Vec<NodeRow> = read_rows(&node_epoch_path(&dir, 0));
        rows.sort_by(|x, y| x.unique_id.cmp(&y.unique_id));
        let got: Vec<(&str, &str)> = rows
            .iter()
            .map(|row| (row.unique_id.as_str(), row.payload.as_str()))
            .collect();
        assert_eq!(got, [("a", r#"{"v":1}"#), ("b", r#"{"v":0}"#)]);
    }

    #[test]
    fn delta_save_preserves_unloaded_live_nodes() {
        use dbt_metadata_parquet::parse_alive::read_alive_ids;
        use dbt_schemas::schemas::nodes::DbtModel;

        let tmp = TempDir::new().unwrap();
        let make_nodes = |names: &[&str]| {
            let mut nodes = Nodes::default();
            for name in names {
                let mut model = DbtModel::default();
                model.__common_attr__.unique_id = format!("model.pkg.{name}");
                nodes
                    .models
                    .insert(model.__common_attr__.unique_id.clone(), Arc::new(model));
            }
            nodes
        };
        let initial = make_nodes(&["retained", "updated", "deleted"]);
        save(&SaveArgs {
            nodes: &initial,
            ..SaveArgs::test_default(tmp.path())
        })
        .unwrap();

        let delta = make_nodes(&["updated", "added"]);
        let changed = HashSet::from([
            "model.pkg.updated".to_string(),
            "model.pkg.deleted".to_string(),
            "model.pkg.added".to_string(),
        ]);
        save(&SaveArgs {
            nodes: &delta,
            changed_nodes: Some(&changed),
            ingested_at: 2,
            ..SaveArgs::test_default(tmp.path())
        })
        .unwrap();
        assert_eq!(
            read_alive_ids(&cache_dir(tmp.path()).join("alive.parquet"))
                .unwrap()
                .unwrap(),
            HashSet::from([
                "model.pkg.retained".to_string(),
                "model.pkg.updated".to_string(),
                "model.pkg.added".to_string(),
            ])
        );

        save(&SaveArgs {
            nodes: &delta,
            ..SaveArgs::test_default(tmp.path())
        })
        .unwrap();
        assert_eq!(
            read_alive_ids(&cache_dir(tmp.path()).join("alive.parquet"))
                .unwrap()
                .unwrap(),
            delta.models.keys().cloned().collect()
        );
    }

    /// A full save writes every node to the base epoch. A delta save, as the LSP makes one,
    /// leaves the base epoch as it is and writes a new epoch with the changed nodes it holds:
    /// no row for a node that did not change, and none for a changed id it does not hold.
    /// The next full save removes the delta epoch.
    #[test]
    fn delta_save_writes_the_changed_nodes_to_a_new_epoch() {
        use dbt_schemas::schemas::nodes::DbtModel;

        let tmp = TempDir::new().unwrap();
        let dir = cache_dir(tmp.path());
        let make_nodes = |models: &[(&str, &str)]| {
            let mut nodes = Nodes::default();
            for (name, description) in models {
                let mut model = DbtModel::default();
                model.__common_attr__.unique_id = format!("model.pkg.{name}");
                model.__common_attr__.description = Some(description.to_string());
                nodes
                    .models
                    .insert(model.__common_attr__.unique_id.clone(), Arc::new(model));
            }
            nodes
        };
        let row = |name: &str, description: &str, ingested_at: i64| {
            (
                format!("model.pkg.{name}"),
                Some(description.to_string()),
                ingested_at,
            )
        };
        let epoch_rows = |epoch: u32| {
            let mut rows: Vec<_> = read_rows::<NodeRow>(&node_epoch_path(&dir, epoch))
                .into_iter()
                .map(|row| (row.unique_id, row.description, row.ingested_at))
                .collect();
            rows.sort();
            rows
        };

        let full = make_nodes(&[("a", "first"), ("b", "first")]);
        save(&SaveArgs {
            nodes: &full,
            ingested_at: 1,
            ..SaveArgs::test_default(tmp.path())
        })
        .unwrap();
        let base = [row("a", "first", 1), row("b", "first", 1)];
        assert_eq!(existing_epochs(&dir), [0]);
        assert_eq!(epoch_rows(0), base);

        let delta = make_nodes(&[("a", "second"), ("b", "first")]);
        let changed = HashSet::from(["model.pkg.a".to_string(), "model.pkg.c".to_string()]);
        save(&SaveArgs {
            nodes: &delta,
            changed_nodes: Some(&changed),
            ingested_at: 2,
            ..SaveArgs::test_default(tmp.path())
        })
        .unwrap();
        assert_eq!(existing_epochs(&dir), [0, 1]);
        assert_eq!(epoch_rows(0), base);
        assert_eq!(epoch_rows(1), [row("a", "second", 2)]);

        save(&SaveArgs {
            nodes: &delta,
            ingested_at: 3,
            ..SaveArgs::test_default(tmp.path())
        })
        .unwrap();
        assert_eq!(existing_epochs(&dir), [0]);
        assert_eq!(epoch_rows(0), [row("a", "second", 3), row("b", "first", 3)]);
    }

    #[test]
    fn source_test_metadata_uses_the_explicit_subject_unique_id() {
        let mut nodes = Nodes::default();
        let mut test = DbtTest::default();
        test.__common_attr__.unique_id = "test.pkg.not_null_raw_orders_id.abc".to_string();
        test.__test_attr__.attached_node = None;
        test.__test_attr__.test_subject_unique_id = Some("source.pkg.raw.orders".to_string());
        test.__test_attr__.file_key_name = Some("sources.raw".to_string());
        test.__test_attr__.test_metadata = Some(TestMetadata {
            name: "not_null".to_string(),
            kwargs: Default::default(),
            namespace: None,
        });
        nodes
            .tests
            .insert(test.__common_attr__.unique_id.clone(), Arc::new(test));

        let rows = collect_parse_test_metadata_rows(&nodes, None, 1);

        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].attached_node.as_deref(),
            Some("source.pkg.raw.orders")
        );
    }

    #[test]
    fn test_subject_is_metadata_only_but_survives_parse_payload() {
        let mut test = DbtTest::default();
        test.__test_attr__.test_subject_unique_id = Some("source.pkg.raw.orders".to_string());

        let node_json = serde_json::to_value(&test).unwrap();
        assert!(
            node_json
                .get("__test_attr__")
                .and_then(|attr| attr.get("test_subject_unique_id"))
                .is_none(),
            "ordinary node serialization must keep the transport field private"
        );

        let row = node_row_from_trait("test.pkg.not_null", &test, "test", 0);
        let cached: DbtTest = serde_json::from_str(&row.payload).unwrap();
        assert_eq!(
            cached.__test_attr__.test_subject_unique_id.as_deref(),
            Some("source.pkg.raw.orders")
        );
    }

    /// Each lock source fills its own columns; a missing lock is no details.
    #[test]
    fn pkg_lock_json_maps_each_lock_source_to_its_columns() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("package-lock.yml");
        fs::write(
            &path,
            "\
packages:
  - name: dbt_utils
    package: dbt-labs/dbt_utils
    version: 1.3.0
  - name: audit
    git: https://github.com/acme/audit.git
    revision: 0a1b2c3
  - name: shared
    local: ../shared
  - name: internal
    private: acme/internal
    revision: v2
  - name: archived
    tarball: https://example.com/archived.tar.gz
sha1_hash: abc
",
        )
        .unwrap();

        let got: serde_json::Value = serde_json::from_str(&pkg_lock_json(&path)).unwrap();

        assert_eq!(
            got,
            serde_json::json!({
                "dbt_utils": {"package_source": "hub", "version": "1.3.0"},
                "audit": {
                    "package_source": "git",
                    "git_url": "https://github.com/acme/audit.git",
                    "git_revision": "0a1b2c3",
                },
                "shared": {"package_source": "local", "local_path": "../shared"},
                "internal": {"package_source": "private", "git_revision": "v2"},
                "archived": {"package_source": "tarball"},
            }),
        );
        assert_eq!(pkg_lock_json(&tmp.path().join("missing.yml")), "{}");
    }

    /// The names of the columns of a parquet file.
    fn columns(path: &Path) -> Vec<String> {
        let file = fs::File::open(path).unwrap();
        ParquetRecordBatchReaderBuilder::try_new(file)
            .unwrap()
            .schema()
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect()
    }

    /// The parse metadata holds what the index and the information schema read. It holds
    /// nothing that only served to rebuild a parsed project: no profile, no file stamps, no
    /// hashes, no recorded relation calls.
    #[test]
    fn save_writes_no_state_of_a_parse_cache() {
        let tmp = TempDir::new().unwrap();
        save(&SaveArgs::test_default(tmp.path())).unwrap();
        let dir = cache_dir(tmp.path());

        assert_eq!(
            columns(&resolver_state_path(&dir)),
            [
                "ingested_at",
                "vars_json",
                "env_vars_json",
                "git_sha",
                "git_branch",
                "git_is_dirty",
                "pkg_kinds_json",
                "pkg_lock_json",
                "quoting_json",
            ]
        );
        assert_eq!(
            columns(&generation_path(&dir)),
            [
                "ingested_at",
                "dbt_version",
                "project_name",
                "adapter_type",
                "vars_json",
                "env_vars_json",
            ]
        );
        let node_columns = columns(&node_epoch_path(&dir, 0));
        assert!(node_columns.contains(&"payload".to_string()));
        for column in ["uses_graph", "extended_model", "macro_absolute_path"] {
            assert!(!node_columns.contains(&column.to_string()), "{column}");
        }
        assert!(!dir.join("filestamps.parquet").exists());
    }

    /// A save removes the file stamps that an earlier version wrote.
    #[test]
    fn save_removes_the_file_stamps_of_an_earlier_version() {
        let tmp = TempDir::new().unwrap();
        let dir = cache_dir(tmp.path());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("filestamps.parquet"), b"stale").unwrap();

        save(&SaveArgs::test_default(tmp.path())).unwrap();

        assert!(!dir.join("filestamps.parquet").exists());
    }

    /// A package of the project is listed with the kinds of its files. An internal package
    /// and the package of `--inline` SQL are not packages of the project.
    #[test]
    fn pkg_kinds_json_lists_the_packages_of_the_project() {
        let package = |name: &str, root: &str, kinds: &[ResourcePathKind]| DbtPackage {
            dbt_project: serde_json::from_value(serde_json::json!({ "name": name })).unwrap(),
            package_root_path: PathBuf::from(root),
            all_paths: kinds
                .iter()
                .map(|kind| {
                    (
                        kind.clone(),
                        vec![(dbt_common::path::DbtPath::from("a"), SystemTime::now())],
                    )
                })
                .collect(),
            ..DbtPackage::default()
        };
        let packages = [
            package(
                "shop",
                "/shop",
                &[ResourcePathKind::ModelPaths, ResourcePathKind::SeedPaths],
            ),
            package(
                "dbt",
                "/shop/dbt_internal_packages/dbt",
                &[ResourcePathKind::MacroPaths],
            ),
            package("", "/shop/target", &[ResourcePathKind::ModelPaths]),
        ];

        let got: BTreeMap<String, BTreeSet<String>> =
            serde_json::from_str(&pkg_kinds_json(&packages)).unwrap();

        assert_eq!(got.keys().collect::<Vec<_>>(), ["shop"]);
        assert_eq!(got["shop"].len(), 2);
    }
}
