"""package_hosts in the root project's packages.yml maps each host to the env vars that package
entries for that host may use. With the require_listed_package_hosts flag on, dbt deps refuses a
package entry that uses any other env var, before it sends a request for it."""

import re
import sys
from typing import Any, Dict, FrozenSet, Iterable, List, Optional, Set, Tuple

from dbt.clients.registry import DEFAULT_REGISTRY_BASE_URL
from dbt.config.renderer import BaseRenderer
from dbt.context.base import contextmember
from dbt.context.secret import SecretContext
from dbt.contracts.project import (
    GitPackage,
    PackageSpec,
    PrivatePackage,
    RegistryPackage,
    TarballPackage,
)
from dbt.deps.private_package import get_private_package_helper
from dbt.exceptions import DependencyError, PackageEnvVarsNotAllowedError

_HOST_NAME = re.compile(r"[A-Za-z0-9._-]+")
_URL_SCHEME = re.compile(r"[A-Za-z0-9][A-Za-z0-9+.-]*")
# URL schemes for which git connects to the host of the URL itself. Any other scheme goes to a
# remote helper, which may read the URL differently.
_GIT_URL_SCHEMES = frozenset({"http", "https", "ssh", "git", "git+ssh", "ssh+git"})

# The fields of a package entry that go into the requests dbt deps sends for it, with how
# messages name them. git sends the revision to the host when it fetches it.
_REQUEST_FIELDS: Dict[type, Tuple[Tuple[str, str], ...]] = {
    GitPackage: (("git", "URL"), ("revision", "revision")),
    PrivatePackage: (("private", "name"), ("revision", "revision")),
    TarballPackage: (("tarball", "URL"),),
    RegistryPackage: (("package", "name"),),
}


class PackageEnvVarCheck:
    """Checks package entries against package_hosts, and collects every entry that uses an env
    var package_hosts doesn't map to the entry's host, so they can be reported together.

    Hosts are matched by name only: the scheme, user and port of a URL don't matter."""

    def __init__(self, package_hosts: Optional[Dict[str, Any]], cli_vars: Dict[str, Any]) -> None:
        self._env_vars_by_host = _env_vars_by_host(package_hosts)
        self._cli_vars = cli_vars
        self._violations: List[str] = []

    def allowed(self, packages: Iterable[PackageSpec], source: str) -> List[PackageSpec]:
        """The packages from source that package_hosts allows. The others are recorded."""
        allowed = []
        for package in packages:
            violation = self._violation(package)
            if violation is None:
                allowed.append(package)
            else:
                self._violations.append(f"{source}: {violation}")
        return allowed

    def raise_violations(self, cause: Optional[BaseException] = None) -> None:
        """Raise for every entry recorded so far, if there are any."""
        if self._violations:
            violations, self._violations = self._violations, []
            raise PackageEnvVarsNotAllowedError(violations, cause) from cause

    def _violation(self, package: PackageSpec) -> Optional[str]:
        fields = _REQUEST_FIELDS.get(type(package))
        if fields is None:
            return None
        kind, name_field = _describe(package)
        if not package.unrendered:
            # Entries read from packages.yml, a package's packages.yml or package-lock.yml keep
            # their values as written. Without those, the env vars an entry used can't be known.
            remote, host = _request_host(package)
            if not remote:
                return None
            return (
                f"a {kind} for {_target(host)} isn't available as written, so dbt can't tell "
                "which env vars it uses"
            )
        used = {
            label: _env_vars_read(package.unrendered.get(field), self._cli_vars)
            for field, label in fields
        }
        if not any(used.values()):
            return None
        remote, host = _request_host(package)
        if not remote:
            return None
        allowed = self._env_vars_by_host.get(host, frozenset()) if host else frozenset()
        uses = [
            f"{', '.join(sorted(names - allowed))} in its {label}"
            for label, names in used.items()
            if names - allowed
        ]
        if not uses:
            return None
        name = package.unrendered.get(name_field)
        return f"{kind} '{name}' uses {' and '.join(uses)} for {_target(host)}"


def _target(host: Optional[str]) -> str:
    return f"host '{host}'" if host else "a host dbt couldn't determine"


