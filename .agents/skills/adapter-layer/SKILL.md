---
name: adapter-layer
description: "Load before reading or changing crates/{dbt-adapter-*, dbt-sql-keywords, dbt-auth}. Implement adapter layer functionality keeping two layers of modularization: the vertical/concept first (e.g. authentication, metadata), then platform (e.g. dbt-auth/src/{snowflake.rs, bigquery.rs, ...}, dbt-adapter/src/metadata/{snowflake.rs, bigquery.rs, ...})."
---

# dbt Adapter Layer

`dbt-adapter-core` is the crate that defines the `AdapterType` enum and almost nothing else. Used everywhere, don't grow it.

`dbt-adapter` is the main crate containing all adapter verticals except the ones that grew out of it like authentication which has its own crate `dbt-auth`.

`dbt-adbc` is the low-level ADBC driver loading layer that should be treated almost like a third-party dependency with no dbt-specific logic.

The crates are layered as follows:

```
dbt-adapter -> dbt-adapter-engine -> dbt-adbc
dbt-adapter -> dbt-auth -> dbt-adbc
dbt-adapter -> dbt-adbc
dbt-adapter -> dbt-adapter-sql
dbt-adapter -> dbt-adapter-engine -> dbt-adapter-sql
dbt-adapter-sql -> dbt-sql-keywords
```

## `dbt-adapter` Overview

### `Adapter`

Follows the PImpl idiom ("pointer to implementation").

`Adapter` implements the `minijinja::Object` trait and switches between `Typed` and `Parse` modes.

`Typed` holds the `AdapterImpl` and `Parse` holds the state necessary for the simplified implementations of the adapter API during the dbt parse phase.

### `AdapterImpl`

The implementation of the adapter logic dispatched by `AdapterType` using match statements.

When platform-specific logic is not needed, the match arms are shared for multiple `AdapterType`s.

### `AdapterEngine`

The layer where we can inject things like query comments, tags and other connection/statement-specific properties.

Meant to be used as a black-box from the `AdapterImpl`.

# Rules

## Unsupported adapter gate

Some adapters are still broken or incomplete. Set `DBT_ALLOW_EXPERIMENTAL_ADAPTERS=yes` to bypass the runtime checks when running or updating goldies locally.
CI sets this automatically, don't change which adapters are non-experimental without a discussion with the team.

## Avoid platform-specific types

Bad: `SnowflakeFoo`, `SnowflakeBar`, ..., `BigqueryFoo`, `BigqueryBar`, ...
Good: `Foo` with `match adapter_type { ... }`, `Bar` with `match adapter_type { ... }`, ...

## Jinja objects need tests

If you `impl Object` or `DynJinjaObject`, add `jinja_assert()` unit tests. See `crates/dbt-adapter/src/relation/config_v2.rs` for examples.

## Annotate v1 conformance references in `adapter_impl.rs`

Annotate the code in `adapter_impl.rs` with links to the v1 implementation reference. Use the `/adapters-annotate-references` skill.

## Changing macros

DO NOT touch any macros in `crates/dbt-loader/src/dbt_macro_assets` unless explicitly asked.

See `crates/dbt-loader/tests/` for examples of how to test these changes.

## Review your changes

Use the `/adapters-critic` skill to review your changes.
