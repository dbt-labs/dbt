use crate::args::ResolveArgs;
use crate::dbt_project_config::{
    ProjectConfigResolver, RootProjectConfigs, disallow_plus_prefix_from_flags, init_project_config,
};
use crate::resolve::resolvable_node::{ResolvableNode, ResolveCtx};
use crate::resolve::resolve_utils::build_unrendered_config;
use crate::resolve::resolve_utils::extract_config_map;
use crate::utils::{
    extract_resource_config_from_raw_project, get_node_fqn, get_original_file_path, get_unique_id,
};
use async_trait::async_trait;
use dbt_adapter_core::AdapterType;
use dbt_common::io_args::{StaticAnalysisKind, StaticAnalysisOffReason};
use dbt_common::path::DbtPath;
use dbt_common::tracing::dbt_emit::emit_error_log_from_fs_error;
use dbt_common::{ErrorCode, FsError, FsResult, fs_err};
use dbt_jinja_utils::jinja_environment::JinjaEnv;
use dbt_jinja_utils::serde::{JinjaDiagnostics, into_typed_with_jinja_deferred};
use dbt_jinja_utils::utils::dependency_package_name_from_ctx;
use dbt_schemas::schemas::common::{DbtChecksum, NodeDependsOn};
use dbt_schemas::schemas::project::MetricConfig;
use dbt_schemas::schemas::properties::metrics_properties::{MetricType, PercentileType};
use dbt_schemas::schemas::properties::{MetricsProperties, ModelProperties};
use dbt_schemas::schemas::{CommonAttributes, NodeBaseAttributes};
use dbt_schemas::state::DbtPackage;
use minijinja::value::Value as MinijinjaValue;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use super::properties_index::PropertiesEntry;
use super::validate_metrics::{validate_metric, validate_metric_required_fields};

use dbt_schemas::schemas::manifest::metric::{
    DbtMetric, DbtMetricAttr, MeasureAggregationParameters, MetricAggregationParameters,
    MetricTypeParams, NonAdditiveDimension,
};
use minijinja::constants::CURRENT_PATH;

type ResolveMetricsResult = FsResult<(
    HashMap<String, Arc<DbtMetric>>,
    HashMap<String, Arc<DbtMetric>>,
)>;

/// How a package's metrics resolve.
pub(crate) struct Metrics;

