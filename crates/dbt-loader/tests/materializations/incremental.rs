use std::collections::BTreeMap;
use std::sync::Arc;

use dbt_adapter::relation::RelationObject;
use dbt_adapter_core::AdapterType;
use dbt_jinja_utils::mock_object::MockJinjaObject;
use dbt_schemas_core::dbt_types::RelationType;
use minijinja::Value;
use minijinja::dispatch_object::DispatchObject;

use crate::macro_test_harness::{
    MacroTestHarness, MacroTestHarnessBuilder, assert_executed_contains, default_mock_config,
    executed_sql,
};

fn incremental_macro_name(adapter_type: AdapterType) -> &'static str {
    match adapter_type {
        AdapterType::Databricks => "materialization_incremental_databricks",
        AdapterType::Bigquery => "materialization_incremental_bigquery",
        AdapterType::DuckDB => "materialization_incremental_duckdb",
        other => panic!("unsupported adapter for incremental materialization test: {other:?}"),
    }
}

fn render_incremental(
    harness: &MacroTestHarness,
    adapter_type: AdapterType,
    ctx: BTreeMap<String, Value>,
) -> dbt_common::FsResult<String> {
    let call = format!("{{{{ {}() }}}}", incremental_macro_name(adapter_type));
    harness.render(&call, ctx)
}

fn incremental_model(alias: &str, sql: &str) -> Value {
    Value::from_serialize(BTreeMap::from([
        ("name", Value::from(alias)),
        ("alias", Value::from(alias)),
        (
            "unique_id",
            Value::from(format!("model.test_project.{alias}")),
        ),
        ("columns", Value::from(BTreeMap::<String, Value>::new())),
        (
            "config",
            Value::from_serialize(BTreeMap::from([(
                "materialized",
                Value::from("incremental"),
            )])),
        ),
        ("language", Value::from("sql")),
        ("compiled_code", Value::from(sql)),
    ]))
}

fn incremental_config_with(strategy: Option<&str>, full_refresh: bool) -> Arc<MockJinjaObject> {
    incremental_config_with_options(strategy, full_refresh, false, true, None, BTreeMap::new())
}

fn incremental_config_with_contract(
    strategy: Option<&str>,
    full_refresh: bool,
    contract_enforced: bool,
) -> Arc<MockJinjaObject> {
    incremental_config_with_options(
        strategy,
        full_refresh,
        contract_enforced,
        true,
        None,
        BTreeMap::new(),
    )
}

fn incremental_config_with_options(
    strategy: Option<&str>,
    full_refresh: bool,
    contract_enforced: bool,
    apply_config_changes: bool,
    use_materialization_v2: Option<bool>,
    values: BTreeMap<&'static str, Value>,
) -> Arc<MockJinjaObject> {
    let mock = default_mock_config();
    mock.set_attr("materialized", Value::from("incremental"));
    let strategy = strategy.map(str::to_owned);
    mock.on("get", move |args| {
        let key = args.first().and_then(|v| v.as_str());
        let default = args.get(1).cloned().unwrap_or(Value::UNDEFINED);
        if let Some(value) = key.and_then(|key| values.get(key)) {
            return Ok(value.clone());
        }
        match key {
            Some("contract") => Ok(Value::from_serialize(BTreeMap::from([(
                "enforced".to_string(),
                Value::from(contract_enforced),
            )]))),
            Some("full_refresh") => Ok(Value::from(full_refresh)),
            Some("incremental_apply_config_changes") => Ok(Value::from(apply_config_changes)),
            Some("incremental_strategy") => Ok(strategy
                .clone()
                .map(Value::from)
                .unwrap_or(Value::UNDEFINED)),
            Some("on_schema_change") => Ok(Value::from("ignore")),
            Some("use_materialization_v2") => {
                Ok(use_materialization_v2.map(Value::from).unwrap_or(default))
            }
            _ => Ok(default),
        }
    });
    mock
}

fn delete_insert_config() -> Arc<MockJinjaObject> {
    let mock = incremental_config();
    mock.on("get", |args| {
        let key = args.first().and_then(|v| v.as_str());
        let default = args.get(1).cloned().unwrap_or(Value::UNDEFINED);
        match key {
            Some("contract") => Ok(Value::from_serialize(BTreeMap::from([(
                "enforced".to_string(),
                Value::from(false),
            )]))),
            Some("full_refresh") => Ok(Value::from(false)),
            Some("incremental_strategy") => Ok(Value::from("delete+insert")),
            Some("incremental_predicates") | Some("predicates") => Ok(Value::from(())),
            Some("unique_key") => Ok(Value::from("id")),
            Some("on_schema_change") => Ok(Value::from("ignore")),
            _ => Ok(default),
        }
    });
    mock.on("require", |args| {
        match args.first().and_then(|v| v.as_str()) {
            Some("unique_key") => Ok(Value::from("id")),
            _ => Ok(Value::UNDEFINED),
        }
    });
    mock
}

fn incremental_config() -> Arc<MockJinjaObject> {
    incremental_config_with(None, false)
}

fn incremental_ctx(harness: &MacroTestHarness) -> BTreeMap<String, Value> {
    incremental_ctx_with_config(harness, incremental_config())
}

fn incremental_ctx_with_config(
    harness: &MacroTestHarness,
    config: Arc<MockJinjaObject>,
) -> BTreeMap<String, Value> {
    harness
        .materialization_context("my_incr", "SELECT id, name FROM source")
        .relation_type(RelationType::Table)
        .config(Value::from_dyn_object(config))
        .with(
            "model",
            incremental_model("my_incr", "SELECT id, name FROM source"),
        )
        .build()
}

mod databricks {
    use super::*;
    const ADAPTER: AdapterType = AdapterType::Databricks;

    fn build_harness() -> MacroTestHarness {
        build_harness_with_materialization_v2(false)
    }

