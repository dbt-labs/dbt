{% macro alter_view(target_relation, changes) %}
  {{ log("Updating view via ALTER") }}
  {{ adapter.dispatch('alter_view', 'dbt')(target_relation, changes) }}
{% endmacro %}

{% macro databricks__alter_view(target_relation, changes) %}
  {% set tags = changes.get("tags") %}
  {% set tblproperties = changes.get("tblproperties") %}
  {% set query = changes.get("query") %}
  {% set column_comments = changes.get("column_comments") %}
  {% set column_tags = changes.get("column_tags") %}
  {% set post_alter_columns = none %}
  {% if tags %}
    {{ apply_tags(target_relation, tags.set_tags) }}
  {% endif %}
  {% if tblproperties %}
    {{ apply_tblproperties(target_relation, tblproperties.tblproperties) }}
  {% endif %}
  {% if query %}
    {{ alter_query(target_relation, query.query) }}
    {% if config.persist_column_docs() and model.columns %}
      {#-- ALTER VIEW AS <query> wipes all column comments, so reapply them here. --#}
      {#- DIVERGENCE BEGIN: Fusion reuses the columns fetched for comment replay to validate after replay and column tags. v1 validates in the materialization with a separate DESCRIBE. -#}
      {%- set post_alter_columns = adapter.get_columns_in_relation(target_relation) -%}
      {%- set columns_to_persist = adapter.get_persist_doc_columns(post_alter_columns, model.columns) -%}
      {%- set comments = {} -%}
      {%- for column_name, column in columns_to_persist.items() -%}
        {%- do comments.update({column_name: column['description']}) -%}
      {%- endfor -%}
      {{ alter_column_comments(target_relation, comments) }}
    {% endif %}
  {% elif column_comments %}
    {{ alter_column_comments(target_relation, column_comments.comments) }}
  {% endif %}
  {% if column_tags %}
    {{ apply_column_tags(target_relation, column_tags) }}
  {% endif %}
  {% if post_alter_columns is not none %}
    {#-- A warning promoted to an error must not interrupt comment replay. --#}
    {%- set column_names = post_alter_columns | map(attribute='name') | list -%}
    {%- do validate_doc_columns(target_relation, model.columns, column_names, case_insensitive=true) -%}
  {% endif %}
  {#- DIVERGENCE END #}
{% endmacro %}
