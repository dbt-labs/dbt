//! Reference documentation generated from [`INFO_SCHEMA`]: one JSON Schema per
//! public table, the tables and relationships as a graph for the interactive ERD, and an index.
//!
//! Everything here is a pure function of the spec, so the output is
//! deterministic and the same definition that drives the parquet writer drives
//! the published docs. `dbt_internal` tables are not part of the public
//! contract and are skipped.
//!
//! Keys (`ColSpec::pk`, `ColSpec::refs`) are logical documentation. Nothing in
//! the information schema enforces them, and every output says so.

use std::fs;
use std::path::Path;

use arrow_schema::{DataType, Field};

use crate::IndexError;

use super::project::out_schema;
use super::schema::INFO_SCHEMA;
use super::spec::{ColSpec, CompositeRef, Ns, TableSpec};

/// Version of every published table schema. A bump is decided per table later.
pub const SCHEMA_VERSION: &str = "v1";

const BASE_URL: &str = "https://schemas.getdbt.com/dbt/info-schema";

/// Tables grouped by what a reader is trying to do. The ERD draws a domain as
/// one box that opens to its tables. Every public table must be listed
/// exactly once; a test checks it.
pub const DOMAINS: &[(&str, &[&str])] = &[
    (
        "project",
        &[
            "dbt.project",
            "dbt.packages",
            "dbt.project_vars",
            "dbt.project_env_vars",
        ],
    ),
    (
        "resources",
        &[
            "dbt.models",
            "dbt.seeds",
            "dbt.snapshots",
            "dbt.functions",
            "dbt.analyses",
            "dbt.hooks",
            "dbt.checks",
            "dbt.sources",
            "dbt.macros",
            "dbt.groups",
            "dbt.docs_blocks",
            "dbt.exposures",
            "dbt.render_traces",
        ],
    ),
    ("tests", &["dbt.data_tests", "dbt.unit_tests"]),
    (
        "semantic_layer",
        &[
            "dbt.metrics",
            "dbt.saved_queries",
            "dbt.semantic_models",
            "dbt.semantic_entities",
            "dbt.semantic_measures",
            "dbt.semantic_dimensions",
            "dbt.time_spines",
        ],
    ),
    (
        "graph",
        &[
            "dbt.dag_nodes",
            "dbt.edges",
            "dbt.node_columns",
            "dbt.column_lineage",
        ],
    ),
    (
        "runtime",
        &[
            "dbt_rt.invocations",
            "dbt_rt.run_results",
            "dbt_rt.freshness",
            "dbt_rt.relations",
            "dbt_rt.adapter_queries",
        ],
    ),
];

/// A JSON value that keeps insertion order. `serde_json::Map` sorts its keys
/// here, which would scramble column order in the published schemas.
pub(crate) enum Json {
    Obj(Vec<(&'static str, Json)>),
    /// An object whose keys are not known at compile time, e.g. column names.
    Dyn(Vec<(String, Json)>),
    Arr(Vec<Json>),
    Str(String),
    Bool(bool),
    Int(i64),
}

impl Json {
    fn s(v: impl Into<String>) -> Json {
        Json::Str(v.into())
    }

    fn write(&self, out: &mut String, depth: usize) {
        let pad = |out: &mut String, d: usize| {
            out.push('\n');
            out.push_str(&"  ".repeat(d));
        };
        let pairs = |out: &mut String, items: Vec<(&str, &Json)>| {
            if items.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (i, (k, v)) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                pad(out, depth + 1);
                out.push_str(&quote(k));
                out.push_str(": ");
                v.write(out, depth + 1);
            }
            pad(out, depth);
            out.push('}');
        };
        match self {
            Json::Obj(v) => pairs(out, v.iter().map(|(k, v)| (*k, v)).collect()),
            Json::Dyn(v) => pairs(out, v.iter().map(|(k, v)| (k.as_str(), v)).collect()),
            Json::Arr(v) if v.is_empty() => out.push_str("[]"),
            Json::Arr(v) => {
                out.push('[');
                for (i, item) in v.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    pad(out, depth + 1);
                    item.write(out, depth + 1);
                }
                pad(out, depth);
                out.push(']');
            }
            Json::Str(s) => out.push_str(&quote(s)),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Int(i) => out.push_str(&i.to_string()),
        }
    }

