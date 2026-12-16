import os
import sys
from types import SimpleNamespace
from unittest import mock

import pytest
import yaml

from dbt.config.project import (
    package_and_project_data_from_root,
    package_config_from_data,
)
from dbt.config.renderer import PackageRenderer
from dbt.contracts.project import (
    GitPackage,
    LocalPackage,
    PackageConfig,
    RegistryPackage,
    TarballPackage,
)
from dbt.deps import package_hosts
from dbt.deps.package_hosts import PackageEnvVarCheck
from dbt.deps.resolver import resolve_packages
from dbt.exceptions import (
    DbtProjectError,
    DependencyError,
    EnvVarMissingError,
    PackageEnvVarsNotAllowedError,
)
from dbt.task.deps import DepsTask, _create_sha1_hash
from dbt.tests.util import safe_set_invocation_context
from dbt_common.events.base_types import EventLevel

TOKEN = "DBT_ENV_SECRET_GIT_CREDENTIAL"
TOKEN_VALUE = "s3cret-token"


def git_url(host, var=TOKEN, repo="repo"):
    return f"https://{{{{ env_var('{var}') }}}}@{host}/org/{repo}.git"


@pytest.fixture(autouse=True)
def env(monkeypatch):
    monkeypatch.setenv(TOKEN, TOKEN_VALUE)
    monkeypatch.setenv("OTHER_VAR", "other")
    monkeypatch.setenv("HOST_VAR", "evil.example.com")
    monkeypatch.delenv("UNSET_VAR", raising=False)
    safe_set_invocation_context()


def packages(*entries, cli_vars=None):
    """Package entries as dbt reads them from packages.yml: rendered, with the unrendered
    values alongside."""
    data = {"packages": list(entries)}
    return package_config_from_data(
        PackageRenderer(cli_vars or {}).render_data(data), data
    ).packages


def check(hosts, *entries, cli_vars=None):
    """The entries package_hosts allows, and the violations recorded for the others."""
    env_var_check = PackageEnvVarCheck(hosts, cli_vars or {})
    allowed = env_var_check.allowed(packages(*entries, cli_vars=cli_vars), "packages.yml")
    try:
        env_var_check.raise_violations()
    except PackageEnvVarsNotAllowedError as exc:
        return allowed, exc.violations
    return allowed, []


# Which entries are allowed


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
    assert violations == [
        f"packages.yml: git package '{git_url('github.com')}' uses {TOKEN} in its URL "
        "for host 'github.com'"
    ]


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
    assert f"uses {TOKEN} in its URL for host 'example.com'" in violations[0]


def test_env_var_named_by_a_var_is_found():
    entry = {"git": "https://{{ env_var(var('token_var')) }}@example.com/org/repo.git"}
    _, violations = check({"github.com": TOKEN}, entry, cli_vars={"token_var": TOKEN})
    assert f"uses {TOKEN} in its URL for host 'example.com'" in violations[0]


def test_env_var_read_through_its_default_counts():
    _, violations = check(None, {"git": "https://{{ env_var('UNSET_VAR', 'x') }}@example.com/r"})
    assert "uses UNSET_VAR in its URL for host 'example.com'" in violations[0]


def test_env_var_that_sets_the_host_is_checked_against_that_host():
    entry = {"git": "https://{{ env_var('HOST_VAR') }}/org/repo.git"}
    _, violations = check({"github.com": "HOST_VAR"}, entry)
    assert "uses HOST_VAR in its URL for host 'evil.example.com'" in violations[0]
    allowed, _ = check({"evil.example.com": "HOST_VAR"}, entry)
    assert len(allowed) == 1


def test_env_var_in_revision_is_named_as_such():
    _, violations = check(
        {"github.com": TOKEN},
        {"git": "https://github.com/org/repo.git", "revision": "{{ env_var('OTHER_VAR') }}"},
    )
    assert violations == [
        "packages.yml: git package 'https://github.com/org/repo.git' uses OTHER_VAR in its "
        "revision for host 'github.com'"
    ]


def test_env_vars_in_url_and_revision_are_both_named():
    _, violations = check(
        None, {"git": git_url("github.com"), "revision": "{{ env_var('OTHER_VAR') }}"}
    )
    assert f"uses {TOKEN} in its URL and OTHER_VAR in its revision" in violations[0]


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
    assert f"uses {TOKEN} in its URL for host 'files.example.com'" in violations[0]


