{%- macro get_configuration_changes(existing_relation) -%}
    {%- set model_config = adapter.get_config_from_model(config.model) -%}
    {%- set existing_config = adapter.get_relation_config(existing_relation, model_config) -%}
    {#- DIVERGENCE BEGIN: Fusion's shared relation config takes `is_view` to select view-specific warning timing. v1 uses a view-specific config class. -#}
    {%- set configuration_changes = model_config.get_changeset(existing_config, is_view=existing_relation.is_view) -%}
    {#- DIVERGENCE END -#}
    {% do return(configuration_changes) %}
{%- endmacro -%}
