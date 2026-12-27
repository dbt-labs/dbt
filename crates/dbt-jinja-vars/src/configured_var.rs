//! Configured Var is a function that resolves a var in the current package's namespace

use std::{collections::BTreeMap, rc::Rc, sync::Arc};

use crate::DbtVars;
use indexmap::IndexMap;

use minijinja::{
    Error, ErrorKind, State, Value, constants::TARGET_PACKAGE_NAME,
    listener::RenderingEventListener, value::Object,
};

use crate::VarFunction;
use crate::cli_value::cli_var_value_to_minijinja;

/// A struct that represent a var object to be used in configuration contexts
#[derive(Clone, Debug)]
pub struct ConfiguredVar {
    vars: BTreeMap<String, IndexMap<String, DbtVars>>,
    cli_vars: BTreeMap<String, dbt_yaml::Value>,
    /// Package namespace, when the context has no `TARGET_PACKAGE_NAME` key to read it from.
    package_name: Option<String>,
}

// Similar to Var, but handling package specific vars
// see https://github.com/dbt-labs/dbt-core/blob/9f2b9b6d9cc5c93b5178eb209179b2f3a81cdb8e/core/dbt/context/configured.py#L34
impl ConfiguredVar {
    pub fn new(
        vars: BTreeMap<String, IndexMap<String, DbtVars>>,
        cli_vars: BTreeMap<String, dbt_yaml::Value>,
    ) -> Self {
        Self {
            vars,
            cli_vars,
            package_name: None,
        }
    }

    /// Returns a copy whose package namespace does not depend on a Jinja context key.
    pub fn bind_package(&self, package_name: impl Into<String>) -> Self {
        Self {
            package_name: Some(package_name.into()),
            ..self.clone()
        }
    }

    /// Returns a copy whose CLI vars are extended by `overrides`; override keys win.
    pub fn with_cli_overrides(&self, overrides: &BTreeMap<String, dbt_yaml::Value>) -> Self {
        let mut var = self.clone();
        var.cli_vars.extend(
            overrides
                .iter()
                .map(|(key, val)| (key.clone(), val.clone())),
        );
        var
    }

    fn package_name(&self, state: &State<'_, '_>, var_name: &str) -> Result<String, Error> {
        self.package_name
            .clone()
            .or_else(|| {
                state
                    .lookup(TARGET_PACKAGE_NAME, &[])
                    .and_then(|value| value.as_str().map(str::to_string))
            })
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::InvalidOperation,
                    format!(
                        "'TARGET_PACKAGE_NAME' should be set. Missing in configured var context while looking up var: {var_name}"
                    ),
                )
            })
    }
}

impl VarFunction for ConfiguredVar {
    fn contains_var(&self, state: &State<'_, '_>, var_name: &str) -> Result<bool, Error> {
        if self.cli_vars.contains_key(var_name) {
            return Ok(true);
        }
        let package_name = self.package_name(state, var_name)?;
        let vars_lookup = self.vars.get(&package_name).ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidOperation,
                format!("Package vars should be initialized for package: {package_name}"),
            )
        })?;
        Ok(vars_lookup.contains_key(var_name))
    }

    fn call_as_function(
        &self,
        state: &State<'_, '_>,
        var_name: String,
        default_value: Option<Value>,
    ) -> Result<Value, Error> {
        // 1. CLI vars
        if let Some(value) = self.cli_vars.get(&var_name) {
            return Ok(cli_var_value_to_minijinja(value));
        }
        // 2. Check if this is dbt_project.yml parsing
        let package_name = self.package_name(state, &var_name)?;
        if package_name == "dbt_project.yml" {
            if let Some(default_value) = default_value {
                return Ok(default_value);
            } else {
                return Err(Error::new(
                    ErrorKind::InvalidOperation,
                    format!("Missing default value for var in dbt_project.yml: {var_name}"),
                ));
            }
        }

        // 3. Package vars
        let vars_lookup = self.vars.get(&package_name).ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidOperation,
                format!("Package vars should be initialized for package: {package_name}"),
            )
        })?;
        if let Some(var) = vars_lookup.get(&var_name) {
            Ok(Value::from_serialize(var))
        } else if let Some(default_value) = default_value {
            Ok(default_value)
        } else if state.lookup("this", &[]).is_none() {
            // if parsing config and var is missing, throw an error
            Err(Self::missing_var_error(
                &package_name,
                &var_name,
                vars_lookup,
            ))
        } else if let Some(execute) = state.lookup("execute", &[]).map(|v| v.is_true()) {
            if !execute {
                // if parsing a model and var is missing, return none
                Ok(Value::from(()))
            } else {
                // if compiling a model and var is missing, throw an error
                Err(Self::missing_var_error(
                    &package_name,
                    &var_name,
                    vars_lookup,
                ))
            }
        } else {
            Err(Error::new(
                // TODO: make another error type for this
                ErrorKind::InvalidOperation,
                "No execute var found in state",
            ))
        }
    }
}

