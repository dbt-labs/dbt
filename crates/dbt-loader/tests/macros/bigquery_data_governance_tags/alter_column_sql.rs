//! `bigquery__get_alter_column_data_governance_tags_sql`: the `ALTER TABLE` statement that sets
//! the tags of top-level columns, and the checks that run before it.

use super::*;

fn render_alter_sql(column_dict: Value) -> FsResult<String> {
    let harness = build_harness();
    quote_with_backticks(&harness);
    let ctx = BTreeMap::from([
        (
            "relation".to_string(),
            customers_relation(&harness, RelationType::Table),
        ),
        ("column_dict".to_string(), column_dict),
    ]);
    harness.render(
        "{{ bigquery__get_alter_column_data_governance_tags_sql(relation, column_dict) }}",
        ctx,
    )
}

fn render_alter_sql_error(column_dict: Value) -> String {
    render_alter_sql(column_dict)
        .expect_err("rendering should fail")
        .to_string()
}

fn string_column(tags: Value) -> Value {
    column([
        ("data_type", Value::from("STRING")),
        ("data_governance_tags", tags),
    ])
}

fn with_policy_tags(policy_tags: Value) -> Value {
    column([
        ("policy_tags", policy_tags),
        ("data_governance_tags", tag_list(&[(DATA_CLASS, "email")])),
    ])
}

#[test]
fn data_governance_tags_empty_when_no_column_declares_tags() {
    let plain = column([("description", Value::from("plain column"))]);
    let rendered = render_alter_sql(columns([("id", plain)]))
        .expect("columns without data_governance_tags should render empty SQL");
    assert!(rendered.trim().is_empty(), "got unexpected SQL: {rendered}");
}

#[test]
fn data_governance_tags_alter_batches_multiple_columns_and_skips_untagged() {
    // Exercise both single-dict `{key, value}` and canonical list `[{key, value}]` forms.
    let single_dict =
        Value::from_serialize(BTreeMap::from([("key", DATA_CLASS), ("value", "email")]));
    let email = string_column(single_dict);
    let ssn = string_column(tag_list(&[("94408448616/data_class", "ssn")]));
    let plain = column([("description", Value::from("untagged column"))]);

    let rendered = render_alter_sql(columns([("email", email), ("name", plain), ("ssn", ssn)]))
        .expect("governance tag SQL should render");

    let sql = rendered.trim();
    assert!(
        sql.starts_with("alter table "),
        "expected a single ALTER TABLE statement, got: {sql}"
    );
    assert!(
        sql.contains(
            "alter column `email` set options (data_governance_tags=[(\"my-project/data_class\", \"email\")])"
        ),
        "missing email clause, got: {sql}"
    );
    assert!(
        sql.contains(
            "alter column `ssn` set options (data_governance_tags=[(\"94408448616/data_class\", \"ssn\")])"
        ),
        "missing ssn clause, got: {sql}"
    );
    assert!(
        !sql.contains("`name`"),
        "untagged column must not appear in ALTER TABLE, got: {sql}"
    );
}

#[test]
fn data_governance_tags_empty_list_or_map_clears_column_tags() {
    for empty in [tag_list(&[]), empty_tag_map()] {
        let cleared = column([("data_governance_tags", empty)]);
        let rendered = render_alter_sql(columns([("email", cleared)]))
            .expect("empty list or mapping should emit clear clause");
        assert!(
            rendered
                .trim()
                .contains("alter column `email` set options (data_governance_tags=[])"),
            "expected empty tuple array, got: {rendered}"
        );
    }
}

#[test]
fn data_governance_tags_escapes_string_literals() {
    // Interior newline/CR: surrounding whitespace is rejected at parse time.
    let email = tagged(&[(DATA_CLASS, "say \"hi\"\\\nline2\rline3")]);
    let rendered =
        render_alter_sql(columns([("email", email)])).expect("escaped tag value should render");
    assert!(
        rendered.contains(r#"("my-project/data_class", "say \"hi\"\\\nline2\rline3")"#),
        "unexpected escaping in SQL: {rendered}"
    );
}

#[test]
fn data_governance_tags_rejects_struct_parent() {
    for data_type in ["STRUCT<email STRING>", "ARRAY<STRUCT <email STRING>>"] {
        let struct_column = column([
            ("data_type", Value::from(data_type)),
            ("data_governance_tags", tag_list(&[(DATA_CLASS, "pii")])),
        ]);
        let error = render_alter_sql_error(columns([("profile", struct_column)]));
        assert!(
            error.contains("RECORD/STRUCT"),
            "unexpected error for data type {data_type}: {error}"
        );
    }
}

#[test]
fn data_governance_tags_skips_nested_dotted_path() {
    let nested = string_column(tag_list(&[(DATA_CLASS, "email")]));
    let rendered = render_alter_sql(columns([("profile.email", nested)]))
        .expect("nested dotted field path is left to CREATE TABLE");
    assert!(rendered.trim().is_empty(), "got unexpected SQL: {rendered}");
}

/// ALTER COLUMN skips dotted paths, but a conflict with `policy_tags` on a nested field still
/// fails upfront.
#[test]
fn data_governance_tags_rejects_policy_tags_on_nested_dotted_path() {
    let nested = with_policy_tags(Value::from_serialize(vec![POLICY_TAG]));
    let error = render_alter_sql_error(columns([("profile.email", nested)]));
    assert!(
        error.contains("cannot specify both `policy_tags` and `data_governance_tags`"),
        "unexpected error: {error}"
    );
}

#[test]
fn data_governance_tags_rejects_mutual_exclusivity_with_policy_tags() {
    let email = with_policy_tags(Value::from_serialize(vec![POLICY_TAG]));
    let error = render_alter_sql_error(columns([("email", email)]));
    assert!(
        error.contains("cannot specify both `policy_tags` and `data_governance_tags`"),
        "unexpected error: {error}"
    );
}

/// Mapping-valued `policy_tags`, which are not BigQuery policy tags, must not conflict, either
/// as list entries or as a bare mapping.
#[test]
fn data_governance_tags_allows_mapping_valued_policy_tags() {
    let masking_policy = BTreeMap::from([("masking_policy", "mask_email")]);
    for policy_tags in [
        Value::from_serialize(vec![masking_policy.clone()]),
        Value::from_serialize(masking_policy),
    ] {
        let rendered = render_alter_sql(columns([("email", with_policy_tags(policy_tags))]))
            .expect("mapping-valued policy_tags must be ignored");
        assert!(rendered.contains(r#"("my-project/data_class", "email")"#));
    }
}

#[test]
fn data_governance_tags_forwards_multi_entry_list_without_truncation() {
    let email = tagged(&[(DATA_CLASS, "email"), ("my-project/domain", "marketing")]);
    let rendered = render_alter_sql(columns([("email", email)]))
        .expect("multi-entry tag list must forward all entries");
    assert!(rendered.contains(r#"("my-project/data_class", "email")"#));
    assert!(rendered.contains(r#"("my-project/domain", "marketing")"#));
}

/// Key/value format, entry shape and duplicates are validated at parse time (dbt-schemas). The
/// macro still rejects a scalar value.
#[test]
fn data_governance_tags_rejects_scalar_value() {
    let scalar = column([("data_governance_tags", Value::from(DATA_CLASS))]);
    let error = render_alter_sql_error(columns([("email", scalar)]));
    assert!(
        error.contains("expected a {'key':"),
        "unexpected error: {error}"
    );
}
