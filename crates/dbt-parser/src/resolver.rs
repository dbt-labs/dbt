//! Module containing the entrypoint for the resolve phase.
use dbt_adapter::behavior::{make_behavior, overrides_from_flags, supports_concurrent_microbatch};
use dbt_adapter::load_catalogs;
use dbt_adapter_core::AdapterType;
#[allow(unused_imports)]
use dbt_common::FsError;
use dbt_common::cancellation::CancellationToken;
use dbt_common::constants::DBT_GENERIC_TESTS_DIR_NAME;
use dbt_common::io_args::{FsCommand, project_flag_lookup};
use dbt_common::once_cell_vars::DISPATCH_CONFIG;
use dbt_common::path::DbtPath;
use dbt_common::stdfs;
use dbt_common::tracing::dbt_emit::{
    emit_error_log_from_fs_error, emit_strict_parse_error, emit_warn_log_from_fs_error,
};
use dbt_common::tracing::event_info::store_event_attributes;
use dbt_common::{ErrorCode, FsResult, err, fs_err};
use dbt_jinja_utils::JinjaFactory;
use dbt_jinja_utils::invocation_args::InvocationArgs;
use dbt_jinja_utils::invocation_graph::reset_invocation_graph;
use dbt_jinja_utils::listener::JinjaTypeCheckingEventListenerFactory;
use dbt_jinja_utils::node_resolver::{
    NodeResolver, PackageSearchOrder, check_for_model_deprecations, resolve_dependencies,
};
use dbt_jinja_utils::phases::AdapterScopes;
use dbt_jinja_utils::phases::parse::{
    build_docs_jinja_environment, build_docs_resolve_context, build_resolve_context,
};
use dbt_jinja_utils::serde::into_typed_with_jinja;
use dbt_jinja_utils::utils::dependency_package_name_from_ctx;
use dbt_schemas::dbt_utils::resolve_package_quoting;
use dbt_schemas::schemas::InternalDbtNodeAttributes;
use dbt_schemas::schemas::common::{Access, DbtIncrementalStrategy, DbtMaterialization};
use dbt_schemas::schemas::macros::{DbtDocsMacro, build_macro_units};
use dbt_schemas::schemas::properties::{
    FUNCTION_LANGUAGE_JAVASCRIPT, FUNCTION_LANGUAGE_PYTHON, FUNCTION_LANGUAGE_SQL, FunctionKind,
    ModelProperties, is_any_type,
};
use dbt_schemas::schemas::{DbtModel, DbtSeed, DbtSource, InternalDbtNode, Nodes, TableFormat};

use dbt_schemas::schemas::dbt_catalogs_deprecated::DbtCatalogs;

use crate::args::ResolveArgs;
use crate::dbt_project_config::{RootProjectConfigs, build_root_project_configs};
use crate::resolve::resolve_operations::resolve_operations;
use crate::resolve::resolve_query_comment::resolve_query_comment;
use crate::resolver_hooks::ResolverHooks;
use crate::utils::{self, clear_package_diagnostics};
use dbt_jinja_utils::jinja_environment::JinjaEnv;
use dbt_schemas::schemas::common::DbtQuoting;
use dbt_schemas::schemas::telemetry::{ExecutionPhase, NodeType, PhaseExecuted};
use dbt_schemas::state::{
    DbtPackage, GetColumnsInRelationCalls, GetRelationCalls, Macros, ManifestPathConfig,
    PatternedDanglingSources,
};
use dbt_schemas::state::{DbtRuntimeConfig, Operations};
use dbt_schemas::state::{DbtState, ResolverState};
use minijinja::constants::CURRENT_PATH;
use minijinja::dispatch_object::{get_adapter_prefixes, get_internal_packages};
use minijinja::value::OverlayMap;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use crate::resolve::properties_index::{PropertiesEntry, index_properties};
use crate::resolve::resolvable_node::{
    EnabledNodes, LinkCtx, LinkedDependency, ResolvableNodes, ResolveCtx,
};
use crate::resolve::resolve_macros::apply_macro_patches;
use crate::resolve::resolve_macros::probe_internal_macro_overrides;
use crate::resolve::resolve_macros::resolve_docs_macros;
use crate::resolve::resolve_macros::resolve_macros;
use crate::resolve::resolve_macros::typecheck_macros;
use crate::resolve::resolve_models::properties::take_model_entries;
use crate::resolve::resolve_selectors::{
    resolve_final_selectors, resolve_manifest_selectors, resolve_selectors_from_yaml,
};
use crate::resolve::resolve_semantic_models::{
    semantic_models_disabled_by_root, uses_legacy_semantic_layer_spec,
};
use crate::resolve::resolve_utils::validate_adapter_project_configs;
use crate::unused_config_paths::check_unused_resource_config_paths;

use crate::constants::DEFAULT_OVERVIEW_CONTENTS;

/// Count of individual assets (SQL files and property YAML files) that this
/// invocation of `resolve` will parse, used to size the parse progress bar.
/// Excludes seeds and macros, which are not rendered through `AssetParsed`.
fn parse_asset_count_total(dbt_state: &DbtState) -> u64 {
    dbt_state
        .packages
        .iter()
        .map(|package| {
            (package.model_sql_files.len()
                + package.function_sql_files.len()
                + package.test_files.len()
                + package.snapshot_files.len()
                + package.analysis_files.len()
                + package.check_files.len()
                + package.dbt_properties.len()) as u64
        })
        .sum()
}

/// Entrypoint for the resolve phase.
///
/// It is responsible for resolving all project source files (i.e. models, seeds, tests,
/// macros etc.) and propagating all configuration properties.
///
/// The final product is the parsed [DbtManifest], along with the collected
/// macros to be used during compilation.
#[tracing::instrument(
    skip_all,
    fields(
        _e = ?store_event_attributes(PhaseExecuted::start_with_node_count(
            ExecutionPhase::Parse,
            parse_asset_count_total(&dbt_state),
        )),
    )
)]
#[allow(clippy::too_many_arguments)]
pub async fn resolve(
    mut arg: ResolveArgs,
    invocation_args: &InvocationArgs,
    dbt_state: Arc<DbtState>,
    macros: Macros,
    nodes: Nodes,
    disabled_nodes: Nodes,
    get_relation_calls: GetRelationCalls,
    get_columns_in_relation_calls: GetColumnsInRelationCalls,
    patterned_dangling_sources: PatternedDanglingSources,
    token: &CancellationToken,
    jinja_type_checking_event_listener_factory: Arc<dyn JinjaTypeCheckingEventListenerFactory>,
    resolver_hooks: Arc<dyn ResolverHooks>,
    resolvable_nodes: ResolvableNodes,
    jinja_factory: Arc<dyn JinjaFactory>,
) -> FsResult<(ResolverState, Arc<JinjaEnv>)> {
    // Hand this invocation a fresh `graph` mapping before any Jinja renders.
    // Macros use `graph` as scratch state (Elementary's `set_cache`), and in a
    // long-lived process (LSP, service) one invocation's scratch state must not
    // be visible to the next. dbt-labs/fs#13454.
    reset_invocation_graph();

    // Get the root project name
    let root_project_name = dbt_state.root_project_name();

    let mut macros = macros;
    let mut nodes = nodes;
    let mut get_relation_calls = get_relation_calls;
    let mut get_columns_in_relation_calls = get_columns_in_relation_calls;
    let mut patterned_dangling_sources = patterned_dangling_sources;

    // First, resolve all of the macros from each package
    for package in &dbt_state.packages {
        token.check_cancellation()?;

        let macro_files = package.macro_files.iter().chain(&package.snapshot_files);
        let resolved_macros = resolve_macros(
            macro_files.collect::<Vec<_>>().as_slice(),
            package.embedded_file_contents.as_ref(),
        )?;
        macros.macros.extend(resolved_macros);
        let docs_macros = resolve_docs_macros(
            &arg.io,
            &package.docs_files,
            package.embedded_file_contents.as_ref(),
        )?;
        macros.docs_macros.extend(docs_macros);
    }

    inject_default_overview(&mut macros.docs_macros);

    let adapter_type = dbt_state.dbt_profile.default_db_config().adapter_type();
    let parse_adapter_scopes = Arc::new(AdapterScopes::from_profile(&dbt_state.dbt_profile));
    arg.profile_adapter_types = Some(dbt_state.dbt_profile.adapter_types());

    // Build the root project config
    let root_project_quoting =
        resolve_package_quoting(*dbt_state.root_project().quoting, adapter_type);

    // The factory builds the environment (and registers any extra functions it
    // provides) before any model SQL is rendered for static analysis.
    let jinja_env = Arc::new(
        jinja_factory.create_parse_jinja_environment(
            root_project_name,
            &dbt_state.dbt_profile.profile,
            &dbt_state.dbt_profile.target,
            adapter_type,
            dbt_state.dbt_profile.default_db_config().clone(),
            dbt_state.dbt_profile.adapter_types(),
            root_project_quoting,
            build_macro_units(&macros.macros, &arg.io.in_dir),
            dbt_state.vars.clone(),
            dbt_state.cli_vars.clone(),
            dbt_state.root_project_flags(),
            dbt_state.run_started_at,
            invocation_args,
            macros
                .macros
                .values()
                .map(|m| m.package_name.clone())
                .collect(),
            arg.io.clone(),
            dbt_state.catalogs.clone(),
        )?,
    );

    // Load and resolve selectors
    let resolved_selectors_map = resolve_selectors_from_yaml(&arg, root_project_name, &jinja_env)?;
    let manifest_selectors = resolve_manifest_selectors(resolved_selectors_map.clone())?;
    let resolved_selectors = resolve_final_selectors(resolved_selectors_map, &arg)?;

    // let mut nodes = Nodes::default();
    let mut disabled_nodes = disabled_nodes;
    resolver_hooks.pre_resolve(&arg.io, adapter_type, &mut nodes, root_project_quoting)?;
    // The root project's `adapters:` list is validated once per run, not per
    // package: it is a root-only key, so re-checking it per package would repeat
    // the same warning for every dependency.
    validate_adapter_project_configs(
        dbt_state.root_project().adapters.as_ref(),
        &dbt_state.dbt_profile.adapters,
    );
    let root_project_configs = build_root_project_configs(
        dbt_state.root_project(),
        &dbt_state.dbt_profile.adapters,
        dbt_state.dbt_profile.default_adapter,
        dbt_state.dbt_profile.is_multi_adapter(),
    )?;
    let root_project_configs = Arc::new(root_project_configs);
    // Process packages in topological order

    let mut node_resolver = NodeResolver::from_dbt_nodes(
        &nodes,
        root_project_name.to_string(),
        None,
        arg.sample_config.clone(),
        arg.sample_renaming.clone(),
        arg.command == FsCommand::Compile || arg.command == FsCommand::Test,
        PackageSearchOrder::resolve(dbt_state.root_project().flags.as_ref()),
    )?;

    let package_waves = utils::prepare_package_dependency_levels(dbt_state.clone());

    // Build every package's runtime config up front. `DbtRuntimeConfig::new` only reads
    // `dbt_state`/`arg.io.in_dir`, never parse output, so it doesn't need to wait on the
    // waves below. This is what lets a *dependency* package's naming macros and model
    // contexts see the ROOT project's config, matching dbt Core's `self.root_project`.
    let all_runtime_configs: Arc<BTreeMap<String, Arc<DbtRuntimeConfig>>> = {
        let mut configs: BTreeMap<String, Arc<DbtRuntimeConfig>> = BTreeMap::new();
        for package_name in package_waves.iter().flatten() {
            let package = dbt_state
                .packages
                .iter()
                .find(|p| &p.dbt_project.name == package_name)
                .ok_or_else(|| {
                    fs_err!(
                        ErrorCode::InvalidConfig,
                        "Encountered unexpected package not found in project: {}",
                        package_name
                    )
                })?;
            let vars = dbt_state
                .vars
                .get(package_name)
                .expect("All packages should have vars initialized");
            let runtime_config = Arc::new(DbtRuntimeConfig::new(
                &arg.io.in_dir,
                package,
                dbt_state.root_project().flags.as_ref(),
                &dbt_state.dbt_profile,
                &configs,
                vars,
                &dbt_state.cli_vars,
            ));
            dbt_schemas::state::register_global_runtime_config(
                package_name.clone(),
                runtime_config.clone(),
            );
            configs.insert(package_name.clone(), runtime_config);
        }
        Arc::new(configs)
    };
    let root_runtime_config = all_runtime_configs
        .get(root_project_name)
        .expect("root project runtime config must be built by the pre-pass above")
        .clone();

    let mut semantic_layer_spec_is_legacy = false;
    let mut test_name_truncations: HashMap<String, String> = HashMap::new();
    let all_macro_properties: BTreeMap<String, BTreeMap<String, PropertiesEntry>>;
    let kinds = Arc::new(resolvable_nodes.enabled(dbt_state.root_project().flags.as_ref()));

    let (
        resolved_nodes,
        resolved_disabled_nodes,
        function_bodies,
        resolved_semantic_layer_spec_is_legacy,
        resolved_test_name_truncations,
        resolved_macro_properties,
    ) = resolve_package_waves(
        package_waves,
        &arg,
        dbt_state.clone(),
        root_project_name,
        root_project_configs.clone(),
        adapter_type,
        parse_adapter_scopes,
        &macros,
        jinja_env.clone(),
        &mut node_resolver,
        all_runtime_configs.clone(),
        root_runtime_config.clone(),
        token,
        jinja_type_checking_event_listener_factory.clone(),
        Arc::clone(&kinds),
    )
    .await?;
    nodes.extend(resolved_nodes);
    disabled_nodes.extend(resolved_disabled_nodes);
    semantic_layer_spec_is_legacy |= resolved_semantic_layer_spec_is_legacy;
    test_name_truncations.extend(resolved_test_name_truncations);
    all_macro_properties = resolved_macro_properties;

    // Read the validate_macro_args flag from dbt_project.yml (defaults to true)
    let validate_macro_args = dbt_state
        .root_project_flags()
        .get("validate_macro_args")
        .map(|v| v.is_true())
        .unwrap_or(true);

    // Macro properties render in the restricted documentation context, so a project macro
    // cannot execute from a `description:`. From dbt-labs/dbt-core#14494.
    let docs_jinja_env = build_docs_jinja_environment(&jinja_env);
    for (package_name, macro_properties) in all_macro_properties {
        // Get the base context for this package
        let package = dbt_state
            .packages
            .iter()
            .find(|p| p.dbt_project.name == package_name);
        if let Some(package) = package {
            let docs_ctx = build_docs_resolve_context(
                root_project_name,
                package.dbt_project.name.as_str(),
                &macros.docs_macros,
                &jinja_env,
            )?;
            apply_macro_patches(
                &mut macros.macros,
                &macro_properties,
                &package_name,
                &docs_jinja_env,
                &docs_ctx,
                (package_name != root_project_name).then_some(package_name.as_str()),
                validate_macro_args,
            )?;
        }
    }

    typecheck_macros(
        &arg.io,
        &mut macros.macros,
        jinja_env.clone(),
        adapter_type,
        root_project_name,
        minijinja::Value::from_dyn_object(jinja_env.env.get_dbt_and_adapters_namespaces()),
    )?;

    probe_internal_macro_overrides(
        &macros.macros,
        root_project_name,
        &jinja_env.env.get_dbt_and_adapters_namespaces(),
    );

    // Ensure that there are no duplicate relations
    check_relation_uniqueness(&nodes)?;

    let behavior = make_behavior(
        adapter_type,
        &overrides_from_flags(&dbt_state.flags_with_user_settings()),
    );
    if !supports_concurrent_microbatch(adapter_type, &behavior) {
        match nodes.warn_on_microbatch(adapter_type) {
            Ok(_) => {}
            Err(e) => {
                emit_warn_log_from_fs_error(*e);
            }
        }
    }

    let parse_adapter = jinja_env
        .get_adapter()
        .expect("parse adapter must be initialized");
    let parse_adapter_state = parse_adapter
        .parse_adapter_state()
        .expect("adapter must be configured for the parse phase");
    let (
        get_relation_calls_from_parse,
        get_columns_in_relation_calls_from_parse,
        patterned_dangling_sources_from_parse,
    ) = parse_adapter_state.relations_to_fetch();
    get_relation_calls.extend(get_relation_calls_from_parse?);
    get_columns_in_relation_calls.extend(get_columns_in_relation_calls_from_parse?);
    patterned_dangling_sources.extend(patterned_dangling_sources_from_parse);

    // Resolve operations (on_run_start and on_run_end) with rendering and dependency extraction
    let mut operations = Operations::default();
    for package in &dbt_state.packages {
        // Get the package-specific runtime config so operations can access package vars
        let package_runtime_config = all_runtime_configs
            .get(&package.dbt_project.name)
            .unwrap_or(&root_runtime_config);

        let (on_run_start, on_run_end) = resolve_operations(
            &package.dbt_project,
            &package.package_root_path,
            &arg.io.in_dir,
            &jinja_env,
            arg.static_analysis,
            adapter_type,
            &dbt_state.dbt_profile.database,
            &dbt_state.dbt_profile.schema,
            DbtQuoting {
                database: root_project_quoting.database,
                schema: root_project_quoting.schema,
                identifier: root_project_quoting.identifier,
                snowflake_ignore_case: None,
            },
            package_runtime_config.clone(),
            root_runtime_config.clone(),
        )?;
        operations.on_run_start.extend(on_run_start);
        operations.on_run_end.extend(on_run_end);
    }

    // take refs and sources, resolve them to a unique_id and put in depends_on
    // This returns a set of node IDs that had resolution errors (unresolved refs/sources)
    let nodes_with_resolution_errors = resolve_dependencies(
        &mut nodes,
        &mut disabled_nodes,
        &mut operations,
        &node_resolver,
    );
    // Each kind adds the dependencies between nodes that only it knows of. They are read by
    // the checks below as the ones above are.
    for kind in kinds.on() {
        let mut ctx = LinkCtx {
            arg: &arg,
            dbt_state: &dbt_state,
            jinja_env: &jinja_env,
            macros: &macros,
            root_runtime_config: &root_runtime_config,
            nodes: &nodes,
            dependencies: Vec::new(),
        };
        kind.link(&mut ctx).await?;
        let dependencies = ctx.dependencies;
        add_linked_dependencies(&mut nodes, dependencies);
    }

    for warning in microbatch_model_no_event_time_inputs_warnings(&nodes) {
        emit_warn_log_from_fs_error(warning);
    }

    // Check for model deprecation warnings
    check_for_model_deprecations(&nodes);

    check_unused_resource_config_paths(
        &dbt_state.root_package().package_root_path,
        &nodes,
        &disabled_nodes,
        arg.skip_creating_generic_tests,
    )?;

    // A model on a non-`default` compute platform requires each of its upstreams
    // to be reachable through a catalog (see `check_compute_platform_upstreams`).
    let catalogs = if load_catalogs::fetch_use_catalogs_v2() {
        dbt_state.catalogs.as_deref()
    } else {
        None
    };
    check_compute_platform_upstreams(&nodes, catalogs, dbt_state.dbt_profile.default_adapter)?;

    // Check access
    let nodes_with_access_errors = check_access(&nodes, &all_runtime_configs);

    // Validate function configuration against per-adapter capabilities:
    // JS UDF language support, JS-aggregate restrictions, default arguments.
    validate_function_config(&nodes, adapter_type);

    if adapter_type == AdapterType::DuckDB {
        for warning in quack_view_cross_database_ref_warnings(
            &nodes,
            &dbt_adapter::metadata::duckdb_quack_aliases(dbt_state.dbt_profile.default_db_config()),
        ) {
            emit_warn_log_from_fs_error(warning);
        }
    }

    // `metricflow` is a config of models only while `metricflow_v2` is on. While it is off, it
    // is a config that nothing reads, on whichever of a model's config sources it is set.
    if !dbt_flags::METRICFLOW_V2
        .resolve_with_project(&project_flag_lookup(
            dbt_state.root_project().flags.as_ref(),
        ))
        .value
    {
        for model in nodes.models.values_mut() {
            if model.deprecated_config.metricflow.is_none() {
                continue;
            }
            let model = Arc::make_mut(model);
            model.deprecated_config.metricflow = None;
            let package_name = &model.__common_attr__.package_name;
            emit_strict_parse_error(
                *fs_err!(
                    code => ErrorCode::UnusedConfigKey,
                    loc => model.__common_attr__.original_file_path.to_path_buf(),
                    "Ignored unexpected config `metricflow` of model '{}': the `{}` feature \
                     flag is off",
                    model.__common_attr__.name,
                    dbt_flags::METRICFLOW_V2.name
                ),
                (package_name != root_project_name).then_some(package_name.as_str()),
            );
        }
    }

    resolver_hooks.post_resolve(
        &arg.io,
        adapter_type,
        &mut nodes,
        root_project_name,
        root_project_quoting,
        &dbt_state.cloud_config,
    )?;

    // Set the project name on nodes so that `package:this` selectors can resolve
    nodes.project_name = Some(root_project_name.to_string());

    // Store macros in nodes.macros so that they can be accessed by
    // state:modified for checking macro modifications
    // TODO: Instead of cloning macro_node into an Arc, implement
    //       macro_node as an Arc from the outset. Note that this
    //.      has the potential for a huge blast radius,
    //.      hence why we leave it as a TODO for when we
    //.      have the bandwidth to do it.
    //       See: https://github.com/dbt-labs/fs/pull/8760#discussion_r2965959119
    for (uid, macro_node) in &macros.macros {
        nodes
            .macros
            .insert(uid.clone(), Arc::new(macro_node.clone()));
    }

    let user_defined_schema_registry =
        dbt_schemas::state::hydrate_user_defined_schema_registry(&nodes, adapter_type);

    Ok((
        ResolverState {
            root_project_name: root_project_name.to_string(),
            adapter_type,
            nodes,
            disabled_nodes,
            macros,
            operations,
            dbt_profile: dbt_state.dbt_profile.clone(),
            cloud_config: dbt_state.cloud_config.clone(),
            function_bodies: Arc::new(function_bodies),
            run_started_at: dbt_state.run_started_at,
            nodes_with_resolution_errors,
            nodes_with_access_errors,
            node_resolver: Arc::new(node_resolver),
            get_relation_calls,
            get_columns_in_relation_calls,
            patterned_dangling_sources,
            runtime_config: root_runtime_config.clone(),
            manifest_path_configs: ManifestPathConfig::for_packages(&dbt_state.packages),
            manifest_selectors,
            resolved_selectors,
            root_project_quoting: root_project_quoting.try_into()?,
            defer_nodes: None,
            semantic_layer_spec_is_legacy,
            test_name_truncations,
            user_defined_schema_registry,
        },
        jinja_env,
    ))
}

