select id, upper(name) as name from {{ ref('upstream') }}
