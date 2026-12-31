//! Python models, and how each adapter runs them.
//!
//! Some adapters run a Python model in the warehouse. An adapter with no remote Python
//! runtime runs it in a Python interpreter on the machine that runs dbt. That is code of
//! the project, with the environment and the files of dbt, so a host that must not run it
//! turns [`LOCAL_PYTHON_MODELS`] off.

use std::collections::BTreeMap;
use std::process::{Command, Stdio};

use dbt_adapter_core::AdapterType;
use dbt_common::{AdapterError, AdapterErrorKind, AdapterResult};
use dbt_flags::{LOCAL_PYTHON_MODELS, NoProjectFlags, ProjectFlags};
use dbt_python_interpreter::{LocalPythonInterpreter, PROFILE_KEY, Package, Report};

pub(crate) mod bigquery;
pub(crate) mod databricks;
pub(crate) mod duckdb;
pub(crate) mod motherduck;
pub(crate) mod snowflake;

/// What an interpreter runs to describe itself: a [`Report`] on the packages named in
/// its arguments.
const DESCRIBE: &str = include_str!("describe.py");

/// The boolean entries of the `flags:` of the root project, as the engine keeps them.
pub(crate) struct ProjectFlagOverrides<'a>(pub(crate) &'a BTreeMap<String, bool>);

impl ProjectFlags for ProjectFlagOverrides<'_> {
    fn value(&self, name: &str) -> Option<bool> {
        self.0.get(name).copied()
    }

    fn beta_features(&self, _: &mut dyn FnMut(&str, Option<bool>)) {}
}

/// Fails where dbt must not run Python models on this machine: where
/// [`LOCAL_PYTHON_MODELS`] is off, for `project` or for the host.
pub(crate) fn require_local_python_models(project: &dyn ProjectFlags) -> AdapterResult<()> {
    if LOCAL_PYTHON_MODELS.resolve_with_project(project).value {
        return Ok(());
    }
    Err(AdapterError::new(
        AdapterErrorKind::NotSupported,
        format!(
            "dbt does not run Python models on this machine: `{}` is off.",
            LOCAL_PYTHON_MODELS.name
        ),
    ))
}

/// Finds the Python interpreter that runs the Python models of `adapter_type` on this
/// machine and checks it, without a model to run. `profile` is the profile of the adapter.
///
/// `None` for an adapter that runs no Python on this machine. An error where
/// [`LOCAL_PYTHON_MODELS`] is off, and then no interpreter starts. The caller has no
/// project, so only the environment and a remote value can turn it off here.
pub fn probe(
    adapter_type: AdapterType,
    profile: &dbt_yaml::Mapping,
) -> Option<AdapterResult<(LocalPythonInterpreter, Report)>> {
    // What the adapter imports in the interpreter, beyond what the model imports.
    let packages = match adapter_type {
        AdapterType::DuckDB => duckdb::PACKAGES,
        // These run a Python model in the warehouse.
        AdapterType::Snowflake
        | AdapterType::Bigquery
        | AdapterType::Databricks
        | AdapterType::MotherDuck => return None,
        // These have no Python models.
        AdapterType::Postgres
        | AdapterType::Redshift
        | AdapterType::Salesforce
        | AdapterType::LakeCompute
        | AdapterType::Spark
        | AdapterType::Fabric
        | AdapterType::ClickHouse
        | AdapterType::Exasol
        | AdapterType::Starburst
        | AdapterType::Athena
        | AdapterType::Trino
        | AdapterType::Datafusion
        | AdapterType::Dremio
        | AdapterType::Oracle => return None,
    };
    let python_executable = profile
        .get(PROFILE_KEY)
        .and_then(|executable| executable.as_str());
    Some(probe_interpreter(python_executable, packages))
}

fn probe_interpreter(
    python_executable: Option<&str>,
    packages: &[Package],
) -> AdapterResult<(LocalPythonInterpreter, Report)> {
    require_local_python_models(&NoProjectFlags)?;
    let interpreter = find_interpreter(python_executable)?;
    let report = describe(&interpreter, packages)?;
    check_report(&interpreter, &report, packages)?;
    Ok((interpreter, report))
}

/// Finds the interpreter that runs Python models on this machine. `python_executable`
/// is the value of that key in the profile.
pub(crate) fn find_interpreter(
    python_executable: Option<&str>,
) -> AdapterResult<LocalPythonInterpreter> {
    LocalPythonInterpreter::find(python_executable)
        .map_err(|error| AdapterError::new(AdapterErrorKind::Configuration, error.to_string()))
}

