from unittest import mock

import pytest

from dbt import v2_install_warning
from dbt.events.types import V2InstallWarning
from dbt.v2_install_warning import (
    get_installed_affected_adapters,
    warn_v2_install,
    warn_v2_install_on_version,
)


def _installed(*names):
    def fake_version(name):
        if name in names:
            return "1.0.0"
        raise v2_install_warning.importlib_metadata.PackageNotFoundError(name)

    return mock.patch.object(v2_install_warning.importlib_metadata, "version", fake_version)


class TestGetInstalledAffectedAdapters:
    def test_none_installed(self):
        with _installed("dbt-postgres", "dbt-databricks"):
            assert get_installed_affected_adapters() == []

    def test_only_affected_adapters_are_reported_in_stable_order(self):
        with _installed("dbt-redshift", "dbt-postgres", "dbt-snowflake"):
            assert get_installed_affected_adapters() == ["dbt-snowflake", "dbt-redshift"]


class TestWarnV2Install:
    def test_fires_info_event_when_affected_adapter_installed(self):
        with _installed("dbt-snowflake"), mock.patch.object(
            v2_install_warning, "fire_event"
        ) as fire:
            warn_v2_install("1.13.0")
        fire.assert_called_once()
        event = fire.call_args.args[0]
        assert isinstance(event, V2InstallWarning)
        assert event.level_tag() == "info"

    def test_silent_without_affected_adapter(self):
        with _installed("dbt-postgres"), mock.patch.object(
            v2_install_warning, "fire_event"
        ) as fire:
            warn_v2_install("1.13.0")
        fire.assert_not_called()

    @pytest.mark.parametrize("value", ["true", "1", "TRUE", "yes", "on"])
    def test_version_notice_honors_env_var(self, monkeypatch, value):
        monkeypatch.setenv("DBT_ENGINE_SUPPRESS_V2_INSTALL_WARNING", value)
        with _installed("dbt-snowflake"), mock.patch.object(
            v2_install_warning, "fire_event"
        ) as fire:
            warn_v2_install_on_version("1.13.0")
        fire.assert_not_called()

    def test_version_notice_fires_without_env_var(self, monkeypatch):
        monkeypatch.delenv("DBT_ENGINE_SUPPRESS_V2_INSTALL_WARNING", raising=False)
        with _installed("dbt-snowflake"), mock.patch.object(
            v2_install_warning, "fire_event"
        ) as fire:
            warn_v2_install_on_version("1.13.0")
        fire.assert_called_once()
