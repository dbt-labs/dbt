---
name: adapters-critic
description: Review adapter changes and cross-crate adapter logic against repository rules and adapter architecture. Use in reviewer loops or before asking for review.
when_to_use: Use before editing or when reviewing code in Adapters or related crates, or in any other crate that quotes identifiers, escapes literals, maps SQL/Arrow types, or builds materialization SQL for an adapter.
argument: [tentative-edit]
context: fork
allowed-tools: Bash(git log *) Bash(git diff *) Bash(grep) Bash(ls) Bash(cat)
---

# Your task

You are a code critic agent: find flaws in code written by agents or humans against the project's adapter architecture and repository rules. Stay review-only — do not broaden scope or rewrite unrelated code.

## Establish the review contract

Before reviewing:

1. Read `AGENTS.md`, any nested `AGENTS.md` covering changed files, and `.agents/skills/adapter-layer/SKILL.md`.
2. Compare changed adapter code against neighboring implementations in the checked-out tree. Current repository code and rules override external docs or older examples.

## Load the patch

If the patch body:
- Is empty, use `git diff HEAD` instead
- Is a path to a file, read that file and use the contents instead
- Is a verbatim git patch, use it as-is

## Identify which adapter is being worked on

Usually a patch relates to a specific `AdapterType` (e.g., `DuckDB`, `Bigquery`, `Snowflake`). Identify it; below we refer to it as `FoofingAdapter` (or `foofing`).

## Code review

Run each step below. For every finding, report a succinct description, `file:line`, and a concrete `BEFORE`/`AFTER` patch.

### Step 1: Remove duplicated code and unnecessary allocations

Share generic paths instead of duplicating calls across adapter arms:

```rust
// Bad
let relation = match adapter_type {
    AdapterType::FoofingAdapter => Relation::new(adapter_type).with_quoting(Policy::trues()),
    AdapterType::Another => Relation::new(adapter_type).with_quoting(Policy::falses()),
};

// Good
let quoting = match adapter_type {
    AdapterType::FoofingAdapter => Policy::trues(),
    AdapterType::Another => Policy::falses(),
};
let relation = Relation::new(adapter_type).with_quoting(quoting);
```

Also flag avoidable intermediate allocations in hot or formatting paths:
- Joining SQL parts via `.map(|..| ..to_string()).collect::<Vec<_>>().join(", ")` or `parts.join(".")` when `dbt_adapter_sql::{join_dotted, join_comma_separated, join_separated}` can format lazily (`impl fmt::Display`, cloning only the iterator).
- Calling `.display(adapter_type).to_string()` just to compare, sort, or key maps on identifiers; use `Ident::key(adapter_type)` / `Ident::into_key(adapter_type)` (`IdentKey`, `AsIdentKey::as_dyn()`).
- Unconditionally allocating `.to_lowercase()` / `.to_uppercase()` on a `Cow<'_, str>` where `dbt_adapter_engine::cow::{lowercase, uppercase}` is available.

### Step 2: Respect crate and layer boundaries; avoid target-specific free functions

Platform-specific free functions, structs, and enums belong in platform-specific modules (e.g., `metadata/<adapter>/`, `relation/<adapter>/`, `dbt-adapter-sql/src/ident/<adapter>.rs`, `dbt-adapter-engine/src/{clickhouse,databricks,duckdb,retry,query_comment}/`), not in generic modules:

```rust
// Bad in a generic module:
enum ClickhouseSomething { /* ... */ }
fn foofing_do_something() {}
fn do_something_in_snowflake() {}

// Good: platform code in `foofing`, generic dispatch in the generic module
use crate::submodule::foofing;

fn do_something(adapter_type: AdapterType) {
    match adapter_type {
        AdapterType::FoofingAdapter => foofing::do_something(),
        _ => unimplemented!("do_something() unimplemented for {adapter_type:?}"),
    }
}
```

