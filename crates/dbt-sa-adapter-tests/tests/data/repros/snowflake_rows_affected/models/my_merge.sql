{{ config(materialized='incremental', unique_key='id', incremental_strategy='merge') }}

{#- The first run inserts ids 0-2; the second updates those and inserts ids 3-4. -#}
select seq4() as id
from table(generator(rowcount => {% if is_incremental() %}5{% else %}3{% endif %}))
