//! Python models on DuckDB.
//!
//! dbt-duckdb runs a Python model inside the dbt process, on a cursor of the connection
//! that also runs the SQL models:
//! https://github.com/duckdb/dbt-duckdb/blob/67b43f1f86ef6b4252b184ebeb00b750a7e9a513/dbt/adapters/duckdb/environments/local.py#L87
//!
//! Here the model runs in a worker: a Python interpreter of the user
//! ([`LocalPythonInterpreter::find`]) on the script `runner.py`. The database stays in this
//! process, and a DuckDB database is not visible to a second process, so the worker asks
//! for every read and write of it. Requests and replies are JSON lines on the worker's
//! stdout and stdin, and the data moves in Parquet files in a temporary directory.
//!
//! Every statement of a request runs on the connection of the materialization, so the
//! model's table is created in the materialization's transaction, as in dbt-duckdb.
//!
//! A Python model is code of the project that runs on this machine, with the environment
//! and the files of dbt. A host that must not run it turns [`LOCAL_PYTHON_MODELS`] off,
//! and then nothing here starts an interpreter.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use dbt_adapter_core::AdapterType;
use dbt_adapter_sql::ident::duckdb::Ident;
use dbt_adapter_sql::literal::quote_string_literal;
use dbt_adbc::QueryCtx;
use dbt_common::cancellation::CancellationToken;
use dbt_common::tracing::dbt_emit::emit_info_log_message;
use dbt_common::{AdapterError, AdapterErrorKind, AdapterResult};
use dbt_flags::{LOCAL_PYTHON_MODELS, ProjectFlags};
use dbt_python_interpreter::{LocalPythonInterpreter, PROFILE_KEY, Package, Report};
use minijinja::{State, Value};
use serde::{Deserialize, Serialize};

use crate::AdapterResponse;
use crate::adapter::adapter_impl::AdapterImpl;
use crate::connection::ConnectionGuard;
use crate::engine::AdapterEngine;

/// The script that the interpreter runs.
const RUNNER: &str = include_str!("runner.py");

/// What the worker imports for itself. 1.0 is the first DuckDB with a stable Python API.
pub const PACKAGES: &[Package] = &[Package {
    name: "duckdb",
    min: (1, 0),
}];

/// How often a wait for the worker looks at the cancellation token.
const CANCELLATION_POLL: Duration = Duration::from_millis(100);

/// How long a worker that has nothing more to do can take to exit before dbt kills it.
const EXIT_GRACE: Duration = Duration::from_secs(5);

/// How many lines of the worker's output an error quotes when the worker stops without
/// a traceback.
const OUTPUT_TAIL: usize = 20;

/// What dbt sends after it accepted the worker's [`Report`].
#[derive(Serialize)]
struct Job<'a> {
    /// The file with the compiled model.
    model: &'a Path,
    /// The name of the Python module that the model is loaded as.
    identifier: &'a str,
    /// Where the worker writes its Parquet files.
    directory: &'a Path,
}

/// A message of the worker after the [`Report`].
#[derive(Debug, PartialEq, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    /// `dbt.ref` or `dbt.source`: write the relation to a Parquet file.
    Export { relation: String },
    /// `con.register(name, df)` of the materialization macro: make the Parquet file at
    /// `path` readable under `name`.
    Register { name: String, path: String },
    /// `con.execute(sql)` of the materialization macro.
    Execute { sql: String },
    /// `con.unregister(name)` of the materialization macro.
    Unregister { name: String },
    /// The model is materialized.
    Done,
    /// The model raised.
    Failed { traceback: String },
}

