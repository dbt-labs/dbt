{% macro _fq() -%}
  {{ target.database }}.{{ target.schema }}
{%- endmacro %}

{% macro set_up() %}
  {% do adapter.execute('USE DATABASE ' ~ target.database) %}
  {% do adapter.execute('CREATE OR ALTER SCHEMA ' ~ _fq()) %}
  {% do adapter.execute('CREATE OR REPLACE TABLE ' ~ _fq() ~ '.events (event_id int, campaign_id int) CHANGE_TRACKING = TRUE') %}
  {% do adapter.execute('INSERT INTO ' ~ _fq() ~ '.events VALUES (1, 10), (2, 20)') %}
{% endmacro %}

{# Prints what Snowflake reports for each model, so the goldie pins the end state. #}
{% macro verify() %}
  {% for name in ['dt_row_timestamp', 'dt_row_timestamp_enabled_later', 'dt_execute_as_user', 'dt_execute_as_user_role_list', 'ci_execute_as_user_row_timestamp'] %}
    {% set dt = run_query("show dynamic tables like '" ~ name | upper ~ "' in schema " ~ _fq()) %}
    {% set tables = run_query("show tables like '" ~ name | upper ~ "' in schema " ~ _fq()) %}
    {% do log(name ~ ": execute_as_user=" ~ dt.columns['execute_as_user'].values()[0]
        ~ " secondary_role_names=" ~ dt.columns['secondary_role_names'].values()[0]
        ~ " row_timestamp=" ~ tables.columns['row_timestamp'].values()[0], info=True) %}
  {% endfor %}
  {% for name in ['table_row_timestamp', 'incremental_row_timestamp'] %}
    {% set tables = run_query("show tables like '" ~ name | upper ~ "' in schema " ~ _fq()) %}
    {% do log(name ~ ": row_timestamp=" ~ tables.columns['row_timestamp'].values()[0], info=True) %}
  {% endfor %}
{% endmacro %}
