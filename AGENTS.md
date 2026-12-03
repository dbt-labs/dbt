# Project Instructions (AI Agents)

These instructions are for coding agents (Codex CLI, Claude Code, etc).

Paths in this file and in `.agents/` are relative to the directory containing this file.

<!-- CORE-RULES:START -->

## Core rules

- Follow existing code style and patterns in the given crate/module.
- Keep changes minimal and focused to the task at hand.
- Prefer simple, readable code over clever or complex solutions.
- Never run blanket `cargo` commands without `-p <crate>` unless explicitly asked.
- Avoid full builds and full test runs during iteration; keep commands scoped and fast.
- Avoid context pollution: don't paste long logs; prefer LLM-friendly JSONL output and short excerpts.

## Hard rules that have a skill

Each row is a hard rule. Its full text is a skill in `.agents/skills/<name>/SKILL.md`. Load the skill before you write that kind of code.

| Skill | The rule in one line | Load it when you |
| --- | --- | --- |
| `logging-and-printing` | No `tracing` event or span macros and no `println!`-family macros. Use the emit helpers. | add or change a log line, a print, a tracing event or a span |
| `error-codes` | No `ErrorCode::Generic` in new code. `ErrorCode::Unexpected` only for a broken internal invariant. Each new warning gets its own code. | return or construct an error with a code, add a warning, or add a compatibility probe |
| `changelog-entry` | Create changelog entries with `changie new`. Never write the YAML by hand. | need a changelog entry |
| `feature-flags` | Declare flags in the flag catalog. No new environment-variable toggles. | add, graduate, remove or read a feature flag or behavior flag |

<!-- CORE-RULES:END -->

## Skills

Skills live in `.agents/skills/`; `.claude/skills` points to the same directory. Each `SKILL.md` starts with a description that says when to use it. If your agent does not list skills by itself, list that directory at the start of a task.

## Where To Look Next (Task-Specific)

- Respect author preferences (optional/local): `AGENTS.local.md`
- Contribution process for people: `CONTRIBUTING.md`
- When writing, running or recording adapter record/replay tests (end-to-end tests against a warehouse): `crates/dbt-sa-adapter-tests/README.md`
- When working on adapters (`dbt-adapter`, `dbt-adapter-core`, `dbt-adapter-sql`, `dbt-auth`, `dbt-sql-keywords`, `dbt-adbc`): `.agents/adapters.md`
- When working on telemetry/tracing: `.agents/telemetry-tracing.md`
- When working on dbt-docs-server (static site + DuckDB-WASM in the browser): `.agents/dbt-docs-server.md`
- Always check for nested `AGENTS.md` files in subdirectories you modify
- If context is not enough, try reading repo overview / architecture as last resort: `README.md`
