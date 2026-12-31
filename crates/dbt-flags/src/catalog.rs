//! The registry of flags. Add new flags here and to [`ALL`].

use crate::def::{FlagDef, Remote, Stage};

/// Host-specific fast paths (GitHub archive download + GraphQL ref resolution)
/// for git packages, falling back to `git clone` when they fail.
pub static GIT_DEPS_FAST_PATH: FlagDef = FlagDef {
    name: "git_deps_fast_path",
    description: "Use host-specific fast paths (GitHub archive download and GraphQL ref \
                  resolution) for git packages, falling back to git clone.",
    stage: Stage::Experimental,
    default: false,
    remote: Remote::Default,
    aliases: &[],
    legacy_env: &["DBT_DEPS_GIT_FAST_PATH"],
    tracking: None,
    remove_by: None,
    docs_url: None,
};

/// Whether an unqualified `ref()` / `source()` / `function()` from a node inside
/// an installed package searches that package before the root project.
pub static REQUIRE_REF_SEARCHES_NODE_PACKAGE_BEFORE_ROOT: FlagDef = FlagDef {
    name: "require_ref_searches_node_package_before_root",
    description: "Resolve unqualified ref(), source(), and function() calls from a package \
                  node in that package before the root project.",
    stage: Stage::Behavior,
    default: true,
    remote: Remote::Never,
    aliases: &[],
    legacy_env: &["DBT_ENGINE_REQUIRE_REF_SEARCHES_NODE_PACKAGE_BEFORE_ROOT"],
    tracking: None,
    remove_by: None,
    docs_url: None,
};

/// Whether an unpinned `ref()` to a versioned model resolves to its latest version.
pub static LATEST_VERSION_POINTER_ENABLED_BY_DEFAULT: FlagDef = FlagDef {
    name: "latest_version_pointer_enabled_by_default",
    description: "Resolve unpinned ref() calls to a versioned model through its latest \
                  version pointer.",
    stage: Stage::Behavior,
    default: true,
    remote: Remote::Never,
    aliases: &[],
    legacy_env: &["DBT_LATEST_VERSION_POINTER_ENABLED_BY_DEFAULT"],
    tracking: None,
    remove_by: None,
    docs_url: None,
};

/// A test device: with the SQL frontend protocol on and its library loaded
/// from a file, a direct call to the SQL frontend fails.
pub static FRONTEND_DIRECT_TRIPWIRE: FlagDef = FlagDef {
    name: "frontend_direct_tripwire",
    description: "Fail a direct call to the SQL frontend while it runs through its protocol \
                  with a library loaded from a file (a test device).",
    stage: Stage::Experimental,
    default: false,
    remote: Remote::Never,
    aliases: &[],
    legacy_env: &[],
    tracking: None,
    remove_by: None,
    docs_url: None,
};

/// Call the SQL frontend through its protocol (serialized requests to a
/// frontend session) instead of calling it directly.
pub static FRONTEND_PROTOCOL: FlagDef = FlagDef {
    name: "frontend_protocol",
    description: "Call the SQL frontend through its protocol (serialized requests to a \
                  frontend session) instead of calling it directly.",
    stage: Stage::Experimental,
    default: false,
    remote: Remote::Never,
    aliases: &[],
    legacy_env: &[],
    tracking: None,
    remove_by: None,
    docs_url: None,
};

/// Whether a dbt State run also takes the per-model task-cache lock before asking
/// dbt State about a node. Off, a dbt State run uses no task cache at all.
pub static LOCK_WITH_STATE: FlagDef = FlagDef {
    name: "lock_with_state",
    description: "Take the per-model task-cache lock before asking dbt State whether to \
                  build a node, so concurrent runs do not build it twice.",
    stage: Stage::Experimental,
    default: false,
    remote: Remote::Force,
    aliases: &[],
    legacy_env: &["DBT_ENGINE_LOCK_WITH_STATE"],
    tracking: None,
    remove_by: None,
    docs_url: None,
};

/// Whether `dbt init` offers, for a Snowflake profile, a `lakecompute` output
/// beside the Snowflake one.
pub static LAKECOMPUTE_PROFILE_SETUP: FlagDef = FlagDef {
    name: "lakecompute_profile_setup",
    description: "In dbt init, offer a lakecompute output beside a Snowflake profile's output.",
    stage: Stage::Experimental,
    default: false,
    remote: Remote::Default,
    aliases: &[],
    legacy_env: &[],
    tracking: None,
    remove_by: None,
    docs_url: None,
};