impl Object for ConfiguredVar {
    fn call(
        self: &Arc<Self>,
        state: &State<'_, '_>,
        args: &[Value],
        listeners: &[Rc<dyn RenderingEventListener>],
    ) -> Result<Value, Error> {
        self.call_impl(state, args, listeners)
    }

    fn call_method(
        self: &Arc<Self>,
        state: &State<'_, '_>,
        method: &str,
        args: &[Value],
        listeners: &[Rc<dyn RenderingEventListener>],
    ) -> Result<Value, Error> {
        self.call_method_impl(state, method, args, listeners)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use minijinja::constants::TARGET_PACKAGE_NAME;
    use minijinja::value::Value as MinijinjaValue;

    fn make_env_with_var() -> minijinja::Environment<'static> {
        let mut env = minijinja::Environment::new();

        // Mirror Fusion's global Jinja context: dbt projects frequently use
        // Python-ish constants (capitalized) like `None`.
        env.add_global("None", MinijinjaValue::from(()));
        env.add_global("True", MinijinjaValue::from(true));
        env.add_global("False", MinijinjaValue::from(false));

        // Provide the current package name so ConfiguredVar can look up the vars namespace.
        env.add_global(TARGET_PACKAGE_NAME, MinijinjaValue::from("my_new_project"));

        // Provide an empty vars namespace for this package (required by ConfiguredVar).
        let mut vars: BTreeMap<String, IndexMap<String, DbtVars>> = BTreeMap::new();
        vars.insert("my_new_project".to_string(), IndexMap::new());

        let cli_vars = BTreeMap::new();
        env.add_global(
            "var",
            MinijinjaValue::from_object(ConfiguredVar::new(vars, cli_vars)),
        );
        env
    }

    #[test]
    fn var_default_keyword_none_is_treated_as_none() {
        let env = make_env_with_var();
        let template = env
            .template_from_str(
                "{% set x = var('x', default=None) %}{% if x is not none %}NOT{% else %}NONE{% endif %}",
            )
            .unwrap();

        let rendered = template.render(minijinja::context!(), &[]).unwrap();
        assert_eq!(rendered, "NONE");
    }

    #[test]
    fn var_default_keyword_string_is_used_when_var_missing() {
        let env = make_env_with_var();
        let template = env
            .template_from_str("{{ var('x', default='abc') }}")
            .unwrap();

        let rendered = template.render(minijinja::context!(), &[]).unwrap();
        assert_eq!(rendered, "abc");
    }

    #[test]
    fn var_default_positional_string_is_used_when_var_missing() {
        let env = make_env_with_var();
        let template = env.template_from_str("{{ var('x', 'abc') }}").unwrap();

        let rendered = template.render(minijinja::context!(), &[]).unwrap();
        assert_eq!(rendered, "abc");
    }

    #[test]
    fn var_default_positional_map_is_used_when_var_missing() {
        let env = make_env_with_var();
        let template = env
            .template_from_str("{{ var('config', {'materialized': 'table'}).materialized }}")
            .unwrap();

        let rendered = template.render(minijinja::context!(), &[]).unwrap();
        assert_eq!(rendered, "table");
    }

    #[test]
    fn var_default_positional_map_with_default_key_is_used_as_map() {
        let env = make_env_with_var();
        let template = env
            .template_from_str("{{ var('thresholds', {'default': 10, 'prod': 100}).prod }}")
            .unwrap();

        let rendered = template.render(minijinja::context!(), &[]).unwrap();
        assert_eq!(rendered, "100");
    }

    #[test]
    fn var_unknown_keyword_argument_errors() {
        let env = make_env_with_var();
        let template = env
            .template_from_str("{{ var('x', default='abc', defualt=5) }}")
            .unwrap();

        assert!(template.render(minijinja::context!(), &[]).is_err());
    }

