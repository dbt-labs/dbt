"""`--empty` empties the relations models read, not the rows a unit test is given."""


def test_build_empty_keeps_unit_test_rows(tmp_project, invoke):
    res = invoke(tmp_project("unit_test_empty"), "build", "--empty")

    assert res.exception is None, res.exception
    statuses = {r.unique_id: r.status for r in res.result.results}
    assert statuses == {
        "model.unit_test_empty.upstream": "success",
        "unit_test.unit_test_empty.downstream.uppercases_name": "pass",
        "model.unit_test_empty.downstream": "success",
    }, statuses
    assert res.success
