{{ config(
    materialized='dynamic_table',
    snowflake_warehouse='FUSION_SLT_WAREHOUSE',
    refresh_mode='CUSTOM_INCREMENTAL',
    snowflake={'refresh_using': {
        'strategy': 'merge',
        'unique_key': 'order_id',
        'delete_condition': 'DBT_INTERNAL_SOURCE.is_deleted',
    }},
) }}

-- Reads stg_orders, a table model every dbt run replaces. The replacement's change history starts
-- empty, so a refresh reads all its rows as inserts, and a row deleted upstream is never seen.
select
    o.order_id,
    o.amount,
    o.METADATA$ACTION = 'DELETE' and not o.METADATA$ISUPDATE as is_deleted
from {{ changes(ref('stg_orders'), 'default') }} as o
qualify row_number() over (
    partition by o.order_id
    order by case when o.METADATA$ACTION = 'INSERT' then 0 else 1 end
) = 1
