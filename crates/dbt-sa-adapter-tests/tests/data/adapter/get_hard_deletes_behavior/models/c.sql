
{% set dict = {
    "key1": "value1",
    "key2": "value2",
    "key3": "value3"
} %}

{# expecting to see 'ignore' #}
{% set v = adapter.get_hard_deletes_behavior(dict) %}
{{ print(v) }}

{% set dict = {
    "hard_deletes": "new_record",
} %}

{# expecting to see 'new_record' #}
{% set v = adapter.get_hard_deletes_behavior(dict) %}
{{ print(v) }}

{% set dict = {
    "hard_deletes": "new_record",
    "a_map": {
        "foo": "bar"
    }
} %}

{% set v = adapter.get_hard_deletes_behavior(dict) %}
{{ print(v) }}

SELECT 1 as one