/// Runs a Python model in a worker and creates its table through `conn`.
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
    let project = ProjectFlagOverrides(engine.behavior_flag_overrides());
    if !LOCAL_PYTHON_MODELS.resolve_with_project(&project).value {
        return Err(turned_off());
    }

    let identifier = model
        .get_attr("alias")
        .ok()
        .and_then(|alias| alias.as_str().map(str::to_string))
        .ok_or_else(|| AdapterError::new(AdapterErrorKind::Internal, "alias is required"))?;

    let profile = adapter.get_db_config(PROFILE_KEY);
    let directory = work_directory()?;
    let (_, mut worker) = start(profile.as_deref(), directory.path(), &token)?;

    let model_path = directory.path().join("model.py");
    std::fs::write(&model_path, compiled_code.trim_start())?;
    worker.send(&Job {
        model: &model_path,
        identifier: &identifier,
        directory: directory.path(),
    })?;

    let mut exports = 0;
    loop {
        let Some(line) = worker.next_line(&token)? else {
            return Err(worker.stopped());
        };
        let request: Request = serde_json::from_str(&line).map_err(|error| {
            AdapterError::new(
                AdapterErrorKind::Internal,
                format!("The Python worker sent a message that dbt cannot read ({error}): {line}"),
            )
        })?;

        let mut reply = serde_json::Map::new();
        let sql = match request {
            Request::Done => break,
            Request::Failed { traceback } => {
                return Err(AdapterError::new(
                    AdapterErrorKind::SqlExecution,
                    format!("Python model failed:\n{}", traceback.trim_end()),
                ));
            }
            Request::Export { relation } => {
                let path = directory.path().join(format!("in_{exports}.parquet"));
                exports += 1;
                let path = path.to_string_lossy().into_owned();
                let sql = export_sql(&relation, &path);
                reply.insert("path".to_string(), path.into());
                sql
            }
            Request::Register { name, path } => register_sql(&name, &path),
            Request::Execute { sql } => sql,
            Request::Unregister { name } => unregister_sql(&name),
        };

        let result = adapter
            .stmt(Arc::clone(engine), Some(state), conn, ctx, &sql)
            .run(token.clone());
        match result {
            Ok(_) => worker.send(&reply)?,
            Err(error) if error.kind() == AdapterErrorKind::Cancelled => return Err(error),
            // The model sees the failure as a Python exception. It can handle the
            // exception; when it does not, the worker reports the traceback.
            Err(error) => worker.send(&serde_json::json!({ "error": error.to_string() }))?,
        }
    }

    worker.finish(&token)?;
    Ok(AdapterResponse::new().with_message("OK"))
}

/// Finds the interpreter, starts a worker in `directory` and checks the worker's report.
/// The worker then waits for a [`Job`].
fn start(
    profile: Option<&str>,
    directory: &Path,
    token: &CancellationToken,
) -> AdapterResult<((LocalPythonInterpreter, Report), Worker)> {
    let interpreter = LocalPythonInterpreter::find(profile)
        .map_err(|error| AdapterError::new(AdapterErrorKind::Configuration, error.to_string()))?;

    let runner_path = directory.join("runner.py");
    std::fs::write(&runner_path, RUNNER)?;
    let mut worker = Worker::spawn(&interpreter.path, &runner_path)?;
    let report = worker.accept_report(&interpreter, token)?;
    Ok(((interpreter, report), worker))
}

/// The boolean entries of the `flags:` of the root project, as the engine keeps them.
struct ProjectFlagOverrides<'a>(&'a BTreeMap<String, bool>);

impl ProjectFlags for ProjectFlagOverrides<'_> {
    fn value(&self, name: &str) -> Option<bool> {
        self.0.get(name).copied()
    }

    fn beta_features(&self, _: &mut dyn FnMut(&str, Option<bool>)) {}
}

/// The error where [`LOCAL_PYTHON_MODELS`] is off.
fn turned_off() -> AdapterError {
    AdapterError::new(
        AdapterErrorKind::NotSupported,
        format!(
            "dbt does not run Python models on this machine: `{}` is off.",
            LOCAL_PYTHON_MODELS.name
        ),
    )
}

/// A temporary directory that only this user can read: it holds copies of the model's
/// inputs and of its result.
fn work_directory() -> AdapterResult<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("dbt-python-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    Ok(builder.tempdir()?)
}

/// `relation` is the rendered name that the compiled model passes to `dbt.ref` or
/// `dbt.source`. It is SQL already, quoted by the relation that rendered it.
fn export_sql(relation: &str, path: &str) -> String {
    format!(
        "COPY (SELECT * FROM {relation}) TO {} (FORMAT parquet)",
        quote_string_literal(path, AdapterType::DuckDB)
    )
}

/// A temporary view: the connection of the materialization sees it, and no other does.
fn register_sql(name: &str, path: &str) -> String {
    format!(
        "CREATE OR REPLACE TEMP VIEW {} AS SELECT * FROM read_parquet({})",
        Ident::from_unquoted(name),
        quote_string_literal(path, AdapterType::DuckDB)
    )
}

