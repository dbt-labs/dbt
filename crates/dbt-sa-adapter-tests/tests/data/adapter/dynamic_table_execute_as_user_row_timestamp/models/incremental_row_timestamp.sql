{{ config(materialized='incremental', row_timestamp=true) }}
select event_id, campaign_id from {{ source('raw', 'events') }}
