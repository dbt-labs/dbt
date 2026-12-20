select table_name
from information_schema.tables
where table_name like 'seen_events__dbt_tmp%'
  -- Run after the model, which drops its staging table.
  and (select count(*) from {{ ref('seen_events') }}) >= 0
