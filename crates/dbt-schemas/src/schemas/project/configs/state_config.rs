//! The `state:` and `freshness:` keys of a node config.

use dbt_yaml::DbtSchema;
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

use crate::schemas::common::{
    FreshnessRules, ModelFreshnessRules, UpdatesOn, model_freshness_rules_or_duration,
};
use crate::schemas::project::configs::config_merge::{DefaultTo, ReplaceIfNone};
use crate::schemas::serde::bool_or_string_bool;

#[skip_serializing_none]
#[derive(Default, Deserialize, Serialize, Debug, Clone, DbtSchema, PartialEq, Eq)]
pub struct ModelFreshness {
    pub build_after: Option<ModelFreshnessRules>,
    pub warn_after: Option<FreshnessRules>,
    pub error_after: Option<FreshnessRules>,
    pub filter: Option<String>,
    pub loaded_at_field: Option<String>,
    pub loaded_at_query: Option<String>,
}

impl ReplaceIfNone for ModelFreshness {}

impl ModelFreshness {
    /// True when SLA rules are set. Excludes `build_after`, a scheduling rule.
    ///
    /// An empty rule object (`warn_after: {}`) counts as absent, matching
    /// `FreshnessRules::validate`'s F1 rule that an empty rule is equivalent to
    /// omitting the key.
    pub fn has_sla(&self) -> bool {
        self.warn_after.as_ref().is_some_and(|r| !r.is_empty())
            || self.error_after.as_ref().is_some_and(|r| !r.is_empty())
    }

