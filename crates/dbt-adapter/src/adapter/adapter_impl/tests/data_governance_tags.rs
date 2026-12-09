//! `render_raw_columns_constraints` with BigQuery column-level `data_governance_tags`.

use super::*;
use dbt_schemas::schemas::data_governance_tags::DataGovernanceTag;
use dbt_schemas::schemas::serde::StringOrMap;

const POLICY_TAG: &str = "projects/p/locations/us/taxonomies/1/policyTags/2";

fn column(name: &str, data_type: &str) -> DbtColumn {
    DbtColumn {
        name: name.to_string(),
        data_type: Some(data_type.to_string()),
        ..Default::default()
    }
}

fn tagged(name: &str, data_type: &str, tags: &[(&str, &str)]) -> DbtColumn {
    let tags = tags
        .iter()
        .map(|(key, value)| DataGovernanceTag {
            key: key.to_string(),
            value: value.to_string(),
        })
        .collect();
    DbtColumn {
        data_governance_tags: Some(tags),
        ..column(name, data_type)
    }
}

fn with_constraints(column: DbtColumn, constraints: Vec<Constraint>) -> DbtColumn {
    DbtColumn {
        constraints,
        ..column
    }
}

fn with_policy_tags(column: DbtColumn, policy_tags: Vec<StringOrMap>) -> DbtColumn {
    DbtColumn {
        policy_tags: Some(policy_tags),
        ..column
    }
}

fn quoted(column: DbtColumn) -> DbtColumn {
    DbtColumn {
        quote: Some(true),
        ..column
    }
}

fn not_null() -> Constraint {
    Constraint {
        type_: ConstraintType::NotNull,
        ..Default::default()
    }
}

fn custom(expression: &str) -> Constraint {
    Constraint {
        type_: ConstraintType::Custom,
        expression: Some(expression.to_string()),
        ..Default::default()
    }
}

fn render(columns: Vec<DbtColumn>) -> AdapterResult<Vec<String>> {
    let columns = columns
        .into_iter()
        .map(|column| (column.name.clone(), column))
        .collect();
    AdapterImpl::new(engine(Bigquery), None).render_raw_columns_constraints(columns)
}

fn render_error(columns: Vec<DbtColumn>) -> String {
    render(columns)
        .expect_err("rendering should fail")
        .message()
        .to_string()
}

/// Tags render after constraints, and inside STRUCTs and ARRAY<STRUCT>s for nested leaves.
#[test]
fn render_raw_columns_constraints_renders_tags_after_constraints_and_inside_nested_types() {
    // Blank and mapping-valued policy tags are not policy tags, so they do not conflict.
    let email = with_policy_tags(
        with_constraints(
            tagged("email", "string", &[("p/data_class", "email")]),
            vec![not_null()],
        ),
        vec![
            StringOrMap::StringValue("   ".to_string()),
            StringOrMap::MapValue(HashMap::from([(
                "masking_policy".to_string(),
                YmlValue::string("pii_mask".to_string()),
            )])),
        ],
    );
    // An explicit empty tag list beside a policy tag renders no tags.
    let phone = with_policy_tags(
        tagged("phone", "string", &[]),
        vec![StringOrMap::StringValue(POLICY_TAG.to_string())],
    );
    let columns = vec![
        column("id", "int64"),
        email,
        phone,
        column("address", "struct"),
        column("address.city", "string"),
        tagged(
            "address.email",
            "string",
            &[("123/data_class", "email"), ("p/q\"k", "b\\v\nc\rd")],
        ),
        column("events", "array"),
        tagged("events.actor_email", "string", &[("p/data_class", "email")]),
    ];

    assert_eq!(
        render(columns).unwrap(),
        vec![
            r#"id int64"#,
            r#"email string not null options(data_governance_tags=[("p/data_class", "email")])"#,
            r#"phone string"#,
            r#"address struct<city string, email string options(data_governance_tags=[("123/data_class", "email"), ("p/q\"k", "b\\v\nc\rd")])>"#,
            r#"events array<struct<actor_email string options(data_governance_tags=[("p/data_class", "email")])>>"#,
        ]
    );
}

#[test]
fn render_raw_columns_constraints_rejects_tags_on_record_and_struct_columns() {
    for (name, data_type) in [
        ("address", "struct"),
        ("rec", "RECORD"),
        ("arr_struct", "ARRAY<STRUCT<a STRING>>"),
    ] {
        let error = render_error(vec![tagged(name, data_type, &[("p/data_class", "email")])]);
        assert!(
            error.contains("RECORD/STRUCT"),
            "expected RECORD/STRUCT error for ({name}, {data_type}), got: {error}"
        );
    }

    // A column that is the parent of a dotted column is a STRUCT whatever type it declares.
    let error = render_error(vec![
        tagged("events", "array", &[("p/data_class", "email")]),
        column("events.actor_email", "string"),
    ]);
    assert!(
        error.contains("RECORD/STRUCT"),
        "expected RECORD/STRUCT error for parent prefix, got: {error}"
    );
}

