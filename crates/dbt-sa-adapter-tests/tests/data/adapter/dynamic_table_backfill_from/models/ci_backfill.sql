{{ config(
    materialized='dynamic_table',
    snowflake_warehouse='FUSION_ADAPTER_TESTING',
    target_lag='1 hour',
    refresh_mode='CUSTOM_INCREMENTAL',
    snowflake={'refresh_using': {'strategy': 'append'}},
    backfill_from='src_hist',
) }}
select h.id, h.ts
from {{ changes(source('raw', 'src_hist'), 'append_only') }} as h
