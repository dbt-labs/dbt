//! Builds Arrow schemas from YAML column definitions.
//!
//! When a source, a model or a snapshot has `schema_origin: local`, the
//! schema of its relation is the columns of its YAML, and it is not fetched
//! from the warehouse.

use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
    sync::Arc,
};

use arrow_schema::{Field, Schema};
use dbt_adapter::sql_types::{TypeOps, TypeOpsFactory, make_arrow_field};
use dbt_adapter::{AdapterType, relation::create_relation_from_node};
use dbt_adapter_sql::types::SqlType;
use dbt_common::adapter::dialect_of;
use dbt_common::tracing::dbt_emit::emit_warn_log_message;
use dbt_common::{ErrorCode, FsResult, fs_err};
use dbt_dag::schedule::Schedule;
use dbt_frontend_common::Dialect;
use dbt_schema_store::{
    CanonicalFqn, LocalSchemaEntry,
    store::{DataStore, SchemaStore},
};
use dbt_schemas::schemas::{InternalDbtNodeAttributes, Nodes, dbt_column::DbtColumnRef};
use dbt_telemetry::NodeType;

use crate::static_analysis_buckets::build_refresh_intervals;

/// One declared column, as an Arrow field.
///
/// A type string must be converted by the code that converts the answer of
/// the warehouse, or the two disagree. On Snowflake, the SQL frontend reads a
/// `timestamp_ntz` only in the form that
/// `TypeOps::parse_into_nullable_arrow_type` gives it. `SqlType::to_field`
/// gives a bare Arrow timestamp, and a function that takes the declared column
/// then rejects it.
fn declared_field(
    type_ops: &dyn TypeOps,
    column_name: String,
    data_type: &str,
    nullable: bool,
    node_label: &str,
) -> FsResult<Field> {
    make_arrow_field(type_ops, column_name, data_type, Some(nullable), None).map_err(|e| {
        fs_err!(
            ErrorCode::InvalidConfig,
            "Failed to convert data_type '{}' in {}: {}",
            data_type,
            node_label,
            e
        )
    })
}

/// The name of the Arrow field of a declared column.
///
/// `quote: true` means that the name is written as the warehouse has it, so
/// it is kept. Any other name is folded as the dialect folds an identifier
/// that is not quoted.
fn declared_column_name(column: &DbtColumnRef, dialect: Option<Dialect>) -> String {
    if column.quote == Some(true) {
        return column.name.clone();
    }
    match dialect {
        Some(dialect) => dialect
            .parse_identifier(&column.name)
            .map(|id| id.to_string())
            .unwrap_or_else(|_| column.name.clone()),
        None => column.name.clone(),
    }
}

/// Converts the YAML columns of a node to an Arrow schema.
///
/// A `data_type` that the type parser does not know is typed as text, with a
/// warning: see the comment in the body.
///
/// # Errors
///
/// - There is no column, or a column has no `data_type`. The project parser
///   rejects such a source, so this is a second line of defense.
/// - A `data_type` cannot be parsed in the dialect of the adapter.
pub fn build_declared_schema(
    columns: &[DbtColumnRef],
    type_ops: &dyn TypeOps,
    node_label: &str,
) -> FsResult<Schema> {
    if columns.is_empty() {
        return Err(fs_err!(
            ErrorCode::InvalidConfig,
            "{} has schema_origin: local but no columns defined. \
             A node with schema_origin: local must define its columns, each with a data_type.",
            node_label
        ));
    }
    let adapter_type = type_ops.adapter_type();
    let dialect = dialect_of(adapter_type);

    let fields: Vec<Field> = columns
        .iter()
        .map(|column| {
            let data_type = column.data_type.as_ref().ok_or_else(|| {
                fs_err!(
                    ErrorCode::InvalidConfig,
                    "Column '{}' in {} has schema_origin: local but no data_type defined. \
                     Every column of a node with schema_origin: local must have a data_type.",
                    column.name,
                    node_label
                )
            })?;
            let (sql_type, nullable) = SqlType::parse(adapter_type, data_type).map_err(|e| {
                fs_err!(
                    ErrorCode::InvalidConfig,
                    "Failed to parse data_type '{}' for column '{}' in {}: {}",
                    data_type,
                    column.name,
                    node_label,
                    e
                )
            })?;
            let name = declared_column_name(column, dialect);
            // `SqlType::parse` does not reject a spelling that it does not
            // know: it returns `Other(..)`. That is a typo, or a type of the
            // warehouse that the parser has no variant for, and the two
            // cannot be told apart here. So the column is not rejected. It is
            // typed as text, which is what a schema that is read from the
            // warehouse does with such a type. The warning names the column,
            // so that a typo is seen.
            if let SqlType::Other(spelling) = &sql_type {
                emit_warn_log_message(
                    ErrorCode::UnknownDeclaredDataType,
                    format!(
                        "Unknown data_type '{data_type}' for column '{}' in {node_label}: \
                         '{spelling}' is not a type that static analysis knows for \
                         {adapter_type}. The column is analyzed as text.",
                        column.name,
                    ),
                );
                return Ok(Field::new(name, arrow_schema::DataType::Utf8, nullable));
            }
            declared_field(type_ops, name, data_type, nullable, node_label)
        })
        .collect::<FsResult<_>>()?;

    Ok(Schema::new(fields))
}

