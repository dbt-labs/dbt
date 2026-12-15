import os
import shutil
from pathlib import Path

import pytest

from dbt.exceptions import PackageEnvVarsNotAllowedError
from dbt.tests.util import run_dbt, run_dbt_and_capture

TOKEN = "DBT_ENV_SECRET_GIT_CREDENTIAL"
REFUSED_URL = f"https://{{{{ env_var('{TOKEN}') }}}}@example.invalid/org/repo.git"


@pytest.fixture(scope="class", autouse=True)
def git_credential():
    os.environ[TOKEN] = "token-for-package-hosts"
    yield
    del os.environ[TOKEN]


@pytest.fixture(scope="class")
def local_dependency(project):
    shutil.copytree(
        project.test_dir / Path("local_dependency"),
        project.project_root / Path("local_dependency"),
    )


class TestFlagOnRefusesUnmappedEnvVar:
    @pytest.fixture(scope="class")
    def project_config_update(self):
        return {"flags": {"require_listed_package_hosts": True}}

    @pytest.fixture(scope="class")
    def packages(self):
        return {
            "package_hosts": {"github.com": TOKEN},
            "packages": [{"git": REFUSED_URL, "revision": "v1"}],
        }

    def test_deps_refuses_the_entry(self, project):
        with pytest.raises(PackageEnvVarsNotAllowedError, match="'example.invalid'"):
            run_dbt(["deps"])


class TestFlagOnInstallsAllowedPackages:
    @pytest.fixture(scope="class")
    def project_config_update(self):
        return {"flags": {"require_listed_package_hosts": True}}

    @pytest.fixture(scope="class")
    def packages(self):
        return {
            "package_hosts": {"github.com": TOKEN},
            "packages": [{"local": "local_dependency"}],
        }

    def test_deps_installs_the_package(self, project, local_dependency):
        run_dbt(["deps"])
        assert (Path(project.project_root) / "dbt_packages" / "local_dep").exists()


class TestFlagOffIgnoresPackageHosts:
    @pytest.fixture(scope="class")
    def packages(self):
        return {
            "package_hosts": {"github.com": TOKEN},
            "packages": [{"local": "local_dependency"}],
        }

    def test_deps_warns_and_installs(self, project, local_dependency):
        _, output = run_dbt_and_capture(["deps"])
        assert "package_hosts in packages.yml has no effect" in output
        assert (Path(project.project_root) / "dbt_packages" / "local_dep").exists()