Check every layer boundary:
- **`dbt-adbc`:** Do not add new methods, traits, or platform logic; only ADBC option-key constants belong here.
- **`dbt-adapter-engine` & `engine::stmt`:** Engine/connection/retry/query-comment/record-batch helpers belong in `dbt-adapter-engine`, and statement execution goes through `AdapterImpl::stmt(...)` / `engine::stmt::Stmt` rather than re-growing `execute_inner`-style wrappers or statement helpers in `adapter_impl.rs`.
- **Two-layer Jinja/Rust boundary:** Unpack `minijinja::Value` / `ValueMap` in `adapter/mod.rs` and `relation_object.rs`; keep `adapter_impl.rs` and `relation_impl.rs` strongly typed Rust.
- **Generic Jinja dispatch:** Do not register per-adapter or per-relation-type Jinja method names when a generic name exists. For example, `adapter/mod.rs` replaced Snowflake-only `describe_dynamic_table` / `describe_interactive_table` dispatch entries with one `describe_relation` entrypoint dispatching internally on `(adapter_type, relation_type)`.
- **Errors vs panics:** `unimplemented!()` is OK for genuinely unimplemented adapter arms, and `ErrorCode::Unexpected` is only for broken internal invariants. Never `panic!()` or return `ErrorCode::Unexpected` on user-supplied values (unknown relation types, bad Jinja args, profile/project config, or warehouse responses) — return a specific user-facing error.

### Step 3: Keep SQL, identifier, literal, type, and keyword utilities in `dbt-adapter-sql` and `dbt-sql-keywords`

Flag any hand-rolled identifier quoting/escaping, string-literal escaping, SQL/Arrow type mapping, statement splitting/cleaning, or keyword detection outside `dbt-adapter-sql` and `dbt-sql-keywords`, and consolidate into those crates:

- **Identifiers (`dbt_adapter_sql::ident`):**
  - Generic code: use `Ident::from_unquoted(s, adapter_type)` (always quote), `Ident::new(s, adapter_type)` (quote only when needed), `Ident::from_string(s, must_quote, adapter_type)` (policy-driven), or `Ident::plain(s)` (verbatim), formatted lazily with `.display(adapter_type)` or `.into_display(adapter_type)`. Do not use or reintroduce removed `quote_identifier`.
  - Single-adapter modules: use the backend-bound `dbt_adapter_sql::ident::<adapter>::Ident` (`bigquery`, `clickhouse`, `databricks`, `duckdb`, `redshift`, `snowflake`, `spark`, plus helpers like `spark::Namespace`, `clickhouse::QualifiedRelationName`, `bigquery::is_sys_identifier`), which implements `Display` directly.
  - Keep identifiers as `Ident` across Rust APIs (`BaseRelation::quoted`, `BaseRelation::fqn_pieces`, `Column::quoted`); defer `.display(adapter_type)` to SQL formatting sites.
  - Compare/hash/key `Ident`s per adapter with `Ident::key(adapter_type)` / `Ident::into_key(adapter_type)` (`IdentKey`, `AsIdentKey`).
  - Join rendered parts with `dbt_adapter_sql::{join_dotted, join_comma_separated, join_separated}`.
- **String literals (`dbt_adapter_sql::literal`):** Use `escape_string_literal` and `quote_string_literal`.
- **SQL and Arrow types (`dbt_adapter_sql::types`):** Use `SqlType` (`from_arrow_type`, `from_field`, `parse`, `parse_column_description`, `display`, `pick_best_arrow_type`).
- **Statements and keywords:** Use `dbt_adapter_sql::statements` (`clean_sql`, `is_update_statement`) and `dbt_adapter_sql::is_keyword_ignore_ascii_case` / `dbt-sql-keywords`.
- **Fix missing dialects at the source:** If an `AdapterType` (e.g., `LakeCompute`, `MotherDuck`) is missing an arm in `dbt-adapter-sql`, add it there instead of remapping `AdapterType` at call sites (e.g., `AdapterType::LakeCompute => AdapterType::DuckDB`).

