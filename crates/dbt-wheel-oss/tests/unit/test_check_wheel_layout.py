"""Unit tests for scripts/check_wheel_layout.py, on small synthetic wheels."""

import importlib.util
import zipfile
from pathlib import Path
from typing import Dict

import pytest

_SCRIPT = Path(__file__).parents[2] / "scripts" / "check_wheel_layout.py"
_spec = importlib.util.spec_from_file_location("check_wheel_layout", _SCRIPT)
assert _spec is not None and _spec.loader is not None
layout = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(layout)

SHIM = {
    "dbt/__init__.py": "",
    "dbt/_engine.py": "shim v1",
    "dbt/cli/main.py": "cli v1",
}
SCRIPTS = "[console_scripts]\ndbt = dbt.cli.main:cli\n"


def _wheel(
    tmp_path: Path,
    name: str,
    files: Dict[str, str],
    scripts: str = SCRIPTS,
    metadata: str | None = None,
) -> Path:
    path = tmp_path / f"{name}.whl"
    with zipfile.ZipFile(path, "w") as archive:
        for member, content in files.items():
            archive.writestr(member, content)
        archive.writestr(f"{name}-1.dist-info/entry_points.txt", scripts)
        archive.writestr(f"{name}-1.dist-info/METADATA", metadata or f"Name: {name}\n")
    return path


def _three(tmp_path: Path, **overrides: Dict[str, str]) -> list[Path]:
    engines = {
        "core": {"dbt_oss_engine/__init__.py": "oss", "dbt_oss_engine/_core.so": "oss-bin"},
        "dbt": {
            "dbt_engine/__init__.py": "prop",
            "dbt_engine/_core.so": "prop-bin",
            "dbt-1.data/data/lib/dbt/driver.so": "driver",
        },
        "oss": {},
    }
    return [
        _wheel(tmp_path, name, {**SHIM, **engines[name], **overrides.get(name, {})})
        for name in engines
    ]


def test_the_intended_layout_passes(tmp_path):
    assert layout.check(_three(tmp_path)) == []


def test_a_different_shim_file_fails(tmp_path):
    problems = layout.check(_three(tmp_path, dbt={"dbt/_engine.py": "shim v2"}))
    assert problems == ["shim file dbt/_engine.py: content differs"]


def test_a_missing_shim_file_names_the_wheel(tmp_path):
    wheels = _three(tmp_path)
    broken = _wheel(tmp_path, "oss", {k: v for k, v in SHIM.items() if k != "dbt/cli/main.py"})
    problems = layout.check([wheels[0], wheels[1], broken])
    assert problems == ["shim file dbt/cli/main.py: missing from oss.whl"]


def test_console_scripts_must_match(tmp_path):
    wheels = _three(tmp_path)
    other = _wheel(tmp_path, "oss", SHIM, scripts="[console_scripts]\ndbt = other:cli\n")
    problems = layout.check([wheels[0], wheels[1], other])
    assert len(problems) == 1 and problems[0].startswith("console_scripts differ")


def test_a_shared_engine_path_fails(tmp_path):
    problems = layout.check(
        _three(tmp_path, dbt={"dbt_oss_engine/_core.so": "other"}, oss={}),
    )
    assert problems == [
        "dbt_oss_engine/_core.so is shipped by more than one wheel: core.whl, dbt.whl"
    ]


def test_data_directories_map_to_their_install_path(tmp_path):
    clash = {"dbt-1.data/data/lib/dbt/driver.so": "x"}
    problems = layout.check(_three(tmp_path, core=clash))
    assert problems == [
        "data/lib/dbt/driver.so is shipped by more than one wheel: core.whl, dbt.whl"
    ]


def test_empty_files_are_ignored(tmp_path):
    wheels = _three(
        tmp_path, core={"dbt_oss_engine/py.typed": ""}, dbt={"dbt_oss_engine/py.typed": ""}
    )
    assert layout.check(wheels) == []


def test_unknown_data_scheme_is_an_error(tmp_path):
    with pytest.raises(ValueError, match="unknown wheel data scheme"):
        layout.check(_three(tmp_path, core={"x-1.data/mystery/f": "x"}))


def _dbt_oss(tmp_path: Path, requires: str) -> Path:
    return _wheel(
        tmp_path,
        "dbt_oss",
        SHIM,
        metadata=f"Metadata-Version: 2.4\nName: dbt-oss\nVersion: 2.1.1\n{requires}\n",
    )


def test_dbt_oss_pinned_to_its_own_dbt_core_version_passes(tmp_path):
    assert layout.check([_dbt_oss(tmp_path, "Requires-Dist: dbt-core==2.1.1")]) == []


@pytest.mark.parametrize(
    "requires",
    [
        "Requires-Dist: dbt-core==2.1.0",
        "Requires-Dist: dbt-core>=2.1.1",
        "Requires-Dist: dbt-core==0.0.0",
        "",
    ],
)
def test_dbt_oss_with_any_other_dbt_core_requirement_fails(tmp_path, requires):
    problems = layout.check([_dbt_oss(tmp_path, requires)])
    assert len(problems) == 1 and "must require exactly dbt-core==2.1.1" in problems[0]
