{% set table_name = 'a' %}
{% set db_schema = t_schema_name() %}
{% set db_name = target.database %}

{% do set_up(db_schema, table_name) %}

{% set relation = adapter.get_relation(
    database=db_name,
    schema=db_schema,
    identifier=table_name) %}
{{ print(relation) }}

{% set column_names = {
        "dbt_scd_id": "dbt_scd_id",
        "dbt_valid_from": "dbt_valid_from",
        "dbt_valid_to": "dbt_valid_to",
        "dbt_is_deleted": "dbt_is_deleted",
    } %}

{% set strategy = {
        "unique_key": "primary_key",
        "updated_at": "updated_at",
        "row_changed": "row_changed_expr",
        "scd_id": "scd_id_expr",
        "invalidate_hard_deletes": "invalidate_hard_deletes",
        "hard_deletes": "new_record"
    } %}

{{ print("non-none call") }}
{% do adapter.assert_valid_snapshot_target_given_strategy(relation, column_names, strategy) %}

{{ print("none call") }}
{% do adapter.assert_valid_snapshot_target_given_strategy(relation, None, strategy) %}

SELECT 1 as one
