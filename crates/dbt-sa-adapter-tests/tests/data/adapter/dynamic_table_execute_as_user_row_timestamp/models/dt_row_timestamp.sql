{{ config(materialized='dynamic_table', snowflake_warehouse='FUSION_ADAPTER_TESTING', target_lag='1 hour', row_timestamp=(not var('create_or_alter'))) }}
select event_id, campaign_id from {{ source('raw', 'events') }}
