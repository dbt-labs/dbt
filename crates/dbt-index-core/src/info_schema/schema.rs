//! The information schema: one `TableSpec` per output table.
//!
//! This file is the reviewable statement of the schema contract. Reading it
//! top to bottom should answer "what columns does `dbt.models` have, and where
//! does each one come from".

use super::spec::{ColSpec, ColTy, CompositeRef, Filter, Ns, Src, TableSpec, c, first, n, r};

/// Columns every table derived from the node set has. `$extra` lists the
/// table's other columns and is spliced in before `ingested_at`, so that column
/// stays last, as it is in every source table.
///
/// Each table lists only the columns that apply to its resource type. They keep
/// the node set's order: `alias`, `description`, `node_language`, `raw_code`,
/// `database_name`, `schema_name`, `relation_name`, `identifier`, `enabled`,
/// `materialized`, the build config, `config`, `access`, `group`, the model
/// contract columns, `docs_show`, `properties_yml_file_path`, `tags`, `meta`,
/// `compiled_code`, `compiled_path`, then the grains. `file_path` and
/// `ai_context` are in no table: only `original_file_path` is populated, and
/// nothing fills `ai_context`.
///
/// Textual expansion rather than a shared `const` slice because const slice
/// concatenation is not available here.
macro_rules! node_cols {
    (@build $id:expr; $($extra:expr,)*) => {
        &[
            $id,
            c("name"),
            c("resource_type"),
            c("package_name"),
            c("original_file_path"),
            c("fqn"),
            $($extra,)*
            c("ingested_at"),
        ]
    };
    // A DAG node: its id is also a row of `dbt.dag_nodes`.
    (dag $($extra:expr,)*) => {
        node_cols![@build c("unique_id").pk().refs(DAG_NODE); $($extra,)*]
    };
    ($($extra:expr,)*) => {
        node_cols![@build c("unique_id").pk(); $($extra,)*]
    };
}

// Reference targets shared by several columns. See `ColSpec::refs`.
//
// Edge-like columns point at `dbt.dag_nodes`, the one table that holds every
// DAG node, rather than at each resource table: the entity relationship
// diagram then draws one line per column instead of one per resource table.
// The column description lists what the id can actually be.
const DAG_NODE: &[(&str, &str)] = &[("dbt.dag_nodes", "unique_id")];
const MODEL: &[(&str, &str)] = &[("dbt.models", "unique_id")];
const SEMANTIC_MODEL: &[(&str, &str)] = &[("dbt.semantic_models", "unique_id")];
// Joins on a name rather than an id: the target column is not a whole key, so
// the entity relationship diagram draws these dashed.
const GROUP: &[(&str, &str)] = &[("dbt.groups", "name")];
const MODEL_NAME: &[(&str, &str)] = &[("dbt.models", "name")];

// References over several columns, to a whole composite key. A column of the
// declaring table can take part in a single-column reference as well.
const TEST_COLUMN: &[CompositeRef] = &[CompositeRef {
    table: "dbt.node_columns",
    on: &[
        ("node_unique_id", "node_unique_id"),
        ("column_name", "column_name"),
    ],
}];
const PARENT_COLUMN: &[CompositeRef] = &[CompositeRef {
    table: "dbt.node_columns",
    on: &[
        ("parent_node_unique_id", "node_unique_id"),
        ("parent_column_name", "column_name"),
    ],
}];
const CHILD_COLUMN: &[CompositeRef] = &[CompositeRef {
    table: "dbt.node_columns",
    on: &[
        ("child_node_unique_id", "node_unique_id"),
        ("child_column_name", "column_name"),
    ],
}];
const PRIMARY_ENTITY: &[CompositeRef] = &[CompositeRef {
    table: "dbt.semantic_entities",
    on: &[("unique_id", "unique_id"), ("primary_entity", "name")],
}];
const AGG_TIME_DIMENSION: &[CompositeRef] = &[CompositeRef {
    table: "dbt.semantic_dimensions",
    on: &[("unique_id", "unique_id"), ("agg_time_dimension", "name")],
}];
const INVOCATION: &[(&str, &str)] = &[("dbt_rt.invocations", "invocation_id")];

/// Public tables with no natural key. Every other public table must declare a
/// primary key; a test enforces both directions, so a new table cannot drop
/// out of the entity relationship diagram unnoticed.
pub const NO_KEY_TABLES: &[&str] = &[];

