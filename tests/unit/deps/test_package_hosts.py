from unittest import mock

import pytest
import yaml

from dbt.config.project import (
    package_and_project_data_from_root,
    package_config_from_data,
)
from dbt.config.renderer import PackageRenderer
from dbt.contracts.project import PackageConfig
from dbt.deps import package_hosts
from dbt.deps.package_hosts import PackageEnvVarCheck
from dbt.deps.resolver import resolve_packages
from dbt.exceptions import (
    DbtProjectError,
    DependencyError,
    PackageEnvVarsNotAllowedError,
)
from dbt.task.deps import DepsTask, _create_sha1_hash
from dbt.tests.util import safe_set_invocation_context
from dbt_common.events.base_types import EventLevel

TOKEN = "DBT_ENV_SECRET_GIT_CREDENTIAL"
TOKEN_VALUE = "s3cret-token"


def git_url(host, var=TOKEN):
    return f"https://{{{{ env_var('{var}') }}}}@{host}/org/repo.git"


@pytest.fixture(autouse=True)
def env(monkeypatch):
    monkeypatch.setenv(TOKEN, TOKEN_VALUE)
    monkeypatch.setenv("OTHER_VAR", "other")
    safe_set_invocation_context()


def packages(*entries):
    """Package entries as dbt reads them from packages.yml: rendered, with the unrendered
    values alongside."""
    data = {"packages": list(entries)}
    return package_config_from_data(PackageRenderer({}).render_data(data), data).packages


def check(hosts, *entries):
    """The entries package_hosts allows, and the violations recorded for the others."""
    env_var_check = PackageEnvVarCheck(hosts, {})
    allowed = env_var_check.allowed(packages(*entries), "packages.yml")
    try:
        env_var_check.raise_violations()
    except PackageEnvVarsNotAllowedError as exc:
        return allowed, exc.violations
    return allowed, []


@pytest.mark.parametrize(
    "hosts",
    [
        {"github.com": TOKEN},
        {"GitHub.com.": ["OTHER_VAR", TOKEN]},
    ],
)
def test_env_var_mapped_to_the_host_is_allowed(hosts):
    allowed, violations = check(hosts, {"git": git_url("github.com")})
    assert len(allowed) == 1
    assert violations == []


@pytest.mark.parametrize("hosts", [None, {}, {"gitlab.com": TOKEN}, {"github.com": "OTHER_VAR"}])
def test_env_var_not_mapped_to_the_host_is_refused(hosts):
    allowed, violations = check(hosts, {"git": git_url("github.com")})
    assert allowed == []
    assert len(violations) == 1
    assert f"uses {TOKEN} for host 'github.com'" in violations[0]


def test_violation_shows_the_template_but_not_the_value():
    _, violations = check(None, {"git": git_url("example.com")})
    assert git_url("example.com") in violations[0]
    assert TOKEN_VALUE not in violations[0]


def test_entries_without_env_vars_are_not_limited():
    allowed, violations = check(
        None,
        {"git": "https://example.com/org/repo.git", "revision": "main"},
        {"tarball": "https://example.com/pkg.tar.gz", "name": "pkg"},
        {"package": "dbt-labs/dbt_utils", "version": "1.0.0"},
    )
    assert len(allowed) == 3
    assert violations == []


@pytest.mark.parametrize(
    "template",
    [
        "https://{{ env_var('DBT_ENV_SECRET_' ~ 'GIT_CREDENTIAL') }}@example.com/repo.git",
        "{% set read = env_var %}https://{{ read('" + TOKEN + "') }}@example.com/repo.git",
    ],
)
def test_env_var_is_found_however_the_template_names_it(template):
    _, violations = check({"github.com": TOKEN}, {"git": template})
    assert f"uses {TOKEN} for host 'example.com'" in violations[0]


def test_env_var_in_revision_counts():
    _, violations = check(
        {"github.com": TOKEN},
        {"git": "https://github.com/org/repo.git", "revision": "{{ env_var('OTHER_VAR') }}"},
    )
    assert "uses OTHER_VAR for host 'github.com'" in violations[0]


def test_env_var_in_subdirectory_does_not_count():
    allowed, _ = check(
        None,
        {"git": "https://github.com/org/repo.git", "subdirectory": "{{ env_var('OTHER_VAR') }}"},
    )
    assert len(allowed) == 1