    fn build_harness_with_materialization_v2(enabled: bool) -> MacroTestHarness {
        build_harness_with_behavior_flags([("use_materialization_v2", enabled)])
    }

    fn build_harness_with_behavior_flags(
        flags: impl IntoIterator<Item = (&'static str, bool)>,
    ) -> MacroTestHarness {
        let builder = MacroTestHarness::for_adapter(ADAPTER)
            .load_all_macros()
            .with_stub_functions()
            .with_macro(
                "test_project",
                "apply_constraints",
                "{% macro apply_constraints(relation, constraints) %}{% do adapter.execute('APPLY_CONSTRAINTS_SENTINEL') %}{% endmacro %}",
            )
            .with_behavior_flag("use_catalogs_v2", false)
            .with_behavior_flag("use_managed_iceberg", false);
        let mut harness = flags
            .into_iter()
            .fold(builder, |builder, (name, value)| {
                builder.with_behavior_flag(name, value)
            })
            .build()
            .expect("harness should build");

        harness
            .env_mut()
            .env
            .add_function("var", |_name: Value, default: Option<Value>| {
                Ok(default.unwrap_or(Value::UNDEFINED))
            });

        let mock = harness.mock();
        mock.on("clean_sql", |args| {
            Ok(args.first().cloned().unwrap_or(Value::UNDEFINED))
        });
        mock.on("get_column_tags_from_model", |_| Ok(Value::UNDEFINED));
        mock.on("drop_relation", |_| Ok(Value::UNDEFINED));
        mock.on("commit", |_| Ok(Value::UNDEFINED));
        mock.on("resolve_file_format", |_| Ok(Value::from("delta")));
        mock.on("is_uniform", |_| Ok(Value::from(false)));
        mock.on("has_dbr_capability", |_| Ok(Value::from(false)));
        mock.on("is_cluster", |_| Ok(Value::from(false)));
        mock.on("optimize", |_| Ok(Value::UNDEFINED));
        mock.on("quote", |args| {
            let identifier = args
                .first()
                .and_then(Value::as_str)
                .expect("quote receives an identifier");
            Ok(Value::from(format!("`{identifier}`")))
        });
        mock.on("valid_incremental_strategies", |_| {
            Ok(Value::from(vec![
                Value::from("append"),
                Value::from("merge"),
                Value::from("insert_overwrite"),
                Value::from("replace_where"),
                Value::from("delete+insert"),
            ]))
        });

        let catalog_val = Value::from_serialize(BTreeMap::from([
            ("file_format".to_string(), Value::from("delta")),
            ("table_format".to_string(), Value::from("delta")),
        ]));
        mock.on("build_catalog_relation", move |_| Ok(catalog_val.clone()));

        harness
    }

    fn assert_ordered_delete_insert_statements(sqls: &[String]) {
        let delete_index = sqls
            .iter()
            .position(|sql| sql.to_lowercase().contains("delete from"))
            .expect("DELETE statement");
        let insert_index = sqls
            .iter()
            .position(|sql| sql.to_lowercase().contains("insert into"))
            .expect("INSERT statement");

        assert!(
            delete_index < insert_index,
            "DELETE must execute before INSERT: {sqls:?}"
        );
        assert!(
            sqls[delete_index].contains(".`id` IN (SELECT `id` FROM"),
            "unique key must be quoted in DELETE: {:?}",
            sqls[delete_index]
        );
        assert!(
            sqls[insert_index].contains("select `id`, `name`"),
            "INSERT must select quoted target columns: {:?}",
            sqls[insert_index]
        );
    }

    #[test]
    fn test_skip_empty_source_boundaries() {
        let mut render_failures = Vec::new();
        for (strategy, schema_change, merge_config, language, enabled, should_skip) in [
            ("merge", "ignore", None, "sql", true, true),
            (
                "merge",
                "ignore",
                Some(("merge_with_schema_evolution", "TRUE")),
                "sql",
                true,
                false,
            ),
            (
                "merge",
                "ignore",
                Some(("merge_with_schema_evolution", "false")),
                "sql",
                true,
                true,
            ),
            ("append", "ignore", None, "sql", true, true),
            (
                "append",
                "ignore",
                Some(("merge_with_schema_evolution", "TRUE")),
                "sql",
                true,
                true,
            ),
            ("delete+insert", "ignore", None, "sql", true, true),
            (
                "merge",
                "ignore",
                Some(("not_matched_by_source_action", "delete")),
                "sql",
                true,
                false,
            ),
            (
                "merge",
                "ignore",
                Some(("merge_actions_explicit", " \n\t ")),
                "sql",
                true,
                true,
            ),
            (
                "merge",
                "ignore",
                Some((
                    "merge_actions_explicit",
                    "when not matched by source then delete",
                )),
                "sql",
                true,
                false,
            ),
            ("insert_overwrite", "ignore", None, "sql", true, false),
            ("replace_where", "ignore", None, "sql", true, false),
            ("microbatch", "ignore", None, "sql", true, false),
            ("merge", "fail", None, "sql", true, false),
            ("merge", "append_new_columns", None, "sql", true, false),
            ("merge", "sync_all_columns", None, "sql", true, false),
            ("merge", "ignore", None, "python", true, false),
            ("merge", "ignore", None, "sql", false, false),
        ] {
            let mut harness = build_harness();
            harness
                .env_mut()
                .env
                .add_function("log", |_msg: Value, _kwargs: minijinja::value::Kwargs| {
                    Ok(Value::UNDEFINED)
                });
            let config = default_mock_config();
            config.on("get", move |args| {
                let default = args.get(1).cloned().unwrap_or(Value::UNDEFINED);
                Ok(match args.first().and_then(Value::as_str) {
                    Some("skip_merge_on_empty_source") => Value::from(enabled),
                    Some(key) => merge_config
                        .filter(|(config_key, _)| *config_key == key)
                        .map_or(default, |(_, value)| Value::from(value)),
                    _ => default,
                })
            });
            let relation = RelationObject::new(harness.relation(
                "TEST_DB",
                "TEST_SCHEMA",
                "my_incr",
                Some(RelationType::Table),
            ))
            .into_value();
            let ctx = harness
                .materialization_context("my_incr", "select 1 -- trailing comment")
                .config(Value::from_dyn_object(config))
                .with(
                    "model",
                    Value::from_serialize(BTreeMap::from([("language", language)])),
                )
                .with("strategy", Value::from(strategy))
                .with("schema_change", Value::from(schema_change))
                .with("target_relation", relation.clone())
                .with("existing_relation", relation)
                .build();
            if let Err(error) = harness.render(
                "{% do skip_merge_on_empty_source(strategy, schema_change, 'select 1 -- trailing comment', target_relation, existing_relation) %}",
                ctx,
            ) {
                render_failures.push(format!(
                    "{strategy}/{schema_change}/{language}/enabled={enabled}/merge_config={merge_config:?}: {error:?}"
                ));
                continue;
            }
            let sqls = executed_sql(harness.mock());
            if should_skip {
                assert_eq!(sqls.len(), 2, "probe followed by no-op: {sqls:?}");
                assert!(sqls[0].contains("-- trailing comment\n"), "{sqls:?}");
                assert!(sqls[0].contains("limit 1"), "{sqls:?}");
                assert_eq!(sqls[1].trim(), "select 1 where false");
            } else {
                assert!(
                    sqls.is_empty(),
                    "ineligible source must not be probed or skipped ({merge_config:?}): {sqls:?}"
                );
            }
        }
        assert!(
            render_failures.is_empty(),
            "skip helper failed to render: {render_failures:#?}"
        );
    }

    #[test]
    fn no_existing_relation_creates_table() {
        let harness = build_harness();
        harness.mock().on("get_relation", |_| Ok(Value::from(())));

        let ctx = incremental_ctx(&harness);
        render_incremental(&harness, ADAPTER, ctx)
            .unwrap_or_else(|e| panic!("incremental materialization failed: {e:?}"));

        harness
            .mock()
            .observed_calls()
            .assert_not_called("drop_relation");

        assert_executed_contains(harness.mock(), "create");
    }

    fn render_new_relation_with_model_setting(
        project_flag: bool,
        model_setting: bool,
    ) -> Vec<String> {
        let harness = build_harness_with_materialization_v2(project_flag);
        harness.mock().on("get_relation", |_| Ok(Value::from(())));
        harness.mock().on("get_columns_in_relation", |_| {
            Ok(Value::from(Vec::<Value>::new()))
        });
        harness.mock().on("parse_columns_and_constraints", |_| {
            Ok(Value::from(vec![
                Value::from(Vec::<Value>::new()),
                Value::from(Vec::<Value>::new()),
            ]))
        });

        let config = incremental_config_with_options(
            None,
            false,
            false,
            true,
            Some(model_setting),
            BTreeMap::new(),
        );
        let ctx = incremental_ctx_with_config(&harness, config);
        render_incremental(&harness, ADAPTER, ctx)
            .unwrap_or_else(|e| panic!("incremental materialization failed: {e:?}"));
        executed_sql(harness.mock())
    }

    #[test]
    fn model_setting_opts_into_v2_when_project_flag_is_off() {
        let sqls = render_new_relation_with_model_setting(false, true);
        // Only the v2 path stages the query in an intermediate relation first.
        assert!(
            sqls.first().is_some_and(|sql| sql.contains("__dbt_tmp")),
            "v2 should create the intermediate relation first: {sqls:?}"
        );
    }

    #[test]
    fn model_setting_opts_out_of_v2_when_project_flag_is_on() {
        let sqls = render_new_relation_with_model_setting(true, false);
        assert!(
            sqls.iter().all(|sql| !sql.contains("__dbt_tmp")),
            "v1 should create the target directly: {sqls:?}"
        );
    }

    #[test]
    fn existing_view_dropped_and_recreated() {
        let harness = build_harness();

        let existing = harness.relation(
            "TEST_DB",
            "TEST_SCHEMA",
            "my_incr",
            Some(RelationType::View),
        );
        harness.mock().on("get_relation", move |_| {
            Ok(RelationObject::new(Arc::clone(&existing)).into_value())
        });

        let ctx = incremental_ctx(&harness);
        render_incremental(&harness, ADAPTER, ctx)
            .unwrap_or_else(|e| panic!("incremental with existing view failed: {e:?}"));

        harness
            .mock()
            .observed_calls()
            .assert_called("drop_relation");
        assert_executed_contains(harness.mock(), "create");
    }

    #[test]
    fn existing_table_incremental_merge() {
        let harness = build_harness();

        let existing = harness.relation(
            "TEST_DB",
            "TEST_SCHEMA",
            "my_incr",
            Some(RelationType::Table),
        );
        harness.mock().on("get_relation", move |_| {
            Ok(RelationObject::new(Arc::clone(&existing)).into_value())
        });
        harness
            .mock()
            .on("get_relation_config", |_| Ok(Value::UNDEFINED));

        let model_config = Arc::new(MockJinjaObject::new());
        model_config.on("get_changeset", |_| Ok(Value::from(())));
        let model_config_val = Value::from_dyn_object(model_config);
        harness.mock().on("get_config_from_model", move |_| {
            Ok(model_config_val.clone())
        });

        harness.mock().on("get_incremental_strategy_macro", |_| {
            Ok(Value::from_function(
                |_args: &[Value]| -> Result<Value, minijinja::Error> {
                    Ok(Value::from("SELECT 1 /* incremental merge */"))
                },
            ))
        });

        let ctx = incremental_ctx(&harness);
        render_incremental(&harness, ADAPTER, ctx)
            .unwrap_or_else(|e| panic!("incremental merge failed: {e:?}"));

        let sqls = executed_sql(harness.mock());
        assert!(
            sqls.len() >= 2,
            "Expected at least 2 SQL statements (temp table + merge), got: {sqls:?}",
        );
    }

    #[test]
    fn legacy_incremental_false_skips_relation_config_lookup() {
        let harness = build_harness();

        let existing = harness.relation(
            "TEST_DB",
            "TEST_SCHEMA",
            "my_incr",
            Some(RelationType::Table),
        );
        harness.mock().on("get_relation", move |_| {
            Ok(RelationObject::new(Arc::clone(&existing)).into_value())
        });
        harness
            .mock()
            .on("get_relation_config", |_| Ok(Value::UNDEFINED));

        let model_config = Arc::new(MockJinjaObject::new());
        model_config.on("get_changeset", |_| Ok(Value::from(())));
        let model_config_value = Value::from_dyn_object(Arc::clone(&model_config));
        harness.mock().on("get_config_from_model", move |_| {
            Ok(model_config_value.clone())
        });
        harness.mock().on("get_incremental_strategy_macro", |_| {
            Ok(Value::from_function(
                |_args: &[Value]| -> Result<Value, minijinja::Error> {
                    Ok(Value::from("SELECT 1 /* incremental merge */"))
                },
            ))
        });

        let config =
            incremental_config_with_options(None, false, false, false, None, BTreeMap::new());
        let ctx = incremental_ctx_with_config(&harness, config);
        render_incremental(&harness, ADAPTER, ctx)
            .unwrap_or_else(|e| panic!("incremental merge failed: {e:?}"));

        harness
            .mock()
            .observed_calls()
            .assert_not_called("get_relation_config");
        harness
            .mock()
            .observed_calls()
            .assert_not_called("get_config_from_model");
        model_config
            .observed_calls()
            .assert_not_called("get_changeset");
    }

    #[test]
    fn existing_table_incremental_delete_insert_executes_ordered_statements() {
        let harness = build_harness();

        let existing = harness.relation(
            "TEST_DB",
            "TEST_SCHEMA",
            "my_incr",
            Some(RelationType::Table),
        );
        harness.mock().on("get_relation", move |_| {
            Ok(RelationObject::new(Arc::clone(&existing)).into_value())
        });
        harness
            .mock()
            .on("get_relation_config", |_| Ok(Value::UNDEFINED));

        let model_config = Arc::new(MockJinjaObject::new());
        model_config.on("get_changeset", |_| Ok(Value::from(())));
        let model_config_val = Value::from_dyn_object(model_config);
        harness.mock().on("get_config_from_model", move |_| {
            Ok(model_config_val.clone())
        });

        harness.mock().on("get_columns_in_relation", |_| {
            Ok(Value::from_serialize(vec![
                BTreeMap::from([("quoted", "`id`")]),
                BTreeMap::from([("quoted", "`name`")]),
            ]))
        });
        harness.mock().on("get_incremental_strategy_macro", |args| {
            let strategy = args
                .get(1)
                .and_then(|v| v.as_str())
                .expect("strategy argument should be passed")
                .replace('+', "_");
            Ok(Value::from_object(DispatchObject {
                macro_name: format!("get_incremental_{strategy}_sql"),
                package_name: None,
                strict: false,
                auto_execute: false,
                context: None,
            }))
        });

        let ctx = harness
            .materialization_context("my_incr", "SELECT id, name FROM source")
            .relation_type(RelationType::Table)
            .config(Value::from_dyn_object(delete_insert_config()))
            .with(
                "model",
                incremental_model("my_incr", "SELECT id, name FROM source"),
            )
            .build();
        render_incremental(&harness, ADAPTER, ctx)
            .unwrap_or_else(|e| panic!("incremental delete+insert failed: {e:?}"));

        let sqls = executed_sql(harness.mock());
        assert_ordered_delete_insert_statements(&sqls);
    }

    fn render_incremental_constraint_changeset(contract_enforced: bool) -> MacroTestHarness {
        let harness = build_harness();
        let existing = harness.relation(
            "TEST_DB",
            "TEST_SCHEMA",
            "my_incr",
            Some(RelationType::Table),
        );
        harness.mock().on("get_relation", move |_| {
            Ok(RelationObject::new(Arc::clone(&existing)).into_value())
        });
        harness
            .mock()
            .on("get_relation_config", |_| Ok(Value::UNDEFINED));

        let changeset = Value::from_serialize(BTreeMap::from([(
            "changes",
            BTreeMap::from([("constraints", Value::from(true))]),
        )]));
        let model_config = Arc::new(MockJinjaObject::new());
        model_config.on("get_changeset", move |_| Ok(changeset.clone()));
        let model_config = Value::from_dyn_object(model_config);
        harness
            .mock()
            .on("get_config_from_model", move |_| Ok(model_config.clone()));
        harness.mock().on("get_incremental_strategy_macro", |_| {
            Ok(Value::from_function(
                |_args: &[Value]| -> Result<Value, minijinja::Error> {
                    Ok(Value::from("SELECT 1 /* incremental merge */"))
                },
            ))
        });

        let ctx = incremental_ctx_with_config(
            &harness,
            incremental_config_with_contract(None, false, contract_enforced),
        );
        render_incremental(&harness, ADAPTER, ctx)
            .unwrap_or_else(|e| panic!("constraint reconciliation render failed: {e:?}"));
        harness
    }

    #[test]
    fn incremental_skips_constraint_reconciliation_when_contract_is_unenforced() {
        let harness = render_incremental_constraint_changeset(false);
        let sqls = executed_sql(harness.mock());
        assert!(
            sqls.iter()
                .all(|sql| !sql.contains("APPLY_CONSTRAINTS_SENTINEL")),
            "unenforced contract must not apply constraints, got: {sqls:?}"
        );
    }

    #[test]
    fn incremental_reconciles_constraints_when_contract_is_enforced() {
        let harness = render_incremental_constraint_changeset(true);
        assert_executed_contains(harness.mock(), "APPLY_CONSTRAINTS_SENTINEL");
    }

    mod append;
    mod microbatch_concurrency;
}

mod bigquery {
    use super::*;
    const ADAPTER: AdapterType = AdapterType::Bigquery;

