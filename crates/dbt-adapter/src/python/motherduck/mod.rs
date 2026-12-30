//! Python models on MotherDuck.
//!
//! A Python model runs as a MotherDuck Flight: one Python file that MotherDuck runs in
//! a container of its own. The file is the compiled model plus a generated `main()`
//! (`entrypoint.py`) that connects to MotherDuck. dbt creates, updates and runs the
//! Flight with the `MD_*_FLIGHT` SQL functions, on the connection of the materialization.
//! https://github.com/duckdb/dbt-duckdb/blob/1439c99156/dbt/adapters/duckdb/environments/flights.py
//!
//! The Flight creates the model's table on its own connection, so the table is committed
//! before the materialization goes on.

mod flights;

use std::sync::{Arc, LazyLock};

use dbt_adapter_engine::duckdb::motherduck_attach::attach_names;
use dbt_adbc::QueryCtx;
use dbt_common::cancellation::CancellationToken;
use dbt_common::{AdapterError, AdapterResult};
use dbt_schemas::schemas::profiles::MotherDuckFlightConfig;
use minijinja::{State, Value};
use regex::Regex;

use crate::AdapterResponse;
use crate::adapter::adapter_impl::AdapterImpl;
use crate::connection::ConnectionGuard;
use crate::engine::AdapterEngine;
use crate::load_catalogs;
use crate::macro_exec::execute_macro_with_package;

use self::flights::{FlightSpec, Flights, rows_as_strings};

/// The code after the compiled model. `{settings}` is a Python list of `SET` statements.
const ENTRYPOINT: &str = include_str!("entrypoint.py");

/// The limits of MotherDuck on a Flight.
const MAX_SOURCE_BYTES: usize = 200 * 1024;
const MAX_REQUIREMENTS_BYTES: usize = 20 * 1024;
const MAX_NAME_LENGTH: usize = 200;

/// The newest `duckdb` package that MotherDuck accepts in every region. Without a pin,
/// a new release of the package can fail to connect.
const DEFAULT_DUCKDB_VERSION: &str = "2.0.1";

/// Runs a Python model as a Flight, which creates the model's table.
pub fn submit_python_job(
    adapter: &AdapterImpl,
    engine: &Arc<dyn AdapterEngine>,
    ctx: &QueryCtx,
    conn: &mut ConnectionGuard<'_>,
    state: &State,
    model: &Value,
    compiled_code: &str,
    token: CancellationToken,
) -> AdapterResult<AdapterResponse> {
    let config_attr = |key| model.get_attr("config").ok()?.get_attr(key).ok();
    let submission_method = config_attr("submission_method");
    if let Some(method) = trimmed_text(submission_method.as_ref())
        && !method.eq_ignore_ascii_case("flight")
    {
        return Err(AdapterError::from_config(format!(
            "MotherDuck runs Python models only as Flights. Remove `submission_method: {method}` \
             or set it to `flight`."
        )));
    }
    check_target_names(model)?;
    check_target_database(model)?;

    let config = flight_config(engine.get_config())?;
    let settings = dbt_auth::DuckDbSettings::from_config(engine.get_config())
        .map_err(dbt_adapter_engine::error::auth_error_to_adapter_error)?
        .render();
    let name = flight_name(state, model)?;
    let spec = FlightSpec {
        source: build_source(compiled_code, &settings)?,
        requirements: build_requirements(model, &config)?,
        instance_type: trimmed_text(config_attr("instance_type").as_ref())
            .or(config.instance_type.as_deref())
            .map(str::to_ascii_uppercase),
        access_token_name: config.access_token_name.clone(),
        max_runtime_sec: config.max_runtime_sec,
    };

    let query = |sql: &str, token: &CancellationToken| {
        let (_, table) = adapter
            .stmt(Arc::clone(engine), Some(state), conn, ctx, sql)
            .fetch(true)
            .run(token.clone())?;
        rows_as_strings(&table.original_record_batch())
    };
    let mut flights = Flights {
        query,
        config: &config,
        token: &token,
    };
    let flight_id = flights.upsert(&name, &spec)?;
    let run_number = flights.run(&name, &flight_id)?;
    Ok(AdapterResponse::new()
        .with_message(format!(
            "Python model ran on MotherDuck Flight {name} ({flight_id}), run {run_number}"
        ))
        .with_code("OK"))
}

/// Fails for a model whose names can end a Python string. The code that dbt generates after
/// the model has the names of `dbt.this` in quotes without escapes, so the rest of such a
/// name would run as Python, with the MotherDuck token of the Flight.
fn check_target_names(model: &Value) -> AdapterResult<()> {
    for key in ["database", "schema", "alias"] {
        if let Some(name) = trimmed_text(model.get_attr(key).ok().as_ref())
            && name.contains(|c: char| matches!(c, '"' | '\'' | '\\') || c.is_control())
        {
            return Err(AdapterError::from_config(format!(
                "A Python model on MotherDuck cannot have a quote, a backslash or a control \
                 character in its {key}: {name:?}"
            )));
        }
    }
    Ok(())
}