def test_tarball_entry_is_checked_against_its_host():
    tarball = f"https://{{{{ env_var('{TOKEN}') }}}}@files.example.com/pkg.tar.gz"
    allowed, _ = check({"files.example.com": TOKEN}, {"tarball": tarball, "name": "pkg"})
    assert len(allowed) == 1
    _, violations = check({"github.com": TOKEN}, {"tarball": tarball, "name": "pkg"})
    assert f"uses {TOKEN} for host 'files.example.com'" in violations[0]


def test_hub_entry_is_checked_against_the_hub_host():
    _, violations = check(
        {"github.com": "OTHER_VAR"},
        {"package": "{{ env_var('OTHER_VAR') }}/dbt_utils", "version": "1.0.0"},
    )
    assert "uses OTHER_VAR for host 'hub.getdbt.com'" in violations[0]


@pytest.mark.parametrize(
    "entry",
    [
        {"git": "file:///repos/{{ env_var('OTHER_VAR') }}"},
        {"git": "../repos/{{ env_var('OTHER_VAR') }}"},
        {"local": "../{{ env_var('OTHER_VAR') }}"},
    ],
)
def test_local_entries_need_no_mapping(entry):
    allowed, _ = check(None, entry)
    assert len(allowed) == 1


def test_remote_url_without_a_readable_host_is_refused():
    url = f"s3://{{{{ env_var('{TOKEN}') }}}}@bucket/repo"
    _, violations = check({"bucket": TOKEN}, {"git": url})
    assert f"uses {TOKEN} for a host dbt couldn't determine" in violations[0]


def test_every_violation_is_reported_together():
    env_var_check = PackageEnvVarCheck({"github.com": TOKEN}, {})
    allowed = env_var_check.allowed(
        packages(
            {"git": git_url("github.com")},
            {"git": git_url("one.example.com")},
            {"git": git_url("two.example.com", "OTHER_VAR")},
        ),
        "packages.yml",
    )
    assert len(allowed) == 1
    with pytest.raises(PackageEnvVarsNotAllowedError) as exc:
        env_var_check.raise_violations()
    assert len(exc.value.violations) == 2
    assert "'one.example.com'" in str(exc.value)
    assert "'two.example.com'" in str(exc.value)
    assert "github.com: DBT_ENV_SECRET_GIT_CREDENTIAL" in str(exc.value)
    # Raising clears them.
    env_var_check.raise_violations()


@pytest.mark.parametrize(
    "hosts",
    [
        {"https://github.com": TOKEN},
        {"github.com/org": TOKEN},
        {"github.com:443": TOKEN},
        {"": TOKEN},
        {"github.com": 5},
        {"github.com": [TOKEN, ""]},
        {"github.com": {"var": TOKEN}},
    ],
)
def test_package_hosts_must_map_host_names_to_env_var_names(hosts):
    with pytest.raises(DependencyError, match="package_hosts"):
        PackageEnvVarCheck(hosts, {})


@pytest.mark.parametrize(
    "url,host",
    [
        ("https://github.com/org/repo.git", "github.com"),
        ("https://token@GitHub.com./org/repo.git", "github.com"),
        ("https://user:pass@git.acme.internal:8443/org/repo.git", "git.acme.internal"),
        ("ssh://git@github.com:22/org/repo.git", "github.com"),
        ("git@github.com:org/repo.git", "github.com"),
        ("github.com:org/repo.git", "github.com"),
        ("example.com:a/://github.com/org/repo", "example.com"),
        ("https:///no-host", None),
        ("codecommit::us-east-1://repo", None),
        ("s3://bucket/repo", None),
        ("https://a@b@github.com/org/repo", None),
        ("https://github.com\\@example.com/org/repo", None),
        ("ssh://github.com?@example.com/org/repo", None),
        ("git@[github.com]:org/repo", None),
    ],
)
def test_git_urls_are_read_as_git_reads_them(url, host):
    assert package_hosts._remote_host(url) == (True, host)


@pytest.mark.parametrize(
    "path", ["/abs/repo", "../relative/repo", "file:///abs/repo", "dir/with:colon"]
)
def test_local_paths_are_not_requests(path):
    assert package_hosts._remote_host(path) == (False, None)


