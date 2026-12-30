"""Opt-in provenance is produced by the same runtime as ordinary compilation."""

import contextlib
import json
import os

import pytest
from render_trace_goldens import normalize_trace

TRACE_TABLE = "info_schema/v1/dbt.render_traces.parquet"
TRACE_EPOCHS = "private/metadata/compile/render_traces/v1_*.parquet"
TRACE_ENV_VAR = "DBT_ENGINE_EXPERIMENTAL_WRITE_RENDER_TRACE"


@contextlib.contextmanager
def render_trace_enabled(enabled: bool = True):
    previous = os.environ.get(TRACE_ENV_VAR)
    if enabled:
        os.environ[TRACE_ENV_VAR] = "1"
    else:
        os.environ.pop(TRACE_ENV_VAR, None)
    try:
        yield
    finally:
        if previous is None:
            os.environ.pop(TRACE_ENV_VAR, None)
        else:
            os.environ[TRACE_ENV_VAR] = previous


def invoke_traced(invoke, project, *args, **kwargs):
    with render_trace_enabled(True):
        return invoke(project, *args, **kwargs)


def events(trace):
    return trace["events"]


def preview_json(result, prefix):
    assert result.success, result.exception
    body = b"".join(result.preview)
    start = body.index(prefix)
    value, _ = json.JSONDecoder().raw_decode(body[start:].decode("utf-8", errors="ignore"))
    return value


def read_trace(project, invoke, parquet_path, unique_id):
    latest = (
        " qualify row_number() over (partition by unique_id order by ingested_at desc) = 1"
        if "*" in parquet_path
        else ""
    )
    result = invoke(
        project,
        "show",
        "--inline",
        (
            "select to_json(t) as trace_json "
            f"from read_parquet('{parquet_path}') t "
            f"where unique_id = '{unique_id}'{latest}"
        ),
        "--limit",
        "1",
    )
    return preview_json(result, b'{"protocol_version":')


def read_unique_ids(project, invoke, parquet_path):
    result = invoke(
        project,
        "show",
        "--inline",
        (
            "select to_json(coalesce("
            "list(distinct unique_id order by unique_id), [])) as trace_ids "
            f"from read_parquet('{parquet_path}')"
        ),
        "--limit",
        "1",
    )
    return preview_json(result, b"[")


def assert_matches_golden(project, invoke, trace):
    normalized = normalize_trace(trace)
    goldens = json.loads((project / "goldens/render_traces.json").read_text())
    assert normalized == goldens[trace["unique_id"]], json.dumps(
        normalized, indent=2, ensure_ascii=False
    )


def test_render_trace_matches_compile_and_preserves_provenance(tmp_project, invoke):
    project = tmp_project("render_trace")
    normal = invoke(project, "compile", "--select", "probe", "--target-path", "normal")
    assert normal.success, normal.exception
    assert not list(project.glob("normal/private/metadata/compile/render_traces/*.parquet"))

    traced = invoke_traced(
        invoke,
        project,
        "compile",
        "--select",
        "probe",
        "--target-path",
        "traced",
        "--generate-info-schema",
    )
    assert traced.success, traced.exception
    relative = "compiled/render_trace/models/probe"
    assert (project / "normal" / f"{relative}.sql").read_text() == (
        project / "traced" / f"{relative}.sql"
    ).read_text()

    trace = read_trace(project, invoke, f"traced/{TRACE_TABLE}", "model.render_trace.probe")
    assert list(project.glob(f"traced/{TRACE_EPOCHS}"))
    assert trace["protocol_version"] == 2
    assert trace["unique_id"] == "model.render_trace.probe"
    assert trace["render_stage"] == "jinja_before_ephemeral_injection"
    assert trace["source"] == (project / "models/probe.sql").read_bytes().decode("utf-8")
    # The parent CTE is injected after the traced Jinja render.
    assert "99 as base_value" not in trace["rendered"]
    assert "99 as base_value" in (project / "traced" / f"{relative}.sql").read_text()

    source = trace["source"].encode()
    rendered = trace["rendered"].encode()
    event_rows = events(trace)
    literals = [event for event in event_rows if event["kind"] == "literal"]
    for event in literals:
        assert (
            source[event["source_start"] : event["source_end"]]
            == rendered[event["rendered_start"] : event["rendered_end"]]
        )
    assert any(event["kind"] == "loop_iteration" for event in event_rows)
    assert len({event["source_start"] for event in literals}) < len(literals)

    # Reusing the target after a dependency changes must export a new render.
    macro = project / "macros/value.sql"
    macro.write_text(macro.read_text().replace("return(value)", "return(value + 10)"))
    repeated = invoke_traced(
        invoke,
        project,
        "compile",
        "--select",
        "probe",
        "--target-path",
        "traced",
        "--generate-info-schema",
    )
    assert repeated.success, repeated.exception
    refreshed = read_trace(project, invoke, f"traced/{TRACE_TABLE}", "model.render_trace.probe")
    assert refreshed["invocation_id"] != trace["invocation_id"]
    assert refreshed["rendered"] != trace["rendered"]
    assert "select 11 as value" in refreshed["rendered"]


