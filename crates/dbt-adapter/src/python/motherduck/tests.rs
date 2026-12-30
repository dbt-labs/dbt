use std::cell::RefCell;

use dbt_common::AdapterErrorKind;
use dbt_common::cancellation::CancellationTokenSource;
use serde_json::json;

use super::flights::{LIST_PAGE, Rows, unexpected};
use super::*;

/// Answers the `MD_*_FLIGHT` calls of one Flight.
#[derive(Default)]
struct Server {
    /// The names that `MD_LIST_FLIGHTS` returns, for each call. The last one repeats.
    listed: Vec<Vec<&'static str>>,
    create_error: Option<String>,
    /// The fields of the current version.
    version: Vec<String>,
    /// The status that each `MD_GET_FLIGHT_RUN` returns. The last one repeats.
    statuses: Vec<&'static str>,
    cancel_fails: bool,
    calls: RefCell<Vec<String>>,
}

impl Server {
    fn called(&self, function: &str) -> usize {
        let call = format!("{function}(");
        let calls = self.calls.borrow();
        calls.iter().filter(|sql| sql.contains(&call)).count()
    }

    fn answer(&self, sql: &str, token: &CancellationToken) -> AdapterResult<Rows> {
        if token.is_cancelled() {
            return Err(AdapterError::new(AdapterErrorKind::Cancelled, "cancelled"));
        }
        self.calls.borrow_mut().push(sql.to_string());
        let row = |cells: &[&str]| vec![cells.iter().map(|cell| Some(cell.to_string())).collect()];
        let function = sql
            .split("FROM ")
            .nth(1)
            .and_then(|rest| rest.split('(').next())
            .expect("a Flight function");
        Ok(match function {
            "MD_LIST_FLIGHTS" => {
                let call = self.called(function).min(self.listed.len());
                let names = call.checked_sub(1).map(|call| &self.listed[call]);
                names
                    .into_iter()
                    .flatten()
                    .map(|name| vec![Some(format!("id-{name}")), Some(name.to_string())])
                    .collect()
            }
            "MD_CREATE_FLIGHT" => match &self.create_error {
                Some(error) => {
                    return Err(AdapterError::new(
                        AdapterErrorKind::Driver,
                        format!("Failed to execute query '{sql}': {error}"),
                    ));
                }
                None => row(&["id-new"]),
            },
            "MD_UPDATE_FLIGHT" => row(&["id-menu"]),
            "MD_GET_FLIGHT" => row(&["4"]),
            "MD_GET_FLIGHT_VERSION" => {
                vec![self.version.iter().cloned().map(Some).collect()]
            }
            "MD_RUN_FLIGHT" => row(&["7"]),
            "MD_GET_FLIGHT_RUN" => {
                let call = self.called(function).min(self.statuses.len());
                match call.checked_sub(1) {
                    Some(call) => row(&[self.statuses[call], "1"]),
                    None => vec![],
                }
            }
            "MD_CANCEL_FLIGHT_RUN" if self.cancel_fails => {
                return Err(unexpected("the run has ended"));
            }
            "MD_CANCEL_FLIGHT_RUN" => vec![],
            "MD_GET_FLIGHT_LOGS" => vec![vec![Some("line 1".into())], vec![Some("line 2".into())]],
            other => panic!("unexpected call of {other}"),
        })
    }

    fn upsert(&self, spec: &FlightSpec) -> AdapterResult<String> {
        self.flights(&fast(), &CancellationToken::never_cancels(), |flights| {
            flights.upsert("menu", spec)
        })
    }

    fn run(&self, config: &MotherDuckFlightConfig) -> AdapterResult<i64> {
        self.flights(config, &CancellationToken::never_cancels(), |flights| {
            flights.run("menu", "id-menu")
        })
    }

    fn flights<T>(
        &self,
        config: &MotherDuckFlightConfig,
        token: &CancellationToken,
        test: impl FnOnce(
            &mut Flights<'_, &dyn Fn(&str, &CancellationToken) -> AdapterResult<Rows>>,
        ) -> T,
    ) -> T {
        let query = |sql: &str, token: &CancellationToken| self.answer(sql, token);
        test(&mut Flights {
            query: &query,
            config,
            token,
        })
    }
}

fn fast() -> MotherDuckFlightConfig {
    MotherDuckFlightConfig {
        poll_interval_sec: Some(0.0),
        ..Default::default()
    }
}

fn spec() -> FlightSpec {
    FlightSpec {
        source: "print('a')".into(),
        requirements: "duckdb==2.0.1\n".into(),
        instance_type: Some("F4".into()),
        access_token_name: None,
        max_runtime_sec: Some(30),
    }
}

fn stored(spec: &FlightSpec) -> Vec<String> {
    spec.fields()
        .into_iter()
        .map(|(_, value, _)| value)
        .collect()
}

fn model(config: serde_json::Value) -> Value {
    Value::from_serialize(json!({ "config": config }))
}