def test_packages_yml_accepts_a_package_hosts_mapping():
    hosts = {"github.com": TOKEN, "gitlab.com": ["OTHER_VAR", TOKEN]}
    config = package_config_from_data({"packages": [], "package_hosts": hosts})
    assert config.package_hosts == hosts


def test_package_hosts_list_is_malformed():
    with pytest.raises(DbtProjectError, match="malformed"):
        package_config_from_data({"packages": [], "package_hosts": ["github.com"]})


def test_package_hosts_is_read_as_written():
    # The env var names would otherwise be rendered like secret values.
    data = {"packages": [], "package_hosts": {"github.com": [TOKEN, "{{ 'x' }}"]}}
    assert PackageRenderer({}).render_data(data) == data


def test_package_hosts_stays_in_packages_yml_when_packages_are_in_dependencies_yml(tmp_path):
    (tmp_path / "packages.yml").write_text(f"package_hosts:\n  github.com: {TOKEN}\n")
    (tmp_path / "dependencies.yml").write_text("packages:\n  - local: ../pkg\n")
    packages_dict, _ = package_and_project_data_from_root(str(tmp_path))
    assert packages_dict == {
        "packages": [{"local": "../pkg"}],
        "package_hosts": {"github.com": TOKEN},
    }


def test_package_hosts_in_dependencies_yml_is_an_error(tmp_path):
    (tmp_path / "dependencies.yml").write_text(f"package_hosts:\n  github.com: {TOKEN}\n")
    with pytest.raises(DbtProjectError, match="only be specified in packages.yml"):
        package_and_project_data_from_root(str(tmp_path))


def write_project(path, name, packages_yml):
    path.mkdir()
    (path / "dbt_project.yml").write_text(f"name: {name}\nversion: '1.0'\nconfig-version: 2\n")
    (path / "packages.yml").write_text(yaml.safe_dump(packages_yml))


@mock.patch("dbt.clients.git.run_cmd", side_effect=RuntimeError("offline"))
def test_nested_entries_are_refused_and_never_fetched(run_cmd, tmp_path):
    # The nested package's own package_hosts is ignored: only the root project's counts.
    write_project(
        tmp_path / "nested",
        "nested",
        {
            "package_hosts": {"one.example.com": TOKEN},
            "packages": [
                {"git": git_url("one.example.com")},
                {"git": git_url("two.example.com")},
                {"git": "https://three.example.com/org/repo.git"},
            ],
        },
    )
    root = mock.Mock(project_root=str(tmp_path / "root"), project_name="root")

    with pytest.raises(PackageEnvVarsNotAllowedError) as exc:
        resolve_packages(
            packages({"local": "../nested"}),
            root,
            {},
            PackageEnvVarCheck({"github.com": TOKEN}, {}),
        )

    assert [v.split(": ")[0] for v in exc.value.violations] == [
        "packages.yml of package 'nested'"
    ] * 2
    # Only the entry without env vars was fetched.
    fetched = [str(call) for call in run_cmd.call_args_list]
    assert any("three.example.com" in call for call in fetched)
    assert not any("one.example.com" in c or "two.example.com" in c for c in fetched)


def deps_task(tmp_path, root_entries, hosts):
    task = DepsTask.__new__(DepsTask)
    task.args = mock.Mock(project_dir=None, add_package=None, upgrade=False, lock=False)
    task.cli_vars = {}
    task.project = mock.Mock(
        project_root=str(tmp_path),
        packages_install_path=str(tmp_path / "dbt_packages"),
        packages_specified_path="packages.yml",
        packages=PackageConfig(packages=packages(*root_entries), package_hosts=hosts),
    )
    return task


def run_deps(task, flag_on=True):
    flags = mock.Mock(require_listed_package_hosts=flag_on)
    with mock.patch("dbt.task.deps.get_flags", return_value=flags), mock.patch(
        "dbt.task.deps.move_to_nearest_project_dir"
    ):
        task.run()


