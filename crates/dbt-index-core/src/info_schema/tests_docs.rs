//! Tests for the declared keys and the generated reference docs.

use std::collections::HashSet;

use arrow_schema::{DataType, Field};

use super::docs::{self, DOMAINS};
use super::project::out_schema;
use super::schema::{DAG_RESOURCE_TYPES, INFO_SCHEMA, NO_KEY_TABLES};
use super::spec::{ColTy, Filter, Ns, Src, TableSpec, n};

fn spec_named(qualified: &str) -> Option<&'static TableSpec> {
    INFO_SCHEMA.iter().find(|t| t.qualified_name() == qualified)
}

fn field_type(spec: &TableSpec, column: &str) -> Option<DataType> {
    let schema = out_schema(spec).ok()?;
    let field = schema.field_with_name(column).ok()?;
    Some(field.data_type().clone())
}

/// A reference must name a public table and a column in its output schema,
/// and the two columns must have the same Arrow type.
#[test]
fn every_reference_resolves() {
    let mut bad = Vec::new();
    for table in INFO_SCHEMA {
        for col in table.cols {
            for (target, target_col) in col.refs {
                let here = format!("{}.{}", table.qualified_name(), col.out);
                let Some(spec) = spec_named(target) else {
                    bad.push(format!("{here} -> {target}: no such table"));
                    continue;
                };
                if spec.ns == Ns::DbtInternal {
                    bad.push(format!("{here} -> {target}: internal table"));
                    continue;
                }
                // A single-column reference to part of a composite key does not
                // identify a row; it has to be declared as a composite reference.
                let key: Vec<&str> = spec.cols.iter().filter(|c| c.pk).map(|c| c.out).collect();
                if key.len() > 1 && key.contains(target_col) {
                    bad.push(format!(
                        "{here} -> {target}.{target_col}: part of a composite key, use `composite`"
                    ));
                }
                match (field_type(table, col.out), field_type(spec, target_col)) {
                    (_, None) => {
                        bad.push(format!("{here} -> {target}.{target_col}: no such column"))
                    }
                    (a, b) if a != b => {
                        bad.push(format!(
                            "{here} -> {target}.{target_col}: type {a:?} vs {b:?}"
                        ));
                    }
                    _ => {}
                }
            }
        }
    }
    for table in INFO_SCHEMA {
        for col in table.cols {
            for composite in col.composite {
                let here = format!("{}.{}", table.qualified_name(), col.out);
                let Some(spec) = spec_named(composite.table) else {
                    bad.push(format!("{here} -> {}: no such table", composite.table));
                    continue;
                };
                if spec.ns == Ns::DbtInternal {
                    bad.push(format!("{here} -> {}: internal table", composite.table));
                }
                let mut target: Vec<&str> = composite.on.iter().map(|(_, t)| *t).collect();
                let mut key: Vec<&str> = spec.cols.iter().filter(|c| c.pk).map(|c| c.out).collect();
                target.sort_unstable();
                key.sort_unstable();
                if target != key {
                    bad.push(format!(
                        "{here} -> {}: {target:?} is not the whole key {key:?}",
                        composite.table
                    ));
                }
                if !composite.on.iter().any(|(c, _)| *c == col.out) {
                    bad.push(format!("{here}: declared on a column it does not use"));
                }
                for (child_col, target_col) in composite.on {
                    match (field_type(table, child_col), field_type(spec, target_col)) {
                        (None, _) => bad.push(format!("{here}: no column {child_col}")),
                        (_, None) => bad.push(format!(
                            "{here} -> {}.{target_col}: no such column",
                            composite.table
                        )),
                        (a, b) if a != b => bad.push(format!(
                            "{here}: {child_col} -> {}.{target_col}: type {a:?} vs {b:?}",
                            composite.table
                        )),
                        _ => {}
                    }
                }
            }
        }
    }
    assert!(bad.is_empty(), "bad references:\n{}", bad.join("\n"));
}

