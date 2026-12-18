//! Module containing the entrypoint for the resolve phase.
pub(crate) mod properties;

use crate::args::ResolveArgs;
use crate::dbt_project_config::{
    ProjectConfigResolver, RootProjectConfigs, disallow_plus_prefix_from_flags, init_project_config,
};
use crate::renderer::strip_warehouse_keys_in_config_block;
use crate::resolve::injected_properties::{
    self, InjectedPropertiesByKind, InjectedPropertiesReader, NoInjectedPropertiesByKind,
    ReadInjectedProperties,
};
use crate::resolve::properties_index::{IndexCtx, IndexedName};
use crate::resolve::resolvable_node::{ResolvableNode, ResolveCtx};
use crate::resolve::resolve_utils::{
    RawProjectConfigsByAdapter, canonicalize_source_config_keys, extract_config_map,
    select_node_adapter,
};
use crate::utils::get_node_fqn;
use crate::validation::check_node_static_analysis;
use async_trait::async_trait;

use dbt_adapter::load_catalogs;
use dbt_adapter::metadata::routed_source_databases;
use dbt_adapter::relation::render_effective_relation;
use dbt_adapter_core::AdapterType;
use dbt_common::io_args::{StaticAnalysisKind, StaticAnalysisOffReason};
use dbt_common::path::DbtPath;
use dbt_common::tracing::dbt_emit::{
    emit_compatibility_probe, emit_error_log_from_fs_error, emit_warn_log_from_fs_error,
    emit_warn_log_message, emit_warn_log_message_package_scoped,
};
use dbt_common::tracing::dbt_metrics::NamedProbe;
use dbt_common::{ErrorCode, FsResult, err};
use dbt_jinja_utils::jinja_environment::JinjaEnv;
use dbt_jinja_utils::node_resolver::NodeResolver;
use dbt_jinja_utils::phases::AdapterScopes;
use dbt_jinja_utils::serde::{Omissible, into_typed_with_jinja};
use dbt_schemas::schemas::common::{
    DbtChecksum, DbtMaterialization, DbtQuoting, FreshnessDefinition, FreshnessRules,
    NodeDependsOn, SchemaOrigin, StaticAnalysisConfig, normalize_quoting, resolved_schema_origin,
};
use dbt_schemas::schemas::dbt_catalogs_deprecated::LoadedCatalogs;
use dbt_schemas::schemas::dbt_column::process_columns;
use dbt_schemas::schemas::project::{
    ProjectSourceConfig, ResolvableConfig, ResolvedNode, SourceConfig, Tags, TypedRecursiveConfig,
    WarningEmission,
};
use dbt_schemas::schemas::properties::{SourceProperties, Tables, TablesConfig};
use dbt_schemas::schemas::relations::default_dbt_quoting_for;
use dbt_schemas::schemas::serde::strip_one_trailing_newline_at_keys;
use dbt_schemas::schemas::telemetry::NodeType;
use dbt_schemas::schemas::{CommonAttributes, DbtSource, DbtSourceAttr, NodeBaseAttributes};
use dbt_schemas::state::{DbtPackage, GenericTestAsset, ModelStatus, NodeResolverTracker};
use dbt_yaml::ShouldBe;
use minijinja::Value as MinijinjaValue;
use regex::Regex;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::marker::PhantomData;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use super::properties_index::PropertiesEntry;
use super::resolve_tests::persist_generic_data_tests::{
    TestableNodeTrait, TestableTable, extract_test_unrendered_configs,
};

fn merge_raw_time_threshold(
    merged_freshness: &mut dbt_yaml::Mapping,
    field: &str,
    freshness: &dbt_yaml::Mapping,
) {
    let str_to_yml = |s: &str| dbt_yaml::Value::string(s.to_string());

    let default_threshold = || {
        dbt_yaml::Mapping::from_iter([
            (str_to_yml("count"), dbt_yaml::Value::null()),
            (str_to_yml("period"), dbt_yaml::Value::null()),
        ])
    };

    let merge_yml = |dst: &mut dbt_yaml::Mapping, src: &dbt_yaml::Mapping| {
        for (key, value) in src.iter() {
            dst.insert(key.clone(), value.clone());
        }
    };

    match (merged_freshness.get(field), freshness.get(field)) {
        (None, None) => {
            merged_freshness.insert(
                str_to_yml(field),
                dbt_yaml::Value::mapping(default_threshold()),
            );
        }
        // TODO: This might be a state:modified bug in general. Core uses Python truthiness to determine
        // whether a Time threshold is "set" — Time(count=None, period=None).__bool__() returns False,
        // so explicit null values are treated identically to not setting the field at all, and the
        // base value is preserved. We currently treat explicit nulls as overrides, which diverges.
        // It does appear that explicitly setting freshness to null -- not a dict of nulls -- clears the freshness data.
        // Reference: https://github.com/dbt-labs/dbt-mantle/blob/da5abca4f829b167bd1b1d5c6666c12cd8c719c0/core/dbt/parser/sources.py#L518-L526
        // Carry original freshness through.
        (Some(_), None) => (),
        // We can always assume that the values are mappings. Fusion and Core both fail if the freshness config isn't a dict.
        (None, Some(new)) => {
            let mut threshold = default_threshold();
            if let Some(new_mapping) = new.as_mapping() {
                merge_yml(&mut threshold, new_mapping);
            }
            merged_freshness.insert(str_to_yml(field), dbt_yaml::Value::mapping(threshold));
        }
        (Some(old), Some(new)) => {
            let mut threshold = default_threshold();
            if let Some(old_mapping) = old.as_mapping() {
                merge_yml(&mut threshold, old_mapping);
            }
            if let Some(new_mapping) = new.as_mapping() {
                merge_yml(&mut threshold, new_mapping);
            }
            merged_freshness.insert(str_to_yml(field), dbt_yaml::Value::mapping(threshold));
        }
    };
}

fn build_source_unrendered_config(
    fqn: &[String],
    raw_local_project_config: &crate::utils::RawProjectConfig,
    raw_root_project_models_cfg: Option<&crate::utils::RawProjectConfig>,
    raw_schema_yml_config: Option<BTreeMap<String, dbt_yaml::Value>>,
    raw_table_yml_config: Option<BTreeMap<String, dbt_yaml::Value>>,
    adapter_type: AdapterType,
) -> FsResult<BTreeMap<String, dbt_yaml::Value>> {
    let mut unrendered = BTreeMap::new();

    // Core unconditionally pre-populates these fields before merging schema.yml config,
    // so they always appear in unrendered_config even when not set.
    // Reference: https://github.com/dbt-labs/dbt-mantle/blob/da5abca4f829b167bd1b1d5c6666c12cd8c719c0/core/dbt/parser/sources.py#L292
    unrendered.insert("loaded_at_field".to_string(), dbt_yaml::Value::null());
    unrendered.insert("loaded_at_query".to_string(), dbt_yaml::Value::null());

    // Merge configs in hierarchical order: project < root < schema.config < table.config
    // For most keys, we completely overwrite the previous value. Each source's config-key
    // aliases are canonicalized, to be consistent during merging.
    unrendered.extend(canonicalize_source_config_keys(
        adapter_type,
        raw_local_project_config.get_config_for_fqn(fqn).clone(),
    )?);

    if let Some(root_cfg) = raw_root_project_models_cfg {
        unrendered.extend(canonicalize_source_config_keys(
            adapter_type,
            root_cfg.get_config_for_fqn(fqn).clone(),
        )?);
    }
    if let Some(schema_cfg) = raw_schema_yml_config.as_ref() {
        unrendered.extend(canonicalize_source_config_keys(
            adapter_type,
            schema_cfg.clone(),
        )?);
    }
    if let Some(table_cfg) = raw_table_yml_config.as_ref() {
        unrendered.extend(canonicalize_source_config_keys(
            adapter_type,
            table_cfg.clone(),
        )?);
    }

    // Special precedence config: meta, tags, and freshness are merged across source and table levels,
    // not simply overwritten. See `calculate_*_from_raw_target`.
    // Reference: https://github.com/dbt-labs/dbt-mantle/blob/da5abca4f829b167bd1b1d5c6666c12cd8c719c0/core/dbt/parser/sources.py#L317-L322
    let mut merged_meta = dbt_yaml::Mapping::new();
    let mut merged_tags = std::collections::BTreeSet::new();
    let mut merged_freshness = dbt_yaml::Mapping::new();
    for cfg in [
        raw_schema_yml_config.as_ref(),
        raw_table_yml_config.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(meta) = cfg.get("meta").and_then(|v| v.as_mapping()) {
            for (k, v) in meta.iter() {
                merged_meta.insert(k.clone(), v.clone());
            }
        }
        if let Some(tags) = cfg.get("tags").and_then(|v| v.as_sequence()) {
            for t in tags {
                if let Some(s) = t.as_str() {
                    merged_tags.insert(s.to_string());
                }
            }
        }
        // We can't just call merge_freshness here because these are unrendered values, so
        // we just have to hardcode the fields of the freshness definition.
        // Reference: https://github.com/dbt-labs/dbt-mantle/blob/da5abca4f829b167bd1b1d5c6666c12cd8c719c0/core/dbt/parser/sources.py#L383
        if let Some(freshness) = cfg.get("freshness").and_then(|v| v.as_mapping()) {
            merge_raw_time_threshold(&mut merged_freshness, "warn_after", freshness);
            merge_raw_time_threshold(&mut merged_freshness, "error_after", freshness);
            // filter: last non-null wins
            if let Some(f) = freshness.get(dbt_yaml::Value::string("filter".to_string())) {
                if !f.is_null() {
                    merged_freshness
                        .insert(dbt_yaml::Value::string("filter".to_string()), f.clone());
                }
            } else {
                merged_freshness.insert(
                    dbt_yaml::Value::string("filter".to_string()),
                    dbt_yaml::Value::null(),
                );
            }
        }
    }
    let tags_seq = merged_tags
        .into_iter()
        .map(dbt_yaml::Value::string)
        .collect::<Vec<_>>();
    unrendered.insert("meta".to_string(), dbt_yaml::Value::mapping(merged_meta));
    unrendered.insert("tags".to_string(), dbt_yaml::Value::sequence(tags_seq));
    if !merged_freshness.is_empty() {
        unrendered.insert(
            "freshness".to_string(),
            dbt_yaml::Value::mapping(merged_freshness),
        );
    }

    Ok(unrendered)
}