/// Adds the dependencies that a kind's [`ResolvableNode::link`] gave to `nodes`, as the ones
/// `ref()` and `source()` give.
///
/// A dependency is added if both nodes are enabled nodes of dbt's own kinds and are not the
/// same node. A node that a feature adds is not in the graph that selection and `state:` read.
fn add_linked_dependencies(nodes: &mut Nodes, dependencies: Vec<LinkedDependency>) {
    for LinkedDependency {
        node,
        depends_on,
        location,
    } in dependencies
    {
        if node == depends_on
            || !nodes.contains(&depends_on)
            || nodes.injected.contains_key(&depends_on)
            || nodes.injected.contains_key(&node)
        {
            continue;
        }
        let Some(node) = nodes.get_value_mut(&node) else {
            continue;
        };
        let node_depends_on = &mut node.base_mut().depends_on;
        if !node_depends_on.nodes.contains(&depends_on) {
            node_depends_on.nodes.push(depends_on.clone());
        }
        // A node that is not resolved again keeps what an earlier resolve added.
        let located = (depends_on, location);
        if !node_depends_on.nodes_with_ref_location.contains(&located) {
            node_depends_on.nodes_with_ref_location.push(located);
        }
    }
}

// Check that models accessing other models (dependecies) can do so.
// Returns the set of unique_ids that have access violations.
fn check_access(
    nodes: &Nodes,
    all_runtime_configs: &BTreeMap<String, Arc<DbtRuntimeConfig>>,
) -> HashSet<String> {
    let mut violations = HashSet::new();

    // Check access for models
    for (unique_id, node) in nodes.models.iter() {
        // Ad-hoc inline (preview) nodes live in the dedicated "" package and have no
        // group, so they sit outside the group/access system - matching dbt Core.
        if node.common().package_name.is_empty() {
            continue;
        }

        if check_node_access(
            unique_id,
            &node.base().depends_on.nodes_with_ref_location,
            &node.common().package_name,
            nodes,
            all_runtime_configs,
            |target_node, diffent_packages| {
                // Models can access private models if they're in the same group and same package
                node.__model_attr__.group != target_node.__model_attr__.group || diffent_packages
            },
        ) {
            violations.insert(unique_id.clone());
        }
    }

    // Check access for exposures
    for (unique_id, node) in nodes.exposures.iter() {
        if check_node_access(
            unique_id,
            &node.base().depends_on.nodes_with_ref_location,
            &node.common().package_name,
            nodes,
            all_runtime_configs,
            |target_node, diffent_packages| {
                // Exposures can access private models if they're in the same group and same package
                node.deprecated_config.group != target_node.__model_attr__.group || diffent_packages
            },
        ) {
            violations.insert(unique_id.clone());
        }
    }

    violations
}

/// Validate function configuration against per-adapter capabilities:
/// - JavaScript UDFs are only supported on BigQuery and Snowflake.
/// - JavaScript aggregate UDFs are not supported on Snowflake.
/// - `default_value` on arguments is only supported on Snowflake, and defaulted
///   arguments must form a trailing suffix of the argument list (mirrors
///   `expand_default_fields` in the SQL binder, which only peels trailing
///   defaults when expanding `CREATE FUNCTION` into candidate arities).
fn validate_function_config(nodes: &Nodes, adapter_type: AdapterType) {
    use AdapterType::*;
    for function in nodes.functions.values() {
        let name = &function.__common_attr__.name;
        let language = function.__function_attr__.language.as_deref();
        let function_kind = function.deprecated_config.function_kind.as_ref();

        // JavaScript language + function-kind support
        match (adapter_type, language) {
            (Bigquery, Some(FUNCTION_LANGUAGE_JAVASCRIPT)) => {}
            (Snowflake, Some(FUNCTION_LANGUAGE_JAVASCRIPT)) => {
                if function_kind == Some(&FunctionKind::Aggregate) {
                    let err = fs_err!(
                        ErrorCode::InvalidConfig,
                        "Function '{}' is a JavaScript aggregate function and not supported on '{}'.",
                        name,
                        adapter_type,
                    );
                    emit_error_log_from_fs_error(*err);
                    continue;
                }
            }
            (_, Some(FUNCTION_LANGUAGE_JAVASCRIPT)) => {
                let err = fs_err!(
                    ErrorCode::InvalidConfig,
                    "Function '{}' uses JavaScript, which is not supported on '{}'.",
                    name,
                    adapter_type,
                );
                emit_error_log_from_fs_error(*err);
                continue;
            }
            // SQL / Python / unspecified: no per-adapter restrictions today.
            (_, Some(FUNCTION_LANGUAGE_SQL)) | (_, Some(FUNCTION_LANGUAGE_PYTHON)) | (_, None) => {}
            (_, Some(other)) => {
                let err = fs_err!(
                    ErrorCode::FunctionDefinitionError,
                    "Function '{}' has unsupported language '{}'. Supported languages are '{}', '{}' and '{}'.",
                    name,
                    other,
                    FUNCTION_LANGUAGE_SQL,
                    FUNCTION_LANGUAGE_PYTHON,
                    FUNCTION_LANGUAGE_JAVASCRIPT,
                );
                emit_error_log_from_fs_error(*err);
                continue;
            }
        }

        // Templated `ANY TYPE` arguments and an omitted return type: BigQuery
        // SQL functions only.
        let is_bigquery_sql = adapter_type == Bigquery
            && language.is_none_or(|language| language == FUNCTION_LANGUAGE_SQL);
        if !is_bigquery_sql {
            if let Some(argument) = function
                .__function_attr__
                .arguments
                .iter()
                .flatten()
                .find(|argument| argument.data_type.as_deref().is_some_and(is_any_type))
            {
                let err = fs_err!(
                    ErrorCode::FunctionDefinitionError,
                    "Function '{}' declares argument '{}' as 'any type', which only BigQuery SQL functions support.",
                    name,
                    argument.name.as_deref().unwrap_or_default(),
                );
                emit_error_log_from_fs_error(*err);
                continue;
            }
            if adapter_type == Bigquery
                && function
                    .__function_attr__
                    .returns
                    .as_ref()
                    .is_none_or(|returns| returns.data_type.is_none())
            {
                let err = fs_err!(
                    ErrorCode::FunctionDefinitionError,
                    "Function '{}' has no 'returns' data type, which BigQuery requires for non-SQL functions.",
                    name,
                );
                emit_error_log_from_fs_error(*err);
                continue;
            }
        }

        // Default-value argument support
        if let Some(arguments) = function.__function_attr__.arguments.as_ref()
            && let Some(first_default) = arguments.iter().position(|a| a.default_value.is_some())
        {
            match adapter_type {
                Snowflake => {
                    if arguments[first_default..]
                        .iter()
                        .any(|a| a.default_value.is_none())
                    {
                        let err = fs_err!(
                            ErrorCode::InvalidConfig,
                            "Function '{}' has arguments with 'default_value' that are not at the end of the argument list. Defaulted arguments must form a trailing suffix.",
                            name,
                        );
                        emit_error_log_from_fs_error(*err);
                    }
                }
                _ => {
                    let err = fs_err!(
                        ErrorCode::InvalidConfig,
                        "Function '{}' declares an argument with 'default_value', which is not supported on '{}'.",
                        name,
                        adapter_type,
                    );
                    emit_error_log_from_fs_error(*err);
                }
            }
        }
    }
}

fn microbatch_model_no_event_time_inputs_warnings(nodes: &Nodes) -> Vec<FsError> {
    nodes
        .models
        .values()
        .filter(|model| {
            model.__model_attr__.incremental_strategy == Some(DbtIncrementalStrategy::Microbatch)
                && model.__model_attr__.event_time.is_some()
                && !has_event_time_input(nodes, model.as_ref())
        })
        .map(|model| {
            FsError::new(
                ErrorCode::MicrobatchModelNoEventTimeInputs,
                format!(
                    "The microbatch model '{}' has no 'ref' or 'source' input with an 'event_time' configuration. \nThis means no filtering can be applied and can result in unexpected duplicate records in the resulting microbatch model.",
                    model.common().name
                ),
            )
        })
        .collect()
}

/// Report effective macro overrides ignored by selected unit tests.
/// Call after scheduling, before running tasks, so promoted warnings stop the run.
pub fn unit_test_macro_override_warnings(
    command: FsCommand,
    nodes: &Nodes,
    selected_nodes: &BTreeSet<String>,
    macros: &Macros,
    jinja_env: &JinjaEnv,
    dbt_dispatch_search_order: Option<&[String]>,
) -> Vec<FsError> {
    if !matches!(command, FsCommand::Build | FsCommand::Test) {
        return vec![];
    }
    let unit_tests: Vec<_> = nodes
        .unit_tests
        .iter()
        .filter(|(id, _)| selected_nodes.contains(*id))
        .map(|(_, node)| node)
        .collect();
    if unit_tests.is_empty() {
        return vec![];
    }

    let root_project_name = jinja_env.env.get_root_package_name();
    let materializations = dbt_schemas::materialization_resolver::MaterializationResolver::new(
        &macros.macros,
        &root_project_name,
    );
    let mut overrides = BTreeMap::new();
    for unit_test in unit_tests {
        let adapter_type = unit_test.node_adapter();
        let internal_packages = get_internal_packages(adapter_type.as_ref());
        for (qualified, kind) in [
            (
                materializations
                    .find_materialization_macro_by_name("unit", adapter_type)
                    .ok(),
                "the `unit` materialization",
            ),
            (
                unit_test_sql_macro(
                    &jinja_env.env,
                    adapter_type,
                    &unit_test.common().package_name,
                    dbt_dispatch_search_order,
                ),
                "`get_unit_test_sql`",
            ),
        ] {
            if let Some(qualified) = qualified
                && let Some(dbt_macro) = macros.macros.get(&format!("macro.{qualified}"))
                && !internal_packages.contains(&dbt_macro.package_name)
            {
                overrides.insert(dbt_macro.unique_id.clone(), kind);
            }
        }
    }

    macros
        .macros
        .values()
        .filter_map(|dbt_macro| {
            let kind = overrides.get(&dbt_macro.unique_id)?;
            let package_name = &dbt_macro.package_name;
            let scope = if package_name == &root_project_name {
                "This project".to_string()
            } else {
                format!("Package '{package_name}'")
            };
            Some(
                FsError::new(
                    ErrorCode::UnitTestMacroOverrideIgnored,
                    format!(
                        "{scope} overrides {kind}, but dbt builds unit test SQL itself and never \
                         calls it, so the override has no effect. Unit tests in this run ignore it. \
                         dbt 1.x does call it, so the same project can produce different unit test \
                         results on the two engines."
                    ),
                )
                .with_location(if dbt_macro.has_absolute_path() {
                    dbt_macro.absolute_path.to_path_buf()
                } else {
                    dbt_macro.original_file_path.to_path_buf()
                }),
            )
        })
        .collect()
}

