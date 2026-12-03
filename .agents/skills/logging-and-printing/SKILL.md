---
name: logging-and-printing
description: Hard rules for log lines, prints, tracing events and spans in Rust code, with the helper to call in place of each banned macro. Use before you add or change any log output, `println!`-family call, `tracing` event macro or span.
---

# Logging and printing

Paths in this file are relative to the directory that contains `crates/dbt-common/`.

## Rules

- Never call `tracing::{error,warn,info,debug,trace}!` or `tracing::event!`. Never use `println!`, `eprintln!`, `print!` or `eprint!`. This includes debug-only and internal code.
- Emit a structured event if one exists (`LogMessage`, `ProgressMessage`, ...). Otherwise use the level helper in `dbt_common::tracing::dbt_emit`.
- Use the print helpers only for output that goes strictly to the CLI with no trace.
- Create spans with `create_info_span` or `create_debug_span` (`dbt_tracing::emit`), not `tracing::span!` or its level variants.
- `#[tracing::instrument]`, `tracing::Instrument` and `Span::current()` are fine.
- A crate that cannot depend on `dbt-common` uses `dbt_tracing::emit` directly.

## What to call instead

| Instead of | Use (`dbt_common::tracing::dbt_emit`) |
| --- | --- |
| `tracing::error!` | `emit_error_log_message` |
| `tracing::warn!` | `emit_warn_log_message` |
| `tracing::info!` | `emit_info_log_message` |
| `tracing::debug!` | `emit_debug_log_message` |
| `tracing::trace!` | `emit_trace_log_message` |
| `tracing::event!` | `dbt_tracing::emit::emit_{error,warn,info,debug,trace}_event` |
| `eprintln!` / `eprint!` | `print_err` (CLI only, no trace) |
| `println!` / `print!` | `println` / `print` (CLI only, no trace) |
| `tracing::span!` and level variants | `dbt_tracing::emit::create_info_span` / `create_debug_span` |

## Exceptions to the print ban

- `build.rs` (`println!("cargo:...")` directives).
- Tests.
- `xtask` and dev tooling: `crates/xtask`, `dbt-ci`, `examples/`, `benches/`.

## Why

The emit helpers use `#[track_caller]` to record the call site. They pass telemetry attributes through thread-local storage, and their events are exported to OTEL. The macros bypass both.

## Enforcement

A lint reads the Rust lines that a pull request adds and fails on a banned print macro, tracing event macro or span macro.

## More

Architecture, the layer decision tree and the event workflow: the `telemetry-tracing` skill (`.agents/skills/telemetry-tracing/SKILL.md`).