#[test]
fn a_new_flight_is_created() {
    let server = Server::default();
    assert_eq!(server.upsert(&spec()).unwrap(), "id-new");
    let calls = server.calls.borrow();
    assert!(
        calls[1].contains(
            "MD_CREATE_FLIGHT(name := 'menu', source_code := 'print(''a'')', \
             requirements_txt := 'duckdb==2.0.1\n', max_runtime_sec := 30, instance_type := 'F4')"
        ),
        "{}",
        calls[1]
    );
}

#[test]
fn a_flight_is_updated_only_when_a_field_changed() {
    let mut server = Server {
        listed: vec![vec!["other", "menu"]],
        version: stored(&spec()),
        ..Default::default()
    };
    assert_eq!(server.upsert(&spec()).unwrap(), "id-menu");
    assert_eq!(server.called("MD_UPDATE_FLIGHT"), 0);

    for field in 0..server.version.len() {
        server.version = stored(&spec());
        server.version[field] = "old".into();
        server.calls.borrow_mut().clear();
        assert_eq!(server.upsert(&spec()).unwrap(), "id-menu");
        assert_eq!(server.called("MD_UPDATE_FLIGHT"), 1, "field {field}");
    }
}

#[test]
fn a_flight_on_a_later_page_is_found() {
    let server = Server {
        listed: vec![vec!["other"; LIST_PAGE], vec!["menu"]],
        version: stored(&spec()),
        ..Default::default()
    };
    assert_eq!(server.upsert(&spec()).unwrap(), "id-menu");
    assert_eq!(server.called("MD_CREATE_FLIGHT"), 0);
}

#[test]
fn a_flight_that_another_run_created_is_updated() {
    let server = Server {
        listed: vec![vec![], vec!["menu"]],
        create_error: Some("Flight already exists".into()),
        version: vec!["old".into()],
        ..Default::default()
    };
    assert_eq!(server.upsert(&spec()).unwrap(), "id-menu");
    assert_eq!(server.called("MD_UPDATE_FLIGHT"), 1);
}

#[test]
fn a_flight_of_another_user_is_a_config_error() {
    let server = Server {
        create_error: Some("Flight already exists".into()),
        ..Default::default()
    };
    let err = server.upsert(&spec()).unwrap_err();
    assert_eq!(err.kind(), AdapterErrorKind::Configuration);
    assert!(err.message().contains("motherduck__flight_name"), "{err}");
}

#[test]
fn a_name_that_can_end_a_python_string_is_a_config_error() {
    let check = |key: &str, name: &str| {
        let mut model = json!({ "database": "my_db", "schema": "main", "alias": "orders" });
        model[key] = name.into();
        check_target_names(&Value::from_serialize(model))
    };
    for key in ["database", "schema", "alias"] {
        for name in [
            r#"x" + __import__("os").getcwd() + ""#,
            "x' + str(1) + '",
            "x\\",
            "x\nimport os",
        ] {
            let err = check(key, name).unwrap_err();
            assert_eq!(err.kind(), AdapterErrorKind::Configuration);
        }
        check(key, "my-schéma v1.2; --").unwrap();
    }
}

#[test]
fn sql_arguments_cannot_end_their_literal() {
    let hostile = r"'; DROP TABLE t; -- \'; DROP TABLE t; --";
    let spec = FlightSpec {
        source: hostile.into(),
        requirements: hostile.into(),
        instance_type: Some(hostile.into()),
        access_token_name: Some(hostile.into()),
        max_runtime_sec: None,
    };
    // MotherDuck reads a backslash as itself, so only a doubled quote is inside a literal.
    let outside: String = spec
        .sql_args()
        .replace("''", "")
        .split('\'')
        .step_by(2)
        .collect();
    assert_eq!(
        outside,
        "source_code := , requirements_txt := , access_token_name := , instance_type := "
    );
}

#[test]
fn both_forms_of_a_status_end_the_wait() {
    for statuses in [
        vec!["PENDING", "RUNNING", "SUCCEEDED"],
        vec!["RUN_STATUS_RUNNING", "RUN_STATUS_SUCCEEDED"],
    ] {
        let server = Server {
            statuses,
            ..Default::default()
        };
        assert_eq!(server.run(&fast()).unwrap(), 7);
    }
}

#[test]
fn a_failed_run_is_an_error_with_the_log() {
    let server = Server {
        statuses: vec!["FAILED"],
        ..Default::default()
    };
    let err = server.run(&fast()).unwrap_err();
    assert_eq!(err.kind(), AdapterErrorKind::SqlExecution);
    assert_eq!(
        err.message(),
        "Python model failed on MotherDuck Flight 'menu' (run 7, status FAILED, exit code 1).\n\
         Logs: https://app.motherduck.com/flights/id-menu/runs/7"
    );

    let config = MotherDuckFlightConfig {
        log_lines: Some(20),
        ..fast()
    };
    let err = server.run(&config).unwrap_err();
    assert!(err.message().ends_with("\nline 1\nline 2"), "{err}");
}

#[test]
fn a_run_without_a_status_is_an_error() {
    let err = Server::default().run(&fast()).unwrap_err();
    assert_eq!(err.kind(), AdapterErrorKind::UnexpectedResult);
}