def _env_vars_by_host(package_hosts: Optional[Dict[str, Any]]) -> Dict[str, FrozenSet[str]]:
    if not package_hosts:
        return {}
    env_vars_by_host: Dict[str, FrozenSet[str]] = {}
    for host, env_vars in package_hosts.items():
        if not isinstance(host, str) or not _HOST_NAME.fullmatch(host):
            raise DependencyError(
                f"package_hosts keys must be host names, like 'github.com'. Got: {host!r}"
            )
        names = [env_vars] if isinstance(env_vars, str) else env_vars
        if (
            not isinstance(names, list)
            or not names
            or not all(isinstance(n, str) and n for n in names)
        ):
            raise DependencyError(
                f"package_hosts must map '{host}' to an env var name or a list of env var "
                f"names. Got: {env_vars!r}"
            )
        host = host.lower().rstrip(".")
        env_vars_by_host[host] = env_vars_by_host.get(host, frozenset()) | frozenset(names)
    return env_vars_by_host


class _EnvVarRecordingContext(SecretContext):
    """The packages.yml context, recording the name of every env var a template reads."""

    def __init__(self, cli_vars: Dict[str, Any]) -> None:
        super().__init__(cli_vars)
        self.env_vars_read: Set[str] = set()

    @contextmember()
    def env_var(self, var: str, default: Optional[str] = None) -> str:
        self.env_vars_read.add(str(var))
        return super().env_var(var, default)


def _env_vars_read(value: Any, cli_vars: Dict[str, Any]) -> Set[str]:
    """The env vars that rendering value reads, however the template names them."""
    if not isinstance(value, str) or "{" not in value:
        return set()
    context = _EnvVarRecordingContext(cli_vars)
    BaseRenderer(context.to_dict()).render_value(value)
    return context.env_vars_read


def _describe(package: PackageSpec) -> Tuple[str, str]:
    """The kind of package entry, and the field that names it."""
    if isinstance(package, GitPackage):
        return "git package", "git"
    if isinstance(package, PrivatePackage):
        return "private package", "private"
    if isinstance(package, TarballPackage):
        return "tarball package", "tarball"
    return "hub package", "package"


def _request_host(package: PackageSpec) -> Tuple[bool, Optional[str]]:
    """Whether dbt deps sends requests for package, and the host it sends them to when that can
    be read with certainty."""
    if isinstance(package, GitPackage):
        return _remote_host(package.git)
    if isinstance(package, PrivatePackage):
        try:
            url = get_private_package_helper().get_resolved_url(
                private_def=package.private, provider=package.provider
            )
        except Exception:
            return True, None
        return _remote_host(url)
    if isinstance(package, TarballPackage):
        return _remote_host(package.tarball)
    if isinstance(package, RegistryPackage):
        return _remote_host(str(DEFAULT_REGISTRY_BASE_URL))
    return False, None


def _remote_host(url: str) -> Tuple[bool, Optional[str]]:
    """Whether a request for url leaves the machine, and the host it goes to when that can be
    read with certainty. The URL is read the way git reads it."""
    match = _URL_SCHEME.match(url)
    if match:
        scheme, rest = match.group(0).lower(), url[match.end() :]
        # <transport>::<address> goes to a remote helper
        if rest.startswith("::"):
            return True, None
        if rest.startswith("://"):
            if scheme == "file":
                return False, None
            if scheme not in _GIT_URL_SCHEMES:
                return True, None
            return True, _authority_host(rest[3:].split("/", 1)[0])
    # Otherwise url is a path, unless a colon comes before any slash: then it is
    # [user@]host:path
    colon = url.find(":")
    if colon == -1 or "/" in url[:colon]:
        return False, None
    if colon == 1 and url[0].isalpha() and sys.platform == "win32":
        return False, None
    return True, _authority_host(url[:colon])


def _authority_host(authority: str) -> Optional[str]:
    """The host of [user@]host[:port]."""
    # ssh takes the host after the last '@' and curl after the first, and curl ends the host at
    # characters that ssh keeps: read only an authority that both read the same way.
    if authority.count("@") > 1 or any(char in authority for char in "[]?#\\"):
        return None
    host = authority.rpartition("@")[2].partition(":")[0].rstrip(".")
    return host.lower() if _HOST_NAME.fullmatch(host) else None