    fn builder() -> MacroTestHarnessBuilder {
        MacroTestHarness::for_adapter(ADAPTER)
            .load_all_macros()
            .with_stub_functions()
            .with_behavior_flag("use_catalogs_v2", false)
    }

    fn build_harness() -> MacroTestHarness {
        build_harness_from(builder())
    }

    fn build_harness_from(builder: MacroTestHarnessBuilder) -> MacroTestHarness {
        let harness = builder.build().expect("harness should build");

        let mock = harness.mock();
        // Unpartitioned model: `adapter.parse_partition_by(none)` returns none.
        mock.on("parse_partition_by", |_| Ok(Value::from(())));
        mock.on("build_catalog_relation", |_| {
            Ok(Value::from_serialize(BTreeMap::from([(
                "table_format",
                "default",
            )])))
        });
        mock.on("get_table_options", |_| {
            Ok(Value::from(BTreeMap::<String, Value>::new()))
        });
        mock.on("is_replaceable", |_| Ok(Value::from(true)));
        mock.on("drop_relation", |_| Ok(Value::UNDEFINED));

        harness
    }

    fn render_with_existing(
        harness: &MacroTestHarness,
        existing: Option<RelationType>,
        full_refresh: bool,
    ) {
        let existing = existing.map(|relation_type| {
            harness.relation("TEST_DB", "TEST_SCHEMA", "my_incr", Some(relation_type))
        });
        harness.mock().on("get_relation", move |_| {
            Ok(existing
                .as_ref()
                .map(|relation| RelationObject::new(Arc::clone(relation)).into_value())
                .unwrap_or_else(|| Value::from(())))
        });

        let ctx = incremental_ctx_with_config(
            harness,
            incremental_config_with(Some("merge"), full_refresh),
        );
        render_incremental(harness, ADAPTER, ctx)
            .unwrap_or_else(|e| panic!("BigQuery incremental materialization failed: {e:?}"));
    }

