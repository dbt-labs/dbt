use std::path::{Path, PathBuf};
use std::sync::Arc;

use dbt_common::collections::SccHashMap;
use dbt_common::constants::DBT_EPHEMERAL_DIR_NAME;
use dbt_common::constants::RENDERING;
use dbt_common::serde_utils::convert_yml_to_scc_map;
use dbt_common::stats::NodeStatus;
use dbt_common::tracing::emit::emit_debug_event;
use dbt_common::{FsResult, MacroSpansOnly, stdfs};
use dbt_jinja_utils::edit_mapping::EditMapping;
use dbt_jinja_utils::phases::compile::DependencyValidationConfig;
use dbt_jinja_utils::render_trace::RenderTrace;
use dbt_jinja_utils::utils::{
    inject_and_persist_ephemeral_models, macro_spans_to_macro_span_vec, render_sql,
    render_sql_with_trace,
};
use dbt_scheduler::instructions::SqlInstruction;
use dbt_schemas::schemas::common::DbtMaterialization;
use dbt_schemas::schemas::properties::UnitTestOverrides;
use dbt_schemas::schemas::{InternalDbtNodeAttributes, NodePathKind};
use dbt_tasks_core::context::{ModelRenderTrace, TaskRunnerCtx};
use dbt_tasks_core::metricflow::is_metricflow_sql;
use dbt_tasks_core::task::{TaskResult, run_blocking_task_operation_with_wait_parents};
use dbt_telemetry::{CompiledCode, NodeType};
use minijinja::Value as MinijinjaValue;
use serde::Serialize;

use super::common::handle_render_result;
use super::unit_test;

pub async fn run_default_render(
    node: Arc<dyn InternalDbtNodeAttributes>,
    ctx: TaskRunnerCtx,
    result_sender: Option<std::sync::mpsc::SyncSender<TaskResult>>,
    local_exec_unit_test_overrides: Option<UnitTestOverrides>,
    wait_parents: Option<Vec<tracing::span::Id>>,
) -> FsResult<NodeStatus> {
    let render_step = Box::new(move || {
        let mut ctx = ctx;
        let res = render_default(&node, &mut ctx, &local_exec_unit_test_overrides);
        handle_render_result(
            res,
            node.unique_id(),
            &node.materialized(),
            &mut ctx,
            &result_sender,
        )
    });
    run_blocking_task_operation_with_wait_parents(render_step, wait_parents).await?
}

fn render_default(
    node: &Arc<dyn InternalDbtNodeAttributes>,
    ctx: &mut TaskRunnerCtx,
    local_exec_unit_test_overrides: &Option<UnitTestOverrides>,
) -> FsResult<(SqlInstruction, Arc<SccHashMap<String, MinijinjaValue>>)> {
    report_rendering_progress(node, ctx);

    if let Some(cached) = cached_render(node, ctx) {
        return Ok(cached);
    }

    let base_context = ctx.run_base_context(node.as_ref())?;

    // For snapshots, `path` is the generated SQL artifact used as render input.
    // Display/error locations still use the definition path via `get_node_path`.
    let file_path = if node.resource_type() == NodeType::Snapshot {
        &node.common().path
    } else {
        &node.common().original_file_path
    };
    let absolute_path = ctx
        .inner
        .arg
        .io
        .map_to_workspace_path(file_path, node.resource_type());
    let raw_sql = stdfs::read_to_string(&absolute_path)?;

    // Python models skip Jinja rendering and use raw Python code + py_script_postfix
    if node.common().language.as_deref() == Some("python") {
        if dbt_flags::WRITE_RENDER_TRACE.enabled() {
            // Invalidate a retained SQL trace when a live model changes language.
            ctx.inner
                .render_trace_attempts
                .lock()
                .insert(node.unique_id().to_owned());
        }
        return render_python_model(node, ctx, &raw_sql, &base_context);
    }

    let (mut compile_context, config_map) = ctx.build_compile_node_context(
        node.clone(),
        &base_context,
        DependencyValidationConfig::new_validated(),
    )?;

    if let Some(overrides) = local_exec_unit_test_overrides {
        unit_test::apply_unit_test_overrides(&mut compile_context, overrides, ctx)?;
    }

    let render_file_path = node
        .get_node_path(
            NodePathKind::Definition,
            ctx.inner.arg.io.in_dir.as_path(),
            ctx.inner.arg.io.out_dir.as_path(),
        )
        .into_owned();

    let rendered_sql = render_model_sql(
        node,
        ctx,
        &compile_context,
        &ModelRenderInput {
            source: &raw_sql,
            capture_trace: local_exec_unit_test_overrides.is_none(),
            filename: &render_file_path,
            source_path: &absolute_path,
        },
    )?;

    let mut macro_spans = ctx
        .rendering_listener_factory
        .drain_macro_spans(&render_file_path);
    let rendered_sql = rewrite_sql(node, ctx, rendered_sql, &mut macro_spans)
        .map_err(|e| e.with_location(render_file_path.clone()))?;
    let rendered_sql_maybe_with_cte = inject_and_persist_ephemeral_models(
        rendered_sql,
        &mut macro_spans,
        &ephemeral_storage_identifier(node.as_ref()),
        node.materialized() == DbtMaterialization::Ephemeral,
        &ctx.inner.arg.io.out_dir.join(DBT_EPHEMERAL_DIR_NAME),
    )
    .map_err(|e| e.with_location(render_file_path.clone()))?;

    let macro_spans = macro_spans_to_macro_span_vec(&macro_spans);

    let spans = ctx
        .rendering_listener_factory
        .compiled_spans(macro_spans, &render_file_path);

    ctx.inner.compiled_sql_cache.set_compiled_sql(
        &ctx.inner.arg.io,
        node.common(),
        &rendered_sql_maybe_with_cte,
        spans.as_ref(),
    )?;

    emit_compiled_code(node, ctx, &rendered_sql_maybe_with_cte);

    Ok((
        SqlInstruction {
            fqn: vec![
                node.database().to_string(),
                node.schema().to_string(),
                node.alias().to_string(),
            ],
            sql: rendered_sql_maybe_with_cte,
            original_path: node.common().original_file_path.to_path_buf(),
            spans,
        },
        config_map,
    ))
}

