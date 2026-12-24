#!/usr/bin/env python3
"""Check that the built dbt wheels share the shim and nothing else.

`dbt-core`, `dbt` and `dbt-oss` all ship the `dbt` shim package and the `dbt`
console script, byte for byte, and each engine lives in a module of its own. pip
never checks for two packages writing one path, so this is the only thing that
keeps the layout safe: if one copy of the shim differs, whichever package was
installed last wins.

Fails when, across the wheels given:

* the shim files (everything under `dbt/`) differ in content, or one wheel lacks a
  file another has,
* the `console_scripts` entry points differ, or
* any other install path is shipped by more than one wheel, or
* a `dbt-oss` wheel does not require exactly `dbt-core==<its own version>`.

Empty files are ignored. `.data` directories map to the install path they land on, so
a driver under `<name>.data/data/lib/dbt/` is compared as `data/lib/dbt/`.

Usage: check_wheel_layout.py WHEEL [WHEEL ...]
"""

from __future__ import annotations

import argparse
import hashlib
import re
import sys
import zipfile
from collections import defaultdict
from pathlib import Path
from typing import Dict, List, Set

SHIM_PREFIX = "dbt/"

# Where each wheel `.data` scheme installs to; purelib and platlib are the same
# directory (site-packages) on every platform we ship.
_DATA_SCHEMES = {
    "purelib": "",
    "platlib": "",
    "scripts": "bin/",
    "data": "data/",
    "headers": "include/",
}


def _install_path(name: str) -> str | None:
    """The path a wheel member installs to, or None if it is not installed content."""
    parts = name.split("/")
    if parts[0].endswith(".dist-info"):
        return None
    if parts[0].endswith(".data") and len(parts) > 2:
        scheme = parts[1]
        if scheme not in _DATA_SCHEMES:
            raise ValueError(f"unknown wheel data scheme {scheme!r} in {name}")
        return _DATA_SCHEMES[scheme] + "/".join(parts[2:])
    return name


def _console_scripts(archive: zipfile.ZipFile) -> Set[str]:
    members = [
        n for n in archive.namelist() if re.fullmatch(r"[^/]+\.dist-info/entry_points\.txt", n)
    ]
    scripts: Set[str] = set()
    for member in members:
        section = ""
        for raw in archive.read(member).decode().splitlines():
            line = raw.strip()
            if line.startswith("[") and line.endswith("]"):
                section = line[1:-1]
            elif section == "console_scripts" and line:
                scripts.add(re.sub(r"\s*=\s*", " = ", line))
    return scripts


def _metadata(archive: zipfile.ZipFile) -> tuple[str, str, List[str]]:
    """Name, version and `Requires-Dist` lines of the wheel's METADATA."""
    members = [n for n in archive.namelist() if re.fullmatch(r"[^/]+\.dist-info/METADATA", n)]
    name = version = ""
    requires: List[str] = []
    for line in archive.read(members[0]).decode().splitlines() if members else []:
        if line.startswith("Name: "):
            name = re.sub(r"[-_.]+", "-", line[6:].strip()).lower()
        elif line.startswith("Version: "):
            version = line[9:].strip()
        elif line.startswith("Requires-Dist: "):
            requires.append(line[15:].strip())
        elif not line:
            break
    return name, version, requires


def _dbt_oss_pin_problem(wheel: Path) -> str | None:
    """Why a `dbt-oss` wheel does not pin `dbt-core` to its own version, if it does not."""
    with zipfile.ZipFile(wheel) as archive:
        name, version, requires = _metadata(archive)
    if name != "dbt-oss":
        return None
    core = [r for r in requires if re.match(r"dbt-core\b", r, re.IGNORECASE)]
    wanted = f"dbt-core=={version}"
    if [re.sub(r"[\s()]", "", r) for r in core] != [wanted]:
        return f"{wheel.name}: must require exactly {wanted}, found {core or 'no dbt-core'}"
    return None


def _read(wheel: Path) -> tuple[Dict[str, str], Set[str]]:
    """Map of install path to content hash (empty files left out), and console scripts."""
    files: Dict[str, str] = {}
    with zipfile.ZipFile(wheel) as archive:
        for info in archive.infolist():
            if info.is_dir() or info.file_size == 0:
                continue
            path = _install_path(info.filename)
            if path is not None:
                files[path] = hashlib.sha256(archive.read(info)).hexdigest()
        return files, _console_scripts(archive)


def check(wheels: List[Path]) -> List[str]:
    """Every way the wheels break the layout, as messages; empty when they do not."""
    contents = {wheel.name: _read(wheel) for wheel in wheels}
    problems: List[str] = []

    shim_paths = {
        path for files, _ in contents.values() for path in files if path.startswith(SHIM_PREFIX)
    }
    for path in sorted(shim_paths):
        hashes = {name: files.get(path) for name, (files, _) in contents.items()}
        if len(set(hashes.values())) > 1:
            missing = sorted(name for name, digest in hashes.items() if digest is None)
            detail = f"missing from {', '.join(missing)}" if missing else "content differs"
            problems.append(f"shim file {path}: {detail}")

    scripts = {name: scripts for name, (_, scripts) in contents.items()}
    if len({frozenset(s) for s in scripts.values()}) > 1:
        shown = "; ".join(f"{name}: {sorted(s)}" for name, s in sorted(scripts.items()))
        problems.append(f"console_scripts differ: {shown}")

    owners: Dict[str, List[str]] = defaultdict(list)
    for name, (files, _) in contents.items():
        for path in files:
            if not path.startswith(SHIM_PREFIX):
                owners[path].append(name)
    for path, names in sorted(owners.items()):
        if len(names) > 1:
            problems.append(f"{path} is shipped by more than one wheel: {', '.join(sorted(names))}")

    for wheel in wheels:
        problem = _dbt_oss_pin_problem(wheel)
        if problem:
            problems.append(problem)

    return problems


def main(argv: List[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("wheels", nargs="+", type=Path)
    problems = check(parser.parse_args(argv).wheels)
    for problem in problems:
        print(f"error: {problem}", file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
