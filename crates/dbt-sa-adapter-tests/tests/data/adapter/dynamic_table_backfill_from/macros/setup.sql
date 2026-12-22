{% macro _fq() -%}
  {{ target.database }}.{{ target.schema }}
{%- endmacro %}

{% macro set_up() %}
  {% do adapter.execute('USE DATABASE ' ~ target.database) %}
  {% do adapter.execute('CREATE OR ALTER SCHEMA ' ~ _fq()) %}
  {% for name in ['src_hist', 'src_hist_2'] %}
    {% do adapter.execute('CREATE OR REPLACE TABLE ' ~ _fq() ~ '.' ~ name ~ ' (id int, ts timestamp) CHANGE_TRACKING = TRUE') %}
    {% do adapter.execute('INSERT INTO ' ~ _fq() ~ '.' ~ name ~ ' VALUES (1, \'2026-01-01\'::timestamp)') %}
  {% endfor %}
{% endmacro %}

{# Prints what Snowflake reports for each dynamic table, so the goldie pins the end state. #}
{% macro verify() %}
  {% for name in ['dt_backfill_bare', 'dt_backfill_two_part', 'dt_backfill_three_part', 'ci_backfill'] %}
    {% set dt = run_query("show dynamic tables like '" ~ name | upper ~ "' in schema " ~ _fq()) %}
    {% set rows = run_query("select count(*) as \"n\" from " ~ _fq() ~ "." ~ name) %}
    {% do log(name ~ ": backfill_from=" ~ dt.columns['backfill_from'].values()[0]
        ~ " frozen_where=" ~ dt.columns['frozen_where'].values()[0]
        ~ " rows=" ~ rows.columns['n'].values()[0], info=True) %}
  {% endfor %}
{% endmacro %}
