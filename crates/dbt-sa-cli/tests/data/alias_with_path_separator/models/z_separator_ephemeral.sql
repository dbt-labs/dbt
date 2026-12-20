-- As a_separator_ephemeral, with a name that sorts after plain_ephemeral.
{{ config(materialized='ephemeral', alias='other/plain_ephemeral') }}
select 3 as id