/// What an error about the declared columns of `node` calls the node.
fn node_label(node: &dyn InternalDbtNodeAttributes, nodes: &Nodes, unique_id: &str) -> String {
    match nodes.sources.get(unique_id) {
        Some(source) => format!(
            "source:{}.{}",
            source.__source_attr__.source_name, source.__common_attr__.name
        ),
        None => format!(
            "{} '{}'",
            node.resource_type().as_static_ref(),
            node.common().name
        ),
    }
}

/// Builds the schema of a node with `schema_origin: local` from its YAML
/// columns.
fn build_local_schema(
    node: &dyn InternalDbtNodeAttributes,
    nodes: &Nodes,
    cfqn: CanonicalFqn,
    unique_id: &str,
    type_ops: &dyn TypeOps,
) -> FsResult<LocalSchemaEntry> {
    let label = node_label(node, nodes, unique_id);
    let schema = build_declared_schema(&node.base().columns, type_ops, &label)?;

    Ok(LocalSchemaEntry {
        cfqn,
        unique_id: unique_id.to_string(),
        schema: Arc::new(schema),
    })
}

/// The maps of a schema store.
#[derive(Default)]
struct StoreMaps {
    /// The nodes of the selection whose schema is the result of their
    /// analysis.
    selected: HashMap<CanonicalFqn, String>,
    /// The nodes whose schema is fetched from the warehouse.
    remote_frontier: HashMap<CanonicalFqn, String>,
    /// The nodes with `schema_origin: local`, in the selection or not.
    local: HashMap<CanonicalFqn, String>,
    /// The schemas of the nodes of `local`, built from their YAML columns.
    local_schemas: Vec<LocalSchemaEntry>,
}

/// Puts each node in the maps that its `schema_origin` gives it.
///
/// | Node | In the selection | Outside the selection |
/// |---|---|---|
/// | `local` | `selected` and `local` | `local` |
/// | any other node | `selected` | `remote_frontier` |
///
/// A `local` node is in `local` also when it is in the selection: the store
/// looks in `local` first, so every node that reads it gets its YAML columns.
fn partition_by_schema_origin(
    selected_ids: &BTreeSet<String>,
    frontier_ids: &BTreeSet<String>,
    overlapping_sources: &BTreeSet<String>,
    nodes: &Nodes,
    adapter_type: AdapterType,
    type_ops_factory: &dyn TypeOpsFactory,
) -> FsResult<StoreMaps> {
    let mut maps = StoreMaps::default();
    // Every node is converted with the adapter of the run, so one converter
    // serves all of them.
    let type_ops = type_ops_factory.create(adapter_type);

    for (unique_id, is_selected) in selected_ids
        .iter()
        .map(|unique_id| (unique_id, true))
        .chain(frontier_ids.iter().map(|unique_id| (unique_id, false)))
    {
        let node: &dyn InternalDbtNodeAttributes =
            nodes.get_node(unique_id).expect("fetched from unique_id");
        let cfqn = if is_selected {
            // A relation that cannot be made is left out, as before.
            let Some(cfqn) = create_relation_from_node(adapter_type, node, None)
                .ok()
                .and_then(|relation| relation.get_canonical_fqn().ok())
            else {
                continue;
            };
            cfqn
        } else {
            create_relation_from_node(adapter_type, node, None)?.get_canonical_fqn()?
        };

        // A source that has the relation name of a seed is not in `local`:
        // the schema of the seed is the schema of that relation.
        let is_local = node.has_local_schema() && !overlapping_sources.contains(unique_id);
        if is_local {
            let schema =
                build_local_schema(node, nodes, cfqn.clone(), unique_id, type_ops.as_ref())?;
            maps.local.insert(cfqn.clone(), unique_id.clone());
            maps.local_schemas.push(schema);
        }

        if is_selected {
            maps.selected.insert(cfqn, unique_id.clone());
        } else if !is_local {
            maps.remote_frontier.insert(cfqn, unique_id.clone());
        }
    }

    Ok(maps)
}

