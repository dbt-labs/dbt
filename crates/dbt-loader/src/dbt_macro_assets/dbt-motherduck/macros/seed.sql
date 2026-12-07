{% macro motherduck__get_binding_char() %}
  {{ return(adapter.get_binding_char()) }}
{% endmacro %}

{# Bindings are inlined as literals, so statement size, not a bind-parameter limit, bounds the batch. #}
{% macro motherduck__get_batch_size() %}
  {{ return(500) }}
{% endmacro %}

{% macro motherduck__load_csv_rows(model, agate_table) %}
  {{ return(default__load_csv_rows(model, agate_table)) }}
{% endmacro %}
