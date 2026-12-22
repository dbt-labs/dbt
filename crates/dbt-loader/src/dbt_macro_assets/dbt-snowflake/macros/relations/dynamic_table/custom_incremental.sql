{#-
    Custom incremental dynamic tables (CI DT): a dynamic table whose refresh is one DML statement
    against SELF, `create dynamic table X (<columns>) ... refresh using (<dml>)`.
    https://docs.snowflake.com/en/user-guide/dynamic-tables/custom-incrementalization

    A model opts in with `refresh_mode='CUSTOM_INCREMENTAL'` and configures the DML in
    `snowflake.refresh_using` (`strategy`, `unique_key`, ...). The model's SELECT reads its change
    source with `{{ changes(...) }}`.
-#}

-- funcsign: () -> bool
{% macro snowflake__dynamic_table_is_custom_incremental() -%}
    {{ return((config.get('refresh_mode') or '') | upper == 'CUSTOM_INCREMENTAL') }}
{%- endmacro %}


-- funcsign: () -> optional[dict[string, any]]
{% macro snowflake__custom_incremental_refresh_using() -%}
    {{ return((config.get('snowflake') or {}).get('refresh_using')) }}
{%- endmacro %}


-- funcsign: () -> dict[string, any]
{% macro snowflake__custom_incremental_settings() -%}
{#- The settings in `snowflake.refresh_using`. `unique_key` and the merge column lists fall back to
    the model's top-level configs; `strategy` and `delete_condition` are only read from the block.
    The two column lists fall back as a pair, so a block setting one never meets the other from
    the model's top level. A single column name becomes a one-element list. -#}
    {%- set block = snowflake__custom_incremental_refresh_using() or {} -%}
    {%- set columns_from = block if (block.get('merge_update_columns') or block.get('merge_exclude_columns')) else config -%}
    {%- set merge_update_columns = columns_from.get('merge_update_columns') -%}
    {%- set merge_exclude_columns = columns_from.get('merge_exclude_columns') -%}
    {{ return({
        'strategy': (block.get('strategy') or '') | lower,
        'unique_key': block.get('unique_key') or config.get('unique_key'),
        'merge_update_columns': [merge_update_columns] if merge_update_columns is string else merge_update_columns,
        'merge_exclude_columns': [merge_exclude_columns] if merge_exclude_columns is string else merge_exclude_columns,
        'delete_condition': block.get('delete_condition'),
    }) }}
{%- endmacro %}


-- funcsign: () -> list[string]
{% macro snowflake__custom_incremental_strategies() -%}
    {#- Each strategy has a `snowflake__validate_custom_incremental_<strategy>_config` check and a
        branch in `snowflake__custom_incremental_refresh_using_sql`. -#}
    {{ return(['merge', 'append']) }}
{%- endmacro %}


-- funcsign: () -> string
{% macro snowflake__validate_custom_incremental_config() -%}
    {%- set settings = snowflake__custom_incremental_settings() -%}
    {%- set strategy = settings.strategy -%}
    {%- set strategies = snowflake__custom_incremental_strategies() -%}

    {%- if not snowflake__dynamic_table_is_custom_incremental() -%}
        {% do exceptions.raise_compiler_error(
            "Dynamic table `" ~ this ~ "` sets `snowflake.refresh_using`, which only applies with refresh_mode='CUSTOM_INCREMENTAL'. Set refresh_mode='CUSTOM_INCREMENTAL', or set `snowflake: {}` on this model to drop a block inherited from a folder."
        ) %}
    {%- elif snowflake__custom_incremental_refresh_using() is none -%}
        {% do exceptions.raise_compiler_error(
            "Dynamic table `" ~ this ~ "` has refresh_mode='CUSTOM_INCREMENTAL' but no `snowflake.refresh_using` config, e.g. snowflake={'refresh_using': {'strategy': 'merge', 'unique_key': 'id'}}."
        ) %}
    {%- elif not strategy -%}
        {% do exceptions.raise_compiler_error(
            "Dynamic table `" ~ this ~ "` has refresh_mode='CUSTOM_INCREMENTAL' but no `snowflake.refresh_using.strategy`. Supported strategies: '" ~ strategies | join("', '") ~ "'."
        ) %}
    {%- elif strategy not in strategies -%}
        {% do exceptions.raise_compiler_error(
            "Dynamic table `" ~ this ~ "` has refresh_mode='CUSTOM_INCREMENTAL' with unsupported `snowflake.refresh_using.strategy` '" ~ strategy ~ "'. Supported strategies: '" ~ strategies | join("', '") ~ "'."
        ) %}
    {%- endif -%}

    {%- if adapter.build_catalog_relation(config.model).catalog_type == 'BUILT_IN' -%}
        {% do exceptions.raise_compiler_error(
            "Dynamic table `" ~ this ~ "` has refresh_mode='CUSTOM_INCREMENTAL', which Snowflake does not support for dynamic Iceberg tables."
        ) %}
    {%- endif -%}

    {%- for key in ['immutable_where', 'frozen_where'] if config.get(key) -%}
        {% do exceptions.raise_compiler_error(
            "Dynamic table `" ~ this ~ "` sets `" ~ key ~ "`, which Snowflake does not support on a custom incremental dynamic table (REFRESH USING)."
        ) %}
    {%- endfor -%}

    {%- if strategy == 'merge' -%}
        {% do snowflake__validate_custom_incremental_merge_config(settings) %}
    {%- elif strategy == 'append' -%}
        {% do snowflake__validate_custom_incremental_append_config(settings) %}
    {%- endif -%}
{%- endmacro %}


-- funcsign: (dict[string, any]) -> string
{% macro snowflake__validate_custom_incremental_merge_config(settings) -%}
    {%- if not settings.unique_key -%}
        {% do exceptions.raise_compiler_error(
            "Dynamic table `" ~ this ~ "`: strategy 'merge' in `snowflake.refresh_using` requires `snowflake.refresh_using.unique_key` (or a model-level `unique_key`)."
        ) %}
    {%- endif -%}

    {%- set delete_condition = settings.delete_condition -%}
    {%- if delete_condition and 'dbt_internal_dest' in delete_condition | lower -%}
        {% do exceptions.raise_compiler_error(
            "Dynamic table `" ~ this ~ "`: with strategy 'merge', `snowflake.refresh_using.delete_condition` is tested against the incoming row, so it must reference DBT_INTERNAL_SOURCE, not DBT_INTERNAL_DEST."
        ) %}
    {%- endif -%}
{%- endmacro %}


-- funcsign: (dict[string, any]) -> string
{% macro snowflake__validate_custom_incremental_append_config(settings) -%}
    {#- `unique_key`, `merge_update_columns` and `merge_exclude_columns` are ignored, as for an
        incremental append. -#}
    {%- if settings.delete_condition -%}
        {% do exceptions.raise_compiler_error(
            "Dynamic table `" ~ this ~ "` sets `snowflake.refresh_using.delete_condition`, which strategy 'append' does not support: an append has no delete step."
        ) %}
    {%- endif -%}
{%- endmacro %}


-- funcsign: (relation, string) -> list[base_column]
{% macro snowflake__custom_incremental_discover_columns(relation, sql) -%}
{#-
    Learn the model's output columns, which a CI DT must declare because Snowflake cannot infer
    them from DML. Outside a refresh, Snowflake documents CHANGES with a start point (AT / BEFORE),
    so the clauses `changes()` emitted start now here: `at(offset => 0)` returns no rows but the
    same columns. CHANGES written by hand in another form runs unbounded, which a Snowflake beta
    build accepted in a plain SELECT (zero rows). Hand-written text identical to `changes()`'s
    output gets the start point too, so one followed by its own AT / BEFORE fails here; a refresh
    body rejects AT / BEFORE anyway.
-#}
    {%- set default_clause = snowflake__changes_clause('DEFAULT') -%}
    {%- set append_only_clause = snowflake__changes_clause('APPEND_ONLY') -%}
    {%- set discovery_sql = sql
        | replace(default_clause, default_clause ~ ' at(offset => 0)')
        | replace(append_only_clause, append_only_clause ~ ' at(offset => 0)') -%}

    {#- Not `get_column_schema_from_query` for now: on Snowflake its types aren't exact yet (VARCHAR
        lengths, TIMESTAMP_LTZ/TZ and VARIANT/ARRAY/OBJECT are lost), and a CI DT stores these
        types in its DDL. Switch to it once it returns exact Snowflake types. -#}
    {%- set tmp_relation = make_temp_relation(relation).incorporate(type='table') -%}
    {% call statement('custom_incremental_discovery') -%}
        {{ create_table_as(True, tmp_relation, 'select * from (\n' ~ discovery_sql ~ '\n) limit 0') }}
    {%- endcall %}
    {%- set columns = adapter.get_columns_in_relation(tmp_relation) -%}
    {% do adapter.drop_relation(tmp_relation) %}

    {%- for column in columns -%}
        {%- if column.name | upper in ['METADATA$ACTION', 'METADATA$ISUPDATE', 'METADATA$ROW_ID'] -%}
            {% do exceptions.raise_compiler_error(
                "Dynamic table `" ~ relation ~ "` outputs a column named " ~ column.name ~ ", which a custom incremental dynamic table cannot store. Alias it in the model's SELECT."
            ) %}
        {%- endif -%}
    {%- endfor -%}

    {{ return(columns) }}
{%- endmacro %}


-- funcsign: (string, list[base_column]) -> string
{% macro snowflake__custom_incremental_refresh_using_sql(sql, columns) -%}
    {%- set settings = snowflake__custom_incremental_settings() -%}
    {%- set strategy = settings.strategy -%}
    {%- if strategy == 'merge' -%}
        {%- set dml = snowflake__custom_incremental_merge_sql(sql, columns, settings) -%}
    {%- elif strategy == 'append' -%}
        {%- set dml = snowflake__custom_incremental_append_sql(sql, columns) -%}
    {%- else -%}
        {% do exceptions.raise_compiler_error("Unexpected custom incremental strategy '" ~ strategy ~ "' for " ~ this) %}
    {%- endif -%}
refresh using (
{{ dml }}
    )
{%- endmacro %}


-- funcsign: (string, list[base_column], dict[string, any]) -> string
{% macro snowflake__custom_incremental_merge_sql(sql, columns, settings) -%}
{#-
    The model SQL is wrapped in a subquery: a CI DT body cannot start with WITH (a syntax error),
    while a WITH inside the USING subquery is accepted. With every column excluded from the update,
    a matched row is left as it is. `settings` is `snowflake__custom_incremental_settings()`.
-#}
    {%- set unique_key = settings.unique_key -%}
    {%- set unique_keys = [unique_key] if unique_key is string else unique_key -%}
    {%- set delete_condition = settings.delete_condition -%}
    {%- set column_names = columns | map(attribute='quoted') | list -%}
    {%- set update_columns = get_merge_update_columns(settings.merge_update_columns, settings.merge_exclude_columns, columns) -%}
merge into SELF as DBT_INTERNAL_DEST
using (
{{ sql }}
) as DBT_INTERNAL_SOURCE
on {% for key in unique_keys %}DBT_INTERNAL_DEST.{{ key }} = DBT_INTERNAL_SOURCE.{{ key }}{% if not loop.last %} and {% endif %}{% endfor %}
{%- if delete_condition %}
when matched and coalesce({{ delete_condition }}, false) then delete
{%- endif %}
{%- if update_columns %}
when matched then update set {% for name in update_columns %}{{ name }} = DBT_INTERNAL_SOURCE.{{ name }}{% if not loop.last %}, {% endif %}{% endfor %}
{%- endif %}
when not matched{% if delete_condition %} and not coalesce({{ delete_condition }}, false){% endif %} then insert ({{ column_names | join(', ') }}) values ({% for name in column_names %}DBT_INTERNAL_SOURCE.{{ name }}{% if not loop.last %}, {% endif %}{% endfor %})
{%- endmacro %}


-- funcsign: (string, list[base_column]) -> string
{% macro snowflake__custom_incremental_append_sql(sql, columns) -%}
{#-
    The insert takes its columns from the discovered list, which comes from the same SQL, so the
    model's SELECT maps onto them in order. The SQL follows the column list directly: unlike a
    body starting with WITH, an insert can carry a WITH inside it.
-#}
    {%- set column_list = columns | map(attribute='quoted') | join(', ') -%}
insert into SELF ({{ column_list }})
{{ sql }}
{%- endmacro %}
