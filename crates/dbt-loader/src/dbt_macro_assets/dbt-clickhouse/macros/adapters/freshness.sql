{#
  dbt Core v2 only: this macro override has been created just because of how `DateTime` reaches v2 as Arrow
  UInt32. That works ok on dbt-clickhouse v1, so don't mirror this change in v1 unless other changes are needed.
  
  ClickHouse `DateTime` reaches v2 as Arrow UInt32 (the ADBC driver follows ClickHouse's own 
  Arrow writer), which the freshness check rejects, so both result columns are cast to `DateTime64`,
  which arrives as a timestamp. dbt Core 1.x receives datetimes with the default macros. 
#}

{% macro clickhouse__collect_freshness(source, loaded_at_field, filter) %}
  {#
    Modification from default macro that's not needed in v1 (v2 only): cast the max_loaded_at 
    and snapshotted_at columns to `DateTime64`
  #}
  {% call statement('collect_freshness', fetch_result=True, auto_begin=False) -%}
    select
      toDateTime64(max({{ loaded_at_field }}), 6) as max_loaded_at,
      toDateTime64({{ current_timestamp() }}, 0) as snapshotted_at
    from {{ source }}
    {% if filter %}
    where {{ filter }}
    {% endif %}
  {% endcall %}
  {{ return(load_result('collect_freshness')) }}
{% endmacro %}

{% macro clickhouse__collect_freshness_custom_sql(source, loaded_at_query) %}
  {#
    Modification from default macro that's not needed in v1 (v2 only): cast the max_loaded_at 
    and snapshotted_at columns to `DateTime64`
  #}
  {% call statement('collect_freshness_custom_sql', fetch_result=True, auto_begin=False) -%}
  with source_query as (
    {{ loaded_at_query }}
  )
  select
    toDateTime64((select * from source_query), 6) as max_loaded_at,
    toDateTime64({{ current_timestamp() }}, 0) as snapshotted_at
  {% endcall %}
  {{ return(load_result('collect_freshness_custom_sql')) }}
{% endmacro %}
