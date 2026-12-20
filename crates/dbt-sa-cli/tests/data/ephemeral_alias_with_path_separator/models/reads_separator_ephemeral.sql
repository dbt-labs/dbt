{{ config(materialized='table') }}
select id from {{ ref('separator_ephemeral') }}
