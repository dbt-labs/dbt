//! Checks on column-level `data_governance_tags` that need `catalogs.yml` as well as the nodes.

use std::collections::HashMap;
use std::path::PathBuf;

use dbt_adapter_core::AdapterType;
use dbt_common::{ErrorCode, FsResult, err};
use dbt_schemas::schemas::dbt_catalogs::CatalogType;
use dbt_schemas::schemas::dbt_catalogs_deprecated::DbtCatalogs;
use dbt_schemas::schemas::dbt_column::DbtColumnRef;
use dbt_schemas::schemas::{InternalDbtNodeAttributes, Nodes};

/// What the Lakehouse catalog check reads from a model, seed or snapshot.
struct CatalogNode<'a> {
    resource_label: &'static str,
    name: &'a str,
    adapter: AdapterType,
    catalog_name: Option<&'a str>,
    columns: &'a [DbtColumnRef],
    path: PathBuf,
}

/// Temporary compile-time guard: BigQuery does not yet support column-level
/// `data_governance_tags` on Lakehouse Iceberg REST Catalog (LRC) tables
/// (`biglake_metastore` catalogs with `config.bigquery.lakehouse_catalog` set,
/// producing 4-part FQNs). BigLake Managed Iceberg tables (`external_volume`,
/// 3-part FQNs) and explicit empty clears (`data_governance_tags: []`) remain
/// allowed. Remove this check once BigQuery enables DGT support on LRC tables.
pub(crate) fn validate_bigquery_lakehouse_catalog_data_governance_tags(
    nodes: &Nodes,
    catalogs: Option<&DbtCatalogs>,
) -> FsResult<()> {
    let Some(catalogs) = catalogs else {
        return Ok(());
    };
    let lrc_catalogs = lakehouse_catalog_names(catalogs)?;
    if lrc_catalogs.is_empty() {
        return Ok(());
    }
    catalog_nodes(nodes).try_for_each(|node| check_node(node, &lrc_catalogs))
}

/// Maps the name of each `biglake_metastore` catalog that sets
/// `config.bigquery.lakehouse_catalog` to that Lakehouse catalog.
fn lakehouse_catalog_names(catalogs: &DbtCatalogs) -> FsResult<HashMap<&str, &str>> {
    let view = catalogs.view()?;
    let names = view
        .catalogs
        .iter()
        .filter(|catalog| catalog.catalog_type == CatalogType::BiglakeMetastore)
        .filter_map(|catalog| {
            let lrc = catalog
                .config_block("bigquery")?
                .get(dbt_yaml::Value::from("lakehouse_catalog"))?
                .as_str()?
                .trim();
            (!lrc.is_empty()).then_some((catalog.name, lrc))
        })
        .collect();
    Ok(names)
}

/// The models, seeds and snapshots of the project, which are the nodes that build tables.
fn catalog_nodes(nodes: &Nodes) -> impl Iterator<Item = CatalogNode<'_>> {
    let models = nodes.models.values().map(|model| CatalogNode {
        resource_label: "model",
        name: &model.__common_attr__.name,
        adapter: model.node_adapter(),
        catalog_name: model.__model_attr__.catalog_name.as_deref(),
        columns: &model.__base_attr__.columns,
        path: model.__common_attr__.original_file_path.to_path_buf(),
    });
    let seeds = nodes.seeds.values().map(|seed| CatalogNode {
        resource_label: "seed",
        name: &seed.__common_attr__.name,
        adapter: seed.node_adapter(),
        catalog_name: seed.__seed_attr__.catalog_name.as_deref(),
        columns: &seed.__base_attr__.columns,
        path: seed.__common_attr__.original_file_path.to_path_buf(),
    });
    let snapshots = nodes.snapshots.values().map(|snapshot| CatalogNode {
        resource_label: "snapshot",
        name: &snapshot.__common_attr__.name,
        adapter: snapshot.node_adapter(),
        catalog_name: snapshot.__snapshot_attr__.catalog_name.as_deref(),
        columns: &snapshot.__base_attr__.columns,
        path: snapshot.__common_attr__.original_file_path.to_path_buf(),
    });
    models.chain(seeds).chain(snapshots)
}