/// A source table's unique id: each character of its name outside `[a-zA-Z0-9_]` becomes `__`.
pub(crate) fn source_unique_id(package_name: &str, source_name: &str, table_name: &str) -> String {
    static SPECIAL_CHARS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^a-zA-Z0-9_]").expect("valid regex"));
    let table_name = SPECIAL_CHARS.replace_all(table_name, "__");
    format!("source.{package_name}.{source_name}.{table_name}")
}

/// How a package's sources resolve. `P` names the properties that are injected into the
/// entries of the tables of its sources.
pub(crate) struct Sources<P = NoInjectedPropertiesByKind>(PhantomData<P>);

impl<P> Default for Sources<P> {
    fn default() -> Self {
        Sources(PhantomData)
    }
}

#[async_trait]
impl<P: InjectedPropertiesByKind> ResolvableNode for Sources<P> {
    fn properties_keys(&self) -> &'static [&'static str] {
        &["sources"]
    }

    /// A source defines one name for each of its tables.
    async fn index_item(
        &self,
        key: &'static str,
        item: &dbt_yaml::Value,
        ctx: &IndexCtx<'_>,
    ) -> FsResult<Vec<IndexedName>> {
        properties::index_source(key, item, ctx)
    }

    async fn resolve(&self, ctx: &mut ResolveCtx<'_>) -> FsResult<()> {
        let injected = InjectedPropertiesReader::of::<P::SourceTable>(ctx);
        // Resolve sources based on the dbt_state, database, schema, and project name
        let (sources, disabled_sources, injected) = resolve_sources(
            ctx.arg,
            ctx.package,
            ctx.root_package_name,
            ctx.dbt_state.root_package(),
            ctx.root_project_configs,
            properties::take_source_table_entries(
                &mut ctx.properties,
                &ctx.jinja_env,
                &ctx.base_ctx,
            ),
            &ctx.parse_adapter_scopes,
            ctx.adapter_type,
            &ctx.base_ctx,
            &ctx.jinja_env,
            &mut ctx.collected_generic_tests,
            ctx.test_name_truncations,
            ctx.seen_generic_test_paths,
            &mut ctx.node_resolver,
            &injected,
        )
        .await?;
        ctx.nodes.sources.extend(sources);
        ctx.disabled_nodes.sources.extend(disabled_sources);
        injected_properties::give_back(ctx, injected, |ctx, unique_id| {
            ctx.nodes.sources.get(unique_id).cloned()
        })
    }
}

