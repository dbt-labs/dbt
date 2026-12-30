{{ config(materialized='ephemeral', alias='nested/separator_ephemeral') }}
select 1 as id
