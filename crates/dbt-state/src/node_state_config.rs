use dbt_common::tracing::dbt_emit::emit_trace_log_message;
use dbt_schemas::schemas::{
    DbtModel, DbtSeed, DbtSnapshot, DbtTest, InternalDbtNodeAttributes, Nodes,
};
use std::collections::{BTreeMap, BTreeSet};

/// `compare_unrendered_code`, honored by models and snapshots (via `ModelState`) and data tests
/// (via `DataTestState`).
fn compare_unrendered_code_for_node(node: &dyn InternalDbtNodeAttributes) -> Option<bool> {
    let any = node.as_any();
    if let Some(model) = any.downcast_ref::<DbtModel>() {
        return model
            .__model_attr__
            .state
            .as_ref()
            .and_then(|s| s.compare_unrendered_code);
    }
    if let Some(snapshot) = any.downcast_ref::<DbtSnapshot>() {
        return snapshot
            .__snapshot_attr__
            .state
            .as_ref()
            .and_then(|s| s.compare_unrendered_code);
    }
    any.downcast_ref::<DbtTest>()
        .and_then(|test| test.__test_attr__.state.as_ref())
        .and_then(|state| state.compare_unrendered_code)
}

/// Per-node override for the service's `compare_unrendered_code` wire flag. The node config
/// wins over the service default, otherwise the default stands.
pub fn resolve_compare_unrendered_code(
    node: &dyn InternalDbtNodeAttributes,
    service_default: bool,
) -> bool {
    let node_override = compare_unrendered_code_for_node(node);
    let resolved = node_override.unwrap_or(service_default);

    // Logs the override separately from the result so a surprising `false` distinguishes
    // "the node never set it" from "the service default lost to an explicit node value".
    emit_trace_log_message(|| {
        format!(
            "dbt State compare_unrendered_code={resolved} for node {} (node config {}, service default {service_default})",
            node.unique_id(),
            match node_override {
                Some(v) => v.to_string(),
                None => "unset".to_owned(),
            },
        )
    });

    resolved
}

/// `compare_selected_columns`, honored by models and snapshots (via `ModelState`) and data tests
/// (via `DataTestState`).
fn compare_selected_columns_for_node(node: &dyn InternalDbtNodeAttributes) -> Option<bool> {
    let any = node.as_any();
    if let Some(model) = any.downcast_ref::<DbtModel>() {
        return model
            .__model_attr__
            .state
            .as_ref()
            .and_then(|s| s.compare_selected_columns);
    }
    if let Some(snapshot) = any.downcast_ref::<DbtSnapshot>() {
        return snapshot
            .__snapshot_attr__
            .state
            .as_ref()
            .and_then(|s| s.compare_selected_columns);
    }
    any.downcast_ref::<DbtTest>()
        .and_then(|test| test.__test_attr__.state.as_ref())
        .and_then(|state| state.compare_selected_columns)
}

/// Per-node override for the service's `compare_selected_columns` default. The node config
/// wins over the service default, otherwise the default stands.
pub fn resolve_compare_selected_columns(
    node: &dyn InternalDbtNodeAttributes,
    service_default: bool,
) -> bool {
    let node_override = compare_selected_columns_for_node(node);
    let resolved = node_override.unwrap_or(service_default);

    emit_trace_log_message(|| {
        format!(
            "dbt State compare_selected_columns={resolved} for node {} (node config {}, service default {service_default})",
            node.unique_id(),
            match node_override {
                Some(v) => v.to_string(),
                None => "unset".to_owned(),
            },
        )
    });

    resolved
}

/// `state.enabled`, honored by models, snapshots, seeds and data tests.
fn state_enabled_for_node(node: &dyn InternalDbtNodeAttributes) -> Option<bool> {
    let any = node.as_any();
    if let Some(model) = any.downcast_ref::<DbtModel>() {
        return model.__model_attr__.state.as_ref().and_then(|s| s.enabled);
    }
    if let Some(snapshot) = any.downcast_ref::<DbtSnapshot>() {
        return snapshot
            .__snapshot_attr__
            .state
            .as_ref()
            .and_then(|s| s.enabled);
    }
    if let Some(seed) = any.downcast_ref::<DbtSeed>() {
        return seed.__seed_attr__.state.as_ref().and_then(|s| s.enabled);
    }
    any.downcast_ref::<DbtTest>()
        .and_then(|test| test.__test_attr__.state.as_ref())
        .and_then(|state| state.enabled)
}