/// Report selected unit tests of LakeCompute models that run on another adapter.
/// Call after scheduling, before running tasks, so promoted warnings stop the run.
pub fn lake_compute_unit_test_warnings(
    command: FsCommand,
    nodes: &Nodes,
    selected_nodes: &BTreeSet<String>,
) -> Vec<FsError> {
    if !matches!(command, FsCommand::Build | FsCommand::Test) {
        return vec![];
    }
    nodes
        .unit_tests
        .iter()
        .filter(|(id, _)| selected_nodes.contains(*id))
        .filter_map(|(_, unit_test)| {
            let model = nodes
                .models
                .get(unit_test.tested_node_unique_id.as_deref()?)?;
            let adapter = unit_test.node_adapter();
            if model.node_adapter() != AdapterType::LakeCompute
                || adapter == AdapterType::LakeCompute
            {
                return None;
            }
            Some(
                FsError::new(
                    ErrorCode::LakeComputeUnitTestOnDefaultAdapter,
                    format!(
                        "Unit test '{}' tests the LakeCompute model '{}', but it runs on the \
                         default adapter '{adapter}'. dbt renders the model as {adapter} SQL, with \
                         {adapter}'s `target` and macros, and runs it on {adapter}, not as \
                         LakeCompute SQL. The test does not check what LakeCompute runs.",
                        unit_test.__common_attr__.name, model.__common_attr__.name,
                    ),
                )
                .with_location(unit_test.__common_attr__.original_file_path.to_path_buf()),
            )
        })
        .collect()
}

fn unit_test_sql_macro(
    env: &minijinja::Environment<'_>,
    adapter_type: AdapterType,
    package_name: &str,
    dbt_dispatch_search_order: Option<&[String]>,
) -> Option<String> {
    use minijinja::Value;
    use minijinja::constants::{DIALECT, TARGET_PACKAGE_NAME};
    use minijinja::dispatch_object::macro_namespace_template_resolver;

    let dialect = adapter_type.as_ref();
    let mut context = OverlayMap::default();
    context.insert(DIALECT, Value::from(dialect));
    context.insert(TARGET_PACKAGE_NAME, Value::from(package_name));
    let state = env.new_state_with_context(context);
    let direct = macro_namespace_template_resolver(&state, "get_unit_test_sql", &mut vec![])?;
    let internal_packages = get_internal_packages(dialect);
    if let Some((package, _)) = direct.split_once('.')
        && !internal_packages.iter().any(|internal| internal == package)
    {
        return Some(direct);
    }

    // The built-in wrapper dispatches in the dbt namespace. An explicit search
    // order can opt a dependency in; loading its macros alone cannot.
    let default_order = [env.get_root_package_name(), "dbt".to_string()];
    let search_order = dbt_dispatch_search_order.unwrap_or(&default_order);
    let prefixes = get_adapter_prefixes(dialect);
    let internal_namespace = env.get_dbt_and_adapters_namespace(dialect);
    for package in search_order {
        for prefix in &prefixes {
            let name = format!("{prefix}__get_unit_test_sql");
            let qualified = if package == "dbt" {
                internal_namespace
                    .get(&Value::from(&name))
                    .map(|package| format!("{package}.{name}"))
            } else {
                Some(format!("{package}.{name}"))
            };
            if let Some(qualified) = qualified
                && env.get_template(&qualified).is_ok()
            {
                return Some(qualified);
            }
        }
    }
    None
}

fn has_event_time_input(nodes: &Nodes, model: &dyn InternalDbtNode) -> bool {
    model.base().depends_on.nodes.iter().any(|unique_id| {
        nodes
            .get_node(unique_id)
            .and_then(|node| node.event_time())
            .is_some()
    })
}

/// Helper function to check access for a node referencing other models.
/// Returns true if any access violation was found.
fn check_node_access<F>(
    unique_id: &str,
    node_dependencies: &[(String, dbt_common::CodeLocationWithFile)],
    node_package_name: &str,
    nodes: &Nodes,
    all_runtime_configs: &BTreeMap<String, Arc<DbtRuntimeConfig>>,
    should_deny_private_access: F,
) -> bool
where
    F: Fn(&DbtModel, bool) -> bool,
{
    let mut had_violation = false;
    for (target_unique_id, location) in node_dependencies {
        if let Some(target_node) = nodes.models.get(target_unique_id) {
            let restricted_access = all_runtime_configs
                .get(&target_node.common().package_name)
                .is_some_and(|config| config.inner.restrict_access.unwrap_or(false));

            let diffent_packages =
                target_node.common().package_name != node_package_name && restricted_access;

            if target_node.__model_attr__.access == Access::Private
                && should_deny_private_access(target_node, diffent_packages)
            {
                let err = fs_err!(
                    code => ErrorCode::AccessDenied,
                    loc => location.clone(),
                    "Node '{}' attempted to reference node '{}', which is not allowed because the referenced node is private to the '{}' group",
                    unique_id,
                    target_unique_id,
                    target_node.__model_attr__.group.as_deref().unwrap_or(""),
                );
                emit_error_log_from_fs_error(*err);
                had_violation = true;
            } else if target_node.__model_attr__.access == Access::Protected && diffent_packages {
                let err = fs_err!(
                    code => ErrorCode::AccessDenied,
                    loc => location.clone(),
                    "Node '{}' attempted to reference node '{}', which is not allowed because the referenced node is protected to the '{}' package",
                    unique_id,
                    target_unique_id,
                    target_node.common().package_name,
                );
                emit_error_log_from_fs_error(*err);
                had_violation = true;
            }
        }
    }
    had_violation
}

/// Inner resolve function that resolves a single package.
#[allow(clippy::too_many_arguments)]
pub async fn resolve_inner(
    arg: &ResolveArgs,
    package: &DbtPackage,
    dbt_state: Arc<DbtState>,
    root_package_name: &str,
    root_project_configs: &RootProjectConfigs,
    adapter_type: AdapterType,
    parse_adapter_scopes: &Arc<AdapterScopes>,
    macros: &Macros,
    jinja_env: Arc<JinjaEnv>,
    node_resolver: NodeResolver,
    runtime_config: Arc<DbtRuntimeConfig>,
    root_runtime_config: Arc<DbtRuntimeConfig>,
    test_name_truncations: &mut HashMap<String, String>,
    seen_generic_test_paths: &mut HashMap<PathBuf, String>,
    token: &CancellationToken,
    jinja_type_checking_event_listener_factory: Arc<dyn JinjaTypeCheckingEventListenerFactory>,
    kinds: &EnabledNodes,
) -> FsResult<(
    Nodes,
    Nodes,
    HashMap<String, String>,
    NodeResolver,
    bool,
    BTreeMap<String, PropertiesEntry>,
)> {
    let database: &String = &dbt_state.dbt_profile.database;

    let schema = &dbt_state.dbt_profile.schema;

    let package_quoting = resolve_package_quoting(*package.dbt_project.quoting, adapter_type);

    let namespace_keys: Vec<String> = jinja_env
        .env
        .get_macro_namespace_registry()
        .map(|r| r.keys().map(|k| k.to_string()).collect())
        .unwrap_or_default();
    let base_ctx = Arc::new(build_resolve_context(
        root_package_name,
        package.dbt_project.name.as_str(),
        &macros.docs_macros,
        DISPATCH_CONFIG.get().unwrap().read().unwrap().clone(),
        namespace_keys,
        Some(root_runtime_config.clone()),
    ));
    // Resolve the dbt properties (schema.yml) files
    let nodes = kinds.on();
    let mut properties = index_properties(
        &nodes,
        arg,
        package,
        root_package_name,
        &jinja_env,
        &base_ctx,
        token,
        kinds.off_keys(),
    )
    .await?;
    let semantic_models_disabled_by_root = semantic_models_disabled_by_root(
        package,
        dbt_state.root_package(),
        root_project_configs,
        adapter_type,
    )?;
    let semantic_layer_spec_is_legacy = uses_legacy_semantic_layer_spec(
        &properties,
        &package.dbt_project.name,
        semantic_models_disabled_by_root,
    );

    let package_name = package.dbt_project.name.as_str();

    // The entries of models are taken before any kind resolves: the pass below and several
    // kinds read them.
    let model_properties = take_model_entries(&mut properties, &jinja_env, &base_ctx)?;

    let dbt_tests_dir = arg.io.out_dir.join(DBT_GENERIC_TESTS_DIR_NAME);
    stdfs::create_dir_all(&dbt_tests_dir)?;

    let dependency_package_name = dependency_package_name_from_ctx(&jinja_env, &base_ctx);
    let mut typed_models_properties: BTreeMap<String, ModelProperties> = BTreeMap::new();

    // TODO: this eager pass should not exist. Only semantic model and metric resolution read
    // `typed_models_properties`, so it should be a lazy closure that types only the models
    // with `semantic_model` or `metrics`, called by those two readers.
    // It must stay eager over every model for now because of two side effects:
    // - It is the only pass that renders the properties of SQL models with `CURRENT_PATH` set,
    //   so it is the only emitter of their missing `doc()` warnings (see the TODO in
    //   `DocMacro`). The render pass in `resolve_models` does not set the path, so it stays
    //   silent for them.
    // - It fails the parse on a hard Jinja or typing error in any model's YAML before other
    //   resources resolve, including entries with no model file.
    // Removing it means the parallel render pass must emit those warnings instead, and the
    // errors surface later or not at all. That is a breaking change that needs explicit handling.
    for (model_name, minimal_model_props) in &model_properties {
        // Layer the relative yaml file path over the shared base context.
        // We do this for accurate error reporting.
        let mut model_ctx =
            OverlayMap::new(minijinja::Value::from_dyn_object(Arc::clone(&base_ctx)));
        model_ctx.insert(
            CURRENT_PATH,
            minijinja::Value::from(minimal_model_props.relative_path.to_string_lossy()),
        );

        // Legacy semantic layer projects use a different `metrics` spec, so drop the key
        // rather than deserializing it against the current schema.
        let mut model_yml = minimal_model_props.schema_value.clone();
        if semantic_layer_spec_is_legacy && let Some(m) = model_yml.as_mapping_mut() {
            m.remove("metrics");
        }

        let typed_model_props: ModelProperties = into_typed_with_jinja(
            model_yml,
            false,
            &jinja_env,
            &model_ctx,
            &[],
            dependency_package_name,
            // HACK: to avoid duplicate errors due to multiple parses of model yaml properties (once here and once in resolve_models)
            // do not show_errors_or_warnings because that will be done by resolve_models
            false,
        )?;

        // Only semantic model and metric resolution read this map, and both skip
        // models that declare neither, so keep only the models they need.
        if typed_model_props.semantic_model.is_some() || typed_model_props.metrics.is_some() {
            typed_models_properties.insert(model_name.clone(), typed_model_props);
        }
    }

    let mut ctx = ResolveCtx {
        arg,
        package,
        dbt_state: Arc::clone(&dbt_state),
        root_package_name,
        root_project_configs,
        adapter_type,
        parse_adapter_scopes: Arc::clone(parse_adapter_scopes),
        macros,
        jinja_env,
        base_ctx,
        runtime_config,
        root_runtime_config,
        token,
        jinja_type_checking_event_listener_factory,
        database,
        schema,
        package_name,
        package_quoting,
        semantic_layer_spec_is_legacy,
        semantic_models_disabled_by_root,
        typed_models_properties,
        properties,
        model_properties,
        macro_properties: BTreeMap::new(),
        nodes: Nodes::default(),
        disabled_nodes: Nodes::default(),
        function_bodies: HashMap::new(),
        node_resolver,
        collected_generic_tests: Vec::new(),
        test_name_truncations,
        seen_generic_test_paths,
    };

    // Each kind of node resolves in turn and adds its nodes to `ctx`.
    for node in nodes {
        node.resolve(&mut ctx).await?;
    }

    if let Some(query_comment) = ctx.package.dbt_project.query_comment.as_ref() {
        resolve_query_comment(query_comment, &ctx.jinja_env, &ctx.base_ctx)?;
    }

    clear_package_diagnostics(&ctx.arg.io, ctx.package);

    Ok((
        ctx.nodes,
        ctx.disabled_nodes,
        ctx.function_bodies,
        ctx.node_resolver,
        ctx.semantic_layer_spec_is_legacy,
        ctx.macro_properties,
    ))
}

fn catalog_is_lake_compute_reachable(catalogs: &DbtCatalogs, name: &str) -> FsResult<bool> {
    let view = catalogs.view()?;
    // Catalog names are validated as unique before resolution, so this lookup
    // has at most one matching declaration.
    let Some(catalog) = view.catalogs.iter().find(|catalog| catalog.name == name) else {
        // Preserve the historical permissive behavior for an unknown catalog.
        return Ok(true);
    };
    Ok(catalog.lake_compute_can_read())
}

/// Returns `true` if `upstream` is readable as an input for a node running on `lake_compute`.
///
/// A BigQuery upstream is readable only under a BigQuery `default_adapter` (the profile's
/// default adapter), and then only when [`DbtModel::is_bigquery_managed_iceberg_table`] holds.
/// Under any other default it is never readable: `table_format: iceberg` and `catalog_name`
/// cannot make it so, because only a BigQuery target attaches the project it lives in.
///
/// Other upstreams are readable through a reachable named catalog, Iceberg storage, or
/// Databricks managed Delta covered by a declared attach (see [`databricks_lands_delta`]). An
/// unresolved catalog name stays permissive.
fn upstream_is_catalog_reachable(
    upstream: &DbtModel,
    catalogs: Option<&DbtCatalogs>,
    default_adapter: AdapterType,
) -> FsResult<bool> {
    let attr = &upstream.__model_attr__;

    // An upstream on `lake_compute` itself writes somewhere `lake_compute` can read, by definition.
    if upstream.node_adapter() == AdapterType::LakeCompute {
        return Ok(true);
    }

    // A `view`/`ephemeral` upstream has no physical storage format on any
    // adapter: `catalog_name` and `table_format` are both silently ignored
    // by every warehouse's view materialization (e.g. Snowflake's `view.sql`
    // never consults either), so no config value can make one Iceberg- or
    // catalog-reachable. Reject outright rather than trusting the config.
    if matches!(
        upstream.base().materialized,
        DbtMaterialization::View | DbtMaterialization::Ephemeral
    ) {
        return Ok(false);
    }

    if upstream.node_adapter() == AdapterType::Bigquery {
        // A BigQuery-adapter upstream is executed and published by BigQuery, so nothing
        // reaches it through the MDLS namespace. Only a BigQuery target attaches its
        // project, which makes it unreadable under any other default whatever its
        // `catalog_name` says: an unresolved name is not evidence of a reachable table.
        if default_adapter != AdapterType::Bigquery {
            return Ok(false);
        }
        return upstream.is_bigquery_managed_iceberg_table(catalogs);
    }

    match attr.catalog_name.as_deref() {
        Some(name) => match catalogs {
            Some(catalogs) => catalog_is_lake_compute_reachable(catalogs, name),
            None => Ok(true),
        },
        // The upstream's materialization rejects any value that
        // `TableFormat::parse` does not accept, so the parser must not
        // promise one either.
        None => Ok(match TableFormat::parse(attr.table_format.as_deref()) {
            Ok(TableFormat::Iceberg) => true,
            Ok(TableFormat::Default) => databricks_lands_delta(upstream, catalogs)?,
            Err(_) => false,
        }),
    }
}

