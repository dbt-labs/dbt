select count(*) as people, max(shout) as last_shout
from {{ ref('shouted_people') }}
