# DuckDB custom extension repositories

DuckDB 2.0 can install extensions from custom repositories that sign their builds
with their own keys, while still verifying signatures. Declare such a repository
in `extension_repositories` and refer to it from `extensions`:

```yaml
default:
  target: dev
  outputs:
    dev:
      type: duckdb
      path: dev.duckdb
      extension_repositories:
        - name: query_farm
          prefix: https://duckdb-extensions.query.farm
          # Optional: pin the key instead of fetching it on first registration.
          # public_key: "{{ env_var('QUERY_FARM_PUBKEY') }}"
      extensions:
        - httpfs
        - name: a5
          repo: query_farm
```

When the database is initialized, before any extension is installed, dbt makes
sure each declared repository is registered:

- A repository that is not registered yet is created with
  `CREATE EXTENSION REPOSITORY`. Without `public_key`, DuckDB fetches the
  repository's key from the prefix and stores it.
- A repository that is already registered is reused when its prefix matches,
  ignoring a trailing `/`. If `public_key` is set, the stored keys must be exactly
  the configured ones. A different prefix or key is an error. dbt never replaces
  a registration, because that would change which keys DuckDB trusts. Run
  `DROP EXTENSION REPOSITORY "<name>"` to change one.

Extensions from a custom repository are installed and loaded with
`INSTALL <name> FROM <repo>` and `LOAD <name> FROM <repo>`. A `repo` can also name
a custom repository that was registered earlier without declaring it.

Each entry takes `name`, `prefix`, and an optional `public_key`. Other fields are
rejected. Names may contain only ASCII letters, digits, `_`, and `-`, and are
case-insensitive. Built-in names (`core`, `core_nightly`, `community`,
`local_build_debug`, `local_build_release`) cannot be declared. `public_key`
accepts a PEM key, several concatenated PEM keys, or the base64 body of a PEM key.
`public_key: null` is the same as omitting it.

## Trust setting

DuckDB only adds a repository by prefix while `allow_extension_repositories` is
`allowed`. DuckDB 2.0.0 also requires `allowed` to install from one. Declaring or
using a custom repository in the profile opts in to them: dbt changes the
setting from its default (`undecided` in DuckDB 2.0.0, `hosts` from DuckDB
2.0.1) to `allowed` only when DuckDB requires it, and otherwise leaves it
unchanged.

If the setting is `forbidden`, or `hosts_only` (DuckDB 2.0.1), when the database
is opened, initialization fails, because DuckDB then trusts no repository
registered by prefix. `settings` are applied after extensions, so
`allow_extension_repositories: forbidden` or `hosts_only` in `settings` cannot
be combined with `extension_repositories`.

## Storage and versions

Repositories are stored in DuckDB's `extension_repository_directory`, by default
`~/.duckdb/extension_repositories`. DuckDB only accepts a different directory when
the database is opened, not in `settings`.

`extension_repositories` requires a DuckDB 2.0 driver. With an older driver,
declaring a repository fails with a compatibility error, and extensions from
built-in repositories keep working.

Within one dbt process, a DuckDB database is initialized once. Using the same
database again with different `extension_repositories` is an error; start a new
dbt process to apply them.