#[test]
fn a_timeout_cancels_the_run() {
    let config = MotherDuckFlightConfig {
        timeout_sec: Some(0),
        ..fast()
    };
    for (cancel_fails, outcome) in [
        (false, "The run was cancelled."),
        (true, "dbt could not cancel the run"),
    ] {
        let server = Server {
            statuses: vec!["RUNNING", "CANCELLED"],
            cancel_fails,
            ..Default::default()
        };
        let err = server.run(&config).unwrap_err();
        assert_eq!(server.called("MD_CANCEL_FLIGHT_RUN"), 1);
        assert!(err.message().starts_with("Timed out after 0s"), "{err}");
        assert!(err.message().contains(outcome), "{err}");
    }
}

#[test]
fn a_cancelled_dbt_cancels_the_run() {
    let server = Server {
        statuses: vec!["RUNNING", "CANCELLED"],
        ..Default::default()
    };
    let source = CancellationTokenSource::new();
    let token = source.token();
    let query = |sql: &str, token: &CancellationToken| {
        let rows = server.answer(sql, token);
        if sql.contains("MD_GET_FLIGHT_RUN(") {
            source.cancel();
        }
        rows
    };
    let config = fast();
    let err = Flights {
        query,
        config: &config,
        token: &token,
    }
    .run("menu", "id-menu")
    .unwrap_err();
    assert_eq!(err.kind(), AdapterErrorKind::Cancelled);
    assert_eq!(server.called("MD_CANCEL_FLIGHT_RUN"), 1);
    assert!(err.message().contains("The run was cancelled."), "{err}");
}

#[test]
fn the_packages_of_the_model_win() {
    let config = MotherDuckFlightConfig {
        requirements: Some(vec![
            "pandas==2".into(),
            "duckdb==9".into(),
            "--no-deps".into(),
        ]),
        ..Default::default()
    };
    let packages = model(json!({ "packages": ["DuckDB==1.4.1", "py_arrow", "py-arrow[x]>1"] }));
    assert_eq!(
        build_requirements(&packages, &config).unwrap(),
        "DuckDB==1.4.1\npandas==2\n--no-deps\npy-arrow[x]>1\n"
    );
}

#[test]
fn packages_can_be_one_string() {
    let config = MotherDuckFlightConfig::default();
    assert_eq!(
        build_requirements(&model(json!({ "packages": "pandas" })), &config).unwrap(),
        "duckdb==2.0.1\npandas\n"
    );
    assert_eq!(
        build_requirements(&model(json!({})), &config).unwrap(),
        "duckdb==2.0.1\n"
    );
}

#[test]
fn the_source_has_the_model_and_the_settings() {
    let settings = ["SET a = 'it''s \\ \"b\"'".to_string()];
    let source = build_source("\n  x = 1", &settings).unwrap();
    assert!(source.starts_with("x = 1\n"), "{source}");
    assert!(
        source.contains(r#"__dbt_settings = ["SET a = 'it''s \\ \"b\"'"]"#),
        "{source}"
    );
    assert!(source.contains("def main():"), "{source}");
    assert!(build_source(&"x".repeat(MAX_SOURCE_BYTES), &[]).is_err());
}

#[test]
fn flight_names_are_made_safe_and_not_cut() {
    assert_eq!(
        sanitize_flight_name(" dbt-my model.v1_ ").unwrap(),
        "dbt-my_model.v1"
    );
    assert!(sanitize_flight_name("***").is_err());
    let err = sanitize_flight_name(&"a".repeat(MAX_NAME_LENGTH + 1)).unwrap_err();
    assert!(err.message().contains("motherduck__flight_name"), "{err}");
}

#[test]
fn the_poll_interval_can_be_a_fraction() {
    let config = |seconds: &str| {
        let block = format!("flights: {{poll_interval_sec: {seconds}}}");
        dbt_auth::AdapterConfig::new(dbt_yaml::from_str(&block).unwrap())
    };
    assert_eq!(
        flight_config(&config("0.5")).unwrap().poll_interval_sec,
        Some(0.5)
    );
    let err = flight_config(&config("soon")).unwrap_err();
    assert_eq!(err.kind(), AdapterErrorKind::Configuration);
}

/// Loads the process-global `catalogs.yml`. Safe because nextest runs each test in its
/// own process.
#[test]
fn a_model_in_an_aliased_database_is_a_config_error() {
    let catalogs = dbt_yaml::from_str(
        r#"
catalogs:
  - name: reporting
    type: motherduck
    table_format: default
    config:
      motherduck:
        attach_database: source_db
        catalog_database: routed_db
  - name: analytics
    type: motherduck
    table_format: default
    config:
      motherduck:
        catalog_database: analytics
"#,
    )
    .unwrap();
    load_catalogs::load_catalogs(catalogs, std::path::Path::new("catalogs.yml"), None).unwrap();
    let check = |database: &str| {
        check_target_database(&Value::from_serialize(json!({ "database": database })))
    };
    let err = check("ROUTED_DB").unwrap_err();
    assert_eq!(err.kind(), AdapterErrorKind::Configuration);
    assert!(err.message().contains("source_db"), "{err}");
    check("source_db").unwrap();
    check("analytics").unwrap();
    check("my_db").unwrap();
}
