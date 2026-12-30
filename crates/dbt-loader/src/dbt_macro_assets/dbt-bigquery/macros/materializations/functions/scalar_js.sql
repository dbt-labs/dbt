{% macro bigquery__scalar_function_volatility_javascript() %}
    {% set volatility = model.config.get('volatility') %}
     {% if volatility == 'deterministic' %}
        DETERMINISTIC
    {% elif volatility == 'non-deterministic' %}
        NOT DETERMINISTIC
    {% elif volatility != none %}
        {# volatility='stable' is not supported in big query #}
        {% do unsupported_volatility_warning(volatility) %}
    {% endif %}
{% endmacro %}

{#
    Implements the shared `get_function_javascript_options` hook: the OPTIONS clause of a
    JavaScript UDF (scalar and aggregate). `external_libraries` lists the GCS URIs of the
    JavaScript libraries BigQuery loads into the function, rendered as `library=[...]`.
    Renders nothing (not even whitespace) when there are no libraries, so existing JS UDF
    statements are unchanged.
#}
{% macro bigquery__get_function_javascript_options() -%}
    {%- set libraries = model.config.get('external_libraries') -%}
    {%- if libraries and model.get('language') == 'javascript' %}
    OPTIONS (library=[{% for library in libraries %}"{{ library | replace('\\', '\\\\') | replace('"', '\\"') | replace('\r', '\\r') | replace('\n', '\\n') }}"{% if not loop.last %}, {% endif %}{% endfor %}])
    {%- endif -%}
{%- endmacro %}

{% macro bigquery__scalar_function_create_replace_signature_javascript(target_relation) %}
    CREATE OR REPLACE FUNCTION {{ target_relation.render() }} ({{ formatted_scalar_function_args_sql()}})
    RETURNS {{ model.returns.data_type }}
    {{ scalar_function_volatility_javascript() }}
    LANGUAGE js{{ get_function_javascript_options() }}
    AS
{% endmacro %}


{% macro bigquery__scalar_function_javascript(target_relation) %}
    {{ bigquery__scalar_function_create_replace_signature_javascript(target_relation) }}
    {{ bigquery__get_function_body() }}
{% endmacro %}