/// Whether `--empty` empties the tables a model reads by rewriting the model's
/// compiled SQL. Off, each relation renders as a zero-row subquery.
pub static USE_V2_EMPTY_SQL_REWRITE: FlagDef = FlagDef {
    name: "use_v2_empty_sql_rewrite",
    description: "Apply --empty by rewriting the compiled SQL to read zero rows from each \
                  table, which keeps implicit table aliases, instead of rendering each \
                  relation as a zero-row subquery.",
    stage: Stage::Behavior,
    default: false,
    remote: Remote::Never,
    aliases: &[],
    legacy_env: &[],
    tracking: None,
    remove_by: None,
    docs_url: None,
};

/// Models written in MetricFlow's semantic SQL.
pub static METRICFLOW_V2: FlagDef = FlagDef {
    name: "metricflow_v2",
    description: "MetricFlow SQL: models written in MetricFlow's semantic SQL.",
    stage: Stage::Beta,
    default: false,
    remote: Remote::Never,
    aliases: &[],
    legacy_env: &[],
    tracking: None,
    remove_by: None,
    docs_url: None,
};

/// Selecting the adapter a node runs on: the `+adapter` config and `--adapter`.
pub static MULTI_ADAPTER: FlagDef = FlagDef {
    name: "multi_adapter",
    description: "Select the adapter a node runs on, with the +adapter config and --adapter.",
    stage: Stage::Experimental,
    default: false,
    remote: Remote::Never,
    aliases: &[],
    legacy_env: &[],
    tracking: None,
    remove_by: None,
    docs_url: None,
};

/// `+compute: local` (or its `sidecar` spelling) on an individual unit test. The run-wide
/// `--compute` flag is a separate, older knob and is not covered by this flag.
pub static LOCAL_UNIT_TESTS: FlagDef = FlagDef {
    name: "local_unit_tests",
    description: "Run an individual unit test on local compute, with +compute: local.",
    stage: Stage::Experimental,
    default: false,
    remote: Remote::Never,
    aliases: &[],
    legacy_env: &[],
    tracking: None,
    remove_by: None,
    docs_url: None,
};

/// Whether static analysis also knows the user-defined functions that the warehouse lists.
pub static LIST_UDFS: FlagDef = FlagDef {
    name: "list_udfs",
    description: "List the warehouse's user-defined functions, so static analysis knows them.",
    stage: Stage::Experimental,
    default: false,
    remote: Remote::Never,
    aliases: &[],
    legacy_env: &[],
    tracking: None,
    remove_by: None,
    docs_url: None,
};

/// Export execution provenance from the real model Jinja render.
pub static WRITE_RENDER_TRACE: FlagDef = FlagDef {
    name: "write_render_trace",
    description: "Write experimental model render-provenance artifacts.",
    stage: Stage::Experimental,
    default: false,
    remote: Remote::Never,
    aliases: &[],
    legacy_env: &[],
    tracking: None,
    remove_by: None,
    docs_url: None,
};

/// In `dbt pull`, sample a BigQuery relation that refuses an unfiltered query (it requires a
/// partition filter) from a recent window on one of its time columns.
pub static PULL_PARTITION_FILTER_RETRY: FlagDef = FlagDef {
    name: "pull_partition_filter_retry",
    description: "In dbt pull, sample a BigQuery relation that requires a partition filter from \
                  a recent window on the first of its time columns that BigQuery accepts, capped \
                  by the profile's maximum_bytes_billed.",
    stage: Stage::Experimental,
    default: false,
    remote: Remote::Never,
    aliases: &[],
    legacy_env: &[],
    tracking: None,
    remove_by: None,
    docs_url: None,
};

/// Whether `dbt pull` of an ingestion-time partitioned BigQuery table also fetches its
/// `_PARTITIONTIME` (and, for daily partitioning, `_PARTITIONDATE`) pseudo-columns.
pub static PULL_BIGQUERY_PARTITION_PSEUDO_COLUMNS: FlagDef = FlagDef {
    name: "pull_bigquery_partition_pseudo_columns",
    description: "Fetch _PARTITIONTIME / _PARTITIONDATE with dbt pull of an ingestion-time \
                  partitioned BigQuery table.",
    stage: Stage::Experimental,
    default: false,
    remote: Remote::Never,
    aliases: &[],
    legacy_env: &[],
    tracking: None,
    remove_by: None,
    docs_url: None,
};