/// Returns whether Lake Compute can read `upstream` as a Databricks managed
/// Delta table. Called for upstreams with no `catalog_name` and a
/// `table_format` that is unset or `default`.
///
/// Only table and incremental models qualify, and only when `file_format` is
/// unset or `delta`. Snapshots, materialized views, and streaming tables also
/// write Delta, but reading them through Lake Compute has not been verified.
/// Lake Compute reaches the table only through a Unity catalog entry in
/// `catalogs.yml` whose `lakecompute` block sets `catalog_database` to the
/// upstream's database, so that entry must exist. `catalogs` is `None` when
/// the project has no `catalogs.yml` or `use_catalogs_v2` is off. In both
/// cases Lake Compute has no Unity entry to attach, so this returns `false`.
///
/// Returns `false` if the model has no resolved Databricks config.
/// `resolve_models` builds that config from the project's default adapter,
/// so a model that sets `adapter: databricks` in a project with a different
/// default adapter has none. Returns an error if `catalogs.yml` is malformed.
fn databricks_lands_delta(upstream: &DbtModel, catalogs: Option<&DbtCatalogs>) -> FsResult<bool> {
    use dbt_schemas::schemas::dbt_catalogs::CatalogType;

    if upstream.node_adapter() != AdapterType::Databricks {
        return Ok(false);
    }
    if !matches!(
        upstream.base().materialized,
        DbtMaterialization::Table | DbtMaterialization::Incremental
    ) {
        return Ok(false);
    }
    let Some(databricks) = upstream.__adapter_attr__.databricks_attr.as_deref() else {
        return Ok(false);
    };
    if !databricks
        .file_format
        .as_deref()
        .is_none_or(|f| f.eq_ignore_ascii_case("delta"))
    {
        return Ok(false);
    }
    let Some(catalogs) = catalogs else {
        return Ok(false);
    };
    let view = catalogs.view()?;
    Ok(view.catalogs.iter().any(|catalog| {
        matches!(catalog.catalog_type, CatalogType::Unity)
            && catalog.config_block("lakecompute").is_some_and(|block| {
                block
                    .get(dbt_yaml::Value::from("catalog_database"))
                    .and_then(|v| v.as_str())
                    .is_some_and(|db| {
                        // Unity stores catalog names in lowercase and Lake
                        // Compute matches them case-insensitively, quoted or
                        // not, so compare them the same way.
                        db.to_uppercase() == upstream.base().database.to_uppercase()
                    })
            })
    }))
}

/// Same question as [`upstream_is_catalog_reachable`], for a seed upstream.
///
/// Seeds have no `table_format` config, so a seed with no `catalog_name` is
/// reachable only by being placed on `lake_compute` itself — there is no
/// "landed in Iceberg with no named catalog" escape hatch for seeds the way
/// there is for models.
fn seed_upstream_is_catalog_reachable(
    upstream: &DbtSeed,
    catalogs: Option<&DbtCatalogs>,
) -> FsResult<bool> {
    if upstream.node_adapter() == AdapterType::LakeCompute {
        return Ok(true);
    }

    match upstream.__seed_attr__.catalog_name.as_deref() {
        Some(name) => match catalogs {
            Some(catalogs) => catalog_is_lake_compute_reachable(catalogs, name),
            None => Ok(true),
        },
        None => Ok(false),
    }
}

/// Same declaration-aware check for sources. Sources without a catalog name,
/// and names that do not resolve to a v2 catalog, retain their historical
/// permissive behavior.
fn source_catalog_is_reachable(
    source: &DbtSource,
    catalogs: Option<&DbtCatalogs>,
) -> FsResult<bool> {
    let Some(name) = source.__source_attr__.catalog_name.as_deref() else {
        return Ok(true);
    };
    match catalogs {
        Some(catalogs) => catalog_is_lake_compute_reachable(catalogs, name),
        None => Ok(true),
    }
}

/// Shared body of [`check_compute_platform_upstreams`], run once per node
/// (model or test) that runs on `adapter: lakecompute`. `node_label` names
/// the *dependent* node's resource type in the error text ("Model"/"Test"),
/// since that's the only wording difference between the two call sites --
/// the reachability rules and lookup logic are identical either way.
fn check_upstreams_reachable(
    unique_id: &str,
    node_label: &str,
    depends_on: &[String],
    nodes: &Nodes,
    catalogs: Option<&DbtCatalogs>,
    default_adapter: AdapterType,
) -> FsResult<()> {
    for upstream_id in depends_on {
        let upstream_model = nodes.models.get(upstream_id);
        let reachable = if let Some(source) = nodes.sources.get(upstream_id) {
            source_catalog_is_reachable(source, catalogs)
        } else if upstream_id.starts_with("source.") {
            // An unresolved source has no catalog metadata to validate;
            // preserve the historical permissive behavior and let the
            // source-resolution phase report its own error.
            Ok(true)
        } else if let Some(up) = upstream_model {
            upstream_is_catalog_reachable(up, catalogs, default_adapter)
        } else if let Some(seed) = nodes.seeds.get(upstream_id) {
            seed_upstream_is_catalog_reachable(seed, catalogs)
        } else if let Some(snapshot) = nodes.snapshots.get(upstream_id) {
            Ok(snapshot.node_adapter() == AdapterType::LakeCompute)
        } else {
            Ok(false)
        }?;
        if !reachable {
            if let Some(source) = nodes.sources.get(upstream_id) {
                let catalog_name = source
                    .__source_attr__
                    .catalog_name
                    .as_deref()
                    .unwrap_or("<unnamed>");
                return err!(
                    ErrorCode::InvalidConfig,
                    "{} '{}' runs on adapter: '{}' but source '{}' uses catalog '{}' without a reachable Lake Compute catalog declaration. Add the required connection block to catalogs.yml or place the model on adapter: '{}'.",
                    node_label,
                    unique_id,
                    AdapterType::LakeCompute.as_ref(),
                    upstream_id,
                    catalog_name,
                    AdapterType::LakeCompute.as_ref()
                );
            }
            // A `view`/`ephemeral` upstream is unreachable no matter what
            // `catalog_name`/`table_format` it declares (see
            // `upstream_is_catalog_reachable`), so the generic "set
            // catalog_name/table_format" advice below would be actively
            // misleading if that config is already set and just being
            // ignored. Name the real fix instead.
            if let Some(up) = upstream_model {
                let no_storage = matches!(
                    up.base().materialized,
                    DbtMaterialization::View | DbtMaterialization::Ephemeral
                );
                if up.node_adapter() == AdapterType::Bigquery {
                    return err!(
                        ErrorCode::InvalidConfig,
                        "{} '{}' runs on adapter: '{}' but its {} {}",
                        node_label,
                        unique_id,
                        AdapterType::LakeCompute.as_ref(),
                        if no_storage {
                            format!(
                                "upstream '{upstream_id}' materializes as '{}', which has no physical storage format \
                                 and so it can never be catalog-reachable.",
                                up.base().materialized
                            )
                        } else {
                            format!(
                                "BigQuery upstream '{upstream_id}' is not reachable through a catalog."
                            )
                        },
                        format!(
                            "Materialize '{upstream_id}' as 'table' or 'incremental' with either 'catalog_name' set to a \
                             'biglake_metastore' catalog whose 'bigquery' config has no 'lakehouse_catalog' or \
                             (for a SQL model only) 'table_format: iceberg' with no 'catalog_name' and a storage location \
                             (model 'storage_uri' or 'external_volume'), and make BigQuery the profile's default adapter, \
                             or run '{unique_id}' on BigQuery."
                        )
                    );
                } else if no_storage {
                    return err!(
                        ErrorCode::InvalidConfig,
                        "{} '{}' runs on adapter: '{}' but its upstream '{}' \
                         materializes as '{}', which has no physical storage format \
                         and so it can never be catalog-reachable. \
                         Materialize '{}' as 'table' or 'incremental' (with 'catalog_name' \
                         or 'table_format: iceberg') or place it on adapter: '{}'.",
                        node_label,
                        unique_id,
                        AdapterType::LakeCompute.as_ref(),
                        upstream_id,
                        up.base().materialized,
                        upstream_id,
                        AdapterType::LakeCompute.as_ref()
                    );
                }
            }
            // Databricks upstreams get a Delta hint appended; the generic
            // advice already tells every other adapter what to do.
            return err!(
                ErrorCode::InvalidConfig,
                "{} '{}' runs on adapter: '{}' but its upstream '{}' is not \
                 reachable through a catalog. Materialize '{}' into an open table \
                 format (set 'catalog_name', or set 'table_format: iceberg' to land \
                 it in Iceberg without a named catalog) or place it on adapter: '{}'.{}",
                node_label,
                unique_id,
                AdapterType::LakeCompute.as_ref(),
                upstream_id,
                upstream_id,
                AdapterType::LakeCompute.as_ref(),
                match upstream_model.filter(|up| up.node_adapter() == AdapterType::Databricks) {
                    Some(up) => format!(
                        " A Databricks 'table' or 'incremental' model with no 'table_format' \
                         and 'file_format' unset or 'delta' can also be read through a Unity \
                         catalog entry in catalogs.yml whose 'lakecompute' block sets \
                         'catalog_database' to the model's database ('{}'). This requires \
                         'use_catalogs_v2', which is on by default.",
                        up.base().database
                    ),
                    None => String::new(),
                }
            );
        }
    }
    Ok(())
}

/// WS1 rule 5: every `ref`/`source` upstream of a model or test on a
/// non-`default` compute platform must be reachable through a catalog. A
/// plain warehouse-native upstream is rejected with a precise error naming
/// both nodes, since the compute target reads its inputs through attached
/// catalogs rather than the warehouse.
///
/// Tests are checked here too, not just models: a generic/singular test can
/// depend on an unreachable node either through the primary column/model it
/// decorates (e.g. a `unique` test configured with `+adapter: lakecompute`
/// directly on a plain Snowflake model) or through a test-argument `ref()`
/// (e.g. a `relationships` test's `to:`) -- both land in the test node's own
/// `depends_on`, so one pass over it catches either shape. Without this, a
/// test node with an unreachable upstream fails only much later, at real
/// query execution, with a raw backend error that never mentions the
/// missing propagation.
///
/// Sources are checked by their declared catalog connection, while model and
/// seed upstreams are looked up in their own `Nodes` maps (`unique_id`'s
/// `model.`/`seed.` prefix never overlaps), since a seed has no
/// `__model_attr__` to check the model-shaped helper against.
pub fn check_compute_platform_upstreams(
    nodes: &Nodes,
    catalogs: Option<&DbtCatalogs>,
    default_adapter: AdapterType,
) -> FsResult<()> {
    for (unique_id, model) in nodes.models.iter() {
        if model.node_adapter() != AdapterType::LakeCompute {
            continue;
        }
        check_upstreams_reachable(
            unique_id,
            "Model",
            &model.__base_attr__.depends_on.nodes,
            nodes,
            catalogs,
            default_adapter,
        )?;
    }
    for (unique_id, test) in nodes.tests.iter() {
        if test.node_adapter() != AdapterType::LakeCompute {
            continue;
        }
        check_upstreams_reachable(
            unique_id,
            "Test",
            &test.__base_attr__.depends_on.nodes,
            nodes,
            catalogs,
            default_adapter,
        )?;
    }
    Ok(())
}

/// A view is stored on the server that holds its database. For a view in a Quack database that
/// server cannot read relations that live in another database (usually the local DuckDB file),
/// so the view is created but fails when it is queried.
///
/// An ephemeral upstream is inlined into the view's SQL, so the view reads the relations behind
/// it: they are checked in its place.
fn quack_view_cross_database_ref_warnings(nodes: &Nodes, quack_aliases: &[String]) -> Vec<FsError> {
    let mut warnings = Vec::new();
    if quack_aliases.is_empty() {
        return warnings;
    }
    let is_quack = |database: &str| {
        quack_aliases
            .iter()
            .any(|a| a.eq_ignore_ascii_case(database))
    };
    for model in nodes.models.values() {
        if model.node_adapter() != AdapterType::DuckDB
            || model.__base_attr__.materialized != DbtMaterialization::View
            || !is_quack(model.database())
        {
            continue;
        }
        let mut other_database_upstreams = Vec::new();
        let mut visited = HashSet::new();
        let mut pending: Vec<&String> = model.__base_attr__.depends_on.nodes.iter().collect();
        while let Some(id) = pending.pop() {
            let Some(up) = nodes.get_node(id) else {
                continue;
            };
            if !matches!(
                up.resource_type(),
                NodeType::Model | NodeType::Seed | NodeType::Snapshot | NodeType::Source
            ) || !visited.insert(id)
            {
                continue;
            }
            if up.base().materialized == DbtMaterialization::Ephemeral {
                pending.extend(up.base().depends_on.nodes.iter());
            } else if !up.database().eq_ignore_ascii_case(model.database()) {
                other_database_upstreams.push(format!(
                    "'{}' (database '{}')",
                    up.name(),
                    up.database()
                ));
            }
        }
        // `pending` is a stack: sort so the message does not depend on the walk order.
        other_database_upstreams.sort();
        if other_database_upstreams.is_empty() {
            continue;
        }
        warnings.push(*fs_err!(
            code => ErrorCode::QuackViewCrossDatabaseRef,
            loc => model.__common_attr__.original_file_path.to_path_buf(),
            "View '{}' is stored in the Quack database '{}' but selects from {} in another \
             database. The Quack server cannot read it, so the view will fail when it is \
             queried. Set `materialized: table` on the model, or move the upstream into '{}'.",
            model.name(),
            model.database(),
            other_database_upstreams.join(", "),
            model.database(),
        ));
    }
    warnings
}

/// Function to check models, seeds, and snapshots for relation uniqueness
pub fn check_relation_uniqueness(nodes: &Nodes) -> FsResult<()> {
    let mut alias_resources: HashMap<String, &dyn InternalDbtNode> = HashMap::new();

    for (_, node) in nodes.iter() {
        // We only check models, seeds and snapshots
        if ![NodeType::Model, NodeType::Seed, NodeType::Snapshot].contains(&node.resource_type()) {
            continue;
        }
        if let Some(node_relation_name) = node.base().relation_name.clone() {
            // Check for alias conflicts
            if let std::collections::hash_map::Entry::Vacant(e) =
                alias_resources.entry(node_relation_name.clone())
            {
                e.insert(node);
            } else {
                // Get node that's already stored
                let existing_node = alias_resources.get(&node_relation_name).unwrap();
                return err!(
                    ErrorCode::InvalidConfig,
                    "dbt found two resources with the database relation {}. Nodes: {}, {}",
                    node_relation_name,
                    node.common().unique_id,
                    existing_node.common().unique_id
                );
            }
        }
    }

    Ok(())
}

/// Resolves a single package asynchronously.
#[allow(clippy::too_many_arguments)]
async fn resolve_package(
    package_name: String,
    arg: &ResolveArgs,
    dbt_state: Arc<DbtState>,
    root_project_name: String,
    root_project_configs: Arc<RootProjectConfigs>,
    adapter_type: AdapterType,
    parse_adapter_scopes: &Arc<AdapterScopes>,
    macros: &Macros,
    jinja_env: Arc<JinjaEnv>,
    node_resolver: NodeResolver,
    all_runtime_configs: &BTreeMap<String, Arc<DbtRuntimeConfig>>,
    root_runtime_config: Arc<DbtRuntimeConfig>,
    token: &CancellationToken,
    jinja_type_checking_event_listener_factory: Arc<dyn JinjaTypeCheckingEventListenerFactory>,
    kinds: &EnabledNodes,
) -> FsResult<(
    String,
    Nodes,
    Nodes,
    HashMap<String, String>,
    NodeResolver,
    bool,
    HashMap<String, String>,
    BTreeMap<String, PropertiesEntry>,
)> {
    let package = dbt_state
        .packages
        .iter()
        .find(|p| p.dbt_project.name == package_name)
        .ok_or_else(|| {
            fs_err!(
                ErrorCode::InvalidConfig,
                "Encountered unexpected package not found in project: {}",
                package_name
            )
        })?;

    // Built up front for every package in `resolve()`'s pre-pass, independent of wave order —
    // see the comment there for why the config can't be (re)built lazily here anymore.
    let runtime_config = all_runtime_configs
        .get(&package_name)
        .expect("runtime config must be pre-built for every package before waves run")
        .clone();

    let mut test_name_truncations: HashMap<String, String> = HashMap::new();
    let mut seen_generic_test_paths: HashMap<PathBuf, String> = HashMap::new();
    let (
        new_nodes,
        new_disabled_nodes,
        function_bodies,
        updated_node_resolver,
        semantic_layer_spec_is_legacy,
        macro_properties,
    ) = resolve_inner(
        arg,
        package,
        dbt_state.clone(),
        &root_project_name,
        &root_project_configs,
        adapter_type,
        parse_adapter_scopes,
        macros,
        jinja_env.clone(),
        node_resolver,
        runtime_config.clone(),
        root_runtime_config.clone(),
        &mut test_name_truncations,
        &mut seen_generic_test_paths,
        token,
        jinja_type_checking_event_listener_factory.clone(),
        kinds,
    )
    .await?;

    // Return everything needed for merging
    Ok((
        package_name,
        new_nodes,
        new_disabled_nodes,
        function_bodies,
        updated_node_resolver,
        semantic_layer_spec_is_legacy,
        test_name_truncations,
        macro_properties,
    ))
}

