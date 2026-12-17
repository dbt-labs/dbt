use std::collections::BTreeMap;
use std::sync::Arc;

use dbt_adapter_core::AdapterType;
use dbt_adbc::Backend;
use dbt_auth::AdapterConfig;
use dbt_auth::Auth;
use dbt_auth::auth_for_backend;
use dbt_common::FsResult;
use dbt_common::cancellation::CancellationToken;
use dbt_common::io_args::ReplayMode;
use dbt_schema_store::SchemaStoreTrait;
use dbt_schemas::schemas::InternalDbtNodeAttributes;
use dbt_schemas::schemas::common::ResolvedQuoting;
use dbt_schemas::schemas::project::QueryComment;
use dbt_schemas::schemas::relations::base::BaseRelation;
use dbt_schemas_core::dbt_cloud::ResolvedCloudConfig;
use dbt_schemas_core::dbt_types::RelationType;
use minijinja::Value;

use crate::Adapter;
use crate::AdapterEngine;
use crate::cache::RelationCache;
use crate::engine::AdbcEngine;
use crate::engine::RecordReplayEngine;
use crate::engine::query_comment::QueryCommentConfig;
use crate::relation::do_create_relation;
use crate::sql_types::TypeOpsFactory;
use crate::stmt_splitter::StmtSplitter;

use super::AdapterImpl;

pub fn backend_of(adapter_type: AdapterType) -> Backend {
    match adapter_type {
        AdapterType::Postgres => Backend::Postgres,
        AdapterType::Snowflake => Backend::Snowflake,
        AdapterType::Bigquery => Backend::BigQuery,
        AdapterType::Databricks => Backend::Databricks,
        AdapterType::Redshift => Backend::Redshift,
        AdapterType::Salesforce => Backend::Salesforce,
        AdapterType::Spark => Backend::Spark,
        AdapterType::DuckDB => Backend::DuckDB,
        AdapterType::LakeCompute => Backend::LakeCompute,
        AdapterType::Fabric => Backend::SQLServer,
        AdapterType::ClickHouse => Backend::ClickHouse,
        AdapterType::Exasol => Backend::Exasol,
        AdapterType::Starburst => todo!("Starburst"),
        AdapterType::Athena => Backend::Athena,
        AdapterType::Trino => Backend::Trino,
        AdapterType::Dremio => todo!("Dremio"),
        AdapterType::Oracle => todo!("Oracle"),
        AdapterType::Datafusion => todo!("Datafusion"),
        AdapterType::MotherDuck => Backend::MotherDuck,
    }
}

/// A factory for adapters, relations and columns.
///
/// It can create [Adapter] instances wrapped in `Arc`.
/// Similarly, it can create boxed `dyn BaseRelation`
/// and `Column` objects.
pub trait AdapterFactory: Send + Sync {
    #[allow(clippy::too_many_arguments)]
    fn create_adapter(
        &self,
        adapter_type: AdapterType,
        config: dbt_yaml::Mapping,
        type_ops_factory: Arc<dyn TypeOpsFactory>,
        replay_mode: Option<ReplayMode>,
        flags: BTreeMap<String, Value>,
        schema_cache: Option<Arc<dyn SchemaStoreTrait>>,
        quoting: ResolvedQuoting,
        query_comment: Option<QueryComment>,
        token: CancellationToken,
        cloud_config: Option<&ResolvedCloudConfig>,
        threads: Option<usize>,
    ) -> FsResult<Arc<Adapter>>;

    fn stmt_splitter(&self) -> Arc<dyn StmtSplitter>;

    fn create_relation_from_node(
        &self,
        node: &dyn InternalDbtNodeAttributes,
        adapter_type: AdapterType,
    ) -> Result<Box<dyn BaseRelation>, minijinja::Error>;
}

pub struct DefaultAdapterFactory;

