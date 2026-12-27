"""Unit tests for `dbt._engine`: engine choice and the version guards. No engine runs.

The installed distributions and entry points are faked, so these run against any
wheel (or none).
"""

from types import ModuleType, SimpleNamespace
from typing import Dict, List, Optional

import pytest
from dbt import _engine
from dbt._engine import EngineError, check_installation, load_engine

F = ".".join(map(str, _engine.LAYOUT_FLOOR))


def _engine_module(priority: int, tag: str) -> ModuleType:
    module = ModuleType(f"engine_{tag}")
    module.PRIORITY = priority  # type: ignore[attr-defined]
    module.load = lambda: SimpleNamespace(tag=tag)  # type: ignore[attr-defined]
    return module


def _entry_point(name: str, priority: int, dist_version: Optional[str]) -> SimpleNamespace:
    dist = SimpleNamespace(version=dist_version) if dist_version is not None else None
    return SimpleNamespace(name=name, load=lambda: _engine_module(priority, name), dist=dist)


@pytest.fixture
def environment(monkeypatch):
    """Fake the installed distributions and registered engines for one test."""

    def configure(versions: Dict[str, str], engines: List[SimpleNamespace]) -> None:
        def fake_version(name: str) -> str:
            if name not in versions:
                raise _engine.metadata.PackageNotFoundError(name)
            return versions[name]

        monkeypatch.setattr(_engine.metadata, "version", fake_version)
        monkeypatch.setattr(_engine.metadata, "entry_points", lambda group: engines)
        monkeypatch.setattr(_engine, "_engine", None)

    return configure


def test_open_source_engine_alone(environment):
    environment({"dbt-core": F}, [_entry_point("oss", 0, F)])
    assert load_engine().tag == "oss"


def test_proprietary_engine_alone_needs_no_dbt_core(environment):
    environment({"dbt": F}, [_entry_point("proprietary", 100, F)])
    assert load_engine().tag == "proprietary"


def test_highest_priority_wins_when_both_are_installed(environment):
    environment(
        {"dbt-core": F, "dbt": F},
        [_entry_point("oss", 0, F), _entry_point("proprietary", 100, F)],
    )
    assert load_engine().tag == "proprietary"


def test_dbt_oss_with_matching_dbt_core(environment):
    environment({"dbt-core": F, "dbt-oss": F}, [_entry_point("oss", 0, F)])
    assert load_engine().tag == "oss"


def test_engine_is_loaded_once(environment):
    environment({"dbt-core": F}, [_entry_point("oss", 0, F)])
    assert load_engine() is load_engine()


def test_dbt_newer_than_dbt_core_names_both_and_repairs_to_the_lower(environment):
    environment(
        {"dbt-core": "2.1.1", "dbt": "2.1.2"},
        [_entry_point("oss", 0, "2.1.1"), _entry_point("proprietary", 100, "2.1.2")],
    )
    with pytest.raises(EngineError) as error:
        load_engine()
    message = str(error.value)
    assert "dbt packages are at different versions" in message
    assert "dbt==2.1.2" in message and "dbt-core==2.1.1" in message
    assert "pip install dbt==2.1.1 dbt-core==2.1.1" in message


def test_dbt_core_newer_than_dbt(environment):
    environment(
        {"dbt-core": "2.1.2", "dbt": "2.1.1"},
        [_entry_point("oss", 0, "2.1.2"), _entry_point("proprietary", 100, "2.1.1")],
    )
    with pytest.raises(EngineError, match=r"pip install dbt==2.1.1 dbt-core==2.1.1"):
        load_engine()


def test_dbt_oss_with_a_different_dbt_core(environment):
    environment({"dbt-core": "2.1.2", "dbt-oss": "2.1.1"}, [_entry_point("oss", 0, "2.1.2")])
    with pytest.raises(EngineError, match="dbt-core==2.1.1 dbt-oss==2.1.1"):
        load_engine()


def test_repair_lists_only_installed_packages(environment):
    environment({"dbt-core": "2.1.2", "dbt": "2.1.1"}, [_entry_point("oss", 0, "2.1.2")])
    with pytest.raises(EngineError) as error:
        load_engine()
    assert "dbt-oss" not in str(error.value)


def test_engine_distribution_must_match_the_common_version(environment):
    environment({"dbt-core": F}, [_entry_point("oss", 0, "9.9.9")])
    with pytest.raises(EngineError, match="different versions"):
        load_engine()


@pytest.mark.parametrize("legacy", ["dbt", "dbt-oss"])
def test_legacy_distribution_is_refused_and_not_to_be_uninstalled(environment, legacy):
    environment({"dbt-core": F, legacy: "2.0.11"}, [_entry_point("oss", 0, F)])
    with pytest.raises(EngineError) as error:
        load_engine()
    message = str(error.value)
    assert f"{legacy} 2.0.11" in message
    assert f"pip install -U {legacy}" in message
    assert "Do not uninstall" in message


def test_legacy_dbt_core_is_not_a_legacy_distribution(environment):
    # `dbt-core` 2.0.x only ever shipped the open-source engine under that name.
    check_installation({"dbt-core": "2.0.11"}, None)


@pytest.mark.parametrize("version", [F, f"{F}rc1", f"{F}.dev3", "2.3.0", "3.0.0"])
def test_no_guard_at_or_above_the_floor(version):
    check_installation({"dbt": version, "dbt-core": version}, version)


@pytest.mark.parametrize("version", ["2.0.0", "2.0.11", "2.0.11rc1", "1.12.6"])
def test_guard_below_the_floor(version):
    with pytest.raises(EngineError, match="before the shared dbt layout"):
        check_installation({"dbt": version}, None)


def test_pre_release_suffixes_order_before_the_final_release():
    with pytest.raises(EngineError, match=r"pip install dbt==2.1.1rc1 dbt-core==2.1.1rc1"):
        check_installation({"dbt": "2.1.1", "dbt-core": "2.1.1rc1"}, None)


def test_no_engine_registered(environment):
    environment({}, [])
    with pytest.raises(EngineError, match="no dbt engine is installed"):
        load_engine()


def test_missing_distribution_is_not_an_error():
    check_installation({}, None)
