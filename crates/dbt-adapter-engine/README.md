# dbt Adapter Engine

The dbt Adapter Engine (`dbt-adapter-engine`) sits between the `dbt-adapter`
crate implementing all the adapters and the `dbt-adbc` crate responsible for
loading and interfacing with the ADBC drivers.

## Purpose

We should identify and move adapter-agnostic code from `dbt-adapter` into this layer.

It's common for adapter functionality to grow as disjoint implementations (e.g.
Snowflake and BigQuery implemeneting things in different ways). The ADBC
interface creates a uniform layer across data platforms but not everything in a
dbt adapter fits inside a driver. This crate can host the middle-layer between
ADBC drivers and adapter-specific functionality reducing the size of the
`dbt-adapter` crate a little bit.

NOTE(felipecrv): the plan is to move `dbt-adapter/src/engine` here once the
circular dependencies within `dbt-adapter` are worked out into a stand-alone
layer.

## MotherDuck

- Reached over the Postgres wire protocol: requests and results are byte-encoded
  using it. Statements are sent to a "duckling" worker, usually one per account.
  Do not use generic "endpoint" for describing the receiver.
- DuckDB SQL, not PostgreSQL SQL: no `pg_*` functions, indexes, sequences, procs.
- Types are converted to Postgres types with no published mapping: no `jsonb`,
  `DECIMAL` max 38 digits, lists of decimals can't be bound.
- Can't prepare queries whose result type depends on a parameter (`SELECT $1`).
- No bulk ingest via `COPY`, no binary `COPY` reads.
- ^backed by https://motherduck.com/docs/*

## Dependency DAG

Arrows point from a crate to the crates it depends on.

```mermaid
graph TD
    adapter[dbt-adapter]
    engine[dbt-adapter-engine]
    core[dbt-adapter-core]
    adbc[dbt-adbc]

    adapter --> engine
    adapter --> adbc
    engine --> core
    adapter --> core
    engine --> adbc
    core --> adbc
```
