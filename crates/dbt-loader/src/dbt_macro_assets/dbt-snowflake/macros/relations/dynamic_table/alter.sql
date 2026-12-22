-- funcsign: (relation, snowflake_node_config, relation, string) -> string
{% macro snowflake__get_alter_dynamic_table_as_sql(
    existing_relation,
    configuration_changes,
    target_relation,
    sql
) -%}
    {{- log('Applying ALTER to: ' ~ existing_relation) -}}

    {% if configuration_changes.requires_full_refresh %}
        {{- get_replace_sql(existing_relation, target_relation, sql) -}}

    {% else %}

        {%- set scheduler = configuration_changes.scheduler -%}
        {{- snowflake__get_target_lag_warehouse_alter_sql('dynamic', existing_relation, configuration_changes, scheduler) -}}
        {%- set has_prior_set_changes = snowflake__target_lag_warehouse_alter_active(configuration_changes, scheduler) -%}

        {%- set immutable_where = configuration_changes.immutable_where -%}
        {%- if immutable_where and immutable_where.context -%}{{- log('Applying UPDATE IMMUTABLE WHERE to: ' ~ existing_relation) -}}{%- endif -%}
        {%- set cluster_by = configuration_changes.cluster_by -%}
        {%- if cluster_by and cluster_by.context -%}{{- log('Applying UPDATE CLUSTER BY to: ' ~ existing_relation) -}}{%- endif -%}

        {#- Handle setting or unsetting immutable_where -#}
        {% if immutable_where %}
        {% if has_prior_set_changes %};{% endif %}
        {% if immutable_where.context %}
        alter dynamic table {{ existing_relation }} set {{ snowflake__dynamic_table_frozen_where_keyword() }} ({{ immutable_where.context }})
        {% else %}
        alter dynamic table {{ existing_relation }} unset {{ snowflake__dynamic_table_frozen_where_keyword() }}
        {% endif %}
        {% endif %}

        {#- Track if we've had any previous ALTER statements for semicolon placement -#}
        {%- set has_prior_statements = has_prior_set_changes or immutable_where -%}

        {#- Handle CLUSTER BY changes (add/modify) -#}
        {% if cluster_by and cluster_by.context %}
        {% if has_prior_statements %};{% endif %}
        alter dynamic table {{ existing_relation }} cluster by ({{ cluster_by.context }})
        {% endif %}

        {#- Handle DROP CLUSTERING KEY when cluster_by is removed -#}
        {% if cluster_by and not cluster_by.context %}
        {%- if cluster_by -%}{{- log('Applying DROP CLUSTERING KEY to: ' ~ existing_relation) -}}{%- endif -%}
        {% if has_prior_statements %};{% endif %}
        alter dynamic table {{ existing_relation }} drop clustering key
        {% endif %}

        {%- set has_prior_statements = has_prior_statements or cluster_by -%}

        {#- Handle EXECUTE AS USER changes. Both only change while execute_as_user is configured; an
            unset config leaves the dynamic table's user alone. SET EXECUTE AS USER without USE
            SECONDARY ROLES clears the roles, so a SET always re-declares the whole desired clause,
            which also gives a roles-only change the user name it needs. -#}
        {%- set execute_as_user = configuration_changes.execute_as_user -%}
        {%- set use_secondary_roles = configuration_changes.use_secondary_roles -%}
        {% if execute_as_user or use_secondary_roles %}
        {%- set dynamic_table = target_relation.from_config(config.model) -%}
        {{- log('Applying UPDATE EXECUTE AS USER to: ' ~ existing_relation) -}}
        {% if has_prior_statements %};{% endif %}
        alter dynamic table {{ existing_relation }} set execute as user {{ dynamic_table.execute_as_user }}{% if dynamic_table.use_secondary_roles is not none %} use secondary roles {{ dynamic_table.use_secondary_roles }}{% endif %}
        {% endif %}

        {%- set has_prior_statements = has_prior_statements or execute_as_user or use_secondary_roles -%}

        {#- Handle ROW_TIMESTAMP. The changeset only ever carries a move to TRUE: disabling it
            permanently deletes the stored timestamps, so dbt never does. -#}
        {%- set row_timestamp = configuration_changes.row_timestamp -%}
        {% if row_timestamp %}
        {{- log('Applying UPDATE ROW_TIMESTAMP to: ' ~ existing_relation) -}}
        {% if has_prior_statements %};{% endif %}
        alter dynamic table {{ existing_relation }} set row_timestamp = true
        {% endif %}

    {%- endif -%}

{%- endmacro %}
