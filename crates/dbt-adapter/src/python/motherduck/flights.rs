//! The `MD_*_FLIGHT` SQL functions: create or update a Flight, run it and wait for it.

use std::time::{Duration, Instant};

use arrow::array::Array;
use arrow::util::display::{ArrayFormatter, FormatOptions};
use arrow_array::RecordBatch;
use dbt_adapter_core::AdapterType;
use dbt_adapter_sql::literal::quote_string_literal;
use dbt_common::cancellation::CancellationToken;
use dbt_common::tracing::dbt_emit::emit_debug_log_message;
use dbt_common::{AdapterError, AdapterErrorKind, AdapterResult};
use dbt_schemas::schemas::profiles::MotherDuckFlightConfig;

const DEFAULT_LOG_URL: &str = "https://app.motherduck.com/flights/{flight_id}/runs/{run_number}";
const DEFAULT_TIMEOUT_SEC: u64 = 3600;
const DEFAULT_POLL_INTERVAL_SEC: f64 = 2.0;
const MIN_POLL_INTERVAL_SEC: f64 = 0.1;
const MAX_POLL_INTERVAL_SEC: f64 = 3600.0;

/// How often a wait for the run looks at the cancellation token.
const CANCELLATION_POLL: Duration = Duration::from_millis(100);

/// How long dbt waits for a cancelled run to stop. A run that still writes after dbt
/// dropped the staging table creates the table again.
const STOP_WAIT_AFTER_TIMEOUT: Duration = Duration::from_secs(60);
const STOP_WAIT_AFTER_CANCEL: Duration = Duration::from_secs(10);

/// How many Flights one `MD_LIST_FLIGHTS` call returns.
pub(super) const LIST_PAGE: usize = 200;

pub(super) type Rows = Vec<Vec<Option<String>>>;

/// The fields of a Flight that dbt sets. MotherDuck makes a new version of the Flight
/// when one of them changes.
pub(super) struct FlightSpec {
    pub(super) source: String,
    pub(super) requirements: String,
    pub(super) instance_type: Option<String>,
    pub(super) access_token_name: Option<String>,
    pub(super) max_runtime_sec: Option<i64>,
}

impl FlightSpec {
    /// The name, the value and the SQL of each field. A field that is not set is left
    /// out: MotherDuck reports its default for it, which never equals "not set".
    pub(super) fn fields(&self) -> Vec<(&'static str, String, String)> {
        let text = |name, value: &str| (name, value.to_string(), literal(value));
        let mut fields = vec![
            text("source_code", &self.source),
            text("requirements_txt", &self.requirements),
        ];
        if let Some(name) = &self.access_token_name {
            fields.push(text("access_token_name", name));
        }
        if let Some(seconds) = self.max_runtime_sec {
            fields.push(("max_runtime_sec", seconds.to_string(), seconds.to_string()));
        }
        if let Some(instance_type) = &self.instance_type {
            fields.push(text("instance_type", instance_type));
        }
        fields
    }