/// Fails for a model in a database that `catalogs.yml` attaches under another name. The
/// alias exists only in the sessions of dbt, so a Flight would not find the database, or
/// would write to another database that has this name.
fn check_target_database(model: &Value) -> AdapterResult<()> {
    let Some(catalogs) = load_catalogs::fetch_catalogs() else {
        return Ok(());
    };
    let database = model.get_attr("database").ok();
    let Some(target) = trimmed_text(database.as_ref()) else {
        return Ok(());
    };
    let view = catalogs
        .view()
        .map_err(|err| AdapterError::from_config(err.to_string()))?;
    for catalog in view
        .catalogs
        .iter()
        .filter(|catalog| catalog.config_block("motherduck").is_some())
    {
        let (database, alias) = attach_names(catalog)?;
        if alias.eq_ignore_ascii_case(target) && !database.eq_ignore_ascii_case(target) {
            return Err(AdapterError::from_config(format!(
                "A Python model cannot use the database '{target}': it is the name that catalog \
                 '{}' gives to '{database}', and a MotherDuck Flight sees databases only under \
                 their real names. Set `catalog_database: {database}` in the catalog.",
                catalog.name
            )));
        }
    }
    Ok(())
}

fn flight_config(config: &dbt_auth::AdapterConfig) -> AdapterResult<MotherDuckFlightConfig> {
    match config.get("flights") {
        Some(block) => dbt_yaml::from_value(block.clone()).map_err(|err| {
            AdapterError::from_config(format!(
                "The `flights` block of the profile is not valid: {err}"
            ))
        }),
        None => Ok(MotherDuckFlightConfig::default()),
    }
}

fn flight_name(state: &State, model: &Value) -> AdapterResult<String> {
    let name = execute_macro_with_package(
        state,
        std::slice::from_ref(model),
        "motherduck__flight_name",
        "dbt_motherduck",
    )?;
    sanitize_flight_name(name.as_str().unwrap_or_default())
}

/// A name that is too long is an error and is not cut: two models with the same first
/// characters would then share one Flight and overwrite each other's source.
fn sanitize_flight_name(name: &str) -> AdapterResult<String> {
    static UNSAFE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^A-Za-z0-9_.-]+").expect("valid regex"));
    let name = UNSAFE.replace_all(name.trim(), "_");
    let name = name.trim_matches(['_', '-']);
    if name.is_empty() {
        return Err(AdapterError::from_config(
            "The `motherduck__flight_name` macro returned an empty name.",
        ));
    }
    if name.len() > MAX_NAME_LENGTH {
        return Err(AdapterError::from_config(format!(
            "The Flight name '{name}' has {} characters, and MotherDuck allows {MAX_NAME_LENGTH}. \
             Override the `motherduck__flight_name` macro to give the Flights of this project \
             shorter names.",
            name.len()
        )));
    }
    Ok(name.to_string())
}

fn build_source(compiled_code: &str, settings: &[String]) -> AdapterResult<String> {
    // A JSON list of strings is also a Python list of strings.
    let entrypoint = ENTRYPOINT.replace("{settings}", &serde_json::to_string(settings)?);
    let source = format!("{}{entrypoint}", compiled_code.trim_start());
    if source.len() > MAX_SOURCE_BYTES {
        return Err(AdapterError::from_config(format!(
            "The Python model is too large for a MotherDuck Flight: {} bytes, and the limit is \
             {MAX_SOURCE_BYTES}. Move code into a package and list it in the `packages` config \
             of the model.",
            source.len()
        )));
    }
    Ok(source)
}

/// The `requirements.txt` of the Flight. For each distribution the last entry wins: the
/// `packages` of the model, then the `requirements` of the profile, then the `duckdb` pin.
/// Two pins of one distribution would fail the install.
fn build_requirements(model: &Value, config: &MotherDuckFlightConfig) -> AdapterResult<String> {
    let duckdb_version = config
        .duckdb_version
        .as_deref()
        .unwrap_or(DEFAULT_DUCKDB_VERSION);
    let mut entries = vec![format!("duckdb=={duckdb_version}")];
    entries.extend(config.requirements.iter().flatten().cloned());
    entries.extend(packages(model));

    let mut lines: Vec<(Option<String>, &str)> = Vec::new();
    for entry in entries.iter().map(|entry| entry.trim()) {
        if entry.is_empty() {
            continue;
        }
        let name = distribution_name(entry);
        match lines
            .iter_mut()
            .find(|(other, _)| name.is_some() && *other == name)
        {
            Some(line) => line.1 = entry,
            None => lines.push((name, entry)),
        }
    }
    let requirements: String = lines.iter().flat_map(|(_, entry)| [*entry, "\n"]).collect();
    if requirements.len() > MAX_REQUIREMENTS_BYTES {
        return Err(AdapterError::from_config(format!(
            "The packages of the Python model are too many for a MotherDuck Flight: {} bytes, \
             and the limit is {MAX_REQUIREMENTS_BYTES}.",
            requirements.len()
        )));
    }
    Ok(requirements)
}

/// The normalized name of the distribution (PEP 503), or `None` for a line that does not
/// start with one, such as a URL or a pip option.
fn distribution_name(requirement: &str) -> Option<String> {
    static NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([A-Za-z0-9][A-Za-z0-9._-]*)\s*(?:[\[=<>!~;@]|$)").expect("valid regex")
    });
    static SEPARATORS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[-_.]+").expect("valid regex"));
    let name = NAME.captures(requirement)?.get(1)?.as_str();
    Some(SEPARATORS.replace_all(name, "-").to_ascii_lowercase())
}

/// The `packages` config: a list, or a string for one package.
fn packages(model: &Value) -> Vec<String> {
    let Some(packages) = model
        .get_attr("config")
        .and_then(|config| config.get_attr("packages"))
        .ok()
    else {
        return Vec::new();
    };
    if let Some(package) = packages.as_str() {
        return vec![package.to_string()];
    }
    packages
        .try_iter()
        .map(|items| {
            items
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// The text of a string value without the space around it, or `None` when nothing is left.
fn trimmed_text(value: Option<&Value>) -> Option<&str> {
    let text = value?.as_str()?.trim();
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests;
