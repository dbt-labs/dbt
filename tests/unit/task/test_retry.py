from dbt.cli.types import Command
from dbt.task.retry import CMD_DICT, TASK_DICT

EXCLUDED_COMMANDS = {
    "clean",
    "debug",
    "deps",
    "freshness",
    "init",
    "list",
    "login",
    "status",
    "parse",
    "retry",
    "show",
    "serve",
}


def test_task_cmd_dicts():
    assert TASK_DICT.keys() == CMD_DICT.keys()


def test_exhaustive_commands():
    assert set(TASK_DICT.keys()).union(EXCLUDED_COMMANDS) == set(i.value.lower() for i in Command)


def test_retry_restores_originally_selected_resources():
    """Regression test for https://github.com/dbt-labs/dbt/issues/12134.

    Retry bypasses NodeSelector.get_graph_queue, which records the selected
    resources that ref() resolution consults under --defer/--favor-state.
    The retried task's queue must restore the original invocation's
    selection, otherwise a retried test resolves ref() to the deferred
    (--state/production) relation instead of the target relation.
    """
    from unittest import mock

    import networkx as nx

    from dbt import selected_resources
    from dbt.artifacts.schemas.results import NodeStatus
    from dbt.task.retry import RetryTask

    model_id = "model.pkg.foo"
    test_id = "test.pkg.not_null_foo_c"
    results = [
        mock.MagicMock(
            unique_id=model_id,
            status=NodeStatus.Success,
            batch_results=None,
            overload_results=None,
        ),
        mock.MagicMock(
            unique_id=test_id,
            status=NodeStatus.Fail,
            batch_results=None,
            overload_results=None,
        ),
    ]

    class FakeTask:
        def __init__(self, flags, config, manifest, catalogs=None):
            self.manifest = manifest
            self.graph = mock.MagicMock()
            subgraph = mock.MagicMock()
            subgraph.graph = nx.DiGraph()
            subgraph.graph.add_node(test_id)
            self.graph.get_subset_graph.return_value = subgraph

        def get_graph_queue(self):  # overridden by RetryTask's TaskWrapper
            raise AssertionError("should be overridden")

        def run(self):
            self.get_graph_queue()
            return "done"

    retry = RetryTask.__new__(RetryTask)
    retry.previous_results = mock.MagicMock(results=results)
    retry.previous_command_name = "build"
    retry.task_class = FakeTask
    retry.config = mock.MagicMock()
    retry.manifest = mock.MagicMock()
    retry.catalogs = None

    selected_resources.set_selected_resources(set())
    try:
        assert retry.run() == "done"
        assert set(selected_resources.SELECTED_RESOURCES) == {model_id, test_id}
    finally:
        selected_resources.set_selected_resources(set())