#[allow(
    clippy::too_many_arguments,
    clippy::type_complexity,
    clippy::cognitive_complexity
)]
pub async fn resolve_sources(
    arg: &ResolveArgs,
    package: &DbtPackage,
    root_package_name: &str,
    root_package: &DbtPackage,
    root_project_configs: &RootProjectConfigs,
    source_properties: BTreeMap<(String, String), PropertiesEntry>,
    parse_adapter_scopes: &AdapterScopes,
    // The target's default adapter, the same for every source; a table's own is `selected_adapter`.
    adapter_type: AdapterType,
    base_ctx: &BTreeMap<String, MinijinjaValue>,
    jinja_env: &JinjaEnv,
    collected_generic_tests: &mut Vec<GenericTestAsset>,
    test_name_truncations: &mut HashMap<String, String>,
    seen_generic_test_paths: &mut HashMap<PathBuf, String>,
    node_resolver: &mut NodeResolver,
    injected: &InjectedPropertiesReader,
) -> FsResult<(
    HashMap<String, Arc<DbtSource>>,
    HashMap<String, Arc<DbtSource>>,
    Vec<(String, ReadInjectedProperties)>,
)> {
    // The injected properties of each table whose entry has some, by the unique id of the table's node.
    let mut read_injected: Vec<(String, ReadInjectedProperties)> = Vec::new();
    let io_args = &arg.io;
    let mut sources: HashMap<String, Arc<DbtSource>> = HashMap::new();
    let mut disabled_sources: HashMap<String, Arc<DbtSource>> = HashMap::new();
    let package_name = package.dbt_project.name.as_ref();

    let dependency_package_name = if package.dbt_project.name != root_package_name {
        Some(package.dbt_project.name.as_str())
    } else {
        None
    };

    let is_dependency = dependency_package_name.is_some();
    // Best-effort raw parse of the root project's `sources:` subtree, used only to hydrate
    // dependency package nodes' `unrendered_config` with root overrides (preserving Jinja).
    let mut raw_project_configs_by_adapter = RawProjectConfigsByAdapter::new(
        &package.raw_project_yml,
        is_dependency.then_some(&root_package.raw_project_yml),
        "sources",
        adapter_type,
    )?;

    // See the equivalent model-side check in resolve_models.rs: a catalog_name
    // with no match would otherwise silently materialize/read against the
    // default catalog and fail much later, inside the query, with a
    // confusing backend error instead of a clear one here.
    let catalogs = load_catalogs::fetch_catalogs();
    let use_catalogs_v2 = load_catalogs::fetch_use_catalogs_v2();
    let catalogs_state = match catalogs.as_deref() {
        Some(c) if use_catalogs_v2 => LoadedCatalogs::Active(c),
        Some(c) => LoadedCatalogs::Deprecated(c),
        None => LoadedCatalogs::None,
    };

    if let Some(project_sources) = package.dbt_project.sources.as_ref() {
        check_project_schema_origin_keys(project_sources, "sources")?;
    }

    let config_resolver = ProjectConfigResolver::build(
        root_project_configs.sources.clone(),
        is_dependency,
        || {
            init_project_config(
                &package.dbt_project.sources,
                (),
                dependency_package_name,
                disallow_plus_prefix_from_flags(root_package.dbt_project.flags.as_ref()),
                adapter_type,
            )
        },
        adapter_type,
    )?
    .with_resolve_defaults((
        arg.unconfigured_static_analysis(),
        root_package.dbt_project.sync.clone(),
    ))
    // `--adapter lakecompute` leaves sources where they are: Lake Compute stores no tables.
    .with_adapter_override(
        arg.adapter_override
            .filter(|adapter| *adapter != AdapterType::LakeCompute),
    );
    let mut catalog_routed_databases: HashMap<AdapterType, HashMap<String, String>> =
        HashMap::new();
    // Source properties repeat per table; warn once while validating every copy.
    let mut warehouse_keys_stripped_for_source: HashSet<String> = HashSet::new();
    // The source tables whose merged config sets the deprecated `schema_origin` key.
    let mut deprecated_schema_origin_tables: Vec<String> = Vec::new();
    for ((source_name, table_name), mpe) in source_properties.into_iter() {
        // Extract raw (unrendered) database and schema from the YAML before Jinja rendering.
        // These preserve Jinja templates like `{{ env_var('DBT_ENV') }}` for state comparisons.
        let unrendered_database = mpe
            .schema_value
            .get("database")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let unrendered_schema = mpe
            .schema_value
            .get("schema")
            .and_then(|v| v.as_str())
            .map(str::to_string);

        // Extract the rest of the raw properties YAML for merging into the unrendered config.
        // This comes in two places: nested under each source, and nested under `tables:`
        let raw_schema_yml_config = extract_config_map(&mpe.schema_value);
        let raw_table_yml_config = mpe.table_value.as_ref().and_then(extract_config_map);
        // Capture raw (unrendered) schema.yml test config before `table_value` is moved into
        // the typed `table` below; consumed by `persist` for generic tests' unrendered_config.
        let raw_table_test_configs = mpe
            .table_value
            .as_ref()
            .map(extract_test_unrendered_configs)
            .unwrap_or_default();

        // Strip before Jinja renders, not after; `unrendered_*` above deliberately keeps the
        // raw newline, matching a Core-produced state manifest.
        let mut schema_value = mpe.schema_value;
        strip_one_trailing_newline_at_keys(
            &mut schema_value,
            &["name", "schema", "database", "catalog"],
        );

        let warning_emission = if warehouse_keys_stripped_for_source.insert(source_name.clone()) {
            WarningEmission::Emit
        } else {
            WarningEmission::Suppress
        };
        strip_warehouse_keys_in_config_block(
            &mut schema_value,
            &source_name,
            NodeType::Source,
            dependency_package_name,
            warning_emission,
        );

        let mut source: SourceProperties = into_typed_with_jinja(
            schema_value,
            false,
            jinja_env,
            base_ctx,
            &[],
            dependency_package_name,
            true,
        )?;
        let mut table_value = mpe.table_value.unwrap();
        strip_one_trailing_newline_at_keys(&mut table_value, &["name", "identifier"]);

        // Read before the entry is typed as a table's.
        let read = injected.read(
            &mut table_value,
            jinja_env,
            base_ctx,
            dependency_package_name,
        )?;
        let table: Tables = into_typed_with_jinja(
            table_value,
            false,
            jinja_env,
            base_ctx,
            &[],
            dependency_package_name,
            true,
        )?;

        let fqn = get_node_fqn(
            package_name,
            mpe.relative_path.clone(),
            vec![source_name.to_owned(), table_name.to_owned()],
            &package.dbt_project.all_source_paths(),
        );

        let unique_id = source_unique_id(package_name, &source_name, &table_name);
        if let Some(read) = read {
            read_injected.push((unique_id.clone(), read));
        }

        let table_config = table.config.clone().unwrap_or_default();

        // Pre-merge source-level and table-level schema.yml configs before passing to the
        // resolver. This ensures root overlay (applied inside try_resolve_with_overrides) runs
        // AFTER both schema.yml layers are folded together — matching dbt-core's order where
        // project/root config always wins over schema.yml config.
        // See: https://github.com/dbt-labs/dbt-fusion/issues/767
        let merged_schema_config = merge_table_into_schema_config(
            source.config.as_ref(),
            &table_config,
            &source_name,
            &table_name,
        )?;

        let ResolvedNode {
            config: source_config,
            adapter: picked_adapter,
            ..
        } = config_resolver.try_resolve_with_overrides(
            &fqn,
            &fqn,
            &[Some(&merged_schema_config)],
            |c: &mut SourceConfig| -> FsResult<()> {
                probe_source_schema_origin(c);
                // Still `Some` only where a config layer wrote the key:
                // `finalize` has not yet replaced it with the resolved origin.
                if c.schema_origin.is_some() {
                    deprecated_schema_origin_tables.push(format!("{source_name}.{table_name}"));
                }
                apply_freshness_loaded_at_override(c, &source_name, &table_name)?;
                Ok(())
            },
        )?;
        // The adapter this table runs on: `--adapter` or its `+adapter`, else `adapter_type`.
        let selected_adapter = select_node_adapter(
            source_config.adapter,
            picked_adapter,
            adapter_type,
            &mpe.relative_path,
        )?;
        if source_config.enabled
            && selected_adapter == AdapterType::LakeCompute
            && adapter_type != AdapterType::LakeCompute
        {
            let err = dbt_common::fs_err!(
                code => ErrorCode::InvalidConfig,
                loc => mpe.relative_path.clone(),
                "A source cannot select `adapter: lakecompute`: Lake Compute reads tables through \
                 a catalog and stores none. Set `catalog_name` on the source to read it from Lake \
                 Compute."
            );
            emit_error_log_from_fs_error(*err);
            continue;
        }

        // Canonicalize Databricks' `catalog` alias into `database`, mirroring dbt-core's
        // `credentials.translate_aliases` (D1: gated on adapter type, unlike the ungated fold
        // this replaces). `database` -- an explicit value already set on this same source --
        // takes precedence, matching ordinary same-source-dict alias precedence.
        //
        // TODO: resove divergence with Mantle, depending on [https://github.com/dbt-labs/dbt-core/issues/16108].
        // Mantle recurses into every nested mapping and sequence, possibly unintentionally.
        // We here only canonicalize the top-level keys of the source.
        if matches!(selected_adapter, AdapterType::Databricks)
            && source.database.is_none()
            && let Some(catalog) = source.catalog.take()
        {
            source.database = Some(catalog);
        }

        check_node_static_analysis(
            &source_config,
            arg.static_analysis,
            &unique_id,
            dependency_package_name,
        );

        // catalog check: a catalog_name with no match would otherwise silently read against the default catalog
        if source_config.enabled
            && let Some(catalog_name) = source_config
                .__warehouse_specific_config__
                .catalog_name
                .as_deref()
            && !catalogs_state.has_catalog_name(catalog_name)?
        {
            let err = match catalogs_state.catalog_names()? {
                None => dbt_common::fs_err!(
                    code => ErrorCode::InvalidConfig,
                    loc => mpe.relative_path.clone(),
                    "Source specifies catalog_name '{catalog_name}', but no catalogs.yml was found in the project. \
                     Add a catalog named '{catalog_name}' to catalogs.yml, or remove the catalog_name config."
                ),
                Some(names) => dbt_common::fs_err!(
                    code => ErrorCode::InvalidConfig,
                    loc => mpe.relative_path.clone(),
                    "Source specifies catalog_name '{catalog_name}', which is not defined in catalogs.yml. \
                     Defined catalogs: [{}].", names.join(", ")
                ),
            };
            emit_error_log_from_fs_error(*err);
            continue;
        }

        let routed_databases = match catalog_routed_databases.entry(selected_adapter) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                entry.insert(if let LoadedCatalogs::Active(c) = catalogs_state {
                    routed_source_databases(selected_adapter, &c.view()?)
                } else {
                    HashMap::new()
                })
            }
        };
        let routed_database = source_config
            .__warehouse_specific_config__
            .catalog_name
            .as_deref()
            .and_then(|catalog_name| routed_databases.get(catalog_name))
            .map(String::as_str);

        // `user_quoting` is the raw source+table YAML merge (no defaults). It is
        // serialized as `ManifestSource.quoting` and matches dbt-core's
        // `source.quoting.merged(table.quoting)`. The resolved `table_quoting`
        // below folds in project + adapter defaults and drives SQL generation.
        let user_quoting = DbtQuoting::merge_user(source.quoting.as_ref(), table.quoting.as_ref());

        // Sources use adapter-specific quoting defaults, NOT project-level quoting.
        // The defaults are only folded in below to drive SQL generation; the manifest
        // serializes the raw user-supplied merge via `user_quoting`.
        // https://docs.getdbt.com/reference/resource-properties/quoting
        let mut table_quoting = user_quoting.unwrap_or_default();
        table_quoting.default_to(&default_dbt_quoting_for(selected_adapter));
        let quoting_ignore_case = table_quoting.snowflake_ignore_case.unwrap_or(false);

        let default_database = &parse_adapter_scopes
            .get(selected_adapter)
            .map_err(|e| e.with_location(mpe.relative_path.clone()))?
            .database;
        let (database, schema, raw_identifier) = resolve_relation_parts(
            &source,
            &table,
            &table_name,
            default_database,
            routed_database,
            source_config.schema.as_deref(),
        );
        let (database, schema, identifier, quoting) = normalize_quoting(
            &table_quoting.try_into()?,
            selected_adapter,
            &database,
            &schema,
            &raw_identifier,
        );

        let relation_name = render_effective_relation(
            selected_adapter,
            &database,
            &schema,
            &identifier,
            quoting,
            None,
        )?;

        let columns = if let Some(ref cols) = table.columns {
            process_columns(
                Some(cols),
                source_config.tags.inner().clone().map(|tags| tags.into()),
            )?
        } else {
            vec![]
        };

        // Validate local sources have data types defined
        let schema_origin = resolved_schema_origin(source_config.static_analysis_config.as_ref());
        if schema_origin == SchemaOrigin::Local {
            if columns.is_empty() {
                return err!(
                    ErrorCode::InvalidConfig,
                    "source:{}.{} has schema_origin: local but no columns defined. \
                     Local sources must have column definitions with data_type specified.",
                    source_name,
                    table_name
                );
            }

            for col in &columns {
                if col.data_type.is_none() {
                    return err!(
                        ErrorCode::InvalidConfig,
                        "Column '{}' in source:{}.{} has schema_origin: local but no data_type defined. \
                         All columns must have data_type specified for local sources.",
                        col.name,
                        source_name,
                        table_name
                    );
                }
            }
        }

        if let Omissible::Present(Some(freshness)) = &source_config.freshness {
            // F2: a partially-populated freshness rule (only one of
            // {count, period}) is tolerated by Mantle at parse time and only
            // enforced when `dbt source freshness` actually consumes the rule.
            // Match that behavior here — demote the validation failure to a
            // warning so `parse` / `run` / `build` are not aborted, while the
            // safety net inside `dbt-freshness` still produces a hard error
            // when the rule is consumed. F1 (fully-empty rule) is already
            // accepted silently by `FreshnessRules::validate`.
            if let Err(err) = FreshnessRules::validate(freshness.error_after.as_ref()) {
                emit_warn_log_from_fs_error(*err);
            }
            if let Err(err) = FreshnessRules::validate(freshness.warn_after.as_ref()) {
                emit_warn_log_from_fs_error(*err);
            }
        }

        let static_analysis = source_config.static_analysis.clone();

        // A declared adapter reads the raw configs with its own alias table.
        let alias_adapter = if parse_adapter_scopes.declared(selected_adapter)?.is_some() {
            selected_adapter
        } else {
            adapter_type
        };
        let (raw_local_project_config, raw_root_project_config) =
            raw_project_configs_by_adapter.trees(alias_adapter)?;
        let unrendered_config = build_source_unrendered_config(
            &fqn,
            raw_local_project_config,
            raw_root_project_config.as_ref(),
            raw_schema_yml_config,
            raw_table_yml_config,
            alias_adapter,
        )?;

        let dbt_source = DbtSource {
            __common_attr__: CommonAttributes {
                name: table_name.to_owned(),
                package_name: package_name.to_owned(),
                original_file_path: DbtPath::from(&mpe.relative_path),
                path: DbtPath::from(&mpe.relative_path),
                name_span: dbt_common::Span::from_serde_span(
                    mpe.name_span,
                    mpe.relative_path.clone(),
                ),
                unique_id: unique_id.to_owned(),
                fqn,
                description: Some(table.description.clone().unwrap_or_default()),
                // Core only sets patch_path for sources in the rare cross-package
                // source-override case, which Fusion doesn't implement:
                // https://github.com/dbt-labs/dbt-core/blob/main/core/dbt/parser/sources.py#L116
                // For the normal (un-overridden) case it defaults to None.
                patch_path: None,
                meta: source_config.meta.clone().unwrap_or_default(),
                tags: source_config
                    .tags
                    .inner()
                    .clone()
                    .map(Into::into)
                    .unwrap_or_default(),
                classifiers: Default::default(),
                raw_code: None,
                checksum: DbtChecksum::default(),
                language: None,
            },
            __base_attr__: NodeBaseAttributes {
                adapter: selected_adapter,
                // This node type has no `+propagate` config; nothing is published.
                propagate: Vec::new(),
                effective_propagation_target: None,
                database: database.to_owned(),
                schema: schema.to_owned(),
                alias: identifier.to_owned(),
                relation_name: Some(relation_name),
                quoting,
                quoting_ignore_case,
                enabled: source_config.enabled,
                extended_model: false,
                has_cross_project_ref: false,
                has_deferred_ref: false,
                persist_docs: None,
                materialized: DbtMaterialization::External,
                static_analysis_off_reason: (*static_analysis == StaticAnalysisKind::Off)
                    .then_some(StaticAnalysisOffReason::ConfiguredOff),
                static_analysis,
                compute: None,
                columns,
                refs: vec![],
                sources: vec![],
                functions: vec![],
                depends_on: NodeDependsOn::default(),
                metrics: vec![],
                unrendered_config,
            },
            __source_attr__: DbtSourceAttr {
                freshness: match &source_config.freshness {
                    Omissible::Present(f) => f.clone(),
                    Omissible::Omitted => None,
                },
                identifier: raw_identifier,
                source_name: source_name.to_owned(),
                source_description: source.description.clone().unwrap_or_default(), // needs to be some or empty string per dbt spec
                loader: source.loader.clone().unwrap_or_default(),
                loaded_at_field: source_config.loaded_at_field.clone(),
                loaded_at_query: source_config.loaded_at_query.0.clone(),
                user_quoting,
                schema_origin,
                sync: source_config.sync.clone(),
                unrendered_database,
                unrendered_schema,
                external: table.external.clone(),
                catalog_name: source_config
                    .__warehouse_specific_config__
                    .catalog_name
                    .clone(),
            },
            deprecated_config: source_config.clone().into(),
            __other__: BTreeMap::new(),
        };
        let status = if source_config.enabled {
            ModelStatus::Enabled
        } else {
            ModelStatus::Disabled
        };

        match node_resolver.insert_source(package_name, &dbt_source, selected_adapter, status) {
            Ok(_) => (),
            Err(e) => {
                let err_with_loc = e.with_location(mpe.relative_path.clone());
                emit_error_log_from_fs_error(err_with_loc);
            }
        }

        match status {
            ModelStatus::Enabled => {
                sources.insert(unique_id, Arc::new(dbt_source));

                if !arg.skip_creating_generic_tests {
                    TestableTable {
                        source_name: source_name.clone(),
                        table: &table.clone(),
                    }
                    .as_testable()
                    .persist(
                        package_name,
                        root_package_name,
                        collected_generic_tests,
                        test_name_truncations,
                        seen_generic_test_paths,
                        selected_adapter,
                        io_args,
                        &mpe.relative_path,
                        false,
                        &raw_table_test_configs,
                    )?;
                }
            }
            ModelStatus::Disabled => {
                disabled_sources.insert(unique_id, Arc::new(dbt_source));
            }
            ModelStatus::ParsingFailed => {}
        }
    }
    warn_about_deprecated_schema_origin(
        &mut deprecated_schema_origin_tables,
        dependency_package_name,
    );
    Ok((sources, disabled_sources, read_injected))
}

