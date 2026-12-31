def model(dbt, session):
    people = dbt.ref("base_people")
    return people.project("id, upper(name) as shout")