    fn main_create_sql(harness: &MacroTestHarness) -> String {
        executed_sql(harness.mock())
            .into_iter()
            .find(|sql| sql.contains("table `TEST_DB`.`TEST_SCHEMA`.`my_incr`"))
            .unwrap_or_else(|| panic!("no create statement for the target was executed"))
    }

    #[test]
    fn no_existing_relation_creates_table_without_replace() {
        let harness = build_harness();
        render_with_existing(&harness, None, false);

        harness
            .mock()
            .observed_calls()
            .assert_not_called("drop_relation");
        let sql = main_create_sql(&harness);
        assert!(sql.contains("create table"), "{sql}");
        assert!(!sql.contains("or replace"), "{sql}");
    }

    #[test]
    fn existing_view_dropped_then_created_without_replace() {
        let harness = build_harness();
        render_with_existing(&harness, Some(RelationType::View), false);

        harness
            .mock()
            .observed_calls()
            .assert_called("drop_relation");
        let sql = main_create_sql(&harness);
        assert!(sql.contains("create table"), "{sql}");
        assert!(!sql.contains("or replace"), "{sql}");
    }

    #[test]
    fn project_override_without_replace_param_is_still_used() {
        // A project `bigquery__create_table_as` written against the old signature
        // keeps working: the unknown `replace` keyword is collected, not rejected.
        let harness = build_harness_from(builder().with_macro(
            "test_project",
            "bigquery__create_table_as",
            "{% macro bigquery__create_table_as(temporary, relation, compiled_code, language='sql') %}\
             create or replace table {{ relation }} /* project override */ as ({{ compiled_code }})\
             {% endmacro %}",
        ));
        render_with_existing(&harness, None, false);

        let sql = main_create_sql(&harness);
        assert!(sql.contains("/* project override */"), "{sql}");
    }