/// Resolves packages in waves (inter-wave sequential, intra-wave parallel via `dispatch_maybe_parallel`).
#[allow(clippy::too_many_arguments)]
async fn resolve_package_waves(
    package_waves: Vec<Vec<String>>,
    arg: &ResolveArgs,
    dbt_state: Arc<DbtState>,
    root_project_name: &str,
    root_project_configs: Arc<RootProjectConfigs>,
    adapter_type: AdapterType,
    parse_adapter_scopes: Arc<AdapterScopes>,
    macros: &Macros,
    jinja_env: Arc<JinjaEnv>,
    node_resolver: &mut NodeResolver,
    all_runtime_configs: Arc<BTreeMap<String, Arc<DbtRuntimeConfig>>>,
    root_runtime_config: Arc<DbtRuntimeConfig>,
    token: &CancellationToken,
    jinja_type_checking_event_listener_factory: Arc<dyn JinjaTypeCheckingEventListenerFactory>,
    kinds: Arc<EnabledNodes>,
) -> FsResult<(
    Nodes,
    Nodes,
    BTreeMap<String, String>,
    bool,
    HashMap<String, String>,
    BTreeMap<String, BTreeMap<String, PropertiesEntry>>,
)> {
    let max_concurrency = crate::parallel::effective_parallelism(arg.no_parallel);
    let arg = Arc::new(arg.clone());
    let macros = Arc::new(macros.clone());

    let mut nodes = Nodes::default();
    let mut disabled_nodes = Nodes::default();
    let mut function_bodies: BTreeMap<String, String> = BTreeMap::new();
    let mut semantic_layer_spec_is_legacy = false;
    let mut test_name_truncations: HashMap<String, String> = HashMap::new();
    let mut all_macro_properties: BTreeMap<String, BTreeMap<String, PropertiesEntry>> =
        BTreeMap::new();

    for package_wave in package_waves {
        token.check_cancellation()?;

        // Snapshot per-wave state for parallel tasks. Runtime configs for every package
        // (including root) were already built in `resolve()`'s pre-pass, so this is just a
        // cheap Arc clone now, not a map clone.
        let all_runtime_configs = all_runtime_configs.clone();
        let root_runtime_config = root_runtime_config.clone();
        let node_resolver_snapshot = node_resolver.clone();

        let arg = arg.clone();
        let dbt_state = dbt_state.clone();
        let root_project_name = root_project_name.to_string();
        let root_project_configs = root_project_configs.clone();
        let macros = macros.clone();
        let jinja_env = jinja_env.clone();
        let token = token.clone();
        let jinja_type_checking_event_listener_factory =
            jinja_type_checking_event_listener_factory.clone();
        let kinds = kinds.clone();
        let parse_adapter_scopes = parse_adapter_scopes.clone();

        let results = crate::parallel::dispatch_maybe_parallel(
            package_wave,
            max_concurrency > 1,
            move |package_name: String| {
                let arg = arg.clone();
                let dbt_state = dbt_state.clone();
                let root_project_name = root_project_name.clone();
                let root_project_configs = root_project_configs.clone();
                let macros = macros.clone();
                let jinja_env = jinja_env.clone();
                let node_resolver = node_resolver_snapshot.clone();
                let all_runtime_configs = all_runtime_configs.clone();
                let root_runtime_config = root_runtime_config.clone();
                let token = token.clone();
                let jinja_type_checking_event_listener_factory =
                    jinja_type_checking_event_listener_factory.clone();
                let kinds = kinds.clone();
                let parse_adapter_scopes = parse_adapter_scopes.clone();

                async move {
                    resolve_package(
                        package_name,
                        &arg,
                        dbt_state,
                        root_project_name,
                        root_project_configs,
                        adapter_type,
                        &parse_adapter_scopes,
                        &macros,
                        jinja_env,
                        node_resolver,
                        &all_runtime_configs,
                        root_runtime_config,
                        &token,
                        jinja_type_checking_event_listener_factory,
                        &kinds,
                    )
                    .await
                }
            },
        )
        .await?;

        // Merge wave results back into accumulators
        for result in results {
            let (
                package_name,
                new_nodes,
                new_disabled_nodes,
                package_function_bodies,
                updated_node_resolver,
                resolved_semantic_layer_spec_is_legacy,
                resolved_test_name_truncations,
                macro_properties,
            ) = result;

            semantic_layer_spec_is_legacy |= resolved_semantic_layer_spec_is_legacy;

            if !macro_properties.is_empty() {
                all_macro_properties.insert(package_name.clone(), macro_properties);
            }

            nodes.extend(new_nodes);
            disabled_nodes.extend(new_disabled_nodes);
            function_bodies.extend(package_function_bodies);
            test_name_truncations.extend(resolved_test_name_truncations);
            node_resolver.merge(updated_node_resolver);
        }
    }

    Ok((
        nodes,
        disabled_nodes,
        function_bodies,
        semantic_layer_spec_is_legacy,
        test_name_truncations,
        all_macro_properties,
    ))
}

