{#
  dbt changes the contract types to lowercase, but the types of the query keep the case of the
  struct fields. The types of the query can also contain `not null` for struct fields and array
  elements. Thus this macro removes both differences before dbt compares the types. It does not
  remove `not null` from a field name in backticks.
#}
-- funcsign: (base_column) -> struct {name: string, data_type: string, formatted: string}
{% macro databricks__format_column(column) -%}
  {% set parts = [] %}
  {% for part in (column.dtype | lower).split('`') %}
    {#- The parts with an even index are not in backticks. -#}
    {% do parts.append(part | replace(' not null', '') if loop.index0 % 2 == 0 else part) %}
  {% endfor %}
  {% set data_type = parts | join('`') %}
  {% set formatted = column.column.lower() ~ " " ~ data_type %}
  {{ return({'name': column.name, 'data_type': data_type, 'formatted': formatted}) }}
{%- endmacro -%}
