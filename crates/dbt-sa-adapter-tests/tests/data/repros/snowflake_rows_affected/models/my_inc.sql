{{ config(materialized='incremental') }}

select random() as c
union all
select random() as c
union all
select random() as c
