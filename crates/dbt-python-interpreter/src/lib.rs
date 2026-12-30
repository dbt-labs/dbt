//! Finds the Python interpreter that dbt runs Python code in, on this machine.
//!
//! dbt has no Python of its own. Where it must run Python here, and not in a warehouse,
//! it uses an interpreter that the user already has. [`LocalPythonInterpreter::find`]
//! finds that interpreter and [`Report::check`] says whether it has what the caller needs.
//!
//! The resolution takes the first candidate that exists. It does not move on to another
//! interpreter when that one fails the check: the user must be able to tell which
//! environment their code runs in.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::Deserialize;

/// The profile key that names the interpreter.
pub const PROFILE_KEY: &str = "python_executable";

/// The oldest Python that dbt supports: the floor of the dbt wheels.
pub const MIN_PYTHON: (u32, u32) = (3, 10);

/// The interpreter of a virtual environment, relative to its root.
const VENV_INTERPRETER: &str = if cfg!(windows) {
    "Scripts/python.exe"
} else {
    "bin/python"
};

/// The interpreter of a conda environment, relative to its root.
const CONDA_INTERPRETER: &str = if cfg!(windows) {
    "python.exe"
} else {
    "bin/python"
};

/// The names to look for on `PATH`, in order. `python3` is first where both exist,
/// because `python` can still be Python 2 there.
const PATH_NAMES: &[&str] = if cfg!(windows) {
    &["python.exe", "python3.exe"]
} else {
    &["python3", "python"]
};

/// Where [`LocalPythonInterpreter::find`] found the interpreter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// [`PROFILE_KEY`] in the profile.
    Profile,
    /// The `VIRTUAL_ENV` environment variable.
    VirtualEnv,
    /// The `CONDA_PREFIX` environment variable.
    CondaPrefix,
    /// The interpreter that runs dbt, when dbt is installed as a Python package.
    Host,
    /// The `PATH` environment variable.
    Path,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Source::Profile => write!(f, "`{PROFILE_KEY}` in the profile"),
            Source::VirtualEnv => f.write_str("VIRTUAL_ENV"),
            Source::CondaPrefix => f.write_str("CONDA_PREFIX"),
            Source::Host => f.write_str("the interpreter that runs dbt"),
            Source::Path => f.write_str("PATH"),
        }
    }
}

/// A Python interpreter on this machine, and where dbt found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalPythonInterpreter {
    pub path: PathBuf,
    pub source: Source,
}

/// Why [`LocalPythonInterpreter::find`] found no interpreter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FindError {
    /// The profile names an interpreter that does not exist. The resolution stops here:
    /// an explicit setting is never replaced by a guess.
    ProfileNotFound(String),
    /// No source has an interpreter. Each entry says what one source had.
    NotFound(Vec<String>),
}

impl fmt::Display for FindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FindError::ProfileNotFound(value) => write!(
                f,
                "`{PROFILE_KEY}: {value}` in the profile is not a Python interpreter: \
                 the file does not exist."
            ),
            FindError::NotFound(tried) => {
                f.write_str("dbt found no Python interpreter. It looked at:")?;
                for entry in tried {
                    write!(f, "\n- {entry}")?;
                }
                write!(
                    f,
                    "\nActivate a virtual environment, or set `{PROFILE_KEY}` in the profile."
                )
            }
        }
    }
}

/// The interpreter that runs dbt. See [`LocalPythonInterpreter::set_host`].
static HOST: OnceLock<PathBuf> = OnceLock::new();

/// The parts of the process environment that [`LocalPythonInterpreter::find`] reads.
trait Environment {
    fn var(&self, name: &str) -> Option<OsString>;
    fn is_file(&self, path: &Path) -> bool;
}

/// The environment of this process.
struct ProcessEnvironment;

impl Environment for ProcessEnvironment {
    fn var(&self, name: &str) -> Option<OsString> {
        std::env::var_os(name).filter(|value| !value.is_empty())
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }
}

