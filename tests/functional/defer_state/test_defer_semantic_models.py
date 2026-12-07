import os
import shutil
from copy import deepcopy

import pytest

from dbt.tests.util import get_artifact, run_dbt
from tests.functional.semantic_models.fixtures import (
    models_people_sql,
    semantic_model_people_yml,
    simple_metricflow_time_spine_sql,
)

other_model_sql = "select 1 as id"


class BaseDeferSemanticModel:
    @pytest.fixture(scope="class")
    def models(self):
        return {
            "people.sql": models_people_sql,
            "other_model.sql": other_model_sql,
            "metricflow_time_spine.sql": simple_metricflow_time_spine_sql,
            "semantic_models.yml": semantic_model_people_yml,
        }

    @pytest.fixture(scope="class")
    def other_schema(self, unique_schema):
        return unique_schema + "_other"

    @pytest.fixture(scope="class")
    def profiles_config_update(self, dbt_profile_target, unique_schema, other_schema):
        outputs = {"default": dbt_profile_target, "otherschema": deepcopy(dbt_profile_target)}
        outputs["default"]["schema"] = unique_schema
        outputs["otherschema"]["schema"] = other_schema
        return {"test": {"outputs": outputs, "target": "default"}}

    def save_state(self, project_root):
        run_dbt(["run"])
        state_path = os.path.join(project_root, "state")
        os.makedirs(state_path, exist_ok=True)
        shutil.copyfile(
            os.path.join(project_root, "target", "manifest.json"),
            os.path.join(state_path, "manifest.json"),
        )

    def get_semantic_model_schema(self, project_root):
        manifest = get_artifact(project_root, "target", "manifest.json")
        node_relation = manifest["semantic_models"]["semantic_model.test.semantic_people"][
            "node_relation"
        ]
        semantic_manifest = get_artifact(project_root, "target", "semantic_manifest.json")
        [semantic_model] = semantic_manifest["semantic_models"]
        # manifest.json and semantic_manifest.json must agree
        assert semantic_model["node_relation"]["schema_name"] == node_relation["schema_name"]
        return node_relation["schema_name"]


class TestDeferSemanticModelRelation(BaseDeferSemanticModel):
    def test_defer_uses_state_relation(self, project, unique_schema, other_schema):
        # arrange
        self.save_state(project.project_root)
        os.chdir(project.profiles_dir)

        # act: "people" is not selected and does not exist in the other schema
        run_dbt(
            ["run", "--select", "other_model", "--state", "state", "--defer"]
            + ["--target", "otherschema"]
        )

        # assert
        assert self.get_semantic_model_schema(project.project_root) == unique_schema


class TestNoDeferSemanticModelRelation(BaseDeferSemanticModel):
    def test_no_defer_uses_own_relation(self, project, unique_schema, other_schema):
        # arrange
        self.save_state(project.project_root)
        os.chdir(project.profiles_dir)

        # act
        run_dbt(
            ["run", "--select", "other_model", "--state", "state", "--no-defer"]
            + ["--target", "otherschema"]
        )

        # assert
        assert self.get_semantic_model_schema(project.project_root) == other_schema


class TestFavorStateSemanticModelRelation(BaseDeferSemanticModel):
    def test_favor_state_uses_state_relation(self, project, unique_schema, other_schema):
        # arrange
        self.save_state(project.project_root)
        run_dbt(["run", "--target", "otherschema"])  # "people" now exists in the other schema
        os.chdir(project.profiles_dir)

        # act
        run_dbt(
            ["run", "--select", "other_model", "--state", "state", "--defer", "--favor-state"]
            + ["--target", "otherschema"]
        )

        # assert
        assert self.get_semantic_model_schema(project.project_root) == unique_schema


class TestSelectedModelSemanticModelRelation(BaseDeferSemanticModel):
    def test_built_model_uses_local_relation(self, project, unique_schema, other_schema):
        # arrange
        self.save_state(project.project_root)
        os.chdir(project.profiles_dir)

        # act: "people" is selected, so it is built in the other schema during this run
        run_dbt(
            ["run", "--select", "people", "--state", "state", "--defer"]
            + ["--target", "otherschema"]
        )

        # assert
        assert self.get_semantic_model_schema(project.project_root) == other_schema


class TestGraphVariableSemanticModelRelation(BaseDeferSemanticModel):
    @pytest.fixture(scope="class")
    def project_config_update(self):
        graph_node = "graph.semantic_models['semantic_model.test.semantic_people']"
        return {
            "on-run-end": [
                "create table {{ target.schema }}.hook_result as "
                f"select '{{{{ {graph_node}.node_relation.schema_name }}}}' as relation_schema"
            ]
        }

    def test_on_run_end_hook_sees_deferred_relation(self, project, unique_schema, other_schema):
        # arrange
        self.save_state(project.project_root)
        os.chdir(project.profiles_dir)

        # act
        run_dbt(
            ["run", "--select", "other_model", "--state", "state", "--defer"]
            + ["--target", "otherschema"]
        )

        # assert
        result = project.run_sql(
            f"select relation_schema from {other_schema}.hook_result", fetch="one"
        )
        assert result[0] == unique_schema
