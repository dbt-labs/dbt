-- Its alias ends in the same component as the alias of separator_table.
{{ config(materialized='table', alias='other/renamed_table') }}
select 5 as id
