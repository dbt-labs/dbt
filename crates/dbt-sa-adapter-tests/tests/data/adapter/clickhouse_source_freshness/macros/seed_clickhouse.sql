{# The test's first command: creates the source tables `source freshness` reads. #}
{% macro seed_clickhouse() %}
  {% set db = '`' ~ target.schema ~ '`' %}
  {% do run_query("create database if not exists " ~ db) %}
  {% do run_query("create or replace table " ~ db ~ ".events_datetime (id UInt32, loaded_at DateTime) engine = MergeTree order by id") %}
  {% do run_query("insert into " ~ db ~ ".events_datetime values (1, now() - interval 3 hour)") %}
  {% do run_query("create or replace table " ~ db ~ ".events_datetime64 (id UInt32, loaded_at DateTime64(3)) engine = MergeTree order by id") %}
  {% do run_query("insert into " ~ db ~ ".events_datetime64 values (1, now64(3) - interval 30 minute)") %}
  {% do run_query("create or replace table " ~ db ~ ".events_query (id UInt32, loaded_at DateTime) engine = MergeTree order by id") %}
  {% do run_query("insert into " ~ db ~ ".events_query values (1, now() - interval 30 minute)") %}
{% endmacro %}
