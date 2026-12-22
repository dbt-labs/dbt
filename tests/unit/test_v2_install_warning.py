from datetime import date
from unittest import mock

import pytest

from dbt import v2_install_warning
from dbt.events.types import V2InstallWarning
from dbt.v2_install_warning import (
    build_message,
    build_short_message,
    get_installed_affected_adapters,
    warn_v2_install,
    warn_v2_install_on_version,
)

BEFORE = date(2027, 1, 15)
AFTER = date(2027, 2, 2)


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


class TestBuildMessage:
    def test_before_cutoff(self):
        msg = build_message("1.13.0", ["dbt-snowflake"], today=BEFORE)
        assert "WARNING" in msg.splitlines()[0]
        assert "Starting February 2, 2027" in msg
        assert "You are running dbt-core 1.13.0 with dbt-snowflake." in msg
        assert "your next install or upgrade after that date gets dbt v2." in msg
        assert 'pip install "dbt-core<2" "dbt-snowflake<2"' in msg
        assert "DBT_ENGINE_SUPPRESS_V2_INSTALL_WARNING=true" in msg
        assert "suppress_v2_install_warning: true" in msg
        assert "https://docs.getdbt.com/guides/prepare-v2-upgrade" in msg
        assert "https://docs.getdbt.com/docs/dbt/dbt-namespace-migration" in msg

    def test_after_cutoff(self):
        msg = build_message("1.13.0", ["dbt-snowflake"], today=AFTER)
        assert "Since February 2, 2027" in msg
        assert "Starting February 2, 2027" not in msg
        assert "your next install or upgrade gets dbt v2." in msg
        assert "after that date" not in msg.split("You are running")[1]

    def test_pin_command_lists_every_installed_affected_adapter(self):
        msg = build_message("1.13.0", ["dbt-snowflake", "dbt-bigquery", "dbt-redshift"], BEFORE)
        assert (
            'pip install "dbt-core<2" "dbt-snowflake<2" "dbt-bigquery<2" "dbt-redshift<2"' in msg
        )
        assert "with dbt-snowflake, dbt-bigquery and dbt-redshift." in msg

    def test_banner_lines_have_uniform_width(self):
        lines = build_message("1.13.0", ["dbt-snowflake"], BEFORE).splitlines()
        # the first line is preceded by the logger's timestamp prefix, the rest are indented to match
        assert len({len(line.lstrip()) for line in lines[1:]}) == 1
        assert len(lines[0]) == len(lines[1].lstrip())

    def test_short_message(self):
        msg = build_short_message("1.13.0", ["dbt-bigquery"], BEFORE)
        assert "You are running dbt-core 1.13.0 with dbt-bigquery." in msg
        assert 'pip install "dbt-core<2" "dbt-bigquery<2"' in msg
        assert "!!" not in msg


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
        assert "dbt-snowflake" in event.msg

    def test_silent_without_affected_adapter(self):
        with _installed("dbt-postgres"), mock.patch.object(
            v2_install_warning, "fire_event"
        ) as fire:
            warn_v2_install("1.13.0")
        fire.assert_not_called()

    @pytest.mark.parametrize("value", ["true", "1", "TRUE", "yes"])
    def test_version_notice_honors_env_var(self, monkeypatch, value):
        monkeypatch.setenv("DBT_ENGINE_SUPPRESS_V2_INSTALL_WARNING", value)
        with _installed("dbt-snowflake"), mock.patch.object(
            v2_install_warning, "fire_event"
        ) as fire:
            warn_v2_install_on_version("1.13.0")
        fire.assert_not_called()

    def test_version_notice_fires_short_form(self, monkeypatch):
        monkeypatch.delenv("DBT_ENGINE_SUPPRESS_V2_INSTALL_WARNING", raising=False)
        with _installed("dbt-snowflake"), mock.patch.object(
            v2_install_warning, "fire_event"
        ) as fire:
            warn_v2_install_on_version("1.13.0")
        assert "!!" not in fire.call_args.args[0].msg
