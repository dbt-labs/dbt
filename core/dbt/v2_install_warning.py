import os
import textwrap
from datetime import date
from importlib import metadata as importlib_metadata
from typing import List, Optional

from dbt.events.types import V2InstallWarning
from dbt_common.events.functions import fire_event

# From this date, an unpinned install of dbt-core with one of these adapters resolves to dbt v2.
V2_DEFAULT_DATE = date(2027, 2, 2)
_V2_DEFAULT_DATE_STR = "February 2, 2027"

AFFECTED_ADAPTERS = ("dbt-snowflake", "dbt-bigquery", "dbt-redshift")

SUPPRESS_ENV_VAR = "DBT_ENGINE_SUPPRESS_V2_INSTALL_WARNING"

_NAMESPACE_MIGRATION_URL = "https://docs.getdbt.com/docs/dbt/dbt-namespace-migration"
_PREPARE_UPGRADE_URL = "https://docs.getdbt.com/guides/prepare-v2-upgrade"

_BANNER_WIDTH = 98
_BORDER = "!!"
_TEXT_WIDTH = _BANNER_WIDTH - 2 * (len(_BORDER) + 1)

# Width of the "HH:MM:SS  " prefix the default stdout logger puts on the first line of an
# event. Continuation lines get no prefix, so the banner is shifted to line up under it.
_LOG_PREFIX_WIDTH = 10


def get_installed_affected_adapters() -> List[str]:
    installed = []
    for name in AFFECTED_ADAPTERS:
        try:
            importlib_metadata.version(name)
        except importlib_metadata.PackageNotFoundError:
            continue
        installed.append(name)
    return installed


def _join(names: List[str]) -> str:
    if len(names) <= 1:
        return "".join(names)
    return ", ".join(names[:-1]) + " and " + names[-1]


def _pin_command(adapters: List[str]) -> str:
    packages = " ".join(f'"{name}<2"' for name in ["dbt-core", *adapters])
    return f"pip install {packages}"


def _intro(today: date) -> str:
    verb = "Since" if today >= V2_DEFAULT_DATE else "Starting"
    return (
        f"{verb} {_V2_DEFAULT_DATE_STR}, an unpinned install of 'dbt-core' alone or together "
        "with 'dbt-snowflake', 'dbt-bigquery' or 'dbt-redshift' from PyPI installs dbt v2, a new "
        "major version. dbt v2 is not fully compatible with dbt v1, so a project that runs today "
        "can fail after that upgrade. Other adapters are not affected."
    )


def _installed_line(core_version: str, adapters: List[str], today: date) -> str:
    after = "" if today >= V2_DEFAULT_DATE else " after that date"
    return (
        f"You are running dbt-core {core_version} with {_join(adapters)}. If your install "
        "command or requirements file does not pin a version, your next install or upgrade"
        f"{after} gets dbt v2."
    )


def _wrap(text: str) -> List[str]:
    return textwrap.wrap(text, _TEXT_WIDTH, break_long_words=False, break_on_hyphens=False)


def _boxed(lines: List[str]) -> List[str]:
    return [f"{_BORDER} {line.ljust(_TEXT_WIDTH)} {_BORDER}" for line in lines]


def build_message(core_version: str, adapters: List[str], today: Optional[date] = None) -> str:
    today = today or date.today()
    body: List[str] = [
        *_wrap(_intro(today)),
        "",
        *_wrap(_installed_line(core_version, adapters, today)),
        "",
        "To stay on dbt v1, pin the packages you have installed:",
        f"    {_pin_command(adapters)}",
        "",
        "To move to dbt v2, start here:",
        f"    {_PREPARE_UPGRADE_URL}",
        "",
        "To read more about this change, see:",
        f"    {_NAMESPACE_MIGRATION_URL}",
        "",
        "To turn this message off, set this environment variable:",
        f"    {SUPPRESS_ENV_VAR}=true",
        "or add this to dbt_project.yml:",
        "    flags:",
        "      suppress_v2_install_warning: true",
        *_wrap("This only hides the message. It does not pin anything, so pin first."),
    ]
    title = " WARNING "
    top = title.center(_BANNER_WIDTH, "!")
    bottom = "!" * _BANNER_WIDTH
    indent = " " * _LOG_PREFIX_WIDTH
    banner = [top, *_boxed(body), bottom]
    return "\n".join([banner[0], *(f"{indent}{line}" for line in banner[1:])])


def build_short_message(
    core_version: str, adapters: List[str], today: Optional[date] = None
) -> str:
    today = today or date.today()
    indent = " " * _LOG_PREFIX_WIDTH
    return "\n".join(
        [
            f"{_intro(today)}",
            f"{indent}{_installed_line(core_version, adapters, today)}",
            f"{indent}To stay on dbt v1, pin the packages you have installed: "
            f"{_pin_command(adapters)}",
            f"{indent}Read more: {_NAMESPACE_MIGRATION_URL}",
            f"{indent}Hide this message: {SUPPRESS_ENV_VAR}=true",
        ]
    )


def warn_v2_install(core_version: str, short: bool = False) -> None:
    """Tell users of the affected adapters that unpinned installs get dbt v2 from V2_DEFAULT_DATE."""
    adapters = get_installed_affected_adapters()
    if not adapters:
        return
    build = build_short_message if short else build_message
    fire_event(V2InstallWarning(msg=build(core_version, adapters)))


def warn_v2_install_on_version(core_version: str) -> None:
    """`--version` is an eager option, so flags are not resolved yet: honor only the env var."""
    if os.environ.get(SUPPRESS_ENV_VAR, "").strip().lower() in ("1", "true", "t", "yes", "y"):
        return
    warn_v2_install(core_version, short=True)
