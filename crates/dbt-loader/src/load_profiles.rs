use dbt_adapter::{enforce_adapter_gating, experimental_adapters_allowed};
use dbt_common::tracing::dbt_emit::{emit_info_progress_message, emit_warn_log_message};
use dbt_telemetry::ProgressMessage;

use dbt_common::stdfs::canonicalize;
use dbt_common::warn_error_options::WarnErrorOptions;
use dbt_common::{ErrorCode, FsResult, err, fs_err};

use dbt_yaml::{Span, Spanned};

use dbt_adapter_core::AdapterType;
use dbt_jinja_utils::register_base_functions;
use dbt_profile::{
    ProfileEnvironment, ProfileError, ResolvedProfile, explicit_target, find_profiles_path,
    load_profiles_document, resolve_document_with_env, resolve_target,
};
use dbt_schemas::schemas::profiles::{DbConfig, canonicalize_bigquery_region_alias};
use dbt_schemas::schemas::serde::yaml_to_fs_error;
use dbt_schemas::state::{ProfileAdapter, ProfileConnection};
use dbt_schemas_core::dbt_cloud::{DbtCloudConfig, ResolvedCloudConfig};

use indexmap::IndexMap;
use pathdiff::diff_paths;
use std::path::{Path, PathBuf};

use dbt_schemas::schemas::project::DbtProjectSimplified;
use dbt_schemas::state::DbtProfile;

use dirs::home_dir;

use crate::args::LoadArgs;
use crate::managed_profile::{
    MANAGED_LOGIN_HINT, MANAGED_TARGET_TYPE, ManagedProfile, ManagedProfileError,
    ManagedProfileRequest, ManagedProfileResolver, ManagedProfileResult,
};

pub fn load_profiles(
    arg: &LoadArgs,
    raw_dbt_project: &DbtProjectSimplified,
) -> FsResult<DbtProfile> {
    let profile = get_profile_with_span(arg.profile.as_ref(), raw_dbt_project.profile.clone())?;

    // Locate profiles.yml via dbt-profile's standard search order:
    // --profiles-dir (exclusive) > CWD > ~/.dbt/
    let profile_path = find_profiles_path(arg.profiles_dir.as_deref())
        .map_err(|e| fs_err!(ErrorCode::InvalidConfig, "{}", e))?;
    let relative_profile_path = announce_profiles_file(arg, &profile_path)?;

    let penv = profile_environment(arg);
    let doc = load_profiles_document(&profile_path).map_err(|e| map_profile_error(e, &profile))?;
    if let Some((target_name, _)) = managed_target_block(arg, &penv, profile.as_str(), &doc) {
        return err!(
            ErrorCode::InvalidConfig,
            "Target '{}' has `type: managed`, whose connection config comes from dbt \
             platform. This command does not support managed targets.",
            target_name
        );
    }
    let resolved = resolve_profile_document(arg, &penv, &profile, &profile_path, doc)?;

    build_dbt_profile(arg, profile, resolved, relative_profile_path, false)
}

/// Like [`load_profiles`], but `resolver` supplies the connection config when
/// the target's `type:` is `managed` or there is no `profiles.yml`.
pub async fn load_profiles_with_managed_resolver(
    arg: &LoadArgs,
    raw_dbt_project: &DbtProjectSimplified,
    dbt_cloud_yml: Option<&DbtCloudConfig>,
    resolver: &dyn ManagedProfileResolver,
) -> FsResult<DbtProfile> {
    let cloud_config =
        dbt_cloud_config::resolve_cloud_config(dbt_cloud_yml, raw_dbt_project.dbt_cloud.as_ref());
    load_with_located_profiles(
        arg,
        raw_dbt_project,
        cloud_config.as_ref(),
        resolver,
        find_profiles_path(arg.profiles_dir.as_deref()),
    )
    .await
}

/// [`load_profiles_with_managed_resolver`] given the resolved cloud config and
/// the outcome of the `profiles.yml` lookup, so tests don't depend on the
/// ambient environment or `~/.dbt/`.
async fn load_with_located_profiles(
    arg: &LoadArgs,
    raw_dbt_project: &DbtProjectSimplified,
    cloud_config: Option<&ResolvedCloudConfig>,
    resolver: &dyn ManagedProfileResolver,
    located: Result<PathBuf, ProfileError>,
) -> FsResult<DbtProfile> {
    let profile = get_profile_with_span(arg.profile.as_ref(), raw_dbt_project.profile.clone())?;
    let profile_name = profile.clone().into_inner();
    let penv = profile_environment(arg);

    let profile_path = match located {
        Ok(path) => path,
        Err(
            not_found @ ProfileError::NotFound {
                explicit_profiles_dir: false,
                ..
            },
        ) => {
            // Without a linked project, this stays the ordinary error, with no
            // auth or network.
            let fetched = if resolver.is_available() {
                fetch_managed(resolver, cloud_config).await
            } else {
                Ok(None)
            };
            let managed = match fetched {
                Ok(Some(managed)) => managed,
                Ok(None) => return err!(ErrorCode::InvalidConfig, "{}", not_found),
                Err(ManagedProfileError::LoginRequired) => {
                    return err!(
                        ErrorCode::InvalidConfig,
                        "{}\n{}",
                        not_found,
                        MANAGED_LOGIN_HINT
                    );
                }
                Err(ManagedProfileError::Other(e)) => {
                    return err!(
                        e.code,
                        "{}\nNor could connection config be resolved without one: {}",
                        not_found,
                        e.message()
                    );
                }
            };
            // dbt platform returns only the development target, so another
            // target would run under its name with development credentials.
            if let Some(target) = explicit_target(arg.target.as_deref(), &penv)
                && target != managed.target_name
            {
                return err!(
                    ErrorCode::InvalidArgument,
                    "Target '{}' is not available without a profiles.yml: dbt platform \
                     provides only the development target '{}'. To use another target, add a \
                     profiles.yml with a regular (not `type: managed`) target for it.",
                    target,
                    managed.target_name
                );
            }
            emit_info_progress_message(ProgressMessage::new_from_action_and_target(
                "Loading".to_string(),
                "development profile from dbt platform".to_string(),
            ));
            let doc =
                synthesize_profiles_document(&profile_name, &managed.target_name, managed.config);
            let resolved = resolve_profile_document(
                arg,
                &penv,
                &profile,
                &PathBuf::from("profiles.yml"),
                doc,
            )?;
            return build_dbt_profile(arg, profile, resolved, PathBuf::from("profiles.yml"), true);
        }
        Err(e) => return Err(fs_err!(ErrorCode::InvalidConfig, "{}", e)),
    };
    let relative_profile_path = announce_profiles_file(arg, &profile_path)?;

    let mut doc =
        load_profiles_document(&profile_path).map_err(|e| map_profile_error(e, &profile))?;
    let mut use_remote_credentials = false;
    if let Some((target_name, local)) = managed_target_block(arg, &penv, &profile_name, &doc) {
        let managed = resolve_managed(resolver, cloud_config, &target_name).await?;
        let merged = merge_managed_block(managed.config, &local);
        set_target_block(&mut doc, &profile_name, &target_name, merged);
        use_remote_credentials = true;
    }
    let resolved = resolve_profile_document(arg, &penv, &profile, &profile_path, doc)?;

    build_dbt_profile(
        arg,
        profile,
        resolved,
        relative_profile_path,
        use_remote_credentials,
    )
}

