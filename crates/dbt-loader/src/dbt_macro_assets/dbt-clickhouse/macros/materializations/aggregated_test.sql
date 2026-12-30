{#- dbt v2 only: batched generic tests (`--batch-tests`) do not exist in dbt Core 1.x, so
    this file has no counterpart in dbt-clickhouse. Keep it when syncing the macros.

    ClickHouse resolves `failures` to the select alias before the column, which turns the
    default macro's `sum(failures) > 0` into a nested aggregate (ILLEGAL_AGGREGATION).
    A qualified name always means the column. -#}
{% macro clickhouse__get_aggregated_test_sql(main_sql) -%}
    with aggregated_data as (
      {{ main_sql }}
    )
    select
      column_name,
      sum(aggregated_data.failures) as failures,
      sum(aggregated_data.failures) > 0 as should_warn,
      sum(aggregated_data.failures) > 0 as should_error
    from aggregated_data
    group by column_name
    order by column_name
{%- endmacro %}
