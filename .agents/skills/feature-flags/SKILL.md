---
name: feature-flags
description: Where feature flags and behavior flags are declared and how they are read. Use when you add, graduate or remove a feature flag or behavior flag, or read one at a call site.
---

# Feature flags and behavior flags

Paths in this file are relative to the directory that contains `crates/dbt-common/`.

- Declare every feature flag and behavior flag in `crates/dbt-flags/src/catalog.rs`.
- Precedence and stages are documented in `crates/dbt-flags/src/lib.rs`. Read it before you add, graduate or remove a flag.
- Read a flag at a call site through the catalog.
- Do not add new `std::env::var` toggles or `project_flags_get_value` lookups for this.