    #[test]
    fn full_refresh_of_existing_table_replaces() {
        let harness = build_harness();
        render_with_existing(&harness, Some(RelationType::Table), true);

        let sql = main_create_sql(&harness);
        assert!(sql.contains("create or replace table"), "{sql}");
    }
}

mod duckdb {
    use std::sync::Mutex;

    use super::*;
    const ADAPTER: AdapterType = AdapterType::DuckDB;
    const PYTHON_MODEL: &str = "def model(dbt, session):\n    return dbt.ref('source')";
    const STAGING: &str = r#""my_incr__dbt_tmp_test""#;

    /// Renders an incremental run of a Python model whose table exists. Returns the
    /// harness and the code that reached `submit_python_job`.
    fn render_python_incremental_run() -> (MacroTestHarness, Vec<String>) {
        let mut harness = MacroTestHarness::for_adapter(ADAPTER)
            .load_all_macros()
            .with_stub_functions()
            .build()
            .expect("harness should build");

        let submitted = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&submitted);
        harness.env_mut().env.add_function(
            "submit_python_job",
            move |_model: Value, compiled_code: String| {
                recorded.lock().unwrap().push(compiled_code);
                Ok(Value::from_serialize(BTreeMap::from([("code", "OK")])))
            },
        );

        let existing = harness.relation("dev", "main", "my_incr", Some(RelationType::Table));
        let mock = harness.mock();
        // Only the model's table exists: no intermediate or backup relation is left over.
        mock.on("get_relation", move |args| {
            let identifier = args
                .last()
                .and_then(|kwargs| kwargs.get_attr("identifier").ok());
            Ok(match identifier.as_ref().and_then(|v| v.as_str()) {
                Some("my_incr") => RelationObject::new(Arc::clone(&existing)).into_value(),
                _ => Value::from(()),
            })
        });
        mock.on("has_feature", |args| {
            let feature = args.first().and_then(|v| v.as_str());
            Ok(Value::from(feature == Some("transactions")))
        });
        mock.on("generate_unique_temporary_table_suffix", |_| {
            Ok(Value::from("__dbt_tmp_test"))
        });
        mock.on("build_catalog_relation", |_| {
            Ok(Value::from_serialize(BTreeMap::from([(
                "duckdb_write_strategy",
                "create_as_select",
            )])))
        });
        mock.on("get_columns_in_relation", |_| {
            Ok(Value::from(Vec::<Value>::new()))
        });
        mock.on("get_incremental_strategy_macro", |_| {
            Ok(Value::from_function(
                |_args: &[Value]| -> Result<Value, minijinja::Error> {
                    Ok(Value::from("insert into my_incr select * from staging"))
                },
            ))
        });
        mock.on("commit", |_| Ok(Value::UNDEFINED));
        mock.on("drop_relation", |_| Ok(Value::UNDEFINED));