fn profile_environment(arg: &LoadArgs) -> ProfileEnvironment {
    // Resolve the profile using dbt-profile's Jinja environment, plus the same base
    // functions as full dbt Jinja (`tojson`, `fromjson`, etc.) so profiles.yml matches dbt-core.
    let mut penv = ProfileEnvironment::new(arg.vars.clone());
    register_base_functions(&mut penv.env, WarnErrorOptions::default());
    penv
}

fn announce_profiles_file(arg: &LoadArgs, profile_path: &Path) -> FsResult<PathBuf> {
    let abs_profile_path = canonicalize(profile_path)?;
    let abs_in_dir = canonicalize(&arg.io.in_dir)?;
    let relative_profile_path = diff_paths(&abs_profile_path, &abs_in_dir).ok_or_else(|| {
        fs_err!(
            ErrorCode::IoError,
            "Failed to get relative path from profiles.yml to project directory"
        )
    })?;

    let show_path = if let Some(home_dir) = home_dir() {
        let home_dir = home_dir.join(".dbt");
        if abs_profile_path.starts_with(home_dir) {
            PathBuf::from("~/.dbt/profiles.yml")
        } else {
            relative_profile_path.clone()
        }
    } else {
        relative_profile_path.clone()
    };

    emit_info_progress_message(ProgressMessage::new_from_action_and_target(
        "Loading".to_string(),
        show_path.display().to_string(),
    ));
    Ok(relative_profile_path)
}

fn map_profile_error(e: ProfileError, profile: &Spanned<String>) -> Box<dbt_common::FsError> {
    match e {
        ProfileError::Yaml { source, path } => yaml_to_fs_error(source, Some(&path)),
        ProfileError::ProfileMissing { .. } => fs_err!(
            code => ErrorCode::IoError,
            loc => profile.span().clone(),
            "Profile '{}' not found in profiles.yml",
            profile.as_str()
        ),
        _ => fs_err!(ErrorCode::InvalidConfig, "{}", e),
    }
}

fn resolve_profile_document(
    arg: &LoadArgs,
    penv: &ProfileEnvironment,
    profile: &Spanned<String>,
    profile_path: &Path,
    doc: dbt_yaml::Value,
) -> FsResult<ResolvedProfile> {
    resolve_document_with_env(
        penv,
        doc,
        profile_path,
        profile.as_str(),
        arg.target.as_deref(),
    )
    .map_err(|e| map_profile_error(e, profile))
}

/// The selected target's block and name when its raw `type:` is `managed`.
/// Checked before Jinja rendering.
fn managed_target_block(
    arg: &LoadArgs,
    penv: &ProfileEnvironment,
    profile_name: &str,
    doc: &dbt_yaml::Value,
) -> Option<(String, dbt_yaml::Mapping)> {
    let profile_val = doc.get(profile_name)?;
    let target_name = resolve_target(arg.target.as_deref(), profile_val, penv).ok()?;
    let block = profile_val
        .get("outputs")?
        .get(&target_name)?
        .as_mapping()?;
    (block.get("type").and_then(|t| t.as_str()) == Some(MANAGED_TARGET_TYPE))
        .then(|| (target_name, block.clone()))
}

/// Overlay the local block's keys (except `type`) on the resolved config.
///
/// Overrides of connection settings such as `warehouse` or `role` don't reach a
/// remote-credentials connection, which dbt platform configures.
fn merge_managed_block(
    mut resolved: dbt_yaml::Mapping,
    local: &dbt_yaml::Mapping,
) -> dbt_yaml::Mapping {
    for (key, value) in local.iter() {
        if key.as_str() == Some("type") {
            continue;
        }
        resolved.insert(key.clone(), value.clone());
    }
    resolved
}

fn set_target_block(
    doc: &mut dbt_yaml::Value,
    profile_name: &str,
    target_name: &str,
    block: dbt_yaml::Mapping,
) {
    if let Some(slot) = doc
        .get_mut(profile_name)
        .and_then(|p| p.get_mut("outputs"))
        .and_then(|o| o.get_mut(target_name))
    {
        *slot = dbt_yaml::Value::Mapping(block, Span::default());
    }
}

fn synthesize_profiles_document(
    profile_name: &str,
    target_name: &str,
    config: dbt_yaml::Mapping,
) -> dbt_yaml::Value {
    let mut outputs = dbt_yaml::Mapping::new();
    outputs.insert(
        target_name.into(),
        dbt_yaml::Value::Mapping(config, Span::default()),
    );
    let mut profile = dbt_yaml::Mapping::new();
    profile.insert("target".into(), target_name.into());
    profile.insert(
        "outputs".into(),
        dbt_yaml::Value::Mapping(outputs, Span::default()),
    );
    let mut doc = dbt_yaml::Mapping::new();
    doc.insert(
        profile_name.into(),
        dbt_yaml::Value::Mapping(profile, Span::default()),
    );
    dbt_yaml::Value::Mapping(doc, Span::default())
}