/// Retry a model materialization after an out-of-memory failure.
pub static SIDECAR_RETRY_OUT_OF_MEMORY: FlagDef = FlagDef {
    name: "sidecar_retry_out_of_memory",
    description: "Retry a model materialization after an out-of-memory failure.",
    stage: Stage::Experimental,
    default: false,
    remote: Remote::Default,
    aliases: &[],
    legacy_env: &[],
    tracking: None,
    remove_by: None,
    docs_url: None,
};

/// Whether dbt runs a project's Python on the machine that runs dbt: the Python models of
/// an adapter with no remote Python runtime. On unless something turns it off. A host
/// that must not run the code of a project turns it off, and a forced remote value keeps
/// it off whatever the project or the environment says.
pub static LOCAL_PYTHON_MODELS: FlagDef = FlagDef {
    name: "local_python_models",
    description: "Run Python models in a Python interpreter on the machine that runs dbt.",
    stage: Stage::Behavior,
    default: true,
    remote: Remote::Force,
    aliases: &[],
    legacy_env: &[],
    tracking: Some("https://github.com/dbt-labs/dbt/issues/14514"),
    remove_by: None,
    docs_url: None,
};

/// Every flag declared in this crate.
pub static ALL: &[&FlagDef] = &[
    &GIT_DEPS_FAST_PATH,
    &REQUIRE_REF_SEARCHES_NODE_PACKAGE_BEFORE_ROOT,
    &LATEST_VERSION_POINTER_ENABLED_BY_DEFAULT,
    &FRONTEND_PROTOCOL,
    &FRONTEND_DIRECT_TRIPWIRE,
    &LOCK_WITH_STATE,
    &LAKECOMPUTE_PROFILE_SETUP,
    &USE_V2_EMPTY_SQL_REWRITE,
    &METRICFLOW_V2,
    &MULTI_ADAPTER,
    &LOCAL_UNIT_TESTS,
    &LIST_UDFS,
    &WRITE_RENDER_TRACE,
    &PULL_PARTITION_FILTER_RETRY,
    &PULL_BIGQUERY_PARTITION_PSEUDO_COLUMNS,
    &SIDECAR_RETRY_OUT_OF_MEMORY,
    &LOCAL_PYTHON_MODELS,
];

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_version(version: &str) -> (u64, u64, u64) {
        let core = version.split(['-', '+']).next().unwrap_or(version);
        let mut parts = core.split('.').map(|p| {
            p.parse::<u64>()
                .unwrap_or_else(|_| panic!("invalid version '{version}'"))
        });
        let mut next = || parts.next().unwrap_or(0);
        (next(), next(), next())
    }

    #[test]
    fn no_flag_is_past_its_remove_by_release() {
        let current = parse_version(env!("CARGO_PKG_VERSION"));
        for def in ALL {
            if let Some(remove_by) = def.remove_by {
                assert!(
                    current < parse_version(remove_by),
                    "flag '{}' was due to be graduated, abandoned, or removed by {remove_by} \
                     (current version {})",
                    def.name,
                    env!("CARGO_PKG_VERSION")
                );
            }
        }
    }

    #[test]
    fn defaults_match_stages() {
        for def in ALL {
            let expected = match def.stage {
                Stage::Experimental | Stage::Beta | Stage::Abandoned => false,
                Stage::Graduated => true,
                Stage::Behavior => continue,
            };
            assert_eq!(
                def.default, expected,
                "flag '{}' is {:?}, so its default must be {expected}",
                def.name, def.stage
            );
        }
    }

    #[test]
    fn names_are_snake_case_and_unique() {
        let mut seen = Vec::new();
        for def in ALL {
            assert!(
                !def.description.is_empty(),
                "'{}' needs a description",
                def.name
            );
            for name in def.names() {
                assert!(
                    !name.is_empty()
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                    "flag name '{name}' must be snake_case"
                );
                assert!(
                    !seen
                        .iter()
                        .any(|other: &&str| crate::def::names_equal(other, name)),
                    "flag name '{name}' is declared twice"
                );
                seen.push(name);
            }
        }
    }

    #[test]
    fn parse_version_ignores_prerelease() {
        assert_eq!(parse_version("2.0.7"), (2, 0, 7));
        assert_eq!(parse_version("2.1.0-beta.3"), (2, 1, 0));
        assert!(parse_version("2.0.7") < parse_version("2.1.0"));
    }
}
