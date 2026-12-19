//! Column-level `data_governance_tags` in BigQuery `CREATE TABLE` column DDL, and the rule that
//! a column takes either `policy_tags` or `data_governance_tags`.

use crate::AdapterResult;
use crate::errors::{AdapterError, AdapterErrorKind};

use dbt_schemas::schemas::dbt_column::DbtColumn;
use dbt_schemas::schemas::serde::StringOrMap;
use indexmap::IndexMap;

use std::collections::HashSet;

const OPTIONS_KEYWORD: &[u8] = b"options";
const DATA_GOVERNANCE_TAGS_OPTION: &str = "data_governance_tags";

/// Whether the column declares at least one data governance tag. An explicit empty list, which
/// asks to clear the tags, does not count.
pub(crate) fn has_data_governance_tags(column: &DbtColumn) -> bool {
    column
        .data_governance_tags
        .as_ref()
        .is_some_and(|tags| !tags.is_empty())
}

/// BigQuery policy tags are taxonomy resource-path strings, so mapping entries (e.g. Snowflake
/// masking-policy config) are not policy tags.
fn policy_tag_strings(column: &DbtColumn) -> impl Iterator<Item = &String> {
    column
        .policy_tags
        .iter()
        .flatten()
        .filter_map(|tag| match tag {
            StringOrMap::StringValue(tag) => Some(tag),
            StringOrMap::MapValue(_) => None,
        })
}

/// The policy tags to send to BigQuery for a column, or `None` to leave them as they are.
///
/// A column whose tags are all mapping-valued is left alone rather than sent as an empty list,
/// which BigQuery would read as clearing its policy tags. An explicit `policy_tags: []` beside
/// `data_governance_tags` does ask for that: the legacy policy tag has to go before DDL
/// attaches the governance tags.
pub(crate) fn policy_tags_to_update(column: &DbtColumn) -> Option<Vec<String>> {
    let declared = column.policy_tags.as_ref()?;
    let tags: Vec<String> = policy_tag_strings(column).cloned().collect();
    if !tags.is_empty() {
        return Some(tags);
    }
    (declared.is_empty() && has_data_governance_tags(column)).then(Vec::new)
}

/// BigQuery prohibits attaching both legacy Data Catalog policy tags and IAM data governance
/// tags to the same column.
pub(crate) fn reject_policy_tags_with_data_governance_tags(
    column_name: &str,
    column: &DbtColumn,
) -> AdapterResult<()> {
    let has_policy_tag = policy_tag_strings(column).any(|tag| !tag.trim().is_empty());
    if has_policy_tag && has_data_governance_tags(column) {
        return Err(AdapterError::new(
            AdapterErrorKind::Configuration,
            format!(
                "Column '{column_name}' cannot specify both `policy_tags` and `data_governance_tags`. BigQuery does not allow both on the same column."
            ),
        ));
    }
    Ok(())
}

/// The lowercased dotted paths that are the parent of some column, i.e. the STRUCT columns
/// that the dotted column names imply.
pub(crate) fn struct_parent_paths(columns: &IndexMap<String, DbtColumn>) -> HashSet<String> {
    let mut paths = HashSet::new();
    for column in columns.values() {
        let name = column.name.to_ascii_lowercase();
        paths.extend(
            name.match_indices('.')
                .map(|(dot, _)| name[..dot].to_owned()),
        );
    }
    paths
}

fn is_record_or_struct_column(column: &DbtColumn, struct_parent_paths: &HashSet<String>) -> bool {
    let data_type: String = column
        .data_type
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .split_whitespace()
        .collect();
    matches!(
        data_type.as_str(),
        "record" | "struct" | "array<struct>" | "array<record>"
    ) || data_type.contains("struct<")
        || data_type.contains("record<")
        || struct_parent_paths.contains(&column.name.to_ascii_lowercase())
}

fn string_literal(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
    )
}