def test_failed_render_does_not_export_successful_trace(tmp_project, invoke):
    project = tmp_project("render_trace")
    (project / "models/probe.sql").write_text("select {{ missing_function() }}")
    result = invoke_traced(invoke, project, "compile", "--select", "probe")
    assert not result.success
    assert not list(project.glob("target/private/metadata/compile/render_traces/*.parquet"))


def test_selected_compiles_retain_unselected_traces(tmp_project, invoke):
    project = tmp_project("render_trace")
    retained = project / "models/retained.sql"
    retained.write_text("select 1 as retained_value\n")
    flags = [
        "--generate-info-schema",
        "--write-metadata",
        "--static-analysis",
        "off",
    ]
    parquet_path = f"target/{TRACE_TABLE}"
    probe_id = "model.render_trace.probe"
    retained_id = "model.render_trace.retained"
    base_id = "model.render_trace.base"
    added_id = "model.render_trace.added"

    first = invoke_traced(invoke, project, "compile", "--select", "probe", "retained", *flags)
    assert first.success, first.exception
    assert read_unique_ids(project, invoke, parquet_path) == sorted(
        [base_id, probe_id, retained_id]
    )
    original = read_trace(project, invoke, parquet_path, retained_id)
    probe_before = read_trace(project, invoke, parquet_path, probe_id)

    selected = invoke_traced(invoke, project, "compile", "--select", "probe", *flags)
    assert selected.success, selected.exception
    assert read_unique_ids(project, invoke, parquet_path) == sorted(
        [base_id, probe_id, retained_id]
    )
    assert read_trace(project, invoke, parquet_path, retained_id) == original

    macro = project / "macros/value.sql"
    macro.write_text(macro.read_text().replace("return(value)", "return(value + 10)"))
    updated = invoke_traced(invoke, project, "compile", "--select", "probe", *flags)
    assert updated.success, updated.exception
    assert read_unique_ids(project, invoke, parquet_path) == sorted(
        [base_id, probe_id, retained_id]
    )
    assert read_trace(project, invoke, parquet_path, retained_id) == original
    probe_after = read_trace(project, invoke, parquet_path, probe_id)
    assert probe_after["invocation_id"] != probe_before["invocation_id"]
    assert "select 11 as value" in probe_after["rendered"]

    (project / "models/added.sql").write_text("select 2 as added_value\n")
    added = invoke_traced(invoke, project, "compile", "--select", "added", *flags)
    assert added.success, added.exception
    assert read_unique_ids(project, invoke, parquet_path) == sorted(
        [added_id, base_id, probe_id, retained_id]
    )
    assert read_trace(project, invoke, parquet_path, retained_id) == original
    added_trace = read_trace(project, invoke, parquet_path, added_id)

    retained.unlink()
    deleted = invoke_traced(invoke, project, "compile", "--select", "probe", *flags)
    assert deleted.success, deleted.exception
    assert read_unique_ids(project, invoke, parquet_path) == sorted([added_id, base_id, probe_id])
    assert read_trace(project, invoke, parquet_path, added_id) == added_trace

    probe = project / "models/probe.sql"
    source = probe.read_text()
    probe.write_text(
        "{% if execute %}{{ exceptions.raise_compiler_error('trace failure') }}{% endif %}\n"
        + source
    )
    failed = invoke_traced(invoke, project, "compile", "--select", "probe", *flags)
    assert not failed.success
    assert read_unique_ids(project, invoke, parquet_path) == sorted([added_id, base_id])
    assert read_trace(project, invoke, parquet_path, added_id) == added_trace

    probe.write_text(source)
    recovered = invoke_traced(invoke, project, "compile", "--select", "probe", *flags)
    assert recovered.success, recovered.exception
    assert read_unique_ids(project, invoke, parquet_path) == sorted([added_id, base_id, probe_id])
    assert read_trace(project, invoke, parquet_path, added_id) == added_trace