    fn render(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, 0);
        out.push('\n');
        out
    }
}

fn quote(s: &str) -> String {
    // A `&str` always serializes.
    serde_json::to_string(s).unwrap_or_default()
}

/// Public tables, in `INFO_SCHEMA` order.
pub fn public_tables() -> impl Iterator<Item = &'static TableSpec> {
    INFO_SCHEMA.iter().filter(|t| t.ns != Ns::DbtInternal)
}

/// The JSON Schema type fragment for an Arrow type. Errors on any type that is
/// not mapped, so a new type has to be mapped on purpose.
pub(crate) fn json_type(field: &Field) -> Result<Vec<(&'static str, Json)>, IndexError> {
    // `out_schema` marks every column nullable, so every type admits null.
    let t = |s: &str| ("type", Json::Arr(vec![Json::s(s), Json::s("null")]));
    Ok(match field.data_type() {
        DataType::Utf8 => vec![t("string")],
        DataType::Boolean => vec![t("boolean")],
        DataType::Int64 => vec![t("integer")],
        DataType::Float64 => vec![t("number")],
        DataType::Timestamp(..) => vec![t("string"), ("format", Json::s("date-time"))],
        DataType::List(item) if item.data_type() == &DataType::Utf8 => {
            vec![
                t("array"),
                ("items", Json::Obj(vec![("type", Json::s("string"))])),
            ]
        }
        DataType::List(item) if matches!(item.data_type(), DataType::Struct(_)) => {
            let DataType::Struct(members) = item.data_type() else {
                unreachable!("guarded by the match arm");
            };
            let mut props = Vec::new();
            for member in members {
                let ty = match member.data_type() {
                    DataType::Utf8 => "string",
                    DataType::Boolean => "boolean",
                    DataType::Int64 => "integer",
                    DataType::Float64 => "number",
                    other => {
                        return Err(IndexError::Other(format!(
                            "info schema docs: column '{}' has unmapped struct member '{}' of Arrow type {other}",
                            field.name(),
                            member.name()
                        )));
                    }
                };
                props.push((
                    member.name().clone(),
                    Json::Obj(vec![("type", Json::s(ty))]),
                ));
            }
            vec![
                t("array"),
                (
                    "items",
                    Json::Obj(vec![
                        ("type", Json::s("object")),
                        ("properties", Json::Dyn(props)),
                    ]),
                ),
            ]
        }
        other => {
            return Err(IndexError::Other(format!(
                "info schema docs: column '{}' has unmapped Arrow type {other}",
                field.name()
            )));
        }
    })
}

/// The primary key columns of a public table, by qualified name.
fn key_of(table: &str) -> Vec<&'static str> {
    public_tables()
        .find(|t| t.qualified_name() == table)
        .map(|t| t.cols.iter().filter(|c| c.pk).map(|c| c.out).collect())
        .unwrap_or_default()
}

/// Whether `column` alone identifies a row of `table`.
fn is_whole_key(table: &str, column: &str) -> bool {
    key_of(table) == [column]
}

