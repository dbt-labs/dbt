use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use dbt_adapter::cache::hydrate_relation_caches_if_not_already_cached;
use dbt_adapter::engine::SidecarClient;
use dbt_adapter::relation::do_create_relation;
use dbt_adapter::{AdapterStore, AdapterType};
use dbt_common::FsError;
use dbt_common::FsResult;
use dbt_common::cancellation::CancellationToken;
use dbt_common::io_args::EvalArgs;
use dbt_common::io_args::FsCommand;
use dbt_common::io_args::IoArgs;
use dbt_common::io_args::StaticAnalysisKind;
use dbt_common::tracing::dbt_emit::emit_debug_log_message;
use dbt_dag::schedule::Schedule;
use dbt_defer::DeferState;
use dbt_schema_store::store::SchemaStore;
use dbt_schemas::schemas::Nodes;
use dbt_schemas::schemas::common::ResolvedQuoting;
use dbt_schemas::schemas::profiles::Execute;
use dbt_schemas::schemas::relations::base::BaseRelation;
use dbt_schemas::state::{GetRelationCalls, ResolverState};
use dbt_tasks_core::context::{group_by_fetch_adapter, schema_warehouse_adapter_type};
use dbt_tasks_core::metricflow::MetricflowClient;
use dbt_tasks_core::static_analysis_buckets::StaticAnalysisBuckets;

use crate::config::CompilationConfig;

#[derive(Clone)]
pub struct SchemaHydrationArgs<'a> {
    pub io: &'a IoArgs,
    pub global_static_analysis: Option<StaticAnalysisKind>,
    pub execute_mode: Execute,
    pub scope: SchemaHydrationScope,
    /// `--infer-schemas`: a node whose schema we failed to download should
    /// stay eligible for static analysis instead of having it disabled, so
    /// binding can fall back to inferring the schema from usage.
    pub infer_schemas: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SchemaHydrationScope {
    FrontierOnly,
    Full,
}

#[derive(Clone)]
pub struct SchemaHydrationDownloadWarning {
    pub err: Arc<FsError>,
    pub unique_id: String,
}

#[derive(Clone, Default)]
pub struct SchemaHydrationState {
    pub fetched_schema_fqns: HashSet<String>,
    pub download_warnings_by_fqn: HashMap<String, SchemaHydrationDownloadWarning>,
}

#[async_trait::async_trait]
pub trait SchemaHydrator: Send + Sync {
    async fn hydrate_schemas(
        self: Box<Self>,
        arg: &EvalArgs,
        schedule: &Schedule<String>,
        resolved_state: &mut ResolverState,
        schema_hydration_state: &mut SchemaHydrationState,
        defer_state: &mut DeferState,
        token: CancellationToken,
    ) -> FsResult<Box<dyn StaticAnalysisBuckets>>;
}

pub trait SchemaHydratorFactory: Send + Sync {
    fn create(
        &self,
        adapter_store: Arc<AdapterStore>,
        execute_mode: Execute,
        compilation_config: CompilationConfig,
        schema_store: Arc<SchemaStore>,
        sidecar_client: Option<Arc<dyn SidecarClient>>,
        metricflow_server_client: Option<Arc<dyn MetricflowClient>>,
    ) -> Box<dyn SchemaHydrator>;
}

pub fn should_hydrate_schemas(arg: &EvalArgs) -> bool {
    arg.command != FsCommand::Seed
        && arg.command != FsCommand::Clone
        && arg.command != FsCommand::RunOperation
        && arg.command != FsCommand::Extension("compare")
        && arg.command != FsCommand::Extension("pull")
        && (arg.command != FsCommand::Compile || arg.introspect)
}

