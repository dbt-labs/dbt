{% macro duckdb__snapshot_merge_sql(target, source, insert_cols) -%}
    {%- set insert_cols_csv = insert_cols | join(', ') -%}

    {%- set columns = config.get("snapshot_table_column_names") or get_snapshot_table_column_names() -%}

    update {{ target }} as DBT_INTERNAL_TARGET
    set {{ columns.dbt_valid_to }} = DBT_INTERNAL_SOURCE.{{ columns.dbt_valid_to }}
    from {{ source }} as DBT_INTERNAL_SOURCE
    where DBT_INTERNAL_SOURCE.{{ columns.dbt_scd_id }}::text = DBT_INTERNAL_TARGET.{{ columns.dbt_scd_id }}::text
      and DBT_INTERNAL_SOURCE.dbt_change_type::text in ('update'::text, 'delete'::text)
      {% if config.get("dbt_valid_to_current") %}
        and (DBT_INTERNAL_TARGET.{{ columns.dbt_valid_to }} = {{ config.get('dbt_valid_to_current') }} or DBT_INTERNAL_TARGET.{{ columns.dbt_valid_to }} is null);
      {% else %}
        and DBT_INTERNAL_TARGET.{{ columns.dbt_valid_to }} is null;
      {% endif %}

    insert into {{ target }} ({{ insert_cols_csv }})
    select {% for column in insert_cols -%}
        DBT_INTERNAL_SOURCE.{{ column }} {%- if not loop.last %}, {%- endif %}
    {%- endfor %}
    from {{ source }} as DBT_INTERNAL_SOURCE
    where DBT_INTERNAL_SOURCE.dbt_change_type::text = 'insert'::text;

{% endmacro %}

{# On a Quack server the snapshot is staged on the server, because the server cannot read a client-local
   table. dbt-duckdb does the same since https://github.com/duckdb/dbt-duckdb/pull/1037 (not in 1.12.0).
   DIVERGENCE from dbt-duckdb: it decides with the `uses_remote_temp_schema` catalog capability, and
   Fusion with `is_quack`.
   The shared build_snapshot_staging_table is dispatched so that this override is used: called by name from
   the dbt package, the shared macro would shadow a same-named duckdb macro.
   Local targets keep their client-local staging table. #}
{% macro duckdb__build_snapshot_staging_table(strategy, sql, target_relation) %}
    {% set temp_relation = make_temp_relation(target_relation) %}

    {#- target_relation.is_quack(adapter) is Fusion-only. make_temp_relation drops the database and schema, so the staging
       table would be client-local, and the `update ... from staging` that the merge sends to the Quack
       server cannot read it. Stage on the server, in <alias>.dbt_temp, like the incremental
       materialization does.
       TODO: https://github.com/duckdb/duckdb-quack/issues/345 - stage in <alias>.temp.main once released. -#}
    {%- if dbt_version.startswith('2.') and target_relation.is_quack(adapter) -%}
        {%- set staging_path = adapter.get_temp_relation_path(target_relation) -%}
        {%- set temp_relation = temp_relation.incorporate(path={
            'database': staging_path['database'],
            'schema': staging_path['schema']
        }) -%}
        {%- do run_query(create_schema(temp_relation)) -%}
        {%- if adapter.has_feature("transactions") -%}
            {%- do adapter.commit() -%}
        {%- endif -%}
    {%- endif %}

    {% set select = snapshot_staging_table(strategy, sql, target_relation) %}

    {% call statement('build_snapshot_staging_relation') %}
        {{ create_table_as(False, temp_relation, select) }}
    {% endcall %}

    {% do return(temp_relation) %}
{% endmacro %}

{% macro duckdb__post_snapshot(staging_relation) %}
    {% do return(drop_relation(staging_relation)) %}
{% endmacro %}

{# DIVERGENCE from dbt-duckdb: the shared macro types the NULL as `nullif(x, x)`, which fails on a Quack
   server when the snapshot query reads a remote table ("Multiple streaming scans"). A CASE gives the same
   typed NULL.
   TODO: https://github.com/duckdb/duckdb-quack/issues/375 - drop this override once fixed. #}
{% macro duckdb__get_dbt_valid_to_current(strategy, columns) %}
  {% set dbt_valid_to_current = config.get('dbt_valid_to_current') or "null" %}
  coalesce(case when {{ strategy.updated_at }} = {{ strategy.updated_at }} then null else {{ strategy.updated_at }} end, {{dbt_valid_to_current}})
  as {{ columns.dbt_valid_to }}
{% endmacro %}