/// Renders the `data_governance_tags=[(key, value), ...]` entry of a column's `OPTIONS(...)`
/// clause, or `None` when the column declares no tags.
pub(crate) fn render_data_governance_tags_option(
    column: &DbtColumn,
    struct_parent_paths: &HashSet<String>,
) -> AdapterResult<Option<String>> {
    let Some(tags) = column
        .data_governance_tags
        .as_deref()
        .filter(|tags| !tags.is_empty())
    else {
        return Ok(None);
    };

    if is_record_or_struct_column(column, struct_parent_paths) {
        return Err(AdapterError::new(
            AdapterErrorKind::Configuration,
            format!(
                "Column '{}' is a RECORD/STRUCT column and cannot have `data_governance_tags` attached directly. Attach `data_governance_tags` to leaf fields instead.",
                column.name
            ),
        ));
    }
    reject_policy_tags_with_data_governance_tags(&column.name, column)?;

    // Key and value formats are validated when the YAML is parsed (`deserialize_data_governance_tags`).
    let tuples: Vec<String> = tags
        .iter()
        .map(|tag| {
            format!(
                "({}, {})",
                string_literal(&tag.key),
                string_literal(&tag.value)
            )
        })
        .collect();

    Ok(Some(format!(
        "{DATA_GOVERNANCE_TAGS_OPTION}=[{}]",
        tuples.join(", ")
    )))
}

/// Adds the rendered `data_governance_tags` entry to a column's rendered constraints. An
/// `OPTIONS(...)` clause that a custom constraint already wrote takes the entry, because a
/// column definition allows one such clause.
pub(crate) fn merge_data_governance_tags_option(
    column_name: &str,
    existing_constraints: Option<String>,
    dgt_entry: &str,
) -> AdapterResult<String> {
    let Some(existing) = existing_constraints else {
        return Ok(format!("options({dgt_entry})"));
    };
    let Some((open_paren, close_paren)) = find_options_clause(&existing) else {
        return Ok(format!("{existing} options({dgt_entry})"));
    };

    let inner = &existing[open_paren + 1..close_paren];
    if options_contains_key(inner, DATA_GOVERNANCE_TAGS_OPTION) {
        return Err(AdapterError::new(
            AdapterErrorKind::Configuration,
            format!(
                "Column '{column_name}' specifies `data_governance_tags` both in a custom `OPTIONS(...)` constraint and via `data_governance_tags`. Define it in one place only."
            ),
        ));
    }

    let separator = if inner.trim().is_empty() {
        ""
    } else if inner.trim_end().ends_with(',') {
        " "
    } else {
        ", "
    };
    Ok(format!(
        "{}{separator}{dgt_entry}{}",
        existing[..close_paren].trim_end(),
        &existing[close_paren..]
    ))
}

/// Yields the position and value of each byte of a SQL fragment that is outside a string
/// literal. The opening quote of a literal is yielded and the rest of the literal is skipped.
struct SqlCodeBytes<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> SqlCodeBytes<'a> {
    fn starting_at(bytes: &'a [u8], pos: usize) -> Self {
        Self { bytes, pos }
    }

    /// Moves past the closing quote of a literal, honoring backslash escapes.
    fn skip_string_literal(&mut self, quote: u8) {
        while let Some(&byte) = self.bytes.get(self.pos) {
            self.pos += 1;
            if byte == b'\\' {
                self.pos += 1;
            } else if byte == quote {
                return;
            }
        }
    }
}

impl Iterator for SqlCodeBytes<'_> {
    type Item = (usize, u8);

    fn next(&mut self) -> Option<Self::Item> {
        let at = self.pos;
        let byte = *self.bytes.get(at)?;
        self.pos += 1;
        if byte == b'\'' || byte == b'"' {
            self.skip_string_literal(byte);
        }
        Some((at, byte))
    }
}

