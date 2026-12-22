# Snowflake `backfill_from` and `frozen_where`

Checks the DDL dbt emits for `backfill_from`, that the next run reads the live state back without
a spurious change, that a changed source rebuilds the dynamic table, and how CREATE OR ALTER
handles a backfilled dynamic table.

`backfill_from` accepts `table`, `schema.table` or `database.schema.table`. dbt qualifies a
partial name with the model's own database and schema and always emits the full name, because
Snowflake would otherwise resolve it against the session's schema. SHOW DYNAMIC TABLES echoes the
name as written in the DDL, so run_2 checks that each of the three forms reads back as unchanged.

A regular dynamic table needs a frozen region to be backfilled: `immutable_where`, or
`frozen_where`, its newer name, which dbt emits as FROZEN WHERE. A custom incremental dynamic
table is backfilled without one.

## Runs

```shell
dbt run-operation set_up   # run_0: create the source tables src_hist and src_hist_2
dbt run                    # run_1: CREATE everything
dbt run                    # run_2: no config change: no rebuild, no ALTER
dbt run                    # run_3: vars `changed: true`
dbt run                    # run_4: CREATE OR ALTER flag on
dbt run-operation verify   # run_5: print what SHOW reports for each dynamic table
```

## Models

| Model | run_1 | run_2 | run_3 | run_4 |
|-------|-------|-------|-------|-------|
| `dt_backfill_bare` | CREATE `immutable where (id < 0) backfill from <db>.<schema>.src_hist` | skip | CREATE OR REPLACE `backfill from <db>.<schema>.src_hist_2` | CREATE OR ALTER restating the backfill |
| `dt_backfill_two_part` | CREATE `frozen where (id < 0)`, `schema.table` config | skip | `ALTER ... SET FROZEN WHERE (id < 1)` | CREATE OR ALTER restating the backfill |
| `dt_backfill_three_part` | CREATE, `database.schema.table` config | skip | `backfill_from` removed: ignored | CREATE OR ALTER without the backfill fails: "Cannot change backfill spec", with the `--full-refresh` hint |
| `ci_backfill` | CREATE, custom incremental, `backfill from` with no frozen region | skip | skip | CREATE OR ALTER restating the backfill |
