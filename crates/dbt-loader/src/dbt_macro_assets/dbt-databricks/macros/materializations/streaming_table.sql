{% materialization streaming_table, adapter='databricks' %}
  {% set existing_relation = load_cached_relation(this) %}
  {% set target_relation = this.incorporate(type=this.StreamingTable) %}

  {{ run_hooks(pre_hooks, inside_transaction=False) }}

{% set build_sql = streaming_table_get_build_sql(existing_relation, target_relation) %}

    {% if build_sql == '' %}
        {{ execute_no_op(target_relation) }}
    {% else %}
        {{ streaming_table_execute_build_sql(build_sql, existing_relation, target_relation, post_hooks) }}
    {% endif %}

    {{ run_hooks(post_hooks, inside_transaction=False) }}

    {{ return({'relations': [target_relation]}) }}

{% endmaterialization %}


{% macro streaming_table_get_build_sql(existing_relation, target_relation) %}
    {% set sql = adapter.clean_sql(sql) %}

    {% set full_refresh_mode = should_full_refresh() %}

    -- determine the scenario we're in: create, full_refresh, alter, refresh data
    {% if existing_relation is none or full_refresh_mode or not existing_relation.is_streaming_table %}
        {% if existing_relation is none %}
            {% set build_sql = get_create_streaming_table_as_sql(target_relation, sql) %}
        {% else %}
            {% set build_sql = get_replace_sql(existing_relation, target_relation, sql) %}
        {% endif %}
        {% set build_sql = [build_sql] if build_sql is string else build_sql | list %}
        {# DIVERGENCE BEGIN: Normalize table tags as in ALTER while retaining explicit null keys from raw config. -#}
        {% set tags = dict(config.get('databricks_tags') or {}) %}
        {% do tags.update(adapter.get_config_from_model(config.model)["tags"].set_tags) %}
        {# DIVERGENCE END -#}
        {% set column_tags = adapter.get_column_tags_from_model(config.model) %}
        {% do build_sql.extend(get_set_tag_statements(target_relation, tags, column_tags)) %}
    {% else %}

        -- get config options
        {% set on_configuration_change = config.get('on_configuration_change') %}
        {% set configuration_changes = get_configuration_changes(existing_relation) %}
        {# Skip manual REFRESH on no-op re-runs for auto-refreshed modes. #}
        {% if configuration_changes is none %}
            {#- DIVERGENCE: Fusion exposes the refresh component directly. In v1 it lives under .config. -#}
            {%- set refresh = adapter.get_config_from_model(config.model)["refresh"] -%}
            {%- if refresh.auto_refreshed -%}
                {% set build_sql = '' %}
            {%- else -%}
                {{ log("REFRESHING STREAMING TABLE: " ~ target_relation) }}
                {% set build_sql = refresh_streaming_table(target_relation, sql) %}
            {%- endif -%}

        {% elif on_configuration_change == 'apply' %}
            {% set build_sql = get_alter_streaming_table_as_sql(target_relation, configuration_changes, sql, existing_relation, None, None) %}
        {% elif on_configuration_change == 'continue' %}
            {% set build_sql = "" %}
            {{ exceptions.warn("Configuration changes were identified and `on_configuration_change` was set to `continue` for `" ~ target_relation ~ "`") }}
        {% elif on_configuration_change == 'fail' %}
            {{ exceptions.raise_fail_fast_error("Configuration changes were identified and `on_configuration_change` was set to `fail` for `" ~ target_relation ~ "`") }}

        {% else %}
            -- this only happens if the user provides a value other than `apply`, 'skip', 'fail'
            {{ exceptions.raise_compiler_error("Unexpected configuration scenario") }}

        {% endif %}

    {% endif %}

    {% do return(build_sql) %}

{% endmacro %}

{% macro streaming_table_execute_build_sql(build_sql, existing_relation, target_relation, post_hooks) %}

    -- `BEGIN` happens here:
    {{ run_hooks(pre_hooks, inside_transaction=True) }}

    {% set grant_config = config.get('grants') %}
    {{ execute_multiple_statements(build_sql) }}

    {% set should_revoke = should_revoke(existing_relation, full_refresh_mode=True) %}
    {% do apply_grants(target_relation, grant_config, should_revoke=should_revoke) %}

    {% do validate_persist_doc_columns(target_relation, model) %}

    {{ run_hooks(post_hooks, inside_transaction=True) }}

{% endmacro %}
