use dbt_adapter_core::{AdapterType, STATIC_ANALYSIS_SUPPORTED_ADAPTERS};
use dbt_error::ErrorCode;
use dbt_telemetry::NodeStaticAnalysis;

use crate::{
    io_args::StaticAnalysisKind,
    tracing::dbt_emit::{emit_error_log_message, emit_error_log_message_package_scoped},
};

pub enum StaticAnalysisDeprecationOrigin<'a> {
    CliArg,
    ProjectConfig,
    NodeConfig { unique_id: &'a str },
}

#[inline]
pub fn normalize_static_analysis_kind(kind: StaticAnalysisKind) -> StaticAnalysisKind {
    match kind {
        StaticAnalysisKind::On => StaticAnalysisKind::Strict,
        other => other,
    }
}

impl From<StaticAnalysisKind> for NodeStaticAnalysis {
    fn from(kind: StaticAnalysisKind) -> Self {
        match kind {
            StaticAnalysisKind::Strict | StaticAnalysisKind::On => Self::Strict,
            StaticAnalysisKind::Unsafe => Self::Unsafe,
            StaticAnalysisKind::Baseline => Self::Baseline,
            StaticAnalysisKind::Off => Self::Off,
        }
    }
}

#[inline]
pub fn is_static_analysis_off_or_baseline(kind: StaticAnalysisKind) -> bool {
    matches!(
        normalize_static_analysis_kind(kind),
        StaticAnalysisKind::Off | StaticAnalysisKind::Baseline
    )
}

#[inline]
pub fn is_strict_static_analysis(kind: StaticAnalysisKind) -> bool {
    normalize_static_analysis_kind(kind) == StaticAnalysisKind::Strict
}

#[inline]
pub fn is_baseline_static_analysis(kind: StaticAnalysisKind) -> bool {
    matches!(kind, StaticAnalysisKind::Baseline)
}

#[inline]
pub fn is_static_analysis_enabled(kind: StaticAnalysisKind) -> bool {
    matches!(
        kind,
        StaticAnalysisKind::Strict | StaticAnalysisKind::On | StaticAnalysisKind::Unsafe
    )
}

/// The predicate of the default adapter's `static_analysis` gate: whether `adapter_type` has no
/// static analysis. Postgres is exempt (see the FIXME).
pub fn adapter_disables_static_analysis(adapter_type: AdapterType) -> bool {
    // FIXME(serramatutu): there is a bug in Postgres' frontend parser that makes
    // all our recordings invalid if enable it, but we can't disable it otherwise
    // the recordings will break too. This line should be removed when we fix the
    // following for Postgres:
    // dbt1058: Column 'id' in node 'model.test.a' has a type mismatch. Overriding
    // 'int' with 'integer'.
    !STATIC_ANALYSIS_SUPPORTED_ADAPTERS.contains(&adapter_type)
        && adapter_type != AdapterType::Postgres
}

#[inline]
pub fn is_deprecated_static_analysis_kind(kind: StaticAnalysisKind) -> bool {
    matches!(kind, StaticAnalysisKind::On | StaticAnalysisKind::Unsafe)
}

/// Checks for deprecated static analysis values and emits appropriate warnings.
/// TODO: remove after May 1, 2026 when deprecated values are removed.
pub fn check_deprecated_static_analysis_kind(
    kind: StaticAnalysisKind,
    origin: StaticAnalysisDeprecationOrigin<'_>,
    dependency_package_name: Option<&str>,
) {
    if !is_deprecated_static_analysis_kind(kind) {
        return;
    }

    if let Some(package_name) = dependency_package_name {
        let message = match kind {
            StaticAnalysisKind::On => format!(
                "Package `{package_name}` uses deprecated `static_analysis: on` in dbt_project.yml or node config. \
                 It will be removed in May, 2026. Use `static_analysis: strict` instead."
            ),
            StaticAnalysisKind::Unsafe => format!(
                "Package `{package_name}` uses deprecated `static_analysis: unsafe` in dbt_project.yml or node config. \
                 It will be removed in May, 2026. Use `static_analysis: strict` instead."
            ),
            _ => return,
        };
        emit_error_log_message_package_scoped(
            ErrorCode::DeprecatedStaticAnalysisValue,
            message,
            package_name,
        );
        return;
    }

    let message = match (kind, origin) {
        (StaticAnalysisKind::On, StaticAnalysisDeprecationOrigin::CliArg) => {
            "`--static-analysis on` is deprecated and will be removed in May, 2026. \
             Use `--static-analysis strict` instead."
                .to_string()
        }
        (StaticAnalysisKind::Unsafe, StaticAnalysisDeprecationOrigin::CliArg) => {
            "`--static-analysis unsafe` is deprecated and will be removed in May, 2026. \
             Use `--static-analysis strict` instead."
                .to_string()
        }
        (StaticAnalysisKind::On, StaticAnalysisDeprecationOrigin::ProjectConfig) => {
            "`static_analysis: on` is deprecated and will be removed in May, 2026. \
             Use `static_analysis: strict` instead."
                .to_string()
        }
        (StaticAnalysisKind::Unsafe, StaticAnalysisDeprecationOrigin::ProjectConfig) => {
            "`static_analysis: unsafe` is deprecated and will be removed in May, 2026. \
             Use `static_analysis: strict` instead."
                .to_string()
        }
        (StaticAnalysisKind::On, StaticAnalysisDeprecationOrigin::NodeConfig { unique_id }) => {
            format!(
                "Node `{unique_id}` uses deprecated `static_analysis: on`. \
                 It will be removed in May, 2026. Use `static_analysis: strict` instead."
            )
        }
        (StaticAnalysisKind::Unsafe, StaticAnalysisDeprecationOrigin::NodeConfig { unique_id }) => {
            format!(
                "Node `{unique_id}` uses deprecated `static_analysis: unsafe`. \
                 It will be removed in May, 2026. Use `static_analysis: strict` instead."
            )
        }
        _ => return,
    };

    emit_error_log_message(ErrorCode::DeprecatedStaticAnalysisValue, message);
}
