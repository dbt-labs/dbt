//! ClickHouse server capabilities, probed once per engine.

use arrow_array::{RecordBatch, StringArray};
use dbt_auth::AdapterConfig;

use crate::error::{AdapterError, AdapterErrorKind, AdapterResult};
use crate::record_batch::RecordBatchExt;

/// ClickHouse server capabilities, probed once per engine and reused for every
/// model/thread of that invocation (as the Python client does at connection
/// init, and for `atomic_exchange` behind a process-global lock).
#[derive(Debug, Clone)]
pub struct ClickHouseCapabilities {
    /// `SELECT version()` result; empty when the probe failed (callers treat
    /// unknown as "modern server").
    pub server_version: String,
    /// Whether atomic `EXCHANGE TABLES` works on this server/database
    /// (dbclient.py `_check_atomic_exchange`).
    pub atomic_exchange: bool,
    /// Whether lightweight deletes are usable. Mirrors dbclient.py
    /// `_check_lightweight_deletes`.
    pub has_lw_deletes: bool,
    /// `has_lw_deletes` gated by the profile `use_lw_deletes` flag; picks the
    /// default incremental strategy.
    pub use_lw_deletes: bool,
    /// The ND-mutation setting is disabled server-side but overridable; see
    /// `statement_options`.
    pub nd_mutation_override: bool,
}

impl ClickHouseCapabilities {
    /// Whether the connected server is older than `version`; an unknown
    /// server version is treated as modern (false).
    pub fn is_before(&self, version: &str) -> AdapterResult<bool> {
        if self.server_version.is_empty() {
            return Ok(false);
        }
        Ok(compare_versions(version, &self.server_version)? > 0)
    }

    /// Inclusive counterpart of [`ClickHouseCapabilities::is_before`]; an
    /// unknown server version is treated as modern (true).
    pub fn is_at_or_after(&self, version: &str) -> AdapterResult<bool> {
        if self.server_version.is_empty() {
            return Ok(true);
        }
        Ok(compare_versions(&self.server_version, version)? >= 0)
    }
}

/// Mirrors dbt-clickhouse util.py `compare_versions`: 1/-1/0 comparing dotted
/// numeric versions segment by segment; errors on non-numeric segments.
fn compare_versions(v1: &str, v2: &str) -> AdapterResult<i32> {
    for (part1, part2) in v1.split('.').zip(v2.split('.')) {
        match (part1.parse::<i64>(), part2.parse::<i64>()) {
            (Ok(a), Ok(b)) => {
                if a != b {
                    return Ok(if a > b { 1 } else { -1 });
                }
            }
            _ => {
                return Err(AdapterError::new(
                    AdapterErrorKind::Configuration,
                    "Version must consist of only numbers separated by '.'",
                ));
            }
        }
    }
    Ok(0)
}

/// Mirrors dbt-clickhouse util.py `engine_can_atomic_exchange`.
pub fn engine_can_atomic_exchange(engine: &str) -> bool {
    matches!(engine, "Atomic" | "Replicated" | "Shared")
}

/// Probes the server through `run`. `run` returns `None` when a query cannot
/// run or fails. `config` holds the profile flags that gate some probes.
pub fn probe_capabilities(
    config: &AdapterConfig,
    mut run: impl FnMut(&str) -> Option<RecordBatch>,
) -> ClickHouseCapabilities {
    let flag = |key: &str| config.get(key).and_then(|value| value.as_bool());
    let lw_deletes = probe_lightweight_deletes(&mut run);
    ClickHouseCapabilities {
        server_version: probe_server_version(&mut run).unwrap_or_default(),
        // dbclient.py: `not check_exchange or _check_atomic_exchange()`
        atomic_exchange: !flag("check_exchange").unwrap_or(true) || probe_atomic_exchange(&mut run),
        has_lw_deletes: lw_deletes.has_lw_deletes,
        use_lw_deletes: lw_deletes.has_lw_deletes && flag("use_lw_deletes").unwrap_or(false),
        nd_mutation_override: lw_deletes.nd_mutation_override,
    }
}

pub fn scalar_probe(
    run: &mut impl FnMut(&str) -> Option<RecordBatch>,
    sql: &str,
) -> Option<String> {
    let batch = run(sql)?;
    if batch.num_rows() == 0 {
        return None;
    }
    let values = batch.column_values::<StringArray>("v").ok()?;
    Some(values.value(0).to_string())
}