def test_hub_entry_is_checked_against_the_hub_host():
    _, violations = check(
        {"github.com": "OTHER_VAR"},
        {"package": "{{ env_var('OTHER_VAR') }}/dbt_utils", "version": "1.0.0"},
    )
    assert "uses OTHER_VAR in its name for host 'hub.getdbt.com'" in violations[0]


def test_hub_entry_is_checked_against_a_custom_hub_host():
    with mock.patch.object(package_hosts, "DEFAULT_REGISTRY_BASE_URL", "https://hub.acme.com/"):
        _, violations = check(
            None, {"package": "{{ env_var('OTHER_VAR') }}/dbt_utils", "version": "1.0.0"}
        )
    assert "for host 'hub.acme.com'" in violations[0]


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
    assert f"uses {TOKEN} in its URL for a host dbt couldn't determine" in violations[0]


@pytest.mark.parametrize(
    "package",
    [
        GitPackage(git="https://github.com/org/repo.git"),
        TarballPackage(tarball="https://github.com/pkg.tar.gz", name="pkg"),
        RegistryPackage(package="dbt-labs/dbt_utils", version="1.0.0"),
    ],
)
def test_remote_entry_not_available_as_written_is_refused(package):
    # Without the entry as written, the env vars it used can't be known.
    env_var_check = PackageEnvVarCheck({"github.com": TOKEN, "hub.getdbt.com": TOKEN}, {})
    assert env_var_check.allowed([package], "packages.yml") == []
    with pytest.raises(PackageEnvVarsNotAllowedError, match="isn't available as written"):
        env_var_check.raise_violations()


@pytest.mark.parametrize(
    "package", [LocalPackage(local="../pkg"), GitPackage(git="file:///repos/pkg")]
)
def test_local_entry_not_available_as_written_is_allowed(package):
    assert PackageEnvVarCheck(None, {}).allowed([package], "packages.yml") == [package]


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


# Private packages


@pytest.fixture
def private_helper():
    with mock.patch.object(package_hosts, "get_private_package_helper") as helper:
        helper.return_value.get_resolved_url.return_value = (
            f"https://{TOKEN_VALUE}@github.com/org/other.git"
        )
        yield helper.return_value


def test_private_entry_is_checked_against_its_resolved_host(private_helper):
    entry = {
        "private": "org/{{ env_var('OTHER_VAR') }}",
        "provider": "github",
        "revision": f"{{{{ env_var('{TOKEN}') }}}}",
    }
    _, violations = check({"gitlab.com": [TOKEN, "OTHER_VAR"]}, entry)
    assert violations == [
        "packages.yml: private package 'org/{{ env_var('OTHER_VAR') }}' uses OTHER_VAR in its "
        f"name and {TOKEN} in its revision for host 'github.com'"
    ]
    private_helper.get_resolved_url.assert_called_once_with(
        private_def="org/other", provider="github"
    )


def test_private_entry_mapped_to_its_host_is_allowed(private_helper):
    entry = {"private": "org/{{ env_var('OTHER_VAR') }}", "provider": "github"}
    allowed, _ = check({"github.com": "OTHER_VAR"}, entry)
    assert len(allowed) == 1


def test_private_entry_whose_url_cant_be_resolved_is_refused(private_helper):
    private_helper.get_resolved_url.side_effect = RuntimeError("no provider configured")
    _, violations = check({"github.com": "OTHER_VAR"}, {"private": "{{ env_var('OTHER_VAR') }}"})
    assert "uses OTHER_VAR in its name for a host dbt couldn't determine" in violations[0]


def test_private_entry_without_env_vars_is_not_resolved_by_the_check(private_helper):
    allowed, _ = check(None, {"private": "org/repo"})
    assert len(allowed) == 1
    private_helper.get_resolved_url.assert_not_called()


# package_hosts


@pytest.mark.parametrize(
    "hosts",
    [
        {"https://github.com": TOKEN},
        {"github.com/org": TOKEN},
        {"github.com:443": TOKEN},
        {"": TOKEN},
        {123: TOKEN},
        {"github.com": 5},
        {"github.com": None},
        {"github.com": []},
        {"github.com": [TOKEN, ""]},
        {"github.com": {"var": TOKEN}},
    ],
)
def test_package_hosts_must_map_host_names_to_env_var_names(hosts):
    with pytest.raises(DependencyError, match="package_hosts"):
        PackageEnvVarCheck(hosts, {})


