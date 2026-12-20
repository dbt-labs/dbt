import pytest

from dbt.artifacts.schemas.results import RunStatus
from dbt.contracts.graph.nodes import SavedQuery
from dbt.tests.util import run_dbt, run_dbt_and_capture
from tests.functional.saved_queries.fixtures import (
    saved_queries_yml,
    saved_query_description,
)
from tests.functional.semantic_models.fixtures import (
    fct_revenue_sql,
    metricflow_time_spine_sql,
    schema_yml,
    simple_metricflow_time_spine_sql,
)


@pytest.fixture(scope="class")
def models():
    return {
        "saved_queries.yml": saved_queries_yml,
        "schema.yml": schema_yml,
        "fct_revenue.sql": fct_revenue_sql,
        "metricflow_time_spine.sql": metricflow_time_spine_sql,
        "docs.md": saved_query_description,
    }


class TestSavedQueryBuild:
    @pytest.fixture(scope="class")
    def packages(self):
        return """
packages:
  - package: dbt-labs/dbt_utils
    version: 1.1.1
"""

    def test_build_saved_queries_no_op(self, project) -> None:
        """Test building saved query exports with no flag, so should be no-op."""
        run_dbt(["deps"])
        result = run_dbt(["build"])
        assert len(result.results) == 3

        saved_query_results = (
            result for result in result.results if isinstance(result.node, SavedQuery)
        )
        assert {result.node.name for result in saved_query_results} == {"test_saved_query"}
        assert all("NO-OP" in result.message for result in saved_query_results)
        assert all(result.status == RunStatus.NoOp for result in saved_query_results)


class TestSavedQueryBuildWithFailingHook:
    @pytest.fixture(scope="class")
    def models(self, models):
        return {**models, "metricflow_time_spine.sql": simple_metricflow_time_spine_sql}

    @pytest.fixture(scope="class")
    def project_config_update(self):
        return {"on-run-start": ["select column_does_not_exist"]}

    def test_build_reports_hook_error_and_skips_saved_query(self, project):
        result, output = run_dbt_and_capture(["build"], expect_pass=False)

        assert {item.node.unique_id: item.status for item in result.results} == {
            "operation.test.test-on-run-start-0": RunStatus.Error,
            "model.test.fct_revenue": RunStatus.Skipped,
            "model.test.metricflow_time_spine": RunStatus.Skipped,
            "saved_query.test.test_saved_query": RunStatus.Skipped,
        }
        assert "SKIP saved_query test_saved_query" in output
        assert "Completed with 1 error" in output
        assert 'column "column_does_not_exist" does not exist' in output
