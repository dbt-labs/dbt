//! BigQuery column-level `data_governance_tags`: the typed tag and its YAML deserializer.

use dbt_yaml::{DbtSchema, UntaggedEnumDeserialize};
use serde::{Deserialize, Deserializer, Serialize, de};
use std::collections::HashSet;

type YmlValue = dbt_yaml::Value;

const ENTRY_SHAPE_ERROR: &str = "Invalid `data_governance_tags` entry: expected a mapping with exact keys 'key' and 'value' (e.g. {'key': 'my-project/data_class', 'value': 'email'}).";

/// A single BigQuery column-level data governance tag (`key` + `value`).
///
/// `key` is the namespaced Resource Manager tag key (`<parent_id>/<tag_key_short_name>`),
/// and `value` is the leaf tag value short name (e.g. `email`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, DbtSchema)]
pub struct DataGovernanceTag {
    pub key: String,
    pub value: String,
}

/// JSON Schema helper advertising that `data_governance_tags` accepts either a single
/// `{key, value}` mapping or a list of `{key, value}` mappings (including `[]` to clear).
#[derive(Debug, Clone, Serialize, UntaggedEnumDeserialize, PartialEq, Eq, DbtSchema)]
#[serde(untagged)]
pub enum DataGovernanceTagOrList {
    Single(DataGovernanceTag),
    List(Vec<DataGovernanceTag>),
}

/// Returns the raw `key` and `value` of a tag entry, which must be a mapping with exactly
/// those two keys.
fn tag_entry_fields<E: de::Error>(raw: YmlValue) -> Result<(YmlValue, YmlValue), E> {
    let YmlValue::Mapping(map, _) = raw else {
        return Err(E::custom(ENTRY_SHAPE_ERROR));
    };
    if map.len() != 2 {
        return Err(E::custom(ENTRY_SHAPE_ERROR));
    }

    let mut key = None;
    let mut value = None;
    for (name, field) in map {
        match name {
            YmlValue::String(ref name, _) if name == "key" => key = Some(field),
            YmlValue::String(ref name, _) if name == "value" => value = Some(field),
            _ => return Err(E::custom(ENTRY_SHAPE_ERROR)),
        }
    }
    key.zip(value).ok_or_else(|| E::custom(ENTRY_SHAPE_ERROR))
}

/// A tag key is `<parent_id>/<tag_key>`: exactly two non-empty parts and no whitespace.
fn validate_tag_key<E: de::Error>(key: &str) -> Result<(), E> {
    let mut parts = key.split('/');
    let has_two_parts = matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(parent), Some(short_name), None) if !parent.is_empty() && !short_name.is_empty()
    );
    if has_two_parts && !key.chars().any(char::is_whitespace) {
        return Ok(());
    }
    Err(E::custom(format!(
        "Invalid `data_governance_tags` key '{key}': expected '<parent_id>/<tag_key>' (e.g. 'my-project/data_class' or '123456789/data_class') with no whitespace."
    )))
}

/// A tag value is the leaf short name: non-empty, no surrounding whitespace and no `/`.
fn validate_tag_value<E: de::Error>(key: &str, value: &str) -> Result<(), E> {
    if value.is_empty() || value.trim() != value {
        return Err(E::custom(format!(
            "Invalid `data_governance_tags` value for key '{key}': expected a non-empty tag value short name string without leading or trailing whitespace."
        )));
    }
    if value.contains('/') {
        return Err(E::custom(format!(
            "Invalid `data_governance_tags` value '{value}' for key '{key}': BigQuery expects the leaf tag value short name (e.g. 'email'), not a hierarchical path."
        )));
    }
    Ok(())
}

fn parse_data_governance_tag_entry<E: de::Error>(raw: YmlValue) -> Result<DataGovernanceTag, E> {
    let (raw_key, raw_value) = tag_entry_fields(raw)?;
    let YmlValue::String(key, _) = raw_key else {
        return Err(E::custom(
            "Invalid `data_governance_tags` 'key': expected string in '<parent_id>/<tag_key>' format (e.g. 'my-project/data_class' or '123456789/data_class').",
        ));
    };
    let YmlValue::String(value, _) = raw_value else {
        return Err(E::custom(format!(
            "Invalid `data_governance_tags` 'value' for key '{key}': expected a non-empty tag value short name string without leading or trailing whitespace."
        )));
    };
    validate_tag_key(&key)?;
    validate_tag_value(&key, &value)?;
    Ok(DataGovernanceTag { key, value })
}

/// Parses a list of tag entries, rejecting a tag key that appears more than once.
fn parse_data_governance_tag_list<E: de::Error>(
    items: impl IntoIterator<Item = YmlValue>,
) -> Result<Vec<DataGovernanceTag>, E> {
    let mut parsed = Vec::new();
    let mut seen_keys = HashSet::new();
    for item in items {
        let entry = parse_data_governance_tag_entry(item)?;
        if !seen_keys.insert(entry.key.clone()) {
            return Err(E::custom(format!(
                "Duplicate `data_governance_tags` key '{}': each tag key may only be specified once per column.",
                entry.key
            )));
        }
        parsed.push(entry);
    }
    Ok(parsed)
}