fn ref_text(col: &ColSpec) -> String {
    col.refs
        .iter()
        .map(|(t, c)| format!("`{t}.{c}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Key text repeated in the column description, so it shows on a rendered page
/// even when the renderer ignores `x-` keywords. Identifiers are in backticks
/// for the same Markdown reason as in [`table_description`].
fn key_description(spec: &TableSpec, col: &ColSpec) -> Option<String> {
    let mut parts = Vec::new();
    if col.pk {
        parts.push("Part of the primary key.".to_string());
    }
    if !col.refs.is_empty() {
        parts.push(format!("References {}.", ref_text(col)));
        for (table, column) in col.refs {
            if !is_whole_key(table, column) {
                parts.push(format!(
                    "Matches by name: `{column}` is not a key of `{table}`, so it can match more than one row."
                ));
            }
        }
        // Disabled resources are kept in their own table but left out of the DAG.
        if col.pk
            && col.refs.iter().any(|(t, _)| *t == "dbt.dag_nodes")
            && spec.cols.iter().any(|c| c.out == "enabled")
        {
            parts.push("Rows with `enabled = false` are not in `dbt.dag_nodes`.".to_string());
        }
        // Hooks are not DAG nodes, so their ids are not in `dbt.dag_nodes`.
        if spec.qualified_name() == "dbt_rt.run_results" && col.out == "unique_id" {
            parts.push("The id of a hook is not in `dbt.dag_nodes`.".to_string());
        }
    }
    for composite in col.composite {
        let on: Vec<String> = composite
            .on
            .iter()
            .map(|(c, t)| format!("`{c}` \u{2192} `{t}`"))
            .collect();
        parts.push(format!(
            "References `{}` over several columns: {}.",
            composite.table,
            on.join(", ")
        ));
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join(" "))
}

fn domain_of(qualified: &str) -> Option<&'static str> {
    DOMAINS
        .iter()
        .find(|(_, tables)| tables.contains(&qualified))
        .map(|(d, _)| *d)
}

/// Shown under the title of the rendered page, where the key is visible
/// without expanding a column. `None` for a table with no key.
fn table_description(spec: &TableSpec) -> Option<String> {
    // Backticks: the renderer reads descriptions as Markdown, where the
    // underscores in a column name would turn into emphasis.
    let pk: Vec<String> = spec
        .cols
        .iter()
        .filter(|c| c.pk)
        .map(|c| format!("`{}`", c.out))
        .collect();
    (!pk.is_empty()).then(|| format!("Primary key: {}.", pk.join(", ")))
}

/// The schema of one table, without the `$schema` and `$id` that a standalone
/// file adds. Shared by the per-table files and the bundle.
///
/// `required` is left off: `out_schema` marks every column nullable.
fn table_body(spec: &TableSpec) -> Result<Vec<(&'static str, Json)>, IndexError> {
    let schema = out_schema(spec)?;
    let name = spec.qualified_name();
    let mut props = Vec::with_capacity(spec.cols.len());
    for (col, field) in spec.cols.iter().zip(schema.fields()) {
        let mut p = json_type(field)?;
        if col.pk {
            p.push(("x-primary-key", Json::Bool(true)));
        }
        if !col.refs.is_empty() || !col.composite.is_empty() {
            let mut refs: Vec<Json> = col
                .refs
                .iter()
                .map(|(t, c)| {
                    Json::Obj(vec![
                        ("table", Json::s(*t)),
                        ("column", Json::s(*c)),
                        ("unique", Json::Bool(!col.loose && is_whole_key(t, c))),
                    ])
                })
                .collect();
            for composite in col.composite {
                let on = composite
                    .on
                    .iter()
                    .map(|(c, t)| Json::Obj(vec![("from", Json::s(*c)), ("to", Json::s(*t))]))
                    .collect();
                refs.push(Json::Obj(vec![
                    ("table", Json::s(composite.table)),
                    ("columns", Json::Arr(on)),
                    ("unique", Json::Bool(is_whole_composite(composite))),
                ]));
            }
            p.push(("x-references", Json::Arr(refs)));
        }
        if let Some(d) = key_description(spec, col) {
            p.push(("description", Json::s(d)));
        }
        props.push((col.out.to_string(), Json::Obj(p)));
    }
    let pk: Vec<Json> = spec
        .cols
        .iter()
        .filter(|c| c.pk)
        .map(|c| Json::s(c.out))
        .collect();
    let mut body = vec![("title", Json::s(&name))];
    if let Some(d) = table_description(spec) {
        body.push(("description", Json::s(d)));
    }
    body.push(("type", Json::s("object")));
    body.push(("x-primary-key", Json::Arr(pk)));
    body.push(("properties", Json::Dyn(props)));
    Ok(body)
}

fn draft() -> (&'static str, Json) {
    (
        "$schema",
        Json::s("https://json-schema.org/draft/2020-12/schema"),
    )
}

/// Draft 2020-12 JSON Schema for one table.
pub fn table_schema(spec: &TableSpec) -> Result<String, IndexError> {
    let name = spec.qualified_name();
    let mut top = vec![
        draft(),
        (
            "$id",
            Json::s(format!("{BASE_URL}/{name}/{SCHEMA_VERSION}.json")),
        ),
    ];
    top.extend(table_body(spec)?);
    Ok(Json::Obj(top).render())
}

/// All table schemas in one file: one property per table, each the schema of
/// a single row of that table, also available under `$defs`.
pub fn bundle_schema() -> Result<String, IndexError> {
    let mut props = Vec::new();
    let mut defs = Vec::new();
    for spec in public_tables() {
        let name = spec.qualified_name();
        props.push((
            name.clone(),
            Json::Obj(vec![("$ref", Json::s(format!("#/$defs/{name}")))]),
        ));
        defs.push((name, Json::Obj(table_body(spec)?)));
    }
    Ok(Json::Obj(vec![
        draft(),
        (
            "$id",
            Json::s(format!("{BASE_URL}/{SCHEMA_VERSION}.json")),
        ),
        ("title", Json::s("dbt information schema")),
        (
            "description",
            Json::s("The schema of every table in the dbt information schema, in one file. Each property is the schema of one row of that table. `dbt` tables hold project metadata, `dbt_rt` tables hold runtime results."),
        ),
        ("type", Json::s("object")),
        ("properties", Json::Dyn(props)),
        ("$defs", Json::Dyn(defs)),
    ])
    .render())
}

/// A short, readable name for a column's type.
fn column_type(field: &Field) -> Result<&'static str, IndexError> {
    Ok(match field.data_type() {
        DataType::Utf8 => "string",
        DataType::Boolean => "boolean",
        DataType::Int64 => "int",
        DataType::Float64 => "float",
        DataType::Timestamp(..) => "timestamp",
        DataType::List(item) if item.data_type() == &DataType::Utf8 => "string[]",
        DataType::List(item) if matches!(item.data_type(), DataType::Struct(_)) => "object[]",
        other => {
            return Err(IndexError::Other(format!(
                "info schema docs: column '{}' has unmapped Arrow type {other}",
                field.name()
            )));
        }
    })
}

/// Whether `on`, a set of target columns, is exactly the key of `table`.
fn is_whole_composite(composite: &CompositeRef) -> bool {
    let mut target: Vec<&str> = composite.on.iter().map(|(_, t)| *t).collect();
    let mut key = key_of(composite.table);
    target.sort_unstable();
    key.sort_unstable();
    target == key
}

/// How well a reference identifies a row of its target.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// The target columns are the whole key: each value matches one row.
    Key,
    /// The target column is not a key: a join by name.
    Name,
    /// The target is the whole key, but not every value is in it.
    MayBeMissing,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Key => "key",
            Kind::Name => "name",
            Kind::MayBeMissing => "may-be-missing",
        }
    }
}

