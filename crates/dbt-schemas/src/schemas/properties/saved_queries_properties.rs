use dbt_yaml::DbtSchema;
use dbt_yaml::Verbatim;
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

use crate::schemas::project::ExportConfigExportAs;
use crate::schemas::project::SavedQueryConfig;

#[skip_serializing_none]
#[derive(Deserialize, Serialize, Debug, Clone, DbtSchema)]
pub struct SavedQueriesProperties {
    pub config: Option<SavedQueryConfig>,
    pub description: Option<String>,
    pub exports: Option<Vec<Export>>,
    pub label: Option<String>,
    pub name: String,
    pub query_params: SavedQueriesQueryParams,
}

#[skip_serializing_none]
#[derive(Deserialize, Serialize, Debug, Clone, DbtSchema)]
pub struct SavedQueriesQueryParams {
    pub group_by: Option<Vec<String>>,
    pub metrics: Option<Vec<String>>,
    #[serde(rename = "where")]
    pub where_: Verbatim<Option<Vec<String>>>,
    pub order_by: Option<Vec<String>>,
    pub limit: Option<i32>,
}

#[skip_serializing_none]
#[derive(Deserialize, Serialize, Debug, Clone, DbtSchema)]
pub struct Export {
    pub name: String,
    pub config: Option<ExportConfig>,
}

#[skip_serializing_none]
#[derive(Default, Deserialize, Serialize, Debug, Clone, DbtSchema)]
pub struct ExportConfig {
    pub alias: Option<String>,
    pub database: Option<String>,
    pub export_as: Option<ExportConfigExportAs>,
    pub schema: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbt_yaml::Value as YmlValue;

    #[test]
    fn saved_query_query_params_accept_order_by_and_limit() {
        let yaml = r#"
name: orders_by_day
label: Orders by day
description: Daily order count
query_params:
  metrics:
    - order_count
  group_by:
    - "TimeDimension('metric_time', 'day')"
  order_by:
    - "TimeDimension('metric_time', 'day')"
  limit: 100
"#;
        let value: YmlValue = dbt_yaml::from_str(yaml).unwrap();
        let mut unused_keys = Vec::new();
        let props: SavedQueriesProperties = value
            .into_typed(
                |path, key, _| unused_keys.push(format!("{path}.{key:?}")),
                |_| Ok(None),
            )
            .unwrap();
        assert!(
            unused_keys.is_empty(),
            "unexpected saved query keys: {unused_keys:?}"
        );

        let serialized = dbt_yaml::to_string(&props).unwrap();
        assert!(
            serialized.contains("order_by:\n  - TimeDimension('metric_time', 'day')")
                || serialized.contains("order_by:\n- TimeDimension('metric_time', 'day')"),
            "order_by was not preserved: {serialized}"
        );
        assert!(
            serialized.contains("limit: 100"),
            "limit was not preserved: {serialized}"
        );
    }
}