/// Add the `dbt` global project's `__overview__` doc block if it isn't there.
///
/// dbt Core always ships a global project with an overview.md that produces
/// `doc.dbt.__overview__`, and the dbt Docs HTML reads that key unconditionally
/// (overview controller: `i = n.docs["doc.dbt.__overview__"]`), crashing with a
/// TypeError if it is absent.
///
/// This entry is *always* present, exactly as in dbt Core — a user's own
/// `{% docs __overview__ %}` is keyed `doc.<their_package>.__overview__` and so
/// coexists with it rather than replacing it. Both dbt Docs and the docs-v2
/// Overview page pick the winner at read time, preferring any non-`dbt` package.
/// Do not "optimize" this into skipping injection when a user overview exists:
/// `block_contents` here is compared byte-for-byte against dbt Core's manifest
/// by the conformance regression suite, and the docs-v2 page relies on the row
/// as its fallback.
fn inject_default_overview(docs: &mut BTreeMap<String, DbtDocsMacro>) {
    let overview_uid = "doc.dbt.__overview__".to_string();
    docs.entry(overview_uid.clone())
        .or_insert_with(|| DbtDocsMacro {
            name: "__overview__".to_string(),
            package_name: "dbt".to_string(),
            path: DbtPath::from("overview.md"),
            original_file_path: DbtPath::from("docs/overview.md"),
            unique_id: overview_uid,
            block_contents: DEFAULT_OVERVIEW_CONTENTS.to_string(),
        });
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use dbt_common::path::DbtPath;
    use dbt_schemas::schemas::macros::DbtDocsMacro;

    use super::inject_default_overview;
    use crate::constants::DEFAULT_OVERVIEW_CONTENTS;

    mod unit_test_macro_overrides {
        use std::collections::BTreeSet;
        use std::path::{Path, PathBuf};
        use std::sync::Arc;

        use dbt_adapter::{Adapter, sql_types::DefaultTypeOps};
        use dbt_adapter_core::AdapterType;
        use dbt_common::{ErrorCode, io_args::FsCommand};
        use dbt_jinja_utils::{JinjaEnvBuilder, MacroUnitsWrapper, jinja_environment::JinjaEnv};
        use dbt_schemas::schemas::macros::{DbtMacro, build_macro_units};
        use dbt_schemas::schemas::relations::DEFAULT_DBT_QUOTING;
        use dbt_schemas::schemas::{DbtUnitTest, Nodes};
        use dbt_schemas::state::Macros;

        use super::super::unit_test_macro_override_warnings;

        fn fixture(extra_macros: &[(&str, &str)]) -> (Nodes, Macros, JinjaEnv) {
            let mut macros = Macros::default();
            for (package, name) in [
                ("dbt", "materialization_unit_default"),
                ("dbt", "get_unit_test_sql"),
                ("dbt", "default__get_unit_test_sql"),
            ]
            .iter()
            .chain(extra_macros)
            {
                let unique_id = format!("macro.{package}.{name}");
                let path = format!("macros/{package}/{name}.sql");
                macros.macros.insert(
                    unique_id.clone(),
                    DbtMacro {
                        unique_id,
                        name: name.to_string(),
                        package_name: package.to_string(),
                        path: path.as_str().into(),
                        original_file_path: path.as_str().into(),
                        span: Some(Default::default()),
                        macro_name_span: Some(Default::default()),
                        macro_sql: format!(
                            "{{% macro {name}() %}}{{{{ exceptions.raise_compiler_error('must not execute') }}}}{{% endmacro %}}"
                        ),
                        ..Default::default()
                    },
                );
            }
            let adapter = Arc::new(Adapter::new_parse_phase_adapter(
                AdapterType::Snowflake,
                dbt_yaml::Mapping::new(),
                DEFAULT_DBT_QUOTING,
                Arc::new(DefaultTypeOps::new(AdapterType::Snowflake)),
                None,
            ));
            let env = JinjaEnvBuilder::new()
                .with_adapter(adapter)
                .with_root_package("root".to_string())
                .with_extra_dialects(vec!["databricks".to_string()])
                .try_with_macros(MacroUnitsWrapper::new(build_macro_units(
                    &macros.macros,
                    Path::new("."),
                )))
                .unwrap()
                .build();
            let mut nodes = Nodes::default();
            for (name, adapter) in [
                ("snowflake", AdapterType::Snowflake),
                ("databricks", AdapterType::Databricks),
                ("databricks_again", AdapterType::Databricks),
            ] {
                let mut node = DbtUnitTest::default();
                node.__common_attr__.unique_id = format!("unit_test.root.{name}");
                node.__common_attr__.package_name = "root".to_string();
                node.__base_attr__.adapter = adapter;
                nodes
                    .unit_tests
                    .insert(node.__common_attr__.unique_id.clone(), Arc::new(node));
            }
            (nodes, macros, env)
        }

        fn warning_paths(
            nodes: &Nodes,
            selected: &BTreeSet<String>,
            macros: &Macros,
            env: &JinjaEnv,
            dispatch: Option<&[String]>,
        ) -> Vec<PathBuf> {
            unit_test_macro_override_warnings(
                FsCommand::Build,
                nodes,
                selected,
                macros,
                env,
                dispatch,
            )
            .into_iter()
            .map(|warning| {
                assert_eq!(warning.code, ErrorCode::UnitTestMacroOverrideIgnored);
                warning.location.unwrap().file.as_ref().clone()
            })
            .collect()
        }

        #[test]
        fn selected_non_default_adapter_includes_parent_and_deduplicates() {
            let (nodes, macros, env) = fixture(&[
                ("root", "databricks__get_unit_test_sql"),
                ("root", "materialization_unit_spark"),
                ("root", "snowflake__get_unit_test_sql"),
                ("root", "materialization_unit_snowflake"),
            ]);
            let selected = BTreeSet::from([
                "unit_test.root.databricks".to_string(),
                "unit_test.root.databricks_again".to_string(),
            ]);
            assert_eq!(
                warning_paths(&nodes, &selected, &macros, &env, None),
                vec![
                    PathBuf::from("macros/root/databricks__get_unit_test_sql.sql"),
                    PathBuf::from("macros/root/materialization_unit_spark.sql"),
                ]
            );
        }

        #[test]
        fn commands_and_selections_without_unit_tests_do_not_warn() {
            let (nodes, macros, env) = fixture(&[("root", "get_unit_test_sql")]);
            let all = nodes.unit_tests.keys().cloned().collect();
            for command in [
                FsCommand::Run,
                FsCommand::Compile,
                FsCommand::Parse,
                FsCommand::List,
            ] {
                assert!(
                    unit_test_macro_override_warnings(command, &nodes, &all, &macros, &env, None)
                        .is_empty()
                );
            }
            for command in [FsCommand::Build, FsCommand::Test] {
                for selected in [
                    BTreeSet::new(),
                    BTreeSet::from(["model.root.unrelated".to_string()]),
                ] {
                    assert!(
                        unit_test_macro_override_warnings(
                            command, &nodes, &selected, &macros, &env, None,
                        )
                        .is_empty()
                    );
                }
                assert_eq!(
                    unit_test_macro_override_warnings(command, &nodes, &all, &macros, &env, None)
                        .len(),
                    1
                );
            }
        }

        #[test]
        fn inactive_dependency_macros_do_not_warn() {
            let (nodes, macros, env) = fixture(&[
                ("dependency", "get_unit_test_sql"),
                ("dependency", "databricks__get_unit_test_sql"),
                ("dependency", "materialization_unit_databricks"),
            ]);
            let selected = nodes.unit_tests.keys().cloned().collect();
            assert!(warning_paths(&nodes, &selected, &macros, &env, None).is_empty());
        }

        #[test]
        fn reports_only_resolution_winners() {
            let (nodes, macros, env) = fixture(&[
                ("root", "materialization_unit_default"),
                ("dbt_databricks", "materialization_unit_databricks"),
                ("root", "databricks__get_unit_test_sql"),
                ("root", "spark__get_unit_test_sql"),
                ("root", "default__get_unit_test_sql"),
            ]);
            let selected = BTreeSet::from(["unit_test.root.databricks".to_string()]);
            assert_eq!(
                warning_paths(&nodes, &selected, &macros, &env, None),
                vec![PathBuf::from(
                    "macros/root/databricks__get_unit_test_sql.sql"
                )]
            );
        }

        #[test]
        fn dispatch_can_enable_a_dependency_or_prefer_internal_macros() {
            let (nodes, macros, env) = fixture(&[
                ("root", "databricks__get_unit_test_sql"),
                ("dependency", "databricks__get_unit_test_sql"),
            ]);
            let selected = BTreeSet::from(["unit_test.root.databricks".to_string()]);
            let dispatch = ["dependency".to_string(), "dbt".to_string()];
            assert_eq!(
                warning_paths(&nodes, &selected, &macros, &env, Some(&dispatch)),
                vec![PathBuf::from(
                    "macros/dependency/databricks__get_unit_test_sql.sql"
                )]
            );
            let dispatch = ["dbt".to_string(), "root".to_string()];
            assert!(warning_paths(&nodes, &selected, &macros, &env, Some(&dispatch)).is_empty());
        }

        #[test]
        fn dependency_override_warning_uses_installed_macro_path() {
            use dbt_common::tracing::fs_error_log::FsErrorLog;
            use dbt_schemas::state::DbtAsset;

            use crate::resolve::resolve_macros::resolve_macros;

            let project = tempfile::tempdir().unwrap();
            let package_dir = project.path().join("dbt_packages/dependency");
            let relative_path = PathBuf::from("macros/unit.sql");
            let absolute_path = package_dir.join(&relative_path);
            std::fs::create_dir_all(absolute_path.parent().unwrap()).unwrap();
            std::fs::write(
                &absolute_path,
                "{% macro default__get_unit_test_sql() %}unused{% endmacro %}",
            )
            .unwrap();
            let asset = DbtAsset {
                base_path: package_dir,
                original_path: relative_path.clone(),
                path: relative_path,
                package_name: "dependency".to_string(),
            };
            let (nodes, mut macros, env) = fixture(&[("dependency", "default__get_unit_test_sql")]);
            macros
                .macros
                .extend(resolve_macros(&[&asset], None).unwrap());
            let selected = BTreeSet::from(["unit_test.root.databricks".to_string()]);
            let dispatch = ["dependency".to_string(), "dbt".to_string()];
            let mut warnings = unit_test_macro_override_warnings(
                FsCommand::Build,
                &nodes,
                &selected,
                &macros,
                &env,
                Some(&dispatch),
            );
            assert_eq!(warnings.len(), 1);
            let warning = warnings.pop().unwrap();
            assert_eq!(
                warning.location.as_ref().unwrap().file.as_ref(),
                &absolute_path
            );
            let log = FsErrorLog::new(warning, tracing::Level::WARN);
            let displayed_path = log.get_log_message().relative_path.as_ref().unwrap();
            assert!(
                Path::new(displayed_path).ends_with("dbt_packages/dependency/macros/unit.sql"),
                "wrong dependency warning path: {displayed_path}"
            );
        }
    }

    mod lake_compute_unit_test_warnings {
        use std::collections::BTreeSet;
        use std::sync::Arc;

        use dbt_adapter_core::AdapterType;
        use dbt_common::{ErrorCode, io_args::FsCommand};
        use dbt_schemas::schemas::{DbtModel, DbtUnitTest, Nodes};

        use super::super::lake_compute_unit_test_warnings;

        fn nodes() -> Nodes {
            let mut nodes = Nodes::default();
            for (name, adapter) in [
                ("lc", AdapterType::LakeCompute),
                ("sf", AdapterType::Snowflake),
            ] {
                let mut model = DbtModel::default();
                model.__common_attr__.unique_id = format!("model.root.{name}");
                model.__common_attr__.name = name.to_string();
                model.__base_attr__.adapter = adapter;
                nodes
                    .models
                    .insert(model.__common_attr__.unique_id.clone(), Arc::new(model));
            }
            for (name, adapter, tested) in [
                ("lc_on_default", AdapterType::Snowflake, Some("lc")),
                ("lc_on_lakecompute", AdapterType::LakeCompute, Some("lc")),
                ("sf_on_default", AdapterType::Snowflake, Some("sf")),
                ("untested", AdapterType::Snowflake, None),
            ] {
                let mut unit_test = DbtUnitTest::default();
                unit_test.__common_attr__.unique_id = format!("unit_test.root.{name}");
                unit_test.__common_attr__.name = name.to_string();
                unit_test.__base_attr__.adapter = adapter;
                unit_test.tested_node_unique_id = tested.map(|model| format!("model.root.{model}"));
                nodes.unit_tests.insert(
                    unit_test.__common_attr__.unique_id.clone(),
                    Arc::new(unit_test),
                );
            }
            nodes
        }

        #[test]
        fn only_selected_lakecompute_subjects_off_lakecompute_warn() {
            let nodes = nodes();
            let all: BTreeSet<String> = nodes.unit_tests.keys().cloned().collect();
            let mut unselected = all.clone();
            unselected.remove("unit_test.root.lc_on_default");
            for command in [FsCommand::Build, FsCommand::Test] {
                let warnings = lake_compute_unit_test_warnings(command, &nodes, &all);
                assert_eq!(warnings.len(), 1);
                assert_eq!(
                    warnings[0].code,
                    ErrorCode::LakeComputeUnitTestOnDefaultAdapter
                );
                assert!(lake_compute_unit_test_warnings(command, &nodes, &unselected).is_empty());
            }
            for command in [
                FsCommand::Run,
                FsCommand::Compile,
                FsCommand::Parse,
                FsCommand::List,
            ] {
                assert!(lake_compute_unit_test_warnings(command, &nodes, &all).is_empty());
            }
        }
    }

    mod exposure_access {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use dbt_schemas::schemas::common::Access;
        use dbt_schemas::schemas::{DbtExposure, DbtModel, Nodes};

        use super::super::check_access;

        const MODEL_ID: &str = "model.root.private_model";
        const EXPOSURE_ID: &str = "exposure.root.dashboard";

        fn nodes(model_group: Option<&str>, exposure_group: Option<&str>) -> Nodes {
            let mut model = DbtModel::default();
            model.__common_attr__.unique_id = MODEL_ID.to_string();
            model.__common_attr__.package_name = "root".to_string();
            model.__model_attr__.access = Access::Private;
            model.__model_attr__.group = model_group.map(str::to_string);

            let mut exposure = DbtExposure::default();
            exposure.__common_attr__.unique_id = EXPOSURE_ID.to_string();
            exposure.__common_attr__.package_name = "root".to_string();
            exposure.deprecated_config.group = exposure_group.map(str::to_string);
            exposure
                .__base_attr__
                .depends_on
                .nodes_with_ref_location
                .push((MODEL_ID.to_string(), Default::default()));

            let mut nodes = Nodes::default();
            nodes.models.insert(MODEL_ID.to_string(), Arc::new(model));
            nodes
                .exposures
                .insert(EXPOSURE_ID.to_string(), Arc::new(exposure));
            nodes
        }

        fn has_violation(nodes: &Nodes) -> bool {
            check_access(nodes, &BTreeMap::new()).contains(EXPOSURE_ID)
        }

        #[test]
        fn ungrouped_exposure_cannot_ref_grouped_private_model() {
            assert!(has_violation(&nodes(Some("finance"), None)));
        }

        #[test]
        fn exposure_in_same_group_can_ref_private_model() {
            assert!(!has_violation(&nodes(Some("finance"), Some("finance"))));
        }

        #[test]
        fn exposure_in_other_group_cannot_ref_private_model() {
            assert!(has_violation(&nodes(Some("finance"), Some("marketing"))));
        }

        #[test]
        fn ungrouped_exposure_can_ref_ungrouped_private_model() {
            assert!(!has_violation(&nodes(None, None)));
        }
    }

    /// When a project defines no {% docs %} blocks, `doc.dbt.__overview__`
    /// must be present in the manifest so the dbt Docs HTML doesn't crash.
    #[test]
    fn test_default_overview_injected_when_no_docs_defined() {
        let mut docs: BTreeMap<String, DbtDocsMacro> = BTreeMap::new();
        inject_default_overview(&mut docs);

        let entry = docs
            .get("doc.dbt.__overview__")
            .expect("doc.dbt.__overview__ must be injected");

        assert_eq!(entry.name, "__overview__");
        assert_eq!(entry.package_name, "dbt");
        assert_eq!(entry.unique_id, "doc.dbt.__overview__");
        assert!(
            !entry.block_contents.is_empty(),
            "block_contents must not be empty"
        );
    }

    /// A user-defined {% docs __overview__ %} and the injected default coexist,
    /// under different keys — which is exactly dbt Core's manifest shape.
    ///
    /// `resolve_docs_macros` keys docs as `doc.{package_name}.{name}`, so a
    /// block in `my_project` is `doc.my_project.__overview__` and never collides
    /// with the injected `doc.dbt.__overview__`. Readers pick the winner; see
    /// [`inject_default_overview`].
    #[test]
    fn test_user_overview_coexists_with_default() {
        let uid = "doc.my_project.__overview__".to_string();
        let user_doc = DbtDocsMacro {
            name: "__overview__".to_string(),
            package_name: "my_project".to_string(),
            path: DbtPath::from("models/overview.md"),
            original_file_path: DbtPath::from("models/overview.md"),
            unique_id: uid.clone(),
            block_contents: "# My custom overview".to_string(),
        };

        let mut docs: BTreeMap<String, DbtDocsMacro> = BTreeMap::new();
        docs.insert(uid.clone(), user_doc);
        inject_default_overview(&mut docs);

        assert_eq!(
            docs.get(&uid)
                .expect("user overview must survive")
                .block_contents,
            "# My custom overview",
        );
        assert_eq!(
            docs.get("doc.dbt.__overview__")
                .expect("the default must still be injected alongside it")
                .block_contents,
            DEFAULT_OVERVIEW_CONTENTS,
        );
    }

    /// A microbatch model whose only upstream is a seed with `event_time`
    /// configured counts as having a valid event_time input (matching dbt-core),
    /// so no `MicrobatchModelNoEventTimeInputs` warning is raised. Seeds, like
    /// sources, store `event_time` in `deprecated_config`.
    #[test]
    fn test_has_event_time_input_resolves_seed() {
        use std::sync::Arc;

        use dbt_schemas::schemas::project::SeedConfig;
        use dbt_schemas::schemas::{CommonAttributes, DbtModel, DbtSeed, Nodes};

        use super::has_event_time_input;

        let seed_uid = "seed.test.raw_events".to_string();
        let make_seed = |event_time: Option<&str>| DbtSeed {
            __common_attr__: CommonAttributes {
                unique_id: seed_uid.clone(),
                name: "raw_events".to_string(),
                package_name: "test".to_string(),
                ..Default::default()
            },
            deprecated_config: SeedConfig {
                event_time: event_time.map(str::to_string),
                ..Default::default()
            },
            ..Default::default()
        };

        let mut model = DbtModel::default();
        model.__base_attr__.depends_on.nodes = vec![seed_uid.clone()];

        // Seed declares event_time -> valid input.
        let mut nodes = Nodes::default();
        nodes
            .seeds
            .insert(seed_uid.clone(), Arc::new(make_seed(Some("event_time"))));
        assert!(has_event_time_input(&nodes, &model));

        let mut nodes = Nodes::default();
        nodes
            .seeds
            .insert(seed_uid.clone(), Arc::new(make_seed(None)));
        assert!(!has_event_time_input(&nodes, &model));
    }

    /// A microbatch model whose only upstream is a snapshot with `event_time`
    /// configured also counts as having a valid event_time input. Snapshots, like
    /// seeds and sources, store `event_time` in `deprecated_config`.
    #[test]
    fn test_has_event_time_input_resolves_snapshot() {
        use std::sync::Arc;

        use dbt_schemas::schemas::project::SnapshotConfig;
        use dbt_schemas::schemas::{CommonAttributes, DbtModel, DbtSnapshot, Nodes};

        use super::has_event_time_input;

        let snapshot_uid = "snapshot.test.raw_events".to_string();
        let make_snapshot = |event_time: Option<&str>| DbtSnapshot {
            __common_attr__: CommonAttributes {
                unique_id: snapshot_uid.clone(),
                name: "raw_events".to_string(),
                package_name: "test".to_string(),
                ..Default::default()
            },
            deprecated_config: SnapshotConfig {
                event_time: event_time.map(str::to_string),
                ..Default::default()
            },
            ..Default::default()
        };

        let mut model = DbtModel::default();
        model.__base_attr__.depends_on.nodes = vec![snapshot_uid.clone()];

        let mut nodes = Nodes::default();
        nodes.snapshots.insert(
            snapshot_uid.clone(),
            Arc::new(make_snapshot(Some("event_time"))),
        );
        assert!(has_event_time_input(&nodes, &model));

        let mut nodes = Nodes::default();
        nodes
            .snapshots
            .insert(snapshot_uid.clone(), Arc::new(make_snapshot(None)));
        assert!(!has_event_time_input(&nodes, &model));
    }

    /// `lake_compute_can_read` is the whole of the capability question, and it is a property
    /// of the catalog type rather than of anything a project declares. Pinned
    /// exhaustively so that adding a `CatalogType` has to answer it.
    #[test]
    fn lake_compute_reads_open_catalogs_and_not_engine_owned_ones() {
        use dbt_schemas::schemas::dbt_catalogs::CatalogType;

        for readable in [
            CatalogType::Horizon,
            CatalogType::Glue,
            CatalogType::IcebergRest,
            CatalogType::Unity,
        ] {
            assert!(
                readable.lake_compute_can_read(),
                "lake compute should read {readable:?}"
            );
        }
        for unreadable in [
            CatalogType::DuckLake,
            CatalogType::LocalFilesystem,
            CatalogType::BiglakeMetastore,
            CatalogType::HiveMetastore,
        ] {
            assert!(
                !unreadable.lake_compute_can_read(),
                "lake compute does not support {unreadable:?} today"
            );
        }
    }

    #[test]
    fn lake_compute_catalog_reachability_is_resolved_here() {
        use dbt_schemas::schemas::dbt_catalogs_deprecated::DbtCatalogs;

        use super::catalog_is_lake_compute_reachable;

        fn catalogs(config: &str) -> DbtCatalogs {
            let yaml = format!(
                "catalogs:\n  - name: dbx_raw\n    type: unity\n    table_format: iceberg\n    config:\n{config}"
            );
            let value: dbt_yaml::Value = dbt_yaml::from_str(&yaml).unwrap();
            DbtCatalogs::new(value.as_mapping().unwrap().clone(), value.span().clone())
        }

        let declared = catalogs("      lakecompute:\n        catalog_database: raw\n");
        let blockless = catalogs("      duckdb:\n        endpoint: http://localhost:8181\n");

        assert!(catalog_is_lake_compute_reachable(&declared, "dbx_raw").unwrap());
        assert!(!catalog_is_lake_compute_reachable(&blockless, "dbx_raw").unwrap());
        assert!(catalog_is_lake_compute_reachable(&declared, "unknown").unwrap());
    }

    #[test]
    fn quack_views_reading_other_databases_are_warned_about() {
        use super::quack_view_cross_database_ref_warnings;
        use dbt_adapter_core::AdapterType;
        use dbt_schemas::schemas::{
            DbtModel, DbtSeed, DbtSource, Nodes, common::DbtMaterialization,
        };
        use std::sync::Arc;

        let model = |database: &str, materialized: DbtMaterialization, deps: &[&str]| {
            let mut m = DbtModel::default();
            m.__base_attr__.adapter = AdapterType::DuckDB;
            m.__base_attr__.database = database.to_string();
            m.__base_attr__.materialized = materialized;
            m.__common_attr__.name = "child".to_string();
            m.__base_attr__.depends_on.nodes = deps.iter().map(|d| d.to_string()).collect();
            Arc::new(m)
        };
        let nodes_with = |child: Arc<DbtModel>| {
            let mut nodes = Nodes::default();
            let mut local = DbtModel::default();
            local.__base_attr__.adapter = AdapterType::DuckDB;
            local.__base_attr__.database = "local".to_string();
            local.__base_attr__.materialized = DbtMaterialization::Table;
            local.__common_attr__.name = "local_orders".to_string();
            nodes
                .models
                .insert("model.t.local_orders".into(), Arc::new(local));
            let mut remote = DbtModel::default();
            remote.__base_attr__.adapter = AdapterType::DuckDB;
            remote.__base_attr__.database = "LAKE".to_string();
            remote.__base_attr__.materialized = DbtMaterialization::Table;
            remote.__common_attr__.name = "remote_orders".to_string();
            nodes
                .models
                .insert("model.t.remote_orders".into(), Arc::new(remote));
            let mut ephemeral = DbtModel::default();
            ephemeral.__base_attr__.adapter = AdapterType::DuckDB;
            ephemeral.__base_attr__.database = "local".to_string();
            ephemeral.__base_attr__.materialized = DbtMaterialization::Ephemeral;
            ephemeral.__common_attr__.name = "eph".to_string();
            ephemeral.__base_attr__.depends_on.nodes = vec!["model.t.local_orders".to_string()];
            nodes
                .models
                .insert("model.t.eph".into(), Arc::new(ephemeral));
            let mut seed = DbtSeed::default();
            seed.__base_attr__.database = "local".to_string();
            seed.__common_attr__.name = "countries".to_string();
            nodes
                .seeds
                .insert("seed.t.countries".into(), Arc::new(seed));
            let mut source = DbtSource::default();
            source.__base_attr__.database = "local".to_string();
            source.__common_attr__.name = "raw".to_string();
            nodes
                .sources
                .insert("source.t.src.raw".into(), Arc::new(source));
            nodes.models.insert("model.t.child".into(), child);
            nodes
        };
        let aliases = vec!["lake".to_string()];

        // View in Quack alias (case-insensitive) reading a model, a seed and a source in the
        // local database: one warning that names all three, and no ephemeral model.
        let nodes = nodes_with(model(
            "lake",
            DbtMaterialization::View,
            &[
                "model.t.local_orders",
                "model.t.eph",
                "seed.t.countries",
                "source.t.src.raw",
            ],
        ));
        let warnings = quack_view_cross_database_ref_warnings(&nodes, &aliases);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let message = &warnings[0].context;
        for expected in [
            "'child'",
            "'local_orders'",
            "'countries'",
            "'raw'",
            "materialized: table",
        ] {
            assert!(message.contains(expected), "{expected}: {message}");
        }
        assert!(!message.contains("'eph'"), "{message}");

        // An ephemeral upstream is inlined into the view: the local relation behind it is what the
        // view reads, and it is named in place of the ephemeral model. Reaching it twice (directly
        // and through `eph`) names it once.
        let nodes = nodes_with(model(
            "lake",
            DbtMaterialization::View,
            &["model.t.eph", "model.t.local_orders"],
        ));
        let warnings = quack_view_cross_database_ref_warnings(&nodes, &aliases);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let message = &warnings[0].context;
        assert_eq!(message.matches("'local_orders'").count(), 1, "{message}");
        assert!(!message.contains("'eph'"), "{message}");
        let nodes = nodes_with(model("lake", DbtMaterialization::View, &["model.t.eph"]));
        let warnings = quack_view_cross_database_ref_warnings(&nodes, &aliases);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].context.contains("'local_orders'"),
            "{warnings:?}"
        );

        // An ephemeral model that only reads the view's own database, or that depends on itself,
        // is not a cross-database read, and the walk ends.
        let mut nodes = nodes_with(model("lake", DbtMaterialization::View, &["model.t.eph"]));
        let mut ephemeral = DbtModel::default();
        ephemeral.__base_attr__.adapter = AdapterType::DuckDB;
        ephemeral.__base_attr__.database = "lake".to_string();
        ephemeral.__base_attr__.materialized = DbtMaterialization::Ephemeral;
        ephemeral.__common_attr__.name = "eph".to_string();
        ephemeral.__base_attr__.depends_on.nodes = vec![
            "model.t.eph".to_string(),
            "model.t.remote_orders".to_string(),
        ];
        nodes
            .models
            .insert("model.t.eph".into(), Arc::new(ephemeral));
        assert!(quack_view_cross_database_ref_warnings(&nodes, &aliases).is_empty());

        // Same Quack database (different case): nothing to warn about.
        let nodes = nodes_with(model(
            "lake",
            DbtMaterialization::View,
            &["model.t.remote_orders"],
        ));
        assert!(quack_view_cross_database_ref_warnings(&nodes, &aliases).is_empty());
        // A table can read the local database: the client builds it and sends the rows.
        let nodes = nodes_with(model(
            "lake",
            DbtMaterialization::Table,
            &["model.t.local_orders"],
        ));
        assert!(quack_view_cross_database_ref_warnings(&nodes, &aliases).is_empty());
        // A local view is unchanged.
        let nodes = nodes_with(model(
            "local",
            DbtMaterialization::View,
            &["model.t.remote_orders"],
        ));
        assert!(quack_view_cross_database_ref_warnings(&nodes, &aliases).is_empty());
        // Without a Quack attach nothing is checked.
        let nodes = nodes_with(model(
            "lake",
            DbtMaterialization::View,
            &["model.t.local_orders"],
        ));
        assert!(quack_view_cross_database_ref_warnings(&nodes, &[]).is_empty());
    }

    #[test]
    fn check_compute_platform_upstreams_bigquery_models() {
        use super::check_compute_platform_upstreams;
        use dbt_adapter_core::AdapterType;
        use dbt_schemas::schemas::{
            DbtModel, DbtTest, Nodes, common::DbtMaterialization, dbt_catalogs::DbtCatalogs,
        };
        use std::sync::Arc;
        let value: dbt_yaml::Value = dbt_yaml::from_str(
            r#"
catalogs:
  - name: bq
    type: biglake_metastore
    table_format: iceberg
    config:
      bigquery:
        external_volume: gs://example-bucket
        file_format: parquet
"#,
        )
        .unwrap();
        let catalogs = DbtCatalogs::new(value.as_mapping().unwrap().clone(), value.span().clone());
        // `as_test` is this check's own dimension: models and tests are both checked, and the
        // hint names the node kind it rejected. Which upstreams classify as reachable is
        // `DbtModel::is_bigquery_managed_iceberg_table`'s test.
        for as_test in [false, true] {
            for (catalog_name, format, materialized, language, accepted, rejected_because) in [
                (
                    None,
                    Some("iceberg"),
                    DbtMaterialization::Table,
                    Some("python"),
                    false,
                    "is not reachable through a catalog",
                ),
                (Some("bq"), None, DbtMaterialization::Table, None, true, ""),
                (
                    None,
                    Some("iceberg"),
                    DbtMaterialization::Table,
                    None,
                    true,
                    "",
                ),
                (
                    Some("bq"),
                    None,
                    DbtMaterialization::View,
                    None,
                    false,
                    "has no physical storage format",
                ),
            ] {
                let mut parent = DbtModel::default();
                parent.__base_attr__.adapter = AdapterType::Bigquery;
                parent.__common_attr__.language = language.map(str::to_string);
                parent.__model_attr__.catalog_name = catalog_name.map(str::to_string);
                parent.__model_attr__.table_format = format.map(str::to_string);
                parent.__base_attr__.materialized = materialized.clone();
                let mut nodes = Nodes::default();
                nodes
                    .models
                    .insert("model.test.parent".into(), Arc::new(parent));
                if as_test {
                    let mut child = DbtTest::default();
                    child.__base_attr__.adapter = AdapterType::LakeCompute;
                    child.__base_attr__.depends_on.nodes = vec!["model.test.parent".into()];
                    nodes
                        .tests
                        .insert("test.test.child".into(), Arc::new(child));
                } else {
                    let mut child = DbtModel::default();
                    child.__base_attr__.adapter = AdapterType::LakeCompute;
                    child.__base_attr__.depends_on.nodes = vec!["model.test.parent".into()];
                    nodes
                        .models
                        .insert("model.test.child".into(), Arc::new(child));
                }
                let result = check_compute_platform_upstreams(
                    &nodes,
                    Some(&catalogs),
                    AdapterType::Bigquery,
                );
                assert_eq!(
                    result.is_ok(),
                    accepted,
                    "as_test={as_test} {catalog_name:?} {format:?} {materialized:?}"
                );
                if let Err(error) = result {
                    assert!(
                        error.context.contains(rejected_because),
                        "{catalog_name:?} {format:?}: {}",
                        error.context
                    );
                    let unique_id = if as_test {
                        "test.test.child"
                    } else {
                        "model.test.child"
                    };
                    assert!(
                        error.context.contains(&format!(
                            "Materialize 'model.test.parent' as 'table' or 'incremental' with either 'catalog_name' set to a 'biglake_metastore' catalog whose 'bigquery' config has no 'lakehouse_catalog' or (for a SQL model only) 'table_format: iceberg' with no 'catalog_name' and a storage location (model 'storage_uri' or 'external_volume'), and make BigQuery the profile's default adapter, or run '{unique_id}' on BigQuery."
                        )),
                        "language={language:?}: {}",
                        error.context
                    );
                }
            }
        }
        // Under a non-BigQuery default adapter a BigQuery upstream is never readable: only a
        // BigQuery target attaches the project it lives in, and BigQuery built the table, so
        // nothing reaches it through the MDLS namespace. These rows pin the caller's own rule,
        // which the predicate cannot state: an unresolved `catalog_name` is not evidence of a
        // reachable table, and `table_format: iceberg` does not rescue one either.
        for (catalog_name, format) in [
            (Some("unknown"), None),
            (None, None),
            (Some("bq"), None),
            (None, Some("iceberg")),
        ] {
            let mut parent = DbtModel::default();
            parent.__base_attr__.adapter = AdapterType::Bigquery;
            parent.__base_attr__.materialized = DbtMaterialization::Table;
            parent.__model_attr__.catalog_name = catalog_name.map(str::to_string);
            parent.__model_attr__.table_format = format.map(str::to_string);
            let mut child = DbtModel::default();
            child.__base_attr__.adapter = AdapterType::LakeCompute;
            child.__base_attr__.depends_on.nodes = vec!["model.test.parent".into()];
            let mut nodes = Nodes::default();
            nodes
                .models
                .insert("model.test.parent".into(), Arc::new(parent));
            nodes
                .models
                .insert("model.test.child".into(), Arc::new(child));
            let result =
                check_compute_platform_upstreams(&nodes, Some(&catalogs), AdapterType::Snowflake);
            assert!(
                result.is_err(),
                "{catalog_name:?} {format:?}: a BigQuery upstream is unreadable under a non-BigQuery default"
            );
            let context = result.unwrap_err().context;
            assert!(
                context.contains("is not reachable through a catalog"),
                "{catalog_name:?} {format:?}: {context}"
            );
            // The CLI test that asserted this remedy end to end is gone: a fixture that
            // declares a BigLake catalog cannot make another adapter the default, since
            // the default adapter has to map that catalog.
            assert!(
                context.contains("make BigQuery the profile's default adapter"),
                "{catalog_name:?} {format:?}: {context}"
            );
        }
        for available in [None, Some(&catalogs)] {
            let mut parent = DbtModel::default();
            parent.__base_attr__.adapter = AdapterType::Bigquery;
            parent.__base_attr__.materialized = DbtMaterialization::Table;
            parent.__model_attr__.catalog_name = Some("unknown".into());
            let mut child = DbtModel::default();
            child.__base_attr__.adapter = AdapterType::LakeCompute;
            child.__base_attr__.depends_on.nodes = vec!["model.test.parent".into()];
            let mut nodes = Nodes::default();
            nodes
                .models
                .insert("model.test.parent".into(), Arc::new(parent));
            nodes
                .models
                .insert("model.test.child".into(), Arc::new(child));
            assert!(
                check_compute_platform_upstreams(&nodes, available, AdapterType::Bigquery).is_err()
            );
        }
    }

    #[test]
    fn check_compute_platform_upstreams_accepts_a_lakecompute_snapshot() {
        use super::check_compute_platform_upstreams;
        use dbt_adapter_core::AdapterType;
        use dbt_schemas::schemas::{DbtModel, DbtSnapshot, Nodes};
        use std::sync::Arc;

        for (snapshot_adapter, accepted) in [
            (AdapterType::LakeCompute, true),
            (AdapterType::Snowflake, false),
        ] {
            let mut parent = DbtSnapshot::default();
            parent.__base_attr__.adapter = snapshot_adapter;
            let mut child = DbtModel::default();
            child.__base_attr__.adapter = AdapterType::LakeCompute;
            child.__base_attr__.depends_on.nodes = vec!["snapshot.test.parent".into()];
            let mut nodes = Nodes::default();
            nodes
                .snapshots
                .insert("snapshot.test.parent".into(), Arc::new(parent));
            nodes
                .models
                .insert("model.test.child".into(), Arc::new(child));
            let result = check_compute_platform_upstreams(&nodes, None, AdapterType::LakeCompute);
            assert_eq!(result.is_ok(), accepted, "{snapshot_adapter:?}");
        }
    }

    /// WS1 rule 5: an `adapter: lake_compute` model requires each of its model upstreams to
    /// be reachable through a catalog; a plain warehouse-native upstream is
    /// rejected, while catalog-backed / Iceberg / lake compute upstreams pass.
    #[test]
    fn test_check_compute_platform_upstreams() {
        use std::sync::Arc;

        use dbt_adapter_core::AdapterType;
        use dbt_schemas::schemas::CommonAttributes;
        use dbt_schemas::schemas::{DbtModel, Nodes};

        use super::check_compute_platform_upstreams;

        // Build a model with the given placement and upstream config knobs.
        let make_model = |uid: &str,
                          adapter: AdapterType,
                          catalog_name: Option<&str>,
                          table_format: Option<&str>,
                          upstreams: &[&str]| {
            let mut model = DbtModel {
                __common_attr__: CommonAttributes {
                    unique_id: uid.to_string(),
                    name: uid.rsplit('.').next().unwrap_or(uid).to_string(),
                    package_name: "test".to_string(),
                    ..Default::default()
                },
                ..Default::default()
            };
            model.__base_attr__.adapter = adapter;
            model.__model_attr__.catalog_name = catalog_name.map(str::to_string);
            model.__model_attr__.table_format = table_format.map(str::to_string);
            model.__base_attr__.depends_on.nodes =
                upstreams.iter().map(|s| (*s).to_string()).collect();
            model
        };

        let consumer_uid = "model.test.consumer";
        let upstream_uid = "model.test.upstream";

        // Helper: run the check with a `dbt` consumer reading `upstream`.
        let run = |upstream: DbtModel| {
            let consumer = make_model(
                consumer_uid,
                AdapterType::LakeCompute,
                Some("horizon"),
                None,
                &[upstream_uid],
            );
            let mut nodes = Nodes::default();
            nodes
                .models
                .insert(consumer_uid.to_string(), Arc::new(consumer));
            nodes
                .models
                .insert(upstream_uid.to_string(), Arc::new(upstream));
            check_compute_platform_upstreams(&nodes, None, AdapterType::Snowflake)
        };

        // Catalog-backed / Iceberg / dbt upstreams are reachable.
        assert!(
            run(make_model(
                upstream_uid,
                AdapterType::Snowflake,
                Some("horizon"),
                None,
                &[]
            ))
            .is_ok()
        );
        assert!(
            run(make_model(
                upstream_uid,
                AdapterType::Snowflake,
                None,
                Some("iceberg"),
                &[]
            ))
            .is_ok()
        );
        assert!(
            run(make_model(
                upstream_uid,
                AdapterType::LakeCompute,
                Some("horizon"),
                None,
                &[]
            ))
            .is_ok()
        );

        // A plain warehouse-native upstream is rejected.
        assert!(
            run(make_model(
                upstream_uid,
                AdapterType::Snowflake,
                None,
                None,
                &[]
            ))
            .is_err()
        );

        // A `default` consumer is unconstrained even with a warehouse-native upstream.
        let consumer = make_model(
            consumer_uid,
            AdapterType::Snowflake,
            None,
            None,
            &[upstream_uid],
        );
        let upstream = make_model(upstream_uid, AdapterType::Snowflake, None, None, &[]);
        let mut nodes = Nodes::default();
        nodes
            .models
            .insert(consumer_uid.to_string(), Arc::new(consumer));
        nodes
            .models
            .insert(upstream_uid.to_string(), Arc::new(upstream));
        assert!(check_compute_platform_upstreams(&nodes, None, AdapterType::Snowflake).is_ok());

        // A `source.*` upstream is skipped (validated elsewhere), so no error even
        // though it is not present in `nodes.models`.
        let consumer = make_model(
            consumer_uid,
            AdapterType::LakeCompute,
            Some("horizon"),
            None,
            &["source.test.raw"],
        );
        let mut nodes = Nodes::default();
        nodes
            .models
            .insert(consumer_uid.to_string(), Arc::new(consumer));
        assert!(check_compute_platform_upstreams(&nodes, None, AdapterType::Snowflake).is_ok());
    }

    /// A Databricks upstream that lands as managed Delta (see
    /// `databricks_lands_delta`) is reachable without a named catalog, but
    /// only when `catalogs.yml` declares a Unity entry for its database.
    #[test]
    fn test_check_compute_platform_upstreams_delta_upstream() {
        use std::sync::Arc;

        use dbt_adapter_core::AdapterType;
        use dbt_adapter_core::AdapterType::{Databricks, Snowflake};
        use dbt_schemas::schemas::CommonAttributes;
        use dbt_schemas::schemas::common::DbtMaterialization;
        use dbt_schemas::schemas::common::DbtMaterialization::{
            Incremental, MaterializedView, MetricView, Table, View,
        };
        use dbt_schemas::schemas::dbt_catalogs_deprecated::DbtCatalogs;
        use dbt_schemas::schemas::nodes::{AdapterAttr, DatabricksAttr};
        use dbt_schemas::schemas::{DbtModel, Nodes};

        use super::check_compute_platform_upstreams;

        let make_model = |uid: &str,
                          adapter: AdapterType,
                          materialized: DbtMaterialization,
                          table_format: Option<&str>,
                          file_format: Option<&str>|
         -> DbtModel {
            let mut model = DbtModel {
                __common_attr__: CommonAttributes {
                    unique_id: uid.to_string(),
                    name: uid.rsplit('.').next().unwrap_or(uid).to_string(),
                    package_name: "test".to_string(),
                    ..Default::default()
                },
                ..Default::default()
            };
            model.__base_attr__.adapter = adapter;
            model.__base_attr__.materialized = materialized;
            model.__base_attr__.database = "quack_demo".to_string();
            model.__model_attr__.table_format = table_format.map(str::to_string);
            // Parsing under a Databricks default adapter resolves Databricks attrs.
            model.__adapter_attr__ =
                AdapterAttr::default().with_databricks_attr(Some(Arc::new(DatabricksAttr {
                    file_format: file_format.map(str::to_string),
                    ..Default::default()
                })));
            model
        };

        let consumer_uid = "model.test.consumer";
        let upstream_uid = "model.test.upstream";

        fn attach_catalogs(catalog_database: &str, with_lakecompute_block: bool) -> DbtCatalogs {
            // A valid config block that is not a lakecompute attach, so the
            // no-block case exercises the attach rejection and not a
            // catalogs.yml schema error.
            let block = if with_lakecompute_block {
                format!(
                    "\n      lakecompute:\n        catalog_database: {catalog_database}\n        region: us-east-1"
                )
            } else {
                "\n      databricks:\n        file_format: parquet".to_string()
            };
            let yaml = format!(
                "catalogs:\n  - name: attach_cat\n    type: unity\n    table_format: iceberg\n    config:{block}\n"
            );
            let value: dbt_yaml::Value = dbt_yaml::from_str(&yaml).unwrap();
            DbtCatalogs::new(value.as_mapping().unwrap().clone(), value.span().clone())
        }

        let run_with = |upstream: DbtModel, catalogs: Option<&DbtCatalogs>| {
            let mut consumer =
                make_model(consumer_uid, AdapterType::LakeCompute, Table, None, None);
            consumer.__model_attr__.catalog_name = Some("horizon".to_string());
            consumer.__base_attr__.depends_on.nodes = vec![upstream_uid.to_string()];
            let mut nodes = Nodes::default();
            nodes
                .models
                .insert(consumer_uid.to_string(), Arc::new(consumer));
            nodes
                .models
                .insert(upstream_uid.to_string(), Arc::new(upstream));
            check_compute_platform_upstreams(&nodes, catalogs, Snowflake)
        };

        let declared = attach_catalogs("quack_demo", true);
        let run = |upstream: DbtModel| run_with(upstream, Some(&declared));

        for (adapter, materialized, table_format, file_format, reachable) in [
            (Databricks, Table, None, None, true),
            (Databricks, Table, Some("default"), None, true),
            (Databricks, Table, None, Some("DELTA"), true),
            (Databricks, Incremental, None, None, true),
            // `TableFormat::parse` rejects 'delta' at materialization time.
            (Databricks, Table, Some("delta"), None, false),
            (Snowflake, Table, Some("delta"), None, false),
            (Snowflake, Table, Some("default"), None, false),
            (Databricks, Table, None, Some("parquet"), false),
            (Databricks, View, None, None, false),
            (Databricks, MetricView, None, None, false),
            (Databricks, MaterializedView, None, None, false),
        ] {
            assert_eq!(
                run(make_model(
                    upstream_uid,
                    adapter,
                    materialized.clone(),
                    table_format,
                    file_format
                ))
                .is_ok(),
                reachable,
                "{adapter:?} {materialized:?} table_format={table_format:?} file_format={file_format:?}"
            );
        }

        // An `adapter: databricks` override under a non-Databricks default
        // adapter leaves Databricks attrs unresolved.
        let mut unresolved = make_model(upstream_uid, Databricks, Table, None, None);
        unresolved.__adapter_attr__ = AdapterAttr::default();
        assert!(run(unresolved).is_err());

        // The Delta hint is a separate sentence appended only for Databricks
        // upstreams, so Snowflake errors keep the original generic advice.
        let databricks_err = run(make_model(
            upstream_uid,
            Databricks,
            Table,
            None,
            Some("parquet"),
        ))
        .unwrap_err()
        .to_string();
        assert!(
            databricks_err.contains("Databricks 'table' or 'incremental' model"),
            "missing Delta hint: {databricks_err}"
        );
        let snowflake_err = run(make_model(upstream_uid, Snowflake, Table, None, None))
            .unwrap_err()
            .to_string();
        assert!(
            !snowflake_err.contains("Databricks"),
            "unexpected Databricks hint: {snowflake_err}"
        );

        // Without catalogs (no `catalogs.yml`, or `use_catalogs_v2` off) there
        // is no Unity entry for Lake Compute to attach, so the upstream is
        // unreachable.
        assert!(
            run_with(
                make_model(upstream_uid, Databricks, Table, None, None),
                None
            )
            .is_err()
        );

        // The Unity entry must have a `lakecompute` block whose
        // `catalog_database` names the upstream's database.
        let attachable = |catalog_database: &str, with_block: bool| {
            run_with(
                make_model(upstream_uid, Databricks, Table, None, None),
                Some(&attach_catalogs(catalog_database, with_block)),
            )
        };
        assert!(attachable("quack_demo", true).is_ok());
        // Runtime attach selection is case-insensitive on both names.
        assert!(attachable("QUACK_DEMO", true).is_ok());
        assert!(attachable("other_catalog", true).is_err());
        assert!(attachable("quack_demo", false).is_err());
        // The no-block rejection is the attach gate, not a catalogs.yml
        // schema error; pin the message so the fixture can't regress into
        // failing for the wrong reason.
        let no_attach_err = attachable("quack_demo", false).unwrap_err().to_string();
        assert!(
            no_attach_err.contains("not reachable through a catalog"),
            "unexpected rejection: {no_attach_err}"
        );
    }

    #[test]
    fn lake_compute_unity_upstreams_require_a_lakecompute_declaration() {
        use std::sync::Arc;

        use dbt_adapter_core::AdapterType;
        use dbt_schemas::schemas::dbt_catalogs_deprecated::DbtCatalogs;
        use dbt_schemas::schemas::{CommonAttributes, DbtModel, DbtSeed, DbtSource, Nodes};

        use super::check_compute_platform_upstreams;

        fn catalogs(with_lakecompute: bool) -> DbtCatalogs {
            let block = if with_lakecompute {
                "\n      lakecompute:\n        catalog_database: raw\n        region: us-east-1"
            } else {
                "\n      databricks:\n        file_format: parquet"
            };
            let yaml = format!(
                "catalogs:\n  - name: dbx_raw\n    type: unity\n    table_format: iceberg\n    config:{block}\n"
            );
            let value: dbt_yaml::Value = dbt_yaml::from_str(&yaml).unwrap();
            DbtCatalogs::new(value.as_mapping().unwrap().clone(), value.span().clone())
        }

        fn lake_compute_consumer(upstream_id: &str) -> DbtModel {
            let mut model = DbtModel {
                __common_attr__: CommonAttributes {
                    unique_id: "model.test.consumer".to_string(),
                    name: "consumer".to_string(),
                    package_name: "test".to_string(),
                    ..Default::default()
                },
                ..Default::default()
            };
            model.__base_attr__.adapter = AdapterType::LakeCompute;
            model.__base_attr__.depends_on.nodes = vec![upstream_id.to_string()];
            model
        }

        fn model_upstream() -> DbtModel {
            let mut model = DbtModel {
                __common_attr__: CommonAttributes {
                    unique_id: "model.test.upstream".to_string(),
                    name: "upstream".to_string(),
                    package_name: "test".to_string(),
                    ..Default::default()
                },
                ..Default::default()
            };
            model.__base_attr__.adapter = AdapterType::Snowflake;
            model.__model_attr__.catalog_name = Some("dbx_raw".to_string());
            model
        }

        let mut model_nodes = Nodes::default();
        model_nodes.models.insert(
            "model.test.consumer".to_string(),
            Arc::new(lake_compute_consumer("model.test.upstream")),
        );
        model_nodes.models.insert(
            "model.test.upstream".to_string(),
            Arc::new(model_upstream()),
        );
        let blockless = catalogs(false);
        assert!(
            check_compute_platform_upstreams(
                &model_nodes,
                Some(&blockless),
                AdapterType::Snowflake
            )
            .is_err()
        );
        let declared = catalogs(true);
        assert!(
            check_compute_platform_upstreams(&model_nodes, Some(&declared), AdapterType::Snowflake)
                .is_ok()
        );

        let mut seed = DbtSeed {
            __common_attr__: CommonAttributes {
                unique_id: "seed.test.raw".to_string(),
                name: "raw".to_string(),
                package_name: "test".to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        seed.__base_attr__.adapter = AdapterType::Snowflake;
        seed.__seed_attr__.catalog_name = Some("dbx_raw".to_string());
        let mut seed_nodes = Nodes::default();
        seed_nodes.models.insert(
            "model.test.consumer".to_string(),
            Arc::new(lake_compute_consumer("seed.test.raw")),
        );
        seed_nodes
            .seeds
            .insert("seed.test.raw".to_string(), Arc::new(seed));
        assert!(
            check_compute_platform_upstreams(&seed_nodes, Some(&blockless), AdapterType::Snowflake)
                .is_err()
        );
        assert!(
            check_compute_platform_upstreams(&seed_nodes, Some(&declared), AdapterType::Snowflake)
                .is_ok()
        );

        let mut source = DbtSource::default();
        source.__common_attr__.unique_id = "source.test.raw".to_string();
        source.__source_attr__.catalog_name = Some("dbx_raw".to_string());
        let mut source_nodes = Nodes::default();
        source_nodes.models.insert(
            "model.test.consumer".to_string(),
            Arc::new(lake_compute_consumer("source.test.raw")),
        );
        source_nodes
            .sources
            .insert("source.test.raw".to_string(), Arc::new(source));
        let error = check_compute_platform_upstreams(
            &source_nodes,
            Some(&blockless),
            AdapterType::Snowflake,
        )
        .unwrap_err();
        assert!(error.to_string().contains("source"));
        assert!(error.to_string().contains("catalog declaration"));
        assert!(
            check_compute_platform_upstreams(
                &source_nodes,
                Some(&declared),
                AdapterType::Snowflake
            )
            .is_ok()
        );
    }

    /// WS1 rule 5 for a `view`/`ephemeral` upstream: `catalog_name` and
    /// `table_format` are both silently ignored by every adapter's view
    /// materialization, so a `view` upstream must be rejected even when it
    /// declares `table_format: iceberg` -- the config value is never actually
    /// honored, so trusting it (as a plain `lands_in_iceberg`-style check
    /// would) lets a guaranteed-to-fail model through parse/compile and only
    /// fails at Lakecompute execution time, deep in an adapter-specific error.
    #[test]
    fn test_check_compute_platform_upstreams_view_ignores_table_format() {
        use std::sync::Arc;

        use dbt_adapter_core::AdapterType;
        use dbt_schemas::schemas::CommonAttributes;
        use dbt_schemas::schemas::common::DbtMaterialization;
        use dbt_schemas::schemas::{DbtModel, Nodes};

        use super::check_compute_platform_upstreams;

        let consumer_uid = "model.test.consumer";
        let upstream_uid = "model.test.upstream";

        let make_model = |uid: &str,
                          adapter: AdapterType,
                          materialized: DbtMaterialization,
                          table_format: Option<&str>,
                          upstreams: &[&str]| {
            let mut model = DbtModel {
                __common_attr__: CommonAttributes {
                    unique_id: uid.to_string(),
                    name: uid.rsplit('.').next().unwrap_or(uid).to_string(),
                    package_name: "test".to_string(),
                    ..Default::default()
                },
                ..Default::default()
            };
            model.__base_attr__.adapter = adapter;
            model.__base_attr__.materialized = materialized;
            model.__model_attr__.table_format = table_format.map(str::to_string);
            model.__base_attr__.depends_on.nodes =
                upstreams.iter().map(|s| (*s).to_string()).collect();
            model
        };

        let run = |upstream: DbtModel| {
            let consumer = make_model(
                consumer_uid,
                AdapterType::LakeCompute,
                DbtMaterialization::Table,
                None,
                &[upstream_uid],
            );
            let mut nodes = Nodes::default();
            nodes
                .models
                .insert(consumer_uid.to_string(), Arc::new(consumer));
            nodes
                .models
                .insert(upstream_uid.to_string(), Arc::new(upstream));
            check_compute_platform_upstreams(&nodes, None, AdapterType::Snowflake)
        };

        // A `view` upstream declaring `table_format: iceberg` is still
        // rejected -- Snowflake's `view.sql` never consults `table_format`,
        // so the config is a no-op and the model never actually lands in
        // Iceberg. The error should name the real fix (change `materialized`),
        // not repeat advice to set config that is already set.
        let err = run(make_model(
            upstream_uid,
            AdapterType::Snowflake,
            DbtMaterialization::View,
            Some("iceberg"),
            &[],
        ))
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("materializes as 'view'"),
            "expected the view-specific error, got: {msg}"
        );

        // Same for `ephemeral`, which has no physical relation at all.
        assert!(
            run(make_model(
                upstream_uid,
                AdapterType::Snowflake,
                DbtMaterialization::Ephemeral,
                Some("iceberg"),
                &[],
            ))
            .is_err()
        );

        // Sanity check: the same upstream materialized as `table` (still with
        // `table_format: iceberg`) is accepted -- confirms the rejection above
        // is specific to `view`/`ephemeral`, not to the table_format value.
        assert!(
            run(make_model(
                upstream_uid,
                AdapterType::Snowflake,
                DbtMaterialization::Table,
                Some("iceberg"),
                &[],
            ))
            .is_ok()
        );
    }

    /// WS1 rule 5 for a seed upstream: a seed lives in `nodes.seeds`, not
    /// `nodes.models`, so it needs its own lookup branch in
    /// `check_compute_platform_upstreams` -- otherwise every seed upstream
    /// looks unreachable regardless of where it's actually placed.
    #[test]
    fn test_check_compute_platform_upstreams_seed() {
        use std::sync::Arc;

        use dbt_adapter_core::AdapterType;
        use dbt_schemas::schemas::{CommonAttributes, DbtModel, DbtSeed, Nodes};

        use super::check_compute_platform_upstreams;

        let consumer_uid = "model.test.consumer";
        let seed_uid = "seed.test.raw_customers";

        let make_consumer = |upstream: &str| {
            let mut model = DbtModel {
                __common_attr__: CommonAttributes {
                    unique_id: consumer_uid.to_string(),
                    name: "consumer".to_string(),
                    package_name: "test".to_string(),
                    ..Default::default()
                },
                ..Default::default()
            };
            model.__base_attr__.adapter = AdapterType::LakeCompute;
            model.__base_attr__.depends_on.nodes = vec![upstream.to_string()];
            model
        };

        let make_seed = |adapter: AdapterType, catalog_name: Option<&str>| {
            let mut seed = DbtSeed {
                __common_attr__: CommonAttributes {
                    unique_id: seed_uid.to_string(),
                    name: "raw_customers".to_string(),
                    package_name: "test".to_string(),
                    ..Default::default()
                },
                ..Default::default()
            };
            seed.__base_attr__.adapter = adapter;
            seed.__seed_attr__.catalog_name = catalog_name.map(str::to_string);
            seed
        };

        // A seed placed on `lake_compute` itself is a reachable upstream.
        let mut nodes = Nodes::default();
        nodes
            .models
            .insert(consumer_uid.to_string(), Arc::new(make_consumer(seed_uid)));
        nodes.seeds.insert(
            seed_uid.to_string(),
            Arc::new(make_seed(AdapterType::LakeCompute, None)),
        );
        assert!(check_compute_platform_upstreams(&nodes, None, AdapterType::Snowflake).is_ok());

        // A plain warehouse-native seed (no `lake_compute`, no `catalog_name`) is
        // rejected, same as a plain warehouse-native model would be.
        let mut nodes = Nodes::default();
        nodes
            .models
            .insert(consumer_uid.to_string(), Arc::new(make_consumer(seed_uid)));
        nodes.seeds.insert(
            seed_uid.to_string(),
            Arc::new(make_seed(AdapterType::Snowflake, None)),
        );
        assert!(check_compute_platform_upstreams(&nodes, None, AdapterType::Snowflake).is_err());
    }

    mod linked_dependencies {
        use std::sync::Arc;

        use dbt_common::CodeLocationWithFile;
        use dbt_schemas::schemas::{CommonAttributes, DbtModel, Nodes};

        use crate::resolve::resolvable_node::LinkedDependency;
        use crate::resolver::add_linked_dependencies;

        /// Models `model.p.a` and `model.p.b`, which depend on nothing.
        fn nodes() -> Nodes {
            let mut nodes = Nodes::default();
            for unique_id in ["model.p.a", "model.p.b"] {
                let model = DbtModel {
                    __common_attr__: CommonAttributes {
                        unique_id: unique_id.to_string(),
                        ..Default::default()
                    },
                    ..Default::default()
                };
                nodes.models.insert(unique_id.to_string(), Arc::new(model));
            }
            nodes
        }

        fn dependency(node: &str, depends_on: &str) -> LinkedDependency {
            LinkedDependency {
                node: node.to_string(),
                depends_on: depends_on.to_string(),
                location: CodeLocationWithFile::default(),
            }
        }

        #[test]
        fn a_linked_dependency_is_added_once() {
            let mut nodes = nodes();
            add_linked_dependencies(
                &mut nodes,
                vec![
                    dependency("model.p.a", "model.p.b"),
                    dependency("model.p.a", "model.p.b"),
                ],
            );
            // A node that is not resolved again is linked again by the next resolve.
            add_linked_dependencies(&mut nodes, vec![dependency("model.p.a", "model.p.b")]);

            let depends_on = &nodes.models["model.p.a"].__base_attr__.depends_on;
            assert_eq!(depends_on.nodes, ["model.p.b"]);
            assert_eq!(depends_on.nodes_with_ref_location.len(), 1);
            assert!(
                nodes.models["model.p.b"]
                    .__base_attr__
                    .depends_on
                    .nodes
                    .is_empty()
            );
        }

        #[test]
        fn a_dependency_on_itself_or_on_no_node_is_not_added() {
            let mut nodes = nodes();
            add_linked_dependencies(
                &mut nodes,
                vec![
                    dependency("model.p.a", "model.p.a"),
                    dependency("model.p.a", "model.p.gone"),
                    dependency("model.p.gone", "model.p.b"),
                ],
            );
            for model in nodes.models.values() {
                assert!(model.__base_attr__.depends_on.nodes.is_empty());
            }
        }
    }
}
