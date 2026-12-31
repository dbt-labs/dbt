use std::collections::BTreeMap;
use std::sync::Arc;

use dbt_adapter::relation::RelationObject;
use dbt_adapter_core::AdapterType;
use dbt_jinja_utils::mock_object::MockJinjaObject;
use dbt_schemas_core::dbt_types::RelationType;
use minijinja::Value;
use minijinja::value::Kwargs;

use crate::macro_test_harness::MacroTestHarness;

/// `cluster` mirrors the profile key; the adapter hands it back double-quoted.
fn build_harness(cluster: Option<&'static str>) -> MacroTestHarness {
    let harness = MacroTestHarness::for_adapter(AdapterType::ClickHouse)
        .load_all_macros()
        .with_stub_functions()
        .build()
        .expect("harness should build");
    harness.mock().on("get_clickhouse_cluster_name", move |_| {
        Ok(match cluster {
            Some(cluster) => Value::from(format!("\"{cluster}\"")),
            None => Value::from(()),
        })
    });
    harness
        .mock()
        .on("should_on_cluster", |_| Ok(Value::from(true)));
    harness
}

fn normalize(rendered: &str) -> String {
    rendered.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn relation_value(harness: &MacroTestHarness, schema: &str, identifier: &str) -> Value {
    let relation = harness.relation("my_db", schema, identifier, Some(RelationType::Table));
    RelationObject::new(relation).into_value()
}

/// A `config` whose `get` answers `materialized`/`engine` and otherwise returns the
/// caller's default (positional or `default=`).
fn config_value(materialized: &'static str, engine: Option<&'static str>) -> Value {
    let mock = Arc::new(MockJinjaObject::new());
    mock.on("get", move |args| {
        let key = args.first().and_then(|v| v.as_str()).unwrap_or("");
        let default = args
            .iter()
            .skip(1)
            .find_map(|v| match Kwargs::try_from(v.clone()) {
                Ok(kwargs) => kwargs.get::<Value>("default").ok(),
                Err(_) => Some(v.clone()),
            })
            .unwrap_or(Value::UNDEFINED);
        Ok(match (key, engine) {
            ("materialized", _) => Value::from(materialized),
            ("engine", Some(engine)) => Value::from(engine),
            _ => default,
        })
    });
    Value::from_dyn_object(mock)
}

mod grants {
    use super::*;

    #[test]
    fn show_grant_sql_reads_system_grants_for_the_relation() {
        let harness = build_harness(None);
        let ctx = BTreeMap::from([(
            "relation".to_string(),
            relation_value(&harness, "my_schema", "my_model"),
        )]);

        let rendered = harness
            .render("{{ clickhouse__get_show_grant_sql(relation) }}", ctx)
            .expect("render should succeed");

        assert_eq!(
            normalize(&rendered),
            "SELECT toString(access_type) as privilege_type, COALESCE(user_name, role_name) as grantee \
             from system.grants where table = 'my_model' AND database = 'my_schema'"
        );
    }

    #[test]
    fn grant_and_revoke_sql_target_the_rendered_relation() {
        let harness = build_harness(None);
        let ctx = BTreeMap::from([(
            "relation".to_string(),
            relation_value(&harness, "my_schema", "my_model"),
        )]);
        let relation = harness
            .render("{{ relation }}", ctx.clone())
            .expect("render should succeed");

        let grant = harness
            .render(
                "{{ clickhouse__get_grant_sql(relation, 'select', ['alice', 'bob']) }}",
                ctx.clone(),
            )
            .expect("render should succeed");
        assert_eq!(
            normalize(&grant),
            format!("grant select on {relation} to alice, bob")
        );

        let revoke = harness
            .render(
                "{{ clickhouse__get_revoke_sql(relation, 'insert', ['alice']) }}",
                ctx,
            )
            .expect("render should succeed");
        assert_eq!(
            normalize(&revoke),
            format!("revoke insert on {relation} from alice")
        );
    }

    #[test]
    fn grant_and_revoke_sql_place_on_cluster_before_the_privilege() {
        let harness = build_harness(Some("test_shard"));
        let ctx = BTreeMap::from([(
            "relation".to_string(),
            relation_value(&harness, "my_schema", "my_model"),
        )]);
        let relation = harness
            .render("{{ relation }}", ctx.clone())
            .expect("render should succeed");

        let grant = harness
            .render(
                "{{ clickhouse__get_grant_sql(relation, 'select', ['alice']) }}",
                ctx.clone(),
            )
            .expect("render should succeed");
        assert_eq!(
            normalize(&grant),
            format!("grant ON CLUSTER \"test_shard\" select on {relation} to alice")
        );

        let revoke = harness
            .render(
                "{{ clickhouse__get_revoke_sql(relation, 'select', ['alice']) }}",
                ctx,
            )
            .expect("render should succeed");
        assert_eq!(
            normalize(&revoke),
            format!("revoke ON CLUSTER \"test_shard\" select on {relation} from alice")
        );
    }
}

mod clone {
    use super::*;

    fn can_clone_table(materialized: &'static str, engine: Option<&'static str>) -> String {
        let harness = build_harness(None);
        let ctx = BTreeMap::from([("config".to_string(), config_value(materialized, engine))]);
        harness
            .render("{{ clickhouse__can_clone_table() }}", ctx)
            .expect("render should succeed")
            .trim()
            .to_string()
    }

    #[test]
    fn can_clone_table_for_mergetree_family_engines() {
        assert_eq!(can_clone_table("table", None), "True");
        assert_eq!(can_clone_table("table", Some("MergeTree()")), "True");
        assert_eq!(
            can_clone_table("incremental", Some("ReplacingMergeTree(ver)")),
            "True"
        );
    }

    #[test]
    fn cannot_clone_table_for_other_engines() {
        assert_eq!(can_clone_table("table", Some("Memory")), "False");
        assert_eq!(can_clone_table("table", Some("Log")), "False");
    }

    #[test]
    fn cannot_clone_distributed_materializations() {
        assert_eq!(can_clone_table("distributed_table", None), "False");
        assert_eq!(
            can_clone_table("distributed_incremental", Some("MergeTree()")),
            "False"
        );
    }

    #[test]
    fn create_or_replace_clone_uses_clone_as() {
        let harness = build_harness(None);
        let ctx = BTreeMap::from([
            (
                "this_relation".to_string(),
                relation_value(&harness, "dev_schema", "orders"),
            ),
            (
                "defer_relation".to_string(),
                relation_value(&harness, "prod_schema", "orders"),
            ),
        ]);
        let this_relation = harness
            .render("{{ this_relation }}", ctx.clone())
            .expect("render should succeed");
        let defer_relation = harness
            .render("{{ defer_relation }}", ctx.clone())
            .expect("render should succeed");

        let rendered = harness
            .render(
                "{{ clickhouse__create_or_replace_clone(this_relation, defer_relation) }}",
                ctx,
            )
            .expect("render should succeed");

        assert_eq!(
            normalize(&rendered),
            format!("CREATE OR REPLACE TABLE {this_relation} CLONE AS {defer_relation}")
        );
    }

    #[test]
    fn create_or_replace_clone_places_on_cluster_before_clone_as() {
        let harness = build_harness(Some("test_shard"));
        let ctx = BTreeMap::from([
            (
                "this_relation".to_string(),
                relation_value(&harness, "dev_schema", "orders"),
            ),
            (
                "defer_relation".to_string(),
                relation_value(&harness, "prod_schema", "orders"),
            ),
        ]);
        let this_relation = harness
            .render("{{ this_relation }}", ctx.clone())
            .expect("render should succeed");
        let defer_relation = harness
            .render("{{ defer_relation }}", ctx.clone())
            .expect("render should succeed");

        let rendered = harness
            .render(
                "{{ clickhouse__create_or_replace_clone(this_relation, defer_relation) }}",
                ctx,
            )
            .expect("render should succeed");

        assert_eq!(
            normalize(&rendered),
            format!(
                "CREATE OR REPLACE TABLE {this_relation} ON CLUSTER \"test_shard\" CLONE AS {defer_relation}"
            )
        );
    }
}

mod get_columns_in_query {
    use super::*;

    fn render_column_names(columns: Vec<&'static str>) -> (MacroTestHarness, String) {
        let harness = build_harness(None);
        harness.mock().on("get_column_schema_from_query", move |_| {
            Ok(Value::from_serialize(
                columns
                    .iter()
                    .map(|name| BTreeMap::from([("name", *name)]))
                    .collect::<Vec<_>>(),
            ))
        });
        let rendered = harness
            .render(
                "{{ clickhouse__get_columns_in_query('select * from src -- trailing') | join('|') }}",
                BTreeMap::<String, Value>::new(),
            )
            .expect("render should succeed");
        (harness, rendered)
    }

    /// Names come back in schema order, one per top-level column: a `Tuple` stays
    /// whole and a flattened `Nested` keeps its dotted names.
    #[test]
    fn returns_schema_column_names_in_order() {
        let (harness, rendered) = render_column_names(vec!["id", "payload", "n.a", "n.b"]);

        assert_eq!(rendered.trim(), "id|payload|n.a|n.b");
        let calls = harness.mock().observed_calls();
        let sqls: Vec<_> = calls
            .to("get_column_schema_from_query")
            .map(|call| call.args[0].to_string())
            .collect();
        assert_eq!(sqls, ["select * from src -- trailing"]);
    }

    #[test]
    fn returns_an_empty_list_when_the_query_has_no_columns() {
        let (_harness, rendered) = render_column_names(vec![]);

        assert_eq!(rendered.trim(), "");
    }
}

mod aggregated_test {
    use super::*;

    /// A bare `failures` would resolve to the select alias on ClickHouse and nest the
    /// aggregate (ILLEGAL_AGGREGATION), so every reference is qualified.
    #[test]
    fn aggregated_test_sql_qualifies_the_failures_column() {
        let harness = build_harness(None);

        let rendered = harness
            .render(
                "{{ clickhouse__get_aggregated_test_sql('select 1') }}",
                BTreeMap::<String, Value>::new(),
            )
            .expect("render should succeed");

        assert_eq!(
            normalize(&rendered),
            "with aggregated_data as ( select 1 ) \
             select column_name, \
             sum(aggregated_data.failures) as failures, \
             sum(aggregated_data.failures) > 0 as should_warn, \
             sum(aggregated_data.failures) > 0 as should_error \
             from aggregated_data group by column_name order by column_name"
        );
    }
}

/// ClickHouse `DateTime` arrives as Arrow `UInt32`, which the freshness check rejects,
/// so both result columns must be `DateTime64` (dbt-labs/dbt#16714).
mod freshness {
    use super::*;
    use crate::macro_test_harness::executed_sql;

    fn executed(template: &str) -> (String, String) {
        let harness = build_harness(None);
        let ctx = BTreeMap::from([
            (
                "relation".to_string(),
                relation_value(&harness, "my_schema", "my_source"),
            ),
            ("execute".to_string(), Value::from(true)),
        ]);
        let relation = harness
            .render("{{ relation }}", ctx.clone())
            .expect("render should succeed");
        harness
            .render(template, ctx)
            .expect("render should succeed");
        let sql = executed_sql(harness.mock());
        assert_eq!(sql.len(), 1, "{sql:?}");
        (relation, normalize(&sql[0]))
    }

    #[test]
    fn field_freshness_casts_both_columns() {
        let (relation, sql) =
            executed("{{ clickhouse__collect_freshness(relation, 'loaded_at', none) }}");

        assert_eq!(
            sql,
            format!(
                "select toDateTime64(max(loaded_at), 6) as max_loaded_at, \
                 toDateTime64(now(), 0) as snapshotted_at from {relation}"
            )
        );
    }

    #[test]
    fn field_freshness_applies_the_filter() {
        let (relation, sql) =
            executed("{{ clickhouse__collect_freshness(relation, 'loaded_at', 'id = 1') }}");

        assert_eq!(
            sql,
            format!(
                "select toDateTime64(max(loaded_at), 6) as max_loaded_at, \
                 toDateTime64(now(), 0) as snapshotted_at from {relation} where id = 1"
            )
        );
    }

    #[test]
    fn custom_query_freshness_casts_both_columns() {
        let (_relation, sql) = executed(
            "{{ clickhouse__collect_freshness_custom_sql(relation, 'select max(ts) from src') }}",
        );

        assert_eq!(
            sql,
            "with source_query as ( select max(ts) from src ) \
             select toDateTime64((select * from source_query), 6) as max_loaded_at, \
             toDateTime64(now(), 0) as snapshotted_at"
        );
    }
}

mod persist_docs {
    use super::*;
    use crate::macro_test_harness::executed_sql;

    /// A documented column the relation lacks is warned about once and skipped, and
    /// every comment is escaped as a single-quoted string literal so `;` and `'`
    /// survive inside the single ALTER without dollar-quoting.
    #[test]
    fn warns_about_missing_columns_and_escapes_comments() {
        let exceptions = Arc::new(MockJinjaObject::new());
        exceptions.on("warn", |_| Ok(Value::UNDEFINED));
        let harness = MacroTestHarness::for_adapter(AdapterType::ClickHouse)
            .load_all_macros()
            .with_stub_functions()
            .with_global("exceptions", Value::from_dyn_object(exceptions.clone()))
            .build()
            .expect("harness should build");
        harness
            .mock()
            .on("get_clickhouse_cluster_name", |_| Ok(Value::from(())));
        harness.mock().on("get_columns_in_relation", |_| {
            Ok(Value::from(vec![Value::from_serialize(BTreeMap::from([
                ("name", "id"),
            ]))]))
        });
        let config = Arc::new(MockJinjaObject::new());
        config.on("persist_relation_docs", |_| Ok(Value::from(true)));
        config.on("persist_column_docs", |_| Ok(Value::from(true)));
        let model = Value::from_serialize(BTreeMap::from([
            (
                "description",
                Value::from("Table description; with 'quotes' and \"doubles\""),
            ),
            (
                "columns",
                Value::from_serialize(BTreeMap::from([
                    (
                        "id",
                        BTreeMap::from([("description", "id description; semicolon")]),
                    ),
                    (
                        "missing",
                        BTreeMap::from([("description", "documented but absent")]),
                    ),
                ])),
            ),
        ]));
        let ctx = BTreeMap::from([
            (
                "relation".to_string(),
                relation_value(&harness, "my_schema", "my_model"),
            ),
            ("model".to_string(), model),
            ("config".to_string(), Value::from_dyn_object(config)),
            ("execute".to_string(), Value::from(true)),
        ]);
        let relation = harness
            .render("{{ relation }}", ctx.clone())
            .expect("render should succeed");

        harness
            .render(
                "{{ clickhouse__persist_docs(relation, model, true, true) }}",
                ctx,
            )
            .expect("render should succeed");

        let sql = executed_sql(harness.mock());
        assert_eq!(sql.len(), 1, "{sql:?}");
        assert_eq!(
            normalize(&sql[0]),
            format!(
                "alter table {relation} modify comment \
                 'Table description; with ''quotes'' and \"doubles\"', \
                 comment column `id` 'id description; semicolon'"
            )
        );
        let calls = exceptions.observed_calls();
        let warnings: Vec<_> = calls.to("warn").collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let message = warnings[0].args[0].to_string();
        assert!(
            message.contains("not present in the database: missing"),
            "{message}"
        );
    }

    #[test]
    fn escapes_plain_relation_and_apostrophe_column_descriptions() {
        let harness = build_harness(None);
        harness.mock().on("get_columns_in_relation", |_| {
            Ok(Value::from(vec![Value::from_serialize(BTreeMap::from([
                ("name", "viewer_id"),
            ]))]))
        });
        let config = Arc::new(MockJinjaObject::new());
        config.on("persist_relation_docs", |_| Ok(Value::from(true)));
        config.on("persist_column_docs", |_| Ok(Value::from(true)));
        let model = Value::from_serialize(BTreeMap::from([
            ("description", Value::from("One row per delivered copy")),
            (
                "columns",
                Value::from_serialize(BTreeMap::from([(
                    "viewer_id",
                    BTreeMap::from([(
                        "description",
                        "Segment's user_id on the event; path C:\\tmp\\",
                    )]),
                )])),
            ),
        ]));
        let ctx = BTreeMap::from([
            (
                "relation".to_string(),
                relation_value(&harness, "my_schema", "my_model"),
            ),
            ("model".to_string(), model),
            ("config".to_string(), Value::from_dyn_object(config)),
            ("execute".to_string(), Value::from(true)),
        ]);
        let relation = harness
            .render("{{ relation }}", ctx.clone())
            .expect("render should succeed");

        harness
            .render(
                "{{ clickhouse__persist_docs(relation, model, true, true) }}",
                ctx,
            )
            .expect("render should succeed");

        let sql = executed_sql(harness.mock());
        assert_eq!(sql.len(), 1, "{sql:?}");
        assert_eq!(
            normalize(&sql[0]),
            format!(
                "alter table {relation} modify comment 'One row per delivered copy', \
                 comment column `viewer_id` 'Segment''s user_id on the event; path C:\\\\tmp\\\\'"
            )
        );
    }

    #[test]
    fn escapes_single_comment_helper_macros() {
        let harness = build_harness(None);
        let ctx = BTreeMap::from([
            (
                "relation".to_string(),
                relation_value(&harness, "my_schema", "my_model"),
            ),
            (
                "col_comment".to_string(),
                Value::from("Segment's user_id \\ raw"),
            ),
            (
                "rel_comment".to_string(),
                Value::from("Profile's engagement events"),
            ),
        ]);
        let relation = harness
            .render("{{ relation }}", ctx.clone())
            .expect("render should succeed");

        let col_sql = harness
            .render(
                "{{ one_alter_column_comment(relation, 'viewer_id', col_comment) }}",
                ctx.clone(),
            )
            .expect("render should succeed");
        assert_eq!(
            normalize(&col_sql),
            format!(
                "alter table {relation} comment column `viewer_id` 'Segment''s user_id \\\\ raw'"
            )
        );

        let rel_sql = harness
            .render(
                "{{ clickhouse__alter_relation_comment(relation, rel_comment) }}",
                ctx,
            )
            .expect("render should succeed");
        assert_eq!(
            normalize(&rel_sql),
            format!("alter table {relation} modify comment 'Profile''s engagement events'")
        );
    }

    #[test]
    fn clickhouse_escape_comment_handles_edge_cases() {
        let harness = build_harness(None);
        let cases = [
            ("plain text", "'plain text'"),
            ("'", "''''"),
            ("''", "''''''"),
            (r"a\b", r"'a\\b'"),
            (r"trailing\", r"'trailing\\'"),
            (r"a\'b", r"'a\\''b'"),
            ("line1\nline2", "'line1\nline2'"),
            (
                "$dbt_comment_literal_block$",
                "'$dbt_comment_literal_block$'",
            ),
            ("", "''"),
            ("a; b", "'a; b'"),
        ];

        for (input, expected) in cases {
            let ctx = BTreeMap::from([("comment".to_string(), Value::from(input))]);
            let rendered = harness
                .render("{{ clickhouse_escape_comment(comment) }}", ctx)
                .expect("render should succeed");
            assert_eq!(rendered, expected, "input: {input:?}");
        }
    }

    #[test]
    fn clickhouse_escape_comment_rejects_non_string() {
        let exceptions = Arc::new(MockJinjaObject::new());
        exceptions.on("raise_compiler_error", |args| {
            Err(minijinja::Error::new(
                minijinja::ErrorKind::InvalidOperation,
                args[0].to_string(),
            ))
        });
        let harness = MacroTestHarness::for_adapter(AdapterType::ClickHouse)
            .load_all_macros()
            .with_stub_functions()
            .with_global("exceptions", Value::from_dyn_object(exceptions))
            .build()
            .expect("harness should build");

        let err = harness
            .render(
                "{{ clickhouse_escape_comment(123) }}",
                BTreeMap::<String, Value>::new(),
            )
            .expect_err("non-string comment should raise compiler error");
        assert!(
            err.to_string().contains("cannot escape a non-string: 123"),
            "{err}"
        );
    }
}

mod seed {
    use super::*;

    /// The SQL `clickhouse__load_csv_rows` hands to `add_query` (dbt-clickhouse seed.sql).
    fn load_csv_rows(csv_data: &'static str, query_settings: &'static str) -> Vec<String> {
        let harness = build_harness(None);
        harness
            .mock()
            .on("get_csv_data", move |_| Ok(Value::from(csv_data)));
        harness.mock().on("get_model_query_settings", move |_| {
            Ok(Value::from(query_settings))
        });
        harness
            .mock()
            .on("quote_seed_column", |args| Ok(args[0].clone()));
        harness.mock().on("add_query", |_| Ok(Value::UNDEFINED));
        let ctx = BTreeMap::from([
            (
                "this".to_string(),
                relation_value(&harness, "dev_schema", "my_seed"),
            ),
            (
                "model".to_string(),
                Value::from_serialize(BTreeMap::from([("config", config_value("seed", None))])),
            ),
            (
                "agate_table".to_string(),
                Value::from_serialize(BTreeMap::from([(
                    "column_names",
                    Value::from(vec!["id", "name"]),
                )])),
            ),
        ]);
        let this = harness
            .render("{{ this }}", ctx.clone())
            .expect("render should succeed");
        harness
            .render(
                "{% do clickhouse__load_csv_rows(model, agate_table) %}",
                ctx,
            )
            .expect("render should succeed");

        let calls = harness.mock().observed_calls();
        calls
            .to("add_query")
            .map(|call| {
                let sql = call.args[0].to_string();
                assert!(sql.contains(csv_data), "CSV payload must remain verbatim");
                normalize(&sql).replace(&this, "<this>")
            })
            .collect()
    }

    #[test]
    fn inserts_the_csv_data_in_one_statement() {
        assert_eq!(
            load_csv_rows("1,a; b\n2,it's\n", ""),
            ["insert into <this> (id, name) format CSV 1,a; b 2,it's"]
        );
    }

    #[test]
    fn insert_carries_the_query_settings_before_the_format() {
        assert_eq!(
            load_csv_rows("1,a\n", "SETTINGS max_insert_threads=2"),
            ["insert into <this> (id, name) SETTINGS max_insert_threads=2 format CSV 1,a"]
        );
    }

    #[test]
    fn an_empty_seed_issues_no_insert() {
        assert!(load_csv_rows("", "").is_empty());
    }
}