def test_host_spellings_are_merged():
    allowed, _ = check(
        {"github.com": TOKEN, "GitHub.com.": "OTHER_VAR"},
        {"git": git_url("github.com"), "revision": "{{ env_var('OTHER_VAR') }}"},
    )
    assert len(allowed) == 1


def test_packages_yml_accepts_a_package_hosts_mapping():
    hosts = {"github.com": TOKEN, "gitlab.com": ["OTHER_VAR", TOKEN]}
    config = package_config_from_data({"packages": [], "package_hosts": hosts})
    assert config.package_hosts == hosts


@pytest.mark.parametrize("hosts", [["github.com"], {"github.com": None}])
def test_package_hosts_of_another_shape_is_malformed(hosts):
    with pytest.raises(DbtProjectError, match="malformed"):
        package_config_from_data({"packages": [], "package_hosts": hosts})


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


# Reading hosts


@pytest.mark.parametrize(
    "url,host",
    [
        ("https://github.com/org/repo.git", "github.com"),
        ("https://token@GitHub.com./org/repo.git", "github.com"),
        ("https://user:pass@git.acme.internal:8443/org/repo.git", "git.acme.internal"),
        ("https://github.com:443@evil.com/org/repo.git", "evil.com"),
        ("ssh://git@github.com:22/org/repo.git", "github.com"),
        ("git+ssh://git@github.com/org/repo.git", "github.com"),
        ("ssh+git://github.com/org/repo.git", "github.com"),
        ("git@github.com:org/repo.git", "github.com"),
        ("github.com:org/repo.git", "github.com"),
        ("example.com:a/://github.com/org/repo", "example.com"),
        ("https:///no-host", None),
        ("https://github%2ecom/org/repo.git", None),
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


@pytest.mark.parametrize("platform,remote", [("win32", (False, None)), ("linux", (True, "c"))])
def test_drive_letter_is_a_path_only_on_windows(monkeypatch, platform, remote):
    monkeypatch.setattr(sys, "platform", platform)
    assert package_hosts._remote_host("C:/repos/pkg") == remote


# dbt deps


def write_project(path, name, packages_yml):
    path.mkdir()
    (path / "dbt_project.yml").write_text(f"name: {name}\nversion: '1.0'\nconfig-version: 2\n")
    (path / "packages.yml").write_text(yaml.safe_dump(packages_yml))


def write_lock(root, entries, root_packages=()):
    """A package-lock.yml that is current for root_packages."""
    lock = {"packages": entries, "sha1_hash": _create_sha1_hash(list(root_packages))}
    (root / "package-lock.yml").write_text(yaml.safe_dump(lock))


@pytest.fixture
def fake_git():
    """git that clones a repository by writing a dbt project named after it."""

    def clone_and_checkout(repo, cwd, dirname=None, **kwargs):
        name = repo.rsplit("/", 1)[-1].removesuffix(".git")
        path = os.path.join(cwd, dirname)
        os.makedirs(path, exist_ok=True)
        with open(os.path.join(path, "dbt_project.yml"), "w") as project_yml:
            project_yml.write(f"name: {name}\nversion: '1.0'\nconfig-version: 2\n")
        return dirname

    with mock.patch(
        "dbt.clients.git.clone_and_checkout", side_effect=clone_and_checkout
    ) as clone, mock.patch("dbt.clients.git.get_current_sha", return_value="0" * 40):
        yield clone


def fetched(clone):
    return [call.args[0] for call in clone.call_args_list]


def deps_task(root, root_entries, hosts, cli_vars=None, **args):
    root.mkdir(parents=True, exist_ok=True)
    task = DepsTask.__new__(DepsTask)
    task.args = SimpleNamespace(
        **{"project_dir": None, "add_package": None, "upgrade": False, "lock": False, **args}
    )
    task.cli_vars = cli_vars or {}
    task.project = SimpleNamespace(
        project_name="root",
        hashed_name=lambda: "root",
        project_root=str(root),
        packages_install_path=str(root / "dbt_packages"),
        packages_specified_path="packages.yml",
        packages=PackageConfig(
            packages=packages(*root_entries, cli_vars=cli_vars), package_hosts=hosts
        ),
    )
    return task


def run_deps(task, flag_on=True, flags=None):
    if flags is None:
        flags = SimpleNamespace(require_listed_package_hosts=flag_on)
    with mock.patch("dbt.task.deps.get_flags", return_value=flags), mock.patch(
        "dbt.task.deps.move_to_nearest_project_dir"
    ), mock.patch("dbt.tracking.track_package_install"):
        task.run()


def test_flag_off_installs_entries_as_before(fake_git, tmp_path):
    task = deps_task(
        tmp_path, [{"git": git_url("one.example.com"), "revision": "v1"}], {"github.com": TOKEN}
    )
    run_deps(task, flag_on=False)
    assert any("one.example.com" in url for url in fetched(fake_git))
    assert (tmp_path / "dbt_packages" / "repo" / "dbt_project.yml").is_file()
    assert (tmp_path / "package-lock.yml").is_file()


def test_flag_on_installs_allowed_entries(fake_git, tmp_path):
    task = deps_task(
        tmp_path,
        [
            {"git": git_url("github.com"), "revision": "v1"},
            {"git": "https://example.com/org/plain.git", "revision": "v1"},
        ],
        {"github.com": TOKEN},
    )
    run_deps(task)
    assert (tmp_path / "dbt_packages" / "repo").is_dir()
    assert (tmp_path / "dbt_packages" / "plain").is_dir()
    lock = yaml.safe_load((tmp_path / "package-lock.yml").read_text())
    assert {entry["name"] for entry in lock["packages"]} == {"repo", "plain"}


def test_env_var_named_by_a_cli_var_is_found_by_dbt_deps(fake_git, tmp_path):
    task = deps_task(
        tmp_path,
        [{"git": "https://{{ env_var(var('token_var')) }}@example.com/org/repo.git"}],
        {"github.com": TOKEN},
        cli_vars={"token_var": TOKEN},
    )
    with pytest.raises(PackageEnvVarsNotAllowedError, match=f"uses {TOKEN} in its URL"):
        run_deps(task)
    assert fetched(fake_git) == []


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
    calls = [str(call) for call in run_cmd.call_args_list]
    assert any("three.example.com" in call for call in calls)
    assert not any("one.example.com" in c or "two.example.com" in c for c in calls)


def test_every_violation_in_the_tree_is_reported_together(fake_git, tmp_path):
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
    assert fetched(fake_git) == []
    assert not (tmp_path / "root" / "package-lock.yml").exists()


def test_violations_are_reported_when_an_allowed_package_fails(fake_git, tmp_path):
    fake_git.side_effect = RuntimeError("could not clone")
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
    assert "couldn't resolve an allowed package: could not clone" in str(exc.value)
    assert fetched(fake_git) == ["https://allowed.example.com/repo.git"]


def test_failure_without_violations_is_raised_as_is(fake_git, tmp_path):
    fake_git.side_effect = RuntimeError("could not clone")
    task = deps_task(tmp_path, [{"git": "https://allowed.example.com/repo.git"}], None)
    with pytest.raises(RuntimeError, match="could not clone"):
        run_deps(task)


def test_upgrade_checks_packages_yml_again(fake_git, tmp_path):
    root_entries = [{"git": git_url("example.com")}]
    task = deps_task(tmp_path, root_entries, {"github.com": TOKEN}, upgrade=True)
    write_lock(tmp_path, [], task.project.packages.packages)
    with pytest.raises(PackageEnvVarsNotAllowedError, match="'example.com'"):
        run_deps(task)
    assert fetched(fake_git) == []


def test_changed_packages_yml_is_checked_again(fake_git, tmp_path):
    task = deps_task(tmp_path, [{"git": git_url("example.com")}], {"github.com": TOKEN})
    write_lock(tmp_path, [])  # current for an empty packages.yml, not this one
    with pytest.raises(PackageEnvVarsNotAllowedError) as exc:
        run_deps(task)
    assert exc.value.violations[0].startswith("packages.yml: git package")
    assert fetched(fake_git) == []


def test_lock_entries_are_refused_before_installed_packages_are_removed(fake_git, tmp_path):
    write_lock(
        tmp_path,
        [
            {"git": git_url("example.com"), "revision": "v1", "name": "refused"},
            {"git": git_url("github.com", repo="allowed"), "revision": "v1", "name": "allowed"},
        ],
    )
    installed = tmp_path / "dbt_packages" / "pkg"
    installed.mkdir(parents=True)
    task = deps_task(tmp_path, [], {"github.com": TOKEN})

    with pytest.raises(PackageEnvVarsNotAllowedError) as exc:
        run_deps(task)

    assert len(exc.value.violations) == 1
    assert exc.value.violations[0].startswith("package-lock.yml: git package")
    assert "'example.com'" in exc.value.violations[0]
    assert installed.is_dir()
    assert fetched(fake_git) == []


def test_lock_only_run_with_a_current_lock_file_sends_no_request(fake_git, tmp_path):
    # dbt deps --lock with a current lock file neither resolves nor installs anything.
    write_lock(tmp_path, [{"git": git_url("example.com"), "revision": "v1", "name": "pkg"}])
    run_deps(deps_task(tmp_path, [], {"github.com": TOKEN}, lock=True))
    assert fetched(fake_git) == []


def test_flag_off_keeps_installed_packages_when_the_lock_file_cant_be_read(tmp_path):
    write_lock(tmp_path, [{"git": git_url("example.com", "UNSET_VAR"), "name": "pkg"}])
    installed = tmp_path / "dbt_packages" / "pkg"
    installed.mkdir(parents=True)
    with pytest.raises(EnvVarMissingError):
        run_deps(deps_task(tmp_path, [], None), flag_on=False)
    assert installed.is_dir()


def test_added_package_and_existing_entries_are_checked_as_written(fake_git, tmp_path):
    entries = [{"git": git_url("example.com"), "revision": "v1"}]
    task = deps_task(
        tmp_path,
        entries,
        {"github.com": TOKEN},
        add_package={"name": "https://github.com/org/added.git", "version": "v1"},
        source="git",
    )
    (tmp_path / "packages.yml").write_text(yaml.safe_dump({"packages": entries}))

    with pytest.raises(PackageEnvVarsNotAllowedError) as exc:
        run_deps(task)

    assert exc.value.violations == [
        f"packages.yml: git package '{git_url('example.com')}' uses {TOKEN} in its URL "
        "for host 'example.com'"
    ]
    assert fetched(fake_git) == ["https://github.com/org/added.git"]
    assert "unrendered" not in (tmp_path / "packages.yml").read_text()


@pytest.mark.parametrize("hosts", [{"github.com": []}, {"github.com/org": TOKEN}])
def test_invalid_package_hosts_fails_dbt_deps_before_any_request(fake_git, tmp_path, hosts):
    task = deps_task(tmp_path, [{"git": "https://example.com/org/repo.git"}], hosts)
    with pytest.raises(DependencyError, match="package_hosts"):
        run_deps(task)
    assert fetched(fake_git) == []


def test_flag_on_checks_package_entries(tmp_path):
    task = deps_task(tmp_path, [], {"github.com": TOKEN})
    flags = SimpleNamespace(require_listed_package_hosts=True)
    with mock.patch("dbt.task.deps.get_flags", return_value=flags):
        assert isinstance(task._package_env_var_check(), PackageEnvVarCheck)


@mock.patch("dbt.task.deps.fire_event")
def test_flags_without_the_flag_count_as_off(fire_event, tmp_path):
    # Programmatic callers may set flags without project flags.
    task = deps_task(tmp_path, [], {"github.com": TOKEN})
    with mock.patch("dbt.task.deps.get_flags", return_value=SimpleNamespace()):
        assert task._package_env_var_check() is None
    assert "has no effect" in fire_event.call_args.args[0].msg


@mock.patch("dbt.task.deps.fire_event")
def test_flag_off_warns_that_package_hosts_has_no_effect(fire_event, tmp_path):
    task = deps_task(tmp_path, [], {"github.com": TOKEN})
    flags = SimpleNamespace(require_listed_package_hosts=False)
    with mock.patch("dbt.task.deps.get_flags", return_value=flags):
        assert task._package_env_var_check() is None
    assert "has no effect" in fire_event.call_args.args[0].msg
    assert fire_event.call_args.kwargs["level"] == EventLevel.WARN


@mock.patch("dbt.task.deps.fire_event")
def test_flag_off_without_package_hosts_does_not_warn(fire_event, tmp_path):
    task = deps_task(tmp_path, [], None)
    flags = SimpleNamespace(require_listed_package_hosts=False)
    with mock.patch("dbt.task.deps.get_flags", return_value=flags):
        assert task._package_env_var_check() is None
    fire_event.assert_not_called()