fn unregister_sql(name: &str) -> String {
    format!("DROP VIEW IF EXISTS {}", Ident::from_unquoted(name))
}

/// What the reader threads of a [`Worker`] send.
enum Event {
    /// A line of the worker's stdout: a message of the protocol.
    Message(String),
    /// A line of the worker's stderr: what the model printed, or a Python error.
    Output(String),
    /// The worker closed its stdout.
    Closed,
}

/// The interpreter process that runs one model.
struct Worker {
    child: Child,
    /// `None` after [`Worker::wait`] closed it.
    stdin: Option<ChildStdin>,
    events: Receiver<Event>,
    /// The last lines of the worker's stderr.
    output: VecDeque<String>,
}

impl Worker {
    fn spawn(interpreter: &Path, runner: &Path) -> AdapterResult<Self> {
        let mut child = Command::new(interpreter)
            .arg(runner)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| {
                AdapterError::new(
                    AdapterErrorKind::Configuration,
                    format!(
                        "dbt cannot start the Python interpreter {}: {error}",
                        interpreter.display()
                    ),
                )
            })?;

        let (sender, events) = mpsc::channel();
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        read_lines(stdout, sender.clone(), Event::Message, Some(Event::Closed));
        read_lines(stderr, sender, Event::Output, None);

        Ok(Self {
            stdin: child.stdin.take(),
            child,
            events,
            output: VecDeque::new(),
        })
    }

    /// Reads the worker's report and checks that this interpreter can run a model.
    fn accept_report(
        &mut self,
        interpreter: &LocalPythonInterpreter,
        token: &CancellationToken,
    ) -> AdapterResult<Report> {
        let described = format!(
            "The Python interpreter {} (from {})",
            interpreter.path.display(),
            interpreter.source
        );
        let report = self
            .next_line(token)?
            .and_then(|line| serde_json::from_str::<Report>(&line).ok());
        let Some(report) = report else {
            let stopped = self.stopped();
            return Err(AdapterError::new(
                AdapterErrorKind::Configuration,
                format!(
                    "{described} did not start the dbt worker. {}",
                    stopped.message()
                ),
            ));
        };
        report.check(PACKAGES).map_err(|unmet| {
            AdapterError::new(
                AdapterErrorKind::Configuration,
                format!(
                    "{described} cannot run Python models:\n- {}\nInstall what is missing in \
                     that environment, or set `{PROFILE_KEY}` in the profile to another \
                     interpreter.",
                    unmet.join("\n- ")
                ),
            )
        })?;
        Ok(report)
    }

    fn send(&mut self, message: &impl Serialize) -> AdapterResult<()> {
        let mut line = serde_json::to_vec(message)?;
        line.push(b'\n');
        let stdin = self
            .stdin
            .as_mut()
            .expect("stdin is open until the worker is waited for");
        stdin.write_all(&line)?;
        stdin.flush()?;
        Ok(())
    }

    /// The next message of the worker, or `None` when the worker closed its stdout.
    /// Logs what the model printed in the meantime.
    fn next_line(&mut self, token: &CancellationToken) -> AdapterResult<Option<String>> {
        loop {
            match self.events.recv_timeout(CANCELLATION_POLL) {
                Ok(Event::Message(line)) => return Ok(Some(line)),
                Ok(Event::Output(line)) => self.log_output(line),
                Ok(Event::Closed) | Err(RecvTimeoutError::Disconnected) => return Ok(None),
                Err(RecvTimeoutError::Timeout) if token.is_cancelled() => {
                    return Err(AdapterError::new(
                        AdapterErrorKind::Cancelled,
                        "The Python model was cancelled",
                    ));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn log_output(&mut self, line: String) {
        emit_info_log_message(&line);
        if self.output.len() == OUTPUT_TAIL {
            self.output.pop_front();
        }
        self.output.push_back(line);
    }

    /// The worker reported that the model is materialized: waits for it to exit.
    fn finish(mut self, token: &CancellationToken) -> AdapterResult<()> {
        while self.next_line(token)?.is_some() {}
        self.wait();
        Ok(())
    }

    /// The error for a worker that closed its stdout before the model was done.
    fn stopped(&mut self) -> AdapterError {
        let status = self.wait();
        let mut message = format!(
            "The Python worker stopped before the model was done ({}).",
            describe(status)
        );
        if !self.output.is_empty() {
            message.push_str(" Its last output:");
            for line in &self.output {
                message.push('\n');
                message.push_str(line);
            }
        }
        AdapterError::new(AdapterErrorKind::SqlExecution, message)
    }

    /// Waits for the worker to exit and logs the rest of its output. Kills a worker
    /// that does not exit by itself.
    fn wait(&mut self) -> Option<ExitStatus> {
        // The worker exits when it reads the end of its stdin.
        self.stdin = None;
        let deadline = Instant::now() + EXIT_GRACE;
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => std::thread::sleep(CANCELLATION_POLL),
                Ok(None) | Err(_) => {
                    let _ = self.child.kill();
                    break self.child.wait().ok();
                }
            }
        };
        // The pipes can outlive the worker, in a process that the model started. Read
        // what is there and do not wait for them to close.
        while let Ok(event) = self.events.recv_timeout(CANCELLATION_POLL) {
            if let Event::Output(line) = event {
                self.log_output(line);
            }
        }
        status
    }
}

impl Drop for Worker {
    /// Stops a worker that is still running: after an error, or a cancellation.
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn describe(status: Option<ExitStatus>) -> String {
    match status {
        Some(status) => status.to_string(),
        None => "unknown exit status".to_string(),
    }
}

/// Sends each line of `stream` as an event, from a thread of its own, and `end` when
/// the stream closes. The thread ends with the stream.
fn read_lines(
    stream: impl Read + Send + 'static,
    sender: Sender<Event>,
    event: fn(String) -> Event,
    end: Option<Event>,
) {
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { break };
            if sender.send(event(line)).is_err() {
                return;
            }
        }
        if let Some(end) = end {
            let _ = sender.send(end);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_deserialize_from_the_lines_of_the_runner() {
        let request = |line: &str| serde_json::from_str::<Request>(line).expect("a request");
        assert_eq!(
            request(r#"{"op": "export", "relation": "\"dev\".\"main\".\"up\""}"#),
            Request::Export {
                relation: r#""dev"."main"."up""#.to_string()
            }
        );
        assert_eq!(
            request(r#"{"op": "register", "name": "df", "path": "/tmp/out_0.parquet"}"#),
            Request::Register {
                name: "df".to_string(),
                path: "/tmp/out_0.parquet".to_string()
            }
        );
        assert_eq!(
            request(r#"{"op": "execute", "sql": "create table t as select * from df"}"#),
            Request::Execute {
                sql: "create table t as select * from df".to_string()
            }
        );
        assert_eq!(
            request(r#"{"op": "unregister", "name": "df"}"#),
            Request::Unregister {
                name: "df".to_string()
            }
        );
        assert_eq!(request(r#"{"op": "done"}"#), Request::Done);
        assert_eq!(
            request(r#"{"op": "failed", "traceback": "Traceback"}"#),
            Request::Failed {
                traceback: "Traceback".to_string()
            }
        );
        assert!(serde_json::from_str::<Request>(r#"{"op": "drop_database"}"#).is_err());
    }

    #[test]
    fn the_job_serializes_to_one_json_line() {
        let job = Job {
            model: Path::new("/tmp/work/model.py"),
            identifier: "my_model",
            directory: Path::new("/tmp/work"),
        };
        assert_eq!(
            serde_json::to_string(&job).expect("a job"),
            r#"{"model":"/tmp/work/model.py","identifier":"my_model","directory":"/tmp/work"}"#
        );
    }

    #[test]
    fn export_keeps_the_rendered_relation_and_quotes_the_path() {
        assert_eq!(
            export_sql(r#""dev"."main"."up""#, "/tmp/it's/in_0.parquet"),
            r#"COPY (SELECT * FROM "dev"."main"."up") TO '/tmp/it''s/in_0.parquet' (FORMAT parquet)"#
        );
    }

    #[test]
    fn register_and_unregister_quote_the_name() {
        assert_eq!(
            register_sql(
                r#"__dbt_python_model_df_my"model"#,
                "/tmp/it's/out_0.parquet"
            ),
            r#"CREATE OR REPLACE TEMP VIEW "__dbt_python_model_df_my""model" AS SELECT * FROM read_parquet('/tmp/it''s/out_0.parquet')"#
        );
        assert_eq!(
            unregister_sql("__dbt_python_model_df_my_model"),
            r#"DROP VIEW IF EXISTS "__dbt_python_model_df_my_model""#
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
