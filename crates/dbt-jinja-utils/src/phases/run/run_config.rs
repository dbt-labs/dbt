//! Module for the parse config object to be used during parsing

use indexmap::IndexMap;
use std::{
    collections::{BTreeMap, HashSet},
    rc::Rc,
    sync::Arc,
};

use dbt_schemas::jinja_node::LazyNodeContext;

use dbt_common::{
    CodeLocationWithFile, ErrorCode, fs_err, tracing::dbt_emit::emit_warn_log_from_fs_error,
};
use minijinja::{
    Error as MinijinjaError, ErrorKind as MinijinjaErrorKind, State, Value,
    arg_utils::ArgParser,
    listener::RenderingEventListener,
    value::{Enumerator, Object},
};

use crate::phases::utils::probe_static_analysis_config_read;

/// A struct that represents a runtime config object to be used during runtime
// TODO(anna): I would like this to be an IndexMap<String, Value>, which requires a change to dbt-jinja
#[derive(Debug, Clone)]
pub struct RunConfig {
    /// The `config` entry from `model` (converted from a ManifestModelConfig value)
    pub model_config: IndexMap<String, Value>,
    /// The node-backed `model` dictionary. `config.model` is an alias of it, so
    /// `model.update(...)` is visible here too.
    pub model: Arc<LazyNodeContext>,
    /// Set of valid config field names for this config type
    pub valid_keys: HashSet<String>,
}

impl Object for RunConfig {
    /// Make config callable as {{ config(...) }} - returns empty string at runtime
    /// since config blocks have already been processed during parse/compile phase
    fn call(
        self: &Arc<Self>,
        _state: &State<'_, '_>,
        _args: &[Value],
        _listeners: &[Rc<dyn RenderingEventListener>],
    ) -> Result<Value, MinijinjaError> {
        Ok(Value::from(""))
    }

