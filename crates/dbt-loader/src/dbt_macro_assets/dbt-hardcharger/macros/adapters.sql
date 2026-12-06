{#
    Hardcharger is a DuckDB server, so it inherits the `dbt-duckdb` macro package
    (see `get_adapter_prefixes` in dbt-jinja) and only overrides what differs for a
    remote DuckDB.
#}

{#-- Seeds: `duckdb__load_csv_rows` loads through `adapter.load_dataframe` or a
     `COPY ... FROM '<local seed file>'`, neither of which reaches a Hardcharger
     server, which cannot read the client's files. Use the default batched
     `insert ... values` loader instead. --#}
{% macro hardcharger__load_csv_rows(model, agate_table) %}
    {{ return(default__load_csv_rows(model, agate_table)) }}
{% endmacro %}

{% macro hardcharger__apply_grants(relation, grant_config, should_revoke=True) %}
    {#-- If grant_config is {} or None, this is a no-op --#}
    {% if grant_config %}
      {{ adapter.warn_once('The Hardcharger adapter does not apply the grants config yet: run GRANT statements in a post-hook instead') }}
    {% endif %}
{% endmacro %}
