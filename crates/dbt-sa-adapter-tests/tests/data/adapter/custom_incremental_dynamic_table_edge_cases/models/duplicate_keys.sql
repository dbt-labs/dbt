{{ config(
    materialized='dynamic_table',
    snowflake_warehouse='FUSION_SLT_WAREHOUSE',
    refresh_mode='CUSTOM_INCREMENTAL',
    snowflake={'refresh_using': {
        'strategy': 'merge',
        'unique_key': 'order_id',
    }},
) }}

-- No dedup per key: an update arrives as a DELETE and an INSERT of the same key, and the refresh
-- fails with 002742 "Duplicate row detected".
select o.order_id, o.amount
from {{ changes(source('raw', 'orders'), 'default') }} as o