    #[test]
    fn var_extra_positional_argument_errors() {
        let env = make_env_with_var();
        let template = env
            .template_from_str("{{ var('x', 'abc', 'extra') }}")
            .unwrap();

        let err = template.render(minijinja::context!(), &[]).unwrap_err();
        assert!(
            err.to_string().contains("positional arguments"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn var_default_keyword_undefined_is_used_when_var_missing() {
        let env = make_env_with_var();
        let template = env
            .template_from_str(
                "{% set x = var('x', default=missing_thing) %}{% if x is undefined %}UNDEFINED{% else %}DEFINED{% endif %}",
            )
            .unwrap();

        let rendered = template.render(minijinja::context!(), &[]).unwrap();
        assert_eq!(rendered, "UNDEFINED");
    }

    #[test]
    fn var_default_positional_map_with_none_default_key_is_used_as_map() {
        let env = make_env_with_var();
        let template = env
            .template_from_str("{% set x = var('x', {'default': None, 'prod': 100}) %}{{ x.prod }}")
            .unwrap();

        let rendered = template.render(minijinja::context!(), &[]).unwrap();
        assert_eq!(rendered, "100");
    }

    #[test]
    fn var_name_and_default_keyword_arguments() {
        let env = make_env_with_var();
        let template = env
            .template_from_str("{{ var(name='x', default='abc') }}")
            .unwrap();

        let rendered = template.render(minijinja::context!(), &[]).unwrap();
        assert_eq!(rendered, "abc");
    }

    #[test]
    fn cli_var_unquoted_date_scalar_supports_strftime() {
        let env = make_env_with_var();
        let cli_vars: BTreeMap<String, dbt_yaml::Value> =
            dbt_yaml::from_str("start_date: 2026-08-03\n").unwrap();

        let mut vars: BTreeMap<String, IndexMap<String, DbtVars>> = BTreeMap::new();
        vars.insert("my_new_project".to_string(), IndexMap::new());

        let mut env_with_vars = env;
        env_with_vars.add_global(
            "var",
            MinijinjaValue::from_object(ConfiguredVar::new(vars, cli_vars)),
        );

        let template = env_with_vars
            .template_from_str("{{ var('start_date').strftime('%Y%m') }}")
            .unwrap();
        let rendered = template.render(minijinja::context!(), &[]).unwrap();
        assert_eq!(rendered, "202608");
    }

    #[test]
    fn var_has_var() {
        let env = make_env_with_var();
        let template = env
            .template_from_str("{{ var.has_var('somevar') }}")
            .unwrap();

        let rendered = template.render(minijinja::context!(), &[]).unwrap();
        assert_eq!(rendered, "False");
    }

    #[test]
    fn var_has_var_sees_package_cli_and_override_vars() {
        let mut vars: BTreeMap<String, IndexMap<String, DbtVars>> = BTreeMap::new();
        vars.insert(
            "my_new_project".to_string(),
            dbt_yaml::from_str("p: 1\n").unwrap(),
        );
        let cli_vars: BTreeMap<String, dbt_yaml::Value> = dbt_yaml::from_str("c: 2\n").unwrap();
        let overrides: BTreeMap<String, dbt_yaml::Value> = dbt_yaml::from_str("o: 3\n").unwrap();

        let mut env = make_env_with_var();
        env.add_global(
            "var",
            MinijinjaValue::from_object(
                ConfiguredVar::new(vars, cli_vars).with_cli_overrides(&overrides),
            ),
        );

        let template = env
            .template_from_str(
                "{{ var.has_var('p') }}{{ var.has_var('c') }}{{ var.has_var('o') }}{{ var.has_var('missing') }}",
            )
            .unwrap();
        let rendered = template.render(minijinja::context!(), &[]).unwrap();
        assert_eq!(rendered, "TrueTrueTrueFalse");
    }

    /// Build an environment where the project vars are parsed directly from a
    /// YAML snippet — the same path taken when loading `dbt_project.yml`. This
    /// is important for the null-var tests: constructing `DbtVars` by hand would
    /// bypass the deserialization bug being tested.
    fn make_env_with_yaml_vars(vars_yaml: &str) -> minijinja::Environment<'static> {
        let parsed: IndexMap<String, DbtVars> = dbt_yaml::from_str(vars_yaml).unwrap();

        let mut vars: BTreeMap<String, IndexMap<String, DbtVars>> = BTreeMap::new();
        vars.insert("my_new_project".to_string(), parsed);

        let mut env = minijinja::Environment::new();
        env.add_global("None", MinijinjaValue::from(()));
        env.add_global("True", MinijinjaValue::from(true));
        env.add_global("False", MinijinjaValue::from(false));
        env.add_global(TARGET_PACKAGE_NAME, MinijinjaValue::from("my_new_project"));
        env.add_global(
            "var",
            MinijinjaValue::from_object(ConfiguredVar::new(vars, BTreeMap::new())),
        );
        env
    }

    /// A var defined as a bare YAML null (`key:`) must be visible to Jinja as
    /// `none`, so that `var('x') is none` evaluates to true.
    /// Regression test for the bug where YAML null was misdeserialized as
    /// `DbtVars::Vars({})` and rendered as `{}` in Jinja.
    #[test]
    fn yaml_null_var_is_jinja_none() {
        let env = make_env_with_yaml_vars("inc_ref_date_override:\n");
        let template = env
            .template_from_str(
                "{% if var('inc_ref_date_override') is none %}NONE{% else %}NOT NONE{% endif %}",
            )
            .unwrap();

        let rendered = template.render(minijinja::context!(), &[]).unwrap();
        assert_eq!(rendered, "NONE");
    }

    /// The `== None` equality check (Python-style, capital N) must also work,
    /// because that is what `delete_by_period.sql` actually uses.
    #[test]
    fn yaml_null_var_equals_none_global() {
        let env = make_env_with_yaml_vars("inc_ref_date_override:\n");
        let template = env
            .template_from_str(
                "{% if var('inc_ref_date_override') == None %}NONE{% else %}NOT NONE{% endif %}",
            )
            .unwrap();

        let rendered = template.render(minijinja::context!(), &[]).unwrap();
        assert_eq!(rendered, "NONE");
    }
}