async fn resolve_managed(
    resolver: &dyn ManagedProfileResolver,
    cloud_config: Option<&ResolvedCloudConfig>,
    target_name: &str,
) -> FsResult<ManagedProfile> {
    if !resolver.is_available() {
        return err!(
            ErrorCode::InvalidConfig,
            "Target '{}' has `type: managed`. `type: managed` targets are not supported in \
             this build.",
            target_name
        );
    }
    match fetch_managed(resolver, cloud_config).await {
        Ok(Some(managed)) => Ok(managed),
        Ok(None) => err!(
            ErrorCode::InvalidConfig,
            "Cannot resolve connection config for a `type: managed` target without a dbt \
             platform project id. Set DBT_CLOUD_PROJECT_ID, or add `project-id` under \
             `dbt-cloud:` in dbt_project.yml."
        ),
        Err(ManagedProfileError::LoginRequired) => err!(
            ErrorCode::InvalidConfig,
            "Cannot resolve connection config for the `type: managed` target '{}'. {}",
            target_name,
            MANAGED_LOGIN_HINT
        ),
        Err(ManagedProfileError::Other(e)) => Err(e),
    }
}

/// Builds the request from the linked dbt platform project and calls the
/// resolver. `Ok(None)` means the project isn't linked.
async fn fetch_managed(
    resolver: &dyn ManagedProfileResolver,
    cloud_config: Option<&ResolvedCloudConfig>,
) -> ManagedProfileResult<Option<ManagedProfile>> {
    match managed_request(cloud_config)? {
        Some(request) => resolver.resolve(request).await.map(Some),
        None => Ok(None),
    }
}

/// The dbt platform project (and account, when set), or `None` when the project
/// isn't linked.
fn managed_request(
    cloud_config: Option<&ResolvedCloudConfig>,
) -> FsResult<Option<ManagedProfileRequest>> {
    let Some(project_id) = cloud_config.and_then(|c| c.project_id.as_deref()) else {
        return Ok(None);
    };
    let project_id = project_id.trim().parse::<i64>().map_err(|_| {
        fs_err!(
            ErrorCode::InvalidConfig,
            "dbt platform project id '{}' is not an integer",
            project_id
        )
    })?;
    Ok(Some(ManagedProfileRequest {
        project_id,
        account_id: cloud_config.and_then(|c| c.account_id.clone()),
    }))
}

fn build_dbt_profile(
    arg: &LoadArgs,
    profile: Spanned<String>,
    resolved: ResolvedProfile,
    relative_profile_path: PathBuf,
    use_remote_credentials: bool,
) -> FsResult<DbtProfile> {
    let defer_to_target = profile_defer_to_target(&resolved.credentials);
    let allow_clones = target_allow_clones(&resolved.credentials);

    // Convert the rendered credentials mapping into a typed DbConfig. Cloned
    // rather than moved because the non-default adapters are read from
    // `resolved` further down.
    let mut credentials = resolved.credentials.clone();
    canonicalize_bigquery_region_alias(&mut credentials);
    rewrite_fabricspark_alias(&mut credentials);
    let credentials_value = dbt_yaml::Value::Mapping(credentials, Span::default());
    let db_config: DbConfig = dbt_yaml::from_value(credentials_value).map_err(|e| {
        fs_err!(
            ErrorCode::InvalidConfig,
            "Failed to parse profiles.yml: {}",
            e
        )
    })?;

    let allow_experimental_adapters = experimental_adapters_allowed();
    enforce_adapter_gating(db_config.adapter_type(), allow_experimental_adapters)?;

    // Parse and gate every connection of every adapter, so a misconfigured or
    // ungated one fails at load rather than at first use. `dbt-profile` carries the
    // adapter key as a string -- it has no `AdapterType` -- so this is also where
    // an unknown key is caught, by `DbConfig` deserialization failing on the `type:`
    // it injected.
    let mut adapters: IndexMap<AdapterType, ProfileAdapter> = IndexMap::new();
    for adapter in &resolved.adapters {
        let mut connections: Vec<ProfileConnection> = Vec::with_capacity(adapter.connections.len());
        for connection in &adapter.connections {
            // The default connection of the default adapter is already parsed as
            // `db_config`; reuse it so the two cannot drift.
            let config = if connection.is_default {
                db_config.clone()
            } else {
                let mut credentials = connection.credentials.clone();
                canonicalize_bigquery_region_alias(&mut credentials);
                rewrite_fabricspark_alias(&mut credentials);
                let value = dbt_yaml::Value::Mapping(credentials, Span::default());
                let config: DbConfig = dbt_yaml::from_value(value).map_err(|e| {
                    fs_err!(
                        ErrorCode::InvalidConfig,
                        "Failed to parse connection '{}' of adapter '{}' in profiles.yml: {}",
                        connection.name,
                        adapter.adapter_type,
                        e
                    )
                })?;
                enforce_adapter_gating(config.adapter_type(), allow_experimental_adapters)?;
                warn_on_ignored_threads(
                    &connection.credentials,
                    &adapter.adapter_type,
                    connection.named.then_some(connection.name.as_str()),
                    &resolved.target_name,
                );
                config
            };
            connections.push(ProfileConnection {
                name: connection.name.clone(),
                config,
            });
        }

        let adapter_type = connections[adapter.default_connection]
            .config
            .adapter_type();
        if adapter.has_unreachable_connections() {
            emit_warn_log_message(
                ErrorCode::InvalidConfig,
                format!(
                    "target '{}' declares {} connections for adapter '{}'; only '{}' is used. \
                     Selecting a connection is not supported yet, so the others are ignored.",
                    resolved.target_name,
                    adapter.connections.len(),
                    adapter.adapter_type,
                    connections[adapter.default_connection].name,
                ),
            );
        }

        // One entry per adapter type. The parser keys by the map key, so duplicates
        // are impossible; this asserts that rather than silently overwriting.
        if adapters.contains_key(&adapter_type) {
            return err!(
                ErrorCode::InvalidConfig,
                "target '{}' declares adapter '{}' more than once",
                resolved.target_name,
                adapter.adapter_type
            );
        }
        adapters.insert(
            adapter_type,
            ProfileAdapter {
                connections,
                default_connection: adapter.default_connection,
                // A secondary adapter (e.g. `lakecompute:`) keeps its own auth.
                use_remote_credentials: use_remote_credentials
                    && adapter_type == db_config.adapter_type(),
            },
        );
    }
    let default_adapter = db_config.adapter_type();
    inherit_lake_compute_connection_fields(&mut adapters, &db_config);

    if db_config.has_removed_execute_field() {
        emit_warn_log_message(
            ErrorCode::DeprecatedOption,
            "The `execute:` field in profiles.yml is no longer supported and will be ignored. \
             Use the `--compute inline|sidecar|service|remote` CLI flag instead. \
             Please remove `execute:` from your profile.",
        );
    }

    let (database, schema) = db_config.profile_database_and_schema();

    Ok(DbtProfile {
        database,
        schema,
        profile: profile.into_inner(),
        target: resolved.target_name,
        defer_to_target,
        allow_clones,
        adapters,
        default_adapter,
        relative_profile_path,
        threads: arg.threads,
    })
}