/// One relationship: columns of `child` refer to columns of `target`.
struct Link {
    target: &'static str,
    child: String,
    /// `(child column, target column)` pairs; one for a single-column reference.
    on: Vec<(&'static str, &'static str)>,
    kind: Kind,
}

impl Link {
    /// The child columns, as the label of the relationship.
    fn label(&self) -> String {
        self.on
            .iter()
            .map(|(c, _)| *c)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn links(spec: &TableSpec) -> Vec<Link> {
    let mut out = Vec::new();
    for col in spec.cols {
        for (target, target_col) in col.refs {
            let kind = if is_whole_key(target, target_col) {
                if col.loose {
                    Kind::MayBeMissing
                } else {
                    Kind::Key
                }
            } else {
                Kind::Name
            };
            out.push(Link {
                target,
                child: spec.qualified_name(),
                on: vec![(col.out, *target_col)],
                kind,
            });
        }
        for composite in col.composite {
            out.push(Link {
                target: composite.table,
                child: spec.qualified_name(),
                on: composite.on.to_vec(),
                kind: if is_whole_composite(composite) {
                    Kind::Key
                } else {
                    Kind::Name
                },
            });
        }
    }
    out
}

/// The tables and relationships as data, for the interactive diagram. Every
/// relationship is listed: the page decides which to show.
pub fn graph() -> Result<String, IndexError> {
    let mut tables = Vec::new();
    let mut all_links = Vec::new();
    for spec in public_tables() {
        let name = spec.qualified_name();
        let schema = out_schema(spec)?;
        let mut cols = Vec::new();
        for (col, field) in spec.cols.iter().zip(schema.fields()) {
            cols.push(Json::Obj(vec![
                ("name", Json::s(col.out)),
                ("type", Json::s(column_type(field)?)),
                ("pk", Json::Bool(col.pk)),
                ("fk", Json::Bool(!col.refs.is_empty())),
            ]));
        }
        tables.push(Json::Obj(vec![
            ("id", Json::s(&name)),
            ("namespace", Json::s(spec.ns.prefix())),
            ("domain", Json::s(domain_of(&name).unwrap_or(""))),
            ("columns", Json::Arr(cols)),
        ]));
        for l in links(spec) {
            let on =
                l.on.iter()
                    .map(|(c, t)| Json::Obj(vec![("from", Json::s(*c)), ("to", Json::s(*t))]))
                    .collect();
            all_links.push(Json::Obj(vec![
                ("from", Json::s(&l.child)),
                ("to", Json::s(l.target)),
                ("column", Json::s(l.label())),
                ("on", Json::Arr(on)),
                ("kind", Json::s(l.kind.as_str())),
            ]));
        }
    }
    let domains = DOMAINS
        .iter()
        .map(|(d, names)| {
            Json::Obj(vec![
                ("name", Json::s(*d)),
                (
                    "tables",
                    Json::Arr(names.iter().map(|n| Json::s(*n)).collect()),
                ),
            ])
        })
        .collect();
    Ok(Json::Obj(vec![
        ("version", Json::Int(1)),
        ("domains", Json::Arr(domains)),
        ("tables", Json::Arr(tables)),
        ("links", Json::Arr(all_links)),
    ])
    .render())
}

/// The table list that builds the root page.
pub fn index() -> String {
    let tables = public_tables()
        .map(|t| {
            let name = t.qualified_name();
            Json::Obj(vec![
                ("name", Json::s(&name)),
                ("namespace", Json::s(t.ns.prefix())),
                ("domain", Json::s(domain_of(&name).unwrap_or(""))),
                ("versions", Json::Arr(vec![Json::s(SCHEMA_VERSION)])),
                (
                    "path",
                    Json::s(format!("info-schema/{name}/{SCHEMA_VERSION}.json")),
                ),
            ])
        })
        .collect();
    Json::Obj(vec![
        ("version", Json::Int(1)),
        (
            "versions",
            Json::Arr(vec![Json::Obj(vec![
                ("name", Json::s(SCHEMA_VERSION)),
                (
                    "path",
                    Json::s(format!("info-schema/{SCHEMA_VERSION}.json")),
                ),
            ])]),
        ),
        ("graph", Json::s("info-schema/graph.json")),
        ("tables", Json::Arr(tables)),
    ])
    .render()
}

/// Write every output under `out/info-schema/`.
pub fn generate(out: &Path) -> Result<(), IndexError> {
    let root = out.join("info-schema");
    let write = |path: &Path, body: String| -> Result<(), IndexError> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(path, body)?;
        Ok(())
    };
    let all: Vec<&TableSpec> = public_tables().collect();
    for spec in &all {
        write(
            &root
                .join(spec.qualified_name())
                .join(format!("{SCHEMA_VERSION}.json")),
            table_schema(spec)?,
        )?;
    }
    write(
        &root.join(format!("{SCHEMA_VERSION}.json")),
        bundle_schema()?,
    )?;
    write(&root.join("graph.json"), graph()?)?;
    write(&root.join("index.json"), index())
}
