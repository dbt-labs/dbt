import subprocess
import sys
import textwrap
import types
from unittest import mock

from dbt.plugins.manager import PluginManager, _is_running_as_main


class TestDiscoverySkipsMainScript:
    """A script named `dbt_*.py` that calls dbt must not be imported (re-run) by plugin
    discovery (#8562)."""

    def _fake_main(self, monkeypatch, **attrs):
        main = types.ModuleType("__main__")
        for key, value in attrs.items():
            setattr(main, key, value)
        monkeypatch.setitem(sys.modules, "__main__", main)

    def test_script_run_by_path_is_detected(self, tmp_path, monkeypatch):
        script = tmp_path / "dbt_nightly_job.py"
        script.write_text("raise AssertionError('must not be imported')\n")
        monkeypatch.syspath_prepend(str(tmp_path))
        self._fake_main(monkeypatch, __file__=str(script), __spec__=None)

        assert _is_running_as_main("dbt_nightly_job") is True
        assert _is_running_as_main("dbt_other") is False

    def test_script_run_with_dash_m_is_detected(self, monkeypatch):
        spec = mock.Mock()
        spec.name = "dbt_nightly_job"
        self._fake_main(monkeypatch, __spec__=spec)

        assert _is_running_as_main("dbt_nightly_job") is True
        assert _is_running_as_main("dbt_other") is False

    def test_other_module_with_same_name_elsewhere_is_not_skipped(self, tmp_path, monkeypatch):
        (tmp_path / "plugins").mkdir()
        (tmp_path / "plugins" / "dbt_my_plugin.py").write_text("plugins = []\n")
        script = tmp_path / "dbt_my_plugin.py"
        script.write_text("")
        monkeypatch.syspath_prepend(str(tmp_path / "plugins"))
        self._fake_main(monkeypatch, __file__=str(script), __spec__=None)

        assert _is_running_as_main("dbt_my_plugin") is False

    def test_interactive_session_without_main_file(self, monkeypatch):
        self._fake_main(monkeypatch, __spec__=None)
        assert _is_running_as_main("dbt_anything") is False

    def test_get_prefixed_modules_does_not_import_main_script(self, monkeypatch):
        fake_iter_result = [(None, "dbt_nightly_job", False), (None, "dbt_someother", False)]
        imported = []

        def fake_import(name):
            imported.append(name)
            return mock.MagicMock()

        with mock.patch(
            "dbt.plugins.manager._is_running_as_main",
            side_effect=lambda name: name == "dbt_nightly_job",
        ), mock.patch(
            "dbt.plugins.manager.pkgutil.iter_modules", return_value=fake_iter_result
        ), mock.patch(
            "dbt.plugins.manager.importlib.import_module", side_effect=fake_import
        ):
            modules = PluginManager.get_prefixed_modules()

        assert imported == ["dbt_someother"]
        assert "dbt_nightly_job" not in modules

    def test_dbt_prefixed_script_runs_once(self, tmp_path):
        """End to end: run a real `dbt_*.py` script that triggers plugin discovery."""
        script = tmp_path / "dbt_runs_once.py"
        script.write_text(
            textwrap.dedent(
                """\
                print("script body executed")
                if __name__ == "__main__":
                    from dbt.plugins.manager import PluginManager

                    PluginManager.get_prefixed_modules()
                """
            )
        )
        result = subprocess.run(
            [sys.executable, str(script)],
            cwd=tmp_path,
            capture_output=True,
            text=True,
            check=True,
        )
        assert result.stdout.count("script body executed") == 1, result.stdout