impl LocalPythonInterpreter {
    /// Finds the interpreter that dbt runs Python code in.
    ///
    /// The order, first match wins:
    ///
    /// 1. `profile`, the value of [`PROFILE_KEY`]. A bare name is searched on `PATH`.
    /// 2. The active environment: `VIRTUAL_ENV`, then `CONDA_PREFIX`.
    /// 3. The interpreter that runs dbt, when dbt is installed as a Python package.
    /// 4. `PATH`.
    ///
    /// The active environment comes before the host interpreter. They are the same
    /// interpreter when dbt is installed into the environment. They differ when dbt is
    /// installed as an isolated tool (`pipx`, `uv tool`), and there the active environment
    /// is the one with the user's packages.
    pub fn find(profile: Option<&str>) -> Result<Self, FindError> {
        let host = HOST.get().map(PathBuf::as_path);
        Self::find_in(profile, host, &ProcessEnvironment)
    }

    /// Records the interpreter that runs dbt, for [`Self::find`]. A Python distribution
    /// of dbt calls this when Python imports its extension module.
    ///
    /// A process has one host. When one is recorded already, this records nothing and
    /// gives `executable` back: the caller decides what a second call means.
    pub fn set_host(executable: PathBuf) -> Result<(), PathBuf> {
        HOST.set(executable)
    }

    /// [`Self::find`], with the interpreter that runs dbt and the environment as arguments.
    fn find_in(
        profile: Option<&str>,
        host: Option<&Path>,
        env: &dyn Environment,
    ) -> Result<Self, FindError> {
        if let Some(value) = profile {
            return from_profile(value, env)
                .map(|path| Self {
                    path,
                    source: Source::Profile,
                })
                .ok_or_else(|| FindError::ProfileNotFound(value.to_string()));
        }

        let mut tried = Vec::new();
        let active = [
            (Source::VirtualEnv, "VIRTUAL_ENV", VENV_INTERPRETER),
            (Source::CondaPrefix, "CONDA_PREFIX", CONDA_INTERPRETER),
        ];
        for (source, variable, relative) in active {
            match env.var(variable) {
                Some(root) => {
                    let path = Path::new(&root).join(relative);
                    if env.is_file(&path) {
                        return Ok(Self { path, source });
                    }
                    tried.push(format!("{source}: no interpreter at {}", path.display()));
                }
                None => tried.push(format!("{source}: not set")),
            }
        }

        match host {
            Some(path) if env.is_file(path) => {
                return Ok(Self {
                    path: path.to_path_buf(),
                    source: Source::Host,
                });
            }
            Some(path) => tried.push(format!(
                "{}: no interpreter at {}",
                Source::Host,
                path.display()
            )),
            None => tried.push(format!("{}: dbt does not run in Python", Source::Host)),
        }

        match PATH_NAMES.iter().find_map(|name| on_path(name, env)) {
            Some(path) => Ok(Self {
                path,
                source: Source::Path,
            }),
            None => {
                tried.push(format!("{}: no {}", Source::Path, PATH_NAMES.join(" or ")));
                Err(FindError::NotFound(tried))
            }
        }
    }
}

fn from_profile(value: &str, env: &dyn Environment) -> Option<PathBuf> {
    let path = Path::new(value);
    if path.components().count() > 1 {
        return env.is_file(path).then(|| path.to_path_buf());
    }
    on_path(value, env).or_else(|| {
        (cfg!(windows) && path.extension().is_none())
            .then(|| on_path(&format!("{value}.exe"), env))
            .flatten()
    })
}

fn on_path(name: &str, env: &dyn Environment) -> Option<PathBuf> {
    let path = env.var("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join(name))
        .find(|candidate| env.is_file(candidate))
}

/// What an interpreter says about itself before it runs anything for dbt.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Report {
    /// `sys.executable`.
    pub executable: String,
    /// `sys.version_info`, most significant part first.
    pub python: Vec<u32>,
    /// The version of each package that dbt asked about, or `None` when the package
    /// cannot be imported.
    pub packages: BTreeMap<String, Option<String>>,
}

