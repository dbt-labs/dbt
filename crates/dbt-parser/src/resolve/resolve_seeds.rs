use crate::args::ResolveArgs;
use crate::dbt_project_config::{NodeLayers, ProjectConfigResolver, RootProjectConfigs};
use crate::renderer::strip_warehouse_keys_in_config_block;
use crate::resolve::injected_properties::{
    self, InjectedPropertiesByKind, InjectedPropertiesReader, NoInjectedPropertiesByKind,
    ReadInjectedProperties,
};
use crate::resolve::resolvable_node::{ResolvableNode, ResolveCtx};
use crate::resolve::resolve_utils::{
    RawProjectConfigsByAdapter, err_resource_name_has_spaces, extract_config_map,
    lake_compute_default_catalog_name, node_effective_propagation_target, resolve_node_quoting,
    select_node_adapter, validate_lake_compute_catalog,
};
use crate::utils::{
    RelationComponents, get_node_fqn, node_starting_database_and_schema,
    register_duplicate_resource, trigger_duplicate_errors, update_node_relation_components,
};
use crate::validation::check_node_static_analysis;
use async_trait::async_trait;
use dbt_adapter::load_catalogs;
use dbt_adapter_core::AdapterType;
use dbt_common::io_args::{StaticAnalysisKind, StaticAnalysisOffReason};
use dbt_common::path::DbtPath;
use dbt_common::tracing::dbt_emit::{emit_error_log_from_fs_error, emit_warn_log_from_fs_error};
use dbt_common::{ErrorCode, FsResult, fs_err, stdfs};
use dbt_frontend_common::Dialect;
use dbt_jinja_utils::jinja_environment::JinjaEnv;
use dbt_jinja_utils::node_resolver::NodeResolver;
use dbt_jinja_utils::phases::AdapterScopes;
use dbt_jinja_utils::serde::into_typed_with_jinja;
use dbt_jinja_utils::utils::dependency_package_name_from_ctx;
use dbt_schemas::dbt_utils::validate_delimiter;
use dbt_schemas::schemas::common::{DbtChecksum, DbtMaterialization, DbtQuoting, NodeDependsOn};
use dbt_schemas::schemas::dbt_catalogs_deprecated::LoadedCatalogs;
use dbt_schemas::schemas::dbt_column::process_columns;
use dbt_schemas::schemas::project::WarningEmission;
use dbt_schemas::schemas::properties::SeedProperties;
use dbt_schemas::schemas::relations::relation_owner_adapter;
use dbt_schemas::schemas::telemetry::NodeType;
use dbt_schemas::schemas::{CommonAttributes, DbtSeed, DbtSeedAttr, NodeBaseAttributes};
use dbt_schemas::state::{DbtPackage, GenericTestAsset};
use dbt_schemas::state::{ModelStatus, NodeResolverTracker};
use indexmap::IndexMap;
use minijinja::value::Value as MinijinjaValue;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use super::properties_index::PropertiesEntry;
use super::resolve_tests::persist_generic_data_tests::TestableNodeTrait;
use super::resolve_tests::persist_generic_data_tests::{
    TestUnrenderedConfigs, extract_test_unrendered_configs,
};

/// How a package's seeds resolve. `P` names the properties that are injected into the
/// entries of seeds.
pub(crate) struct Seeds<P = NoInjectedPropertiesByKind>(PhantomData<P>);

impl<P> Default for Seeds<P> {
    fn default() -> Self {
        Seeds(PhantomData)
    }
}

