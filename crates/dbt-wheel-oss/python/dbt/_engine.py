"""Chooses the engine this installation runs, and refuses to run a broken mix of packages.

Three PyPI distributions ship this package byte for byte: `dbt-core`, `dbt` and
`dbt-oss`. The compiled engines do not overlap: each lives in its own module
(`dbt_oss_engine`, ...) and registers itself in the `dbt.engines` entry-point
group. This module loads the registered engine with the highest `PRIORITY`, so it
never names a particular engine.

Because no package owns the shared files, pip cannot keep them consistent, so
this module checks at run time instead:

* the installed `dbt-core`, `dbt` and `dbt-oss` must be at the same version, and
* a `dbt` or `dbt-oss` from before this layout must not still be installed.

Both checks stop with a message that says how to repair the environment.
"""

from __future__ import annotations

import re
from importlib import metadata
from types import ModuleType
from typing import Dict, List, Mapping, NamedTuple, Optional, Tuple

ENGINE_GROUP = "dbt.engines"

# Every distribution that ships this module. Whichever of them are installed must
# be at one version.
SHIM_DISTRIBUTIONS = ("dbt-core", "dbt", "dbt-oss")

# The two that existed as full builds before this layout.
LEGACY_DISTRIBUTIONS = ("dbt", "dbt-oss")

# F: the first release in this layout. Older `dbt` / `dbt-oss` wheels ship their own
# engine and their own copy of the shim. The 2.x adapters require `dbt>=F`, so keep
# the two in step.
LAYOUT_FLOOR: Tuple[int, ...] = (2, 1, 1)


class EngineError(RuntimeError):
    """The installed packages cannot run dbt. The message says how to repair them."""


class _Candidate(NamedTuple):
    name: str
    priority: int
    module: ModuleType
    dist_version: Optional[str]


def _release(version: str) -> Tuple[int, ...]:
    """The numeric release segment of a version: `2.1.0rc1` -> (2, 1, 0)."""
    match = re.match(r"\d+(?:\.\d+)*", version)
    return tuple(int(part) for part in match.group().split(".")) if match else ()


def _order(version: str) -> Tuple[Tuple[int, ...], int, str]:
    """Sort key: release segment, then a pre- or dev release before the final one."""
    release = _release(version)
    suffix = version[len(".".join(map(str, release))) :]
    return (release, 0 if re.search(r"(a|b|rc|dev)", suffix) else 1, suffix)


def installed_versions() -> Dict[str, str]:
    """Versions of whichever shim-carrying distributions are installed."""
    found: Dict[str, str] = {}
    for name in SHIM_DISTRIBUTIONS:
        try:
            found[name] = metadata.version(name)
        except metadata.PackageNotFoundError:
            continue
    return found


def check_installation(versions: Mapping[str, str], engine_version: Optional[str] = None) -> None:
    """Raise `EngineError` unless the installed distributions agree.

    `versions` maps installed distribution name to version. `engine_version` is the
    version of the distribution that provides the selected engine, if known.
    `dbt-core` need not be installed: a plain `pip install dbt` has none.
    """
    for name in LEGACY_DISTRIBUTIONS:
        version = versions.get(name)
        if version is not None and _release(version) < LAYOUT_FLOOR:
            raise EngineError(
                f"{name} {version} is from before the shared dbt layout. It ships its own "
                "engine and its own copy of the files of this version, so the two cannot run "
                f"together.\nUpgrade it in place: pip install -U {name}\n"
                "Do not uninstall it: removing a legacy package deletes files this version needs."
            )

    expected = set(versions.values())
    if engine_version is not None:
        expected.add(engine_version)
    if len(expected) > 1:
        shown = ", ".join(f"{name}=={version}" for name, version in sorted(versions.items()))
        lowest = min(expected, key=_order)
        pins = " ".join(f"{name}=={lowest}" for name in sorted(versions))
        raise EngineError(
            f"dbt packages are at different versions: {shown}.\nRepair: pip install {pins}"
        )


def _candidates() -> List[_Candidate]:
    found: List[_Candidate] = []
    for entry_point in metadata.entry_points(group=ENGINE_GROUP):
        module = entry_point.load()
        dist = entry_point.dist
        found.append(
            _Candidate(
                name=entry_point.name,
                priority=int(getattr(module, "PRIORITY", 0)),
                module=module,
                dist_version=dist.version if dist is not None else None,
            )
        )
    return found


_engine: Optional[ModuleType] = None


def load_engine() -> ModuleType:
    """The compiled engine module for this installation; exposes `run_cli` and `DbtRunner`.

    Raises `EngineError` when the installation is inconsistent or has no engine.
    """
    global _engine
    if _engine is not None:
        return _engine

    candidates = _candidates()
    if not candidates:
        raise EngineError(
            "no dbt engine is installed. Install one, for example: pip install dbt-oss\n"
            "If a dbt package was removed on its own, restore the command with: "
            "pip install --force-reinstall --no-deps dbt-core"
        )
    # Highest priority wins; the name only makes a tie deterministic.
    chosen = max(candidates, key=lambda c: (c.priority, c.name))
    check_installation(installed_versions(), chosen.dist_version)

    _engine = chosen.module.load()
    return _engine
