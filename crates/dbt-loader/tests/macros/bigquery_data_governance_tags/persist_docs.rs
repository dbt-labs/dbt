//! `bigquery__persist_docs` on a model whose columns declare `data_governance_tags`.

use dbt_jinja_utils::mock_object::ObservedCalls;

use super::*;
use crate::macro_test_harness::executed_sql;

const SET_EMAIL_TAG: &str = r#"alter column `email` set options (data_governance_tags=[("my-project/data_class", "email")])"#;

/// One call of `bigquery__persist_docs(relation, model, false, true)`.
struct PersistDocs {
    relation_type: RelationType,
    /// The columns the relation has. Each entry lists the flattened field paths of one
    /// top-level column.
    relation_columns: Vec<Vec<&'static str>>,
    model: Value,
    contract: Option<Value>,
    dbt_version: &'static str,
    capture_warnings: bool,
}

impl PersistDocs {
    fn on_table(relation_columns: &[&[&'static str]], model: Value) -> Self {
        Self {
            relation_type: RelationType::Table,
            relation_columns: relation_columns
                .iter()
                .map(|paths| paths.to_vec())
                .collect(),
            model,
            contract: None,
            dbt_version: "2.0.0",
            capture_warnings: false,
        }
    }

    fn on_view(self) -> Self {
        Self {
            relation_type: RelationType::View,
            ..self
        }
    }

    fn with_contract(self, contract: Value) -> Self {
        Self {
            contract: Some(contract),
            ..self
        }
    }

    fn with_dbt_version(self, dbt_version: &'static str) -> Self {
        Self {
            dbt_version,
            ..self
        }
    }

    /// Replaces `exceptions` with a mock that records `exceptions.warn` calls. A macro that
    /// raises an error needs the real `exceptions`.
    fn capturing_warnings(self) -> Self {
        Self {
            capture_warnings: true,
            ..self
        }
    }

    fn config(&self) -> Arc<MockJinjaObject> {
        let config = match &self.contract {
            Some(contract) => config_with_contract(contract.clone()),
            None => Arc::new(MockJinjaObject::new()),
        };
        config.on("persist_relation_docs", |_| Ok(Value::from(false)));
        config.on("persist_column_docs", |_| Ok(Value::from(true)));
        config
    }

    fn run(self) -> PersistDocsRun {
        let exceptions = self.capture_warnings.then(|| {
            let exceptions = Arc::new(MockJinjaObject::new());
            exceptions.on("warn", |_| Ok(Value::UNDEFINED));
            exceptions
        });
        let harness = match &exceptions {
            Some(exceptions) => harness_builder()
                .with_global("exceptions", Value::from_dyn_object(exceptions.clone()))
                .build()
                .expect("harness should build"),
            None => build_harness(),
        };

        let relation_columns: Vec<Value> = self
            .relation_columns
            .iter()
            .map(|paths| relation_column(paths))
            .collect();
        let relation_columns = Value::from(relation_columns);
        let mock = harness.mock();
        mock.on("get_columns_in_relation", move |_| {
            Ok(relation_columns.clone())
        });
        mock.on("update_columns", |_| Ok(Value::UNDEFINED));
        quote_with_backticks(&harness);

        let config = Value::from_dyn_object(self.config());
        let ctx = BTreeMap::from([
            (
                "relation".to_string(),
                customers_relation(&harness, self.relation_type),
            ),
            ("config".to_string(), config),
            ("model".to_string(), self.model),
            ("dbt_version".to_string(), Value::from(self.dbt_version)),
            ("execute".to_string(), Value::from(true)),
        ]);
        let result = harness.render(
            "{{ bigquery__persist_docs(relation, model, false, true) }}",
            ctx,
        );
        PersistDocsRun {
            harness,
            exceptions,
            result,
        }
    }
}

/// A column as `adapter.get_columns_in_relation` returns it: `flatten()` lists its field paths.
fn relation_column(paths: &[&'static str]) -> Value {
    let flattened: Vec<Value> = paths
        .iter()
        .map(|path| Value::from_serialize(BTreeMap::from([("name", *path)])))
        .collect();
    let column = Arc::new(MockJinjaObject::new());
    column.on("flatten", move |_| Ok(Value::from(flattened.clone())));
    Value::from_dyn_object(column)
}

/// What a `bigquery__persist_docs` call did.
struct PersistDocsRun {
    harness: MacroTestHarness,
    exceptions: Option<Arc<MockJinjaObject>>,
    result: FsResult<String>,
}

impl PersistDocsRun {
    fn succeeded(self) -> Self {
        if let Err(error) = &self.result {
            panic!("persist_docs should succeed, got: {error}");
        }
        self
    }

    fn adapter_calls(&self) -> ObservedCalls<'_> {
        self.harness.mock().observed_calls()
    }

    /// All the SQL passed to `adapter.execute`.
    fn executed_sql(&self) -> String {
        executed_sql(self.harness.mock()).into_iter().collect()
    }

    /// The `update_columns` and `execute` calls, in the order the macro made them.
    fn mutations(&self) -> Vec<String> {
        self.adapter_calls()
            .iter()
            .filter_map(|call| match call.method.as_str() {
                "update_columns" => Some("update_columns".to_string()),
                "execute" => {
                    let sql = call.args.first().and_then(Value::as_str);
                    Some(format!("execute:{}", sql.unwrap_or_default()))
                }
                _ => None,
            })
            .collect()
    }

    fn warnings(&self) -> Vec<String> {
        let exceptions = self
            .exceptions
            .as_ref()
            .expect("the run should capture warnings");
        exceptions
            .observed_calls()
            .to("warn")
            .map(|call| call.args[0].to_string())
            .collect()
    }
}

#[test]
fn data_governance_tags_persist_docs_warns_nested_without_enforced_contract() {
    for contract_value in [contract(false), Value::from(())] {
        let model = model_with(columns([
            ("email", tagged(&[(DATA_CLASS, "email")])),
            ("profile.work_email", tagged(&[(DATA_CLASS, "work")])),
        ]));

        let run = PersistDocs::on_table(&[&["email", "profile.work_email"]], model)
            .with_contract(contract_value)
            .capturing_warnings()
            .run()
            .succeeded();

        let warnings = run.warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("profile.work_email")
                && warnings[0].contains("nested STRUCT field require an enforced contract"),
            "unexpected warning: {}",
            warnings[0]
        );

        let sql = run.executed_sql();
        assert!(
            sql.contains("alter column `email` set options (data_governance_tags="),
            "top-level ALTER tags should still run, got: {sql}"
        );
        assert!(
            !sql.contains("profile.work_email"),
            "nested column must not appear in ALTER DDL, got: {sql}"
        );
    }
}

/// Same on incremental runs: nested changes apply on --full-refresh, without a warning.
#[test]
fn data_governance_tags_persist_docs_contract_enforced_nested_no_warning() {
    let model = model_with(columns([
        ("profile.work_email", tagged(&[(DATA_CLASS, "work")])),
        ("profile.old_email", tagged(&[])),
    ]));

    let run = PersistDocs::on_table(&[&["profile.work_email", "profile.old_email"]], model)
        .with_contract(contract(true))
        .capturing_warnings()
        .run()
        .succeeded();

    let warnings = run.warnings();
    assert!(
        warnings.is_empty(),
        "nested tags are set by CREATE TABLE under a contract; expected 0 warnings, got: {warnings:?}"
    );
    run.adapter_calls().assert_not_called("execute");
}

#[test]
fn data_governance_tags_persist_docs_view_nested_clear_no_warn() {
    let model = model_with(columns([("profile.old_email", tagged(&[]))]));

    let run = PersistDocs::on_table(&[&["profile.old_email"]], model)
        .on_view()
        .capturing_warnings()
        .run()
        .succeeded();

    assert_eq!(run.warnings(), Vec::<String>::new());
    run.adapter_calls().assert_not_called("execute");
}

#[test]
fn data_governance_tags_persist_docs_rejects_struct_parent_without_yaml_data_type() {
    let model = model_with(columns([
        // No `data_type` declared in schema.yml — must still be rejected as RECORD/STRUCT!
        ("profile", tagged(&[(DATA_CLASS, "pii")])),
        ("email", column([("description", Value::from("Email"))])),
    ]));

    let run = PersistDocs::on_table(
        &[&["email"], &["profile.work_email", "profile.identity.ssn"]],
        model,
    )
    .run();

    let error = run
        .result
        .as_ref()
        .expect_err("uncontracted STRUCT parent with DGT must fail before mutation")
        .to_string();
    assert!(error.contains("RECORD/STRUCT"), "unexpected error: {error}");
    assert_eq!(run.mutations(), Vec::<String>::new());
}

#[test]
fn data_governance_tags_persist_docs_clears_before_policy_tags_on_rollback() {
    let model = model_with(columns([
        // Rollback column: clear DGT before attaching legacy policy_tags.
        (
            "ssn",
            column([
                ("policy_tags", Value::from_serialize(vec![POLICY_TAG])),
                ("data_governance_tags", tag_list(&[])),
            ]),
        ),
        // Sibling column updated via post-update DDL.
        ("email", tagged(&[(DATA_CLASS, "email")])),
    ]));

    let run = PersistDocs::on_table(&[&["ssn"], &["email"]], model)
        .run()
        .succeeded();

    let mutations = run.mutations();
    assert_eq!(
        mutations.len(),
        3,
        "expected clear -> update_columns -> set, got: {mutations:?}"
    );
    assert!(
        mutations[0].contains("alter column `ssn` set options (data_governance_tags=[])"),
        "expected pre-clear first, got: {:?}",
        mutations[0]
    );
    assert_eq!(mutations[1], "update_columns");
    assert!(
        mutations[2].contains(SET_EMAIL_TAG),
        "expected post-set last, got: {:?}",
        mutations[2]
    );
}

#[test]
fn data_governance_tags_persist_docs_skips_ddl_under_dbt_1x() {
    let model = model_with(columns([("email", tagged(&[(DATA_CLASS, "email")]))]));

    let run = PersistDocs::on_table(&[&["email"]], model)
        .with_dbt_version("1.13.0")
        .run()
        .succeeded();

    // The dbt 1.x path only invokes adapter.update_columns.
    assert_eq!(run.mutations(), vec!["update_columns"]);
}

#[test]
fn data_governance_tags_persist_docs_explicit_clear_only_skips_update_columns() {
    for empty in [tag_list(&[]), empty_tag_map()] {
        // Simulates DbtColumn with omitted description (serialized as "") and explicit clear `[]`/`{}`.
        let email = column([
            ("description", Value::from("")),
            ("data_governance_tags", empty),
        ]);

        let run = PersistDocs::on_table(&[&["email"]], model_with(columns([("email", email)])))
            .run()
            .succeeded();

        // Must NOT call update_columns (would clobber existing BQ description with "").
        run.adapter_calls().assert_not_called("update_columns");
        let sql = run.executed_sql();
        assert!(
            sql.contains("alter column `email` set options (data_governance_tags=[])"),
            "ALTER TABLE clear DDL should execute, got: {sql}"
        );
    }
}

#[test]
fn data_governance_tags_persist_docs_python_model_warns_even_with_contract() {
    let model = Value::from_serialize(BTreeMap::from([
        ("language", Value::from("python")),
        (
            "columns",
            columns([("profile.work_email", tagged(&[(DATA_CLASS, "work")]))]),
        ),
    ]));

    let run = PersistDocs::on_table(&[&["profile.work_email"]], model)
        .with_contract(contract(true))
        .capturing_warnings()
        .run()
        .succeeded();

    let warnings = run.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("profile.work_email") && warnings[0].contains("SQL model"),
        "expected Python nested DGT warning, got: {:?}",
        warnings[0]
    );
}