/// Every public table declares a primary key or is on the allowlist, so a new
/// table cannot drop out of the ERD unnoticed.
#[test]
fn every_public_table_has_a_key_or_is_allowlisted() {
    for table in docs::public_tables() {
        let name = table.qualified_name();
        let has_pk = table.cols.iter().any(|c| c.pk);
        let listed = NO_KEY_TABLES.contains(&name.as_str());
        assert!(
            has_pk || listed,
            "{name} declares no primary key and is not in NO_KEY_TABLES"
        );
        assert!(
            !(has_pk && listed),
            "{name} has a primary key but is in NO_KEY_TABLES"
        );
    }
    for name in NO_KEY_TABLES {
        assert!(
            docs::public_tables().any(|t| &t.qualified_name() == name),
            "NO_KEY_TABLES names {name}, which is not a public table"
        );
    }
}

#[test]
fn every_public_table_is_in_exactly_one_domain() {
    let mut seen = HashSet::new();
    for (domain, tables) in DOMAINS {
        for t in *tables {
            assert!(
                seen.insert(*t),
                "{t} is listed in more than one domain ({domain})"
            );
            assert!(
                docs::public_tables().any(|s| &s.qualified_name() == t),
                "{domain} lists {t}, which is not a public table"
            );
        }
    }
    for table in docs::public_tables() {
        let name = table.qualified_name();
        assert!(seen.contains(name.as_str()), "{name} is in no domain");
    }
}

/// Fails when a column gets a type the generator does not map.
#[test]
fn every_public_column_type_maps() {
    for table in docs::public_tables() {
        docs::table_schema(table).unwrap_or_else(|e| panic!("{}: {e}", table.qualified_name()));
    }
}

#[test]
fn unmapped_type_is_an_error() {
    let field = Field::new("d", DataType::Date32, true);
    assert!(docs::json_type(&field).is_err());
}

#[test]
fn table_schema_carries_keys() {
    let edges = spec_named("dbt.edges").unwrap();
    let schema: serde_json::Value =
        serde_json::from_str(&docs::table_schema(edges).unwrap()).unwrap();
    assert_eq!(
        schema["$id"],
        "https://schemas.getdbt.com/dbt/info-schema/dbt.edges/v1.json"
    );
    assert_eq!(
        schema["x-primary-key"],
        serde_json::json!(["parent_unique_id", "child_unique_id"])
    );
    let parent = &schema["properties"]["parent_unique_id"];
    assert_eq!(parent["type"], serde_json::json!(["string", "null"]));
    assert_eq!(parent["x-primary-key"], true);
    assert_eq!(
        parent["x-references"],
        serde_json::json!([{ "table": "dbt.dag_nodes", "column": "unique_id", "unique": true }])
    );
    assert_eq!(
        parent["description"],
        "Part of the primary key. References `dbt.dag_nodes.unique_id`."
    );
    assert!(schema.get("required").is_none());
    assert_eq!(
        schema["description"],
        "Primary key: `parent_unique_id`, `child_unique_id`."
    );
}

/// Column order in the schema follows the spec, not the alphabet.
/// A table whose rows are all DAG nodes links its `unique_id` to
/// `dbt.dag_nodes`; one that has rows outside the DAG (hooks, checks) does not.
#[test]
fn dag_node_tables_reference_dag_nodes() {
    let mut linked = Vec::new();
    for spec in docs::public_tables() {
        let Filter::ResourceTypeIn(types) = spec.filter else {
            continue;
        };
        let in_dag = types.iter().all(|t| DAG_RESOURCE_TYPES.contains(t));
        let col = spec.cols.iter().find(|c| c.out == "unique_id").unwrap();
        let refs_dag = col.refs.contains(&("dbt.dag_nodes", "unique_id"));
        assert_eq!(
            refs_dag,
            in_dag,
            "{}: unique_id {} link to dbt.dag_nodes",
            spec.qualified_name(),
            if in_dag { "must" } else { "must not" }
        );
        if in_dag {
            linked.push(spec.qualified_name());
        }
    }
    // Tests (`unit_tests`, `metrics`, `exposures`) have no resource type filter.
    assert_eq!(linked.len(), 7, "{linked:?}");
}

