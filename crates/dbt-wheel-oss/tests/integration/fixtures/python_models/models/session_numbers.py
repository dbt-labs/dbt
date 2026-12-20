def model(dbt, session):
    dbt.config(materialized="table")
    print("building session_numbers")
    return session.sql("select 42 as answer")