    pub(super) fn sql_args(&self) -> String {
        self.fields()
            .into_iter()
            .map(|(name, _, literal)| format!("{name} := {literal}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The `MD_*_FLIGHT` calls of one model. `query` runs a statement and returns its rows.
pub(super) struct Flights<'a, Q> {
    pub(super) query: Q,
    pub(super) config: &'a MotherDuckFlightConfig,
    pub(super) token: &'a CancellationToken,
}

impl<Q> Flights<'_, Q>
where
    Q: FnMut(&str, &CancellationToken) -> AdapterResult<Rows>,
{
    fn query(&mut self, sql: &str) -> AdapterResult<Rows> {
        (self.query)(sql, self.token)
    }

    /// Creates the Flight, or updates it when a field changed. Returns the Flight's id.
    pub(super) fn upsert(&mut self, name: &str, spec: &FlightSpec) -> AdapterResult<String> {
        let flight_id = match self.find(name)? {
            Some(flight_id) => flight_id,
            None => match self.create(name, spec)? {
                Some(flight_id) => return Ok(flight_id),
                // Another dbt run created it after the lookup, or it is another user's.
                None => self.find(name)?.ok_or_else(|| {
                    AdapterError::from_config(format!(
                        "A MotherDuck Flight named '{name}' already exists but is not yours, so \
                         this model cannot run on it. Override the `motherduck__flight_name` \
                         macro to give the Flights of this project other names."
                    ))
                })?,
            },
        };
        if self.is_current(&flight_id, spec)? {
            emit_debug_log_message(format!("MotherDuck Flight {name} is up to date"));
            return Ok(flight_id);
        }
        let sql = format!(
            "SELECT flight_id FROM MD_UPDATE_FLIGHT(flight_id := {}, {})",
            literal(&flight_id),
            spec.sql_args()
        );
        self.query(&sql)?;
        emit_debug_log_message(format!("Updated MotherDuck Flight {name} ({flight_id})"));
        Ok(flight_id)
    }

    /// `None` when a Flight with this name exists.
    fn create(&mut self, name: &str, spec: &FlightSpec) -> AdapterResult<Option<String>> {
        let sql = format!(
            "SELECT flight_id FROM MD_CREATE_FLIGHT(name := {}, {})",
            literal(name),
            spec.sql_args()
        );
        match self.query(&sql) {
            Ok(rows) => {
                let flight_id = first_cell(&rows)
                    .ok_or_else(|| unexpected("MD_CREATE_FLIGHT returned no flight_id"))?;
                emit_debug_log_message(format!("Created MotherDuck Flight {name} ({flight_id})"));
                Ok(Some(flight_id))
            }
            Err(err)
                if err
                    .message()
                    .to_ascii_lowercase()
                    .contains("already exists") =>
            {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    /// The id of the user's own Flight with this name. Only the owner can run a Flight.
    fn find(&mut self, name: &str) -> AdapterResult<Option<String>> {
        let mut offset = 0;
        loop {
            // `limit` and `offset` are reserved words.
            let rows = self.query(&format!(
                "SELECT flight_id, flight_name FROM MD_LIST_FLIGHTS(\"limit\" := {LIST_PAGE}, \
                 \"offset\" := {offset}, owner_only := true)"
            ))?;
            for row in &rows {
                if let [Some(flight_id), Some(flight_name)] = row.as_slice()
                    && flight_name == name
                {
                    return Ok(Some(flight_id.clone()));
                }
            }
            if rows.len() < LIST_PAGE {
                return Ok(None);
            }
            offset += LIST_PAGE;
        }
    }

    /// Whether the current version of the Flight has every field of `spec`.
    fn is_current(&mut self, flight_id: &str, spec: &FlightSpec) -> AdapterResult<bool> {
        let flight_id = literal(flight_id);
        // Two queries: these functions take no subquery as an argument.
        let current = self.query(&format!(
            "SELECT current_version FROM MD_GET_FLIGHT(flight_id := {flight_id})"
        ))?;
        let Some(version) = first_cell(&current).and_then(|value| value.parse::<i64>().ok()) else {
            return Ok(false);
        };
        let (columns, expected): (Vec<_>, Vec<_>) = spec
            .fields()
            .into_iter()
            .map(|(name, value, _)| (name, Some(value)))
            .unzip();
        let rows = self.query(&format!(
            "SELECT {} FROM MD_GET_FLIGHT_VERSION(flight_id := {flight_id}, version_number := {version})",
            columns.join(", ")
        ))?;
        Ok(rows.first() == Some(&expected))
    }

    /// Starts a run and waits until it succeeds. Returns the run's number.
    pub(super) fn run(&mut self, name: &str, flight_id: &str) -> AdapterResult<i64> {
        let rows = self.query(&format!(
            "SELECT run_number FROM MD_RUN_FLIGHT(flight_id := {})",
            literal(flight_id)
        ))?;
        let run_number = first_cell(&rows)
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| unexpected("MD_RUN_FLIGHT returned no run_number"))?;
        emit_debug_log_message(format!(
            "MotherDuck Flight {name} ({flight_id}) started run {run_number}"
        ));

        let timeout_sec = self.config.timeout_sec.unwrap_or(DEFAULT_TIMEOUT_SEC);
        let started = Instant::now();
        loop {
            let status = match self.status(flight_id, run_number, self.token) {
                Err(_) if self.token.is_cancelled() => {
                    return Err(self.cancelled(name, flight_id, run_number));
                }
                status => status?,
            };
            if status.succeeded() {
                return Ok(run_number);
            }
            if status.ended() {
                return Err(AdapterError::new(
                    AdapterErrorKind::SqlExecution,
                    format!(
                        "Python model failed on MotherDuck Flight '{name}' (run {run_number}, \
                         status {}, exit code {}).\n{}",
                        status.name,
                        status.exit_code.as_deref().unwrap_or("unknown"),
                        self.log_pointer(flight_id, run_number)
                    ),
                ));
            }
            if started.elapsed() > Duration::from_secs(timeout_sec) {
                let outcome = self.cancel(flight_id, run_number, STOP_WAIT_AFTER_TIMEOUT);
                return Err(AdapterError::new(
                    AdapterErrorKind::SqlExecution,
                    format!(
                        "Timed out after {timeout_sec}s waiting for MotherDuck Flight '{name}' \
                         (run {run_number}, last status {}). {outcome} Raise `timeout_sec` in \
                         the `flights` block of the profile if the model needs longer.\n{}",
                        status.name,
                        self.log_pointer(flight_id, run_number)
                    ),
                ));
            }
            if !self.sleep() {
                return Err(self.cancelled(name, flight_id, run_number));
            }
        }
    }

    fn status(
        &mut self,
        flight_id: &str,
        run_number: i64,
        token: &CancellationToken,
    ) -> AdapterResult<RunStatus> {
        let sql = format!(
            "SELECT status, exit_code FROM MD_GET_FLIGHT_RUN(flight_id := {}, run_number := {run_number})",
            literal(flight_id)
        );
        let rows = (self.query)(&sql, token)?;
        let name = first_cell(&rows)
            .ok_or_else(|| unexpected("MD_GET_FLIGHT_RUN returned no status for the run"))?;
        Ok(RunStatus {
            // MotherDuck documents both `SUCCEEDED` and `RUN_STATUS_SUCCEEDED`.
            name: name
                .strip_prefix("RUN_STATUS_")
                .unwrap_or(&name)
                .to_string(),
            exit_code: rows[0].get(1).cloned().flatten(),
        })
    }

    fn poll_interval(&self) -> Duration {
        let seconds = self
            .config
            .poll_interval_sec
            .filter(|seconds| seconds.is_finite())
            .unwrap_or(DEFAULT_POLL_INTERVAL_SEC);
        Duration::from_secs_f64(seconds.clamp(MIN_POLL_INTERVAL_SEC, MAX_POLL_INTERVAL_SEC))
    }

    /// Waits one poll interval. `false` when dbt was cancelled.
    fn sleep(&self) -> bool {
        let deadline = Instant::now() + self.poll_interval();
        loop {
            if self.token.is_cancelled() {
                return false;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(CANCELLATION_POLL));
        }
    }

    /// Stops the run after dbt was cancelled: it would create the table after dbt exited.
    fn cancelled(&mut self, name: &str, flight_id: &str, run_number: i64) -> AdapterError {
        let outcome = self.cancel(flight_id, run_number, STOP_WAIT_AFTER_CANCEL);
        AdapterError::new(
            AdapterErrorKind::Cancelled,
            format!("Cancelled while MotherDuck Flight '{name}' ran (run {run_number}). {outcome}"),
        )
    }

    /// Cancels the run and waits until it stopped. Returns what happened, for an error.
    fn cancel(&mut self, flight_id: &str, run_number: i64, wait: Duration) -> &'static str {
        // The token of dbt can be cancelled already, and then it rejects every statement.
        let token = CancellationToken::never_cancels();
        let sql = format!(
            "SELECT * FROM MD_CANCEL_FLIGHT_RUN(flight_id := {}, run_number := {run_number})",
            literal(flight_id)
        );
        if let Err(err) = (self.query)(&sql, &token) {
            emit_debug_log_message(format!("Could not cancel run {run_number}: {err}"));
            return "dbt could not cancel the run, and it may still be going.";
        }
        let deadline = Instant::now() + wait;
        loop {
            if self
                .status(flight_id, run_number, &token)
                .is_ok_and(|status| status.ended())
            {
                return "The run was cancelled.";
            }
            if Instant::now() > deadline {
                return "dbt cancelled the run, but it did not stop yet and may still create its table.";
            }
            std::thread::sleep(self.poll_interval().min(Duration::from_secs(1)));
        }
    }

    /// Where the run's log is, and its last lines if the profile asks for them. The log
    /// has the output of the package install, so an error does not quote it by default.
    fn log_pointer(&mut self, flight_id: &str, run_number: i64) -> String {
        let url = self
            .config
            .log_url_template
            .as_deref()
            .unwrap_or(DEFAULT_LOG_URL)
            .replace("{flight_id}", flight_id)
            .replace("{run_number}", &run_number.to_string());
        let mut pointer = format!("Logs: {url}");
        let limit = self.config.log_lines.unwrap_or(0);
        if limit > 0 {
            let rows = self.query(&format!(
                "SELECT line FROM MD_GET_FLIGHT_LOGS(flight_id := {}, run_number := {run_number}, \
                 \"limit\" := {limit}, \"order\" := 'desc') ORDER BY line_number",
                literal(flight_id)
            ));
            match rows {
                Ok(rows) => {
                    for line in rows.into_iter().flatten().flatten() {
                        pointer.push('\n');
                        pointer.push_str(&line);
                    }
                }
                Err(err) => pointer.push_str(&format!("\n(dbt could not read the log: {err})")),
            }
        }
        pointer
    }
}

struct RunStatus {
    name: String,
    exit_code: Option<String>,
}

impl RunStatus {
    fn succeeded(&self) -> bool {
        self.name == "SUCCEEDED"
    }

    fn ended(&self) -> bool {
        matches!(self.name.as_str(), "SUCCEEDED" | "FAILED" | "CANCELLED")
    }
}

pub(super) fn rows_as_strings(batch: &RecordBatch) -> AdapterResult<Rows> {
    let options = FormatOptions::default();
    let columns = batch
        .columns()
        .iter()
        .map(|column| Ok((column, ArrayFormatter::try_new(column.as_ref(), &options)?)))
        .collect::<Result<Vec<_>, arrow_schema::ArrowError>>()
        .map_err(|err| unexpected(err.to_string()))?;
    Ok((0..batch.num_rows())
        .map(|row| {
            columns
                .iter()
                .map(|(column, format)| column.is_valid(row).then(|| format.value(row).to_string()))
                .collect()
        })
        .collect())
}

fn first_cell(rows: &Rows) -> Option<String> {
    rows.first()?.first()?.clone()
}

fn literal(value: &str) -> String {
    quote_string_literal(value, AdapterType::MotherDuck)
}

pub(super) fn unexpected(message: impl Into<String>) -> AdapterError {
    AdapterError::new(AdapterErrorKind::UnexpectedResult, message)
}
