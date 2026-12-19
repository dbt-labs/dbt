from dbt._engine import EngineError, load_engine
from dbt.runner import (  # noqa: F401
    DbtRunnerError,
    dbtRunner,
    dbtRunnerResult,
)


def cli() -> None:
    """Console-script entrypoint; hands argv to the engine and exits — never returns."""
    import sys

    try:
        engine = load_engine()
    except EngineError as exc:
        sys.exit(f"dbt: {exc}")
    engine.run_cli(sys.argv)