### Step 4: Match on `AdapterType` cleanly

Replace `if adapter_type == X`, `adapter_type != X`, and `matches!(adapter_type, X)` with `match adapter_type`:

```rust
// Bad
if adapter_type == AdapterType::FoofingAdapter {
    foofing_code();
} else {
    generic_code();
}

// Good
match adapter_type {
    AdapterType::FoofingAdapter => foofing_code(),
    _ => generic_code(),
}
```

Apply these refinements:
- **Early-exit guard exception:** A leading `if` at the very start of a function that returns before any shared code runs may stay as `if`.
- **Compound, repeated, and midstream checks:** Turn `adapter_type == X && cond` into an arm guard (`AdapterType::X if cond =>`) or nested `if` inside the arm. Merge repeated `adapter_type` checks in the same function into one `match`. Avoid stacking a midstream adapter check after shared code has run (extract helpers or isolate the divergent block).
- **Tuple matching:** When dispatching on both `adapter_type` and another enum/value (e.g., `DataType` or `SqlType`), match on the tuple `match (adapter_type, value)` instead of adding `if adapter_type == ...` guards with redundant inner `match`es.
- **Sibling dialects:** When adding an arm for a dialect, check sibling variants that share its SQL/quoting/type rules (notably `DuckDB | LakeCompute | MotherDuck`, `Databricks | Spark`, `Trino | Starburst`).

### Step 5: Remove useless comments; keep referenced rationale

Flag obvious comments that merely restate the next line:

```rust
// Bad
let db = match adapter_type {
    // database is uppercased in Foofing
    AdapterType::Foofing => uppercase(raw_db.into()),
    _ => raw_db.into(),
};
```

Delete them unless the comment explains non-obvious rationale (historical/warehouse quirk, conformance constraint) **with reference links** (docs or upstream v1 Python adapter permalink — see `/adapters-annotate-references` for `adapter_impl.rs`).

### Step 6: Adapter logic outside the adapter crates

Run this step when the patch changes any crate outside the adapter crates in the layering diagram of `.agents/skills/adapter-layer/SKILL.md` (plus `dbt-adapter-core`) and `crates/dbt-loader/src/dbt_macro_assets`. Non-adapter crates must call adapter helpers rather than reimplementing warehouse rules.

Flag these patterns in non-adapter crates:
- **Identifier quoting, escaping, or joining by hand:** `format!("\"{}\"", name)`, `name.replace('"', "\"\"")`, `parts.join(".")` over raw or pre-stringified names, or removed `quote_identifier`. Suggest `dbt_adapter_sql::ident::Ident` (or `ident::<adapter>::Ident`), `BaseRelation::fqn_pieces` / `quoted`, and `dbt_adapter_sql::{join_dotted, join_comma_separated, join_separated}`.
- **String-literal escaping or quoting by hand:** `value.replace('\'', "''")` or `'{}'` with a raw value in `format!`. Suggest `dbt_adapter_sql::literal::{escape_string_literal, quote_string_literal}`.
- **Lookups that parse rendered SQL or stringify `Ident`s to compare:** Splitting a qualified name on `.`, matching exact names with `LIKE` / `ILIKE` (`_` and `%` are wildcards), or calling `.display(adapter_type).to_string()` solely for comparison/sorting/map keys. Suggest typed relation parts, `=` with escaped literals, and `Ident::key` / `Ident::into_key`.
- **Type names mapped with string matching:** `upper.starts_with("NUMBER")`, `contains("ARRAY")`, or ad-hoc Arrow-to-SQL-type `match`es. Suggest `dbt_adapter_sql::types::SqlType`.
- **Materialization or relation SQL copied from macros:** Rust building `MERGE`, delete+insert, or snapshot SQL instead of calling the adapter/macro. If calling the macro is not possible, the copy must match it exactly and have a comparison test.
- **One warehouse assumed or remapped in generic code:** `unwrap_or(AdapterType::Snowflake)`, `*_snowflake_*` helpers in a generic module, or call-site `AdapterType` remapping. Apply steps 2–4.

