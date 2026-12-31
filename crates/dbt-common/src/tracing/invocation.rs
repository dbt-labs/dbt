use dbt_telemetry::{
    Invocation, InvocationEvalArgs, InvocationFlag, InvocationWarnErrorOptions,
    create_process_event_data,
};
use dbt_tracing::TelemetryAttributes;

use crate::{
    io_args::EvalArgs,
    tracing::{dbt_emit::emit_debug_log_message, span_info::with_root_span},
    warn_error_options::WarnErrorOptions,
};

fn create_invocation_eval_args(eval_arg: &EvalArgs) -> InvocationEvalArgs {
    InvocationEvalArgs {
        command: eval_arg.command.as_str().to_string(),
        profiles_dir: eval_arg
            .profiles_dir
            .as_ref()
            .map(|p| p.to_string_lossy().to_string()),
        packages_install_path: eval_arg
            .packages_install_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string()),
        target: eval_arg.target.clone(),
        profile: eval_arg.profile.clone(),
        vars: serde_json::to_string(&eval_arg.vars).expect("Failed to serialize vars"),
        limit: eval_arg.limit.map(|l| l as u64),
        num_threads: eval_arg.num_threads.map(|l| l as u64),
        selector: eval_arg.selector.clone(),
        select: eval_arg.select.iter().map(|s| s.to_string()).collect(),
        exclude: eval_arg.exclude.iter().map(|s| s.to_string()).collect(),
        indirect_selection: eval_arg.indirect_selection.map(|s| s.to_string()),
        output_keys: eval_arg.output_keys.iter().map(|s| s.to_string()).collect(),
        resource_types: eval_arg
            .resource_types
            .iter()
            .map(|s| s.to_string())
            .collect(),
        exclude_resource_types: eval_arg
            .exclude_resource_types
            .iter()
            .map(|s| s.to_string())
            .collect(),
        debug: Some(eval_arg.debug),
        log_format: Some(eval_arg.log_format.to_string()),
        log_level: eval_arg.log_level.map(|l| l.to_string()),
        log_path: eval_arg
            .log_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string()),
        target_path: eval_arg
            .target_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string()),
        project_dir: eval_arg
            .project_dir
            .as_ref()
            .map(|p| p.to_string_lossy().to_string()),
        quiet: Some(eval_arg.quiet),
        write_json: Some(eval_arg.write_json),
        write_catalog: Some(eval_arg.write_catalog),
        // `run_cache_service` holds the resolved dbt State management flag
        // (--manage-state / DBT_ENGINE_MANAGE_STATE / flags.manage_state).
        manage_state: Some(eval_arg.run_cache_service),
        // `dbt retry` replaces this with the original run's value; see
        // `record_resolved_full_refresh`.
        full_refresh: Some(eval_arg.full_refresh),
        // Set by `record_resolved_warn_error_options` once the project is loaded.
        warn_error: None,
        warn_error_options: None,
    }
}

/// Creates telemetry attributes for the Invocation span by extracting environment variables,
/// CLI flags, and other relevant information.
pub fn create_invocation_attributes(package: &str, eval_arg: &EvalArgs) -> Invocation {
    // Capture raw command string
    let raw_command = std::env::args().collect::<Vec<_>>().join(" ");

    Invocation {
        invocation_id: eval_arg.io.invocation_id.to_string(),
        parent_span_id: eval_arg.io.otel_parent_span_id,
        raw_command,
        eval_args: Some(create_invocation_eval_args(eval_arg)),
        process_info: Some(create_process_event_data(package)),
        metrics: Default::default(),
        // Only a caller that parsed a command line has them.
        flags: Vec::new(),
    }
}

/// Records the resolved warn-error settings on the Invocation span.
/// Option values use their serde (config) spelling.
pub fn record_resolved_warn_error_options(warn_error: bool, options: &WarnErrorOptions) {
    with_invocation_mut(|invocation| {
        if let Some(args) = invocation.eval_args.as_mut() {
            args.warn_error = Some(warn_error);
            args.warn_error_options = serde_json::to_value(options)
                .and_then(serde_json::from_value::<InvocationWarnErrorOptions>)
                .inspect_err(|e| {
                    emit_debug_log_message(format!("could not record warn_error_options: {e}"))
                })
                .ok();
        }
    });
}

/// Records the value of a CLI flag that `dbt_project.yml` `flags:` can also set. The flag
/// counts as set by the user when the project sets it.
pub fn record_cli_flag_from_project(name: &str, value: bool, set_in_project: bool) {
    with_invocation_mut(|invocation| {
        if let Some(flag) = invocation.flags.iter_mut().find(|flag| flag.name == name) {
            flag.value = value.to_string();
            flag.user_set |= set_in_project;
        }
    });
}

/// Adds flags that resolve after the Invocation span is created. A name that the span
/// already has keeps its entry: Fabric's `empty` behavior flag has the name of `--empty`.
/// A span with no flags did not parse a command line, and gets none.
pub fn record_resolved_flags(mut flags: Vec<InvocationFlag>) {
    with_invocation_mut(|invocation| {
        if invocation.flags.is_empty() {
            return;
        }
        for flag in flags.drain(..) {
            if !invocation
                .flags
                .iter()
                .any(|existing| existing.name == flag.name)
            {
                invocation.flags.push(flag);
            }
        }
    });
}

/// Records the effective `--full-refresh` setting on the Invocation span, for
/// flows (e.g. `dbt retry`) that resolve it after the span is created.
pub fn record_resolved_full_refresh(full_refresh: bool) {
    with_invocation_mut(|invocation| {
        if let Some(args) = invocation.eval_args.as_mut() {
            args.full_refresh = Some(full_refresh);
        }
    });
}

/// Reads the Invocation span. `None` when the root span is not an Invocation span.
pub fn with_invocation<F, R>(mut f: F) -> Option<R>
where
    F: FnMut(&Invocation) -> R,
{
    with_root_span(|root_span| {
        root_span
            .extensions()
            .get::<TelemetryAttributes>()?
            .downcast_ref::<Invocation>()
            .map(&mut f)
    })
    .flatten()
}

/// The invocation ID on the root span, or `None` if the root span is not an
/// Invocation span.
pub fn current_invocation_id() -> Option<String> {
    with_invocation(|invocation| invocation.invocation_id.clone())
}

pub fn with_invocation_mut<F>(mut f: F)
where
    F: FnMut(&mut Invocation),
{
    with_root_span(|root_span| {
        let mut span_ext_mut = root_span.extensions_mut();

        // Get the current attributes, and update or replace them
        let attrs = span_ext_mut
            .get_mut::<TelemetryAttributes>()
            .expect("Telemetry hasn't been properly initialized. Missing span event attributes");

        if let Some(invocation) = attrs.downcast_mut::<Invocation>() {
            f(invocation);
        }
    });
}

/// The injected nodes that the invocation processed, by the kind of node that a feature
/// adds. Kept on the invocation's root span for the summary. The count by node type has one
/// stand-in for every kind (`NodeType::Experimental`), which stays what telemetry gets.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct InjectedNodeCounts(pub std::collections::BTreeMap<String, u64>);

/// Records the injected nodes that the invocation processed, by kind, on the Invocation span.
pub fn record_injected_node_counts(counts: InjectedNodeCounts) {
    with_root_span(|root_span| {
        root_span.extensions_mut().replace(counts.clone());
    });
}