/// A reference to part of a composite key says so, and a run result's id notes
/// that hooks are not DAG nodes.
#[test]
fn key_descriptions_note_composite_name_and_hook_references() {
    let description = |table: &str, column: &str| -> String {
        let schema: serde_json::Value =
            serde_json::from_str(&docs::table_schema(spec_named(table).unwrap()).unwrap()).unwrap();
        schema["properties"][column]["description"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(
        description("dbt.column_lineage", "parent_column_name").contains(
            "References `dbt.node_columns` over several columns: `parent_node_unique_id` \u{2192} `node_unique_id`, `parent_column_name` \u{2192} `column_name`."
        )
    );
    assert!(
        description("dbt.unit_tests", "model").contains("Matches by name: `name` is not a key")
    );
    assert!(
        description("dbt.models", "unique_id")
            .contains("Rows with `enabled = false` are not in `dbt.dag_nodes`")
    );
    assert!(
        !description("dbt.column_lineage", "parent_node_unique_id").contains("several columns")
    );
    assert!(
        description("dbt_rt.run_results", "unique_id")
            .contains("The id of a hook is not in `dbt.dag_nodes`")
    );
}

/// Every column admits null, because `out_schema` marks every column nullable.
#[test]
fn every_property_admits_null() {
    for spec in docs::public_tables() {
        let schema: serde_json::Value =
            serde_json::from_str(&docs::table_schema(spec).unwrap()).unwrap();
        for (name, prop) in schema["properties"].as_object().unwrap() {
            let ty = prop["type"]
                .as_array()
                .unwrap_or_else(|| panic!("{}.{name}: type is not a list", spec.qualified_name()));
            assert!(
                ty.iter().any(|t| t == "null"),
                "{}.{name} does not admit null",
                spec.qualified_name()
            );
        }
    }
}

#[test]
fn properties_keep_spec_order() {
    let spec = spec_named("dbt.edges").unwrap();
    let text = docs::table_schema(spec).unwrap();
    let pos = |c: &str| text.find(&format!("\"{c}\"")).unwrap();
    assert!(pos("parent_unique_id") < pos("child_unique_id"));
    assert!(pos("child_unique_id") < pos("ingested_at"));
}

#[test]
fn generate_writes_public_tables_only_and_is_deterministic() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    docs::generate(a.path()).unwrap();
    docs::generate(b.path()).unwrap();

    let root = a.path().join("info-schema");
    for table in docs::public_tables() {
        let rel = format!("{}/v1.json", table.qualified_name());
        let one = std::fs::read(root.join(&rel)).unwrap();
        let two = std::fs::read(b.path().join("info-schema").join(&rel)).unwrap();
        assert_eq!(one, two, "{rel} differs between runs");
    }
    for file in ["graph.json", "index.json"] {
        assert_eq!(
            std::fs::read(root.join(file)).unwrap(),
            std::fs::read(b.path().join("info-schema").join(file)).unwrap(),
            "{file} differs between runs"
        );
    }
    assert!(!root.join("dbt_internal.node_input_files").exists());
    let index = std::fs::read_to_string(root.join("index.json")).unwrap();
    assert!(!index.contains("dbt_internal"));
}

/// The graph file lists every public table and every declared reference, with
/// the kind of each.
#[test]
fn graph_lists_every_table_and_reference() {
    let g: serde_json::Value = serde_json::from_str(&docs::graph().unwrap()).unwrap();
    let tables = g["tables"].as_array().unwrap();
    assert_eq!(tables.len(), docs::public_tables().count());
    let declared: usize = docs::public_tables()
        .map(|t| {
            t.cols
                .iter()
                .map(|c| c.refs.len() + c.composite.len())
                .sum::<usize>()
        })
        .sum();
    assert_eq!(g["links"].as_array().unwrap().len(), declared);
    let link = |from: &str, column: &str| {
        g["links"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["from"] == from && l["column"] == column)
            .unwrap_or_else(|| panic!("no link {from}.{column}"))
            .clone()
    };
    assert_eq!(link("dbt.models", "unique_id")["kind"], "key");
    assert_eq!(link("dbt.unit_tests", "model")["kind"], "name");
    // A reference over several columns is one link, on a whole key.
    let composite = link("dbt.data_tests", "node_unique_id, column_name");
    assert_eq!(composite["kind"], "key");
    assert_eq!(composite["to"], "dbt.node_columns");
    assert_eq!(
        composite["on"],
        serde_json::json!([
            { "from": "node_unique_id", "to": "node_unique_id" },
            { "from": "column_name", "to": "column_name" },
        ])
    );
    assert_eq!(
        link("dbt.models", "unique_id")["on"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        link("dbt_rt.run_results", "unique_id")["kind"],
        "may-be-missing"
    );
}

/// A table with no key has no description, and nothing says keys are enforced
/// or not.
#[test]
fn keyless_table_has_no_description_and_no_enforcement_text() {
    const KEYLESS: TableSpec = TableSpec {
        ns: Ns::DbtRt,
        name: "keyless",
        src: Src::Own,
        filter: Filter::All,
        cols: &[n("message", ColTy::Utf8)],
    };
    let text = docs::table_schema(&KEYLESS).unwrap();
    let schema: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(schema.get("description").is_none());
    assert!(!text.to_lowercase().contains("enforced"));
    assert!(!docs::index().to_lowercase().contains("enforced"));
}

/// The bundle holds every public table once as a property and once under
/// `$defs`, and each `$ref` resolves.
#[test]
fn bundle_covers_every_public_table() {
    let bundle: serde_json::Value = serde_json::from_str(&docs::bundle_schema().unwrap()).unwrap();
    assert_eq!(
        bundle["$id"],
        "https://schemas.getdbt.com/dbt/info-schema/v1.json"
    );
    let props = bundle["properties"].as_object().unwrap();
    let defs = bundle["$defs"].as_object().unwrap();
    let public: Vec<String> = docs::public_tables().map(|t| t.qualified_name()).collect();
    assert_eq!(props.len(), public.len());
    for name in &public {
        assert_eq!(props[name]["$ref"], format!("#/$defs/{name}"));
        assert!(
            defs[name]["properties"].is_object(),
            "{name} has no properties in $defs"
        );
    }
    assert!(!props.contains_key("dbt_internal.node_input_files"));
}

#[test]
fn generate_writes_the_bundle_and_lists_it() {
    let dir = tempfile::tempdir().unwrap();
    docs::generate(dir.path()).unwrap();
    let root = dir.path().join("info-schema");
    assert_eq!(
        std::fs::read_to_string(root.join("v1.json")).unwrap(),
        docs::bundle_schema().unwrap()
    );
    let index: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("index.json")).unwrap()).unwrap();
    assert_eq!(
        index["versions"],
        serde_json::json!([{ "name": "v1", "path": "info-schema/v1.json" }])
    );
}

