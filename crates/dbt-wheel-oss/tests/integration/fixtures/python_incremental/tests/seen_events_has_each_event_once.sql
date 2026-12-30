-- The first run builds two rows. A later run adds only the events that are new.
select * from (
    select
        count(*) filter (where run = 'first') as first_rows,
        count(*) filter (where run = 'incremental') as incremental_rows,
        count(distinct id) as ids
    from {{ ref('seen_events') }}
)
where first_rows != 2
   or incremental_rows != {{ var('events', 2) }} - 2
   or ids != {{ var('events', 2) }}
