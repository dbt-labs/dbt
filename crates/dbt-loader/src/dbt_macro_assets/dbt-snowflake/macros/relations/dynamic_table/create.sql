-- funcsign: (relation, string) -> string
{% macro snowflake__get_create_dynamic_table_as_sql(relation, sql) -%}

    {%- set catalog_relation = adapter.build_catalog_relation(config.model) -%}
    {%- set dynamic_table = relation.from_config(config.model) -%}

    {%- if catalog_relation.catalog_type == 'INFO_SCHEMA' -%}
        {{ snowflake__create_dynamic_table_info_schema_sql(dynamic_table, relation, compiled_code) }}
    {%- elif catalog_relation.catalog_type == 'BUILT_IN' -%}
        {{ snowflake__create_dynamic_table_built_in_sql(dynamic_table, relation, compiled_code) }}
    {%- else -%}
        {% do exceptions.raise_compiler_error('Unexpected model config for: ' ~ relation) %}
    {%- endif -%}

{%- endmacro %}


{% macro snowflake__create_dynamic_table_info_schema_sql(dynamic_table, relation, sql) -%}
{#-
    Produce DDL that creates an info schema dynamic table

    Implements CREATE DYNAMIC TABLE:
    https://docs.snowflake.com/en/sql-reference/sql/create-dynamic-table#syntax

    Args:
    - dynamic_table: SnowflakeDynamicTableConfig - contains all of the configuration for the dynamic table
    - relation: Union[SnowflakeRelation, str]
        - SnowflakeRelation - required for relation.render()
        - str - is already the rendered relation name
    - sql: str - the code defining the model
    Returns:
        A valid DDL statement which will result in a new dynamic info schema table.
-#}

    {#- Determine transient: explicit config takes precedence, otherwise use behavior flag default -#}
    {%- if dynamic_table.transient is not none -%}
        {%- set is_transient = dynamic_table.transient -%}
    {%- elif adapter.behavior.snowflake_default_transient_dynamic_tables.no_warn -%}
        {%- set is_transient = true -%}
    {%- else -%}
        {%- set is_transient = false -%}
    {%- endif -%}
    {%- set transient_keyword = 'transient ' if is_transient else '' -%}
    {%- set custom_incremental = snowflake__dynamic_table_is_custom_incremental() -%}
    {%- if custom_incremental -%}
        {%- set columns = snowflake__custom_incremental_discover_columns(relation, sql) -%}
    {%- endif -%}
    create {{ transient_keyword }}dynamic table {{ relation }}{% if custom_incremental %} {{ snowflake__list_columns(columns) }}{% endif %}
        {% if dynamic_table.target_lag is not none %}target_lag = '{{ dynamic_table.target_lag }}'{% endif %}
        warehouse = {{ dynamic_table.snowflake_warehouse }}
        {{ optional('initialization_warehouse', dynamic_table.snowflake_initialization_warehouse) }}
        {{ optional('refresh_mode', dynamic_table.refresh_mode) }}
        {{ optional('initialize', dynamic_table.initialize) }}
        {% if dynamic_table.scheduler is not none %}
        scheduler = '{{ dynamic_table.scheduler }}'
        {% elif dynamic_table.target_lag is none %}
        scheduler = 'DISABLE'
        {% endif %}
        {{ optional('with row access policy', dynamic_table.row_access_policy, equals_char='') }}
        {{ optional('with tag', dynamic_table.table_tag, quote_char='(', equals_char='') }}
        {{ optional('cluster by', dynamic_table.cluster_by, quote_char='(', equals_char='') }}
        {{ optional(snowflake__dynamic_table_frozen_where_keyword(), dynamic_table.immutable_where, quote_char='(', equals_char='') }}
        {{ snowflake__dynamic_table_backfill_from_sql(dynamic_table) }}
        {{ snowflake__dynamic_table_execute_as_user_and_row_timestamp_sql(dynamic_table) }}
        {%- if custom_incremental %}
    {{ snowflake__custom_incremental_refresh_using_sql(sql, columns) }}
        {%- else %}
    as (
        {{ sql }}
    )
        {%- endif %}

{%- endmacro %}


{% macro snowflake__create_dynamic_table_built_in_sql(dynamic_table, relation, sql) -%}
{#-
    Produce DDL that creates a dynamic iceberg table

    Implements CREATE DYNAMIC ICEBERG TABLE (Snowflake as the Iceberg catalog):
    https://docs.snowflake.com/en/sql-reference/sql/create-dynamic-table#create-dynamic-iceberg-table

    Args:
    - dynamic_table: SnowflakeDynamicTableConfig - contains all of the configuration for the dynamic table
    - relation: Union[SnowflakeRelation, str]
        - SnowflakeRelation - required for relation.render()
        - str - is already the rendered relation name
    - sql: str - the code defining the model
    Returns:
        A valid DDL statement which will result in a new dynamic iceberg table.
-#}

{%- set catalog_relation = adapter.build_catalog_relation(config.model) -%}

    create dynamic iceberg table {{ relation }}
        {% if dynamic_table.target_lag is not none %}target_lag = '{{ dynamic_table.target_lag }}'{% endif %}
        warehouse = {{ dynamic_table.snowflake_warehouse }}
        {{ optional('initialization_warehouse', dynamic_table.snowflake_initialization_warehouse) }}
        {{ optional('external_volume', catalog_relation.external_volume, "'") }}
        catalog = 'SNOWFLAKE'  -- required, and always SNOWFLAKE for built-in Iceberg tables
        {{ optional('base_location', catalog_relation.base_location, "'") }}
        {{ optional('iceberg_version', catalog_relation.iceberg_version) }}
        {{ optional('refresh_mode', dynamic_table.refresh_mode) }}
        {{ optional('initialize', dynamic_table.initialize) }}
        {% if dynamic_table.scheduler is not none %}
        scheduler = '{{ dynamic_table.scheduler }}'
        {% elif dynamic_table.target_lag is none %}
        scheduler = 'DISABLE'
        {% endif %}
        {{ optional('row_access_policy', dynamic_table.row_access_policy) }}
        {{ optional('table_tag', dynamic_table.table_tag) }}
        {{ optional('cluster by', dynamic_table.cluster_by, quote_char='(', equals_char='') }}
        {{ optional('immutable where', dynamic_table.immutable_where, quote_char='(', equals_char='') }}
        {{ snowflake__dynamic_table_execute_as_user_sql(dynamic_table) }}
    as (
        {{ sql }}
    )

{%- endmacro %}


{% macro snowflake__dynamic_table_execute_as_user_and_row_timestamp_sql(dynamic_table) -%}
{#-
    Produce the EXECUTE AS USER and ROW_TIMESTAMP clauses of CREATE [OR REPLACE] DYNAMIC TABLE, in
    the order the reference lists them. Each is emitted only when configured.

    - use_secondary_roles is only valid inside EXECUTE AS USER; the config is rejected without
      execute_as_user.
    - row_timestamp = false is emitted here too: a new table has no stored timestamps to lose,
      and the explicit FALSE overrides an inherited ROW_TIMESTAMP_DEFAULT.

    Args:
    - dynamic_table: SnowflakeDynamicTableConfig - contains all of the configuration for the dynamic table
    Returns:
        The clauses, or an empty string when none of them is configured.
-#}
    {{- snowflake__dynamic_table_execute_as_user_sql(dynamic_table) }}
    {%- if dynamic_table.row_timestamp is not none %}
        row_timestamp = {{ 'true' if dynamic_table.row_timestamp else 'false' }}
    {%- endif %}
{%- endmacro %}


{% macro snowflake__dynamic_table_frozen_where_keyword() -%}
{#-
    The keyword of the frozen-region clause. `frozen_where` is Snowflake's newer name for
    `immutable_where` and sets the same property, so the clause takes the name of the config the
    model sets. Dynamic Iceberg tables keep IMMUTABLE WHERE, the keyword dbt has always sent them.
-#}
    {%- if config.get('frozen_where') and adapter.build_catalog_relation(config.model).catalog_type != 'BUILT_IN' -%}
        {{- return('frozen where') -}}
    {%- endif -%}
    {{- return('immutable where') -}}
{%- endmacro %}


{% macro snowflake__dynamic_table_backfill_from_sql(dynamic_table) -%}
{#-
    Produce the BACKFILL FROM clause, or an empty string when backfill_from is unset. The table
    name arrives fully qualified against the model's database and schema.

    Snowflake cannot change the backfill source of an existing dynamic table, not even with CREATE
    OR ALTER, so the dynamic table config treats a changed source as requiring a full refresh
    (CREATE OR REPLACE), and CREATE OR ALTER restates an unchanged one. Dynamic Iceberg tables
    have no BACKFILL FROM; the materialization rejects the config for them.
-#}
    {%- if dynamic_table.backfill_from is not none %}
        backfill from {{ dynamic_table.backfill_from }}
    {%- endif %}
{%- endmacro %}


{% macro snowflake__dynamic_table_execute_as_user_sql(dynamic_table) -%}
{#-
    Produce the EXECUTE AS USER clause, with USE SECONDARY ROLES when configured, or an empty
    string when execute_as_user is unset. CREATE, CREATE OR REPLACE and CREATE OR ALTER all take
    it, for both dynamic tables and dynamic Iceberg tables (which have no ROW_TIMESTAMP; the
    materialization rejects `row_timestamp: true` for them).
-#}
    {%- if dynamic_table.execute_as_user is not none %}
        execute as user {{ dynamic_table.execute_as_user }}{% if dynamic_table.use_secondary_roles is not none %} use secondary roles {{ dynamic_table.use_secondary_roles }}{% endif %}
    {%- endif %}
{%- endmacro %}