impl DefaultAdapterFactory {
    pub fn create_engine(
        adapter_type: AdapterType,
        adapter_config: AdapterConfig,
        type_ops_factory: Arc<dyn TypeOpsFactory>,
        replay_mode: Option<&ReplayMode>,
        quoting: ResolvedQuoting,
        query_comment: Option<QueryComment>,
        behavior_flag_overrides: BTreeMap<String, bool>,
        cloud_config: Option<&ResolvedCloudConfig>,
        threads: Option<usize>,
        log_driver_downloads: bool,
    ) -> FsResult<Arc<dyn AdapterEngine>> {
        let backend = backend_of(adapter_type);
        let auth: Arc<dyn Auth> = auth_for_backend(backend).into();
        let stmt_splitter = DefaultAdapterFactory.stmt_splitter();
        let type_ops = type_ops_factory.create(adapter_type);
        let relation_cache = Arc::new(RelationCache::default());
        let dbt_cloud_project_id = cloud_config.and_then(|c| c.project_id.clone());

        let query_comment = match replay_mode {
            Some(ReplayMode::FsReplay(_) | ReplayMode::FsRecord(_)) => {
                QueryCommentConfig::from_query_comment(
                    query_comment,
                    adapter_type,
                    false,
                    cloud_config,
                )
            }
            _ => QueryCommentConfig::from_query_comment(
                query_comment,
                adapter_type,
                true,
                cloud_config,
            ),
        };

        let engine: Arc<dyn AdapterEngine> = match replay_mode {
            Some(ReplayMode::FsReplay(path)) => {
                let inner = Arc::new(AdbcEngine::new_mock(
                    adapter_type,
                    auth,
                    adapter_config,
                    quoting,
                    type_ops,
                    stmt_splitter,
                    relation_cache,
                    behavior_flag_overrides,
                ));
                Arc::new(RecordReplayEngine::replay(
                    inner,
                    path.clone(),
                    Some(query_comment),
                ))
            }
            _ => {
                let inner = Box::new(AdbcEngine::new(
                    adapter_type,
                    auth,
                    adapter_config,
                    quoting,
                    query_comment,
                    type_ops,
                    stmt_splitter,
                    relation_cache,
                    behavior_flag_overrides,
                    threads,
                    dbt_cloud_project_id,
                ));
                let inner: Arc<AdbcEngine> =
                    Arc::from(inner.with_driver_download_logging(log_driver_downloads));
                match replay_mode {
                    Some(ReplayMode::FsRecord(path)) => {
                        Arc::new(RecordReplayEngine::record(inner, path.clone()))
                    }
                    _ => inner,
                }
            }
        };
        Ok(engine)
    }
}

impl AdapterFactory for DefaultAdapterFactory {
    fn create_adapter(
        &self,
        adapter_type: AdapterType,
        config: dbt_yaml::Mapping,
        type_ops_factory: Arc<dyn TypeOpsFactory>,
        replay_mode: Option<ReplayMode>,
        flags: BTreeMap<String, Value>,
        schema_cache: Option<Arc<dyn SchemaStoreTrait>>,
        quoting: ResolvedQuoting,
        query_comment: Option<QueryComment>,
        token: CancellationToken,
        cloud_config: Option<&ResolvedCloudConfig>,
        threads: Option<usize>,
    ) -> FsResult<Arc<Adapter>> {
        let adapter_config = AdapterConfig::new(config);

        let behavior_flag_overrides = dbt_adapter_engine::behavior::overrides_from_flags(&flags);

        // We don't log on the OSS distro that uses the DefaultAdapterFactory.
        let log_driver_downloads = false;
        let engine = Self::create_engine(
            adapter_type,
            AdapterConfig::new(adapter_config.repr().clone()),
            type_ops_factory,
            replay_mode.as_ref(),
            quoting,
            query_comment,
            behavior_flag_overrides,
            cloud_config,
            threads,
            log_driver_downloads,
        )?;

        let adapter_impl = Arc::new(AdapterImpl::new(engine, schema_cache));

        let adapter: Arc<Adapter> = Arc::new(Adapter::new(adapter_impl, None, token));
        Ok(adapter)
    }

    fn stmt_splitter(&self) -> Arc<dyn StmtSplitter> {
        Arc::new(crate::stmt_splitter::DefaultStmtSplitter {})
    }

    fn create_relation_from_node(
        &self,
        node: &dyn InternalDbtNodeAttributes,
        adapter_type: AdapterType,
    ) -> Result<Box<dyn BaseRelation>, minijinja::Error> {
        let database = node.database().to_string();
        let schema = node.schema().to_string();
        let identifier = node.base().alias.clone();
        let relation_type = RelationType::from(node.materialized());
        let custom_quoting = node.quoting();
        do_create_relation(
            adapter_type,
            database,
            schema,
            Some(identifier),
            Some(relation_type),
            custom_quoting,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::sql_types::DefaultTypeOpsFactory;

    fn engine_for_mode(replay_mode: &ReplayMode) -> Arc<dyn AdapterEngine> {
        DefaultAdapterFactory::create_engine(
            AdapterType::Postgres,
            AdapterConfig::new(dbt_yaml::Mapping::default()),
            Arc::new(DefaultTypeOpsFactory),
            Some(replay_mode),
            ResolvedQuoting::default(),
            None,
            BTreeMap::new(),
            None,
            None,
            false,
        )
        .expect("create_engine should succeed")
    }

    #[test]
    fn fs_replay_produces_replay_engine() {
        let engine = engine_for_mode(&ReplayMode::FsReplay(PathBuf::from("/tmp/replay")));
        assert!(engine.is_replay());
        assert!(engine.is_record_replay());
    }

    #[test]
    fn fs_record_produces_real_engine() {
        let engine = engine_for_mode(&ReplayMode::FsRecord(PathBuf::from("/tmp/record")));
        assert!(!engine.is_mock());
        assert!(!engine.is_replay());
        assert!(engine.is_record_replay());
    }
}
