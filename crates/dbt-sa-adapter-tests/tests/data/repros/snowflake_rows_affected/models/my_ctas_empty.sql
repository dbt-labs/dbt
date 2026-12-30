{{ config(materialized='table') }}

select 1 as c where false
