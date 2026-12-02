{#-- DIVERGENCE: Fusion-only Amazon Athena catalog (catalogs.yml `type: athena`).
     Athena cannot rename a view, so replace it in place with the shared
     create_or_replace_view(), as dbt-snowflake and dbt-bigquery do. Every other
     relation uses the default view materialization unchanged. --#}
{% materialization view, adapter='duckdb' %}
  {%- if duckdb__is_athena_relation(this) -%}
    {{ return(create_or_replace_view()) }}
  {%- endif -%}
  {{ return(materialization_view_default()) }}
{% endmaterialization %}