/// `type: fabricspark` (the v1 dbt-fabricspark adapter's profile type) is an
/// alias for the "fabric" platform flavor of the spark adapter: rewrite it to
/// `type: spark` before typed parsing.
fn rewrite_fabricspark_alias(credentials: &mut dbt_yaml::Mapping) {
    let is_fabricspark = matches!(
        credentials.get("type"),
        Some(dbt_yaml::Value::String(t, _)) if t == "fabricspark"
    );
    if !is_fabricspark {
        return;
    }
    if let Some(adapter_type) = credentials.get_mut("type") {
        *adapter_type = dbt_yaml::Value::String("spark".to_string(), Span::default());
    }
}

/// The lake compute connection takes an unset `database`/`schema` from the default
/// connection (fs#13653); a no-op when lake compute is itself the default.
fn inherit_lake_compute_connection_fields(
    adapters: &mut IndexMap<AdapterType, ProfileAdapter>,
    default: &DbConfig,
) {
    let Some(DbConfig::LakeCompute(lake_compute)) = adapters
        .get_mut(&AdapterType::LakeCompute)
        .map(ProfileAdapter::config_mut)
    else {
        return;
    };
    if lake_compute.database.is_none() {
        lake_compute.database = default.get_database().cloned();
    }
    if lake_compute.schema.is_none() {
        lake_compute.schema = default.get_schema().cloned();
    }
}

fn profile_defer_to_target(credentials: &dbt_yaml::Mapping) -> Option<String> {
    match credentials.get("defer_to_target") {
        Some(dbt_yaml::Value::String(target, _)) if !target.is_empty() => Some(target.clone()),
        _ => None,
    }
}

/// Reads the active target's `allow_clones` setting straight from its
/// `outputs.<target>` block in profiles.yml, ahead of typed `DbConfig` parsing.
fn target_allow_clones(credentials: &dbt_yaml::Mapping) -> bool {
    match credentials
        .get("allow_clones")
        .or_else(|| credentials.get("run_cache_allow_clones"))
    {
        Some(dbt_yaml::Value::Bool(allow_clones, _)) => *allow_clones,
        Some(dbt_yaml::Value::String(value, _)) => {
            matches!(value.to_ascii_lowercase().as_str(), "true")
        }
        _ => true, //if not specified, defaults to true
    }
}

/// Warn that a connection other than the target's default sets `threads:`, which
/// does nothing.
///
/// Thread count is target-wide: `resolve_and_set_threads` reads it from the
/// target's default connection (or `--threads`) and then overwrites every other
/// connection's with that value, so a `threads:` written anywhere else is dropped
/// before anything reads it. Staying silent would leave the author believing their
/// secondary adapter -- lake compute, typically -- runs at its own concurrency.
///
/// `connection_name` is `None` for a connection whose name was defaulted rather
/// than written: only an author-written name is worth quoting back, and an unnamed
/// connection is identified by its adapter alone.
fn warn_on_ignored_threads(
    credentials: &dbt_yaml::Mapping,
    adapter_type: &str,
    connection_name: Option<&str>,
    target: &str,
) {
    if credentials.get("threads").is_none() {
        return;
    }
    let which = match connection_name {
        Some(name) => format!("connection '{name}' of adapter '{adapter_type}'"),
        None => format!("adapter '{adapter_type}'"),
    };
    emit_warn_log_message(
        ErrorCode::UnusedConfigKey,
        format!(
            "{which} in target '{target}' sets 'threads:', which is ignored. Thread count is \
             target-wide, taken from the target's default connection or --threads. Remove it."
        ),
    );
}