impl Report {
    /// The Python version as `major.minor.micro`.
    pub fn python_version(&self) -> String {
        let parts: Vec<String> = self.python.iter().map(u32::to_string).collect();
        parts.join(".")
    }

    /// Checks that this interpreter can run code that needs `packages`.
    ///
    /// Returns every failed requirement, one sentence each. The check covers what dbt itself
    /// needs. A package that only the user's code imports is not checked: that code fails
    /// with the Python traceback.
    pub fn check(&self, packages: &[Package]) -> Result<(), Vec<String>> {
        let mut unmet = Vec::new();

        let python = (
            self.python.first().copied().unwrap_or(0),
            self.python.get(1).copied().unwrap_or(0),
        );
        if python < MIN_PYTHON {
            unmet.push(format!(
                "Python {} is older than {}.{}, the oldest version that dbt supports.",
                self.python_version(),
                MIN_PYTHON.0,
                MIN_PYTHON.1
            ));
        }

        for package in packages {
            let name = package.name;
            let (major, minor) = package.min;
            match self.packages.get(name).and_then(Option::as_deref) {
                None => unmet.push(format!("The package `{name}` is not installed.")),
                Some(found) if major_minor(found) < Some(package.min) => unmet.push(format!(
                    "The package `{name}` {found} is older than {major}.{minor}."
                )),
                Some(_) => {}
            }
        }

        if unmet.is_empty() { Ok(()) } else { Err(unmet) }
    }
}

/// A package that the interpreter must have, and its oldest supported version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Package {
    pub name: &'static str,
    pub min: (u32, u32),
}

