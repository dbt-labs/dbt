def model(dbt, session):
    dbt.config(materialized="incremental")
    events = dbt.ref("events")
    if dbt.is_incremental:
        latest = session.sql(f"select max(id) from {dbt.this}").fetchall()[0][0]
        return events.filter(f"id > {latest}").project("id, 'incremental' as run")
    return events.project("id, 'first' as run")