fn check_node(node: CatalogNode<'_>, lrc_catalogs: &HashMap<&str, &str>) -> FsResult<()> {
    if node.adapter != AdapterType::Bigquery {
        return Ok(());
    }
    let Some((catalog_name, lrc_name)) = node
        .catalog_name
        .and_then(|name| lrc_catalogs.get_key_value(name))
    else {
        return Ok(());
    };
    let Some(tagged_col) = node.columns.iter().find(|col| {
        col.data_governance_tags
            .as_ref()
            .is_some_and(|tags| !tags.is_empty())
    }) else {
        return Ok(());
    };
    err!(
        code => ErrorCode::InvalidConfig,
        loc => node.path,
        "Column '{}' on {} '{}' specifies `data_governance_tags`, which BigQuery does not yet support on Lakehouse Iceberg REST Catalog tables (catalog '{}' -> lakehouse_catalog '{}'). Remove `data_governance_tags` or use a BigLake Managed Iceberg table (`external_volume`) or native BigQuery table instead.",
        tagged_col.name,
        node.resource_label,
        node.name,
        catalog_name,
        lrc_name,
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use dbt_schemas::schemas::data_governance_tags::DataGovernanceTag;
    use dbt_schemas::schemas::dbt_column::DbtColumn;
    use dbt_schemas::schemas::nodes::DbtSnapshot;
    use dbt_schemas::schemas::{DbtModel, DbtSeed};

    use super::*;

    fn lrc_and_managed_catalogs() -> DbtCatalogs {
        let yaml = r#"
catalogs:
  - name: bq_lrc
    type: biglake_metastore
    table_format: iceberg
    config:
      bigquery:
        lakehouse_catalog: sales_catalog
  - name: bq_managed
    type: biglake_metastore
    table_format: iceberg
    config:
      bigquery:
        external_volume: gs://my-bucket
        file_format: parquet
"#;
        let val: dbt_yaml::Value = dbt_yaml::from_str(yaml).unwrap();
        let mapping = val.as_mapping().unwrap().clone();
        DbtCatalogs::new(mapping, dbt_yaml::Span::default())
    }

    fn tagged_col(name: &str, tags: Option<Vec<DataGovernanceTag>>) -> Arc<DbtColumn> {
        Arc::new(DbtColumn {
            name: name.to_string(),
            data_governance_tags: tags,
            ..Default::default()
        })
    }

    fn sample_tag() -> Vec<DataGovernanceTag> {
        vec![DataGovernanceTag {
            key: "my-project/data_class".to_string(),
            value: "email".to_string(),
        }]
    }

    fn bigquery_model(name: &str, catalog_name: &str, columns: Vec<Arc<DbtColumn>>) -> DbtModel {
        let mut model = DbtModel::default();
        model.__common_attr__.name = name.to_string();
        model.__base_attr__.adapter = AdapterType::Bigquery;
        model.__model_attr__.catalog_name = Some(catalog_name.to_string());
        model.__base_attr__.columns = columns;
        model
    }

    fn validation_error(nodes: &Nodes) -> String {
        let catalogs = lrc_and_managed_catalogs();
        validate_bigquery_lakehouse_catalog_data_governance_tags(nodes, Some(&catalogs))
            .expect_err("a tagged column on a Lakehouse catalog table must fail")
            .to_string()
    }

    #[test]
    fn rejects_data_governance_tags_on_bigquery_lrc_model() {
        let mut nodes = Nodes::default();
        let model = bigquery_model(
            "lrc_customers",
            "bq_lrc",
            vec![tagged_col("email", Some(sample_tag()))],
        );
        nodes
            .models
            .insert("model.p.lrc_customers".to_string(), Arc::new(model));

        let err = validation_error(&nodes);
        assert!(
            err.contains("Lakehouse Iceberg REST Catalog") && err.contains("sales_catalog"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_data_governance_tags_on_bigquery_lrc_seed_and_snapshot() {
        let mut seed = DbtSeed::default();
        seed.__common_attr__.name = "lrc_seed".to_string();
        seed.__base_attr__.adapter = AdapterType::Bigquery;
        seed.__seed_attr__.catalog_name = Some("bq_lrc".to_string());
        seed.__base_attr__.columns = vec![tagged_col("email", Some(sample_tag()))];
        let mut seed_nodes = Nodes::default();
        seed_nodes
            .seeds
            .insert("seed.p.lrc_seed".to_string(), Arc::new(seed));

        let mut snapshot = DbtSnapshot::default();
        snapshot.__common_attr__.name = "lrc_snap".to_string();
        snapshot.__base_attr__.adapter = AdapterType::Bigquery;
        snapshot.__snapshot_attr__.catalog_name = Some("bq_lrc".to_string());
        snapshot.__base_attr__.columns = vec![tagged_col("email", Some(sample_tag()))];
        let mut snapshot_nodes = Nodes::default();
        snapshot_nodes
            .snapshots
            .insert("snapshot.p.lrc_snap".to_string(), Arc::new(snapshot));

        for (nodes, label) in [
            (seed_nodes, "seed 'lrc_seed'"),
            (snapshot_nodes, "snapshot 'lrc_snap'"),
        ] {
            let err = validation_error(&nodes);
            assert!(
                err.contains("Lakehouse Iceberg REST Catalog") && err.contains(label),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn allows_data_governance_tags_on_managed_iceberg_and_empty_clear_on_lrc() {
        let catalogs = lrc_and_managed_catalogs();
        let mut nodes = Nodes::default();

        // Managed Iceberg (no lakehouse_catalog) with non-empty DGT is allowed.
        let managed = bigquery_model(
            "managed_iceberg",
            "bq_managed",
            vec![tagged_col("email", Some(sample_tag()))],
        );
        nodes
            .models
            .insert("model.p.managed_iceberg".to_string(), Arc::new(managed));

        // LRC model with empty clear `[]` or no tags is allowed.
        let lrc_clear = bigquery_model(
            "lrc_clear",
            "bq_lrc",
            vec![
                tagged_col("email", Some(vec![])),
                tagged_col("customer_id", None),
            ],
        );
        nodes
            .models
            .insert("model.p.lrc_clear".to_string(), Arc::new(lrc_clear));

        validate_bigquery_lakehouse_catalog_data_governance_tags(&nodes, Some(&catalogs))
            .expect("Managed Iceberg with DGT and LRC with empty [] clear must succeed");
    }
}