#[async_trait]
impl ResolvableNode for Metrics {
    fn properties_keys(&self) -> &'static [&'static str] {
        &["metrics"]
    }

    async fn resolve(&self, ctx: &mut ResolveCtx<'_>) -> FsResult<()> {
        // A package on the legacy semantic layer YAML resolves none.
        if ctx.semantic_layer_spec_is_legacy {
            return Ok(());
        }
        let (metrics, disabled_metrics) = resolve_metrics(
            ctx.adapter_type,
            ctx.arg,
            ctx.package,
            ctx.dbt_state.root_package(),
            ctx.root_project_configs,
            &ctx.model_properties,
            &ctx.properties.take_entries("metrics"),
            &ctx.typed_models_properties,
            ctx.package_name,
            &ctx.jinja_env,
            &ctx.base_ctx,
            ctx.semantic_models_disabled_by_root,
        )
        .await?;
        ctx.nodes.metrics.extend(metrics);
        ctx.disabled_nodes.metrics.extend(disabled_metrics);
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn resolve_metrics(
    adapter_type: AdapterType,
    arg: &ResolveArgs,
    package: &DbtPackage,
    root_package: &DbtPackage,
    root_project_configs: &RootProjectConfigs,
    minimal_model_properties: &BTreeMap<String, PropertiesEntry>,
    minimal_metric_properties: &BTreeMap<String, PropertiesEntry>,
    typed_models_properties: &BTreeMap<String, ModelProperties>,
    package_name: &str,
    env: &JinjaEnv,
    base_ctx: &BTreeMap<String, MinijinjaValue>,
    semantic_models_disabled_by_root: bool,
) -> ResolveMetricsResult {
    let mut metrics: HashMap<String, Arc<DbtMetric>> = HashMap::new();
    let mut disabled_metrics: HashMap<String, Arc<DbtMetric>> = HashMap::new();
    let mut seen_metric_names = HashSet::new();

    let dependency_package_name = dependency_package_name_from_ctx(env, base_ctx);
    let raw_local_project_config = extract_resource_config_from_raw_project(
        &package.raw_project_yml,
        "metrics",
        adapter_type,
    )?;
    let raw_root_project_cfg = if dependency_package_name.is_some() {
        Some(extract_resource_config_from_raw_project(
            &root_package.raw_project_yml,
            "metrics",
            adapter_type,
        )?)
    } else {
        None
    };
    let disallow_plus_prefix =
        disallow_plus_prefix_from_flags(root_package.dbt_project.flags.as_ref());

    let (nested_metrics, nested_disabled_metrics) = resolve_nested_model_metrics(
        adapter_type,
        arg,
        package,
        root_project_configs,
        minimal_model_properties,
        typed_models_properties,
        package_name,
        env,
        base_ctx,
        &mut seen_metric_names,
        &raw_local_project_config,
        raw_root_project_cfg.as_ref(),
        disallow_plus_prefix,
        semantic_models_disabled_by_root,
    )?;
    metrics.extend(nested_metrics);
    disabled_metrics.extend(nested_disabled_metrics);

    let (top_level_metrics, top_level_disabled_metrics) = resolve_top_level_metrics(
        adapter_type,
        arg,
        package,
        root_project_configs,
        minimal_metric_properties,
        package_name,
        env,
        base_ctx,
        &mut seen_metric_names,
        &raw_local_project_config,
        raw_root_project_cfg.as_ref(),
        disallow_plus_prefix,
        semantic_models_disabled_by_root,
    )?;
    metrics.extend(top_level_metrics);
    disabled_metrics.extend(top_level_disabled_metrics);

    Ok((metrics, disabled_metrics))
}

/// The legacy semantic layer spec nests a metric's inputs under `type_params`. The
/// current spec ignores that key, so the metric would resolve without its inputs.
fn legacy_type_params_error(raw_metric: &dbt_yaml::Value, name: &str) -> Option<Box<FsError>> {
    let (type_params_key, _) = raw_metric
        .as_mapping()?
        .iter()
        .find(|(k, _)| k.as_str() == Some("type_params"))?;
    Some(fs_err!(
        code => ErrorCode::DbtYamlValidationError,
        loc => type_params_key.span().clone(),
        "Metric '{name}' uses `type_params`, which belongs to the legacy semantic layer spec. \
         Set its fields directly on the metric. \
         dbt-autofix (https://github.com/dbt-labs/dbt-autofix) can migrate it."
    ))
}

/// Validates a metric and records its name, rejecting a duplicate. An enabled
/// metric is also held to the current spec: no legacy `type_params`, no unknown
/// keys and the fields its type needs. Disabled metrics skip that because a
/// package on the legacy spec can be kept with its nodes disabled.
fn check_metric(
    raw_metric: &dbt_yaml::Value,
    metric_props: &MetricsProperties,
    enabled: bool,
    diagnostics: JinjaDiagnostics,
    dependency_package_name: Option<&str>,
    package_name: &str,
    seen_metric_names: &mut HashSet<String>,
) -> FsResult<()> {
    let with_location = |e: Box<FsError>| Box::new(e.with_location(raw_metric.span().clone()));
    validate_metric(metric_props).map_err(with_location)?;
    let name = &metric_props.name;
    if enabled {
        // The user can't edit a dependency's metrics, so name the way to skip them. Disabling
        // the semantic models also disables the saved queries that read these metrics.
        let with_skip_hint = |mut e: Box<FsError>| {
            if let Some(dependency) = dependency_package_name {
                e.context.push_str(&format!(
                    " To skip it, disable the package's semantic models in your root project's \
                     dbt_project.yml, which also disables its metrics and saved queries: \
                     `semantic-models: {{{dependency}: {{+enabled: false}}}}`."
                ));
            }
            e
        };
        if let Some(e) = legacy_type_params_error(raw_metric, name) {
            return Err(with_skip_hint(e));
        }
        diagnostics.emit(dependency_package_name);
        validate_metric_required_fields(metric_props)
            .map_err(with_location)
            .map_err(with_skip_hint)?;
    }
    if !seen_metric_names.insert(name.clone()) {
        return Err(fs_err!(
            code => ErrorCode::DbtYamlValidationError,
            loc => raw_metric.span().clone(),
            "Duplicate metric name '{name}' found in package '{package_name}'"
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn resolve_nested_model_metrics(
    adapter_type: AdapterType,
    arg: &ResolveArgs,
    package: &DbtPackage,
    root_project_configs: &RootProjectConfigs,
    minimal_model_properties: &BTreeMap<String, PropertiesEntry>,
    typed_models_properties: &BTreeMap<String, ModelProperties>,
    package_name: &str,
    env: &JinjaEnv,
    base_ctx: &BTreeMap<String, MinijinjaValue>,
    seen_metric_names: &mut HashSet<String>,
    raw_local_project_config: &crate::utils::RawProjectConfig,
    raw_root_project_cfg: Option<&crate::utils::RawProjectConfig>,
    disallow_plus_prefix: bool,
    semantic_models_disabled_by_root: bool,
) -> ResolveMetricsResult {
    let mut metrics = HashMap::new();
    let mut disabled_metrics = HashMap::new();

    if minimal_model_properties.is_empty() {
        return Ok((metrics, disabled_metrics));
    }

    // TODO: what is the difference between 'package_name' and 'dependency_package_name'?
    let dependency_package_name = dependency_package_name_from_ctx(env, base_ctx);
    let config_resolver = ProjectConfigResolver::build(
        root_project_configs.metrics.clone(),
        dependency_package_name.is_some(),
        || {
            init_project_config(
                &package.dbt_project.metrics,
                (),
                dependency_package_name,
                disallow_plus_prefix,
                adapter_type,
            )
        },
        adapter_type,
    )?;

    for (model_name, model_props) in typed_models_properties.iter() {
        if model_props.metrics.is_none() {
            continue;
        }

        let mpe = minimal_model_properties
            .get(model_name)
            .expect("ModelPropertiesEntry guaranteed to exist for model");

        // For versioned models, `typed_models_properties` contains one entry per
        // version plus a canonical entry keyed by `mpe.name` pointing at the
        // latest version. Process only the canonical entry to avoid emitting
        // duplicate-metric-name errors for a single YAML declaration.
        if mpe.version_info.is_some() && model_name != &mpe.name {
            continue;
        }

        let mut semantic_model_name = model_props.name.clone();
        if let Some(semantic_model) = &model_props.semantic_model
            && let Some(name) = &semantic_model.name
        {
            semantic_model_name = name.clone();
        }
        let semantic_model_unique_id =
            get_unique_id(&semantic_model_name, package_name, None, "semantic_model");

        // Type each metric from the raw YAML: the model pass drops `metrics`
        // before it reports unknown keys, so they are reported here. No
        // `CURRENT_PATH`: the model pass already rendered these values with it,
        // and a second render with it repeats warnings such as a missing `doc()`.
        if let Some(raw_metrics) = mpe
            .schema_value
            .get("metrics")
            .and_then(|v| v.as_sequence())
        {
            for raw_metric in raw_metrics {
                let (metric_props, diagnostics): (MetricsProperties, _) =
                    into_typed_with_jinja_deferred(raw_metric.clone(), false, env, base_ctx, &[])?;
                let metric_name = metric_props.name.clone();

                let metric_fqn = get_node_fqn(
                    package_name,
                    mpe.relative_path.clone(),
                    vec![metric_name.to_owned()],
                    &package.dbt_project.all_source_paths(),
                );

                // Get combined config from project config and metric config
                let mut metric_config = config_resolver
                    .resolve_with_properties(&metric_fqn, metric_props.config.as_ref());
                // A metric reads its semantic model, so it can't resolve without it.
                metric_config.enabled &= !semantic_models_disabled_by_root;

                if let Err(e) = check_metric(
                    raw_metric,
                    &metric_props,
                    metric_config.enabled,
                    diagnostics,
                    dependency_package_name,
                    package_name,
                    seen_metric_names,
                ) {
                    emit_error_log_from_fs_error(*e);
                    continue;
                }

                let metric_unique_id = get_unique_id(&metric_name, package_name, None, "metric");

                let mut type_params: MetricTypeParams = metric_props.clone().into();
                type_params.metric_aggregation_params =
                    model_metrics_props_to_metric_aggregation_params(
                        &semantic_model_name,
                        model_props,
                        &metric_props,
                    );

                let raw_properties_yml_config = extract_config_map(raw_metric);

                let unrendered_config = build_unrendered_config(
                    &metric_fqn,
                    raw_local_project_config,
                    raw_root_project_cfg,
                    raw_properties_yml_config.as_ref(),
                    None,
                    false,
                    adapter_type,
                )?;

                let dbt_metric = DbtMetric {
                    __common_attr__: CommonAttributes {
                        name: metric_name.clone(),
                        package_name: package_name.to_string(),
                        path: DbtPath::from(&mpe.relative_path),
                        original_file_path: get_original_file_path(
                            &package.package_root_path,
                            &arg.io.in_dir,
                            &mpe.relative_path,
                        ),
                        name_span: dbt_common::Span::from_serde_span(
                            mpe.name_span.clone(),
                            mpe.relative_path.clone(),
                        ),
                        patch_path: Some(DbtPath::from(&mpe.relative_path)),
                        unique_id: metric_unique_id.clone(),
                        fqn: metric_fqn.clone(),
                        description: metric_props.description.clone(),
                        checksum: DbtChecksum::default(),
                        raw_code: None,
                        language: None,
                        tags: metric_config
                            .tags
                            .inner()
                            .clone()
                            .map(Into::into)
                            .unwrap_or_default(),
                        classifiers: Default::default(),
                        meta: metric_config.meta.clone().unwrap_or_default(),
                    },
                    __base_attr__: NodeBaseAttributes {
                        // Not executed against a warehouse; records the target it parsed under.
                        adapter: adapter_type,
                        // This node type has no `+propagate` config; nothing is published.
                        propagate: Vec::new(),
                        effective_propagation_target: None,
                        database: "".to_string(),
                        schema: "".to_string(),
                        alias: "".to_string(),
                        relation_name: None,
                        quoting: Default::default(),
                        materialized: Default::default(),
                        static_analysis: StaticAnalysisKind::Off.into(),
                        static_analysis_off_reason: Some(
                            StaticAnalysisOffReason::UnableToFetchSchema,
                        ),
                        compute: None,
                        enabled: true,
                        extended_model: false,
                        has_cross_project_ref: false,
                        has_deferred_ref: false,
                        persist_docs: None,
                        columns: Default::default(),
                        refs: vec![],
                        sources: vec![],
                        functions: vec![],
                        metrics: vec![],
                        depends_on: NodeDependsOn {
                            macros: vec![],
                            nodes: vec![semantic_model_unique_id.clone()],
                            nodes_with_ref_location: vec![],
                        },
                        quoting_ignore_case: false,
                        unrendered_config: Default::default(),
                    },
                    __metric_attr__: DbtMetricAttr {
                        unrendered_config,
                        group: metric_config.group.clone(),
                        created_at: chrono::Utc::now().timestamp() as f64,
                        metadata: None,
                        // fall back to metric_name matches core
                        label: Some(
                            metric_props
                                .label
                                .clone()
                                .unwrap_or_else(|| metric_name.clone()),
                        ),
                        metric_type: metric_props.type_.clone().unwrap_or_default(),
                        type_params,
                        filter: metric_props.filter.0.clone().map(|f| vec![f].into()),
                        time_granularity: metric_props.time_granularity.clone(),
                        metrics: vec![], // always empty, hydrated in type_params.metrics
                    },
                    deprecated_config: MetricConfig {
                        enabled: Some(metric_config.enabled),
                        tags: metric_config.tags.clone(),
                        meta: metric_config.meta.clone(),
                        group: metric_config.group.clone(),
                    },
                    __other__: BTreeMap::new(),
                };

                // Check if metric is enabled (following exposures pattern)
                if metric_config.enabled {
                    metrics.insert(metric_unique_id, Arc::new(dbt_metric));
                } else {
                    disabled_metrics.insert(metric_unique_id, Arc::new(dbt_metric));
                }
            }
        }
    }

    Ok((metrics, disabled_metrics))
}

#[allow(clippy::too_many_arguments)]
pub fn resolve_top_level_metrics(
    adapter_type: AdapterType,
    arg: &ResolveArgs,
    package: &DbtPackage,
    root_project_configs: &RootProjectConfigs,
    minimal_metric_properties: &BTreeMap<String, PropertiesEntry>,
    package_name: &str,
    env: &JinjaEnv,
    base_ctx: &BTreeMap<String, MinijinjaValue>,
    seen_metric_names: &mut HashSet<String>,
    raw_local_project_config: &crate::utils::RawProjectConfig,
    raw_root_project_cfg: Option<&crate::utils::RawProjectConfig>,
    disallow_plus_prefix: bool,
    semantic_models_disabled_by_root: bool,
) -> ResolveMetricsResult {
    let mut metrics = HashMap::new();
    let mut disabled_metrics = HashMap::new();

    if minimal_metric_properties.is_empty() {
        return Ok((metrics, disabled_metrics));
    }

    let dependency_package_name = dependency_package_name_from_ctx(env, base_ctx);
    let config_resolver = ProjectConfigResolver::build(
        root_project_configs.metrics.clone(),
        dependency_package_name.is_some(),
        || {
            init_project_config(
                &package.dbt_project.metrics,
                (),
                dependency_package_name,
                disallow_plus_prefix,
                adapter_type,
            )
        },
        adapter_type,
    )?;

    for (metric_name, mpe) in minimal_metric_properties.iter() {
        if mpe.schema_value.is_null() {
            continue;
        }

        let raw_properties_yml_config = extract_config_map(&mpe.schema_value);

        let mut metric_ctx = base_ctx.clone();
        metric_ctx.insert(
            CURRENT_PATH.to_string(),
            MinijinjaValue::from(mpe.relative_path.to_string_lossy().to_string()),
        );

        // Parse the metric properties from YAML
        let (metric_props, diagnostics) = into_typed_with_jinja_deferred::<MetricsProperties, _>(
            mpe.schema_value.clone(),
            false,
            env,
            &metric_ctx,
            &[],
        )?;

        let metric_fqn = get_node_fqn(
            package_name,
            mpe.relative_path.clone(),
            vec![metric_name.to_owned()],
            &package.dbt_project.all_source_paths(),
        );

        // Get combined config from project config and metric config
        let mut metric_metric_config =
            config_resolver.resolve_with_properties(&metric_fqn, metric_props.config.as_ref());
        // A metric reads its semantic model, so it can't resolve without it.
        metric_metric_config.enabled &= !semantic_models_disabled_by_root;

        let metric_name = metric_props.name.clone();

        if let Err(e) = check_metric(
            &mpe.schema_value,
            &metric_props,
            metric_metric_config.enabled,
            diagnostics,
            dependency_package_name,
            package_name,
            seen_metric_names,
        ) {
            emit_error_log_from_fs_error(*e);
            continue;
        }

        let metric_unique_id = get_unique_id(&metric_name, package_name, None, "metric");
        let metric_fqn = get_node_fqn(
            package_name,
            mpe.relative_path.clone(),
            vec![metric_name.to_owned()],
            &package.dbt_project.all_source_paths(),
        );

        let type_params: MetricTypeParams = metric_props.clone().into();
        let metric_type: MetricType = metric_props.type_.clone().unwrap_or_default();

        // in contrast to model nested metrics depending on the underlying semantic model
        // top-level metrics depend on other metrics from other semantic models
        let names_of_nodes_depends_on: Vec<String> = match &metric_type {
            MetricType::Ratio => {
                let maybe_numerator = type_params.numerator.clone();
                let maybe_denominator = type_params.denominator.clone();
                if let Some(numerator) = maybe_numerator
                    && let Some(denominator) = maybe_denominator
                {
                    vec![numerator.name, denominator.name]
                } else {
                    vec![]
                }
            }
            MetricType::Derived => {
                let mut metric_names: Vec<String> = type_params
                    .metrics
                    .clone()
                    .unwrap_or_default()
                    .iter()
                    .map(|metric| metric.name.clone())
                    .collect();
                metric_names.dedup();
                metric_names
            }
            MetricType::Cumulative => {
                let maybe_cumulative_metric = type_params
                    .cumulative_type_params
                    .clone()
                    .unwrap_or_default()
                    .metric;

                if let Some(metric) = maybe_cumulative_metric {
                    vec![metric.name]
                } else {
                    vec![]
                }
            }
            MetricType::Conversion => {
                if type_params.conversion_type_params.is_none() {
                    vec![]
                } else {
                    let conversion_type_params = type_params
                        .conversion_type_params
                        .clone()
                        .expect("conversion_type_params must exist for conversion metric");
                    let base_metric_name =
                        conversion_type_params.base_metric.unwrap_or_default().name;
                    let conversion_metric_name = conversion_type_params
                        .conversion_metric
                        .unwrap_or_default()
                        .name;

                    if base_metric_name.is_empty() || conversion_metric_name.is_empty() {
                        vec![]
                    } else {
                        vec![base_metric_name, conversion_metric_name]
                    }
                }
            }
            _ => vec![],
        };

        let unique_ids_of_nodes_depends_on: Vec<String> = names_of_nodes_depends_on
            .iter()
            .map(|name| get_unique_id(name, package_name, None, "metric"))
            .collect();

        let depends_on = NodeDependsOn {
            macros: vec![],
            nodes: unique_ids_of_nodes_depends_on,
            nodes_with_ref_location: vec![],
        };

        let unrendered_config = build_unrendered_config(
            &metric_fqn,
            raw_local_project_config,
            raw_root_project_cfg,
            raw_properties_yml_config.as_ref(),
            None,
            false,
            adapter_type,
        )?;

        let dbt_metric = DbtMetric {
            __common_attr__: CommonAttributes {
                name: metric_name.clone(),
                package_name: package_name.to_string(),
                path: DbtPath::from(&mpe.relative_path),
                original_file_path: get_original_file_path(
                    &package.package_root_path,
                    &arg.io.in_dir,
                    &mpe.relative_path,
                ),
                name_span: dbt_common::Span::from_serde_span(
                    mpe.name_span.clone(),
                    mpe.relative_path.clone(),
                ),
                patch_path: Some(DbtPath::from(&mpe.relative_path)),
                unique_id: metric_unique_id.clone(),
                fqn: metric_fqn.clone(),
                description: metric_props.description.clone(),
                checksum: DbtChecksum::default(),
                raw_code: None,
                language: None,
                tags: metric_metric_config
                    .tags
                    .inner()
                    .clone()
                    .map(Into::into)
                    .unwrap_or_default(),
                classifiers: Default::default(),
                meta: metric_metric_config.meta.clone().unwrap_or_default(),
            },
            __base_attr__: NodeBaseAttributes {
                // Not executed against a warehouse; records the target it parsed under.
                adapter: adapter_type,
                // This node type has no `+propagate` config; nothing is published.
                propagate: Vec::new(),
                effective_propagation_target: None,
                database: "".to_string(),
                schema: "".to_string(),
                alias: "".to_string(),
                relation_name: None,
                quoting: Default::default(),
                materialized: Default::default(),
                static_analysis: StaticAnalysisKind::Off.into(),
                static_analysis_off_reason: Some(StaticAnalysisOffReason::UnableToFetchSchema),
                compute: None,
                enabled: true,
                extended_model: false,
                has_cross_project_ref: false,
                has_deferred_ref: false,
                persist_docs: None,
                columns: Default::default(),
                refs: vec![],
                sources: vec![],
                functions: vec![],
                metrics: vec![],
                depends_on,
                quoting_ignore_case: false,
                unrendered_config: Default::default(),
            },
            __metric_attr__: DbtMetricAttr {
                unrendered_config,
                group: metric_metric_config.group.clone(),
                created_at: chrono::Utc::now().timestamp() as f64,
                metadata: None,
                // fall back to metric_name matches core
                label: Some(
                    metric_props
                        .label
                        .clone()
                        .unwrap_or_else(|| metric_name.clone()),
                ),
                metric_type,
                type_params,
                filter: metric_props.filter.0.clone().map(|f| vec![f].into()),
                time_granularity: metric_props.time_granularity.clone(),
                metrics: vec![],
            },
            deprecated_config: MetricConfig {
                enabled: Some(metric_metric_config.enabled),
                tags: metric_metric_config.tags.clone(),
                meta: metric_metric_config.meta.clone(),
                group: metric_metric_config.group.clone(),
            },
            __other__: BTreeMap::new(),
        };

        // Check if metric is enabled (following exposures pattern)
        if metric_metric_config.enabled {
            metrics.insert(metric_unique_id, Arc::new(dbt_metric));
        } else {
            disabled_metrics.insert(metric_unique_id, Arc::new(dbt_metric));
        }
    }

    Ok((metrics, disabled_metrics))
}

pub fn model_metrics_props_to_metric_aggregation_params(
    semantic_model: &str,
    model: &ModelProperties,
    metric: &MetricsProperties,
) -> Option<MetricAggregationParameters> {
    let agg_params = if let Some(percentile) = metric.percentile {
        let use_discrete_percentile =
            matches!(metric.percentile_type, Some(PercentileType::Discrete));
        let use_approximate_percentile =
            matches!(metric.percentile_type, Some(PercentileType::Continuous));
        Some(MeasureAggregationParameters {
            percentile: Some(percentile),
            use_discrete_percentile: Some(use_discrete_percentile),
            use_approximate_percentile: Some(use_approximate_percentile),
        })
    } else {
        Some(MeasureAggregationParameters {
            percentile: None,
            use_discrete_percentile: Some(false),
            use_approximate_percentile: Some(false),
        })
    };

    let mut agg_time_dimension = metric.agg_time_dimension.clone();
    if agg_time_dimension.is_none() {
        agg_time_dimension = model.agg_time_dimension.clone();
    }

    metric.agg.clone().map(|agg| MetricAggregationParameters {
        semantic_model: semantic_model.to_string(),
        agg: Some(agg),
        agg_params,
        agg_time_dimension,
        non_additive_dimension: metric
            .non_additive_dimension
            .clone()
            .map(NonAdditiveDimension::from),
        expr: metric.expr.clone().map(String::from),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbt_schemas::schemas::properties::metrics_properties::{AggregationType, PercentileType};

    fn base_metric(agg: Option<AggregationType>) -> MetricsProperties {
        MetricsProperties {
            name: "test_metric".to_string(),
            agg,
            ..Default::default()
        }
    }

    fn base_model() -> ModelProperties {
        ModelProperties {
            name: "test_model".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn test_agg_params_defaults_when_no_percentile() {
        let metric = base_metric(Some(AggregationType::Sum));
        let result = model_metrics_props_to_metric_aggregation_params("sm", &base_model(), &metric);
        let agg_params = result.unwrap().agg_params.unwrap();
        assert_eq!(agg_params.percentile, None);
        assert_eq!(agg_params.use_discrete_percentile, Some(false));
        assert_eq!(agg_params.use_approximate_percentile, Some(false));
    }

    #[test]
    fn test_agg_params_with_unspecified_percentile_type() {
        let metric = MetricsProperties {
            percentile: Some(0.95),
            ..base_metric(Some(AggregationType::Percentile))
        };
        let result = model_metrics_props_to_metric_aggregation_params("sm", &base_model(), &metric);
        let agg_params = result.unwrap().agg_params.unwrap();
        assert_eq!(agg_params.percentile, Some(0.95));
        assert_eq!(agg_params.use_discrete_percentile, Some(false));
        assert_eq!(agg_params.use_approximate_percentile, Some(false));
    }

    #[test]
    fn test_agg_params_with_discrete_percentile() {
        let metric = MetricsProperties {
            percentile: Some(0.5),
            percentile_type: Some(PercentileType::Discrete),
            ..base_metric(Some(AggregationType::Percentile))
        };
        let result = model_metrics_props_to_metric_aggregation_params("sm", &base_model(), &metric);
        let agg_params = result.unwrap().agg_params.unwrap();
        assert_eq!(agg_params.use_discrete_percentile, Some(true));
        assert_eq!(agg_params.use_approximate_percentile, Some(false));
    }

    #[test]
    fn test_agg_params_with_continuous_percentile() {
        let metric = MetricsProperties {
            percentile: Some(0.5),
            percentile_type: Some(PercentileType::Continuous),
            ..base_metric(Some(AggregationType::Percentile))
        };
        let result = model_metrics_props_to_metric_aggregation_params("sm", &base_model(), &metric);
        let agg_params = result.unwrap().agg_params.unwrap();
        assert_eq!(agg_params.use_discrete_percentile, Some(false));
        assert_eq!(agg_params.use_approximate_percentile, Some(true));
    }

    #[test]
    fn test_returns_none_when_no_agg() {
        let metric = base_metric(None);
        let result = model_metrics_props_to_metric_aggregation_params("sm", &base_model(), &metric);
        assert!(result.is_none());
    }
}