#[async_trait]
impl<P: InjectedPropertiesByKind> ResolvableNode for Seeds<P> {
    fn properties_keys(&self) -> &'static [&'static str] {
        &["seeds"]
    }

    async fn resolve(&self, ctx: &mut ResolveCtx<'_>) -> FsResult<()> {
        let injected = InjectedPropertiesReader::of::<P::Seed>(ctx);
        // Resolve seeds based on the dbt_state, database, schema, and project name
        let (seeds, disabled_seeds, injected) = resolve_seeds(
            ctx.arg,
            ctx.properties.take_entries("seeds"),
            ctx.package,
            &ctx.root_project_configs.adapter_quoting,
            ctx.dbt_state.root_package(),
            ctx.root_project_configs,
            ctx.database,
            ctx.schema,
            &ctx.parse_adapter_scopes,
            ctx.adapter_type,
            ctx.package_name,
            &ctx.jinja_env,
            &ctx.base_ctx,
            &mut ctx.collected_generic_tests,
            ctx.test_name_truncations,
            ctx.seen_generic_test_paths,
            &mut ctx.node_resolver,
            &injected,
        )
        .await?;
        ctx.nodes.seeds.extend(seeds);
        ctx.disabled_nodes.seeds.extend(disabled_seeds);
        injected_properties::give_back(ctx, injected, |ctx, unique_id| {
            ctx.nodes.seeds.get(unique_id).cloned()
        })
    }
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub async fn resolve_seeds(
    arg: &ResolveArgs,
    mut seed_properties: BTreeMap<String, PropertiesEntry>,
    package: &DbtPackage,
    // Authored quoting per declared adapter name. See `resolve_models`.
    adapter_quoting: &IndexMap<AdapterType, DbtQuoting>,
    root_package: &DbtPackage,
    root_project_configs: &RootProjectConfigs,
    database: &str,
    schema: &str,
    parse_adapter_scopes: &AdapterScopes,
    default_adapter: AdapterType,
    package_name: &str,
    jinja_env: &JinjaEnv,
    base_ctx: &BTreeMap<String, MinijinjaValue>,
    collected_generic_tests: &mut Vec<GenericTestAsset>,
    test_name_truncations: &mut HashMap<String, String>,
    seen_generic_test_paths: &mut HashMap<PathBuf, String>,
    node_resolver: &mut NodeResolver,
    injected: &InjectedPropertiesReader,
) -> FsResult<(
    HashMap<String, Arc<DbtSeed>>,
    HashMap<String, Arc<DbtSeed>>,
    Vec<(String, ReadInjectedProperties)>,
)> {
    // The injected properties of each seed whose entry has some, by the seed's unique id.
    let mut read_injected: Vec<(String, ReadInjectedProperties)> = Vec::new();
    let mut seeds: HashMap<String, Arc<DbtSeed>> = HashMap::new();
    let mut disabled_seeds: HashMap<String, Arc<DbtSeed>> = HashMap::new();
    let io_args = &arg.io;
    let catalogs = load_catalogs::fetch_catalogs();
    let use_catalogs_v2 = load_catalogs::fetch_use_catalogs_v2();
    let catalogs_state = match catalogs.as_deref() {
        Some(c) if use_catalogs_v2 => LoadedCatalogs::Active(c),
        Some(c) => LoadedCatalogs::Deprecated(c),
        None => LoadedCatalogs::None,
    };
    let dependency_package_name = dependency_package_name_from_ctx(jinja_env, base_ctx);

    let is_dependency = dependency_package_name.is_some();
    let mut raw_project_configs_by_adapter = RawProjectConfigsByAdapter::new(
        &package.raw_project_yml,
        is_dependency.then_some(&root_package.raw_project_yml),
        "seeds",
        default_adapter,
    )?;

    let raw_schema_yml_configs: BTreeMap<String, BTreeMap<String, dbt_yaml::Value>> =
        seed_properties
            .iter()
            .filter_map(|(name, mpe)| {
                let config_map = extract_config_map(&mpe.schema_value)?;
                Some((name.clone(), config_map))
            })
            .collect();

    // Raw (unrendered) schema.yml test config blocks, consumed by `persist` to populate
    // generic tests' unrendered_config with their schema.yml config.
    let raw_test_configs: BTreeMap<String, TestUnrenderedConfigs> = seed_properties
        .iter()
        .map(|(name, mpe)| {
            (
                name.clone(),
                extract_test_unrendered_configs(&mpe.schema_value),
            )
        })
        .collect();

    let mut seed_root_dirs: Vec<String> = package
        .dbt_project
        .seed_paths
        .clone()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|path| {
            Path::new(&path)
                .components()
                .next()
                .map(|comp| comp.as_os_str().to_string_lossy().to_string())
        })
        .collect();
    if seed_root_dirs.is_empty() {
        seed_root_dirs.push("seeds".to_string());
    }

    let config_resolver = ProjectConfigResolver::per_adapter(
        root_project_configs.seeds.clone(),
        |root| &root.seeds,
        root_project_configs,
        &package.dbt_project.seeds,
        dependency_package_name,
        arg.unconfigured_static_analysis(),
        default_adapter,
        arg.adapter_override,
    )?;

    // TODO: update this to be relative of the root project
    let mut duplicate_errors = Vec::new();
    // Track seed names seen so far (name → relative path) to detect duplicates across subdirs
    let mut seen_seed_names: HashMap<String, PathBuf> = HashMap::new();
    for seed_file in package.seed_files.iter() {
        // Validate that path extension is one of csv, parquet, or json
        let path = seed_file.path.clone();
        let path_extension = path.extension().unwrap_or_default().to_ascii_lowercase();
        if path_extension != "csv" && path_extension != "parquet" && path_extension != "json" {
            continue;
        }

        let seed_name_owned = if path_extension == "parquet" {
            let components: Vec<String> = path
                .iter()
                .map(|part| part.to_string_lossy().to_string())
                .collect();
            if components.len() >= 2 {
                let parent_component = &components[components.len() - 2];
                let parent_is_seed_root =
                    seed_root_dirs.iter().any(|root| root == parent_component);
                if parent_is_seed_root && components.len() == 2 {
                    path.file_stem()
                        .and_then(|s| s.to_str())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| parent_component.clone())
                } else {
                    parent_component.clone()
                }
            } else {
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| path.to_string_lossy().to_string())
            }
        } else {
            path.file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| path.to_string_lossy().to_string())
        };
        let seed_name = seed_name_owned.as_str();
        if seed_name.contains(' ') {
            return Err(err_resource_name_has_spaces(seed_name, &path));
        }

        // Detect two seeds with the same name in different subdirectories
        let original_file_path_for_name_check =
            stdfs::diff_paths(seed_file.base_path.join(&path), &io_args.in_dir)?;
        if let Some(existing_path) = seen_seed_names.get(seed_name) {
            let err_msg = format!(
                "dbt found two seeds with the name \"{}\".\n  Since these resources have the same name, dbt will be unable to find the correct resource when ref(\"{}\") is used.\n  To fix this, change the name of one of these resources:\n  - seed.{}.{} ({})\n  - seed.{}.{} ({})",
                seed_name,
                seed_name,
                package_name,
                seed_name,
                existing_path.display(),
                package_name,
                seed_name,
                original_file_path_for_name_check.display(),
            );
            duplicate_errors.push(
                *fs_err!(code => ErrorCode::InvalidConfig, loc => original_file_path_for_name_check.clone(), "{}", err_msg),
            );
            continue;
        }
        seen_seed_names.insert(seed_name.to_string(), original_file_path_for_name_check);

        let unique_id = format!("seed.{package_name}.{seed_name}");

        let fqn = get_node_fqn(
            package_name,
            path.to_owned(),
            vec![seed_name.to_owned()],
            package.dbt_project.seed_paths.as_ref().unwrap_or(&vec![]),
        );

        // TODO (deferred, not a bug here): dbt-core deep_merges the rendered and unrendered
        // schema.yml configs, which doubles list fields (e.g. tags) — the same class of issue as
        // the versioned-model `unrendered_config` divergence documented at
        // `.agents/skills/state-modified-conformance/SKILL.md` § "Versioned models" (GT4). Seeds have no
        // `versions:`, so there is nothing version-level to double-apply here today, but if seeds
        // ever grow one, do not replicate the duplication for the same reason models don't:
        // https://github.com/dbt-labs/dbt-mantle/blob/da5abca4f829b167bd1b1d5c6666c12cd8c719c0/core/dbt/parser/base.py#L424-L426
        let early_unrendered_config = if config_resolver.has_per_adapter_trees() {
            None
        } else {
            Some(raw_project_configs_by_adapter.unrendered_config(
                default_adapter,
                &fqn,
                raw_schema_yml_configs.get(seed_name),
                None,
                true,
            )?)
        };

        // Merge schema_file_info
        let (seed, patch_path) = if let Some(mut mpe) = seed_properties.remove(seed_name) {
            if !mpe.duplicate_paths.is_empty() {
                register_duplicate_resource(&mpe, seed_name, "seed", &mut duplicate_errors);
            }
            strip_warehouse_keys_in_config_block(
                &mut mpe.schema_value,
                seed_name,
                NodeType::Seed,
                dependency_package_name,
                WarningEmission::Emit,
            );
            // Read before the entry is typed as a seed's.
            if let Some(read) = injected.read(
                &mut mpe.schema_value,
                jinja_env,
                base_ctx,
                dependency_package_name,
            )? {
                read_injected.push((unique_id.clone(), read));
            }
            (
                into_typed_with_jinja::<SeedProperties, _>(
                    mpe.schema_value,
                    false,
                    jinja_env,
                    base_ctx,
                    &[],
                    dependency_package_name,
                    true,
                )?,
                Some(mpe.relative_path.clone()),
            )
        } else {
            (SeedProperties::empty(seed_name.to_owned()), None)
        };

        let resolved =
            config_resolver.resolve_node(&NodeLayers::new(&fqn, &[seed.config.as_ref()]));
        let mut properties_config = resolved.config;
        let static_analysis = properties_config.static_analysis.clone();
        check_node_static_analysis(
            &properties_config,
            arg.static_analysis,
            seed_name,
            dependency_package_name,
        );

        // See `resolve_models`: the flag overrides the config.
        let selected_adapter = select_node_adapter(
            properties_config.adapter,
            resolved.adapter,
            default_adapter,
            &path,
        )?;
        if selected_adapter == AdapterType::LakeCompute
            && properties_config.catalog_name.is_none()
            && properties_config.database.is_none()
        {
            let scope = parse_adapter_scopes
                .get(selected_adapter)
                .map_err(|e| e.with_location(path.to_path_buf()))?;
            properties_config.catalog_name =
                lake_compute_default_catalog_name(&scope.config).map(str::to_string);
        }
        if properties_config.enabled
            && selected_adapter == AdapterType::LakeCompute
            && let Err(err) = validate_lake_compute_catalog(
                parse_adapter_scopes,
                default_adapter,
                properties_config.catalog_name.as_deref(),
                catalogs_state,
            )
        {
            emit_error_log_from_fs_error(err.with_location(path.to_path_buf()));
            continue;
        }
        // Built above only when the alias table cannot change, which keeps the output order.
        let unrendered_config = match early_unrendered_config {
            Some(unrendered_config) => unrendered_config,
            None => raw_project_configs_by_adapter.unrendered_config(
                resolved.alias_adapter,
                &fqn,
                raw_schema_yml_configs.get(seed_name),
                None,
                true,
            )?,
        };

        // XXX: normalize column_types to uppercase if it is snowflake
        if matches!(selected_adapter, AdapterType::Snowflake)
            && let Some(column_types) = &properties_config.column_types
        {
            let column_types = column_types
                .iter()
                .map(|(k, v)| {
                    // Normalize column names for Snowflake case folding.
                    // If the key is not a valid unquoted identifier (e.g. contains
                    // spaces), auto-wrap it in double-quotes before parsing so it
                    // is treated as a quoted (case-preserving) identifier instead
                    // of being rejected. This matches Mantle behavior.
                    // Normalize column names for Snowflake case folding.
                    // If the key is not a valid unquoted identifier (e.g. it
                    // contains spaces), auto-wrap it in SQL double-quotes so it
                    // is treated as a case-preserving quoted identifier instead
                    // of being rejected. This matches Mantle behavior.
                    let key = k.as_str();
                    let sql;
                    let sql_str = if Dialect::Snowflake.parse_identifier(key).is_ok() {
                        key
                    } else {
                        sql = format!("\"{}\"", key.replace('"', "\"\""));
                        sql.as_str()
                    };
                    let normalized = Dialect::Snowflake
                        .parse_identifier(sql_str)
                        .map_err(|e| {
                            fs_err!(
                                code => ErrorCode::InvalidColumnReference,
                                loc => k.span().clone(),
                                "Invalid identifier: {e}",
                            )
                        })?
                        .to_value();
                    // Keep the key's YAML span so later diagnostics can point at it.
                    Ok((k.clone().map(|_| normalized), v.to_owned()))
                })
                .collect::<FsResult<_>>()?;

            properties_config.column_types = Some(column_types);
        }
        let is_enabled = properties_config.enabled;

        let columns = process_columns(
            seed.columns.as_ref(),
            properties_config
                .tags
                .inner()
                .clone()
                .map(|tags| tags.into()),
        )?;

        validate_delimiter(&properties_config.delimiter)?;

        // Calculate original file path first so we can use it for the checksum
        // if necessary for large seeds
        let original_file_path =
            stdfs::diff_paths(seed_file.base_path.join(&path), &io_args.in_dir)?;

        // An unset `+propagate` leaves target selection to the implicit rules.
        let selected_propagate: Vec<AdapterType> = properties_config
            .propagate
            .clone()
            .map(Into::into)
            .unwrap_or_default();
        let catalog_requires_snowflake = catalogs_state
            .catalog_requires_snowflake_propagation(properties_config.catalog_name.as_deref())?;
        let effective_propagation_target = node_effective_propagation_target(
            arg,
            selected_adapter,
            default_adapter,
            &selected_propagate,
            catalog_requires_snowflake,
        );
        // Resolve quoting against the adapter that owns the relation, as in `resolve_models`.
        // Write it back so `deprecated_config` carries the resolved value too.
        properties_config.quoting = resolve_node_quoting(
            properties_config.quoting,
            adapter_quoting,
            relation_owner_adapter(selected_adapter, effective_propagation_target),
        );

        let (node_database, node_schema) = node_starting_database_and_schema(
            Some(parse_adapter_scopes),
            selected_adapter,
            database,
            schema,
            &path,
        )?;

        // Create initial seed with default values
        let mut dbt_seed = DbtSeed {
            __common_attr__: CommonAttributes {
                name: seed_name.to_owned(),
                package_name: package_name.to_owned(),
                path: DbtPath::from(path.to_owned()),
                name_span: dbt_common::Span::default(),
                original_file_path: DbtPath::from(&original_file_path),
                checksum: DbtChecksum::seed_file_checksum(
                    &seed_file.base_path.join(&path),
                    &original_file_path.to_string_lossy(),
                    arg.maximum_seed_size_mib,
                )?,
                patch_path: patch_path.as_ref().map(DbtPath::from),
                unique_id: unique_id.clone(),
                fqn,
                // dbt-core: description is always default ''
                description: Some(seed.description.clone().unwrap_or_default()),
                // dbt-core writes raw_code as `block.contents or ""` for seeds —
                // there's no Jinja source, so it's always empty string, not null.
                raw_code: Some(String::new()),
                language: None,
                tags: properties_config
                    .tags
                    .inner()
                    .clone()
                    .map(Into::into)
                    .unwrap_or_default(),
                classifiers: Default::default(),
                meta: properties_config.meta.clone().unwrap_or_default(),
            },
            __base_attr__: NodeBaseAttributes {
                adapter: selected_adapter,
                propagate: selected_propagate,
                effective_propagation_target,
                database: node_database.to_owned(), // will be updated below
                schema: node_schema.to_owned(),     // will be updated below
                alias: "".to_owned(),               // will be updated below
                relation_name: None,                // will be updated below
                columns,
                depends_on: NodeDependsOn::default(),
                quoting: properties_config
                    .quoting
                    .try_into()
                    .expect("DbtQuoting -> ResolvedQuoting conversion"),
                materialized: DbtMaterialization::Table,
                static_analysis_off_reason: (*static_analysis == StaticAnalysisKind::Off)
                    .then_some(StaticAnalysisOffReason::ConfiguredOff),
                static_analysis,
                unrendered_config,
                persist_docs: properties_config.persist_docs.clone(),
                ..Default::default()
            },
            __seed_attr__: DbtSeedAttr {
                quote_columns: properties_config.quote_columns.unwrap_or(false),
                column_types: properties_config.column_types.clone(),
                delimiter: properties_config.delimiter.clone().map(|d| d.into_inner()),
                root_path: Some(seed_file.base_path.clone()),
                catalog_name: properties_config.catalog_name.clone(),
                state: properties_config.state.clone(),
            },
            __other__: BTreeMap::new(),
            deprecated_config: properties_config.clone().into(),
        };

        let components = RelationComponents {
            database: properties_config.database.clone(),
            schema: properties_config.schema.clone(),
            alias: properties_config.alias.clone(),
            store_failures: None,
        };

        dbt_seed = update_node_relation_components(
            dbt_seed,
            jinja_env,
            &root_package.dbt_project.name,
            package_name,
            base_ctx,
            &components,
            Some(parse_adapter_scopes),
        )?;

        let status = if is_enabled {
            ModelStatus::Enabled
        } else {
            ModelStatus::Disabled
        };

        match node_resolver.insert_ref(&dbt_seed, status, false) {
            Ok(_) => (),
            Err(e) => {
                let err_with_loc = e.with_location(path.clone());
                emit_error_log_from_fs_error(err_with_loc);
            }
        }

        match status {
            ModelStatus::Enabled => {
                seeds.insert(unique_id, Arc::new(dbt_seed));
                if !arg.skip_creating_generic_tests {
                    seed.as_testable().persist(
                        package_name,
                        &root_package.dbt_project.name,
                        collected_generic_tests,
                        test_name_truncations,
                        seen_generic_test_paths,
                        selected_adapter,
                        io_args,
                        patch_path.as_ref().unwrap_or(&path),
                        false,
                        &raw_test_configs.get(seed_name).cloned().unwrap_or_default(),
                    )?;
                }
            }
            ModelStatus::Disabled => {
                disabled_seeds.insert(unique_id, Arc::new(dbt_seed));
            }
            _ => {}
        }
    }

    for (seed_name, mpe) in seed_properties.iter() {
        if !mpe.schema_value.is_null() {
            let err = fs_err!(
                code => ErrorCode::NoNodeForYamlKey,
                loc => mpe.relative_path.clone(),
                "Unused schema.yml entry for seed '{}'",
                seed_name,
            );
            emit_warn_log_from_fs_error(*err);
        }
    }

    trigger_duplicate_errors(&mut duplicate_errors)?;
    Ok((seeds, disabled_seeds, read_injected))
}
