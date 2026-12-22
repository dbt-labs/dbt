{{ config(materialized='dynamic_table', snowflake_warehouse='FUSION_ADAPTER_TESTING', target_lag='1 hour', execute_as_user='admin', use_secondary_roles=(['public', 'sysadmin'] if var('changed') else ['public'])) }}
select event_id, campaign_id from {{ source('raw', 'events') }}
