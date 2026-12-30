{{ config(materialized='table') }}
select id from {{ ref('plain_ephemeral') }}