/// Resolve the profile name to use.
fn get_profile_with_span(
    arg_profile: Option<&String>,
    proj_profile: Spanned<Option<String>>,
) -> FsResult<Spanned<String>> {
    match (proj_profile.as_ref(), arg_profile) {
        (None, None) => {
            err!(
                ErrorCode::InvalidConfig,
                "No profile specified in dbt_project.yml"
            )
        }
        (None, Some(prof)) | (Some(_), Some(prof)) => Ok(Spanned::new(prof.to_string())
            .map_span(|_| Span::default().with_filename(PathBuf::from("<cmdline>")))),
        (Some(_), None) => Ok(proj_profile.map(|x| x.unwrap())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use dbt_common::warn_error_options::WarnErrorOptions;
    use dbt_jinja_utils::register_base_functions;
    use dbt_profile::ProfileEnvironment;
    use dbt_schemas::schemas::profiles::{LakeComputeConfig, SnowflakeDbConfig};

    fn snowflake_with(database: &str, schema: &str) -> DbConfig {
        DbConfig::Snowflake(Box::new(SnowflakeDbConfig {
            database: Some(database.to_string()),
            schema: Some(schema.to_string()),
            ..Default::default()
        }))
    }

    fn lake_compute_with(database: Option<&str>, schema: Option<&str>) -> DbConfig {
        DbConfig::LakeCompute(Box::new(LakeComputeConfig {
            database: database.map(str::to_string),
            schema: schema.map(str::to_string),
            ..Default::default()
        }))
    }

    #[test]
    fn only_a_lake_compute_secondary_inherits_unset_fields() {
        let sf = snowflake_with("DB", "SCH");
        // (default, secondary, the secondary's (database, schema) afterwards)
        let cases = [
            (
                sf.clone(),
                lake_compute_with(None, None),
                (Some("DB"), Some("SCH")),
            ),
            (
                sf.clone(),
                lake_compute_with(Some("lc_db"), None),
                (Some("lc_db"), Some("SCH")),
            ),
            (
                sf.clone(),
                lake_compute_with(None, Some("lc_sch")),
                (Some("DB"), Some("lc_sch")),
            ),
            (
                sf.clone(),
                lake_compute_with(Some("lc_db"), Some("lc_sch")),
                (Some("lc_db"), Some("lc_sch")),
            ),
            (sf.clone(), DbConfig::DuckDB(Box::default()), (None, None)),
            (lake_compute_with(None, None), sf, (Some("DB"), Some("SCH"))),
        ];
        for (i, (default, secondary, expected)) in cases.into_iter().enumerate() {
            let (default_type, secondary_type) = (default.adapter_type(), secondary.adapter_type());
            let mut adapters: IndexMap<_, _> = [default.clone(), secondary]
                .into_iter()
                .map(|config| (config.adapter_type(), ProfileAdapter::single(config)))
                .collect();
            inherit_lake_compute_connection_fields(&mut adapters, &default);
            let config = adapters[&secondary_type].config();
            let actual = (
                config.get_database().map(String::as_str),
                config.get_schema().map(String::as_str),
            );
            assert_eq!(actual, expected, "case {i}");
            assert_eq!(adapters[&default_type].config(), &default, "case {i}");
        }
    }

    use crate::managed_profile::UnsupportedManagedProfileResolver;
    use async_trait::async_trait;
    use dbt_schemas::schemas::project::DbtProjectSimplified;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StubResolver {
        /// `Err(None)` stands for [`ManagedProfileError::LoginRequired`].
        result: Result<ManagedProfile, Option<String>>,
        calls: AtomicUsize,
        requests: Mutex<Vec<ManagedProfileRequest>>,
    }

    impl StubResolver {
        fn ok(target_name: &str, config: &str) -> Self {
            let config: dbt_yaml::Mapping = dbt_yaml::from_str(config).unwrap();
            Self {
                result: Ok(ManagedProfile {
                    target_name: target_name.to_string(),
                    config,
                }),
                calls: AtomicUsize::new(0),
                requests: Mutex::new(vec![]),
            }
        }

        fn failing(message: &str) -> Self {
            Self {
                result: Err(Some(message.to_string())),
                calls: AtomicUsize::new(0),
                requests: Mutex::new(vec![]),
            }
        }

        fn login_required() -> Self {
            Self {
                result: Err(None),
                calls: AtomicUsize::new(0),
                requests: Mutex::new(vec![]),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn project_ids(&self) -> Vec<i64> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .map(|r| r.project_id)
                .collect()
        }
    }

    #[async_trait]
    impl ManagedProfileResolver for StubResolver {
        async fn resolve(
            &self,
            request: ManagedProfileRequest,
        ) -> ManagedProfileResult<ManagedProfile> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.requests.lock().unwrap().push(request);
            self.result.clone().map_err(|m| match m {
                Some(m) => ManagedProfileError::Other(fs_err!(ErrorCode::NetworkError, "{}", m)),
                None => ManagedProfileError::LoginRequired,
            })
        }
    }

    const SNOWFLAKE_REMOTE: &str = "type: snowflake\naccount: acct\nuser: analyst\n\
        database: analytics\nschema: remote_schema\nwarehouse: wh\nrole: dev\n";

    fn project(dbt_cloud_project_id: Option<i64>) -> DbtProjectSimplified {
        let cloud = dbt_cloud_project_id
            .map(|id| format!("dbt-cloud:\n  project-id: {id}\n"))
            .unwrap_or_default();
        dbt_yaml::from_str(&format!("profile: p\n{cloud}__ignored__: {{}}\n"))
            .expect("simplified project")
    }

    fn args(dir: &Path, profiles_dir: &Path) -> LoadArgs {
        LoadArgs {
            io: dbt_common::io_args::IoArgs {
                in_dir: dir.to_path_buf(),
                ..Default::default()
            },
            profiles_dir: Some(profiles_dir.to_path_buf()),
            ..Default::default()
        }
    }

    /// The lookup outcome for "no `profiles.yml` anywhere and no `--profiles-dir`".
    fn not_found() -> Result<PathBuf, ProfileError> {
        Err(ProfileError::NotFound {
            searched: vec![PathBuf::from("profiles.yml")],
            explicit_profiles_dir: false,
        })
    }

    fn write_profiles(dir: &Path, body: &str) {
        std::fs::write(dir.join("profiles.yml"), body).unwrap();
    }

    /// The cloud config of `project`, ignoring the ambient environment.
    fn cloud(
        project: &DbtProjectSimplified,
        dbt_cloud_yml: Option<&DbtCloudConfig>,
    ) -> Option<ResolvedCloudConfig> {
        dbt_cloud_config::resolve_cloud_config_with_env_reader(
            dbt_cloud_yml,
            project.dbt_cloud.as_ref(),
            |_| None,
        )
    }

    async fn load_managed(
        arg: &LoadArgs,
        project: &DbtProjectSimplified,
        resolver: &dyn ManagedProfileResolver,
    ) -> FsResult<DbtProfile> {
        let located = find_profiles_path(arg.profiles_dir.as_deref());
        load_with_located_profiles(
            arg,
            project,
            cloud(project, None).as_ref(),
            resolver,
            located,
        )
        .await
    }

    /// Loads with no `profiles.yml` anywhere.
    async fn load_missing(
        arg: &LoadArgs,
        project: &DbtProjectSimplified,
        resolver: &dyn ManagedProfileResolver,
    ) -> FsResult<DbtProfile> {
        let cloud = cloud(project, None);
        load_with_located_profiles(arg, project, cloud.as_ref(), resolver, not_found()).await
    }

    #[dbt_runtime::test]
    async fn managed_block_merges_local_keys_over_resolved_config() {
        let dir = tempfile::tempdir().unwrap();
        write_profiles(
            dir.path(),
            "p:\n  target: dev\n  outputs:\n    dev:\n      type: managed\n      schema: local_schema\n",
        );
        let resolver = StubResolver::ok("default", SNOWFLAKE_REMOTE);
        let profile = load_managed(&args(dir.path(), dir.path()), &project(Some(42)), &resolver)
            .await
            .unwrap();

        assert_eq!(resolver.calls(), 1);
        assert_eq!(resolver.project_ids(), vec![42]);
        assert_eq!(profile.target, "dev");
        let DbConfig::Snowflake(config) = profile.default_db_config() else {
            panic!("expected snowflake");
        };
        assert_eq!(config.schema.as_deref(), Some("local_schema"));
        assert_eq!(config.account.as_deref(), Some("acct"));
        assert!(profile.adapters[&AdapterType::Snowflake].use_remote_credentials);
    }

    #[dbt_runtime::test]
    async fn missing_profiles_yml_is_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let resolver = StubResolver::ok("server_default", SNOWFLAKE_REMOTE);
        let profile = load_missing(
            &args(dir.path(), empty.path()),
            &project(Some(7)),
            &resolver,
        )
        .await
        .unwrap();
        assert_eq!(resolver.calls(), 1);
        assert_eq!(profile.target, "server_default");
        assert_eq!(profile.schema, "remote_schema");
        assert_eq!(profile.database, "analytics");
    }

    #[dbt_runtime::test]
    async fn another_target_than_the_server_target_errors_when_no_profiles_yml() {
        let dir = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let resolver = StubResolver::ok("server_default", SNOWFLAKE_REMOTE);
        let mut load_args = args(dir.path(), empty.path());
        load_args.target = Some("prod".to_string());
        let err = load_missing(&load_args, &project(Some(7)), &resolver)
            .await
            .unwrap_err();
        let msg = err.message();
        assert!(
            msg.contains("'prod'") && msg.contains("regular (not `type: managed`) target"),
            "{msg}"
        );

        load_args.target = Some("server_default".to_string());
        let profile = load_missing(&load_args, &project(Some(7)), &resolver)
            .await
            .unwrap();
        assert_eq!(profile.target, "server_default");
    }

    #[dbt_runtime::test]
    async fn missing_profiles_yml_and_failing_resolver_reports_both() {
        let dir = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let resolver = StubResolver::failing("endpoint exploded");
        let err = load_missing(
            &args(dir.path(), empty.path()),
            &project(Some(7)),
            &resolver,
        )
        .await
        .unwrap_err();
        let msg = err.message();
        assert!(msg.contains("No profiles.yml found"), "{msg}");
        assert!(msg.contains("endpoint exploded"), "{msg}");
        assert_eq!(err.code, ErrorCode::NetworkError);
    }

    #[dbt_runtime::test]
    async fn missing_profiles_yml_and_a_bad_project_id_reports_both() {
        let dir = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let resolver = StubResolver::ok("default", SNOWFLAKE_REMOTE);
        let cloud = ResolvedCloudConfig {
            project_id: Some("abc".to_string()),
            ..Default::default()
        };
        let err = load_with_located_profiles(
            &args(dir.path(), empty.path()),
            &project(None),
            Some(&cloud),
            &resolver,
            not_found(),
        )
        .await
        .unwrap_err();
        let msg = err.message();
        assert!(msg.contains("No profiles.yml found"), "{msg}");
        assert!(msg.contains("'abc' is not an integer"), "{msg}");
        assert_eq!(resolver.calls(), 0);
    }

    #[dbt_runtime::test]
    async fn ordinary_profile_never_calls_the_resolver() {
        let dir = tempfile::tempdir().unwrap();
        write_profiles(
            dir.path(),
            "p:\n  target: dev\n  outputs:\n    dev:\n      type: snowflake\n      account: a\n      \
             user: u\n      password: pw\n      database: d\n      schema: s\n      warehouse: w\n",
        );
        let resolver = StubResolver::ok("default", SNOWFLAKE_REMOTE);
        let profile = load_managed(&args(dir.path(), dir.path()), &project(Some(7)), &resolver)
            .await
            .unwrap();
        assert_eq!(resolver.calls(), 0);
        assert_eq!(profile.schema, "s");
    }

    #[test]
    fn project_id_comes_from_dbt_project_yml() {
        let request = managed_request(cloud(&project(Some(5)), None).as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(request.project_id, 5);
        assert!(
            managed_request(cloud(&project(None), None).as_ref())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn account_id_from_dbt_project_yml_is_passed_on() {
        let project: DbtProjectSimplified = dbt_yaml::from_str(
            "profile: p\ndbt-cloud:\n  project-id: 5\n  account_id: 12\n__ignored__: {}\n",
        )
        .unwrap();
        let request = managed_request(cloud(&project, None).as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(request.account_id.as_deref(), Some("12"));
        assert_eq!(
            managed_request(cloud(&self::project(Some(5)), None).as_ref())
                .unwrap()
                .unwrap()
                .account_id,
            None
        );
    }

    fn dbt_cloud_yml() -> DbtCloudConfig {
        let project = |project_id: &str, account_id: &str| {
            format!(
                "  - project-name: p{project_id}\n    project-id: \"{project_id}\"\n    \
                 account-name: a\n    account-id: \"{account_id}\"\n    \
                 account-host: h\n    token-name: t\n    token-value: v\n"
            )
        };
        dbt_yaml::from_str(&format!(
            "version: \"1\"\ncontext:\n  active-project: \"9\"\n  active-host: h\nprojects:\n{}{}",
            project("5", "50"),
            project("9", "90"),
        ))
        .unwrap()
    }

    #[test]
    fn account_id_comes_from_the_dbt_cloud_yml_entry_for_the_project() {
        let yml = dbt_cloud_yml();
        let request = managed_request(cloud(&project(Some(5)), Some(&yml)).as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(request.account_id.as_deref(), Some("50"));
        // A project without an entry gets no account, not the active project's.
        let request = managed_request(cloud(&project(Some(6)), Some(&yml)).as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(request.account_id, None);
        assert!(
            managed_request(cloud(&project(None), Some(&yml)).as_ref())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn dbt_project_yml_account_id_wins_over_dbt_cloud_yml() {
        let project: DbtProjectSimplified = dbt_yaml::from_str(
            "profile: p\ndbt-cloud:\n  project-id: 5\n  account_id: 12\n__ignored__: {}\n",
        )
        .unwrap();
        let request = managed_request(cloud(&project, Some(&dbt_cloud_yml())).as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(request.account_id.as_deref(), Some("12"));
    }

    #[dbt_runtime::test]
    async fn missing_profiles_yml_without_a_login_suggests_dbt_login() {
        let dir = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let resolver = StubResolver::login_required();
        let err = load_missing(
            &args(dir.path(), empty.path()),
            &project(Some(7)),
            &resolver,
        )
        .await
        .unwrap_err();
        let msg = err.message();
        assert!(msg.contains("No profiles.yml found"), "{msg}");
        assert!(msg.contains(MANAGED_LOGIN_HINT), "{msg}");
        assert!(!msg.contains("Nor could"), "{msg}");
    }

    #[dbt_runtime::test]
    async fn managed_block_without_a_login_suggests_dbt_login() {
        let dir = tempfile::tempdir().unwrap();
        write_profiles(
            dir.path(),
            "p:\n  target: dev\n  outputs:\n    dev:\n      type: managed\n",
        );
        let resolver = StubResolver::login_required();
        let err = load_managed(&args(dir.path(), dir.path()), &project(Some(7)), &resolver)
            .await
            .unwrap_err();
        let msg = err.message();
        assert!(
            msg.contains("'dev'") && msg.contains(MANAGED_LOGIN_HINT),
            "{msg}"
        );
    }

    #[dbt_runtime::test]
    async fn remote_credentials_apply_to_the_primary_adapter_only() {
        let dir = tempfile::tempdir().unwrap();
        write_profiles(
            dir.path(),
            "p:\n  target: dev\n  outputs:\n    dev:\n      type: managed\n      \
             lakecompute:\n        method: token\n        token: t\n",
        );
        let resolver = StubResolver::ok("default", SNOWFLAKE_REMOTE);
        let profile = load_managed(&args(dir.path(), dir.path()), &project(Some(7)), &resolver)
            .await
            .unwrap();
        assert!(profile.adapters[&AdapterType::Snowflake].use_remote_credentials);
        assert!(!profile.adapters[&AdapterType::LakeCompute].use_remote_credentials);
    }

    #[test]
    fn plain_load_rejects_a_managed_target_clearly() {
        let dir = tempfile::tempdir().unwrap();
        write_profiles(
            dir.path(),
            "p:\n  target: dev\n  outputs:\n    dev:\n      type: managed\n",
        );
        let err = load_profiles(&args(dir.path(), dir.path()), &project(Some(7))).unwrap_err();
        let msg = err.message();
        assert!(
            msg.contains("'dev'") && msg.contains("does not support managed targets"),
            "{msg}"
        );
    }

    #[dbt_runtime::test]
    async fn managed_block_without_project_id_errors() {
        let dir = tempfile::tempdir().unwrap();
        write_profiles(
            dir.path(),
            "p:\n  target: dev\n  outputs:\n    dev:\n      type: managed\n",
        );
        let resolver = StubResolver::ok("default", SNOWFLAKE_REMOTE);
        let err = load_managed(&args(dir.path(), dir.path()), &project(None), &resolver)
            .await
            .unwrap_err();
        assert_eq!(resolver.calls(), 0);
        let msg = err.message();
        assert!(
            msg.contains("dbt_project.yml") && msg.contains("DBT_CLOUD_PROJECT_ID"),
            "{msg}"
        );
    }

    #[dbt_runtime::test]
    async fn explicit_profiles_dir_without_a_file_never_calls_the_resolver() {
        let dir = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let resolver = StubResolver::ok("default", SNOWFLAKE_REMOTE);
        let load_args = args(dir.path(), empty.path());
        let err = load_managed(&load_args, &project(Some(7)), &resolver)
            .await
            .unwrap_err();
        let plain = load_profiles(&load_args, &project(Some(7))).unwrap_err();
        assert_eq!(resolver.calls(), 0);
        assert_eq!(err.message(), plain.message());
    }

    #[dbt_runtime::test]
    async fn missing_profiles_yml_without_a_project_id_never_calls_the_resolver() {
        let dir = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let resolver = StubResolver::ok("default", SNOWFLAKE_REMOTE);
        let err = load_missing(&args(dir.path(), empty.path()), &project(None), &resolver)
            .await
            .unwrap_err();
        assert_eq!(resolver.calls(), 0);
        assert!(err.message().contains("No profiles.yml found"));
        assert!(!err.message().contains("Nor could"));
    }

    #[dbt_runtime::test]
    async fn remote_credentials_come_only_from_the_managed_path() {
        let dir = tempfile::tempdir().unwrap();
        // A user can't turn remote credentials on from `profiles.yml`.
        write_profiles(
            dir.path(),
            "p:\n  target: dev\n  outputs:\n    dev:\n      type: snowflake\n      account: a\n      \
             user: u\n      password: pw\n      database: d\n      schema: s\n      warehouse: w\n      \
             use_remote_credentials: true\n      use_dbt_cloud_credentials: true\n",
        );
        let resolver = StubResolver::ok("default", SNOWFLAKE_REMOTE);
        let profile = load_managed(&args(dir.path(), dir.path()), &project(Some(7)), &resolver)
            .await
            .unwrap();
        assert!(!profile.adapters[&AdapterType::Snowflake].use_remote_credentials);
        let mapping = profile.default_db_config().to_mapping().unwrap();
        assert!(!mapping.contains_key("use_remote_credentials"));
        assert_eq!(resolver.calls(), 0);

        // The managed path sets it, and a local override can't clear it.
        write_profiles(
            dir.path(),
            "p:\n  target: dev\n  outputs:\n    dev:\n      type: managed\n      \
             use_remote_credentials: false\n",
        );
        let profile = load_managed(&args(dir.path(), dir.path()), &project(Some(7)), &resolver)
            .await
            .unwrap();
        assert!(profile.adapters[&AdapterType::Snowflake].use_remote_credentials);
    }

    #[dbt_runtime::test]
    async fn resolved_values_render_jinja_like_a_local_profile() {
        let dir = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let config = "type: snowflake\naccount: acct\nuser: analyst\ndatabase: analytics\n\
                      warehouse: wh\nschema: \"{{ env_var('PATH') }}\"\n";
        let resolver = StubResolver::ok("default", config);
        let profile = load_missing(
            &args(dir.path(), empty.path()),
            &project(Some(7)),
            &resolver,
        )
        .await
        .unwrap();
        assert_eq!(profile.schema, std::env::var("PATH").unwrap());
    }

    #[dbt_runtime::test]
    async fn unavailable_resolver_leaves_missing_profiles_yml_error_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let err = load_missing(
            &args(dir.path(), empty.path()),
            &project(Some(7)),
            &UnsupportedManagedProfileResolver,
        )
        .await
        .unwrap_err();
        assert!(err.message().contains("No profiles.yml found"));
        assert!(!err.message().contains("Nor could"));
    }

    #[dbt_runtime::test]
    async fn managed_block_with_unavailable_resolver_errors_clearly() {
        let dir = tempfile::tempdir().unwrap();
        write_profiles(
            dir.path(),
            "p:\n  target: dev\n  outputs:\n    dev:\n      type: managed\n",
        );
        let err = load_managed(
            &args(dir.path(), dir.path()),
            &project(Some(7)),
            &UnsupportedManagedProfileResolver,
        )
        .await
        .unwrap_err();
        assert!(
            err.message().contains("not supported in this build"),
            "{}",
            err.message()
        );
    }

    #[test]
    fn enforce_adapter_gating_rejects_unsupported_adapter() {
        let err = enforce_adapter_gating(AdapterType::Trino, false).unwrap_err();
        let msg = err.message();
        assert!(
            msg.contains("not yet supported by dbt"),
            "expected gating message, got: {msg}"
        );
        assert!(
            msg.contains("Supported adapters:"),
            "expected supported list, got: {msg}"
        );
        assert!(
            msg.contains("DBT_ALLOW_EXPERIMENTAL_ADAPTERS=true"),
            "expected env-var hint, got: {msg}"
        );
        // Not experimental: loads without the env var.
        assert!(enforce_adapter_gating(AdapterType::LakeCompute, false).is_ok());
    }

    #[test]
    fn fabricspark_type_is_rewritten_to_spark() {
        let mut creds = dbt_yaml::Mapping::from_iter([
            (
                dbt_yaml::Value::String("type".to_string(), Span::default()),
                dbt_yaml::Value::String("fabricspark".to_string(), Span::default()),
            ),
            (
                dbt_yaml::Value::String("workspaceid".to_string(), Span::default()),
                dbt_yaml::Value::String(
                    "00000000-0000-0000-0000-000000000000".to_string(),
                    Span::default(),
                ),
            ),
        ]);
        rewrite_fabricspark_alias(&mut creds);
        assert!(matches!(
            creds.get("type"),
            Some(dbt_yaml::Value::String(t, _)) if t == "spark"
        ));
    }

    #[test]
    fn spark_and_other_types_are_untouched() {
        for type_name in ["spark", "snowflake"] {
            let mut creds = dbt_yaml::Mapping::from_iter([(
                dbt_yaml::Value::String("type".to_string(), Span::default()),
                dbt_yaml::Value::String(type_name.to_string(), Span::default()),
            )]);
            rewrite_fabricspark_alias(&mut creds);
            assert!(matches!(
                creds.get("type"),
                Some(dbt_yaml::Value::String(t, _)) if t == type_name
            ));
        }
    }

    #[test]
    fn loader_registers_tojson_function_on_profile_env() {
        let mut penv = ProfileEnvironment::new(Default::default());
        register_base_functions(&mut penv.env, WarnErrorOptions::default());
        let out = penv
            .env
            .render_str("{{ tojson({'a': 1}) }}", &penv.ctx, &[])
            .expect("tojson should be registered for loader profile resolution");
        assert!(out.contains("\"a\""), "unexpected tojson output: {out}");
    }

    #[test]
    fn target_allow_clones_defaults_to_true() {
        let credentials = dbt_yaml::Mapping::new();
        assert!(target_allow_clones(&credentials));
    }

    #[test]
    fn target_allow_clones_reads_bool_value() {
        let credentials = dbt_yaml::Mapping::from_iter([(
            "allow_clones".into(),
            dbt_yaml::Value::Bool(false, Span::default()),
        )]);
        assert!(!target_allow_clones(&credentials));
    }

    #[test]
    fn target_allow_clones_reads_legacy_run_cache_value() {
        let credentials = dbt_yaml::Mapping::from_iter([(
            "run_cache_allow_clones".into(),
            dbt_yaml::Value::Bool(false, Span::default()),
        )]);
        assert!(!target_allow_clones(&credentials));
    }

    #[test]
    fn target_allow_clones_reads_string_value() {
        let credentials = dbt_yaml::Mapping::from_iter([(
            "allow_clones".into(),
            dbt_yaml::Value::String("false".to_string(), Span::default()),
        )]);
        assert!(!target_allow_clones(&credentials));
    }
}