@mock.patch("dbt.clients.git.run_cmd")
def test_every_violation_in_the_tree_is_reported_together(run_cmd, tmp_path):
    # root -> nested -> deeper, with a refused entry on each level
    write_project(
        tmp_path / "nested",
        "nested",
        {"packages": [{"git": git_url("two.example.com")}, {"local": "../deeper"}]},
    )
    write_project(
        tmp_path / "deeper", "deeper", {"packages": [{"git": git_url("three.example.com")}]}
    )
    task = deps_task(
        tmp_path / "root",
        [{"git": git_url("one.example.com")}, {"local": "../nested"}],
        {"github.com": TOKEN},
    )

    with pytest.raises(PackageEnvVarsNotAllowedError) as exc:
        run_deps(task)

    assert [v.split(": ")[0] for v in exc.value.violations] == [
        "packages.yml",
        "packages.yml of package 'nested'",
        "packages.yml of package 'deeper'",
    ]
    run_cmd.assert_not_called()
    assert not (tmp_path / "root" / "package-lock.yml").exists()


@mock.patch("dbt.clients.git.run_cmd", side_effect=RuntimeError("could not clone"))
def test_violations_are_reported_when_an_allowed_package_fails(run_cmd, tmp_path):
    write_project(
        tmp_path / "nested", "nested", {"packages": [{"git": git_url("two.example.com")}]}
    )
    task = deps_task(
        tmp_path / "root",
        [
            {"git": git_url("one.example.com")},
            {"git": "https://allowed.example.com/repo.git"},
            {"local": "../nested"},
        ],
        {"github.com": TOKEN},
    )

    with pytest.raises(PackageEnvVarsNotAllowedError) as exc:
        run_deps(task)

    # The failed package doesn't stop the search: the nested entry is reported too.
    assert len(exc.value.violations) == 2
    assert isinstance(exc.value.__cause__, RuntimeError)
    fetched = [str(call) for call in run_cmd.call_args_list]
    assert any("allowed.example.com" in call for call in fetched)
    assert not any("one.example.com" in c or "two.example.com" in c for c in fetched)


@mock.patch("dbt.clients.git.run_cmd", side_effect=RuntimeError("could not clone"))
def test_failure_without_violations_is_raised_as_is(run_cmd, tmp_path):
    task = deps_task(tmp_path, [{"git": "https://allowed.example.com/repo.git"}], None)
    with pytest.raises(RuntimeError, match="could not clone"):
        run_deps(task)


def test_lock_entries_are_refused_before_installed_packages_are_removed(tmp_path):
    (tmp_path / "package-lock.yml").write_text(
        yaml.safe_dump(
            {
                "packages": [{"git": git_url("example.com"), "revision": "main", "name": "pkg"}],
                "sha1_hash": _create_sha1_hash([]),
            }
        )
    )
    installed = tmp_path / "dbt_packages" / "pkg"
    installed.mkdir(parents=True)
    task = deps_task(tmp_path, [], {"github.com": TOKEN})

    with pytest.raises(PackageEnvVarsNotAllowedError) as exc:
        run_deps(task)

    assert exc.value.violations[0].startswith("package-lock.yml: git package")
    assert installed.is_dir()


def test_flag_on_checks_package_entries(tmp_path):
    task = deps_task(tmp_path, [], {"github.com": TOKEN})
    with mock.patch(
        "dbt.task.deps.get_flags", return_value=mock.Mock(require_listed_package_hosts=True)
    ):
        assert isinstance(task._package_env_var_check(), PackageEnvVarCheck)


@mock.patch("dbt.task.deps.fire_event")
def test_flag_off_warns_that_package_hosts_has_no_effect(fire_event, tmp_path):
    task = deps_task(tmp_path, [], {"github.com": TOKEN})
    flags = mock.Mock(require_listed_package_hosts=False)
    with mock.patch("dbt.task.deps.get_flags", return_value=flags):
        assert task._package_env_var_check() is None
    assert "has no effect" in fire_event.call_args.args[0].msg
    assert fire_event.call_args.kwargs["level"] == EventLevel.WARN


@mock.patch("dbt.task.deps.fire_event")
def test_flag_off_without_package_hosts_does_not_warn(fire_event, tmp_path):
    task = deps_task(tmp_path, [], None)
    flags = mock.Mock(require_listed_package_hosts=False)
    with mock.patch("dbt.task.deps.get_flags", return_value=flags):
        assert task._package_env_var_check() is None
    fire_event.assert_not_called()