pub fn init_schema_store(
    schedule: &Schedule<String>,
    nodes: &Nodes,
    cache_dir: &Path,
    adapter_type: AdapterType,
    extra_frontier_unique_ids: Option<&BTreeSet<String>>,
    type_ops_factory: &dyn TypeOpsFactory,
) -> FsResult<SchemaStore> {
    // Filter out unit tests and data tests from selected nodes.
    // Unit tests inherit the database/schema/alias from the model they test, which causes
    // CanonicalFqn collisions. Tests don't represent real tables/views and shouldn't be
    // in the schema store.
    let selected_ids: BTreeSet<String> = schedule
        .selected_nodes
        .iter()
        .filter(|unique_id| {
            let node: &dyn InternalDbtNodeAttributes =
                nodes.get_node(unique_id).expect("fetched from unique_id");
            // Skip unit tests and data tests - they don't have their own schema
            !matches!(node.resource_type(), NodeType::UnitTest)
        })
        .cloned()
        .collect();

    // Collect frontier unique IDs, filtering out unit tests
    let mut all_frontier_ids: BTreeSet<String> = schedule
        .frontier_nodes
        .iter()
        .filter_map(|unique_id| {
            let node = nodes.get_node(unique_id)?;
            // Skip unit tests and data tests - they don't have their own schema
            if matches!(node.resource_type(), NodeType::UnitTest) {
                return None;
            }
            Some(unique_id.clone())
        })
        .collect::<BTreeSet<String>>();

    // Merge in extra frontier IDs with deduplication and filtering
    if let Some(extra_unique_ids) = extra_frontier_unique_ids {
        for unique_id in extra_unique_ids {
            // Skip if already in frontier
            if all_frontier_ids.contains(unique_id) {
                continue;
            }
            // Skip if already selected -- Selected entries take precedence in
            // SchemaStore lookups (store.rs), so adding a redundant Frontier
            // entry only triggers an unnecessary remote schema fetch.
            if schedule.selected_nodes.contains(unique_id) {
                continue;
            }
            let Some(node) = nodes.get_node(unique_id) else {
                continue;
            };
            // Skip unit tests and data tests
            if matches!(node.resource_type(), NodeType::UnitTest) {
                continue;
            }
            all_frontier_ids.insert(unique_id.clone());
        }
    }

    let StoreMaps {
        selected,
        remote_frontier,
        local,
        local_schemas,
    } = partition_by_schema_origin(
        &selected_ids,
        &all_frontier_ids,
        &schedule.overlapping_sources,
        nodes,
        adapter_type,
        type_ops_factory,
    )?;

    // Build per-source refresh intervals
    let refresh_intervals = build_refresh_intervals(&all_frontier_ids, nodes);

    let store = SchemaStore::new(
        cache_dir.to_path_buf(),
        selected,
        remote_frontier,
        local,
        local_schemas,
        refresh_intervals,
    );

    Ok(store)
}

