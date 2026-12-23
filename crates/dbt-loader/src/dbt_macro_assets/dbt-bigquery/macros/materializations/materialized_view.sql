{% materialization materialized_view, adapter='bigquery' -%}

    {% do bigquery__validate_no_data_governance_tags_on_non_table(this.incorporate(type=this.MaterializedView), model) %}

    {% set relations = materialization_materialized_view_default() %}

    {% if config.get('grant_access_to') %}
      {% for grant_target_dict in config.get('grant_access_to') %}
        {% do adapter.grant_access_to(this, 'view', None, grant_target_dict) %}
      {% endfor %}
    {% endif %}

    {{ return(relations) }}

{%- endmaterialization %}
