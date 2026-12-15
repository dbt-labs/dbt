{% materialization table_function, adapter='motherduck' %}
  {# Parameterized view via DuckDB table macro. Late binding means added columns need no recreate,
     and parameters can force filter pushdown. Remember parentheses when selecting from it. #}
  {%- set identifier = model['alias'] -%}
  {%- set target_relation = api.Relation.create(
      identifier=identifier,
      schema=schema,
      database=database,
      type='view') -%}
  {%- set backup_relation = none -%}

  {%- set parameters=config.get('meta', {}).get('parameters') -%}

  {{ run_hooks(pre_hooks, inside_transaction=False) }}

  {{ run_hooks(pre_hooks, inside_transaction=True) }}

  {% call statement('main') -%}
    create or replace function {{ target_relation.render() }}(
        {% if not parameters %}
        {% elif parameters is string or parameters is number %}
          {{ parameters if parameters }}
        {% else  %}
          {{ parameters|join(', ') }}
        {% endif %}
      ) as table (
        {{ sql }});
  {%- endcall %}

  {{ run_hooks(post_hooks, inside_transaction=True) }}

  {% do persist_docs(target_relation, model) %}

  {{ adapter.commit() }}

  {{ run_hooks(post_hooks, inside_transaction=False) }}

  {{ return({'relations': [target_relation]}) }}

{% endmaterialization %}
