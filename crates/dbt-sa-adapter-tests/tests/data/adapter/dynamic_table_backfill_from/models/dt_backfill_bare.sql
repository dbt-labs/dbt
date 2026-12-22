{{ config(materialized='dynamic_table', snowflake_warehouse='FUSION_ADAPTER_TESTING', target_lag='1 hour', immutable_where='id < 0', backfill_from=('src_hist_2' if var('changed') else 'src_hist')) }}
select id, ts from {{ source('raw', 'src_hist') }}
