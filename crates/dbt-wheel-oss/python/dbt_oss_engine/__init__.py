"""The open-source engine, registered under the `dbt.engines` entry-point group.

Importing this package is cheap: `dbt/_engine.py` reads `PRIORITY` from every
registered engine and calls `load()` on the winner only, which is what imports
the compiled extension.
"""

from types import ModuleType

# The open-source engine only runs when nothing else is installed.
PRIORITY = 0


def load() -> ModuleType:
    """Import the compiled extension; it exposes `run_cli` and `DbtRunner`."""
    import dbt_oss_engine._core as core

    return core