/// Runs the projection over a small project and checks the declared keys
/// against the rows it writes: every reference resolves except the known
/// exceptions, and no table repeats a key. The project has an enabled model, a
/// disabled model and a hook, so the exceptions are exercised.
#[test]
fn declared_keys_hold_in_projected_rows() {
    use serde_json::{Value, json};

    use super::tests::{node_row, out_rows, write_source};

    let staging = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    let mut off = node_row("model.pkg.off", "off", "model");
    off["enabled"] = json!(false);
    write_source(
        staging.path(),
        "nodes",
        &[
            node_row("model.pkg.a", "a", "model"),
            off,
            node_row("seed.pkg.s", "s", "seed"),
            node_row("operation.pkg.pkg-on-run-end-0", "hook", "operation"),
        ],
    );
    let ts = "2026-08-21T00:00:00Z";
    write_source(
        staging.path(),
        "unit_tests",
        &[json!({
            "unique_id": "unit_test.pkg.a.t",
            "name": "t",
            "model": "a",
            "fqn": ["pkg", "t"],
            "depends_on_nodes": [],
            "depends_on_macros": [],
            "ingested_at": ts,
        })],
    );
    write_source(
        staging.path(),
        "invocations",
        &[json!({ "invocation_id": "inv-1", "ingested_at": ts })],
    );
    write_source(
        staging.path(),
        "run_results",
        &[
            json!({ "unique_id": "model.pkg.a", "invocation_id": "inv-1", "ingested_at": ts }),
            json!({ "unique_id": "operation.pkg.pkg-on-run-end-0", "invocation_id": "inv-1", "ingested_at": ts }),
        ],
    );
    write_source(
        staging.path(),
        "node_columns",
        &[
            json!({ "unique_id": "model.pkg.a", "column_name": "id", "tags": [], "classifiers": [], "ingested_at": ts }),
            json!({ "unique_id": "model.pkg.a", "column_name": "name", "tags": [], "classifiers": [], "ingested_at": ts }),
        ],
    );
    write_source(
        staging.path(),
        "column_lineage",
        &[json!({
            "from_node_unique_id": "model.pkg.a",
            "from_column_name": "id",
            "to_node_unique_id": "model.pkg.a",
            "to_column_name": "name",
            "ingested_at": ts,
        })],
    );
    super::project_all(staging.path(), staging.path(), out.path(), false).unwrap();

    // Ids that are known not to resolve, by `table.column`. A disabled
    // resource is not in `dbt.dag_nodes`, and neither is a hook.
    let known: &[(&str, &str)] = &[
        ("dbt.models.unique_id", "model.pkg.off"),
        (
            "dbt_rt.run_results.unique_id",
            "operation.pkg.pkg-on-run-end-0",
        ),
    ];

    let rows_of = |t: &TableSpec| -> Vec<Value> { out_rows(out.path(), &t.file_name()) };
    let values = |rows: &[Value], column: &str| -> HashSet<String> {
        rows.iter()
            .filter_map(|r| r[column].as_str().map(str::to_string))
            .collect()
    };
    let mut bad = Vec::new();
    let mut checked = 0;
    for table in docs::public_tables() {
        let rows = rows_of(table);
        // The primary key is unique.
        let key: Vec<&str> = table.cols.iter().filter(|c| c.pk).map(|c| c.out).collect();
        let mut seen = HashSet::new();
        for row in &rows {
            let k: Vec<String> = key.iter().map(|c| row[*c].to_string()).collect();
            if !seen.insert(k.clone()) {
                bad.push(format!("{}: key {k:?} repeats", table.qualified_name()));
            }
        }
        // Every non-null value of a referencing column is in its target.
        for col in table.cols.iter().filter(|c| !c.refs.is_empty()) {
            for (target, target_col) in col.refs {
                let here = format!("{}.{}", table.qualified_name(), col.out);
                let target_rows = rows_of(spec_named(target).unwrap());
                let present = values(&target_rows, target_col);
                for v in values(&rows, col.out) {
                    checked += 1;
                    if !present.contains(&v) && !known.contains(&(here.as_str(), v.as_str())) {
                        bad.push(format!("{here} = {v} is not in {target}.{target_col}"));
                    }
                }
            }
        }
    }
    // Every row of a referencing table has its tuple of columns in the target.
    for table in docs::public_tables() {
        let rows = rows_of(table);
        for col in table.cols {
            for composite in col.composite {
                let here = format!("{}.{}", table.qualified_name(), col.out);
                let tuple =
                    |row: &Value, side: &dyn Fn(&(&str, &str)) -> String| -> Option<Vec<String>> {
                        let parts: Vec<Option<String>> = composite
                            .on
                            .iter()
                            .map(|p| row[side(p)].as_str().map(str::to_string))
                            .collect();
                        parts.into_iter().collect()
                    };
                let present: HashSet<Vec<String>> = rows_of(spec_named(composite.table).unwrap())
                    .iter()
                    .filter_map(|r| tuple(r, &|p| p.1.to_string()))
                    .collect();
                for row in &rows {
                    let Some(v) = tuple(row, &|p| p.0.to_string()) else {
                        continue;
                    };
                    checked += 1;
                    if !present.contains(&v) {
                        bad.push(format!("{here} = {v:?} is not in {}", composite.table));
                    }
                }
            }
        }
    }
    assert!(checked > 0, "the fixture exercised no reference");
    assert!(
        bad.is_empty(),
        "declared keys do not hold:\n{}",
        bad.join("\n")
    );

    // The known exceptions are real: remove them from the allowlist if the
    // projection starts keeping these rows in `dbt.dag_nodes`.
    let dag = values(&rows_of(spec_named("dbt.dag_nodes").unwrap()), "unique_id");
    for (_, id) in known {
        assert!(!dag.contains(*id), "{id} is in dbt.dag_nodes");
    }
    assert!(dag.contains("model.pkg.a"));
}