/// Gives a schema store that is kept from the compile before this one the
/// local nodes of the project as it is now, with their YAML columns.
///
/// [`init_schema_store`] reads them when it makes the store, and a kept store
/// does not go through it again. Without this, an edit of a properties file
/// does not reach the nodes that read the node:
///
/// * An edit of the YAML columns of a local node.
/// * An edit that gives a node `schema_origin: local`, or takes it away.
///   Without this, the readers keep the schema of the node from before the
///   edit until the store is made again.
///
/// Every node of the project that has `schema_origin: local` is local in the
/// store after this, with the exceptions that [`init_schema_store`] has: a
/// node whose relation cannot be made, and a source that has the relation of
/// a seed in the selection of the store.
pub fn refresh_local_schemas(
    store: &SchemaStore,
    nodes: &Nodes,
    adapter_type: AdapterType,
    type_ops_factory: &dyn TypeOpsFactory,
) -> FsResult<()> {
    let type_ops = type_ops_factory.create(adapter_type);
    let mut local_schemas = Vec::new();
    for (unique_id, node) in nodes.iter() {
        if !node.has_local_schema() {
            continue;
        }
        let Some(cfqn) = create_relation_from_node(adapter_type, node, None)
            .ok()
            .and_then(|relation| relation.get_canonical_fqn().ok())
        else {
            continue;
        };
        // The schema of the seed is the schema of that relation.
        let has_relation_of_selected_seed = nodes.sources.contains_key(unique_id)
            && store
                .selected_node(&cfqn)
                .is_some_and(|selected| nodes.seeds.contains_key(selected));
        if has_relation_of_selected_seed {
            continue;
        }
        local_schemas.push(build_local_schema(
            node,
            nodes,
            cfqn,
            unique_id,
            type_ops.as_ref(),
        )?);
    }
    store.set_local_nodes(local_schemas);
    Ok(())
}