pub async fn hydrate_selected_get_relations(
    adapter_store: &AdapterStore,
    schedule: &Schedule<String>,
    resolver_state: &ResolverState,
    state: &SchemaHydrationState,
    scope: SchemaHydrationScope,
    infer_schemas: bool,
) {
    if infer_schemas || scope == SchemaHydrationScope::FrontierOnly {
        return;
    }
    let mut groups = Vec::new();
    for (owner, relations) in selected_get_relations_by_adapter(
        &resolver_state.get_relation_calls,
        &resolver_state.nodes,
        &schedule.selected_nodes,
        adapter_store.run_adapter_type(),
        adapter_store.declared(),
    ) {
        // An adapter that cannot be built warms nothing, as a failed listing does.
        let group_adapter = match adapter_store.get(owner) {
            Ok(group_adapter) => group_adapter,
            Err(err) => {
                emit_debug_log_message(format!("not warming the {owner} relation cache: {err}"));
                continue;
            }
        };
        let relations = relations
            .iter()
            .filter_map(|relation| {
                relation_for_adapter(relation, owner, group_adapter.engine().quoting())
            })
            .filter(|relation| !state.fetched_schema_fqns.contains(&relation.semantic_fqn()))
            .collect::<Vec<_>>();
        groups.push((group_adapter, relations));
    }
    let _ =
        hydrate_relation_caches_if_not_already_cached(&groups, "downloading referenced relations")
            .await;
}

/// Selected nodes' recorded `get_relation` targets, by the adapter whose relation cache the
/// calling node reads: the run adapter's first, then declaration order.
fn selected_get_relations_by_adapter(
    get_relation_calls: &GetRelationCalls,
    nodes: &Nodes,
    selected_nodes: &BTreeSet<String>,
    run_adapter: AdapterType,
    declared: &[AdapterType],
) -> Vec<(AdapterType, Vec<Arc<dyn BaseRelation>>)> {
    let recorded = get_relation_calls
        .iter()
        .filter(|(node_id, _)| selected_nodes.contains(*node_id))
        .flat_map(|(node_id, relations)| {
            let owner = nodes.get_node(node_id).map_or(run_adapter, |caller| {
                schema_warehouse_adapter_type(caller, run_adapter)
            });
            relations
                .iter()
                .map(move |relation| (owner, Arc::clone(relation)))
        })
        .collect();
    group_by_fetch_adapter(recorded, run_adapter, declared)
}

