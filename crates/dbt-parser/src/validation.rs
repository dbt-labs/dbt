use dbt_adapter_core::AdapterType;
use dbt_common::{
    ErrorCode, FsError, FsResult, fs_err,
    io_args::StaticAnalysisKind,
    static_analysis::{StaticAnalysisDeprecationOrigin, check_deprecated_static_analysis_kind},
    tracing::dbt_emit::emit_warn_log_from_fs_error,
};
use dbt_schemas::schemas::DbtFunction;
use dbt_schemas::schemas::project::ResolvedConfig;
use dbt_schemas::schemas::properties::FUNCTION_LANGUAGE_JAVASCRIPT;

/// Warns when a node config has `static_analysis` set to a deprecated or overridden value.
pub fn check_node_static_analysis(
    config: &impl ResolvedConfig,
    global_override: Option<StaticAnalysisKind>,
    unique_id: &str,
    dependency_package_name: Option<&str>,
) {
    if let Some(spanned) = config.get_static_analysis() {
        let kind = *spanned;
        if kind != global_override.unwrap_or_default() {
            check_deprecated_static_analysis_kind(
                kind,
                StaticAnalysisDeprecationOrigin::NodeConfig { unique_id },
                dependency_package_name,
            );
        }
    }
}

/// BigQuery loads external libraries from explicit Cloud Storage object URIs
/// (`gs://<bucket>/<object>`). Reject bare `gs://`, bucket-only URIs, and
/// directory prefixes ending in `/`.
fn is_valid_gcs_library_uri(uri: &str) -> bool {
    uri.strip_prefix("gs://")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(bucket, object)| {
            !bucket.is_empty() && !object.is_empty() && !object.ends_with('/')
        })
}

fn with_function_location(err: FsError, function: &DbtFunction) -> FsError {
    if function.__common_attr__.original_file_path.is_empty() {
        err
    } else {
        err.with_location(function.__common_attr__.original_file_path.to_path_buf())
    }
}

/// Checks a function's `external_libraries`, which BigQuery renders as `OPTIONS (library=[...])`
/// on a JavaScript UDF.
///
/// Two mistakes are worth catching while parsing, because neither fails loudly afterwards:
///
/// - A URI BigQuery cannot load. BigQuery loads libraries from Cloud Storage only, so anything
///   other than a `gs://<bucket>/<object>` URI is rejected by the warehouse at CREATE FUNCTION
///   time, long after `dbt compile` said the project was fine.
/// - A function whose language is not JavaScript. dbt only renders `OPTIONS (library=[...])` for
///   BigQuery JavaScript functions, so the option is silently dropped on other languages —
///   recreating the failure this config exists to remove. A warning rather than an error, because
///   the key itself parses fine and the DDL is still valid.
///
/// Both checks are BigQuery's rules, so they run only for a function that runs on BigQuery. A
/// project that also targets Snowflake may carry the key legitimately, exactly as it may carry
/// `partition_by`; only the BigQuery macros read it.
pub fn check_function_external_libraries(
    function: &DbtFunction,
    unique_id: &str,
    adapter_type: AdapterType,
) -> FsResult<()> {
    if adapter_type != AdapterType::Bigquery {
        return Ok(());
    }
    let Some(libraries) = function
        .deprecated_config
        .external_libraries
        .as_ref()
        .filter(|libraries| !libraries.is_empty())
    else {
        return Ok(());
    };

    if let Some(bad) = libraries.iter().find(|uri| !is_valid_gcs_library_uri(uri)) {
        let err = fs_err!(
            ErrorCode::InvalidConfig,
            "Function '{}' has an external_libraries entry that BigQuery cannot load: '{}'. \
             BigQuery loads libraries from Cloud Storage, so each entry must be a \
             gs://<bucket>/<object> URI.",
            unique_id,
            bad
        );
        return Err(Box::new(with_function_location(*err, function)));
    }

    let language = function.__function_attr__.language.as_deref();
    if language != Some(FUNCTION_LANGUAGE_JAVASCRIPT) {
        let warn = FsError::new(
            ErrorCode::FunctionExternalLibrariesIgnored,
            format!(
                "Function '{unique_id}' sets external_libraries, but its language is '{}'. \
                 dbt only applies external_libraries to BigQuery JavaScript functions, so the \
                 setting will be ignored.",
                language.unwrap_or("sql"),
            ),
        );
        emit_warn_log_from_fs_error(with_function_location(warn, function));
    }

    Ok(())
}