#[test]
fn render_raw_columns_constraints_rejects_tags_beside_policy_tags() {
    let conflicting = with_policy_tags(
        tagged("address.email", "string", &[("p/data_class", "email")]),
        vec![StringOrMap::StringValue(POLICY_TAG.to_string())],
    );

    let error = render_error(vec![column("address", "struct"), conflicting]);
    assert!(
        error.contains("cannot specify both `policy_tags` and `data_governance_tags`"),
        "unexpected conflict error: {error}"
    );
}

/// A custom `OPTIONS(...)` constraint and the tags merge into a single `OPTIONS(...)` clause,
/// without false-matching `options(...)` or `data_governance_tags=` inside string literals.
#[test]
fn render_raw_columns_constraints_merges_tags_into_custom_options() {
    let columns = vec![
        with_constraints(
            tagged("email", "STRING", &[("p/data_class", "email")]),
            vec![
                not_null(),
                custom(r#"OPTIONS(description="Customer (primary) email")"#),
            ],
        ),
        with_constraints(
            tagged("note", "STRING", &[("p/data_class", "public")]),
            vec![custom(
                r#"OPTIONS(description="mentions data_governance_tags=foo",)"#,
            )],
        ),
        with_constraints(
            tagged("empty_opt", "STRING", &[("p/data_class", "public")]),
            vec![custom("OPTIONS()")],
        ),
        with_constraints(
            tagged("literal_default", "STRING", &[("p/data_class", "public")]),
            vec![custom(r#"DEFAULT "options(fake)""#), not_null()],
        ),
    ];

    assert_eq!(
        render(columns).unwrap(),
        vec![
            r#"email STRING not null OPTIONS(description="Customer (primary) email", data_governance_tags=[("p/data_class", "email")])"#,
            r#"note STRING OPTIONS(description="mentions data_governance_tags=foo", data_governance_tags=[("p/data_class", "public")])"#,
            r#"empty_opt STRING OPTIONS(data_governance_tags=[("p/data_class", "public")])"#,
            r#"literal_default STRING DEFAULT "options(fake)" not null options(data_governance_tags=[("p/data_class", "public")])"#,
        ]
    );
}

/// Uppercase ARRAY / STRUCT parents nest their fields, a nested custom `OPTIONS(...)` takes
/// the tags, and `quote: true` quotes reserved keywords at the top level and in nested fields.
#[test]
fn render_raw_columns_constraints_merges_tags_in_nested_fields_and_quotes_keywords() {
    let columns = vec![
        column("events", "ARRAY"),
        with_constraints(
            tagged("events.actor_email", "STRING", &[("p/data_class", "email")]),
            vec![custom(r#"OPTIONS(description="nested")"#)],
        ),
        quoted(column("select", "STRUCT")),
        quoted(tagged("select.order", "STRING", &[("p/data_class", "ssn")])),
        column("select.items", "ARRAY"),
        quoted(tagged(
            "select.items.group",
            "STRING",
            &[("p/data_class", "email")],
        )),
    ];

    assert_eq!(
        render(columns).unwrap(),
        vec![
            r#"events array<struct<actor_email STRING OPTIONS(description="nested", data_governance_tags=[("p/data_class", "email")])>>"#,
            r#"`select` struct<`order` STRING options(data_governance_tags=[("p/data_class", "ssn")]), items array<struct<`group` STRING options(data_governance_tags=[("p/data_class", "email")])>>>"#,
        ]
    );
}

#[test]
fn render_raw_columns_constraints_rejects_tags_duplicated_in_custom_options() {
    let error = render_error(vec![with_constraints(
        tagged("email", "STRING", &[("p/data_class", "email")]),
        vec![custom(
            r#"OPTIONS(data_governance_tags=[("p/data_class", "old")])"#,
        )],
    )]);

    assert!(
        error.contains("both in a custom `OPTIONS(...)` constraint and via `data_governance_tags`"),
        "unexpected error: {error}"
    );
}

/// ARRAY<STRUCT> / ARRAY<RECORD> parents, mixed-case paths and 3-level multi-field structs.
#[test]
fn render_raw_columns_constraints_nests_tags_under_array_struct_and_mixed_case_paths() {
    let columns = vec![
        column("events", "ARRAY<STRUCT>"),
        tagged("EVENTS.actor.email", "STRING", &[("p/data_class", "email")]),
        with_constraints(
            tagged("events.Actor.ssn", "STRING", &[("p/data_class", "ssn")]),
            vec![not_null()],
        ),
        tagged(
            "profile.contact.phone",
            "STRING",
            &[("p/data_class", "phone")],
        ),
        quoted(with_constraints(
            column("Profile", "STRUCT"),
            vec![not_null()],
        )),
        column("profile.items", "ARRAY<RECORD>"),
        tagged(
            "profile.items.buyer.email",
            "STRING",
            &[("p/data_class", "email")],
        ),
    ];

    assert_eq!(
        render(columns).unwrap(),
        vec![
            r#"events array<struct<actor struct<email STRING options(data_governance_tags=[("p/data_class", "email")]), ssn STRING not null options(data_governance_tags=[("p/data_class", "ssn")])>>>"#,
            r#"`Profile` struct<contact struct<phone STRING options(data_governance_tags=[("p/data_class", "phone")])>, items array<struct<buyer struct<email STRING options(data_governance_tags=[("p/data_class", "email")])>>>> not null"#,
        ]
    );
}