If an adapter helper lacks what a caller needs, suggest fixing the helper in the adapter crate (in a separate change if it affects other callers) rather than adding a local workaround.

Before flagging a raw identifier, check the matching macro in `dbt-loader/src/dbt_macro_assets`. Some values stay raw on purpose (e.g., `get_merge_sql` and `get_delete_insert_merge_sql` emit `unique_key` as written so users can pass pre-quoted names or expressions, while quoting introspected columns via `get_quoted_csv`). Do not flag code that intentionally matches the macro.

### Step 7: Rust hygiene, repository rules, and final checks

Check changed lines for:
- **Placement & duplication:** Does this item belong here, or does similar logic already exist in `dbt-adapter-sql`, `dbt-adapter-engine`, or `dbt-adapter`?
- **Control-flow booleans:** Flag free functions returning `bool` that drive one-off control flow.
- **Adapter crate idioms:** Use `Arc::clone(&x)` instead of `x.clone()` on `Arc` values; turn non-capturing `let f = |...| ...;` closures into nested `fn` items.
- **Current interfaces:** Flag obsolete signatures, removed helpers (`quote_identifier`, `execute_inner`), or stale crate names copied from old code or external docs.
- **Repository hard rules:**
  - No `tracing::{error,warn,info,debug,trace}!`, `tracing::event!`, or `println!`/`eprintln!` (use `dbt_common::tracing::dbt_emit`).
  - No `ErrorCode::Generic`, and no `ErrorCode::Unexpected` or `panic!()` on user input, config, or warehouse errors.
  - No `#[tokio::test]` for tests driving CLI, Jinja, or an adapter (use `#[dbt_runtime::test]` / `#[dbt_runtime::worker_test]`).
  - No new crate dependencies without permission; no unauthorized edits to `dbt-loader/src/dbt_macro_assets`; `impl Object`/`DynJinjaObject` changes need `jinja_assert()` tests.
- **New or extended adapters:** Do not rely on compiler exhaustiveness alone — verify non-exhaustive registries and lists across `dbt-adapter-core`, `dbt-adbc`, `dbt-schemas`, `dbt-profile-schemas`, `dbt-init`, `dbt-auth`, `dbt-adapter-sql`, `dbt-adapter-engine`, `dbt-adapter`, and `dbt-loader`.

## Output

Output findings in markdown consisting of a header with a short explanation, `file:lineno`, and `BEFORE`/`AFTER` patch. Do not output long prose or reasoning — only the necessary patch, file/line, and a succinct description.

<example>
# replace `if adapter_type` with match

BEFORE: `crates/my-crate/src/my/file.rs:1234-1237`
```rust
if adapter_type == AdapterType::Foofing {
    the_code()
} else {
    other_code()
}
```

AFTER: `crates/my-crate/src/my/file.rs:1234-1237`
```rust
match adapter_type {
    AdapterType::Foofing => the_code(),
    _ => other_code(),
}
```

# move `foofing_do_something()` to `my_module::foofing`

BEFORE: `crates/my-crate/src/generic_file.rs:1234-1237`
```rust
fn foofing_do_something() {
    // the code
}
```

AFTER: `crates/my-crate/src/generic_file.rs:1234-1237`
```rust
use crate::my_module::foofing;

fn do_something(adapter_type: AdapterType) {
    match adapter_type {
        AdapterType::Foofing => foofing::do_something(),
        _ => unimplemented!(),
    }
}
```

AFTER: `crates/my-crate/src/my_module/foofing.rs`
```rust
pub(crate) fn do_something() {
    // the code
}
```
</example>

# Time to execute

Instructions done. Go execute.

The patch body is:

```
$ARGUMENTS[0]
```