/// How an error names `interpreter`: its path, and where dbt found it.
pub(crate) fn named(interpreter: &LocalPythonInterpreter) -> String {
    format!(
        "The Python interpreter {} (from {})",
        interpreter.path.display(),
        interpreter.source
    )
}

/// Fails when the interpreter of `report` cannot run a Python model that needs `packages`.
pub(crate) fn check_report(
    interpreter: &LocalPythonInterpreter,
    report: &Report,
    packages: &[Package],
) -> AdapterResult<()> {
    report.check(packages).map_err(|unmet| {
        AdapterError::new(
            AdapterErrorKind::Configuration,
            format!(
                "{} cannot run Python models:\n- {}\nInstall what is missing in that \
                 environment, or set `{PROFILE_KEY}` in the profile to another interpreter.",
                named(interpreter),
                unmet.join("\n- ")
            ),
        )
    })
}

/// Asks `interpreter` for its [`Report`] on `packages`.
fn describe(interpreter: &LocalPythonInterpreter, packages: &[Package]) -> AdapterResult<Report> {
    let output = Command::new(&interpreter.path)
        .arg("-c")
        .arg(DESCRIBE)
        .args(packages.iter().map(|package| package.name))
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            AdapterError::new(
                AdapterErrorKind::Configuration,
                format!("dbt cannot start {}: {error}", named(interpreter)),
            )
        })?;
    serde_json::from_slice(&output.stdout).map_err(|_| {
        AdapterError::new(
            AdapterErrorKind::Configuration,
            format!(
                "{} did not describe itself ({}). {}",
                named(interpreter),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim_end()
            ),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_adapter_that_runs_no_python_on_this_machine_is_not_probed() {
        let profile = dbt_yaml::Mapping::default();
        for adapter_type in [
            AdapterType::Snowflake,
            AdapterType::Bigquery,
            AdapterType::Databricks,
            AdapterType::Postgres,
            AdapterType::LakeCompute,
            AdapterType::MotherDuck,
        ] {
            assert!(probe(adapter_type, &profile).is_none(), "{adapter_type}");
        }
    }

    #[test]
    fn a_report_that_fails_the_check_names_the_interpreter_and_what_is_missing() {
        let interpreter = LocalPythonInterpreter {
            path: "/usr/bin/python3".into(),
            source: dbt_python_interpreter::Source::Path,
        };
        let report = Report {
            executable: "/usr/bin/python3".to_string(),
            python: vec![3, 12, 4],
            packages: [("duckdb".to_string(), None)].into(),
        };
        let error = check_report(&interpreter, &report, duckdb::PACKAGES).expect_err("no duckdb");
        assert_eq!(error.kind(), AdapterErrorKind::Configuration);
        assert_eq!(
            error.message(),
            "The Python interpreter /usr/bin/python3 (from PATH) cannot run Python models:\n\
             - The package `duckdb` is not installed.\n\
             Install what is missing in that environment, or set `python_executable` in the \
             profile to another interpreter."
        );
    }

    /// How the switch resolves, with `variable` as its environment variable, `project`
    /// as the `flags:` of the root project, and `forced` as a forced remote value.
    fn local_python_models(
        variable: Option<&'static str>,
        project: Option<bool>,
        forced: Option<bool>,
    ) -> bool {
        let mut builder = dbt_flags::FlagSnapshot::builder().env_lookup(move |name| {
            (name == LOCAL_PYTHON_MODELS.env_var())
                .then_some(variable)
                .flatten()
                .map(Into::into)
        });
        if let Some(value) = forced {
            builder = builder.remote(LOCAL_PYTHON_MODELS.name, value, true);
        }
        let flags: BTreeMap<String, bool> = project
            .map(|value| (LOCAL_PYTHON_MODELS.name.to_string(), value))
            .into_iter()
            .collect();
        builder
            .build()
            .resolve(&LOCAL_PYTHON_MODELS, &ProjectFlagOverrides(&flags))
            .value
    }

    #[test]
    fn python_models_run_unless_something_turns_them_off() {
        assert!(local_python_models(None, None, None));
        assert!(!local_python_models(None, Some(false), None));
        assert!(!local_python_models(Some("0"), None, None));
    }

    #[test]
    fn a_project_cannot_turn_on_what_the_host_turned_off() {
        assert!(!local_python_models(Some("0"), Some(true), None));
        assert!(!local_python_models(None, Some(true), Some(false)));
    }

    #[test]
    fn a_forced_remote_value_wins_over_the_environment_variable() {
        assert!(!local_python_models(Some("1"), Some(true), Some(false)));
    }
}
