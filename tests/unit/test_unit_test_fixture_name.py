from argparse import Namespace

import pytest

from dbt.compilation import Compiler
from dbt.context.providers import unit_test_fixture_name
from dbt.contracts.files import FileHash
from dbt.contracts.graph.model_config import UnitTestNodeConfig
from dbt.contracts.graph.nodes import DependsOn, UnitTestNode, UnitTestSourceDefinition
from dbt.node_types import NodeType
from tests.unit.utils.manifest import make_manifest, make_model


@pytest.fixture
def args_for_flags():
    return Namespace(require_ref_searches_node_package_before_root=False)


def _unit_test_node(raw_code, input_ids, this_input_id=None):
    return UnitTestNode(
        name="test_customer_names",
        resource_type=NodeType.Unit,
        package_name="pkg",
        path="models/customer_names.yml/test_customer_names.sql",
        original_file_path="models/customer_names.yml",
        unique_id="unit_test.pkg.customer_names.test_customer_names",
        config=UnitTestNodeConfig(materialized="unit", expected_rows=[]),
        raw_code=raw_code,
        database="dbt",
        schema="dbt_schema",
        alias="test_customer_names",
        fqn=["pkg", "customer_names", "test_customer_names"],
        checksum=FileHash.empty(),
        tested_node_unique_id="model.pkg.customer_names",
        this_input_node_unique_id=this_input_id,
        depends_on=DependsOn(nodes=input_ids),
    )


def _fixture_model(name, code="select 1 as customer_id, 'a' as customer_name"):
    return make_model("pkg", name, code, config_kwargs={"materialized": "ephemeral"})


def _source_fixture(name):
    return UnitTestSourceDefinition(
        name=name,
        resource_type=NodeType.Model,
        package_name="pkg",
        path=f"{name}.sql",
        original_file_path=f"models/{name}.sql",
        unique_id=f"model.pkg.src__{name}",
        config=UnitTestNodeConfig(materialized="ephemeral"),
        raw_code="select 1 as customer_id",
        database="dbt",
        schema="dbt_schema",
        alias=name,
        fqn=["pkg", name],
        checksum=FileHash.empty(),
        source_name="src",
    )


def _compile(runtime_config, unit_test, nodes, sources=None):
    manifest = make_manifest(nodes=[*nodes, unit_test], sources=sources or [])
    manifest.rebuild_ref_lookup()
    return Compiler(runtime_config).compile_node(unit_test, manifest, write=False)


def test_unit_test_fixture_exposes_referenced_name_for_column_qualifiers(
    runtime_config, postgres_adapter
):
    customers = _fixture_model("customers")
    unit_test = _unit_test_node(
        "select customers.customer_id, customers.customer_name from {{ ref('customers') }}",
        [customers.unique_id],
    )

    compiled = _compile(runtime_config, unit_test, [customers])

    assert "from customers" in compiled.compiled_code
    assert "__dbt__cte__customers" not in compiled.compiled_code


def test_unit_test_fixture_keeps_prefix_when_model_defines_same_cte(
    runtime_config, postgres_adapter
):
    customers = _fixture_model("customers")
    unit_test = _unit_test_node(
        "with customers as (select 1 as id) "
        "select customers.id from customers union all "
        "select __dbt__cte__customers.id from {{ ref('customers') }}",
        [customers.unique_id],
    )

    compiled = _compile(runtime_config, unit_test, [customers])

    assert "customers as (select 1 as id)" in compiled.compiled_code
    assert " __dbt__cte__customers as (" in compiled.compiled_code


def test_unit_test_source_fixture_exposes_table_name_for_column_qualifiers(
    runtime_config, postgres_adapter
):
    source = _source_fixture("raw_customers")
    unit_test = _unit_test_node(
        "select raw_customers.customer_id from {{ source('src', 'raw_customers') }}",
        [source.unique_id],
    )

    compiled = _compile(runtime_config, unit_test, [source], sources=[source])

    assert "from raw_customers" in compiled.compiled_code
    assert "__dbt__cte__" not in compiled.compiled_code


def test_unit_test_this_fixture_exposes_model_name_for_column_qualifiers(
    runtime_config, postgres_adapter
):
    orders = _fixture_model("orders", "select 1 as id")
    unit_test = _unit_test_node(
        "select orders.id from {{ this }}",
        [orders.unique_id],
        this_input_id=orders.unique_id,
    )

    compiled = _compile(runtime_config, unit_test, [orders])

    assert "from orders" in compiled.compiled_code
    assert "__dbt__cte__orders" not in compiled.compiled_code


def test_unit_test_fixture_uses_prefix_when_two_fixtures_share_identifier():
    first = make_model("pkg", "customers_a", "select 1 as id", alias="customers")
    second = make_model("pkg", "customers_b", "select 1 as id", alias="customers")
    unit_test = _unit_test_node("select 1", [first.unique_id, second.unique_id])
    manifest = make_manifest(nodes=[first, second, unit_test])

    assert unit_test_fixture_name(unit_test, first, manifest) is None
    assert unit_test_fixture_name(unit_test, second, manifest) is None
