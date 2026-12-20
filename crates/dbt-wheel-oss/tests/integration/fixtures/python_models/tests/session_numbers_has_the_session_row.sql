select * from (select count(*) as answers, min(answer) as answer from {{ ref('session_numbers') }})
where answers != 1 or answer != 42