/// Whether one config block sets the origin of a source with both of its
/// keys: the deprecated `schema_origin`, and
/// `static_analysis_config.schema_origin`.
fn sets_both_schema_origin_keys(
    deprecated: Option<SchemaOrigin>,
    config: Option<&StaticAnalysisConfig>,
) -> bool {
    deprecated.is_some() && config.is_some_and(|config| config.schema_origin.is_some())
}

/// The error for a config block that sets both keys. `place` names the block.
///
/// Two blocks may use different keys, and the more specific block wins. One
/// block with both keys has no such order, so it is rejected and neither
/// value is used.
fn both_schema_origin_keys_error<T>(place: &str) -> FsResult<T> {
    err!(
        ErrorCode::InvalidConfig,
        "{place} sets both `schema_origin` and `static_analysis_config.schema_origin`. \
         `schema_origin` is deprecated: remove it and keep `static_analysis_config`."
    )
}

/// Fails on the first config block under `sources:` in `dbt_project.yml` that
/// sets both keys. `path` is the path of `config` in that file.
fn check_project_schema_origin_keys(config: &ProjectSourceConfig, path: &str) -> FsResult<()> {
    if sets_both_schema_origin_keys(config.schema_origin, config.static_analysis_config.as_ref()) {
        return both_schema_origin_keys_error(&format!("`{path}` in dbt_project.yml"));
    }
    for (key, child) in config.iter_children() {
        if let ShouldBe::AndIs(child) = child {
            check_project_schema_origin_keys(child, &format!("{path}.{key}"))?;
        }
    }
    Ok(())
}

/// Says once per package that the `schema_origin` config key of a source is
/// deprecated, and names the source tables that set it.
///
/// One warning and not one per table: a project that sets `+schema_origin`
/// in `dbt_project.yml` sets it on every source table at once.
fn warn_about_deprecated_schema_origin(tables: &mut [String], package_name: Option<&str>) {
    const NAMED: usize = 5;
    if tables.is_empty() {
        return;
    }
    tables.sort();
    let named = tables
        .iter()
        .take(NAMED)
        .map(|table| format!("source:{table}"))
        .collect::<Vec<_>>()
        .join(", ");
    let more = match tables.len().saturating_sub(NAMED) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    let message = format!(
        "Config `schema_origin` for resource type `source` is deprecated and may stop being \
         supported in a future release. It is still applied. Use \
         `static_analysis_config: {{schema_origin: <local or remote>}}` instead. Set on \
         {named}{more}."
    );
    match package_name {
        Some(package_name) => emit_warn_log_message_package_scoped(
            ErrorCode::DeprecatedConfigKey,
            message,
            package_name,
        ),
        None => emit_warn_log_message(ErrorCode::DeprecatedConfigKey, message),
    }
}

/// Emit [`NamedProbe::SourceSchemaOriginConfig`] for a source table whose merged config sets
/// `schema_origin`.
///
/// Call it on the config that `try_resolve_with_overrides` passes to its override function.
/// That config already has the resolve defaults (`apply_resolve_defaults`), which do not set
/// `schema_origin`, and `finalize` has not yet replaced an unset key with `remote`. So `Some`
/// means that a config layer set the key. A resolve default for `schema_origin` would make
/// this count every source table.
fn probe_source_schema_origin(config: &SourceConfig) {
    if config.schema_origin.is_some() {
        emit_compatibility_probe(NamedProbe::SourceSchemaOriginConfig);
    }
}

/// Merge source-level and table-level schema.yml configs into a single `SourceConfig`.
///
/// This pre-merge must happen before the config is handed to `try_resolve_with_overrides`
/// so that the root overlay (applied inside that call) runs on top of the fully-merged
/// schema.yml patch — not below it. dbt-core merges source+table first, then applies
/// project/root config on top.
fn merge_table_into_schema_config(
    source_config: Option<&SourceConfig>,
    table_config: &TablesConfig,
    source_name: &str,
    table_name: &str,
) -> FsResult<SourceConfig> {
    let default_source = SourceConfig::default();
    let source = source_config.unwrap_or(&default_source);

    if sets_both_schema_origin_keys(source.schema_origin, source.static_analysis_config.as_ref()) {
        return both_schema_origin_keys_error(&format!("The config of source `{source_name}`"));
    }
    if sets_both_schema_origin_keys(
        table_config.schema_origin,
        table_config.static_analysis_config.as_ref(),
    ) {
        return both_schema_origin_keys_error(&format!(
            "The config of source table `{source_name}.{table_name}`"
        ));
    }

    // Build a SourceConfig from the table-level fields, then inherit source-level values
    // for any field the table didn't set (via `default_to`).
    let mut table_as_source = SourceConfig {
        adapter: table_config.adapter,
        enabled: table_config.enabled,
        event_time: table_config.event_time.clone(),
        meta: table_config.meta.clone(),
        freshness: table_config.freshness.clone(),
        tags: Tags(table_config.tags.clone()),
        loaded_at_field: table_config.loaded_at_field.clone(),
        loaded_at_query: table_config.loaded_at_query.clone(),
        schema_origin: table_config.schema_origin,
        sync: table_config.sync.clone(),
        external_location: table_config.external_location.clone(),
        formatter: table_config.formatter.clone(),
        // Table-level schema override (dbt-core#16366); `default_to` below
        // fills it from source-level config when the table sets none.
        schema: table_config.schema.clone(),
        static_analysis: None,
        static_analysis_config: table_config.static_analysis_config.clone(),
        __warehouse_specific_config__: Default::default(),
    };

    // `default_to` fills unset fields from source-level config and uses additive semantics
    // for meta/tags (union merge). freshness uses `handle_omissible_override` which does
    // whole-value replacement — we fix that below.
    table_as_source.default_to(source);

    // Re-merge freshness at the field level: table may only set one sub-field (e.g.
    // `error_after`) and should inherit the other (e.g. `warn_after`) from source-level.
    let source_freshness = &source.freshness;
    table_as_source.freshness =
        Omissible::Present(merge_freshness(source_freshness, &table_config.freshness));

    // Merge loaded_at_field / loaded_at_query with mutual-exclusion peer-clearing.
    let merged_loaded_at = merge_loaded_at_pair(
        source.loaded_at_field.as_deref(),
        source.loaded_at_query.0.as_deref(),
        table_config.loaded_at_field.as_deref(),
        table_config.loaded_at_query.0.as_deref(),
    )
    .map_err(|msg| {
        dbt_common::fs_err!(
            ErrorCode::FreshnessConfigInvalid,
            "{} on source `{}.{}`",
            msg,
            source_name,
            table_name
        )
    })?;
    table_as_source.loaded_at_field = Some(merged_loaded_at.field).filter(|s| !s.is_empty());
    table_as_source.loaded_at_query = Some(merged_loaded_at.query)
        .filter(|s| !s.is_empty())
        .into();

    Ok(table_as_source)
}

