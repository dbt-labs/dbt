"""Python models on DuckDB run in a Python interpreter on this machine.

The interpreter that runs this suite has `duckdb` (the `test` dependency group). dbt
finds it as the active environment, or as the interpreter that runs dbt.
"""


def test_python_models_build_and_feed_a_sql_model(tmp_project, invoke):
    res = invoke(tmp_project("python_models"), "build")

    assert res.success, res.exception
    # The singular tests read the tables of the Python models, so a pass means that
    # the rows are right, not only that a table exists.
    assert {r.unique_id: r.status for r in res.result.results} == {
        "model.python_models.base_people": "success",
        "model.python_models.shouted_people": "success",
        "model.python_models.session_numbers": "success",
        "model.python_models.people_summary": "success",
        "test.python_models.people_summary_reads_the_python_model": "pass",
        "test.python_models.session_numbers_has_the_session_row": "pass",
    }


def test_a_python_model_that_raises_fails_with_its_traceback(tmp_project, invoke):
    res = invoke(tmp_project("python_model_raises"), "build")

    assert res.success is False
    (result,) = res.result.results
    assert result.status == "error"
    assert "Python model failed" in result.message
    assert "ValueError: this model always fails" in result.message


def test_no_python_model_runs_where_the_host_turned_them_off(tmp_project, invoke, monkeypatch):
    monkeypatch.setenv("DBT_ENGINE_EXPERIMENTAL_LOCAL_PYTHON_MODELS", "0")

    res = invoke(tmp_project("python_models"), "build", "--select", "session_numbers")

    assert res.success is False
    messages = {r.unique_id: r.message for r in res.result.results}
    assert "`local_python_models` is off" in messages["model.python_models.session_numbers"]
