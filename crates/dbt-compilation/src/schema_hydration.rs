use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use dbt_adapter::adapter::adapter_impl::relation_has_name;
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
    /// Whether the command executes the SQL of the nodes that it renders
    /// (`FsCommand::executes_node_sql`).
    pub executes_sql: bool,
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

/// Warms the relation cache for the `get_relation` calls recorded at parse time,
/// so the renders that follow hit a warm cache instead of listing a schema each.
///
/// When the command executes no SQL (`executes_sql` is false), the relation of
/// a node with `schema_origin: local` is not warmed for that node:
/// `Adapter::get_relation` answers the node from its YAML before it reads the
/// cache. `is_incremental()` makes this call in every incremental model.
pub async fn hydrate_selected_get_relations(
    adapter_store: &AdapterStore,
    schedule: &Schedule<String>,
    resolver_state: &ResolverState,
    state: &SchemaHydrationState,
    scope: SchemaHydrationScope,
    infer_schemas: bool,
    executes_sql: bool,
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
        executes_sql,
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
    executes_sql: bool,
) -> Vec<(AdapterType, Vec<Arc<dyn BaseRelation>>)> {
    let recorded = get_relation_calls
        .iter()
        .filter(|(node_id, _)| selected_nodes.contains(*node_id))
        .flat_map(|(node_id, relations)| {
            let caller = nodes.get_node(node_id);
            let owner = caller.map_or(run_adapter, |caller| {
                schema_warehouse_adapter_type(caller, run_adapter)
            });
            // `Adapter::get_relation` answers this caller about its own relation
            // from its YAML, so that relation is not warmed.
            let local_caller = caller.filter(|caller| !executes_sql && caller.has_local_schema());
            relations
                .iter()
                .filter(move |relation| {
                    local_caller.is_none_or(|caller| {
                        let base = caller.base();
                        !relation_has_name(
                            relation.as_ref(),
                            &base.database,
                            &base.schema,
                            &base.alias,
                        )
                    })
                })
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
    use dbt_schemas::schemas::common::{DbtMaterialization, SqlSchemaOrigin};
    use dbt_schemas::schemas::relations::DEFAULT_RESOLVED_QUOTING;
    use dbt_schemas::schemas::{DbtModel, DbtModelAttr, NodeBaseAttributes};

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
            false,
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
        let groups = selected_get_relations_by_adapter(
            &calls,
            &nodes,
            &selected,
            Snowflake,
            &[Snowflake],
            false,
        );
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

    /// An incremental model `m` whose relation is `db.sch.m`.
    fn incremental_model(schema_origin: SqlSchemaOrigin) -> Nodes {
        let mut nodes = Nodes::default();
        nodes.models.insert(
            "m".to_string(),
            Arc::new(DbtModel {
                __base_attr__: NodeBaseAttributes {
                    adapter: AdapterType::Snowflake,
                    database: "db".to_string(),
                    schema: "sch".to_string(),
                    alias: "m".to_string(),
                    materialized: DbtMaterialization::Incremental,
                    ..Default::default()
                },
                __model_attr__: DbtModelAttr {
                    schema_origin,
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        nodes
    }

    /// What is warmed when `m` asks about its own relation `db.sch.m`, as
    /// `is_incremental()` does, and about `db.sch.other`.
    fn warmed_for_model(nodes: &Nodes, executes_sql: bool) -> Vec<String> {
        use AdapterType::Snowflake;
        let calls = GetRelationCalls::from([(
            "m".to_string(),
            vec![relation(Snowflake, "M"), relation(Snowflake, "other")],
        )]);
        let selected = BTreeSet::from(["m".to_string()]);
        let groups = selected_get_relations_by_adapter(
            &calls,
            nodes,
            &selected,
            Snowflake,
            &[Snowflake],
            executes_sql,
        );
        identifiers(&groups)
            .into_iter()
            .flat_map(|(_, identifiers)| identifiers)
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn the_own_relation_of_a_model_that_is_not_local_is_warmed() {
        let nodes = incremental_model(SqlSchemaOrigin::Analysis);
        for executes_sql in [false, true] {
            assert_eq!(warmed_for_model(&nodes, executes_sql), ["M", "other"]);
        }
    }

    #[test]
    fn the_own_relation_of_a_local_model_is_warmed_only_when_sql_is_executed() {
        let nodes = incremental_model(SqlSchemaOrigin::Local);
        assert_eq!(warmed_for_model(&nodes, false), ["other"]);
        assert_eq!(warmed_for_model(&nodes, true), ["M", "other"]);
    }

    #[test]
    fn a_relation_with_the_name_of_a_local_model_in_another_database_is_warmed() {
        use AdapterType::Snowflake;
        let nodes = incremental_model(SqlSchemaOrigin::Local);
        let in_another_database: Arc<dyn BaseRelation> = do_create_relation(
            Snowflake,
            "another_db".to_string(),
            "sch".to_string(),
            Some("m".to_string()),
            None,
            DEFAULT_RESOLVED_QUOTING,
        )
        .unwrap()
        .into();
        let calls = GetRelationCalls::from([("m".to_string(), vec![in_another_database])]);
        let selected = BTreeSet::from(["m".to_string()]);
        let groups = selected_get_relations_by_adapter(
            &calls,
            &nodes,
            &selected,
            Snowflake,
            &[Snowflake],
            false,
        );
        assert_eq!(identifiers(&groups), vec![(Snowflake, vec!["m"])]);
    }
}
