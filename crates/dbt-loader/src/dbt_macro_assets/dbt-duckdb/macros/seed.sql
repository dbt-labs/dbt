
{% macro duckdb__get_binding_char() %}
  {{ return(adapter.get_binding_char()) }}
{% endmacro %}

{% macro duckdb__get_batch_size() %}
  {{ return(10000) }}
{% endmacro %}

{# DIVERGENCE BEGIN - pipes in the all_varchar config for duckdb

   `all_varchar` and `column_types` are allowed together rather than erroring.
   `column_types` wins for the columns it names; `all_varchar` types every
   other column VARCHAR. This lets users start from all-VARCHAR and pick out
   the few columns that need a real type. #}
{% macro duckdb__create_csv_table(model, agate_table) %}
  {%- set column_override = model['config'].get('column_types', {}) -%}
  {%- set quote_seed_column = model['config'].get('quote_columns', None) -%}
  {%- set all_varchar = model['config'].get('all_varchar', false) -%}

  {% set sql %}
    create table {{ this.render() }} (
        {%- for col_name in agate_table.column_names -%}
            {%- set inferred_type = 'VARCHAR' if all_varchar else adapter.convert_type(agate_table, loop.index0) -%}
            {%- set type = column_override.get(col_name, inferred_type) -%}
            {%- set column_name = (col_name | string) -%}
            {{ adapter.quote_seed_column(column_name, quote_seed_column) }} {{ type }} {%- if not loop.last -%}, {%- endif -%}
        {%- endfor -%}
    )
    {#-- DIVERGENCE: Fusion-only Amazon Athena catalog: CREATE TABLE needs its table
         properties. --#}
    {% if duckdb__is_athena_relation(this) %}{{ duckdb__athena_table_properties(this) }}{% endif %}
  {% endset %}

  {% call statement('_') -%}
    {{ sql }}
  {%- endcall %}

  {{ return(sql) }}
{% endmacro %}
{# DIVERGENCE END #}

{# DIVERGENCE BEGIN: Fusion-only Amazon Athena catalog (catalogs.yml `type: athena`). #}

{#-- dbt's default reset truncates the table. Athena refuses TRUNCATE and DELETE on Hive
     tables ("DELETE is not supported for Glue tables"), so drop the table and create it
     again, for both table types. --#}
{% macro duckdb__reset_csv_table(model, full_refresh, old_relation, agate_table) %}
  {% if duckdb__is_athena_relation(old_relation) %}
    {{ adapter.drop_relation(old_relation) }}
    {{ return(create_csv_table(model, agate_table)) }}
  {% endif %}
  {{ return(default__reset_csv_table(model, full_refresh, old_relation, agate_table)) }}
{% endmacro %}

{#-- Rows per INSERT for an Amazon Athena seed. Athena rejects a query longer than
     262144 bytes, and the extension sends bind values inline, so size each batch
     from the widest row: four bytes per character (a UTF-8 code point takes at most
     four, an escaped quote two) plus room for the separators, under a 200000-byte
     budget. A row too wide on its own still
     goes alone, and Athena reports it. --#}
{% macro duckdb__athena_seed_batch_size(agate_table) %}
  {%- set widths = [1] -%}
  {%- for row in agate_table.rows -%}
    {%- set ns = namespace(width=0) -%}
    {%- for value in row -%}
      {%- set ns.width = ns.width + ((value | string) | length) * 4 + 8 -%}
    {%- endfor -%}
    {%- do widths.append(ns.width) -%}
  {%- endfor -%}
  {{ return([1, [get_batch_size(), (200000 // (widths | max)) | int] | min] | max) }}
{% endmacro %}
{# DIVERGENCE END #}

{% macro duckdb__load_csv_rows(model, agate_table) %}
    {#-- DIVERGENCE: Fusion-only Amazon Athena catalog. Athena accepts a write that reads
         only its own tables, so COPY and Arrow ingest are refused; batched
         INSERT ... VALUES is accepted. --#}
    {% set is_athena = duckdb__is_athena_relation(this) %}
    {% if config.get('fast', true) and not is_athena %}
        {% set seed_file_path = adapter.get_seed_file_path(model) %}
        {% set delimiter = config.get('delimiter', ',') %}
        {# DIVERGENCE BEGIN: Remote or sandboxed (e.g. MotherDuck with `saas_mode`)
	    DuckDb instances cannot read local files with `COPY`. So, Fusion
	    appends the seed's already-parsed rows over the connection
	    (Arrow bulk ingest) #}
        {% if dbt_version.startswith('2.') %}
            {% do adapter.load_dataframe(
                model['database'],
                model['schema'],
                model['alias'],
                seed_file_path,
                agate_table,
                config.get('column_types', {}),
                delimiter,
            ) %}
            {{ return('-- ' ~ (agate_table.rows | length) ~ ' rows appended to ' ~ this.render() ~ ' via Arrow bulk ingest') }}
        {% endif %}
        {# DIVERGENCE END #}
        {% set sql %}
          COPY {{ this.render() }} FROM '{{ seed_file_path }}' (FORMAT CSV, HEADER TRUE, DELIMITER '{{ delimiter }}')
        {% endset %}
        {% do adapter.add_query(sql, abridge_sql_log=True) %}
        {{ return(sql) }}
    {% endif %}

    {% set batch_size = duckdb__athena_seed_batch_size(agate_table) if is_athena else get_batch_size() %}
    {% set agate_table = adapter.convert_datetimes_to_strs(agate_table) %}
    {% set cols_sql = get_seed_column_quoted_csv(model, agate_table.column_names) %}
    {% set bindings = [] %}

    {% set statements = [] %}

    {% for chunk in agate_table.rows | batch(batch_size) %}
        {% set bindings = [] %}

        {% for row in chunk %}
            {% do bindings.extend(row) %}
        {% endfor %}

        {% set sql %}
            insert into {{ this.render() }} ({{ cols_sql }}) values
            {% for row in chunk -%}
                ({%- for column in agate_table.column_names -%}
                    {{ get_binding_char() }}
                    {%- if not loop.last%},{%- endif %}
                {%- endfor -%})
                {%- if not loop.last%},{%- endif %}
            {%- endfor %}
        {% endset %}

        {% do adapter.add_query(sql, bindings=bindings, abridge_sql_log=True) %}

        {% if loop.index0 == 0 %}
            {% do statements.append(sql) %}
        {% endif %}
    {% endfor %}

    {# Return SQL so we can render it out into the compiled files #}
    {{ return(statements[0]) }}
{% endmacro %}