/// Maps each of `ids` that dbt State must not decide for to the unique_id of the node that disabled
/// it: itself when it sets `state.enabled: false`, otherwise the top of the disabled subtree
/// above it. A downstream `enabled: true` never re-enables. Walks the full graph through
/// `depends_on`, since the schedule only covers selected nodes and their direct upstreams.
pub fn resolve_state_disabled_by(
    nodes: &Nodes,
    ids: &BTreeSet<String>,
) -> BTreeMap<String, String> {
    fn disabled_by(
        nodes: &Nodes,
        id: &str,
        memo: &mut BTreeMap<String, Option<String>>,
    ) -> Option<String> {
        if let Some(cached) = memo.get(id) {
            return cached.clone();
        }
        // Guards against a cycle; overwritten below.
        memo.insert(id.to_owned(), None);
        let node = nodes.get_node(id)?;
        let result = if state_enabled_for_node(node) == Some(false) {
            Some(node.unique_id().to_owned())
        } else {
            let mut parents = node.base().depends_on.nodes.clone();
            parents.sort();
            parents
                .iter()
                .find_map(|parent| disabled_by(nodes, parent, memo))
        };
        memo.insert(id.to_owned(), result.clone());
        result
    }

    let mut memo = BTreeMap::new();
    ids.iter()
        .filter_map(|id| Some((id.clone(), disabled_by(nodes, id, &mut memo)?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbt_schemas::schemas::properties::{DataTestState, ModelState, SeedState};
    use std::sync::Arc;

    fn model_state(compare_selected_columns: Option<bool>) -> ModelState {
        ModelState {
            lag_tolerance: None,
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns,
            enabled: None,
        }
    }

    fn model(name: &str, enabled: Option<bool>, parents: &[&str]) -> DbtModel {
        let mut model = DbtModel::default();
        model.__common_attr__.unique_id = format!("model.pkg.{name}");
        model.__base_attr__.depends_on.nodes = parents.iter().map(|p| p.to_string()).collect();
        model.__model_attr__.state = Some(ModelState {
            enabled,
            ..model_state(None)
        });
        model
    }

    fn nodes_of(models: Vec<DbtModel>) -> Nodes {
        let mut nodes = Nodes::default();
        for model in models {
            nodes
                .models
                .insert(model.__common_attr__.unique_id.clone(), Arc::new(model));
        }
        nodes
    }

    fn all_ids(nodes: &Nodes) -> BTreeSet<String> {
        nodes
            .models
            .keys()
            .chain(nodes.seeds.keys())
            .cloned()
            .collect()
    }

    #[test]
    fn state_disabled_by_cascades_and_ignores_downstream_enabled() {
        let nodes = nodes_of(vec![
            model("a", None, &[]),
            model("b", Some(false), &["model.pkg.a"]),
            // `enabled: true` below a disabled node is ignored.
            model("c", Some(true), &["model.pkg.b"]),
            // The top of the subtree is named through several levels.
            model("d", None, &["model.pkg.c"]),
            model("e", None, &["model.pkg.d", "model.pkg.a"]),
        ]);
        let disabled = resolve_state_disabled_by(&nodes, &all_ids(&nodes));
        let expected: BTreeMap<String, String> = ["b", "c", "d", "e"]
            .iter()
            .map(|n| (format!("model.pkg.{n}"), "model.pkg.b".to_owned()))
            .collect();
        assert_eq!(disabled, expected);
    }

    #[test]
    fn state_disabled_by_diamond_is_stable() {
        // `d` has two disabled parents; the sorted-first parent's value wins.
        let nodes = nodes_of(vec![
            model("root", None, &[]),
            model("x", Some(false), &["model.pkg.root"]),
            model("y", Some(false), &["model.pkg.root"]),
            model("d", None, &["model.pkg.y", "model.pkg.x"]),
        ]);
        let disabled = resolve_state_disabled_by(&nodes, &all_ids(&nodes));
        assert_eq!(
            disabled.get("model.pkg.d").map(String::as_str),
            Some("model.pkg.x")
        );
        assert!(!disabled.contains_key("model.pkg.root"));
    }

    #[test]
    fn state_disabled_by_disabled_seed_at_root() {
        let mut seed = DbtSeed::default();
        seed.__common_attr__.unique_id = "seed.pkg.countries".to_owned();
        seed.__seed_attr__.state = Some(SeedState {
            execute_hooks_on_any_reuse: None,
            ignore_external_modifications: None,
            enabled: Some(false),
        });
        let mut nodes = nodes_of(vec![model("m", None, &["seed.pkg.countries"])]);
        nodes
            .seeds
            .insert(seed.__common_attr__.unique_id.clone(), Arc::new(seed));

        let disabled = resolve_state_disabled_by(&nodes, &all_ids(&nodes));
        assert_eq!(disabled.len(), 2);
        assert_eq!(disabled["seed.pkg.countries"], "seed.pkg.countries");
        assert_eq!(disabled["model.pkg.m"], "seed.pkg.countries");
    }

    #[test]
    fn resolve_compare_selected_columns_prefers_node_over_default() {
        let mut model = DbtModel::default();
        model.__model_attr__.state = Some(model_state(Some(false)));
        assert!(!resolve_compare_selected_columns(&model, true));

        let mut test = DbtTest::default();
        test.__test_attr__.state = Some(DataTestState {
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            compare_unrendered_code: None,
            compare_selected_columns: Some(true),
            enabled: None,
        });
        assert!(resolve_compare_selected_columns(&test, false));

        let mut snapshot = DbtSnapshot::default();
        snapshot.__snapshot_attr__.state = Some(model_state(None));
        assert!(resolve_compare_selected_columns(&snapshot, true));
    }
}
