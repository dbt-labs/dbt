def model(dbt, session):
    numbers = session.sql("select 1 as n")
    if numbers is not None:
        raise ValueError("this model always fails")
    return numbers