pub fn init_data_store(cache_dir: &Path) -> DataStore {
    DataStore::new(cache_dir.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_schema::DataType;
    use dbt_schema_store::{SchemaOwner, SchemaStoreTrait};
    use dbt_schemas::schemas::common::{ResolvedQuoting, SchemaOrigin, SqlSchemaOrigin};
    use dbt_schemas::schemas::{CommonAttributes, DbtModel, DbtModelAttr, NodeBaseAttributes};

    fn typed_columns() -> Vec<DbtColumnRef> {
        use dbt_schemas::schemas::dbt_column::DbtColumn;
        vec![Arc::new(DbtColumn {
            name: "id".to_string(),
            data_type: Some("bigint".to_string()),
            ..Default::default()
        })]
    }

    /// `is_local`: the node has `schema_origin: local`, so it declares its
    /// columns.
    fn base(name: &str, is_local: bool) -> NodeBaseAttributes {
        NodeBaseAttributes {
            database: "db".to_string(),
            schema: "main".to_string(),
            alias: name.to_string(),
            adapter: AdapterType::DuckDB,
            columns: if is_local { typed_columns() } else { vec![] },
            ..Default::default()
        }
    }

    fn add_model(nodes: &mut Nodes, name: &str, origin: SqlSchemaOrigin) -> String {
        let unique_id = format!("model.test.{name}");
        nodes.models.insert(
            unique_id.clone(),
            Arc::new(DbtModel {
                __common_attr__: CommonAttributes {
                    unique_id: unique_id.clone(),
                    name: name.to_string(),
                    ..Default::default()
                },
                __base_attr__: base(name, origin == SqlSchemaOrigin::Local),
                __model_attr__: DbtModelAttr {
                    schema_origin: origin,
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        unique_id
    }

    fn add_source(nodes: &mut Nodes, name: &str, origin: SchemaOrigin) -> String {
        use dbt_schemas::schemas::{DbtSource, DbtSourceAttr};
        let unique_id = format!("source.test.raw.{name}");
        nodes.sources.insert(
            unique_id.clone(),
            Arc::new(DbtSource {
                __common_attr__: CommonAttributes {
                    unique_id: unique_id.clone(),
                    name: name.to_string(),
                    ..Default::default()
                },
                __base_attr__: base(name, origin == SchemaOrigin::Local),
                __source_attr__: DbtSourceAttr {
                    source_name: "raw".to_string(),
                    schema_origin: origin,
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        unique_id
    }

    fn partition(
        nodes: &Nodes,
        selected: &[&String],
        frontier: &[&String],
        overlapping_sources: &[&String],
    ) -> StoreMaps {
        let set = |ids: &[&String]| ids.iter().map(|id| (*id).clone()).collect::<BTreeSet<_>>();
        partition_by_schema_origin(
            &set(selected),
            &set(frontier),
            &set(overlapping_sources),
            nodes,
            AdapterType::DuckDB,
            &dbt_adapter::sql_types::DefaultTypeOpsFactory,
        )
        .unwrap()
    }

    fn ids(map: &HashMap<CanonicalFqn, String>) -> BTreeSet<String> {
        map.values().cloned().collect()
    }

    /// A local node is in `local` whether it is in the selection or not. In
    /// the selection it is in `selected` too. It is never fetched.
    #[test]
    fn a_local_node_is_in_the_local_map_in_and_out_of_the_selection() {
        let mut nodes = Nodes::default();
        let selected = add_model(&mut nodes, "selected_local", SqlSchemaOrigin::Local);
        let frontier = add_model(&mut nodes, "frontier_local", SqlSchemaOrigin::Local);
        let source = add_source(&mut nodes, "local_source", SchemaOrigin::Local);

        let maps = partition(&nodes, &[&selected], &[&frontier, &source], &[]);

        assert_eq!(
            ids(&maps.local),
            BTreeSet::from([selected.clone(), frontier, source])
        );
        assert_eq!(maps.local_schemas.len(), 3);
        assert_eq!(ids(&maps.selected), BTreeSet::from([selected]));
        assert!(maps.remote_frontier.is_empty());
    }

    /// A model that sets nothing, or `analysis`, is in `selected` when it is
    /// in the selection, and is fetched when it is not.
    #[test]
    fn a_model_that_is_not_local_is_fetched_only_outside_the_selection() {
        let mut nodes = Nodes::default();
        let unset = add_model(&mut nodes, "unset", SqlSchemaOrigin::default());
        let analysis = add_model(&mut nodes, "analysis", SqlSchemaOrigin::Analysis);
        let frontier = add_model(&mut nodes, "frontier", SqlSchemaOrigin::default());

        let maps = partition(&nodes, &[&unset, &analysis], &[&frontier], &[]);

        assert_eq!(ids(&maps.selected), BTreeSet::from([unset, analysis]));
        assert_eq!(ids(&maps.remote_frontier), BTreeSet::from([frontier]));
        assert!(maps.local.is_empty());
    }

    /// `remote` on a source is its default. It is handled as a source that
    /// sets nothing.
    #[test]
    fn a_source_that_sets_remote_is_a_source_that_sets_nothing() {
        let mut nodes = Nodes::default();
        let remote = add_source(&mut nodes, "remote", SchemaOrigin::Remote);
        let unset = add_source(&mut nodes, "unset", SchemaOrigin::default());

        let maps = partition(&nodes, &[], &[&remote, &unset], &[]);

        assert_eq!(ids(&maps.remote_frontier), BTreeSet::from([remote, unset]));
        assert!(maps.local.is_empty());
    }

    /// A local source that has the relation name of a seed is not in
    /// `local`: the store looks in `local` first, and the schema of that
    /// relation is the schema of the seed.
    #[test]
    fn a_local_source_with_the_relation_of_a_seed_is_not_in_the_local_map() {
        let mut nodes = Nodes::default();
        let source = add_source(&mut nodes, "customers", SchemaOrigin::Local);

        let maps = partition(&nodes, &[], &[&source], &[&source]);

        assert!(maps.local.is_empty());
        assert!(maps.local_schemas.is_empty());
        assert_eq!(ids(&maps.remote_frontier), BTreeSet::from([source]));
    }

    fn relation_of(nodes: &Nodes, unique_id: &str) -> CanonicalFqn {
        let node = nodes.get_node(unique_id).expect("the node is in `nodes`");
        create_relation_from_node(AdapterType::DuckDB, node, None)
            .unwrap()
            .get_canonical_fqn()
            .unwrap()
    }

    /// The schema store of a run that selects `selected` and reads
    /// `frontier`.
    fn store_of(
        nodes: &Nodes,
        selected: &[&String],
        frontier: &[&String],
        overlapping_sources: &[&String],
    ) -> (tempfile::TempDir, SchemaStore) {
        let set = |ids: &[&String]| ids.iter().map(|id| (*id).clone()).collect::<BTreeSet<_>>();
        let schedule = Schedule {
            selected_nodes: set(selected),
            frontier_nodes: set(frontier),
            overlapping_sources: set(overlapping_sources),
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let store = init_schema_store(
            &schedule,
            nodes,
            dir.path(),
            AdapterType::DuckDB,
            None,
            &dbt_adapter::sql_types::DefaultTypeOpsFactory,
        )
        .unwrap();
        (dir, store)
    }

    fn refresh(store: &SchemaStore, nodes: &Nodes) {
        refresh_local_schemas(
            store,
            nodes,
            AdapterType::DuckDB,
            &dbt_adapter::sql_types::DefaultTypeOpsFactory,
        )
        .unwrap();
    }

    /// A store that is kept between compiles follows the project. A node
    /// that got `schema_origin: local` after the store was made answers with
    /// its YAML columns. A node that lost it does not.
    #[test]
    fn refresh_local_schemas_follows_a_node_that_gets_or_loses_schema_origin_local() {
        let mut nodes = Nodes::default();
        let model = add_model(&mut nodes, "orders", SqlSchemaOrigin::Analysis);
        let source = add_source(&mut nodes, "customers", SchemaOrigin::Local);
        let (_dir, store) = store_of(&nodes, &[&model], &[&source], &[]);
        let model_relation = relation_of(&nodes, &model);
        let source_relation = relation_of(&nodes, &source);
        assert_eq!(store.local_relation_of(&model), None);
        assert_eq!(
            store.local_relation_of(&source),
            Some(source_relation.clone())
        );

        // The project now has the two origins the other way round.
        let mut nodes = Nodes::default();
        add_model(&mut nodes, "orders", SqlSchemaOrigin::Local);
        add_source(&mut nodes, "customers", SchemaOrigin::Remote);
        refresh(&store, &nodes);

        assert_eq!(
            store.local_relation_of(&model),
            Some(model_relation.clone())
        );
        let declared = store.get_schema(&model_relation).expect("the YAML columns");
        assert_eq!(declared.inner().field(0).name(), "id");
        assert_eq!(store.local_relation_of(&source), None);
        assert!(
            !store.exists(&source_relation),
            "the YAML columns of the source must be gone"
        );
        // The source is a node that the store fetches a schema for.
        assert_eq!(
            store.schema_owner(&source_relation),
            Some(SchemaOwner::Current(source))
        );
    }

    /// A local source that has the relation of a seed in the selection is
    /// not local when the store is made. It is not local after a refresh.
    #[test]
    fn refresh_local_schemas_leaves_out_a_source_with_the_relation_of_a_selected_seed() {
        use dbt_schemas::schemas::DbtSeed;
        let mut nodes = Nodes::default();
        let source = add_source(&mut nodes, "customers", SchemaOrigin::Local);
        let seed = "seed.test.customers".to_string();
        nodes.seeds.insert(
            seed.clone(),
            Arc::new(DbtSeed {
                __common_attr__: CommonAttributes {
                    unique_id: seed.clone(),
                    name: "customers".to_string(),
                    ..Default::default()
                },
                __base_attr__: base("customers", false),
                ..Default::default()
            }),
        );
        assert_eq!(relation_of(&nodes, &source), relation_of(&nodes, &seed));
        let (_dir, store) = store_of(&nodes, &[&seed], &[&source], &[&source]);
        assert_eq!(store.local_relation_of(&source), None);

        refresh(&store, &nodes);

        assert_eq!(store.local_relation_of(&source), None);
        assert_eq!(
            store.schema_owner(&relation_of(&nodes, &source)),
            Some(SchemaOwner::Current(seed))
        );
    }

    #[test]
    fn schema_store_preserves_node_ownership_across_adapter_casing() {
        for default_adapter in [AdapterType::DuckDB, AdapterType::Snowflake] {
            for quoting in [ResolvedQuoting::falses(), ResolvedQuoting::trues()] {
                let mut nodes = Nodes::default();
                let mut schedule = Schedule::default();
                let mut extra = BTreeSet::new();
                for adapter in [AdapterType::DuckDB, AdapterType::Snowflake] {
                    for role in ["selected", "frontier", "extra"] {
                        let name = format!("Mixed_{adapter}_{role}");
                        let unique_id = format!("model.test.{name}");
                        nodes.models.insert(
                            unique_id.clone(),
                            Arc::new(DbtModel {
                                __common_attr__: CommonAttributes {
                                    unique_id: unique_id.clone(),
                                    name: name.clone(),
                                    ..Default::default()
                                },
                                __base_attr__: NodeBaseAttributes {
                                    database: "MixedDb".to_string(),
                                    schema: "MixedSchema".to_string(),
                                    alias: name,
                                    adapter,
                                    quoting,
                                    ..Default::default()
                                },
                                ..Default::default()
                            }),
                        );
                        match role {
                            "selected" => {
                                schedule.selected_nodes.insert(unique_id);
                            }
                            "frontier" => {
                                schedule.frontier_nodes.insert(unique_id);
                            }
                            "extra" => {
                                extra.insert(unique_id);
                            }
                            _ => unreachable!(),
                        }
                    }
                }
                let dir = tempfile::tempdir().unwrap();
                let store = init_schema_store(
                    &schedule,
                    &nodes,
                    dir.path(),
                    default_adapter,
                    Some(&extra),
                    &dbt_adapter::sql_types::DefaultTypeOpsFactory,
                )
                .unwrap();
                for (unique_id, node) in &nodes.models {
                    let canonical_fqn =
                        create_relation_from_node(node.node_adapter(), node.as_ref(), None)
                            .unwrap()
                            .get_canonical_fqn()
                            .unwrap();
                    let indexed_fqn =
                        create_relation_from_node(default_adapter, node.as_ref(), None)
                            .unwrap()
                            .get_canonical_fqn()
                            .unwrap();
                    if node.node_adapter() != default_adapter && !quoting.database {
                        assert_ne!(canonical_fqn.to_string(), indexed_fqn.to_string());
                    }
                    assert_eq!(canonical_fqn, indexed_fqn);
                    assert_eq!(
                        store.schema_owner(&canonical_fqn),
                        Some(SchemaOwner::Current(unique_id.clone()))
                    );
                    let schema = Arc::new(Schema::new(vec![
                        Field::new("id", DataType::Utf8, false),
                        Field::new("name", DataType::Utf8, true),
                    ]));
                    // Analysis registers with the node adapter, which may spell the key differently.
                    store
                        .register_schema(&canonical_fqn, None, Arc::clone(&schema), true)
                        .unwrap();
                    assert_eq!(
                        store.get_schema_by_unique_id(unique_id).unwrap().inner(),
                        &schema
                    );
                    assert_eq!(store.get_schema(&indexed_fqn).unwrap().inner(), &schema);
                    assert_eq!(
                        store.schema_owner(&canonical_fqn),
                        Some(SchemaOwner::Current(unique_id.clone()))
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod declared_schema_tests {
    use super::*;
    use arrow_schema::DataType;
    use dbt_adapter::sql_types::DefaultTypeOpsFactory;
    use dbt_schemas::schemas::dbt_column::DbtColumn;

    /// The `TypeOps` of this crate's tests is the default one. It shows names,
    /// order and which columns there are. It does not show the encoding that
    /// the SQL frontend gives a Snowflake timestamp: the end-to-end tests in
    /// `dbt-cli` cover that.
    fn test_ops(adapter: AdapterType) -> Arc<dyn TypeOps> {
        DefaultTypeOpsFactory.create(adapter)
    }

    fn column(name: &str, data_type: Option<&str>) -> DbtColumnRef {
        Arc::new(DbtColumn {
            name: name.to_string(),
            data_type: data_type.map(str::to_string),
            ..Default::default()
        })
    }

    fn quoted(name: &str, data_type: &str) -> DbtColumnRef {
        Arc::new(DbtColumn {
            name: name.to_string(),
            data_type: Some(data_type.to_string()),
            quote: Some(true),
            ..Default::default()
        })
    }

    fn names(schema: &Schema) -> Vec<String> {
        schema.fields().iter().map(|f| f.name().clone()).collect()
    }

    fn build(adapter: AdapterType, columns: &[DbtColumnRef]) -> FsResult<Schema> {
        build_declared_schema(columns, test_ops(adapter).as_ref(), "source:raw.orders")
    }

    #[test]
    fn no_columns_is_an_error() {
        let err = build(AdapterType::DuckDB, &[]).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidConfig);
        assert!(err.to_string().contains("no columns defined"), "{err}");
    }

    #[test]
    fn a_column_without_a_data_type_is_an_error() {
        let columns = [column("id", Some("bigint")), column("name", None)];
        let err = build(AdapterType::DuckDB, &columns).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidConfig);
        assert!(err.to_string().contains("Column 'name'"), "{err}");
    }

    /// `select *` from a declared relation gives the columns in the order of
    /// the YAML, so the builder must not sort.
    #[test]
    fn yaml_order_is_preserved() {
        let columns = [
            column("zulu", Some("varchar")),
            column("alpha", Some("varchar")),
            column("mike", Some("varchar")),
        ];
        let schema = build(AdapterType::DuckDB, &columns).unwrap();
        assert_eq!(names(&schema), vec!["zulu", "alpha", "mike"]);
    }

    #[test]
    fn snowflake_folds_unquoted_names_to_upper_case() {
        let columns = [column("Order_Id", Some("number(38,0)"))];
        let schema = build(AdapterType::Snowflake, &columns).unwrap();
        assert_eq!(names(&schema), vec!["ORDER_ID"]);
    }

    /// The warehouse has a quoted name exactly as it is written. Upper-casing
    /// every Snowflake column would change it.
    #[test]
    fn quote_true_keeps_a_mixed_case_name_exactly() {
        let columns = [
            quoted("Order_Id", "number(38,0)"),
            column("amount", Some("number(38,2)")),
        ];
        let schema = build(AdapterType::Snowflake, &columns).unwrap();
        assert_eq!(names(&schema), vec!["Order_Id", "AMOUNT"]);
    }

    /// Not every dialect folds. DuckDB keeps the case of a name that is not
    /// quoted, so the builder asks the dialect.
    #[test]
    fn duckdb_preserves_the_case_an_unquoted_name_was_written_in() {
        let columns = [column("Order_Id", Some("bigint"))];
        let schema = build(AdapterType::DuckDB, &columns).unwrap();
        assert_eq!(names(&schema), vec!["Order_Id"]);
    }

    #[test]
    fn each_warehouse_keeps_its_own_type_vocabulary() {
        let cases = [
            (AdapterType::Snowflake, "number(38,0)"),
            (AdapterType::Bigquery, "int64"),
            (AdapterType::DuckDB, "bigint"),
        ];
        for (adapter, spelling) in cases {
            let schema = build(adapter, &[column("n", Some(spelling))]).unwrap();
            assert!(
                !matches!(schema.field(0).data_type(), DataType::Utf8),
                "{adapter} {spelling} must not degrade to a string"
            );
        }
    }

    /// `SqlType::parse` does not fail on a spelling that it does not know. It
    /// returns `Other(..)` for a typo and for a type of the warehouse that the
    /// parser has no variant for. The builder cannot tell the two apart, so it
    /// does not reject the column. It types it as text, which is what a schema
    /// that is read from the warehouse does with such a type.
    #[test]
    fn a_data_type_that_is_not_known_is_typed_as_text() {
        for (adapter, data_type) in [
            (AdapterType::Snowflake, "nubmer(38,2)"),
            (AdapterType::Postgres, "inet"),
            (AdapterType::DuckDB, "not_a_type"),
        ] {
            let columns = [
                column("order_id", Some("integer")),
                column("amount", Some(data_type)),
            ];
            let schema = build(adapter, &columns)
                .unwrap_or_else(|err| panic!("{adapter} {data_type}: {err}"));
            assert_eq!(schema.fields().len(), 2, "{adapter} {data_type}");
            assert_eq!(
                schema.field(1).data_type(),
                &DataType::Utf8,
                "{adapter} {data_type}"
            );
        }
    }
}
