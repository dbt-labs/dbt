{{ config(materialized='dynamic_table', snowflake_warehouse='FUSION_ADAPTER_TESTING', target_lag='1 hour', frozen_where=('id < 1' if var('changed') else 'id < 0'), backfill_from=target.schema ~ '.src_hist') }}
select id, ts from {{ source('raw', 'src_hist') }}