fn ephemeral_storage_identifier(node: &dyn InternalDbtNodeAttributes) -> String {
    if node.materialized() == DbtMaterialization::Ephemeral {
        dbt_common::string_utils::ephemeral_cte_identifier(node.unique_id())
    } else {
        node.alias().to_string()
    }
}

/// Applies the SQL rewriter's edits to `sql`, and moves `macro_spans` with them.
fn rewrite_sql(
    node: &Arc<dyn InternalDbtNodeAttributes>,
    ctx: &TaskRunnerCtx,
    sql: String,
    macro_spans: &mut minijinja::MacroSpans,
) -> FsResult<String> {
    let edits = ctx
        .inner
        .sql_rewriter
        .rewrite(node.as_ref(), &ctx.inner.arg, &sql)?;
    if edits.is_empty() {
        return Ok(sql);
    }
    let mapping = EditMapping::new(edits);
    let edited = mapping.apply(&sql);
    mapping.remap_macro_spans(macro_spans, &edited);
    Ok(edited)
}

/// Restore the complete rendered result only when execution events are not needed.
fn cached_render(
    node: &Arc<dyn InternalDbtNodeAttributes>,
    ctx: &TaskRunnerCtx,
) -> Option<(SqlInstruction, Arc<SccHashMap<String, MinijinjaValue>>)> {
    // The compiled-SQL cache does not store render events, and what a model written in
    // MetricFlow SQL compiles to depends on more than its file.
    if dbt_flags::WRITE_RENDER_TRACE.enabled() || is_metricflow_sql(node.as_ref()) {
        return None;
    }
    let (rendered_sql, macro_spans, reclassify_spans) = ctx
        .inner
        .compiled_sql_cache
        .try_get_compiled_sql(&ctx.inner.arg.io, node.common())?;
    let config_map = Arc::new(convert_yml_to_scc_map(node.serialized_config()));
    emit_compiled_code(node, ctx, &rendered_sql);
    // The cache returns raw components; the factory rebuilds CompiledSpans.
    let spans = ctx
        .rendering_listener_factory
        .create_spans(macro_spans, reclassify_spans);
    Some((
        SqlInstruction {
            fqn: vec![
                node.base().database.clone(),
                node.base().schema.clone(),
                node.base().alias.clone(),
            ],
            sql: rendered_sql,
            original_path: node.common().original_file_path.to_path_buf(),
            spans,
        },
        config_map,
    ))
}

/// The exact Jinja input and its display and on-disk source identities.
struct ModelRenderInput<'a> {
    source: &'a str,
    capture_trace: bool,
    filename: &'a Path,
    source_path: &'a Path,
}

fn render_model_sql(
    node: &Arc<dyn InternalDbtNodeAttributes>,
    ctx: &TaskRunnerCtx,
    compile_context: &impl Serialize,
    input: &ModelRenderInput<'_>,
) -> FsResult<String> {
    // Unit-test overrides are not the model's canonical render context.
    if input.capture_trace && dbt_flags::WRITE_RENDER_TRACE.enabled() {
        ctx.inner
            .render_trace_attempts
            .lock()
            .insert(node.unique_id().to_owned());
        let trace = render_sql_with_trace(
            input.source,
            &ctx.env,
            compile_context,
            ctx.rendering_listener_factory.as_ref(),
            input.filename,
        )
        .map_err(|error| error.with_location(input.filename.to_path_buf()))?;
        Ok(write_model_render_trace(node, ctx, input, trace))
    } else {
        Ok(render_sql(
            input.source,
            &ctx.env,
            compile_context,
            ctx.rendering_listener_factory.as_ref(),
            input.filename,
        )
        .map_err(|error| error.with_location(input.filename.to_path_buf()))?)
    }
}

