use itertools::Itertools;
use regex::Regex;
use std::sync::LazyLock;

const HASH_SIZE: usize = 16;
const VERSION_SIZE: usize = 17;

pub fn strip_version_hash(
    table_name: &str,
    version: &Option<String>,
    hash: &Option<String>,
) -> String {
    if let Some(version) = version {
        let suffix = if let Some(hash) = hash {
            format!("_{version}_{hash}")
        } else {
            format!("_{version}")
        };

        table_name
            .strip_suffix(&suffix)
            .unwrap_or(table_name)
            .to_string()
    } else {
        table_name.to_string()
    }
}

pub fn get_version_hash(table_name: &str) -> (Option<String>, Option<String>) {
    let parts = table_name.split('_').collect_vec();
    if parts.len() > 1 {
        let suffix = (*parts.last().unwrap()).to_string();
        if suffix.len() == HASH_SIZE {
            // Get second to last part
            if let Some(maybe_version) = parts.get(parts.len() - 2) {
                if maybe_version.len() == VERSION_SIZE
                    && maybe_version.chars().all(|c| c.is_ascii_digit())
                {
                    (Some((*maybe_version).to_string()), Some(suffix))
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            }
        } else if suffix.len() == VERSION_SIZE  // we have a version but no hash
            && suffix.chars().all(|c| c.is_ascii_digit())
        {
            (Some(suffix), None)
        } else {
            (None, None)
        }
    } else {
        (None, None)
    }
}

/// Regex pattern to match CREATE [OR REPLACE] FUNCTION statements across warehouses:
/// - Snowflake: CREATE (OR REPLACE)? (TEMP | TEMPORARY)? SECURE? FUNCTION
/// - BigQuery:  CREATE (OR REPLACE)? (TEMP | TEMPORARY)? FUNCTION
/// - Databricks: CREATE (OR REPLACE)? EXTERNAL? FUNCTION
/// - Redshift: CREATE (OR REPLACE)? EXTERNAL? FUNCTION
static CREATE_FUNCTION_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)CREATE\s+(OR\s+REPLACE\s+)?(TEMP(ORARY)?\s+|SECURE\s+|EXTERNAL\s+)*FUNCTION\s+",
    )
    .expect("Invalid regex pattern")
});

/// Whether `sql` may hold a `CREATE FUNCTION` statement, so that binding it
/// for the functions it defines is worth a try.
pub fn looks_like_create_function(sql: &str) -> bool {
    CREATE_FUNCTION_REGEX.is_match(sql)
}
