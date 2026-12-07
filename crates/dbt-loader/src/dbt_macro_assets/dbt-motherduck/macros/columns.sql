{% macro motherduck__alter_relation_add_remove_columns(relation, add_columns, remove_columns) %}

  {% if add_columns %}
    {% for column in add_columns %}
      {% set sql -%}
         alter {{ relation.type }} {{ relation }} add column
           {{ api.Relation.create(identifier=column.name) }} {{ column.data_type }}
      {%- endset -%}
      {% do adapter.execute(sql, auto_begin=True) %}
    {% endfor %}
  {% endif %}

  {% if remove_columns %}
    {% for column in remove_columns %}
      {% set sql -%}
        alter {{ relation.type }} {{ relation }} drop column
          {{ api.Relation.create(identifier=column.name) }}
      {%- endset -%}
      {% do adapter.execute(sql, auto_begin=True) %}
    {% endfor %}
  {% endif %}

{% endmacro %}

{% macro motherduck__get_empty_subquery_sql(select_sql, select_sql_header=none) %}
  {#- get_column_schema_from_query wraps this in DESCRIBE, which takes a single
      statement, so run the header on its own first. Its session settings stay
      on this thread's connection. -#}
  {%- if select_sql_header is not none and execute -%}
    {% do adapter.execute(select_sql_header, auto_begin=True) %}
  {%- endif -%}
    select * from (
        {{ select_sql }}
    ) as __dbt_sbq
    where false
    limit 0
{% endmacro %}
