import os
import unittest
from types import SimpleNamespace
from unittest import mock

from dbt.config.renderer import PackageRenderer, RestrictedPackageRenderer
from dbt.deps.resolver import resolve_packages
from dbt.task.deps import DepsTask
from dbt.tests.util import safe_set_invocation_context


class TestDepsRestrictedRenderer(unittest.TestCase):
    """A downloaded package's own metadata is rendered during `dbt deps` with a
    renderer that cannot read host env vars, so a dependency cannot resolve one
    into a string (such as a nested git url) that dbt then connects to. The
    secret-capable renderer stays reserved for the root project's own files."""

    ROOT_TEMPLATE = "https://{{ env_var('DBT_ENV_SECRET_ROOT') }}@example/root.git"
    TRANSITIVE_TEMPLATE = "https://example/dep-{{ env_var('DBT_ENV_SECRET_DEP', 'DFLT') }}.git"

    def test_restricted_renderer_ignores_host_env(self):
        env = {"MY_VAR": "real-value", "DBT_ENV_SECRET_TOK": "s3cret"}
        with mock.patch.dict(os.environ, env, clear=True):
            safe_set_invocation_context()
            renderer = RestrictedPackageRenderer({})

            # A provided default is returned; the host value is never consulted.
            self.assertEqual(
                renderer.render_value("{{ env_var('MY_VAR', 'the-default') }}"), "the-default"
            )
            self.assertEqual(
                renderer.render_value("{{ env_var('DBT_ENV_SECRET_TOK', 'the-default') }}"),
                "the-default",
            )

            # Without a default, env_var raises instead of returning the host value.
            with self.assertRaises(Exception):
                renderer.render_value("{{ env_var('MY_VAR') }}")
            with self.assertRaises(Exception):
                renderer.render_value("{{ env_var('DBT_ENV_SECRET_TOK') }}")

    def test_resolve_packages_uses_restricted_renderer(self):
        # resolve_packages renders downloaded metadata, so it must build the
        # restricted renderer, never the secret-capable PackageRenderer.
        with mock.patch("dbt.deps.resolver.RestrictedPackageRenderer") as mock_renderer:
            resolve_packages([], mock.MagicMock(project_name="test"), {})
        mock_renderer.assert_called_once_with({})

    def _deps_task(self, root_unrendered, root_subdirectories=None):
        # Each root package carries its unrendered dict (raw templates, as the
        # lock stores the source identifier) and its rendered subdirectory (as
        # the lock stores the subdirectory).
        task = DepsTask.__new__(DepsTask)
        task.cli_vars = {}
        subs = root_subdirectories or [None] * len(root_unrendered)
        root_packages = [
            SimpleNamespace(unrendered=u, subdirectory=s) for u, s in zip(root_unrendered, subs)
        ]
        task.project = SimpleNamespace(packages=SimpleNamespace(packages=root_packages))
        return task

    def test_render_lock_packages_splits_by_origin(self):
        task = self._deps_task([{"git": self.ROOT_TEMPLATE}])

        lock_dict = {
            "packages": [
                {"git": self.ROOT_TEMPLATE, "name": "root_dep", "revision": "main"},
                {"git": self.TRANSITIVE_TEMPLATE, "name": "transitive_dep", "revision": "main"},
            ]
        }

        env = {"DBT_ENV_SECRET_ROOT": "root-secret", "DBT_ENV_SECRET_DEP": "dep-secret"}
        with mock.patch.dict(os.environ, env, clear=True):
            safe_set_invocation_context()
            rendered = task._render_lock_packages(lock_dict)

        root_entry, transitive_entry = rendered["packages"]
        # Root-declared url keeps secret rendering.
        self.assertEqual(root_entry["git"], "https://root-secret@example/root.git")
        # Transitive url is rendered restricted: its default is used and the host
        # secret never reaches the url.
        self.assertEqual(transitive_entry["git"], "https://example/dep-DFLT.git")
        self.assertNotIn("dep-secret", transitive_entry["git"])

        # Sanity: the secret renderer WOULD have leaked the transitive secret.
        with mock.patch.dict(os.environ, env, clear=True):
            safe_set_invocation_context()
            leaked = PackageRenderer({}).render_value(self.TRANSITIVE_TEMPLATE)
        self.assertEqual(leaked, "https://example/dep-dep-secret.git")

    def test_render_lock_packages_keeps_name_literal(self):
        # The name comes from the downloaded package's own dbt_project.yml, so it
        # is package-controlled. Even for a root-declared entry (rendered with the
        # secret renderer), the name must not be evaluated as Jinja, or a package
        # could read a host secret through it.
        root_url = "file:///pkgs/evil"
        payload_name = "{{ env_var('DBT_ENV_SECRET_TOK') }}dep"
        task = self._deps_task([{"git": root_url}])

        lock_dict = {"packages": [{"git": root_url, "name": payload_name, "revision": "main"}]}

        with mock.patch.dict(os.environ, {"DBT_ENV_SECRET_TOK": "s3cret"}, clear=True):
            safe_set_invocation_context()
            rendered = task._render_lock_packages(lock_dict)

        name = rendered["packages"][0]["name"]
        self.assertEqual(name, payload_name)
        self.assertNotIn("s3cret", name)

    def test_render_lock_packages_distinguishes_subdirectory(self):
        # A transitive package in a different subdirectory of the same repo the
        # root declared must not inherit the root's secret rendering just because
        # it shares the url.
        root_url = "https://example/repo.git"
        task = self._deps_task([{"git": root_url}])
        payload = "{{ env_var('DBT_ENV_SECRET_SUB', 'safe') }}"

        lock_dict = {
            "packages": [
                {"git": root_url, "name": "root_dep", "revision": "main"},
                {"git": root_url, "subdirectory": payload, "name": "sub_dep", "revision": "main"},
            ]
        }

        with mock.patch.dict(os.environ, {"DBT_ENV_SECRET_SUB": "leaked"}, clear=True):
            safe_set_invocation_context()
            rendered = task._render_lock_packages(lock_dict)

        sub_entry = rendered["packages"][1]
        self.assertEqual(sub_entry["subdirectory"], "safe")
        self.assertNotIn("leaked", sub_entry["subdirectory"])

    def test_render_lock_packages_renders_only_root_identifier_with_secrets(self):
        # Even for a root-declared entry, only the source identifier is rendered
        # with secrets; other fields (here subdirectory) cannot read host secrets.
        root_url = "https://{{ env_var('DBT_ENV_SECRET_TOK') }}@example/repo.git"
        sub = "{{ env_var('DBT_ENV_SECRET_SUB', 'sd') }}"
        # The lock stores the rendered subdirectory, so the root package's
        # rendered subdirectory matches the lock entry's subdirectory value.
        task = self._deps_task([{"git": root_url, "subdirectory": sub}], root_subdirectories=[sub])

        lock_dict = {
            "packages": [
                {"git": root_url, "subdirectory": sub, "name": "root_dep", "revision": "main"},
            ]
        }

        env = {"DBT_ENV_SECRET_TOK": "tok", "DBT_ENV_SECRET_SUB": "leaked"}
        with mock.patch.dict(os.environ, env, clear=True):
            safe_set_invocation_context()
            rendered = task._render_lock_packages(lock_dict)

        entry = rendered["packages"][0]
        # The identifier (url) IS secret-rendered for the root entry.
        self.assertEqual(entry["git"], "https://tok@example/repo.git")
        # The subdirectory is NOT secret-rendered, even though the entry is root-declared.
        self.assertEqual(entry["subdirectory"], "sd")
        self.assertNotIn("leaked", entry["subdirectory"])

    def test_render_lock_packages_matches_root_with_rendered_subdirectory(self):
        # A root package can declare a templated subdirectory. The lock stores
        # the rendered subdirectory, while the root's unrendered entry keeps the
        # raw template. Matching must still recognize the entry as root-declared,
        # so its url credential keeps secret rendering instead of failing or
        # falling back to a default under the restricted renderer.
        root_url = "https://{{ env_var('DBT_ENV_SECRET_TOK') }}@example/repo.git"
        raw_subdirectory = "{{ env_var('PKG_SUBDIR', 'models') }}"
        rendered_subdirectory = "models"
        task = self._deps_task(
            [{"git": root_url, "subdirectory": raw_subdirectory}],
            root_subdirectories=[rendered_subdirectory],
        )

        # The lock entry carries the raw url identifier and the rendered subdirectory.
        lock_dict = {
            "packages": [
                {
                    "git": root_url,
                    "subdirectory": rendered_subdirectory,
                    "name": "root_dep",
                    "revision": "main",
                },
            ]
        }

        with mock.patch.dict(os.environ, {"DBT_ENV_SECRET_TOK": "tok"}, clear=True):
            safe_set_invocation_context()
            rendered = task._render_lock_packages(lock_dict)

        entry = rendered["packages"][0]
        self.assertEqual(entry["git"], "https://tok@example/repo.git")
        self.assertEqual(entry["subdirectory"], rendered_subdirectory)