        let mut model = BTreeMap::from([
            ("language", Value::from("python")),
            ("compiled_code", Value::from(PYTHON_MODEL)),
        ]);
        model.extend(
            ["name", "alias"]
                .into_iter()
                .map(|key| (key, Value::from("my_incr"))),
        );
        let ctx = harness
            .materialization_context("my_incr", PYTHON_MODEL)
            .database("dev")
            .schema("main")
            .relation_type(RelationType::Table)
            .config(Value::from_dyn_object(incremental_config()))
            .with("model", Value::from_serialize(model))
            .build();
        render_incremental(&harness, ADAPTER, ctx)
            .unwrap_or_else(|e| panic!("DuckDB incremental materialization failed: {e:?}"));

        let submitted = submitted.lock().unwrap().clone();
        (harness, submitted)
    }

    #[test]
    fn a_python_model_builds_its_staging_table_in_python_only() {
        let (harness, submitted) = render_python_incremental_run();

        let [job] = submitted.as_slice() else {
            panic!("expected one Python job, got: {submitted:?}");
        };
        assert!(job.trim_start().starts_with(PYTHON_MODEL), "{job}");
        assert!(
            job.contains(&format!("create table {STAGING} as select * from")),
            "the Python job should create the staging table, got: {job}"
        );

        let sqls = executed_sql(harness.mock());
        assert!(
            sqls.iter().all(|sql| !sql.contains("def model")),
            "the model's Python code must not run as SQL, got: {sqls:?}"
        );
        assert_executed_contains(harness.mock(), "insert into my_incr select * from staging");
    }

    /// `py_write_table` creates a regular table, also where a SQL model gets a
    /// temporary one, so the materialization drops it after the commit.
    #[test]
    fn a_python_model_drops_its_staging_table() {
        let (harness, _) = render_python_incremental_run();

        assert_executed_contains(harness.mock(), &format!("drop table if exists {STAGING}"));
    }
}

mod databricks_strategies {
    use super::*;

    fn build_harness(
        use_replace_on_for_insert_overwrite: bool,
    ) -> (MacroTestHarness, Arc<MockJinjaObject>) {
        let exceptions = Arc::new(MockJinjaObject::new());
        exceptions.on("warn", |_| Ok(Value::UNDEFINED));

        let harness = MacroTestHarness::for_adapter(AdapterType::Databricks)
            .load_all_macros()
            .with_stub_functions()
            .with_behavior_flag(
                "use_replace_on_for_insert_overwrite",
                use_replace_on_for_insert_overwrite,
            )
            .with_global(
                "exceptions",
                Value::from_dyn_object(Arc::clone(&exceptions)),
            )
            .build()
            .expect("harness should build");

        harness.mock().on("quote", |args| {
            let identifier = args
                .first()
                .and_then(Value::as_str)
                .expect("quote requires an identifier");
            Ok(Value::from(format!("`{}`", identifier.replace('`', "``"))))
        });

        (harness, exceptions)
    }

    fn relation_value(harness: &MacroTestHarness, identifier: &str) -> Value {
        RelationObject::new(harness.relation(
            "TEST_DB",
            "TEST_SCHEMA",
            identifier,
            Some(RelationType::Table),
        ))
        .into_value()
    }

    fn normalize_sql(sql: &str) -> String {
        sql.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    }

    #[test]
    fn replace_where_emits_by_name_only_when_by_name_plus_replace_where_is_supported() {
        for (has_combination_capability, expected_by_name) in [(true, true), (false, false)] {
            let (harness, _) = build_harness(false);
            harness.mock().on("has_dbr_capability", move |args| {
                let capability = args.first().and_then(Value::as_str);
                Ok(Value::from(match capability {
                    Some("insert_by_name") => true,
                    Some("insert_by_name_replace_where") => has_combination_capability,
                    _ => false,
                }))
            });

            let args = Value::from_serialize(BTreeMap::from([
                (
                    "target_relation".to_string(),
                    relation_value(&harness, "target_table"),
                ),
                (
                    "temp_relation".to_string(),
                    relation_value(&harness, "temp_table"),
                ),
                ("incremental_predicates".to_string(), Value::from("id >= 2")),
            ]));

            let sql = harness
                .render(
                    "{{ get_replace_where_sql(args) }}",
                    BTreeMap::from([("args", args)]),
                )
                .expect("replace_where SQL should render");
            assert_eq!(
                normalize_sql(&sql).contains(" by name replace where "),
                expected_by_name,
                "unexpected replace_where SQL: {sql}",
            );
        }
    }