    /// The subset of this config a downstream project may see, e.g. in a Mesh
    /// publication artifact.
    ///
    /// `None` when there's no SLA to check (`has_sla` is false), so a
    /// `build_after`-only config doesn't travel at all. `build_after` is a
    /// local scheduling rule, not an SLA, and is cleared even when an SLA is
    /// present: it names this project's own build cadence, which is
    /// meaningless — and potentially confusing/leaky — to a consumer that
    /// doesn't run this project's jobs.
    pub fn for_publication(&self) -> Option<Self> {
        if !self.has_sla() {
            return None;
        }
        Some(Self {
            build_after: None,
            ..self.clone()
        })
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, DbtSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StatePreClone {
    Never,
    IfMissing,
    IfChanged,
    Always,
}

#[skip_serializing_none]
#[derive(Deserialize, Serialize, Debug, Clone, DbtSchema)]
pub struct ModelState {
    #[serde(default, deserialize_with = "model_freshness_rules_or_duration")]
    pub lag_tolerance: Option<ModelFreshnessRules>,
    pub require_fresh_data_from: Option<UpdatesOn>,
    pub evaluate_volatile_sql: Option<bool>,
    pub pre_clone: Option<StatePreClone>,
    #[serde(alias = "execute_hooks_on_reuse")]
    pub execute_hooks_on_any_reuse: Option<bool>,
    pub compare_unrendered_code: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    pub ignore_external_modifications: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    pub compare_selected_columns: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    pub enabled: Option<bool>,
}

impl PartialEq for ModelState {
    fn eq(&self, other: &Self) -> bool {
        self.lag_tolerance == other.lag_tolerance
            && updates_on_eq(
                &self.require_fresh_data_from,
                &other.require_fresh_data_from,
            )
            && self.evaluate_volatile_sql == other.evaluate_volatile_sql
            && self.pre_clone == other.pre_clone
            && self.execute_hooks_on_any_reuse == other.execute_hooks_on_any_reuse
            && self.compare_unrendered_code == other.compare_unrendered_code
            && self.ignore_external_modifications == other.ignore_external_modifications
            && self.compare_selected_columns == other.compare_selected_columns
            && self.enabled == other.enabled
    }
}

impl Eq for ModelState {}

/// The dbt State configs supported on data tests: only `require_fresh_data_from`,
/// `evaluate_volatile_sql`, `compare_unrendered_code` and `compare_selected_columns` (snapshots
/// reuse the full `ModelState`).
/// Other keys are not fields here, so they are flagged as unknown keys at parse time.
#[skip_serializing_none]
#[derive(Deserialize, Serialize, Debug, Clone, DbtSchema)]
pub struct DataTestState {
    pub require_fresh_data_from: Option<UpdatesOn>,
    pub evaluate_volatile_sql: Option<bool>,
    pub compare_unrendered_code: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    pub compare_selected_columns: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    pub enabled: Option<bool>,
}

impl PartialEq for DataTestState {
    fn eq(&self, other: &Self) -> bool {
        updates_on_eq(
            &self.require_fresh_data_from,
            &other.require_fresh_data_from,
        ) && self.evaluate_volatile_sql == other.evaluate_volatile_sql
            && self.compare_unrendered_code == other.compare_unrendered_code
            && self.compare_selected_columns == other.compare_selected_columns
            && self.enabled == other.enabled
    }
}

impl Eq for DataTestState {}

/// The dbt State configs supported on seeds: `execute_hooks_on_any_reuse` and
/// `ignore_external_modifications`.
#[skip_serializing_none]
#[derive(Deserialize, Serialize, Debug, Clone, DbtSchema, PartialEq, Eq)]
pub struct SeedState {
    #[serde(alias = "execute_hooks_on_reuse")]
    pub execute_hooks_on_any_reuse: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    pub ignore_external_modifications: Option<bool>,
    #[serde(default, deserialize_with = "bool_or_string_bool")]
    pub enabled: Option<bool>,
}

fn updates_on_eq(a: &Option<UpdatesOn>, b: &Option<UpdatesOn>) -> bool {
    match (a.as_ref(), b.as_ref()) {
        (None, None) => true,
        (Some(a_val), Some(b_val)) => a_val == b_val,
        (None, Some(b_val)) => b_val == &UpdatesOn::default(),
        (Some(a_val), None) => a_val == &UpdatesOn::default(),
    }
}

/// Field-level merge: each `state:` key falls back to the parent layer only when
/// this layer leaves it unset, so setting one key on a node does not drop the
/// others configured at a less specific layer (#16135).
impl DefaultTo for Option<ModelState> {
    fn inherit_from(&mut self, parent: &Self) {
        let Some(parent_state) = parent.as_ref() else {
            return;
        };
        let Some(state) = self.as_mut() else {
            *self = Some(parent_state.clone());
            return;
        };
        // destructured so a new `ModelState` field fails to compile until merged here
        let ModelState {
            lag_tolerance,
            require_fresh_data_from,
            evaluate_volatile_sql,
            pre_clone,
            execute_hooks_on_any_reuse,
            compare_unrendered_code,
            ignore_external_modifications,
            compare_selected_columns,
            enabled,
        } = state;
        *lag_tolerance = lag_tolerance
            .take()
            .or_else(|| parent_state.lag_tolerance.clone());
        *require_fresh_data_from = require_fresh_data_from
            .take()
            .or_else(|| parent_state.require_fresh_data_from.clone());
        *evaluate_volatile_sql = evaluate_volatile_sql.or(parent_state.evaluate_volatile_sql);
        *pre_clone = pre_clone.take().or_else(|| parent_state.pre_clone.clone());
        *execute_hooks_on_any_reuse =
            execute_hooks_on_any_reuse.or(parent_state.execute_hooks_on_any_reuse);
        *compare_unrendered_code = compare_unrendered_code.or(parent_state.compare_unrendered_code);
        *ignore_external_modifications =
            ignore_external_modifications.or(parent_state.ignore_external_modifications);
        *compare_selected_columns =
            compare_selected_columns.or(parent_state.compare_selected_columns);
        *enabled = enabled.or(parent_state.enabled);
    }
}

/// Field-level merge, as for [`Option<ModelState>`]: the subset of `state:` keys
/// data tests support merges key by key rather than as a whole object.
impl DefaultTo for Option<DataTestState> {
    fn inherit_from(&mut self, parent: &Self) {
        let Some(parent_state) = parent.as_ref() else {
            return;
        };
        let Some(state) = self.as_mut() else {
            *self = Some(parent_state.clone());
            return;
        };
        let DataTestState {
            require_fresh_data_from,
            evaluate_volatile_sql,
            compare_unrendered_code,
            compare_selected_columns,
            enabled,
        } = state;
        *require_fresh_data_from = require_fresh_data_from
            .take()
            .or_else(|| parent_state.require_fresh_data_from.clone());
        *evaluate_volatile_sql = evaluate_volatile_sql.or(parent_state.evaluate_volatile_sql);
        *compare_unrendered_code = compare_unrendered_code.or(parent_state.compare_unrendered_code);
        *compare_selected_columns =
            compare_selected_columns.or(parent_state.compare_selected_columns);
        *enabled = enabled.or(parent_state.enabled);
    }
}

/// Field-level merge, as for [`Option<ModelState>`], for the `state:` keys seeds support.
impl DefaultTo for Option<SeedState> {
    fn inherit_from(&mut self, parent: &Self) {
        let Some(parent_state) = parent.as_ref() else {
            return;
        };
        let Some(state) = self.as_mut() else {
            *self = Some(parent_state.clone());
            return;
        };
        let SeedState {
            execute_hooks_on_any_reuse,
            ignore_external_modifications,
            enabled,
        } = state;
        *execute_hooks_on_any_reuse =
            execute_hooks_on_any_reuse.or(parent_state.execute_hooks_on_any_reuse);
        *ignore_external_modifications =
            ignore_external_modifications.or(parent_state.ignore_external_modifications);
        *enabled = enabled.or(parent_state.enabled);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schemas::common::FreshnessPeriod;

    #[test]
    fn model_state_eq_defaults_require_fresh_data_from_to_any() {
        let base = ModelState {
            require_fresh_data_from: None,
            lag_tolerance: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        };
        let other = ModelState {
            require_fresh_data_from: Some(UpdatesOn::Any),
            lag_tolerance: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        };

        assert_eq!(base, other);
    }

    #[test]
    fn model_state_eq_keeps_require_fresh_data_from_all_distinct() {
        let base = ModelState {
            require_fresh_data_from: None,
            lag_tolerance: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        };
        let other = ModelState {
            require_fresh_data_from: Some(UpdatesOn::All),
            lag_tolerance: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        };

        assert_ne!(base, other);
    }

    #[test]
    fn model_state_accepts_legacy_execute_hooks_on_reuse_key() {
        let yaml = r#"
execute_hooks_on_reuse: true
"#;
        let state: ModelState = dbt_yaml::from_str(yaml).unwrap();

        assert_eq!(state.execute_hooks_on_any_reuse, Some(true));
    }

    #[test]
    fn compare_unrendered_code_parses_on_models_and_data_tests() {
        let yaml = "compare_unrendered_code: true\n";

        let model_state: ModelState = dbt_yaml::from_str(yaml).unwrap();
        let data_test_state: DataTestState = dbt_yaml::from_str(yaml).unwrap();

        assert_eq!(model_state.compare_unrendered_code, Some(true));
        assert_eq!(data_test_state.compare_unrendered_code, Some(true));
    }

    #[test]
    fn compare_unrendered_code_participates_in_state_eq() {
        let base = ModelState {
            require_fresh_data_from: None,
            lag_tolerance: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        };
        let other = ModelState {
            compare_unrendered_code: Some(true),
            ..base.clone()
        };

        assert_ne!(base, other);

        let base_test = DataTestState {
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            compare_unrendered_code: None,
            compare_selected_columns: None,
            enabled: None,
        };
        let other_test = DataTestState {
            compare_unrendered_code: Some(true),
            ..base_test.clone()
        };

        assert_ne!(base_test, other_test);
    }

    #[test]
    fn compare_selected_columns_parses_on_models_and_data_tests() {
        let yaml = "compare_selected_columns: true\n";
        let model_state: ModelState = dbt_yaml::from_str(yaml).unwrap();
        let data_test_state: DataTestState = dbt_yaml::from_str(yaml).unwrap();
        assert_eq!(model_state.compare_selected_columns, Some(true));
        assert_eq!(data_test_state.compare_selected_columns, Some(true));

        let yaml = "compare_selected_columns: \"true\"\n";
        let model_state: ModelState = dbt_yaml::from_str(yaml).unwrap();
        let data_test_state: DataTestState = dbt_yaml::from_str(yaml).unwrap();
        assert_eq!(model_state.compare_selected_columns, Some(true));
        assert_eq!(data_test_state.compare_selected_columns, Some(true));
    }

    #[test]
    fn compare_selected_columns_participates_in_state_eq() {
        let base = ModelState {
            require_fresh_data_from: None,
            lag_tolerance: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        };
        let other = ModelState {
            compare_selected_columns: Some(true),
            enabled: None,
            ..base.clone()
        };
        assert_ne!(base, other);

        let base_test = DataTestState {
            require_fresh_data_from: None,
            evaluate_volatile_sql: None,
            compare_unrendered_code: None,
            compare_selected_columns: None,
            enabled: None,
        };
        let other_test = DataTestState {
            compare_selected_columns: Some(true),
            enabled: None,
            ..base_test.clone()
        };
        assert_ne!(base_test, other_test);
    }

    #[test]
    fn ignore_external_modifications_parses_and_participates_in_state_eq() {
        let state: ModelState =
            dbt_yaml::from_str("ignore_external_modifications: true\n").unwrap();
        assert_eq!(state.ignore_external_modifications, Some(true));

        let base = ModelState {
            require_fresh_data_from: None,
            lag_tolerance: None,
            evaluate_volatile_sql: None,
            pre_clone: None,
            execute_hooks_on_any_reuse: None,
            compare_unrendered_code: None,
            ignore_external_modifications: None,
            compare_selected_columns: None,
            enabled: None,
        };
        let other = ModelState {
            ignore_external_modifications: Some(true),
            ..base.clone()
        };
        assert_ne!(base, other);
    }

    #[test]
    fn model_freshness_parses_sla_fields() {
        let yaml = r#"
warn_after:
  count: 24
  period: hour
error_after:
  count: 48
  period: hour
filter: "region = 'us'"
loaded_at_field: updated_at
loaded_at_query: "select max(updated_at) from {{ this }}"
"#;
        let freshness: ModelFreshness = dbt_yaml::from_str(yaml).unwrap();

        assert!(freshness.build_after.is_none());
        let warn_after = freshness.warn_after.expect("warn_after should parse");
        assert_eq!(warn_after.count, Some(24));
        assert_eq!(warn_after.period, Some(FreshnessPeriod::hour));
        let error_after = freshness.error_after.expect("error_after should parse");
        assert_eq!(error_after.count, Some(48));
        assert_eq!(error_after.period, Some(FreshnessPeriod::hour));
        assert_eq!(freshness.filter.as_deref(), Some("region = 'us'"));
        assert_eq!(freshness.loaded_at_field.as_deref(), Some("updated_at"));
        assert_eq!(
            freshness.loaded_at_query.as_deref(),
            Some("select max(updated_at) from {{ this }}")
        );
    }

    #[test]
    fn model_freshness_build_after_only_serializes_unchanged() {
        let yaml = r#"
build_after:
  count: 1
  period: day
"#;
        let freshness: ModelFreshness = dbt_yaml::from_str(yaml).unwrap();

        assert!(freshness.warn_after.is_none());
        assert!(freshness.error_after.is_none());
        // SLA fields must not appear when unset.
        assert_eq!(
            dbt_yaml::to_string(&freshness).unwrap(),
            "build_after:\n  count: 1\n  period: day\n  updates_on: null\n"
        );
    }

    #[test]
    fn empty_rule_object_is_not_an_sla() {
        let yaml = r#"
warn_after: {}
"#;
        let freshness: ModelFreshness = dbt_yaml::from_str(yaml).unwrap();
        assert!(freshness.warn_after.is_some());
        assert!(
            !freshness.has_sla(),
            "an empty rule object is equivalent to omitting the key"
        );
    }

    #[test]
    fn for_publication_is_none_without_an_sla() {
        let build_after_only = ModelFreshness {
            build_after: Some(ModelFreshnessRules {
                count: Some(1),
                period: Some(FreshnessPeriod::day),
                updates_on: None,
            }),
            ..Default::default()
        };
        assert!(build_after_only.for_publication().is_none());
        assert!(ModelFreshness::default().for_publication().is_none());
    }

    #[test]
    fn for_publication_clears_build_after_but_keeps_the_sla() {
        let freshness = ModelFreshness {
            build_after: Some(ModelFreshnessRules {
                count: Some(1),
                period: Some(FreshnessPeriod::day),
                updates_on: None,
            }),
            warn_after: Some(FreshnessRules {
                count: Some(12),
                period: Some(FreshnessPeriod::hour),
                invalid_count: None,
            }),
            loaded_at_field: Some("updated_at".to_string()),
            ..Default::default()
        };

        let published = freshness
            .for_publication()
            .expect("has an SLA, so it should publish");

        assert!(
            published.build_after.is_none(),
            "build_after is this project's own scheduling rule and must not leak to a downstream consumer"
        );
        assert_eq!(published.warn_after, freshness.warn_after);
        assert_eq!(published.loaded_at_field, freshness.loaded_at_field);
    }
}
