//! Deserializes a whole `dbt_project.yml`.
//!
//! The functions in [`super`] are generic over the type they build. This one
//! names `DbtProject`, so it lives in its own module.

use std::rc::Rc;

use dbt_common::FsResult;
use dbt_schemas::schemas::project::DbtProject;
use dbt_yaml::Value;
use minijinja::listener::RenderingEventListener;

use super::{MinijinjaContext, into_typed_with_jinja_using};
use crate::jinja_environment::JinjaEnv;

/// [`into_typed_with_jinja`](super::into_typed_with_jinja) for a whole
/// `dbt_project.yml`.
///
/// Deserializes through the non-generic [`DbtProject::from_yml_value_with`], so
/// the crates that load a project share one compiled copy of `DbtProject`'s
/// deserializer. `into_typed_with_jinja::<DbtProject, _>` compiles another
/// copy in each crate that calls it.
pub fn into_dbt_project_with_jinja<S>(
    value: Value,
    should_render_secrets: bool,
    env: &JinjaEnv,
    ctx: &S,
    listeners: &[Rc<dyn RenderingEventListener>],
    dependency_package_name: Option<&str>,
    show_errors_or_warnings: bool,
) -> FsResult<DbtProject>
where
    S: MinijinjaContext,
{
    into_typed_with_jinja_using(
        value,
        should_render_secrets,
        env,
        ctx,
        listeners,
        dependency_package_name,
        show_errors_or_warnings,
        DbtProject::from_yml_value_with,
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use dbt_common::FsError;
    use dbt_schemas::schemas::serde::into_typed_dyn;

    use super::*;
    use crate::serde::into_typed_with_jinja_error;

    /// `into_dbt_project_with_jinja` must build the project that
    /// `into_typed_with_jinja::<DbtProject, _>` builds, and report the same unused keys.
    #[test]
    fn into_dbt_project_with_jinja_matches_into_typed_with_jinja() {
        let yaml = r#"
name: "{{ 'my' ~ '_project' }}"
version: "1.0"
model-paths: ["models"]
models:
  my_project:
    +materialized: "{{ 'table' }}"
    staging:
      +schema: stg
not_a_project_key: 1
"#;
        let env = JinjaEnv::new(minijinja::Environment::new());
        let ctx: BTreeMap<String, minijinja::Value> = BTreeMap::new();
        let value = || dbt_yaml::from_str::<Value>(yaml).unwrap();
        let messages =
            |errors: &[FsError]| errors.iter().map(ToString::to_string).collect::<Vec<_>>();

        let (generic, generic_diagnostics) = into_typed_with_jinja_error(
            value(),
            false,
            &env,
            &ctx,
            &[],
            into_typed_dyn::<DbtProject>,
        )
        .unwrap();
        let (project, diagnostics) = into_typed_with_jinja_error(
            value(),
            false,
            &env,
            &ctx,
            &[],
            DbtProject::from_yml_value_with,
        )
        .unwrap();

        assert_eq!(project.name, "my_project");
        assert_eq!(
            dbt_yaml::to_value(&project).unwrap(),
            dbt_yaml::to_value(&generic).unwrap()
        );
        let recovered = messages(&diagnostics.recovered);
        assert_eq!(recovered.len(), 1, "{recovered:?}");
        assert!(recovered[0].contains("not_a_project_key"), "{recovered:?}");
        assert_eq!(recovered, messages(&generic_diagnostics.recovered));

        let public =
            into_dbt_project_with_jinja(value(), false, &env, &ctx, &[], None, false).unwrap();
        assert_eq!(
            dbt_yaml::to_value(&public).unwrap(),
            dbt_yaml::to_value(&project).unwrap()
        );
    }
}
