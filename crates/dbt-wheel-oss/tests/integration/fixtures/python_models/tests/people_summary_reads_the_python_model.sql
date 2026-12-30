select * from {{ ref('people_summary') }}
where people != 2 or last_shout != 'GRACE'
