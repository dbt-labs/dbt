import os
from datetime import date
from importlib import metadata as importlib_metadata
from typing import List, Optional

from dbt.events.types import V2InstallWarning
from dbt_common.events.functions import fire_event

# From this date, an unpinned install of dbt-core with one of these adapters resolves to dbt v2.
V2_DEFAULT_DATE = date(2027, 2, 2)

AFFECTED_ADAPTERS = ("dbt-snowflake", "dbt-bigquery", "dbt-redshift")

SUPPRESS_ENV_VAR = "DBT_ENGINE_SUPPRESS_V2_INSTALL_WARNING"

# Width of the "HH:MM:SS  " prefix the default stdout logger puts on the first line of an
# event. Continuation lines get no prefix, so they are padded to line up under the message text.
_LOG_PREFIX_WIDTH = 10

_MESSAGE = """\
!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!   WARNING   !!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!
!! {when} February 2, 2027, an unpinned install of 'dbt-core' alone or together with
!! 'dbt-snowflake', 'dbt-bigquery' or 'dbt-redshift' from PyPI installs dbt v2, a new
!! major version. dbt v2 is not fully compatible with dbt v1, so a project that runs
!! today can fail after that upgrade. Other adapters are not affected.
!!
!! You are running dbt-core {core_version} with {adapters}. If your install command
!! or requirements file does not pin a version, your next install or upgrade{after_date}
!! gets dbt v2.
!!
!! To stay on dbt v1, pin the packages you have installed:
!!     {pin_command}
!!
!! To move to dbt v2, start here:
!!     https://docs.getdbt.com/guides/prepare-v2-upgrade
!!
!! To read more about this change, see:
!!     https://docs.getdbt.com/docs/dbt/dbt-namespace-migration
!!
!! To turn this message off, set this environment variable:
!!     DBT_ENGINE_SUPPRESS_V2_INSTALL_WARNING=true
!! or add this to dbt_project.yml:
!!     flags:
!!       suppress_v2_install_warning: true
!! This only hides the message. It does not pin anything, so pin first.
!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!"""

_SHORT_MESSAGE = """\
{when} February 2, 2027, an unpinned install of 'dbt-core' alone or together with 'dbt-snowflake', 'dbt-bigquery' or 'dbt-redshift' from PyPI installs dbt v2, a new major version.
You are running dbt-core {core_version} with {adapters}. If your install command or requirements file does not pin a version, your next install or upgrade{after_date} gets dbt v2.
To stay on dbt v1, pin the packages you have installed: {pin_command}
Read more: https://docs.getdbt.com/docs/dbt/dbt-namespace-migration
Hide this message: DBT_ENGINE_SUPPRESS_V2_INSTALL_WARNING=true"""


def get_installed_affected_adapters() -> List[str]:
    installed = []
    for name in AFFECTED_ADAPTERS:
        try:
            importlib_metadata.version(name)
        except importlib_metadata.PackageNotFoundError:
            continue
        installed.append(name)
    return installed


def _render(template: str, core_version: str, adapters: List[str], today: date) -> str:
    since = today >= V2_DEFAULT_DATE
    packages = " ".join(f'"{name}<2"' for name in ["dbt-core", *adapters])
    message = template.format(
        when="Since" if since else "Starting",
        after_date="" if since else " after that date",
        core_version=core_version,
        adapters=" and ".join(filter(None, [", ".join(adapters[:-1]), adapters[-1]])),
        pin_command=f"pip install {packages}",
    )
    return message.replace("\n", "\n" + " " * _LOG_PREFIX_WIDTH)


def build_message(core_version: str, adapters: List[str], today: Optional[date] = None) -> str:
    return _render(_MESSAGE, core_version, adapters, today or date.today())


def build_short_message(
    core_version: str, adapters: List[str], today: Optional[date] = None
) -> str:
    return _render(_SHORT_MESSAGE, core_version, adapters, today or date.today())


def warn_v2_install(core_version: str, short: bool = False) -> None:
    """Tell users of the affected adapters that unpinned installs get dbt v2 from V2_DEFAULT_DATE."""
    adapters = get_installed_affected_adapters()
    if not adapters:
        return
    build = build_short_message if short else build_message
    fire_event(V2InstallWarning(msg=build(core_version, adapters)))


def warn_v2_install_on_version(core_version: str) -> None:
    """`--version` is an eager option, so flags are not resolved yet: honor only the env var."""
    if os.environ.get(SUPPRESS_ENV_VAR, "").strip().lower() in (
        "1",
        "true",
        "t",
        "yes",
        "y",
        "on",
    ):
        return
    warn_v2_install(core_version, short=True)
