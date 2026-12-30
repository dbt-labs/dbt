use crate::schemas::manifest::common::DbtOwner;
use dbt_yaml::{DbtSchema, Spanned};
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

use crate::schemas::project::ExposureConfig;

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, DbtSchema)]
#[serde(rename_all = "lowercase")]
pub enum ExposureType {
    #[default]
    Dashboard,
    Notebook,
    Analysis,
    #[serde(rename = "ml")]
    ML,
    Application,
}

#[skip_serializing_none]
#[derive(Deserialize, Serialize, Debug, Clone, DbtSchema)]
pub struct ExposureProperties {
    pub config: Option<ExposureConfig>,
    pub depends_on: Option<Vec<Spanned<String>>>,
    pub description: Option<String>,
    pub label: Option<String>,
    pub maturity: Option<String>,
    pub name: String,
    pub owner: DbtOwner,
    #[serde(rename = "type")]
    pub type_: ExposureType,
    pub url: Option<String>,
}
