-- Not referenced: a reference cannot name an alias with a path separator.
{{ config(materialized='ephemeral', alias='nested/plain_ephemeral') }}
select 2 as id