    #[test]
    fn insert_overwrite_warns_only_when_an_old_cluster_cannot_honor_opt_in() {
        const FALLBACK_WARNING: &str = "insert_overwrite: use_replace_on_for_insert_overwrite is enabled but this cluster's DBR version does not support REPLACE ON (requires DBR 17.1+). Falling back to legacy INSERT OVERWRITE.";

        // partition_by is required so the REPLACE ON path emits `replace on` instead of
        // falling back to INSERT OVERWRITE when no replace columns are configured.
        for (is_cluster, has_replace_on, behavior_enabled, expect_warning, expect_replace_on) in [
            (true, false, false, false, false),
            (true, false, true, true, false),
            (true, true, true, false, true),
            (false, true, true, false, true),
            (false, false, false, false, false),
        ] {
            let (harness, exceptions) = build_harness(behavior_enabled);
            harness
                .mock()
                .on("is_cluster", move |_| Ok(Value::from(is_cluster)));
            harness.mock().on("has_dbr_capability", move |args| {
                let capability = args.first().and_then(Value::as_str);
                Ok(Value::from(match capability {
                    Some("replace_on") => has_replace_on,
                    Some("insert_by_name") => true,
                    _ => false,
                }))
            });
            harness.mock().on("get_columns_in_relation", |_| {
                Ok(Value::from_serialize(vec![BTreeMap::from([(
                    "name",
                    Value::from("dt"),
                )])]))
            });

            let config = default_mock_config();
            config.on("get", |args| {
                let key = args.first().and_then(Value::as_str);
                let default = args.get(1).cloned().unwrap_or(Value::UNDEFINED);
                Ok(match key {
                    Some("partition_by") => Value::from(vec![Value::from("dt")]),
                    Some("liquid_clustered_by") => Value::UNDEFINED,
                    _ => default,
                })
            });

            let sql = harness
                .render(
                    "{{ get_insert_overwrite_sql('source_table', 'target_table') }}",
                    BTreeMap::from([("config", Value::from_dyn_object(config))]),
                )
                .expect("insert_overwrite SQL should render");
            let sql = normalize_sql(&sql);
            assert_eq!(
                sql.contains("replace on"),
                expect_replace_on,
                "unexpected REPLACE ON usage: {sql}",
            );
            assert_eq!(
                sql.contains("insert overwrite"),
                !expect_replace_on,
                "unexpected INSERT OVERWRITE usage: {sql}",
            );

            let warnings: Vec<String> = exceptions
                .observed_calls()
                .to("warn")
                .filter_map(|call| call.args.first().and_then(Value::as_str).map(str::to_owned))
                .collect();
            if expect_warning {
                assert_eq!(warnings, [FALLBACK_WARNING], "unexpected warning for {sql}");
            } else {
                assert!(
                    warnings.is_empty(),
                    "expected no warnings, got {warnings:?} for {sql}",
                );
            }
        }
    }

    const MERGE_ACTIONS_EXPLICIT_WARNING: &str =
        "merge_actions_explicit is set; ignoring conflicting merge action config(s): ";