/// A DGT-only column with an omitted description ("") skips `update_columns`, which preserves
/// a description set outside dbt.
#[test]
fn data_governance_tags_persist_docs_dgt_only_skips_update_columns() {
    let email = column([
        ("description", Value::from("")),
        ("data_governance_tags", tag_list(&[(DATA_CLASS, "email")])),
    ]);

    let run = PersistDocs::on_table(&[&["email"]], model_with(columns([("email", email)])))
        .run()
        .succeeded();

    run.adapter_calls().assert_not_called("update_columns");
    let sql = run.executed_sql();
    assert!(
        sql.contains(SET_EMAIL_TAG),
        "expected ALTER TABLE DGT DDL, got: {sql}"
    );
}

/// Migrating with an explicit `policy_tags: []` beside the tags does call `update_columns`, to
/// clear the legacy policy tags.
#[test]
fn data_governance_tags_persist_docs_policy_tag_clear_calls_update_columns() {
    let email = column([
        ("description", Value::from("")),
        ("policy_tags", Value::from_serialize(Vec::<String>::new())),
        ("data_governance_tags", tag_list(&[(DATA_CLASS, "email")])),
    ]);

    let run = PersistDocs::on_table(&[&["email"]], model_with(columns([("email", email)])))
        .run()
        .succeeded();

    run.adapter_calls().assert_called("update_columns");
    let sql = run.executed_sql();
    assert!(
        sql.contains(SET_EMAIL_TAG),
        "expected ALTER TABLE DGT DDL after policy_tags clear, got: {sql}"
    );
}
