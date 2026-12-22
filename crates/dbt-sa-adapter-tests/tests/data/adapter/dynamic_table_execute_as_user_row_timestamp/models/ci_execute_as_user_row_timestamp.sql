{{ config(
    materialized='dynamic_table',
    snowflake_warehouse='FUSION_ADAPTER_TESTING',
    target_lag='1 hour',
    refresh_mode='CUSTOM_INCREMENTAL',
    snowflake={'refresh_using': {'strategy': 'append'}},
    execute_as_user='admin',
    use_secondary_roles=('NONE' if var('changed') else 'ALL'),
    row_timestamp=var('changed'),
) }}
select e.event_id, e.campaign_id
from {{ changes(source('raw', 'events'), 'append_only') }} as e