def test_failed_rerender_removes_stale_trace(tmp_project, invoke):
    project = tmp_project("render_trace")
    first = invoke_traced(invoke, project, "compile", "--select", "probe")
    assert first.success, first.exception
    assert "model.render_trace.probe" in read_unique_ids(project, invoke, f"target/{TRACE_EPOCHS}")

    (project / "models/probe.sql").write_text("select {{ missing_function() }}")
    failed = invoke_traced(invoke, project, "compile", "--select", "probe")
    assert not failed.success
    assert "model.render_trace.probe" not in read_unique_ids(
        project, invoke, f"target/{TRACE_EPOCHS}"
    )


def test_common_dbt_jinja_patterns_are_traced_columnarly(tmp_project, invoke):
    project = tmp_project("render_trace")
    result = invoke_traced(
        invoke,
        project,
        "compile",
        "--select",
        "common_patterns",
    )
    assert result.success, result.exception
    trace = read_trace(
        project, invoke, f"target/{TRACE_EPOCHS}", "model.render_trace.common_patterns"
    )
    assert_matches_golden(project, invoke, trace)
    event_rows = events(trace)
    source = trace["source"]
    rendered = trace["rendered"]

    assert trace["protocol_version"] == 2
    assert "source('raw', 'events')" in source
    assert "ref('base')" in source
    assert "adapter.dispatch('trace_column', 'render_trace')" in source
    assert "is_incremental()" in source
    assert '"account_id" as account_id' in rendered
    assert '"event_type" as event_type' in rendered
    assert "'dev' as dbt_target" in rendered
    assert "7 as trace_version" in rendered
    assert any(event["kind"] == "loop_iteration" for event in event_rows)
    assert any(event["kind"] == "block_start" for event in event_rows)


def test_package_star_macro_is_traced_columnarly(tmp_project, invoke):
    project = tmp_project("render_trace")
    (project / "packages.yml").write_text((project / "star_packages.yml").read_text())
    dependencies = invoke(project, "deps")
    assert dependencies.success, dependencies.exception

    result = invoke_traced(
        invoke,
        project,
        "compile",
        "--select",
        "common_patterns",
        "star_usage",
        "--threads",
        "4",
    )
    assert result.success, result.exception
    assert read_unique_ids(project, invoke, f"target/{TRACE_EPOCHS}") == [
        "model.render_trace.base",
        "model.render_trace.common_patterns",
        "model.render_trace.star_usage",
    ]
    trace = read_trace(project, invoke, f"target/{TRACE_EPOCHS}", "model.render_trace.star_usage")
    assert_matches_golden(project, invoke, trace)
    event_rows = events(trace)

    assert "dbt_utils.star(" in trace["source"]
    assert 'base_values."base_value"' in trace["rendered"]
    assert 'as "copied_base_value"' in trace["rendered"]
    assert 'base_values."created_at"' in trace["rendered"]
    assert "internal_note" not in trace["rendered"]
    assert any(event["kind"] == "macro" for event in event_rows)


def test_disabled_model_is_identified_in_manifest_without_trace(tmp_project, invoke):
    project = tmp_project("render_trace")
    (project / "models/disabled_model.sql").write_text("{{ config(enabled=false) }}\nselect 1\n")
    result = invoke_traced(
        invoke,
        project,
        "compile",
        "--select",
        "probe",
        "disabled_model",
    )
    assert result.success, result.exception
    manifest = json.loads((project / "target/manifest.json").read_text())
    disabled = manifest["disabled"]["model.render_trace.disabled_model"]
    assert len(disabled) == 1
    assert disabled[0]["config"]["enabled"] is False
    assert disabled[0]["original_file_path"].replace("\\", "/") == "models/disabled_model.sql"
    assert read_unique_ids(project, invoke, f"target/{TRACE_EPOCHS}") == [
        "model.render_trace.base",
        "model.render_trace.probe",
    ]


