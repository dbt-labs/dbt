{{ config(
    materialized='dynamic_table',
    snowflake_warehouse='FUSION_SLT_WAREHOUSE',
    refresh_mode='CUSTOM_INCREMENTAL',
    snowflake={'refresh_using': {
        'strategy': 'merge',
        'unique_key': 'order_id',
    }},
) }}

-- First built by `dbt run --empty`: the stored body reads zero rows until --full-refresh.
select o.order_id, o.amount
from {{ changes(source('raw', 'orders'), 'default') }} as o
qualify row_number() over (
    partition by o.order_id
    order by case when o.METADATA$ACTION = 'INSERT' then 0 else 1 end
) = 1