    /// Renders `get_merge_sql` with `config.get` returning `none` for unset or null keys, as the
    /// run-phase config does, and returns the normalized SQL plus every warning.
    fn render_merge_sql(config_values: &[(&'static str, Value)]) -> (String, Vec<String>) {
        let (harness, exceptions) = build_harness(false);
        harness.mock().on("get_columns_in_relation", |_| {
            Ok(Value::from(Vec::<Value>::new()))
        });

        let config_values: BTreeMap<&str, Value> = config_values.iter().cloned().collect();
        let config = default_mock_config();
        config.on("get", move |args| {
            let key = args.first().and_then(Value::as_str).unwrap_or_default();
            let default = args.get(1).cloned().unwrap_or_else(|| Value::from(()));
            Ok(config_values
                .get(key)
                .filter(|value| !value.is_none())
                .cloned()
                .unwrap_or(default))
        });

        let ctx = BTreeMap::from([
            ("config", Value::from_dyn_object(config)),
            ("target", relation_value(&harness, "target_table")),
            ("source", relation_value(&harness, "source_table")),
        ]);
        let sql = harness
            .render("{{ get_merge_sql(target, source, 'id', [], none) }}", ctx)
            .expect("merge SQL should render");
        let warnings = exceptions
            .observed_calls()
            .to("warn")
            .filter_map(|call| call.args.first().and_then(Value::as_str).map(str::to_owned))
            .collect();
        (normalize_sql(&sql), warnings)
    }

    #[test]
    fn merge_actions_explicit_replaces_generated_clauses_unless_blank() {
        let (sql, _) = render_merge_sql(&[(
            "merge_actions_explicit",
            Value::from("\n  when matched then delete\n  when not matched by source then delete\n"),
        )]);
        assert!(
            sql.ends_with(
                "on dbt_internal_source.`id` <=> dbt_internal_dest.`id` when matched then delete when not matched by source then delete"
            ),
            "expected the explicit block to replace every generated clause, got: {sql}",
        );

        for blank in [Value::from(()), Value::from(""), Value::from(" \n\t ")] {
            let (sql, _) = render_merge_sql(&[("merge_actions_explicit", blank.clone())]);
            assert!(
                sql.ends_with("when matched then update set * when not matched then insert *"),
                "expected generated clauses for {blank:?}, got: {sql}",
            );
        }
    }

    #[test]
    fn merge_actions_explicit_warns_once_listing_conflicting_configs_in_order() {
        let explicit = (
            "merge_actions_explicit",
            Value::from("when matched then delete"),
        );
        let with_all_conflicts = vec![
            explicit.clone(),
            ("skip_matched_step", Value::from(true)),
            ("skip_not_matched_step", Value::from(true)),
            ("matched_condition", Value::from("1 = 1")),
            ("not_matched_condition", Value::from("1 = 1")),
            ("not_matched_by_source_action", Value::from("delete")),
            ("not_matched_by_source_condition", Value::from("1 = 1")),
        ];

        for (config_values, expected) in [
            (vec![explicit.clone()], vec![]),
            (
                vec![explicit.clone(), ("skip_matched_step", Value::from(false))],
                vec![],
            ),
            (
                vec![
                    explicit.clone(),
                    ("not_matched_condition", Value::from("1 = 1")),
                ],
                vec![format!(
                    "{MERGE_ACTIONS_EXPLICIT_WARNING}not_matched_condition"
                )],
            ),
            (
                with_all_conflicts,
                vec![format!(
                    "{MERGE_ACTIONS_EXPLICIT_WARNING}skip_matched_step, skip_not_matched_step, \
                     matched_condition, not_matched_condition, not_matched_by_source_action, \
                     not_matched_by_source_condition"
                )],
            ),
            (
                vec![
                    ("merge_actions_explicit", Value::from(" \n\t ")),
                    ("matched_condition", Value::from("1 = 1")),
                ],
                vec![],
            ),
        ] {
            let (_, warnings) = render_merge_sql(&config_values);
            assert_eq!(warnings, expected, "for config {config_values:?}");
        }
    }
}

mod spark {
    use super::*;
    const ADAPTER: AdapterType = AdapterType::Spark;

    fn build_harness() -> MacroTestHarness {
        let harness = MacroTestHarness::for_adapter(ADAPTER)
            .load_all_macros()
            .with_stub_functions()
            .build()
            .expect("harness should build");

        // `spark__get_merge_sql` reads the destination columns, but they are only
        // used when `merge_update_columns`/`merge_exclude_columns` are set.
        harness.mock().on("get_columns_in_relation", |_| {
            Ok(Value::from(Vec::<Value>::new()))
        });

        harness
    }

    fn merge_ctx(harness: &MacroTestHarness, unique_key: Value) -> BTreeMap<String, Value> {
        let target = harness.relation(
            "TEST_DB",
            "TEST_SCHEMA",
            "orders_incremental",
            Some(RelationType::Table),
        );
        let source = harness.relation(
            "TEST_DB",
            "TEST_SCHEMA",
            "orders_incremental__dbt_tmp",
            Some(RelationType::Table),
        );

        BTreeMap::from([
            (
                "config".to_string(),
                Value::from_dyn_object(default_mock_config()),
            ),
            ("sql_header".to_string(), Value::from(())),
            (
                "source".to_string(),
                RelationObject::new(source).into_value(),
            ),
            (
                "target".to_string(),
                RelationObject::new(target).into_value(),
            ),
            ("unique_key".to_string(), unique_key),
        ])
    }

    #[test]
    fn get_incremental_sql_merge_with_unique_key() {
        let harness = build_harness();
        let ctx = merge_ctx(&harness, Value::from("order_id"));

        let sql = harness
            .render(
                "{{ dbt_spark_get_incremental_sql('merge', source, target, none, unique_key, none) }}",
                ctx,
            )
            .unwrap_or_else(|e| panic!("rendering spark merge sql failed: {e:?}"));

        let lower = sql.to_lowercase();
        assert!(lower.contains("merge into"), "got: {sql}");
        assert!(
            sql.contains("DBT_INTERNAL_SOURCE.order_id = DBT_INTERNAL_DEST.order_id"),
            "got: {sql}",
        );
        assert!(lower.contains("when matched then update set"), "got: {sql}");
        assert!(
            lower.contains("when not matched then insert *"),
            "got: {sql}"
        );
    }

    #[test]
    fn get_incremental_sql_merge_without_unique_key_matches_on_false() {
        let harness = build_harness();
        let ctx = merge_ctx(&harness, Value::from(()));

        let sql = harness
            .render(
                "{{ dbt_spark_get_incremental_sql('merge', source, target, none, unique_key, none) }}",
                ctx,
            )
            .unwrap_or_else(|e| panic!("rendering spark merge sql failed: {e:?}"));

        let lower = sql.to_lowercase();
        assert!(lower.contains("merge into"), "got: {sql}");
        assert!(lower.contains("on false"), "got: {sql}");
    }

    #[test]
    fn get_incremental_sql_insert_overwrite() {
        let harness = build_harness();
        harness.mock().on("get_columns_in_relation", |_| {
            Ok(Value::from_serialize(vec![
                BTreeMap::from([("quoted", "`order_id`")]),
                BTreeMap::from([("quoted", "`order_date`")]),
            ]))
        });

        let target = harness.relation(
            "TEST_DB",
            "TEST_SCHEMA",
            "orders_incremental",
            Some(RelationType::Table),
        );
        let source = harness.relation(
            "TEST_DB",
            "TEST_SCHEMA",
            "orders_incremental__dbt_tmp",
            Some(RelationType::Table),
        );
        let existing = harness.relation(
            "TEST_DB",
            "TEST_SCHEMA",
            "orders_incremental",
            Some(RelationType::Table),
        );

        let ctx = BTreeMap::from([
            (
                "config".to_string(),
                Value::from_dyn_object(default_mock_config()),
            ),
            (
                "source".to_string(),
                RelationObject::new(source).into_value(),
            ),
            (
                "target".to_string(),
                RelationObject::new(target).into_value(),
            ),
            (
                "existing".to_string(),
                RelationObject::new(existing).into_value(),
            ),
        ]);

        let sql = harness
            .render(
                "{{ dbt_spark_get_incremental_sql('insert_overwrite', source, target, existing, none, none) }}",
                ctx,
            )
            .unwrap_or_else(|e| panic!("rendering spark insert_overwrite sql failed: {e:?}"));

        let lower = sql.to_lowercase();
        assert!(lower.contains("insert overwrite table"), "got: {sql}");
        assert!(sql.contains("`order_id`, `order_date`"), "got: {sql}");
        assert!(lower.contains("select"), "got: {sql}");
    }
}
