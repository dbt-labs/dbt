{#- Logs the row counts of every node's response, which are blank when the warehouse reports none. -#}
{% macro log_row_counts(results) %}
  {% for r in results %}
    {{ log(r.node.name ~ ": rows_affected=" ~ r.adapter_response.rows_affected ~ " rows_inserted=" ~ r.adapter_response.rows_inserted ~ " rows_updated=" ~ r.adapter_response.rows_updated ~ " rows_deleted=" ~ r.adapter_response.rows_deleted, info=true) }}
  {% endfor %}
{% endmacro %}
