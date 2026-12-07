{{ config(materialized='table') }}

select random() as c
union all
select random() as c
union all
select random() as c
union all
select random() as c
