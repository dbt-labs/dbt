{#-- DIVERGENCE: not in upstream dbt-spark; see the incremental materialization. --#}

{#-- `describe query` returns the same rows and type strings as `describe` on a table --#}
-- funcsign: (string) -> list[base_column]
{% macro spark__get_columns_in_query_describe(select_sql) %}
  {% call statement('describe_query', fetch_result=True) -%}
    describe query {{ select_sql }}
  {%- endcall %}
  {% set columns = [] %}
  {% for row in load_result('describe_query').table %}
    {% do columns.append(api.Column(row[0], row[1])) %}
  {% endfor %}
  {{ return(columns) }}
{% endmacro %}


{#-- Same as `default__process_schema_changes`, with the source columns taken from a query --#}
-- funcsign: (string, string, relation) -> list[base_column]
{% macro spark__process_schema_changes_from_query(on_schema_change, select_sql, target_relation) %}

  {% if on_schema_change == 'ignore' %}
    {{ return([]) }}
  {% endif %}

  {%- set source_columns = spark__get_columns_in_query_describe(select_sql) -%}
  {%- set target_columns = adapter.get_columns_in_relation(target_relation) -%}
  {%- set source_not_in_target = diff_columns(source_columns, target_columns) -%}
  {%- set target_not_in_source = diff_columns(target_columns, source_columns) -%}
  {%- set new_target_types = diff_column_data_types(source_columns, target_columns) -%}
  {%- set schema_changed = source_not_in_target != [] or target_not_in_source != [] or new_target_types != [] -%}

  {% set msg %}
    In {{ target_relation }}:
        Schema changed: {{ schema_changed }}
        Source columns not in target: {{ source_not_in_target }}
        Target columns not in source: {{ target_not_in_source }}
        New column types: {{ new_target_types }}
  {% endset %}
  {% do log(msg) %}

  {% if schema_changed %}
    {% if on_schema_change == 'fail' %}
      {% set fail_msg %}
          The source and target schemas on this incremental model are out of sync!
          They can be reconciled in several ways:
            - set the `on_schema_change` config to either append_new_columns or sync_all_columns, depending on your situation.
            - Re-run the incremental model with `full_refresh: True` to update the target schema.
            - update the schema manually and re-run the process.

          Additional troubleshooting context:
             Source columns not in target: {{ source_not_in_target }}
             Target columns not in source: {{ target_not_in_source }}
             New column types: {{ new_target_types }}
      {% endset %}
      {% do exceptions.raise_compiler_error(fail_msg) %}
    {% else %}
      {% do sync_column_schemas(on_schema_change, target_relation, {
        'schema_changed': schema_changed,
        'source_not_in_target': source_not_in_target,
        'target_not_in_source': target_not_in_source,
        'source_columns': source_columns,
        'target_columns': target_columns,
        'new_target_types': new_target_types
      }) %}
    {% endif %}
  {% endif %}

  {{ return(source_columns) }}

{% endmacro %}