    /// Get the value of a key from the config
    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        if key.as_str().unwrap() == "model" {
            // Every access returns a new alias of `model`, whose nested maps keep their original
            // values (see `LazyNodeContext::original_alias`). Top-level keys are shared, so a
            // `model.update(...)` is visible here. `config.model is sameas model`, and even
            // `config.model is sameas config.model`, are false, as they were when each access
            // built a new wrapper.
            // TODO(LazyNodeContext): In dbt-core, `config.model` is one object, so `config.model is sameas
            // config.model` is true. Return one alias if that change is accepted; see also
            // `LazyNodeContext::alias`.
            return Some(Value::from_object(self.model.original_alias()));
        }
        self.model_config.get(key.as_str().unwrap()).cloned()
    }

    fn call_method(
        self: &Arc<Self>,
        state: &State<'_, '_>,
        name: &str,
        args: &[Value],
        _listeners: &[Rc<dyn RenderingEventListener>],
    ) -> Result<Value, MinijinjaError> {
        match name {
            // At runtime, this will return the value of the config variable if it exists
            // If not found in config, checks config.meta for the key
            "get" => {
                let mut args = ArgParser::new(args, None);
                let name: String = args.get("name")?;
                probe_static_analysis_config_read(&name);
                let default = args
                    .get_optional::<Value>("default")
                    .unwrap_or_else(|| Value::from(None::<Option<String>>));

                match self.model_config.get(&name) {
                    Some(val) if !val.is_none() => Ok(val.clone()),
                    _ => {
                        // Check if key exists in meta and warn if it's a custom config
                        if let Some(meta_value) = self.model_config.get("meta") {
                            if let Some(meta_obj) = meta_value.as_object() {
                                if let Some(value) = meta_obj.get_value(&Value::from(name.clone()))
                                {
                                    if !value.is_none() && !self.valid_keys.contains(&name) {
                                        // Emit warning with location information
                                        let span = state.current_span();
                                        let path = state.current_path();
                                        let location = CodeLocationWithFile::new(
                                            span.start_line,
                                            span.start_col,
                                            span.start_offset,
                                            path.clone(),
                                        );
                                        let error = fs_err!(
                                            ErrorCode::Generic,
                                            "The key '{}' was not found using config.get('{}'), but was detected as a custom config under 'meta'. \
                                            Please use config.meta_get('{}') or config.meta_require('{}') instead of config.get('{}') \
                                            to access the custom config value if intended.",
                                            name, name, name, name, name
                                        ).with_location(location);
                                        emit_warn_log_from_fs_error(error);
                                    }
                                }
                            }
                        }
                        // Always return default, don't return meta values
                        Ok(default)
                    }
                }
            }
            // At runtime, this just returns an empty string
            "set" => {
                let mut args = ArgParser::new(args, None);
                let _: String = args.get("name")?;
                Ok(Value::from(""))
            }
            // At runtime, this will throw an error if the config required does not exist
            // If not found in config, checks config.meta for the key
            "require" => {
                let mut args = ArgParser::new(args, None);
                let name: String = args.get("name")?;
                probe_static_analysis_config_read(&name);

                // First, try to get the value from model_config.<key>
                match self.model_config.get(&name) {
                    Some(val) if !val.is_none() => Ok(val.clone()),
                    _ => {
                        // Check if key exists in meta and warn if it's a custom config
                        if let Some(meta_value) = self.model_config.get("meta") {
                            if let Some(meta_obj) = meta_value.as_object() {
                                if let Some(value) = meta_obj.get_value(&Value::from(name.clone()))
                                {
                                    if !value.is_none() && !self.valid_keys.contains(&name) {
                                        // Emit warning with location information
                                        let span = state.current_span();
                                        let path = state.current_path();
                                        let location = CodeLocationWithFile::new(
                                            span.start_line,
                                            span.start_col,
                                            span.start_offset,
                                            path.clone(),
                                        );
                                        let error = fs_err!(
                                            ErrorCode::Generic,
                                            "The key '{}' was not found using config.require('{}'), but was detected as a custom config under 'meta'. \
                                            Please use config.meta_get('{}') or config.meta_require('{}') instead of config.require('{}') \
                                            to access the custom config value if intended.",
                                            name, name, name, name, name
                                        ).with_location(location);
                                        emit_warn_log_from_fs_error(error);
                                    }
                                }
                            }
                        }
                        // Always throw an error, don't return meta values
                        Err(MinijinjaError::new(
                            MinijinjaErrorKind::InvalidOperation,
                            format!("Required config key '{}' not found in config", name),
                        ))
                    }
                }
            }
            "persist_relation_docs" => {
                let default_value = Value::from(BTreeMap::<String, Value>::new());
                let persist_docs = match self.model_config.get("persist_docs") {
                    Some(val) if !val.is_none() => val,
                    _ => &default_value,
                };
                let persist_docs_map = match persist_docs.as_object() {
                    Some(obj) => obj,
                    None => {
                        return Err(MinijinjaError::new(
                            MinijinjaErrorKind::InvalidOperation,
                            "persist_docs must be a dictionary".to_string(),
                        ));
                    }
                };

                Ok(persist_docs_map
                    .get_value(&Value::from("relation"))
                    .unwrap_or_else(|| Value::from(false)))
            }
            "persist_column_docs" => {
                let default_value = Value::from(BTreeMap::<String, Value>::new());
                let persist_docs = match self.model_config.get("persist_docs") {
                    Some(val) if !val.is_none() => val,
                    _ => &default_value,
                };
                let persist_docs_map = match persist_docs.as_object() {
                    Some(obj) => obj,
                    None => {
                        return Err(MinijinjaError::new(
                            MinijinjaErrorKind::InvalidOperation,
                            "persist_docs must be a dictionary".to_string(),
                        ));
                    }
                };

                Ok(persist_docs_map
                    .get_value(&Value::from("columns"))
                    .unwrap_or_else(|| Value::from(false)))
            }
            // New method that only checks config.meta
            "meta_get" => {
                let mut args = ArgParser::new(args, None);
                let name: String = args.get("name")?;
                let default = args
                    .get_optional::<Value>("default")
                    .unwrap_or_else(|| Value::from(None::<Option<String>>));

                // Only check model_config.meta.<key>
                if let Some(meta_value) = self.model_config.get("meta") {
                    if let Some(meta_obj) = meta_value.as_object() {
                        if let Some(value) = meta_obj.get_value(&Value::from(name)) {
                            if !value.is_none() {
                                return Ok(value);
                            }
                        }
                    }
                }
                Ok(default)
            }
            // New method that only checks config.meta and requires the key
            "meta_require" => {
                let mut args = ArgParser::new(args, None);
                let name: String = args.get("name")?;

                // Only check model_config.meta.<key>
                if let Some(meta_value) = self.model_config.get("meta") {
                    if let Some(meta_obj) = meta_value.as_object() {
                        if let Some(value) = meta_obj.get_value(&Value::from(name.clone())) {
                            if !value.is_none() {
                                return Ok(value);
                            }
                        }
                    }
                }
                // If not found in meta, throw an error
                Err(MinijinjaError::new(
                    MinijinjaErrorKind::InvalidOperation,
                    format!("Required config key '{}' not found in config.meta", name),
                ))
            }
            _ => Err(MinijinjaError::new(
                MinijinjaErrorKind::UnknownMethod,
                format!("Unknown method on parse: {name}"),
            )),
        }
    }

    fn enumerate(self: &Arc<Self>) -> Enumerator {
        let keys = self
            .model_config
            .keys()
            .map(|k| Value::from(k.to_string()))
            .collect::<Vec<_>>();
        Enumerator::Iter(Box::new(keys.into_iter()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbt_common::tracing::dbt_metrics::{FusionMetricKey, NamedProbe};
    use dbt_tracing::{
        TelemetryOutputFlags,
        emit::create_root_info_span,
        init::create_tracing_subcriber_with_layer,
        metrics::get_metric,
        test_support::mocks::{MockDynSpanEvent, test_data_layer},
    };
    use minijinja::Environment;

    fn config() -> RunConfig {
        let model = dbt_schemas::schemas::DbtModel::default();
        RunConfig {
            model_config: IndexMap::from([
                ("static_analysis".to_string(), Value::from("strict")),
                ("materialized".to_string(), Value::from("view")),
            ]),
            model: Arc::new(LazyNodeContext::from_node(
                Arc::new(model),
                dbt_schemas::schemas::serialization_utils::SerializationMode::OmitNone,
            )),
            valid_keys: HashSet::new(),
        }
    }

    /// Renders the template under a root span and reads the probe counter.
    fn static_analysis_reads(template: &str) -> u64 {
        let subscriber = create_tracing_subcriber_with_layer(
            tracing::level_filters::LevelFilter::TRACE,
            test_data_layer(1, None, false, std::iter::empty(), std::iter::empty()),
            &[],
        )
        .expect("test tracing subscriber should be valid");
        // Metrics are stored on the root span, so run inside one.
        tracing::subscriber::with_default(subscriber, || {
            let _root = create_root_info_span(MockDynSpanEvent {
                name: "root".to_string(),
                flags: TelemetryOutputFlags::ALL,
                ..Default::default()
            })
            .entered();
            let context = BTreeMap::from([("config", Value::from_object(config()))]);
            Environment::new()
                .render_str(template, context, &[])
                .expect("template should render");
            get_metric(FusionMetricKey::CompatibilityProbe(
                NamedProbe::StaticAnalysisConfigRead.into(),
            ))
        })
    }

    #[test]
    fn probe_counts_each_get_and_require_of_static_analysis() {
        assert_eq!(
            static_analysis_reads(
                "{{ config.get('static_analysis') }}\
                 {{ config.get('static_analysis', 'off') }}\
                 {{ config.require('static_analysis') }}"
            ),
            3
        );
    }

    #[test]
    fn probe_ignores_other_keys() {
        assert_eq!(
            static_analysis_reads(
                "{{ config.get('materialized') }}{{ config.require('materialized') }}"
            ),
            0
        );
    }
}