fn write_model_render_trace(
    node: &Arc<dyn InternalDbtNodeAttributes>,
    ctx: &TaskRunnerCtx,
    input: &ModelRenderInput<'_>,
    trace: RenderTrace,
) -> String {
    let rendered = trace.rendered.clone();
    let artifact = ModelRenderTrace {
        protocol_version: 2,
        dbt_version: env!("CARGO_PKG_VERSION"),
        invocation_id: ctx.inner.arg.io.invocation_id.to_string(),
        unique_id: node.unique_id().to_owned(),
        filename: input.filename.to_path_buf(),
        source_path: input.source_path.to_path_buf(),
        render_stage: "jinja_before_ephemeral_injection",
        trace,
    };
    ctx.inner.render_traces.lock().push(artifact);
    rendered
}

fn report_rendering_progress(node: &Arc<dyn InternalDbtNodeAttributes>, ctx: &TaskRunnerCtx) {
    let io = &ctx.inner.arg.io;

    if let Some(reporter) = io.status_reporter.as_ref() {
        // Status lines always cite the definition path so users see where they wrote the
        // code, not a phase-specific artifact. (Errors, in contrast, use phase-accurate
        // paths so the user can open the actual file that failed.)
        let display_path = node
            .get_node_path(
                NodePathKind::Definition,
                io.in_dir.as_path(),
                io.out_dir.as_path(),
            )
            .display()
            .to_string();

        reporter.show_progress(RENDERING, display_path.as_ref(), None);
    }
}

fn emit_compiled_code(
    node: &Arc<dyn InternalDbtNodeAttributes>,
    ctx: &TaskRunnerCtx,
    rendered_sql_maybe_with_cte: &str,
) {
    let io = &ctx.inner.arg.io;

    // Emit compiled SQL events for all node types. Downstream layers decide filtering.
    let compiled_absolute_path = ctx
        .inner
        .compiled_sql_cache
        .get_compiled_sql_path(io, node.common());
    let compiled_relative_path =
        stdfs::diff_paths(&compiled_absolute_path, &io.in_dir).unwrap_or(compiled_absolute_path);

    emit_debug_event(
        CompiledCode {
            relative_path: compiled_relative_path.to_string_lossy().to_string(),
            sql: rendered_sql_maybe_with_cte.to_string(),
            unique_id: node.common().unique_id.clone(),
            node_name: node.common().name.clone(),
        },
        None,
    );
}

/// Render a Python model without Jinja processing
fn render_python_model(
    node: &Arc<dyn InternalDbtNodeAttributes>,
    ctx: &mut TaskRunnerCtx,
    raw_python: &str,
    base_context: &MinijinjaValue,
) -> FsResult<(SqlInstruction, Arc<SccHashMap<String, MinijinjaValue>>)> {
    let (compile_context, config_map) = ctx.build_compile_node_context(
        node.clone(),
        base_context,
        DependencyValidationConfig::new_validated(),
    )?;

    let postfix_template = "{{ py_script_postfix(model) }}";
    let rendered_postfix = render_sql(
        postfix_template,
        &ctx.env,
        &compile_context,
        ctx.rendering_listener_factory.as_ref(),
        &PathBuf::from("py_script_postfix"),
    )
    .map_err(|e| *e)?;

    let compiled_python = format!("{}\n\n{}", raw_python.trim_end(), rendered_postfix);

    emit_compiled_code(node, ctx, &compiled_python);

    ctx.inner.compiled_sql_cache.set_compiled_sql(
        &ctx.inner.arg.io,
        node.common(),
        &compiled_python,
        &MacroSpansOnly::default(),
    )?;

    Ok((
        SqlInstruction {
            fqn: vec![
                node.base().database.clone(),
                node.base().schema.clone(),
                node.base().alias.clone(),
            ],
            sql: compiled_python,
            original_path: node.common().original_file_path.to_path_buf(),
            spans: Box::<MacroSpansOnly>::default(),
        },
        config_map,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbt_jinja_utils::jinja_environment::JinjaEnv;
    use dbt_jinja_utils::listener::DefaultRenderingEventListenerFactory;
    use minijinja::Environment;
    use std::collections::BTreeMap;

    #[test]
    fn render_trace_example_matches_fixture() {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/render_trace/example.sql"
        ));
        let mut environment = Environment::new();
        environment.set_keep_trailing_newline(true);
        let filename = Path::new("models/trace.sql");
        let trace = render_sql_with_trace(
            source,
            &JinjaEnv::new(environment),
            &BTreeMap::<String, MinijinjaValue>::new(),
            &DefaultRenderingEventListenerFactory::default(),
            filename,
        )
        .unwrap();
        assert!(trace.rendered.contains("select 2 as n union all"));
        assert!(trace.rendered.contains("select 4 as n"));
        assert!(!trace.rendered.contains("skipped"));
        for kind in [
            "literal",
            "templated",
            "comment",
            "loop_iteration",
            "loop_skipped",
        ] {
            assert!(
                trace.events.iter().any(|event| event.kind == kind),
                "missing {kind}"
            );
        }
    }
}