/// The first two numbers of a version, such as `(1, 4)` for `1.4.0.dev12`. A missing
/// minor number is `0`. `None` when the version does not start with a number.
fn major_minor(version: &str) -> Option<(u32, u32)> {
    fn leading_number(part: &str) -> Option<u32> {
        let digits = part.len() - part.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        part[..digits].parse().ok()
    }

    let mut parts = version.trim().split('.');
    let major = leading_number(parts.next()?)?;
    let minor = parts.next().and_then(leading_number).unwrap_or(0);
    Some((major, minor))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeSet, HashMap};

    #[derive(Default)]
    struct FakeEnvironment {
        vars: HashMap<&'static str, OsString>,
        files: BTreeSet<PathBuf>,
    }

    impl FakeEnvironment {
        fn var(mut self, name: &'static str, value: impl Into<OsString>) -> Self {
            self.vars.insert(name, value.into());
            self
        }

        fn file(mut self, path: impl Into<PathBuf>) -> Self {
            self.files.insert(path.into());
            self
        }

        /// Sets `PATH` to `directories`.
        fn path(self, directories: &[&str]) -> Self {
            let joined = std::env::join_paths(directories).expect("no separator in a directory");
            self.var("PATH", joined)
        }
    }

    impl Environment for FakeEnvironment {
        fn var(&self, name: &str) -> Option<OsString> {
            self.vars.get(name).cloned()
        }

        fn is_file(&self, path: &Path) -> bool {
            self.files.contains(path)
        }
    }

    fn venv_python(root: &str) -> PathBuf {
        Path::new(root).join(VENV_INTERPRETER)
    }

    fn conda_python(root: &str) -> PathBuf {
        Path::new(root).join(CONDA_INTERPRETER)
    }

    fn on_path_python(directory: &str, index: usize) -> PathBuf {
        Path::new(directory).join(PATH_NAMES[index])
    }

    /// An environment where every source has an interpreter.
    fn everything() -> FakeEnvironment {
        FakeEnvironment::default()
            .var("VIRTUAL_ENV", "/venv")
            .file(venv_python("/venv"))
            .var("CONDA_PREFIX", "/conda")
            .file(conda_python("/conda"))
            .file("/host/python")
            .path(&["/usr/bin"])
            .file(on_path_python("/usr/bin", 0))
            .file("/opt/py/python3.12")
    }

    fn found(
        profile: Option<&str>,
        host: Option<&str>,
        env: &FakeEnvironment,
    ) -> (PathBuf, Source) {
        let found = LocalPythonInterpreter::find_in(profile, host.map(Path::new), env)
            .expect("an interpreter");
        (found.path, found.source)
    }

    #[test]
    fn the_profile_wins_over_every_other_source() {
        let env = everything();
        assert_eq!(
            found(Some("/opt/py/python3.12"), Some("/host/python"), &env),
            (PathBuf::from("/opt/py/python3.12"), Source::Profile)
        );
    }

    #[test]
    fn a_bare_name_in_the_profile_is_searched_on_path() {
        let env = FakeEnvironment::default()
            .path(&["/usr/bin", "/opt/py"])
            .file("/opt/py/python3.12");
        assert_eq!(
            found(Some("python3.12"), None, &env),
            (PathBuf::from("/opt/py/python3.12"), Source::Profile)
        );
    }

    #[test]
    fn a_profile_interpreter_that_does_not_exist_is_an_error_not_a_fallback() {
        let env = everything();
        assert_eq!(
            LocalPythonInterpreter::find_in(
                Some("/missing/python"),
                Some(Path::new("/host/python")),
                &env
            ),
            Err(FindError::ProfileNotFound("/missing/python".to_string()))
        );
        assert_eq!(
            LocalPythonInterpreter::find_in(Some("python9"), None, &env),
            Err(FindError::ProfileNotFound("python9".to_string()))
        );
    }

    #[test]
    fn the_virtual_environment_wins_over_conda_the_host_and_path() {
        let env = everything();
        assert_eq!(
            found(None, Some("/host/python"), &env),
            (venv_python("/venv"), Source::VirtualEnv)
        );
    }

    #[test]
    fn conda_wins_over_the_host_and_path() {
        let env = FakeEnvironment::default()
            .var("CONDA_PREFIX", "/conda")
            .file(conda_python("/conda"))
            .file("/host/python")
            .path(&["/usr/bin"])
            .file(on_path_python("/usr/bin", 0));
        assert_eq!(
            found(None, Some("/host/python"), &env),
            (conda_python("/conda"), Source::CondaPrefix)
        );
    }

    #[test]
    fn an_environment_variable_without_an_interpreter_is_skipped() {
        let env = FakeEnvironment::default()
            .var("VIRTUAL_ENV", "/stale")
            .file("/host/python");
        assert_eq!(
            found(None, Some("/host/python"), &env),
            (PathBuf::from("/host/python"), Source::Host)
        );
    }

    #[test]
    fn the_host_wins_over_path() {
        let env = FakeEnvironment::default()
            .file("/host/python")
            .path(&["/usr/bin"])
            .file(on_path_python("/usr/bin", 0));
        assert_eq!(
            found(None, Some("/host/python"), &env),
            (PathBuf::from("/host/python"), Source::Host)
        );
    }

    #[test]
    fn path_is_searched_in_directory_order_for_the_first_name() {
        let env = FakeEnvironment::default()
            .path(&["/first", "/second"])
            .file(on_path_python("/first", 1))
            .file(on_path_python("/second", 0));
        assert_eq!(
            found(None, None, &env),
            (on_path_python("/second", 0), Source::Path)
        );
    }

    #[test]
    fn path_falls_back_to_the_second_name() {
        let env = FakeEnvironment::default()
            .path(&["/usr/bin"])
            .file(on_path_python("/usr/bin", 1));
        assert_eq!(
            found(None, None, &env),
            (on_path_python("/usr/bin", 1), Source::Path)
        );
    }

    #[test]
    fn no_interpreter_lists_every_source() {
        let env = FakeEnvironment::default()
            .var("VIRTUAL_ENV", "/stale")
            .path(&["/usr/bin"]);
        let error = LocalPythonInterpreter::find_in(None, None, &env).expect_err("no interpreter");
        let FindError::NotFound(tried) = &error else {
            panic!("expected NotFound, got {error:?}");
        };
        assert_eq!(
            tried,
            &[
                format!(
                    "VIRTUAL_ENV: no interpreter at {}",
                    venv_python("/stale").display()
                ),
                "CONDA_PREFIX: not set".to_string(),
                "the interpreter that runs dbt: dbt does not run in Python".to_string(),
                format!("PATH: no {}", PATH_NAMES.join(" or ")),
            ]
        );
        let message = error.to_string();
        assert!(
            message.starts_with("dbt found no Python interpreter. It looked at:\n- VIRTUAL_ENV")
        );
        assert!(message.ends_with("or set `python_executable` in the profile."));
    }

    #[test]
    fn a_second_host_is_refused_and_given_back() {
        assert_eq!(
            LocalPythonInterpreter::set_host(PathBuf::from("/host/python")),
            Ok(())
        );
        assert_eq!(
            LocalPythonInterpreter::set_host(PathBuf::from("/other/python")),
            Err(PathBuf::from("/other/python"))
        );
        assert_eq!(HOST.get(), Some(&PathBuf::from("/host/python")));
    }

    fn report(python: &[u32], duckdb: Option<&str>) -> Report {
        Report {
            executable: "/venv/bin/python".to_string(),
            python: python.to_vec(),
            packages: BTreeMap::from([("duckdb".to_string(), duckdb.map(str::to_string))]),
        }
    }

    const DUCKDB: Package = Package {
        name: "duckdb",
        min: (1, 0),
    };

    #[test]
    fn a_report_deserializes_from_the_json_of_the_interpreter() {
        let json = r#"{"executable": "/venv/bin/python", "python": [3, 12, 4],
                       "packages": {"duckdb": "1.3.2", "pandas": null}}"#;
        let report: Report = serde_json::from_str(json).expect("a report");
        assert_eq!(report.python_version(), "3.12.4");
        assert_eq!(report.packages["duckdb"].as_deref(), Some("1.3.2"));
        assert_eq!(report.packages["pandas"], None);
    }

    #[test]
    fn a_supported_interpreter_passes() {
        assert_eq!(report(&[3, 10, 0], Some("1.0.0")).check(&[DUCKDB]), Ok(()));
        assert_eq!(report(&[3, 14, 1], Some("2.0.1")).check(&[DUCKDB]), Ok(()));
        assert_eq!(report(&[3, 12, 0], None).check(&[]), Ok(()));
    }

    #[test]
    fn an_old_python_fails() {
        assert_eq!(
            report(&[3, 9, 18], Some("1.3.2")).check(&[DUCKDB]),
            Err(vec![
                "Python 3.9.18 is older than 3.10, the oldest version that dbt supports."
                    .to_string()
            ])
        );
    }

    #[test]
    fn a_missing_package_fails() {
        assert_eq!(
            report(&[3, 12, 4], None).check(&[DUCKDB]),
            Err(vec!["The package `duckdb` is not installed.".to_string()])
        );
        let not_asked = Report {
            packages: BTreeMap::new(),
            ..report(&[3, 12, 4], None)
        };
        assert_eq!(
            not_asked.check(&[DUCKDB]),
            Err(vec!["The package `duckdb` is not installed.".to_string()])
        );
    }

    #[test]
    fn an_old_package_fails_and_every_failure_is_reported() {
        assert_eq!(
            report(&[2, 7, 18], Some("0.10.3")).check(&[DUCKDB]),
            Err(vec![
                "Python 2.7.18 is older than 3.10, the oldest version that dbt supports."
                    .to_string(),
                "The package `duckdb` 0.10.3 is older than 1.0.".to_string(),
            ])
        );
    }

    #[test]
    fn major_minor_reads_the_leading_numbers() {
        assert_eq!(major_minor("1.4.0.dev12"), Some((1, 4)));
        assert_eq!(major_minor("2.0.1"), Some((2, 0)));
        assert_eq!(major_minor("1"), Some((1, 0)));
        assert_eq!(major_minor("1.3rc1"), Some((1, 3)));
        assert_eq!(major_minor("unknown"), None);
        assert_eq!(major_minor(""), None);
    }
}
