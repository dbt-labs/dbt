{# The name of the MotherDuck Flight that runs a Python model. Names are unique per
   MotherDuck user. Override this macro when two models get the same name, for example
   two targets with the same database and schema. #}
{% macro motherduck__flight_name(parsed_model) -%}
  {%- set parts = ['dbt'] -%}
  {%- for key in ['package_name', 'database', 'schema'] -%}
    {%- if parsed_model.get(key) -%}
      {%- do parts.append(parsed_model.get(key)) -%}
    {%- endif -%}
  {%- endfor -%}
  {%- do parts.append(parsed_model.get('alias') or parsed_model.get('name')) -%}
  {{ return(parts | join('-')) }}
{%- endmacro %}
