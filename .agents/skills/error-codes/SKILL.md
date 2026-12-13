---
name: error-codes
description: Hard rules for error codes, warnings and compatibility probes. Covers which `ErrorCode` to use, how to add one, how to warn about a future error, and how to count a code path. Use before you return or construct an error with a code, add or change a warning, or add a `NamedProbe`.
---

# Error codes, warnings and probes

Paths in this file are relative to the directory that contains `crates/dbt-common/`.

## Choosing a code

- Never use `ErrorCode::Generic` in new code. It carries no signal about what went wrong.
- Use `ErrorCode::Unexpected` only for a true internal inconsistent state, meaning an invariant the code itself broke. Never use it for errors caused by user input, config, project files, or the warehouse.
- Otherwise use the most specific existing `ErrorCode`, or add a new one in `crates/dbt-error/src/codes.rs`.
  - CLI codes: `[1000, 8999]`.
  - Internal codes: `[9000, 9899]`.
  - Frontend codes come from `dbt_frontend_common::error::ErrorCode`. Do not add them here.
- Give each new warning its own code.
- Existing `Generic` and `Unexpected` sites are legacy. Do not copy them.

## Why

- Codes `>= 9000` are reported as bugs in the engine (`ErrorCode::is_bug`). Misuse of `Unexpected` inflates bug counts and hides the real cause.
- User-facing codes (`dbtNNNN`) tell users what to fix.
- `warn_error_options` targets codes. A shared code makes users promote or silence unrelated warnings.

## A warning that says a behavior will become an error

1. Register its code in `ErrorCode::future_error()` with a `dbt-labs/dbt` tracking issue.
2. Emit it with `emit_future_change(code, message)`, or with `emit_future_change_from_fs_error` when it carries a location.
3. Do not write the notice into the message. The helper appends it with the issue link.

The code is counted as a `CompatibilityProbe`.

## A behavior that may change in a future release and needs no code of its own

1. Add a `NamedProbe` variant.
2. Register its issue in `NamedProbe::tracking_issue()`.
3. Emit it with `emit_future_change(probe, message)`.

It is warned as `FutureIncompatibility`, the only shared code. `warn_error_options` can silence it but never upgrade it. The probe is counted whether or not the warning is shown.

## Counting how often a code path runs, without telling users

1. Add a `NamedProbe` variant (`dbt_common::tracing::dbt_metrics`) with the next unused number.
2. Call `emit_compatibility_probe`.

Such probes are metrics only: no error code, never shown, no tracking issue. The snake_case variant name and the number are permanent telemetry IDs.

To start telling users about a probed path, give it a tracking issue and switch its call to `emit_future_change`.

## Enforcement

A lint reads the Rust lines that a pull request adds and fails on `ErrorCode::Generic`. Review covers the other rules.