/// Whether `keyword` starts at `at`, ignoring ASCII case, and is not the tail of a longer
/// identifier.
fn keyword_starts_at(bytes: &[u8], at: usize, keyword: &[u8]) -> bool {
    let follows_identifier =
        at > 0 && (bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_');
    !follows_identifier
        && bytes
            .get(at..at + keyword.len())
            .is_some_and(|word| word.eq_ignore_ascii_case(keyword))
}

/// The byte after `from`, skipping ASCII whitespace, with its position.
fn next_non_whitespace(bytes: &[u8], from: usize) -> Option<(usize, u8)> {
    let at = from
        + bytes[from..]
            .iter()
            .take_while(|byte| byte.is_ascii_whitespace())
            .count();
    bytes.get(at).map(|byte| (at, *byte))
}

/// The position of the `(` that opens an `OPTIONS(...)` clause whose keyword starts at `at`.
fn options_open_paren(bytes: &[u8], at: usize) -> Option<usize> {
    if !keyword_starts_at(bytes, at, OPTIONS_KEYWORD) {
        return None;
    }
    match next_non_whitespace(bytes, at + OPTIONS_KEYWORD.len()) {
        Some((open_paren, b'(')) => Some(open_paren),
        _ => None,
    }
}

/// The position of the `)` that closes the `(` at `open_paren`.
fn matching_close_paren(bytes: &[u8], open_paren: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (at, byte) in SqlCodeBytes::starting_at(bytes, open_paren) {
        match byte {
            b'(' => depth += 1,
            b')' if depth == 1 => return Some(at),
            b')' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Finds `(open_paren_idx, close_paren_idx)` of the first `OPTIONS(...)` clause outside SQL
/// string literals.
fn find_options_clause(sql: &str) -> Option<(usize, usize)> {
    let bytes = sql.as_bytes();
    let open_paren =
        SqlCodeBytes::starting_at(bytes, 0).find_map(|(at, _)| options_open_paren(bytes, at))?;
    let close_paren = matching_close_paren(bytes, open_paren)?;
    Some((open_paren, close_paren))
}

/// Whether a `key = ...` entry starts at `at`.
fn is_option_assignment(bytes: &[u8], at: usize, key: &[u8]) -> bool {
    keyword_starts_at(bytes, at, key)
        && matches!(next_non_whitespace(bytes, at + key.len()), Some((_, b'=')))
}

/// Whether a top-level `key = ...` entry already exists inside an `OPTIONS(...)` body.
fn options_contains_key(inner: &str, key: &str) -> bool {
    let bytes = inner.as_bytes();
    let mut depth = 0usize;
    for (at, byte) in SqlCodeBytes::starting_at(bytes, 0) {
        match byte {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            _ if depth == 0 && is_option_assignment(bytes, at, key.as_bytes()) => return true,
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options_clause(sql: &str) -> Option<&str> {
        find_options_clause(sql).map(|(open, close)| &sql[open..=close])
    }

    #[test]
    fn find_options_clause_spans_nested_parens_and_string_literals() {
        assert_eq!(
            options_clause(r#"not null OPTIONS (description="a ) b", x=[("k", "v")]) default 1"#),
            Some(r#"(description="a ) b", x=[("k", "v")])"#)
        );
        assert_eq!(options_clause("OPTIONS()"), Some("()"));
    }

    #[test]
    fn find_options_clause_skips_literals_longer_identifiers_and_open_clauses() {
        for sql in [
            r#"DEFAULT "options(fake)""#,
            "DEFAULT 'it\\'s options(fake)'",
            "my_options(1)",
            "options = 1",
            "options(description='never closed'",
        ] {
            assert_eq!(options_clause(sql), None, "{sql}");
        }
    }

    #[test]
    fn options_contains_key_matches_top_level_assignments_only() {
        for (inner, expected) in [
            (r#"data_governance_tags=[("p/k", "v")]"#, true),
            (r#"description="x", DATA_GOVERNANCE_TAGS = []"#, true),
            (r#"description="mentions data_governance_tags=foo""#, false),
            ("labels=[(data_governance_tags=1)]", false),
            ("my_data_governance_tags=[]", false),
            ("data_governance_tags_extra=[]", false),
            ("", false),
        ] {
            assert_eq!(
                options_contains_key(inner, DATA_GOVERNANCE_TAGS_OPTION),
                expected,
                "{inner}"
            );
        }
    }

    #[test]
    fn struct_parent_paths_lists_every_lowercased_parent() {
        let columns: IndexMap<String, DbtColumn> = ["id", "Profile.Contact.email", "events.actor"]
            .into_iter()
            .map(|name| {
                let column = DbtColumn {
                    name: name.to_string(),
                    ..Default::default()
                };
                (name.to_string(), column)
            })
            .collect();

        assert_eq!(
            struct_parent_paths(&columns),
            HashSet::from([
                "profile".to_string(),
                "profile.contact".to_string(),
                "events".to_string(),
            ])
        );
    }
}