def test_selected_seed_leaves_existing_trace_epochs_unchanged(tmp_project, invoke):
    project = tmp_project("render_trace")
    traced = invoke_traced(invoke, project, "compile", "--select", "probe")
    assert traced.success, traced.exception

    macro = project / "macros/value.sql"
    macro.write_text(macro.read_text().replace("return(value)", "return(value + 10)"))
    retraced = invoke_traced(invoke, project, "compile", "--select", "probe")
    assert retraced.success, retraced.exception
    epochs = sorted(project.glob(f"target/{TRACE_EPOCHS}"))
    before = {epoch.name: epoch.read_bytes() for epoch in epochs}
    assert len(before) == 2

    seeds = project / "seeds"
    seeds.mkdir()
    (seeds / "seed_only.csv").write_text("value\n1\n")
    selected = invoke_traced(
        invoke,
        project,
        "compile",
        "--select",
        "seed_only",
    )
    assert selected.success, selected.exception
    after = {
        epoch.name: epoch.read_bytes() for epoch in sorted(project.glob(f"target/{TRACE_EPOCHS}"))
    }
    assert after == before


def test_trace_write_error_warns_without_failing_compile(tmp_project, invoke, capfd):
    project = tmp_project("render_trace")
    trace_dir = project / "target/private/metadata/compile/render_traces"
    trace_dir.parent.mkdir(parents=True)
    trace_dir.write_text("not a directory")

    result = invoke_traced(invoke, project, "compile", "--select", "probe")
    captured = capfd.readouterr()

    assert result.success, result.exception
    assert "render_traces" in captured.out + captured.err
    assert trace_dir.is_file()


@pytest.mark.parametrize("full_info_schema", [False, True])
def test_public_trace_table_requires_info_schema_generation(tmp_project, invoke, full_info_schema):
    project = tmp_project("render_trace")
    args = ["compile", "--select", "probe"]
    if full_info_schema:
        args.append("--generate-info-schema")
    result = invoke_traced(invoke, project, *args)
    assert result.success, result.exception
    private = read_trace(project, invoke, f"target/{TRACE_EPOCHS}", "model.render_trace.probe")
    if full_info_schema:
        public = read_trace(project, invoke, f"target/{TRACE_TABLE}", "model.render_trace.probe")
        assert public == private
        assert "dbt.render_traces" in (project / "target/info_schema/v1/views.sql").read_text()
    else:
        assert not (project / "target" / TRACE_TABLE).exists()


def test_info_schema_without_trace_flag_does_not_publish_retained_rows(tmp_project, invoke):
    project = tmp_project("render_trace")
    args = ["compile", "--select", "probe", "--generate-info-schema", "--static-analysis", "off"]
    first = invoke_traced(invoke, project, *args)
    assert first.success, first.exception
    assert read_unique_ids(project, invoke, f"target/{TRACE_TABLE}")
    (project / "models/probe.sql").unlink()
    second = invoke(
        project, "compile", "--select", "base", "--generate-info-schema", "--static-analysis", "off"
    )
    assert second.success, second.exception
    assert read_unique_ids(project, invoke, f"target/{TRACE_TABLE}") == []


def test_unit_override_render_preserves_canonical_trace(tmp_project, invoke):
    project = tmp_project("render_trace")
    (project / "models/probe.sql").write_text("select {{ var('trace_value', 1) }} as value")
    (project / "models/unit.yml").write_text(
        "unit_tests:\n  - name: override_trace\n    model: probe\n    overrides:\n"
        "      vars:\n        trace_value: 9\n    given: []\n"
        "    expect:\n      rows:\n        - {value: 9}\n"
    )
    flags = [
        "--generate-info-schema",
        "--static-analysis",
        "off",
    ]
    first = invoke_traced(invoke, project, "compile", "--select", "probe", *flags)
    assert first.success, first.exception
    canonical = read_trace(project, invoke, f"target/{TRACE_TABLE}", "model.render_trace.probe")
    tested = invoke_traced(invoke, project, "test", "--select", "test_type:unit", *flags)
    assert tested.success, tested.exception
    assert read_trace(project, invoke, f"target/{TRACE_TABLE}", canonical["unique_id"]) == canonical


def test_python_conversion_removes_retained_sql_trace(tmp_project, invoke):
    project = tmp_project("render_trace")
    flags = [
        "--generate-info-schema",
        "--static-analysis",
        "off",
    ]
    first = invoke_traced(invoke, project, "compile", "--select", "probe", *flags)
    assert first.success, first.exception
    (project / "models/probe.sql").unlink()
    (project / "models/probe.py").write_text(
        'def model(dbt, session):\n    dbt.config(materialized="table")\n    return None\n'
    )
    converted = invoke_traced(invoke, project, "compile", "--select", "probe", *flags)
    assert converted.success, converted.exception
    assert "model.render_trace.probe" not in read_unique_ids(
        project, invoke, f"target/{TRACE_TABLE}"
    )