/// `relation` as `adapter_type` spells it under `quoting`; itself when it is that adapter's,
/// none when it cannot be spelled.
fn relation_for_adapter(
    relation: &Arc<dyn BaseRelation>,
    adapter_type: AdapterType,
    quoting: ResolvedQuoting,
) -> Option<Arc<dyn BaseRelation>> {
    if relation.adapter_type() == adapter_type {
        return Some(Arc::clone(relation));
    }
    // A ClickHouse relation keeps no database, so another adapter's spelling cannot be built.
    if relation.adapter_type() == AdapterType::ClickHouse {
        return None;
    }
    do_create_relation(
        adapter_type,
        relation.database().unwrap_or_default().to_string(),
        relation.schema().unwrap_or_default().to_string(),
        relation.identifier().map(str::to_string),
        None,
        quoting,
    )
    .ok()
    .map(Arc::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbt_adapter::metadata::CatalogAndSchema;
    use dbt_schemas::schemas::relations::DEFAULT_RESOLVED_QUOTING;
    use dbt_schemas::schemas::{DbtModel, NodeBaseAttributes};

    fn relation(adapter_type: AdapterType, identifier: &str) -> Arc<dyn BaseRelation> {
        do_create_relation(
            adapter_type,
            "db".to_string(),
            "sch".to_string(),
            Some(identifier.to_string()),
            None,
            DEFAULT_RESOLVED_QUOTING,
        )
        .unwrap()
        .into()
    }

    fn nodes_on(adapters: &[(&str, AdapterType)]) -> Nodes {
        let mut nodes = Nodes::default();
        for (unique_id, adapter) in adapters {
            nodes.models.insert(
                unique_id.to_string(),
                Arc::new(DbtModel {
                    __base_attr__: NodeBaseAttributes {
                        adapter: *adapter,
                        ..Default::default()
                    },
                    ..Default::default()
                }),
            );
        }
        nodes
    }

    fn identifiers(
        groups: &[(AdapterType, Vec<Arc<dyn BaseRelation>>)],
    ) -> Vec<(AdapterType, Vec<&str>)> {
        groups
            .iter()
            .map(|(adapter_type, relations)| {
                let identifiers = relations
                    .iter()
                    .map(|relation| relation.identifier().unwrap())
                    .collect();
                (*adapter_type, identifiers)
            })
            .collect()
    }

    #[test]
    fn get_relation_calls_warm_the_callers_adapter() {
        use AdapterType::{DuckDB, LakeCompute, Snowflake};
        let nodes = nodes_on(&[
            ("duck", DuckDB),
            ("lc", LakeCompute),
            ("sf", Snowflake),
            ("unselected", DuckDB),
        ]);
        // Parse records every call with the default adapter's relation type.
        let calls = GetRelationCalls::from([
            ("duck".to_string(), vec![relation(Snowflake, "a")]),
            ("lc".to_string(), vec![relation(Snowflake, "b")]),
            (
                "sf".to_string(),
                vec![relation(Snowflake, "c"), relation(Snowflake, "d")],
            ),
            ("unselected".to_string(), vec![relation(Snowflake, "e")]),
            // A caller that is not in `nodes` falls back to the run adapter.
            ("gone".to_string(), vec![relation(Snowflake, "f")]),
        ]);
        let selected = BTreeSet::from(["duck", "gone", "lc", "sf"].map(String::from));
        let groups = selected_get_relations_by_adapter(
            &calls,
            &nodes,
            &selected,
            Snowflake,
            &[DuckDB, Snowflake],
        );
        assert_eq!(
            identifiers(&groups),
            vec![(Snowflake, vec!["f", "b", "c", "d"]), (DuckDB, vec!["a"])]
        );
    }

    #[test]
    fn a_single_adapter_project_warms_one_group_with_the_recorded_relations() {
        use AdapterType::Snowflake;
        let nodes = nodes_on(&[("m1", Snowflake), ("m2", Snowflake)]);
        let (a, b) = (relation(Snowflake, "a"), relation(Snowflake, "b"));
        let calls = GetRelationCalls::from([
            ("m1".to_string(), vec![Arc::clone(&a)]),
            ("m2".to_string(), vec![Arc::clone(&b)]),
        ]);
        let selected = BTreeSet::from(["m1", "m2"].map(String::from));
        let groups =
            selected_get_relations_by_adapter(&calls, &nodes, &selected, Snowflake, &[Snowflake]);
        assert_eq!(identifiers(&groups), vec![(Snowflake, vec!["a", "b"])]);
        // The run adapter's own relations are passed on as recorded.
        let kept = relation_for_adapter(&a, Snowflake, DEFAULT_RESOLVED_QUOTING).unwrap();
        assert!(Arc::ptr_eq(&kept, &a));
    }

    #[test]
    fn a_recorded_relation_is_respelled_for_the_adapter_it_warms() {
        use AdapterType::{DuckDB, Snowflake};
        // As parse records a DuckDB node's call on a Snowflake default: unquoted, so folded.
        let unquoted = ResolvedQuoting {
            database: false,
            schema: false,
            identifier: false,
        };
        let recorded: Arc<dyn BaseRelation> = do_create_relation(
            Snowflake,
            "db".to_string(),
            "sch".to_string(),
            Some("duck_seed".to_string()),
            None,
            unquoted,
        )
        .unwrap()
        .into();
        let respelled = relation_for_adapter(&recorded, DuckDB, DEFAULT_RESOLVED_QUOTING).unwrap();
        assert_eq!(respelled.adapter_type(), DuckDB);
        // The key the DuckDB adapter's own lookup builds for the same coordinates.
        assert_eq!(
            respelled.semantic_fqn(),
            relation(DuckDB, "duck_seed").semantic_fqn()
        );
        assert_ne!(respelled.semantic_fqn(), recorded.semantic_fqn());
        assert_ne!(
            CatalogAndSchema::from(&respelled).to_string(),
            CatalogAndSchema::from(&recorded).to_string()
        );
    }

    #[test]
    fn a_relation_recorded_by_clickhouse_warms_no_other_adapter() {
        use AdapterType::{ClickHouse, DuckDB};
        let recorded = relation(ClickHouse, "duck_seed");
        assert!(relation_for_adapter(&recorded, DuckDB, DEFAULT_RESOLVED_QUOTING).is_none());
        // ClickHouse's own group still gets it as recorded.
        let kept = relation_for_adapter(&recorded, ClickHouse, DEFAULT_RESOLVED_QUOTING).unwrap();
        assert!(Arc::ptr_eq(&kept, &recorded));
    }
}