/// Every table in the information schema.
pub const INFO_SCHEMA: &[TableSpec] = &[
    TableSpec {
        ns: Ns::Dbt,
        name: "render_traces",
        src: Src::Table("render_traces"),
        filter: Filter::All,
        cols: &[
            c("protocol_version"),
            c("ingested_at"),
            c("dbt_version"),
            c("invocation_id"),
            c("unique_id").pk(),
            c("filename"),
            c("source_path"),
            c("render_stage").pk(),
            c("source"),
            c("rendered"),
            c("events"),
        ],
    },
    // ── project metadata ────────────────────────────────────────────────
    TableSpec {
        ns: Ns::Dbt,
        name: "project",
        src: Src::Table("project"),
        filter: Filter::All,
        // `project_id`, `description` and `ai_context` are dropped: nothing
        // sets them.
        // `last_full_parse_at` absorbs the former single-row `generation`
        // table; it is filled in by the writer, not projected. So is
        // `schema_version`, which makes a set of files self-describing without
        // the consumer having to read parquet metadata or parse the path.
        cols: &[
            n("schema_version", ColTy::I64),
            c("project_name").pk(),
            c("dbt_version"),
            c("adapter_type"),
            c("quoting"),
            c("git_sha"),
            c("git_branch"),
            r("git_uncommitted_changes", "git_is_dirty"),
            n("last_full_parse_at", ColTy::TsUtc),
            c("ingested_at"),
        ],
    },
    TableSpec {
        ns: Ns::Dbt,
        name: "packages",
        src: Src::Table("packages"),
        filter: Filter::All,
        cols: &[
            c("package_name").pk(),
            c("package_source"),
            c("version"),
            c("git_url"),
            c("git_revision"),
            c("local_path"),
            c("ingested_at"),
        ],
    },
    // One row per (project, variable) -- the shape the ingest writes.
    TableSpec {
        ns: Ns::Dbt,
        name: "project_vars",
        src: Src::Table("project_vars"),
        filter: Filter::All,
        cols: &[
            c("project_name").pk(),
            c("var_name").pk(),
            c("var_value"),
            c("ingested_at"),
        ],
    },
    // `used_in` is dropped: it is never populated.
    TableSpec {
        ns: Ns::Dbt,
        name: "project_env_vars",
        src: Src::Table("project_env_vars"),
        filter: Filter::All,
        cols: &[c("env_var_name").pk(), c("ingested_at")],
    },
    // ── one table per resource type ─────────────────────────────────────
    // Columns that apply only to models live here and nowhere else:
    // `materialized` (on any other node it repeats `resource_type`), the
    // incremental config, the model contract (`contract_enforced`, versions,
    // `constraints`, `primary_key`), `time_spine` and `classifiers`. Seeds,
    // snapshots and sources carry the grains too: they are tables.
    TableSpec {
        ns: Ns::Dbt,
        name: "models",
        src: Src::Table("nodes"),
        filter: Filter::ResourceTypeIn(&["model"]),
        cols: node_cols![dag
            c("alias"),
            c("description"),
            c("node_language"),
            c("raw_code"),
            c("database_name"),
            c("schema_name"),
            c("relation_name"),
            c("identifier"),
            c("enabled"),
            c("materialized"),
            c("incremental_strategy"),
            c("on_schema_change"),
            c("unique_key"),
            c("full_refresh"),
            c("persist_docs"),
            c("pre_hook"),
            c("post_hook"),
            c("grants"),
            c("config"),
            r("access", "access_level"),
            r("group", "group_name").refs(GROUP),
            c("contract_enforced"),
            c("version"),
            c("latest_version"),
            c("deprecation_date"),
            r("constraints", "node_constraints"),
            c("primary_key"),
            c("docs_show"),
            r("properties_yml_file_path", "patch_path"),
            c("time_spine"),
            c("tags"),
            c("classifiers"),
            c("meta"),
            c("compiled_code"),
            c("compiled_path"),
            c("grain"),
            c("grain_declared"),
            c("grain_tested"),
            c("grain_inferred"),
        ],
    },
    // A seed is CSV, so it has no SQL. `unique_key` and `access` do not apply.
    TableSpec {
        ns: Ns::Dbt,
        name: "seeds",
        src: Src::Table("nodes"),
        filter: Filter::ResourceTypeIn(&["seed"]),
        cols: node_cols![dag
            c("alias"),
            c("description"),
            c("database_name"),
            c("schema_name"),
            c("relation_name"),
            c("identifier"),
            c("enabled"),
            c("full_refresh"),
            c("persist_docs"),
            c("pre_hook"),
            c("post_hook"),
            c("grants"),
            c("config"),
            r("group", "group_name").refs(GROUP),
            c("docs_show"),
            r("properties_yml_file_path", "patch_path"),
            c("tags"),
            c("meta"),
            c("grain"),
            c("grain_declared"),
            c("grain_tested"),
            c("grain_inferred"),
        ],
    },
    // The snapshot materialization ignores `full_refresh`. `access` applies to
    // models and functions only.
    TableSpec {
        ns: Ns::Dbt,
        name: "snapshots",
        src: Src::Table("nodes"),
        filter: Filter::ResourceTypeIn(&["snapshot"]),
        cols: node_cols![dag
            c("alias"),
            c("description"),
            c("node_language"),
            c("raw_code"),
            c("database_name"),
            c("schema_name"),
            c("relation_name"),
            c("identifier"),
            c("enabled"),
            c("unique_key"),
            c("persist_docs"),
            c("pre_hook"),
            c("post_hook"),
            c("grants"),
            c("config"),
            r("group", "group_name").refs(GROUP),
            c("docs_show"),
            r("properties_yml_file_path", "patch_path"),
            c("tags"),
            c("meta"),
            c("compiled_code"),
            c("compiled_path"),
            c("grain"),
            c("grain_declared"),
            c("grain_tested"),
            c("grain_inferred"),
        ],
    },
    // `unique_key`, `full_refresh` and `persist_docs` do not apply to a function.
    TableSpec {
        ns: Ns::Dbt,
        name: "functions",
        src: Src::Table("nodes"),
        filter: Filter::ResourceTypeIn(&["function"]),
        cols: node_cols![dag
            c("alias"),
            c("description"),
            c("node_language"),
            c("raw_code"),
            c("database_name"),
            c("schema_name"),
            c("relation_name"),
            c("identifier"),
            c("enabled"),
            c("pre_hook"),
            c("post_hook"),
            c("grants"),
            c("config"),
            r("access", "access_level"),
            r("group", "group_name").refs(GROUP),
            c("docs_show"),
            r("properties_yml_file_path", "patch_path"),
            c("tags"),
            c("meta"),
            c("compiled_code"),
            c("compiled_path"),
        ],
    },
    // An analysis builds no relation, so it has no relation or build config.
    TableSpec {
        ns: Ns::Dbt,
        name: "analyses",
        src: Src::Table("nodes"),
        filter: Filter::ResourceTypeIn(&["analysis"]),
        cols: node_cols![dag
            c("description"),
            c("node_language"),
            c("raw_code"),
            c("enabled"),
            c("config"),
            r("group", "group_name").refs(GROUP),
            c("docs_show"),
            r("properties_yml_file_path", "patch_path"),
            c("tags"),
            c("meta"),
            c("compiled_code"),
            c("compiled_path"),
        ],
    },
    // Project `on_run_start` / `on_run_end` operations, as node rows with
    // `resource_type = 'operation'`. `sql_operation` is kept so a future
    // resource type can land here without a schema change. A hook is SQL and
    // nothing else: no relation, config or docs. Its only tag is its phase,
    // `on-run-start` or `on-run-end`, and a hook cannot set tags.
    TableSpec {
        ns: Ns::Dbt,
        name: "hooks",
        src: Src::Table("nodes"),
        filter: Filter::ResourceTypeIn(&["operation", "sql_operation"]),
        cols: node_cols![
            c("node_language"),
            c("raw_code"),
            first("phase", "tags"),
            c("compiled_code"),
            c("compiled_path"),
        ],
    },
    // Project quality checks. A check is a node row like any other, so it is
    // published like any other resource type -- which is also what lets a check
    // read `dbt.checks` and assert something about the checks themselves. A
    // check builds no relation and writes no compiled SQL, and `CheckConfig`
    // has no `group` or `docs`.
    TableSpec {
        ns: Ns::Dbt,
        name: "checks",
        src: Src::Table("nodes"),
        filter: Filter::ResourceTypeIn(&["check"]),
        cols: node_cols![
            c("description"),
            c("node_language"),
            c("raw_code"),
            c("enabled"),
            c("config"),
            r("properties_yml_file_path", "patch_path"),
            c("tags"),
            c("meta"),
        ],
    },
    // The source-specific columns live here and nowhere else. A source has no
    // SQL and is not built. `alias` only copies `identifier`, the YAML file is
    // `original_file_path`, and `SourceConfig` has no `group` or `docs`.
    // `source_meta` is dropped: source YAML has no top-level `meta`.
    TableSpec {
        ns: Ns::Dbt,
        name: "sources",
        src: Src::Table("nodes"),
        filter: Filter::ResourceTypeIn(&["source"]),
        cols: node_cols![dag
            c("description"),
            c("database_name"),
            c("schema_name"),
            c("relation_name"),
            c("identifier"),
            c("enabled"),
            c("config"),
            c("tags"),
            c("meta"),
            c("grain"),
            c("grain_declared"),
            c("grain_tested"),
            c("grain_inferred"),
            c("source_name"),
            c("source_description"),
            c("loader"),
            c("loaded_at_field"),
            c("loaded_at_query"),
            c("freshness"),
            r("external", "external_config"),
            c("quoting"),
        ],
    },
    // Node-level columns joined with the generic-test detail. The join is a
    // LEFT join: a singular test has a node row and no detail row, and must
    // still appear.
    TableSpec {
        ns: Ns::Dbt,
        name: "data_tests",
        src: Src::Join {
            left: "nodes",
            right: "test_metadata",
            left_on: "unique_id",
            right_on: "unique_id",
        },
        filter: Filter::ResourceTypeIn(&["test"]),
        cols: &[
            c("unique_id").pk().refs(DAG_NODE),
            c("name"),
            c("package_name"),
            c("original_file_path"),
            // A test's SQL. Carried for the same reason `snapshots`, `analyses`,
            // `hooks` and `functions` carry it and `models` does not: the payload
            // trim drops it for models only, so a test row has real SQL in it.
            // Without it a consumer showing a test's code has nothing to show.
            c("raw_code"),
            c("fqn"),
            c("description"),
            c("database_name"),
            c("schema_name"),
            c("relation_name"),
            c("enabled"),
            c("materialized"),
            c("config"),
            c("tags"),
            c("meta"),
            r("group", "group_name").refs(GROUP),
            r("properties_yml_file_path", "patch_path"),
            c("compiled_code"),
            c("compiled_path"),
            // generic-test detail
            c("test_name"),
            r("test_definition_package", "test_namespace"),
            r("arguments", "kwargs"),
            c("column_name").composite(TEST_COLUMN),
            r("node_unique_id", "attached_node").refs(DAG_NODE),
            c("severity"),
            c("warn_if"),
            c("error_if"),
            c("fail_calc"),
            c("store_failures"),
            c("store_failures_as"),
            r("where", "test_where"),
            r("limit", "test_limit"),
            c("ingested_at"),
        ],
    },
    // `created_at` is dropped: nothing fills it.
    TableSpec {
        ns: Ns::Dbt,
        name: "unit_tests",
        src: Src::Table("unit_tests"),
        filter: Filter::All,
        cols: &[
            c("unique_id").pk().refs(DAG_NODE),
            c("name"),
            c("model").refs(MODEL_NAME),
            c("description"),
            c("package_name"),
            c("original_file_path"),
            c("fqn"),
            c("given"),
            c("expect"),
            c("overrides"),
            c("versions"),
            c("config"),
            c("ingested_at"),
        ],
    },
    // `created_at` is dropped: nothing fills it.
    TableSpec {
        ns: Ns::Dbt,
        name: "macros",
        src: Src::Table("macros"),
        filter: Filter::All,
        cols: &[
            c("unique_id").pk(),
            c("name"),
            c("package_name"),
            c("original_file_path"),
            c("macro_sql"),
            c("description"),
            c("depends_on_macros"),
            c("arguments"),
            c("docs_show"),
            r("properties_yml_file_path", "patch_path"),
            c("meta"),
            c("ingested_at"),
        ],
    },
    TableSpec {
        ns: Ns::Dbt,
        name: "groups",
        src: Src::Table("groups"),
        filter: Filter::All,
        cols: &[
            c("unique_id").pk(),
            c("name"),
            c("description"),
            c("package_name"),
            c("original_file_path"),
            c("owner_name"),
            c("owner_email"),
            c("config"),
            c("ingested_at"),
        ],
    },
    TableSpec {
        ns: Ns::Dbt,
        name: "exposures",
        src: Src::Table("exposures"),
        filter: Filter::All,
        cols: &[
            c("unique_id").pk().refs(DAG_NODE),
            c("name"),
            c("exposure_type"),
            c("label"),
            c("owner_name"),
            c("owner_email"),
            c("url"),
            c("maturity"),
            c("description"),
            c("package_name"),
            c("original_file_path"),
            c("fqn"),
            r("depends_on", "depends_on_nodes"),
            c("tags"),
            c("meta"),
            c("config"),
            c("created_at"),
            c("ingested_at"),
        ],
    },
    // `semantic_model_name` and `ai_context` are dropped: nothing fills either.
    TableSpec {
        ns: Ns::Dbt,
        name: "metrics",
        src: Src::Table("metrics"),
        filter: Filter::All,
        cols: &[
            c("unique_id").pk().refs(DAG_NODE),
            c("name"),
            c("label"),
            c("metric_type"),
            c("description"),
            c("package_name"),
            c("original_file_path"),
            c("fqn"),
            c("type_params"),
            c("metric_filter"),
            c("time_granularity"),
            c("input_metric_names"),
            r("group", "group_name").refs(GROUP),
            c("tags"),
            c("meta"),
            c("config"),
            c("created_at"),
            c("ingested_at"),
        ],
    },
    TableSpec {
        ns: Ns::Dbt,
        name: "docs_blocks",
        src: Src::Table("docs"),
        filter: Filter::All,
        cols: &[
            c("unique_id").pk(),
            c("name"),
            c("package_name"),
            c("original_file_path"),
            r("content", "block_contents"),
            c("ingested_at"),
        ],
    },
    TableSpec {
        ns: Ns::Dbt,
        name: "saved_queries",
        src: Src::Table("saved_queries"),
        filter: Filter::All,
        cols: &[
            c("unique_id").pk(),
            c("name"),
            c("label"),
            c("description"),
            c("package_name"),
            c("original_file_path"),
            c("fqn"),
            c("query_params"),
            c("exports"),
            r("depends_on", "depends_on_nodes"),
            r("group", "group_name").refs(GROUP),
            c("tags"),
            c("config"),
            c("created_at"),
            c("ingested_at"),
        ],
    },
    // ── semantic layer ──────────────────────────────────────────────────
    // `label` is dropped: a semantic model's YAML has no label.
    TableSpec {
        ns: Ns::Dbt,
        name: "semantic_models",
        src: Src::Table("semantic_models"),
        filter: Filter::All,
        cols: &[
            c("unique_id").pk(),
            c("name"),
            c("model").refs(MODEL_NAME),
            c("description"),
            c("package_name"),
            c("original_file_path"),
            c("fqn"),
            c("node_relation"),
            c("primary_entity").composite(PRIMARY_ENTITY),
            c("defaults"),
            r("group", "group_name").refs(GROUP),
            c("config"),
            c("created_at"),
            c("ingested_at"),
        ],
    },
    // `entity_role` is dropped: an entity's YAML has no role.
    TableSpec {
        ns: Ns::Dbt,
        name: "semantic_entities",
        src: Src::Table("semantic_entities"),
        filter: Filter::All,
        cols: &[
            c("unique_id").pk().refs(SEMANTIC_MODEL),
            c("name").pk(),
            c("entity_type"),
            c("description"),
            c("label"),
            c("expr"),
            c("config"),
            c("ingested_at"),
        ],
    },
    TableSpec {
        ns: Ns::Dbt,
        name: "semantic_measures",
        src: Src::Table("semantic_measures"),
        filter: Filter::All,
        cols: &[
            c("unique_id").pk().refs(SEMANTIC_MODEL),
            c("name").pk(),
            c("agg"),
            c("description"),
            c("label"),
            c("expr"),
            c("create_metric"),
            c("agg_time_dimension").composite(AGG_TIME_DIMENSION),
            c("agg_params"),
            c("non_additive_dimension"),
            c("config"),
            c("ingested_at"),
        ],
    },
    TableSpec {
        ns: Ns::Dbt,
        name: "semantic_dimensions",
        src: Src::Table("semantic_dimensions"),
        filter: Filter::All,
        cols: &[
            c("unique_id").pk().refs(SEMANTIC_MODEL),
            c("name").pk(),
            c("dimension_type"),
            c("description"),
            c("label"),
            c("expr"),
            c("is_partition"),
            c("time_granularity"),
            c("validity_params"),
            c("config"),
            c("ingested_at"),
        ],
    },
    TableSpec {
        ns: Ns::Dbt,
        name: "time_spines",
        src: Src::Table("time_spines"),
        filter: Filter::All,
        cols: &[
            c("unique_id").pk().refs(MODEL),
            c("primary_column"),
            c("primary_granularity"),
            c("custom_granularities"),
            c("node_relation"),
            c("ingested_at"),
        ],
    },
    // ── graph ───────────────────────────────────────────────────────────
    // Every enabled resource that participates in the DAG, with its type.
    // Assembled by the writer from the node set.
    TableSpec {
        ns: Ns::Dbt,
        name: "dag_nodes",
        src: Src::Own,
        filter: Filter::All,
        cols: &[
            n("unique_id", ColTy::Utf8).pk(),
            n("resource_type", ColTy::Utf8),
            n("ingested_at", ColTy::TsUtc),
        ],
    },
    // `edge_type` is dropped.
    TableSpec {
        ns: Ns::Dbt,
        name: "edges",
        src: Src::Table("edges"),
        filter: Filter::All,
        cols: &[
            c("parent_unique_id").pk().refs(DAG_NODE),
            c("child_unique_id").pk().refs(DAG_NODE),
            c("ingested_at"),
        ],
    },
    // `label`, `expression` and `tests` are dropped: nothing writes them. A
    // column's tests are rows in `dbt.data_tests`.
    TableSpec {
        ns: Ns::Dbt,
        name: "node_columns",
        src: Src::Table("node_columns"),
        filter: Filter::All,
        cols: &[
            r("node_unique_id", "unique_id").pk().refs(DAG_NODE),
            c("column_name").pk(),
            c("column_index"),
            r("data_type_declared", "declared_type"),
            r("data_type_inferred", "inferred_type"),
            r("data_type_actual", "catalog_type"),
            c("data_type"),
            c("description"),
            c("quote"),
            c("granularity"),
            c("tags"),
            c("classifiers"),
            c("meta"),
            r("constraints", "column_constraints"),
            r("comment", "catalog_comment"),
            c("ingested_at"),
        ],
    },
    TableSpec {
        ns: Ns::Dbt,
        name: "column_lineage",
        src: Src::Table("column_lineage"),
        filter: Filter::All,
        cols: &[
            r("parent_node_unique_id", "from_node_unique_id")
                .pk()
                .refs(DAG_NODE),
            r("parent_column_name", "from_column_name")
                .pk()
                .composite(PARENT_COLUMN),
            r("child_node_unique_id", "to_node_unique_id")
                .pk()
                .refs(DAG_NODE),
            r("child_column_name", "to_column_name")
                .pk()
                .composite(CHILD_COLUMN),
            r("evolution", "lineage_kind"),
            c("ingested_at"),
        ],
    },
    // ── runtime ─────────────────────────────────────────────────────────
    TableSpec {
        ns: Ns::DbtRt,
        name: "invocations",
        src: Src::Table("invocations"),
        filter: Filter::All,
        cols: &[
            c("invocation_id").pk(),
            c("command"),
            c("selector"),
            c("dbt_version"),
            c("generated_at"),
            c("elapsed_time"),
            c("args"),
            c("node_count"),
            c("target_name"),
            c("target_type"),
            c("target_database"),
            c("target_schema"),
            c("target_threads"),
            c("vars_override"),
            c("git_sha"),
            c("git_branch"),
            r("git_uncommitted_changes", "git_is_dirty"),
        ],
    },
    // `compiled`, `compiled_code_hash` and `rows_affected` are dropped: nothing
    // fills them. `adapter_response` carries the rows affected.
    TableSpec {
        ns: Ns::DbtRt,
        name: "run_results",
        src: Src::Table("run_results"),
        filter: Filter::All,
        cols: &[
            // A hook's id is not in `dbt.dag_nodes`.
            c("unique_id").pk().refs(DAG_NODE).loose(),
            c("invocation_id").pk().refs(INVOCATION),
            c("status"),
            c("execution_time"),
            c("thread_id"),
            c("message"),
            c("failures"),
            c("relation_name"),
            c("adapter_response"),
            c("timing"),
            c("batch_results"),
            c("created_at"),
        ],
    },
    // Moved out of the project namespace: this is a runtime result.
    // `created_at` is dropped: `ingested_at` holds the time.
    TableSpec {
        ns: Ns::DbtRt,
        name: "freshness",
        src: Src::Table("source_freshness"),
        filter: Filter::All,
        cols: &[
            c("unique_id").pk().refs(DAG_NODE),
            // Sources and models both land here, so the row has to say which it is. The
            // epoch has carried this since model freshness shipped; the index dropped it,
            // leaving the `unique_id` prefix as the only way to tell them apart.
            c("resource_type"),
            c("invocation_id").pk().refs(INVOCATION),
            c("status"),
            c("max_loaded_at"),
            c("snapshotted_at"),
            c("max_loaded_at_time_ago"),
            c("execution_time"),
            c("thread_id"),
            c("error"),
            c("warn_after_count"),
            c("warn_after_period"),
            c("error_after_count"),
            c("error_after_period"),
            c("freshness_filter"),
            c("adapter_response"),
            c("timing"),
            c("ingested_at"),
        ],
    },
    // What the warehouse says about the relation a node was materialized into,
    // as of the last `dbt docs generate`. Distinct from `relation_name` on the
    // resource tables, which is the relation dbt *intended* to write; these are
    // observations, which is why they sit in `dbt_rt`.
    //
    // `Src::Own` because neither side can project it: the epoch carries one wide
    // row per relation, while the staging index splits the same row across
    // `catalog_tables` and an entity-attribute-value `catalog_stats`. Publishing
    // the epoch's shape means the values arrive typed, so a consumer reads
    // `row_count` as an integer instead of `TRY_CAST`-ing a string out of a
    // pivot. `stat_label`, `description` and `include_in_stats` are dropped with
    // it: they were display strings the index synthesized per stat, and there is
    // no per-stat row left to hang them on.
    TableSpec {
        ns: Ns::DbtRt,
        name: "relations",
        src: Src::Own,
        filter: Filter::All,
        cols: &[
            n("unique_id", ColTy::Utf8).pk().refs(DAG_NODE),
            n("table_type", ColTy::Utf8),
            n("table_owner", ColTy::Utf8),
            n("database_name", ColTy::Utf8),
            n("schema_name", ColTy::Utf8),
            n("table_name", ColTy::Utf8),
            n("row_count", ColTy::I64),
            n("bytes", ColTy::I64),
            // Utf8, not a timestamp: the warehouse reports this as text and
            // neither the epoch nor the index parses it.
            n("last_modified", ColTy::Utf8),
            n("ingested_at", ColTy::TsUtc),
        ],
    },
    TableSpec {
        ns: Ns::DbtRt,
        name: "adapter_queries",
        src: Src::Table("adapter_queries"),
        filter: Filter::All,
        cols: &[
            c("unique_id").pk().refs(DAG_NODE),
            c("invocation_id").pk().refs(INVOCATION),
            c("query_index").pk(),
            c("query_sql"),
            c("query_id"),
            c("rows_affected"),
            c("bytes_scanned"),
            c("query_cost"),
            c("error_message"),
            c("started_at"),
            c("completed_at"),
        ],
    },
    // ── internal ────────────────────────────────────────────────────────
    // Not part of the public contract.
    TableSpec {
        ns: Ns::DbtInternal,
        name: "node_input_files",
        src: Src::Table("node_input_files"),
        filter: Filter::All,
        cols: &[
            c("unique_id"),
            c("file_path"),
            c("file_hash"),
            c("input_kind"),
            c("ingested_at"),
        ],
    },
];

/// Resource types that participate in the DAG, for `dbt.dag_nodes`.
pub const DAG_RESOURCE_TYPES: &[&str] = &[
    "model",
    "seed",
    "source",
    "snapshot",
    "analysis",
    "function",
    "test",
    "unit_test",
    "metric",
    "exposure",
];

/// Look up a spec by namespace and name.
pub fn spec_for(ns: Ns, name: &str) -> Option<&'static TableSpec> {
    INFO_SCHEMA.iter().find(|t| t.ns == ns && t.name == name)
}

/// Every source table the schema reads from.
pub fn source_tables() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = Vec::new();
    for t in INFO_SCHEMA {
        match t.src {
            Src::Table(name) => v.push(name),
            Src::Join { left, right, .. } => {
                v.push(left);
                v.push(right);
            }
            Src::Own => {}
        }
    }
    v.sort_unstable();
    v.dedup();
    v
}

// Silence the unused-import warning when the macro above is the only user.
const _: fn(&'static str) -> ColSpec = c;