/// `SELECT version()`; None leaves the version unknown -> "assume modern server".
fn probe_server_version(run: &mut impl FnMut(&str) -> Option<RecordBatch>) -> Option<String> {
    scalar_probe(run, "SELECT version() AS v")
}

/// Mirrors dbclient.py `_run_exchange_test` (`Shared` = ClickHouse Cloud, exchange
/// guaranteed without probing).
fn probe_atomic_exchange(run: &mut impl FnMut(&str) -> Option<RecordBatch>) -> bool {
    let db_engine = scalar_probe(
        run,
        "SELECT engine AS v FROM system.databases WHERE name = database()",
    )
    .unwrap_or_default();
    if !engine_can_atomic_exchange(&db_engine) {
        return false;
    }
    if db_engine == "Shared" {
        return true;
    }

    let table_id = format!(
        "{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    );
    let swap_tables = [
        format!("__dbt_exchange_test_0_{table_id}"),
        format!("__dbt_exchange_test_1_{table_id}"),
    ];
    let created = swap_tables.iter().all(|table| {
        run(&format!(
            "CREATE TABLE IF NOT EXISTS `{table}` (test String) ENGINE MergeTree() ORDER BY tuple()"
        ))
        .is_some()
    });
    let exchanged = created
        && run(&format!(
            "EXCHANGE TABLES `{}` AND `{}`",
            swap_tables[0], swap_tables[1]
        ))
        .is_some();
    for table in &swap_tables {
        let _ = run(&format!("DROP TABLE IF EXISTS `{table}`"));
    }
    exchanged
}

/// dbclient.py `ND_MUTATION_SETTING`.
pub const ND_MUTATION_SETTING: &str = "allow_nondeterministic_mutations";

/// See [`probe_lightweight_deletes`].
struct LwDeletesProbe {
    has_lw_deletes: bool,
    nd_mutation_override: bool,
}

impl LwDeletesProbe {
    const UNAVAILABLE: Self = Self {
        has_lw_deletes: false,
        nd_mutation_override: false,
    };
}

/// Mirrors dbclient.py `_check_lightweight_deletes` (only
/// `allow_nondeterministic_mutations` needs checking — lightweight deletes
/// themselves are GA since ClickHouse 23.3). Divergence: Python raises a
/// config error at connection time when the setting is readonly and the
/// profile requested `use_lw_deletes` — here the probe just reports
/// "unavailable" and `validate_incremental_strategy` errors when a
/// lightweight-delete strategy is actually used.
fn probe_lightweight_deletes(run: &mut impl FnMut(&str) -> Option<RecordBatch>) -> LwDeletesProbe {
    let sql = format!(
        "SELECT value, toString(readonly) AS readonly FROM system.settings \
         WHERE name = '{ND_MUTATION_SETTING}'"
    );
    let Some(batch) = run(&sql) else {
        return LwDeletesProbe::UNAVAILABLE;
    };
    if batch.num_rows() == 0 {
        return LwDeletesProbe::UNAVAILABLE;
    }
    let (Ok(values), Ok(readonlys)) = (
        batch.column_values::<StringArray>("value"),
        batch.column_values::<StringArray>("readonly"),
    ) else {
        return LwDeletesProbe::UNAVAILABLE;
    };
    let enabled = values
        .value(0)
        .parse::<i64>()
        .map(|v| v > 0)
        .unwrap_or(false);
    if enabled {
        return LwDeletesProbe {
            has_lw_deletes: true,
            nd_mutation_override: false,
        };
    }
    if readonlys.value(0) != "0" {
        return LwDeletesProbe::UNAVAILABLE;
    }
    // Python's `SET {setting} = 1` try/except: verify the user may override
    // the setting.
    let probe = format!("SELECT 1 SETTINGS {ND_MUTATION_SETTING} = 1");
    let may_override = run(&probe).is_some();
    LwDeletesProbe {
        has_lw_deletes: may_override,
        nd_mutation_override: may_override,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compare_versions_mirrors_python() {
        assert_eq!(compare_versions("26.6", "26.3.12.3").unwrap(), 1);
        assert_eq!(compare_versions("22.7.1.2484", "26.3.12.3").unwrap(), -1);
        assert_eq!(compare_versions("26.3", "26.3.12.3").unwrap(), 0); // zip stops at shorter
        assert!(compare_versions("26.x", "26.3").is_err());
    }
}
