# Snowflake `execute_as_user` and `row_timestamp`

Checks the DDL dbt emits for `execute_as_user` (with `use_secondary_roles`) and `row_timestamp`,
that the next run reads the live state back without a spurious change, that a changed config is
applied in place, and that CREATE OR ALTER re-declares the clauses. The models run as `admin`, the
recording user, so the account can impersonate it.

## Runs

```shell
dbt run-operation set_up   # run_0: create the source table `events`
dbt run                    # run_1: CREATE everything
dbt run                    # run_2: no config change: no rebuild, no ALTER
dbt run                    # run_3: vars `changed: true`: in-place ALTERs, chained for the CI DT
dbt run                    # run_4: CREATE OR ALTER flag on, vars `create_or_alter: true`: every dynamic table is re-declared
dbt run-operation verify   # run_5: print what SHOW reports for each model
```

## Models

| Model | run_1 | run_2 | run_3 | run_4 |
|-------|-------|-------|-------|-------|
| `dt_row_timestamp` | CREATE `row_timestamp = true` | skip | skip | `row_timestamp: false`: CREATE OR ALTER omits the clause, so it stays ON; warns dbt1321 |
| `dt_row_timestamp_enabled_later` | CREATE `row_timestamp = false` | skip | `ALTER ... SET ROW_TIMESTAMP = TRUE` | CREATE OR ALTER `row_timestamp = true` |
| `dt_execute_as_user` | CREATE `execute as user admin use secondary roles ALL` | skip | `ALTER ... SET EXECUTE AS USER admin USE SECONDARY ROLES NONE` | CREATE OR ALTER with roles `NONE` |
| `dt_execute_as_user_role_list` | CREATE with roles `public` (SHOW reports `PUBLIC`) | skip | `ALTER ... SET EXECUTE AS USER admin USE SECONDARY ROLES public, sysadmin` | CREATE OR ALTER with both roles |
| `ci_execute_as_user_row_timestamp` | CREATE, roles `ALL` and `row_timestamp = false` before `refresh using` | skip | both ALTERs: roles `NONE`, then `SET ROW_TIMESTAMP = TRUE` | CREATE OR ALTER, both clauses |
| `table_row_timestamp` | CREATE TABLE `row_timestamp = true` | rebuilt with the clause | rebuilt with the clause | rebuilt with the clause |
| `incremental_row_timestamp` | CREATE TABLE `row_timestamp = true` | insert, no clause | insert, no clause | insert, no clause |