fn resolve_relation_parts(
    source: &SourceProperties,
    table: &Tables,
    table_name: &str,
    default_database: &str,
    catalog_database: Option<&str>,
    // Merged (table wins over source) `config.schema` override, if any
    // (dbt-core#16366). Sources bypass the `generate_schema_name` macro, so
    // the override is used literally, as in dbt-core v1.
    config_schema: Option<&str>,
) -> (String, String, String) {
    let database: String = catalog_database
        .map(ToOwned::to_owned)
        .or_else(|| source.database.clone())
        .unwrap_or_else(|| default_database.to_owned());
    let schema = config_schema
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| source.schema.clone().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| source.name.clone());

    // Preserve the raw user-provided identifier (including any embedded quote
    // characters) for `__source_attr__.identifier`. dbt-core stores this verbatim
    // and packages such as `zendesk` rely on `source(...).identifier` round-tripping
    // through Jinja — see `union_zendesk_connections` calling
    // `adapter.get_relation(identifier=source(...).identifier)`. Stripping the
    // quotes here would turn `"GROUP"` into `GROUP` and produce SQL that fails on
    // reserved-keyword tables in Snowflake.
    let raw_identifier = table
        .identifier
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| table_name.to_owned());
    (database, schema, raw_identifier)
}

/// Resolved (`loaded_at_field`, `loaded_at_query`) pair after merging
/// table-level config over source-level config. Either value may be empty
/// (downstream treats `""` and `None` as "no freshness on this dimension").
#[derive(Debug)]
struct MergedLoadedAt {
    field: String,
    query: String,
}

/// Merge `loaded_at_field` and `loaded_at_query` across source-level and
/// table-level config.
///
/// `loaded_at_field` and `loaded_at_query` are mutually exclusive peers.
/// dbt-core treats a table-level override of either as implicitly clearing
/// the inherited *other* — that's how patterns like a source-wide
/// `loaded_at_query` plus a per-table `loaded_at_field` override (e.g. the
/// merge-log table the query references) resolve cleanly. Without this,
/// the per-key `or_else` chain would leak the source-level value of the
/// un-overridden key and falsely trip the same-block validation.
///
/// Returns `Err` only when, after merging, BOTH peers are non-empty —
/// which happens in two cases:
///   1. Both peers set in the same `config:` block at table level, OR
///   2. Both peers set at the source level with no table-level override
///      to clear them.
fn merge_loaded_at_pair(
    source_field: Option<&str>,
    source_query: Option<&str>,
    table_field: Option<&str>,
    table_query: Option<&str>,
) -> Result<MergedLoadedAt, &'static str> {
    let table_has_field = table_field.is_some();
    let table_has_query = table_query.is_some();

    let merged_field = if table_has_query {
        // Table override of `loaded_at_query` clears any inherited
        // `loaded_at_field` from the source level.
        table_field.unwrap_or("").to_string()
    } else {
        table_field.or(source_field).unwrap_or("").to_string()
    };

    let merged_query = if table_has_field {
        // Table override of `loaded_at_field` clears any inherited
        // `loaded_at_query` from the source level.
        table_query.unwrap_or("").to_string()
    } else {
        table_query.or(source_query).unwrap_or("").to_string()
    };

    if !merged_field.is_empty() && !merged_query.is_empty() {
        return Err("loaded_at_field and loaded_at_query cannot be set at the same time");
    }
    Ok(MergedLoadedAt {
        field: merged_field,
        query: merged_query,
    })
}

fn merge_freshness(
    base: &Omissible<Option<FreshnessDefinition>>,
    update: &Omissible<Option<FreshnessDefinition>>,
) -> Option<FreshnessDefinition> {
    match update {
        // Table-level `freshness: null` inhibits inheritance.
        Omissible::Present(None) => None,
        Omissible::Present(Some(t)) => {
            let base_inner = match base {
                Omissible::Present(b) => b.as_ref(),
                Omissible::Omitted => None,
            };
            merge_freshness_unwrapped(base_inner, Some(t))
        }
        // Table-level omitted: defer to project-level.
        Omissible::Omitted => match base {
            // Project-level `+freshness: null` inhibits (META-7188).
            Omissible::Present(None) => None,
            Omissible::Present(Some(b)) => merge_freshness_unwrapped(Some(b), None),
            Omissible::Omitted => merge_freshness_unwrapped(None, None),
        },
    }
}

fn merge_freshness_unwrapped(
    base: Option<&FreshnessDefinition>,
    update: Option<&FreshnessDefinition>,
) -> Option<FreshnessDefinition> {
    match (base, update) {
        (_, Some(update)) => {
            // Mantle uses field-level merging: each field uses the update value if set,
            // otherwise inherits from base.
            // https://github.com/dbt-labs/dbt-mantle/blob/6bcac392d653a5c8a35da01bc94d93a45b882629/core/dbt/parser/sources.py#L545-L555
            let update_has_loaded_at_field = update.loaded_at_field.is_some();
            let update_has_loaded_at_query = update.loaded_at_query.is_some();
            Some(FreshnessDefinition {
                error_after: update
                    .error_after
                    .clone()
                    .or_else(|| base.and_then(|b| b.error_after.clone())),
                warn_after: update
                    .warn_after
                    .clone()
                    .or_else(|| base.and_then(|b| b.warn_after.clone())),
                filter: update
                    .filter
                    .clone()
                    .or_else(|| base.and_then(|b| b.filter.clone())),
                loaded_at_field: if update_has_loaded_at_query {
                    update.loaded_at_field.clone()
                } else {
                    update
                        .loaded_at_field
                        .clone()
                        .or_else(|| base.and_then(|b| b.loaded_at_field.clone()))
                },
                loaded_at_query: if update_has_loaded_at_field {
                    update.loaded_at_query.clone()
                } else {
                    update
                        .loaded_at_query
                        .clone()
                        .or_else(|| base.and_then(|b| b.loaded_at_query.clone()))
                },
            })
        }
        (Some(base), None) => Some(base.clone()),
        (None, None) => Some(FreshnessDefinition::default()), // Provide default value if user never defined freshness https://dbtlabs.atlassian.net/browse/META-5461
    }
}