/// Deserializes column-level `data_governance_tags` from either a single `{key, value}`
/// mapping or a list of `{key, value}` mappings, normalizing into `Option<Vec<DataGovernanceTag>>`.
///
/// Preserves explicit empty list `[]` or empty map `{}` as `Some(vec![])` (clear signal)
/// while rejecting non-conforming shapes, unexpected keys, non-string values, or duplicate keys.
pub fn deserialize_data_governance_tags<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<DataGovernanceTag>>, D::Error>
where
    D: Deserializer<'de>,
{
    match Option::<YmlValue>::deserialize(deserializer)? {
        None | Some(YmlValue::Null(_)) => Ok(None),
        Some(YmlValue::Mapping(map, _)) if map.is_empty() => Ok(Some(Vec::new())),
        Some(entry @ YmlValue::Mapping(..)) => {
            parse_data_governance_tag_entry(entry).map(|tag| Some(vec![tag]))
        }
        Some(YmlValue::Sequence(items, _)) => parse_data_governance_tag_list(items).map(Some),
        Some(_) => Err(de::Error::custom(
            "Invalid `data_governance_tags`: expected a {'key': '<parent_id>/<tag_key>', 'value': '<tag_value>'} mapping or a list of such mappings.",
        )),
    }
}

#[cfg(test)]
mod tests {
    use crate::schemas::dbt_column::ColumnProperties;

    /// The error of parsing a column whose `data_governance_tags` is the given YAML.
    fn parse_error(data_governance_tags_yaml: &str) -> String {
        let yaml = format!("name: email\ndata_governance_tags:{data_governance_tags_yaml}\n");
        dbt_yaml::from_str::<ColumnProperties>(&yaml)
            .expect_err("data_governance_tags should be rejected")
            .to_string()
    }

    #[test]
    fn data_governance_tags_rejects_scalars() {
        for scalar in [" email", " 123", " true"] {
            let error = parse_error(scalar);
            assert!(
                error.contains("expected a {'key':"),
                "unexpected error for {scalar:?}: {error}"
            );
        }
    }

    #[test]
    fn data_governance_tags_rejects_malformed_entries() {
        for entry in [
            "\n  - my-project/data_class",
            "\n  my-project/data_class: email",
            "\n  key: my-project/data_class",
            "\n  value: email",
            "\n  key: my-project/data_class\n  value: email\n  extra: nope",
            "\n  - key: my-project/data_class",
        ] {
            let error = parse_error(entry);
            assert!(
                error.contains("expected a mapping with exact keys 'key' and 'value'"),
                "unexpected error for {entry:?}: {error}"
            );
        }
    }

    #[test]
    fn data_governance_tags_rejects_non_string_key_and_value() {
        let key_error = parse_error("\n  key: 123\n  value: email");
        assert!(
            key_error.contains("expected string in '<parent_id>/<tag_key>' format"),
            "unexpected error: {key_error}"
        );

        let value_error = parse_error("\n  key: my-project/data_class\n  value: 42");
        assert!(
            value_error.contains("expected a non-empty tag value short name string"),
            "unexpected error: {value_error}"
        );
    }

    #[test]
    fn data_governance_tags_rejects_duplicate_keys() {
        let error = parse_error(
            "\n  - key: my-project/data_class\n    value: email\n  - key: my-project/data_class\n    value: ssn",
        );
        assert!(
            error.contains("Duplicate `data_governance_tags` key 'my-project/data_class'"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn data_governance_tags_rejects_invalid_key_or_value_format() {
        for (key, value, expected) in [
            ("my-project", "email", "expected '<parent_id>/<tag_key>'"),
            ("a/b/c", "email", "expected '<parent_id>/<tag_key>'"),
            ("/key", "email", "expected '<parent_id>/<tag_key>'"),
            ("proj/", "email", "expected '<parent_id>/<tag_key>'"),
            ("my proj/key", "email", "with no whitespace"),
            ("my\u{00a0}proj/key", "email", "with no whitespace"),
            ("my-project/key", "", "non-empty tag value short name"),
            ("my-project/key", "   ", "non-empty tag value short name"),
            (
                "my-project/key",
                " email ",
                "leading or trailing whitespace",
            ),
            ("my-project/key", "pii/email", "leaf tag value short name"),
        ] {
            let error = parse_error(&format!("\n  key: '{key}'\n  value: '{value}'"));
            assert!(
                error.contains(expected),
                "case ({key:?}, {value:?}) gave unexpected error: {error}"
            );
        }
    }
}
