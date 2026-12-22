{{ config(materialized='dynamic_table', snowflake_warehouse='FUSION_ADAPTER_TESTING', target_lag='1 hour', immutable_where='id < 0', backfill_from=(none if var('changed') else target.database ~ '.' ~ target.schema ~ '.src_hist')) }}
select id, ts from {{ source('raw', 'src_hist') }}