fn apply_freshness_loaded_at_override(
    config: &mut SourceConfig,
    source_name: &str,
    table_name: &str,
) -> FsResult<()> {
    if let Omissible::Present(Some(freshness)) = &config.freshness {
        match (
            freshness.loaded_at_field.clone(),
            freshness.loaded_at_query.clone(),
        ) {
            (Some(_), Some(_)) => {
                return Err(dbt_common::fs_err!(
                    ErrorCode::InvalidConfig,
                    "loaded_at_field and loaded_at_query cannot be set at the same time on source `{}.{}`",
                    source_name,
                    table_name
                ));
            }
            (Some(field), None) => {
                config.loaded_at_field = Some(field);
                config.loaded_at_query = Some(String::new()).into();
            }
            (None, Some(query)) => {
                config.loaded_at_field = Some(String::new());
                config.loaded_at_query = Some(query).into();
            }
            (None, None) => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbt_jinja_utils::serde::Omissible;
    use dbt_schemas::schemas::common::{FreshnessDefinition, FreshnessPeriod, FreshnessRules};

    fn static_analysis_config(origin: SchemaOrigin) -> Option<StaticAnalysisConfig> {
        Some(StaticAnalysisConfig {
            schema_origin: Some(dbt_yaml::Spanned::new(origin)),
        })
    }

    fn schema_origin_of(config: &SourceConfig) -> SchemaOrigin {
        config.resolved_schema_origin()
    }

    /// A table that sets the origin overrides its source. A table that does
    /// not set it takes the origin of its source. With no origin at either
    /// level the source is remote.
    #[test]
    fn a_table_overrides_the_schema_origin_of_its_source() {
        use SchemaOrigin::{Local, Remote};
        let source = |origin| SourceConfig {
            static_analysis_config: static_analysis_config(origin),
            ..Default::default()
        };
        let table = |origin| TablesConfig {
            static_analysis_config: static_analysis_config(origin),
            ..Default::default()
        };
        let merge = |source: Option<&SourceConfig>, table: &TablesConfig| {
            merge_table_into_schema_config(source, table, "raw", "orders").unwrap()
        };

        assert_eq!(
            schema_origin_of(&merge(Some(&source(Local)), &table(Remote))),
            Remote
        );
        assert_eq!(
            schema_origin_of(&merge(Some(&source(Remote)), &table(Local))),
            Local
        );
        assert_eq!(
            schema_origin_of(&merge(Some(&source(Local)), &TablesConfig::default())),
            Local
        );
        assert_eq!(schema_origin_of(&merge(None, &table(Local))), Local);
        assert_eq!(
            schema_origin_of(&merge(None, &TablesConfig::default())),
            Remote
        );
    }

    /// The deprecated `schema_origin` key is still read, on a source and on a
    /// table. A table overrides its source whichever key each of them uses.
    #[test]
    fn a_table_overrides_its_source_with_either_schema_origin_key() {
        use SchemaOrigin::{Local, Remote};
        let source_old = |origin| SourceConfig {
            schema_origin: Some(origin),
            ..Default::default()
        };
        let source_new = |origin| SourceConfig {
            static_analysis_config: static_analysis_config(origin),
            ..Default::default()
        };
        let table_old = |origin| TablesConfig {
            schema_origin: Some(origin),
            ..Default::default()
        };
        let table_new = |origin| TablesConfig {
            static_analysis_config: static_analysis_config(origin),
            ..Default::default()
        };
        let merge = |source: Option<&SourceConfig>, table: &TablesConfig| {
            schema_origin_of(
                &merge_table_into_schema_config(source, table, "raw", "orders").unwrap(),
            )
        };

        // The deprecated key alone, on either level.
        assert_eq!(
            merge(Some(&source_old(Local)), &TablesConfig::default()),
            Local
        );
        assert_eq!(merge(None, &table_old(Local)), Local);
        // A table overrides its source with the same key and with the other.
        assert_eq!(merge(Some(&source_old(Local)), &table_old(Remote)), Remote);
        assert_eq!(merge(Some(&source_old(Local)), &table_new(Remote)), Remote);
        assert_eq!(merge(Some(&source_new(Local)), &table_old(Remote)), Remote);
        assert_eq!(merge(Some(&source_new(Remote)), &table_old(Local)), Local);
    }

    /// One config block sets the origin with one key. A block with both is an
    /// error that names the block, at the source and at the table.
    #[test]
    fn a_block_with_both_schema_origin_keys_is_an_error() {
        use SchemaOrigin::{Local, Remote};
        let both_on_source = SourceConfig {
            schema_origin: Some(Local),
            static_analysis_config: static_analysis_config(Remote),
            ..Default::default()
        };
        let both_on_table = TablesConfig {
            schema_origin: Some(Local),
            // The same value is no excuse: one of the two keys has to go.
            static_analysis_config: static_analysis_config(Local),
            ..Default::default()
        };
        let message = |source: Option<&SourceConfig>, table: &TablesConfig| {
            let err = merge_table_into_schema_config(source, table, "raw", "orders")
                .expect_err("a block with both keys must not merge");
            assert_eq!(err.code, ErrorCode::InvalidConfig);
            err.to_string()
        };

        let on_source = message(Some(&both_on_source), &TablesConfig::default());
        assert!(on_source.contains("source `raw`"), "{on_source}");
        let on_table = message(None, &both_on_table);
        assert!(on_table.contains("source table `raw.orders`"), "{on_table}");
        for text in [&on_source, &on_table] {
            assert!(text.contains("`schema_origin`"), "{text}");
            assert!(
                text.contains("`static_analysis_config.schema_origin`"),
                "{text}"
            );
        }

        // An empty `static_analysis_config` block sets no origin.
        let empty_block = TablesConfig {
            schema_origin: Some(Local),
            static_analysis_config: Some(StaticAnalysisConfig::default()),
            ..Default::default()
        };
        assert_eq!(
            schema_origin_of(
                &merge_table_into_schema_config(None, &empty_block, "raw", "orders").unwrap()
            ),
            Local
        );
    }

    /// The same rule for `dbt_project.yml`: the error names the path of the
    /// block. Different keys on different levels are not an error.
    #[test]
    fn a_project_block_with_both_schema_origin_keys_is_an_error() {
        let project = |yml: &str| -> ProjectSourceConfig {
            dbt_jinja_utils::serde::from_yaml_raw(yml, None, false, None)
                .expect("a valid sources block")
        };

        let both = project(
            r#"
my_project:
  +schema_origin: local
  legacy:
    +schema_origin: local
    +static_analysis_config:
      schema_origin: remote
"#,
        );
        let err = check_project_schema_origin_keys(&both, "sources")
            .expect_err("a block with both keys must be rejected");
        assert_eq!(err.code, ErrorCode::InvalidConfig);
        let message = err.to_string();
        assert!(
            message.contains("`sources.my_project.legacy` in dbt_project.yml"),
            "{message}"
        );

        let on_two_levels = project(
            r#"
my_project:
  +schema_origin: local
  legacy:
    +static_analysis_config:
      schema_origin: remote
"#,
        );
        check_project_schema_origin_keys(&on_two_levels, "sources")
            .expect("two levels may use different keys");
    }

    fn source_with(name: &str, schema: Option<&str>) -> SourceProperties {
        SourceProperties {
            config: None,
            database: None,
            schema: schema.map(str::to_string),
            catalog: None,
            description: None,
            loader: None,
            name: name.to_string(),
            quoting: None,
            tables: None,
        }
    }

    fn table_with(name: &str, identifier: Option<&str>) -> Tables {
        Tables {
            columns: None,
            config: None,
            data_tests: None,
            description: None,
            external: None,
            identifier: identifier.map(str::to_string),
            loader: None,
            name: name.to_string(),
            quoting: None,
            tests: None,
        }
    }

    /// Regression test for dbt-core#16366: a table-level `config.schema`
    /// must survive deserialization instead of being silently dropped.
    #[test]
    fn table_config_schema_is_retained_from_yaml() {
        let table: Tables = dbt_jinja_utils::serde::from_yaml_raw(
            r#"
name: STUDENT_ACADEMIC_UNIT
config:
  schema: sa_das_sadb_ingest_mi
"#,
            None,
            false,
            None,
        )
        .expect("a valid table block");
        assert_eq!(
            table.config.as_ref().and_then(|c| c.schema.as_deref()),
            Some("sa_das_sadb_ingest_mi")
        );
    }

    #[test]
    fn test_resolve_relation_parts_schema_omitted_defaults_to_source_name() {
        let source = source_with("dummy_src", None);
        let table = table_with("src", None);
        let (_, schema, _) =
            resolve_relation_parts(&source, &table, "src", "default_db", None, None);
        assert_eq!(schema, "dummy_src");
    }

    #[test]
    fn test_resolve_relation_parts_schema_explicit_empty_defaults_to_source_name() {
        let source = source_with("dummy_src", Some(""));
        let table = table_with("src", None);
        let (_, schema, _) =
            resolve_relation_parts(&source, &table, "src", "default_db", None, None);
        assert_eq!(schema, "dummy_src");
    }

    #[test]
    fn test_resolve_relation_parts_schema_explicit_non_empty_is_kept() {
        let source = source_with("dummy_src", Some("custom_schema"));
        let table = table_with("src", None);
        let (_, schema, _) =
            resolve_relation_parts(&source, &table, "src", "default_db", None, None);
        assert_eq!(schema, "custom_schema");
    }

    /// dbt-core#16366: a table-level `config.schema` override wins over the
    /// parent source's schema, and over the source name when the source
    /// schema is omitted.
    #[test]
    fn test_resolve_relation_parts_config_schema_overrides_source_schema() {
        let source = source_with("sadb", Some("sa_das_sadb_ingest"));
        let table = table_with("STUDENT_ACADEMIC_UNIT", None);
        let (_, schema, _) = resolve_relation_parts(
            &source,
            &table,
            "STUDENT_ACADEMIC_UNIT",
            "compile_db",
            None,
            Some("sa_das_sadb_ingest_mi"),
        );
        assert_eq!(schema, "sa_das_sadb_ingest_mi");
    }

    #[test]
    fn test_resolve_relation_parts_config_schema_overrides_source_name() {
        let source = source_with("sadb", None);
        let table = table_with("STUDENT_ACADEMIC_UNIT", None);
        let (_, schema, _) = resolve_relation_parts(
            &source,
            &table,
            "STUDENT_ACADEMIC_UNIT",
            "compile_db",
            None,
            Some("sa_das_sadb_ingest_mi"),
        );
        assert_eq!(schema, "sa_das_sadb_ingest_mi");
    }

    #[test]
    fn test_resolve_relation_parts_config_schema_explicit_empty_falls_back() {
        let source = source_with("sadb", Some("sa_das_sadb_ingest"));
        let table = table_with("STUDENT_ACADEMIC_UNIT", None);
        let (_, schema, _) = resolve_relation_parts(
            &source,
            &table,
            "STUDENT_ACADEMIC_UNIT",
            "compile_db",
            None,
            Some(""),
        );
        assert_eq!(schema, "sa_das_sadb_ingest");
    }

    #[test]
    fn test_resolve_relation_parts_identifier_omitted_defaults_to_table_name() {
        let source = source_with("dummy_src", None);
        let table = table_with("src", None);
        let (_, _, identifier) =
            resolve_relation_parts(&source, &table, "src", "default_db", None, None);
        assert_eq!(identifier, "src");
    }

    #[test]
    fn test_resolve_relation_parts_identifier_explicit_empty_defaults_to_table_name() {
        let source = source_with("dummy_src", None);
        let table = table_with("src", Some(""));
        let (_, _, identifier) =
            resolve_relation_parts(&source, &table, "src", "default_db", None, None);
        assert_eq!(identifier, "src");
    }

    #[test]
    fn test_resolve_relation_parts_identifier_explicit_non_empty_is_kept() {
        let source = source_with("dummy_src", None);
        let table = table_with("src", Some("custom_identifier"));
        let (_, _, identifier) =
            resolve_relation_parts(&source, &table, "src", "default_db", None, None);
        assert_eq!(identifier, "custom_identifier");
    }

    #[test]
    fn test_resolve_relation_parts_database_omitted_defaults_to_default_database() {
        let source = source_with("dummy_src", None);
        let table = table_with("src", None);
        let (database, _, _) =
            resolve_relation_parts(&source, &table, "src", "default_db", None, None);
        assert_eq!(database, "default_db");
    }

    #[test]
    fn test_resolve_relation_parts_database_from_catalog_when_source_omits_it() {
        let source = source_with("dummy_src", None);
        let table = table_with("src", None);
        let (database, _, _) = resolve_relation_parts(
            &source,
            &table,
            "src",
            "default_db",
            Some("rest_attached"),
            None,
        );
        assert_eq!(database, "rest_attached");
    }

    #[test]
    fn test_resolve_relation_parts_catalog_wins_over_explicit_database() {
        // `catalog_database` takes precedence over model/target database config
        // for every other catalog type that defines it (Horizon, Unity, BigLake);
        // DuckDB routing matches that same contract here.
        let mut source = source_with("dummy_src", None);
        source.database = Some("explicit_db".to_string());
        let table = table_with("src", None);
        let (database, _, _) = resolve_relation_parts(
            &source,
            &table,
            "src",
            "default_db",
            Some("rest_attached"),
            None,
        );
        assert_eq!(database, "rest_attached");
    }

    #[test]
    fn test_resolve_relation_parts_catalog_wins_over_explicit_empty_database() {
        let mut source = source_with("dummy_src", None);
        source.database = Some(String::new());
        let table = table_with("src", None);
        let (database, _, _) = resolve_relation_parts(
            &source,
            &table,
            "src",
            "default_db",
            Some("rest_attached"),
            None,
        );
        assert_eq!(database, "rest_attached");
    }

    #[test]
    fn test_resolve_relation_parts_catalog_does_not_affect_schema() {
        // Routing is database-only: schema keeps `source.schema or source.name`,
        // matching dbt v1, which never derives a source's schema from a catalog.
        let source = source_with("dummy_src", None);
        let table = table_with("src", None);
        let (_, schema, _) = resolve_relation_parts(
            &source,
            &table,
            "src",
            "default_db",
            Some("rest_attached"),
            None,
        );
        assert_eq!(schema, "dummy_src");
    }

    #[test]
    fn test_resolve_relation_parts_database_explicit_empty_is_kept() {
        let mut source = source_with("dummy_src", None);
        source.database = Some(String::new());
        let table = table_with("src", None);
        let (database, _, _) =
            resolve_relation_parts(&source, &table, "src", "default_db", None, None);
        assert_eq!(database, "");
    }

    #[test]
    fn table_adapter_overrides_source_adapter() {
        let source = SourceConfig {
            adapter: Some(AdapterType::Bigquery),
            ..Default::default()
        };
        let inherited =
            merge_table_into_schema_config(Some(&source), &TablesConfig::default(), "src", "t")
                .unwrap();
        assert_eq!(inherited.adapter, Some(AdapterType::Bigquery));

        let table = TablesConfig {
            adapter: Some(AdapterType::Databricks),
            ..Default::default()
        };
        let overridden = merge_table_into_schema_config(Some(&source), &table, "src", "t").unwrap();
        assert_eq!(overridden.adapter, Some(AdapterType::Databricks));
    }

    /// dbt-core#16366: a table-level `config.schema` is carried into the
    /// merged config, wins over a source-level one, and a table without one
    /// inherits the source-level value.
    #[test]
    fn table_schema_overrides_source_config_schema() {
        let source = SourceConfig {
            schema: Some("sa_das_sadb_ingest".to_string()),
            ..Default::default()
        };
        let inherited =
            merge_table_into_schema_config(Some(&source), &TablesConfig::default(), "src", "t")
                .unwrap();
        assert_eq!(inherited.schema.as_deref(), Some("sa_das_sadb_ingest"));

        let table = TablesConfig {
            schema: Some("sa_das_sadb_ingest_mi".to_string()),
            ..Default::default()
        };
        let overridden = merge_table_into_schema_config(Some(&source), &table, "src", "t").unwrap();
        assert_eq!(overridden.schema.as_deref(), Some("sa_das_sadb_ingest_mi"));

        let table_only = merge_table_into_schema_config(None, &table, "src", "t").unwrap();
        assert_eq!(table_only.schema.as_deref(), Some("sa_das_sadb_ingest_mi"));
    }

    #[test]
    fn test_merge_freshness_unwrapped_update_overrides_base() {
        // When both base and update have values, update fields win; unset fields inherit from base.
        let base = FreshnessDefinition {
            error_after: Some(FreshnessRules {
                count: Some(5),
                period: Some(FreshnessPeriod::hour),
            }),
            warn_after: Some(FreshnessRules {
                count: Some(3),
                period: Some(FreshnessPeriod::hour),
            }),
            filter: Some("base_filter".to_string()),
            ..Default::default()
        };
        let update = FreshnessDefinition {
            error_after: Some(FreshnessRules {
                count: Some(10),
                period: Some(FreshnessPeriod::day),
            }),
            warn_after: None,
            filter: None,
            ..Default::default()
        };

        let result = merge_freshness_unwrapped(Some(&base), Some(&update)).unwrap();
        // error_after comes from update
        assert_eq!(result.error_after.as_ref().unwrap().count, Some(10));
        // warn_after and filter inherit from base
        assert_eq!(result.warn_after.as_ref().unwrap().count, Some(3));
        assert_eq!(result.filter.as_deref(), Some("base_filter"));
    }

    #[test]
    fn test_merge_freshness_unwrapped_inherit_from_base() {
        // When update is None, base should be inherited
        let base = FreshnessDefinition {
            error_after: Some(FreshnessRules {
                count: Some(5),
                period: Some(FreshnessPeriod::hour),
            }),
            warn_after: Some(FreshnessRules {
                count: Some(3),
                period: Some(FreshnessPeriod::hour),
            }),
            filter: None,
            ..Default::default()
        };

        let result = merge_freshness_unwrapped(Some(&base), None);
        assert_eq!(result, Some(base));
    }

    #[test]
    fn test_merge_freshness_unwrapped_no_base() {
        // When base is None but update has value, use update
        let update = FreshnessDefinition {
            error_after: Some(FreshnessRules {
                count: Some(10),
                period: Some(FreshnessPeriod::day),
            }),
            warn_after: None,
            filter: None,
            ..Default::default()
        };

        let result = merge_freshness_unwrapped(None, Some(&update));
        assert_eq!(result, Some(update));
    }

    #[test]
    fn test_merge_freshness_unwrapped_both_none() {
        // When both are None, result should be None
        let result = merge_freshness_unwrapped(None, None);
        assert_eq!(result, Some(FreshnessDefinition::default()));
    }

    #[test]
    fn test_merge_freshness_present_null_inhibits() {
        // Present but null freshness should return None (inhibits freshness)
        let base = Omissible::Present(Some(FreshnessDefinition {
            error_after: Some(FreshnessRules {
                count: Some(5),
                period: Some(FreshnessPeriod::hour),
            }),
            warn_after: None,
            filter: None,
            ..Default::default()
        }));

        let update = Omissible::Present(None);
        let result = merge_freshness(&base, &update);
        assert_eq!(result, None);
    }

    #[test]
    fn test_merge_freshness_present_with_value() {
        // Present with value should use the value
        let base = Omissible::Present(Some(FreshnessDefinition {
            error_after: Some(FreshnessRules {
                count: Some(5),
                period: Some(FreshnessPeriod::hour),
            }),
            warn_after: None,
            filter: None,
            ..Default::default()
        }));

        let update_value = FreshnessDefinition {
            error_after: Some(FreshnessRules {
                count: Some(10),
                period: Some(FreshnessPeriod::day),
            }),
            warn_after: Some(FreshnessRules {
                count: Some(5),
                period: Some(FreshnessPeriod::day),
            }),
            filter: None,
            ..Default::default()
        };

        let update = Omissible::Present(Some(update_value.clone()));
        let result = merge_freshness(&base, &update);
        assert_eq!(result, Some(update_value));
    }

    #[test]
    fn test_merge_freshness_omitted_inherits_base() {
        // Omitted freshness should inherit from base
        let base_value = FreshnessDefinition {
            error_after: Some(FreshnessRules {
                count: Some(5),
                period: Some(FreshnessPeriod::hour),
            }),
            warn_after: None,
            filter: None,
            ..Default::default()
        };
        let base = Omissible::Present(Some(base_value.clone()));

        let update = Omissible::Omitted;
        let result = merge_freshness(&base, &update);
        assert_eq!(result, Some(base_value));
    }

    #[test]
    fn test_merge_freshness_omitted_no_base() {
        // Omitted freshness with no base should return default (META-5461)
        let base = Omissible::Omitted;
        let update = Omissible::Omitted;
        let result = merge_freshness(&base, &update);
        assert_eq!(result, Some(FreshnessDefinition::default()));
    }

    #[test]
    fn test_merge_freshness_project_null_inhibits_when_table_omitted() {
        // Project-level `+freshness: null` + table omitted → None (META-7188)
        let base = Omissible::Present(None);
        let update = Omissible::Omitted;
        assert_eq!(merge_freshness(&base, &update), None);
    }

    #[test]
    fn test_merge_freshness_table_null_opts_out() {
        // Table-level `config: freshness: null` → None, even when the source level sets rules.
        //
        // Together with `test_merge_freshness_omitted_no_base` this is what makes `None` mean
        // "the user explicitly opted out" and nothing else — `dbt-freshness`'s
        // `collects_freshness_during_build` relies on that distinction to skip the metadata
        // query for opted-out sources only (dbt-labs/dbt-core#14534).
        let base = Omissible::Present(Some(FreshnessDefinition {
            warn_after: Some(FreshnessRules {
                count: Some(12),
                period: Some(FreshnessPeriod::hour),
            }),
            ..Default::default()
        }));
        assert_eq!(merge_freshness(&base, &Omissible::Present(None)), None);
        assert_eq!(
            merge_freshness(&Omissible::Omitted, &Omissible::Present(None)),
            None
        );
    }

    #[test]
    fn test_merge_freshness_partial_update_overrides_completely() {
        // Test that partial updates in the update completely override base
        // This validates the comment about mantle logic
        let base = Omissible::Present(Some(FreshnessDefinition {
            error_after: Some(FreshnessRules {
                count: Some(5),
                period: Some(FreshnessPeriod::hour),
            }),
            warn_after: Some(FreshnessRules {
                count: Some(3),
                period: Some(FreshnessPeriod::hour),
            }),
            filter: Some("base_filter".to_string()),
            ..Default::default()
        }));

        // Update only has error_after; warn_after and filter should be inherited from base.
        let update_value = FreshnessDefinition {
            error_after: Some(FreshnessRules {
                count: Some(10),
                period: Some(FreshnessPeriod::day),
            }),
            warn_after: None,
            filter: None,
            ..Default::default()
        };

        let update = Omissible::Present(Some(update_value));
        let result = merge_freshness(&base, &update);

        let merged = result.unwrap();
        // error_after comes from update
        assert_eq!(merged.error_after.as_ref().unwrap().count, Some(10));
        // warn_after and filter are inherited from base
        assert_eq!(merged.warn_after.as_ref().unwrap().count, Some(3));
        assert_eq!(merged.filter.as_deref(), Some("base_filter"));
    }

    #[test]
    fn test_merge_freshness_inherits_nested_loaded_at_metadata() {
        let base = FreshnessDefinition {
            loaded_at_field: Some("SRC_LOADED_AT".to_string()),
            ..Default::default()
        };
        let update = FreshnessDefinition {
            warn_after: Some(FreshnessRules {
                count: Some(3),
                period: Some(FreshnessPeriod::hour),
            }),
            ..Default::default()
        };

        let result = merge_freshness_unwrapped(Some(&base), Some(&update)).unwrap();
        assert_eq!(result.loaded_at_field.as_deref(), Some("SRC_LOADED_AT"));
        assert_eq!(result.loaded_at_query, None);
        assert_eq!(result.warn_after.as_ref().unwrap().count, Some(3));
    }

    #[test]
    fn test_merge_freshness_loaded_at_query_clears_inherited_field() {
        let base = FreshnessDefinition {
            loaded_at_field: Some("SRC_LOADED_AT".to_string()),
            ..Default::default()
        };
        let update = FreshnessDefinition {
            loaded_at_query: Some("select max(loaded_at) from source_table".to_string()),
            ..Default::default()
        };

        let result = merge_freshness_unwrapped(Some(&base), Some(&update)).unwrap();
        assert_eq!(result.loaded_at_field, None);
        assert_eq!(
            result.loaded_at_query.as_deref(),
            Some("select max(loaded_at) from source_table")
        );
    }

    #[test]
    fn test_merge_freshness_loaded_at_field_clears_inherited_query() {
        let base = FreshnessDefinition {
            loaded_at_query: Some("select max(loaded_at) from source_table".to_string()),
            ..Default::default()
        };
        let update = FreshnessDefinition {
            loaded_at_field: Some("TABLE_LOADED_AT".to_string()),
            ..Default::default()
        };

        let result = merge_freshness_unwrapped(Some(&base), Some(&update)).unwrap();
        assert_eq!(result.loaded_at_field.as_deref(), Some("TABLE_LOADED_AT"));
        assert_eq!(result.loaded_at_query, None);
    }

    #[test]
    fn test_freshness_loaded_at_field_overrides_top_level_query() {
        let mut config = SourceConfig {
            loaded_at_field: Some(String::new()),
            loaded_at_query: Some("select max(src_loaded_at) from source_table".to_string()).into(),
            freshness: Omissible::Present(Some(FreshnessDefinition {
                loaded_at_field: Some("FRESHNESS_LOADED_AT".to_string()),
                ..Default::default()
            })),
            ..Default::default()
        };

        apply_freshness_loaded_at_override(&mut config, "src", "table").unwrap();

        assert_eq!(
            config.loaded_at_field.as_deref(),
            Some("FRESHNESS_LOADED_AT")
        );
        assert_eq!(config.loaded_at_query.0.as_deref(), Some(""));
    }

    #[test]
    fn test_freshness_loaded_at_query_overrides_top_level_field() {
        let mut config = SourceConfig {
            loaded_at_field: Some("SRC_LOADED_AT".to_string()),
            loaded_at_query: Some(String::new()).into(),
            freshness: Omissible::Present(Some(FreshnessDefinition {
                loaded_at_query: Some(
                    "select max(freshness_loaded_at) from source_table".to_string(),
                ),
                ..Default::default()
            })),
            ..Default::default()
        };

        apply_freshness_loaded_at_override(&mut config, "src", "table").unwrap();

        assert_eq!(config.loaded_at_field.as_deref(), Some(""));
        assert_eq!(
            config.loaded_at_query.0.as_deref(),
            Some("select max(freshness_loaded_at) from source_table")
        );
    }

    #[test]
    fn test_freshness_loaded_at_field_and_query_conflict_errors() {
        let mut config = SourceConfig {
            freshness: Omissible::Present(Some(FreshnessDefinition {
                loaded_at_field: Some("LOADED_AT".to_string()),
                loaded_at_query: Some("select max(loaded_at) from source_table".to_string()),
                ..Default::default()
            })),
            ..Default::default()
        };

        let err = apply_freshness_loaded_at_override(&mut config, "src", "table")
            .expect_err("nested freshness peers should be mutually exclusive");
        assert!(
            err.to_string()
                .contains("loaded_at_field and loaded_at_query cannot be set at the same time"),
            "error must name the conflict; got: {err}"
        );
    }

    // ── merge_loaded_at_pair ──────────────────────────────────────────────
    //
    // These unit tests pin the RIGHT (`field`, `query`) pair after merge for
    // every state-relevant input combination. The e2e tests in
    // `crates/dbt-cli/tests/dbt_conformance/regression.rs` cannot make this
    // assertion because parse-success/parse-failure goldens only see the CLI
    // summary, not the per-row resolved config. This block addresses that
    // exactly: any merge-logic regression that produces a different result
    // for any of these inputs trips one or more of these tests.

    /// Table-level `loaded_at_field` overrides source-level `loaded_at_query`.
    /// The *inherited* peer must be cleared on the override row.
    #[test]
    fn test_merge_loaded_at_pair_table_field_clears_inherited_query() {
        let result = merge_loaded_at_pair(
            None,                               // source_field
            Some("select max(load_ts) from x"), // source_query
            Some("LOAD_TIMESTAMP"),             // table_field — override
            None,                               // table_query
        )
        .expect("must not error: cross-level peer-clearing is valid");
        assert_eq!(
            result.field, "LOAD_TIMESTAMP",
            "table-level loaded_at_field override must survive the merge"
        );
        assert_eq!(
            result.query, "",
            "inherited source-level loaded_at_query must be cleared by table-level field override"
        );
    }

    /// Mirror direction: table-level `loaded_at_query` overrides source-level
    /// `loaded_at_field`. Guards against an asymmetric fix that handles only
    /// one direction.
    #[test]
    fn test_merge_loaded_at_pair_table_query_clears_inherited_field() {
        let result = merge_loaded_at_pair(
            Some("SRC_LOADED_AT"),                // source_field
            None,                                 // source_query
            None,                                 // table_field
            Some("select max(custom_ts) from y"), // table_query — override
        )
        .expect("must not error: cross-level peer-clearing is valid");
        assert_eq!(
            result.field, "",
            "inherited source-level loaded_at_field must be cleared by table-level query override"
        );
        assert_eq!(
            result.query, "select max(custom_ts) from y",
            "table-level loaded_at_query override must survive the merge"
        );
    }

    /// Sibling table with NO table-level override on the SAME source: must
    /// inherit source-level values untouched. Together with the override
    /// tests above, proves the peer-clearing is selective to override rows
    /// rather than a broad clear.
    #[test]
    fn test_merge_loaded_at_pair_no_table_override_inherits_source() {
        let result = merge_loaded_at_pair(
            Some("SRC_LOADED_AT"), // source_field
            None,                  // source_query
            None,                  // table_field
            None,                  // table_query
        )
        .expect("must not error: only source-level field is set");
        assert_eq!(
            result.field, "SRC_LOADED_AT",
            "non-override table must inherit source-level loaded_at_field"
        );
        assert_eq!(result.query, "", "no query anywhere → empty");
    }

    /// Genuine misuse — both peers set in the SAME (table) `config:` block.
    /// Must error with the exact validation message; the merge cannot
    /// silently swallow the conflict.
    #[test]
    fn test_merge_loaded_at_pair_both_in_same_table_block_errors() {
        let err = merge_loaded_at_pair(
            None,
            None,
            Some("TS"),                             // table_field
            Some("select max(ts) from {{ this }}"), // table_query — same block!
        )
        .expect_err("both peers in the same table block must error");
        assert!(
            err.contains("loaded_at_field and loaded_at_query cannot be set at the same time"),
            "error must name the conflict; got: {err}"
        );
    }

    /// Same-block conflict at the SOURCE level (no table-level override).
    /// Even without table-level config the validation must fire if the
    /// inherited pair conflicts. Discriminates against a buggy fix that
    /// only checks for table-level conflicts.
    #[test]
    fn test_merge_loaded_at_pair_both_at_source_level_errors() {
        let err = merge_loaded_at_pair(
            Some("SRC_LOADED_AT"),         // source_field
            Some("select max(ts) from x"), // source_query
            None,
            None,
        )
        .expect_err("both peers inherited at the source level must error");
        assert!(
            err.contains("loaded_at_field and loaded_at_query cannot be set at the same time"),
            "error must name the conflict; got: {err}"
        );
    }

    /// Empty everywhere → both empty, no error. Pin the no-op case so a
    /// future bug that spuriously errors on absent freshness is caught.
    #[test]
    fn test_merge_loaded_at_pair_all_none() {
        let result =
            merge_loaded_at_pair(None, None, None, None).expect("absent peers must not error");
        assert_eq!(result.field, "");
        assert_eq!(result.query, "");
    }

    /// Runs the real emitter under a root span and reads the probe counter.
    #[test]
    fn probe_counts_a_source_table_that_sets_schema_origin() {
        use dbt_common::tracing::dbt_metrics::FusionMetricKey;
        use dbt_tracing::{
            TelemetryOutputFlags,
            emit::create_root_info_span,
            init::create_tracing_subcriber_with_layer,
            metrics::get_metric,
            test_support::mocks::{MockDynSpanEvent, test_data_layer},
        };

        let unset = SourceConfig::default();
        // An explicit `remote` is the default value, and still a use of the key.
        let remote = SourceConfig {
            schema_origin: Some(SchemaOrigin::Remote),
            ..Default::default()
        };
        let local = SourceConfig {
            schema_origin: Some(SchemaOrigin::Local),
            ..Default::default()
        };
        let subscriber = create_tracing_subcriber_with_layer(
            tracing::level_filters::LevelFilter::TRACE,
            test_data_layer(1, None, false, std::iter::empty(), std::iter::empty()),
            &[],
        )
        .expect("test tracing subscriber should be valid");

        // Metrics are stored on the root span, so run inside one.
        let hits = tracing::subscriber::with_default(subscriber, || {
            let _root = create_root_info_span(MockDynSpanEvent {
                name: "root".to_string(),
                flags: TelemetryOutputFlags::ALL,
                ..Default::default()
            })
            .entered();
            for config in [&unset, &remote, &local] {
                probe_source_schema_origin(config);
            }
            get_metric(FusionMetricKey::CompatibilityProbe(
                NamedProbe::SourceSchemaOriginConfig.into(),
            ))
        });

        assert_eq!(hits, 2);
    }
}
