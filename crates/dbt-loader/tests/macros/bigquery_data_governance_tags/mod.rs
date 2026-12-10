//! Tests of the BigQuery macros that apply column-level `data_governance_tags`.

mod alter_column_sql;
mod create_ddl;
mod persist_docs;

use std::collections::BTreeMap;
use std::sync::Arc;

use dbt_adapter::relation::RelationObject;
use dbt_adapter_core::AdapterType;
use dbt_common::FsResult;
use dbt_jinja_utils::mock_object::MockJinjaObject;
use dbt_schemas_core::dbt_types::RelationType;
use minijinja::Value;

use crate::macro_test_harness::{MacroTestHarness, MacroTestHarnessBuilder};

const DATA_CLASS: &str = "my-project/data_class";
const POLICY_TAG: &str = "projects/p/locations/us/taxonomies/1/policyTags/2";

fn harness_builder() -> MacroTestHarnessBuilder {
    MacroTestHarness::for_adapter(AdapterType::Bigquery)
        .load_all_macros()
        .with_stub_functions()
}

fn build_harness() -> MacroTestHarness {
    harness_builder().build().expect("harness should build")
}

/// Makes `adapter.quote` wrap a column name in backticks.
fn quote_with_backticks(harness: &MacroTestHarness) {
    harness.mock().on("quote", |args| {
        Ok(Value::from(format!(
            "`{}`",
            args[0].as_str().expect("column name")
        )))
    });
}

/// The `customers` relation of the given type, as the Jinja `relation` argument.
fn customers_relation(harness: &MacroTestHarness, relation_type: RelationType) -> Value {
    let relation = harness.relation("test-db", "test_schema", "customers", Some(relation_type));
    RelationObject::new(relation).into_value()
}

/// `data_governance_tags` in the list form `[{key, value}]`. An empty list clears the tags.
fn tag_list(entries: &[(&str, &str)]) -> Value {
    let items: Vec<BTreeMap<&str, &str>> = entries
        .iter()
        .map(|(key, value)| BTreeMap::from([("key", *key), ("value", *value)]))
        .collect();
    Value::from_serialize(items)
}

/// `data_governance_tags` as the empty mapping `{}`, which also clears the tags.
fn empty_tag_map() -> Value {
    Value::from_serialize(BTreeMap::<&str, &str>::new())
}

/// A column from its properties, as it appears in `model.columns`.
fn column<const N: usize>(properties: [(&str, Value); N]) -> Value {
    Value::from_serialize(BTreeMap::from(properties))
}

/// A column that declares nothing but `data_governance_tags`.
fn tagged(entries: &[(&str, &str)]) -> Value {
    column([("data_governance_tags", tag_list(entries))])
}

/// Columns by name, as `model.columns` or as the column dict of a macro.
fn columns<const N: usize>(columns: [(&str, Value); N]) -> Value {
    Value::from_serialize(BTreeMap::from(columns))
}

/// A model that declares nothing but columns.
fn model_with(columns: Value) -> Value {
    Value::from_serialize(BTreeMap::from([("columns", columns)]))
}

/// The `contract` config of a model.
fn contract(enforced: bool) -> Value {
    Value::from_serialize(BTreeMap::from([("enforced", enforced)]))
}

/// A `config` object whose `get('contract')` returns `contract`. Every other key returns the
/// default that the caller passes.
fn config_with_contract(contract: Value) -> Arc<MockJinjaObject> {
    let config = Arc::new(MockJinjaObject::new());
    config.on("get", move |args| {
        match args.first().and_then(|key| key.as_str()) {
            Some("contract") => Ok(contract.clone()),
            _ => Ok(args.get(1).cloned().unwrap_or(Value::UNDEFINED)),
        }
    });
    config
}