/// Warns when a Python model or function has `static_analysis` set to a value that enables
/// analysis, since static analysis is not supported for Python.
pub fn warn_python_static_analysis(kind: StaticAnalysisKind, unique_id: &str) {
    if matches!(kind, StaticAnalysisKind::On | StaticAnalysisKind::Strict) {
        emit_warn_log_from_fs_error(FsError::new(
            ErrorCode::InvalidConfig,
            format!(
                "Python model '{unique_id}' has static_analysis set to '{kind}', but static \
                analysis is not supported for Python models. Setting will be ignored.",
            ),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbt_common::path::DbtPath;
    use dbt_common::tracing::fs_error_log::get_log_message;
    use dbt_schemas::schemas::properties::{FUNCTION_LANGUAGE_PYTHON, FUNCTION_LANGUAGE_SQL};
    use dbt_tracing::{
        SeverityNumber, TelemetryOutputFlags,
        emit::create_root_info_span,
        init::create_tracing_subcriber_with_layer,
        layer::ConsumerLayer,
        test_support::mocks::{MockDynSpanEvent, TestLayer, test_data_layer},
    };

    fn make_function(
        language: Option<&str>,
        external_libraries: Option<&[&str]>,
        path: Option<&str>,
    ) -> DbtFunction {
        let mut function = DbtFunction::default();
        function.__function_attr__.language = language.map(str::to_string);
        function.deprecated_config.external_libraries =
            external_libraries.map(|libs| libs.iter().map(|s| (*s).to_string()).collect());
        if let Some(path) = path {
            function.__common_attr__.original_file_path = DbtPath::from(path);
        }
        function
    }

    fn capture_warnings<R>(f: impl FnOnce() -> R) -> (R, Vec<(Option<ErrorCode>, String)>) {
        let (test_layer, _, _, log_records) = TestLayer::new();
        let subscriber = create_tracing_subcriber_with_layer(
            tracing::level_filters::LevelFilter::TRACE,
            test_data_layer(
                1,
                None,
                false,
                std::iter::empty(),
                std::iter::once(Box::new(test_layer) as ConsumerLayer),
            ),
            &[],
        )
        .expect("test tracing subscriber should be valid");

        let result = tracing::subscriber::with_default(subscriber, || {
            let _root = create_root_info_span(MockDynSpanEvent {
                name: "root".to_string(),
                flags: TelemetryOutputFlags::ALL,
                ..Default::default()
            })
            .entered();

            f()
        });

        let warnings = log_records
            .lock()
            .unwrap()
            .iter()
            .filter(|record| record.severity_number == SeverityNumber::Warn)
            .map(|record| {
                let code = get_log_message(&record.attributes)
                    .and_then(|lm| lm.code)
                    .and_then(|c| u16::try_from(c).ok())
                    .and_then(|c| ErrorCode::try_from(c).ok());
                (code, record.body.clone())
            })
            .collect();

        (result, warnings)
    }

    #[test]
    fn bigquery_js_valid_gcs_uris_pass_without_warnings() {
        let function = make_function(
            Some(FUNCTION_LANGUAGE_JAVASCRIPT),
            Some(&[
                "gs://analytics-udfs/fuzzball.umd.min.js",
                "gs://analytics-udfs/nested/path/helper.js",
            ]),
            Some("functions/fuzzy_match.js"),
        );

        let (result, warnings) = capture_warnings(|| {
            check_function_external_libraries(
                &function,
                "function.proj.fuzzy_match",
                AdapterType::Bigquery,
            )
        });
        assert!(result.is_ok(), "expected Ok, got {result:?}");
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }

    #[test]
    fn bigquery_rejects_invalid_gcs_library_uris() {
        for bad in [
            "https://example.com/lib.js",
            "lib.js",
            "",
            "gs://",
            "gs://bucket",
            "gs://bucket/",
            "gs://bucket/dir/",
            "gs:///lib.js",
        ] {
            let function = make_function(
                Some(FUNCTION_LANGUAGE_JAVASCRIPT),
                Some(&[bad]),
                Some("functions/bad_lib.js"),
            );

            let (result, warnings) = capture_warnings(|| {
                check_function_external_libraries(
                    &function,
                    "function.proj.bad_lib",
                    AdapterType::Bigquery,
                )
            });
            let err = result.expect_err(&format!("expected invalid URI '{bad}' to be rejected"));
            assert_eq!(err.code, ErrorCode::InvalidConfig, "bad URI '{bad}'");
            assert!(
                err.context.contains("function.proj.bad_lib") && err.context.contains(bad),
                "error should name function and bad URI '{bad}', got: {}",
                err.context
            );
            assert!(
                err.location.is_some(),
                "error should carry function file location for '{bad}'"
            );
            assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        }
    }

    #[test]
    fn bigquery_non_javascript_warns_with_dedicated_code() {
        for (language, expected_label) in [
            (Some(FUNCTION_LANGUAGE_SQL), "sql"),
            (Some(FUNCTION_LANGUAGE_PYTHON), "python"),
            (None, "sql"),
        ] {
            let function = make_function(
                language,
                Some(&["gs://analytics-udfs/unused.js"]),
                Some("functions/non_js.sql"),
            );

            let (result, warnings) = capture_warnings(|| {
                check_function_external_libraries(
                    &function,
                    "function.proj.non_js",
                    AdapterType::Bigquery,
                )
            });
            assert!(result.is_ok(), "non-JS should warn, not error: {result:?}");
            assert_eq!(
                warnings.len(),
                1,
                "expected one warning for language {language:?}, got {warnings:?}"
            );
            assert_eq!(
                warnings[0].0,
                Some(ErrorCode::FunctionExternalLibrariesIgnored)
            );
            assert!(
                warnings[0].1.contains("function.proj.non_js")
                    && warnings[0].1.contains(expected_label)
                    && warnings[0].1.contains("will be ignored"),
                "unexpected warning body: {}",
                warnings[0].1
            );
        }
    }

    #[test]
    fn bigquery_empty_or_none_external_libraries_skip_checks() {
        for libs in [None, Some(&[][..])] {
            let function = make_function(Some(FUNCTION_LANGUAGE_SQL), libs, None);
            let (result, warnings) = capture_warnings(|| {
                check_function_external_libraries(
                    &function,
                    "function.proj.plain_sql",
                    AdapterType::Bigquery,
                )
            });
            assert!(result.is_ok());
            assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        }
    }

    #[test]
    fn non_bigquery_adapters_skip_uri_check_and_warning() {
        for adapter in [AdapterType::Snowflake, AdapterType::Databricks] {
            let function = make_function(
                Some(FUNCTION_LANGUAGE_SQL),
                Some(&["https://example.com/not-gcs.js"]),
                Some("functions/cross_adapter.sql"),
            );
            let (result, warnings) = capture_warnings(|| {
                check_function_external_libraries(&function, "function.proj.cross_adapter", adapter)
            });
            assert!(result.is_ok(), "{adapter:?} should skip BigQuery URI check");
            assert!(
                warnings.is_empty(),
                "{adapter:?} should skip BigQuery warning, got {warnings:?}"
            );
        }
    }
}
