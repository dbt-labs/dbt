{% set db_schema = t_schema_name() %}

{% do set_up(db_schema) %}

{% set query %}
  select 1 as col1, 'one' as col2
  union all
  select 2 as col1, 'two' as col2
{% endset %}

{% set table = run_query(query) %}

-- since print doesn't output to goldie stdout
-- we build the sql and execute it to verify the row.col1 access is working as expected
{%- set sql = [] %}
{% for row in table %}
  {%- do sql.append('
      select
      ' ~ row.col1 ~ ' as col1
  ') %}
{% endfor %}

{%- set final_sql = sql | join('\nunion all\n') %}
{% set _ = run_query(final_sql) %}


select 1 as id