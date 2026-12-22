{{ config(materialized='dynamic_table', snowflake_warehouse='FUSION_ADAPTER_TESTING', target_lag='1 hour', row_timestamp=var('changed')) }}
select event_id, campaign_id from {{ source('raw', 'events') }}
