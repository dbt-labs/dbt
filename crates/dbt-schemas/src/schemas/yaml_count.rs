/// Parse an integer, an integer string, or a whole-number float (`2.0` -> `2`).
pub(crate) fn yaml_value_to_i64(value: &dbt_yaml::Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|s| s.parse::<i64>().ok()))
        .or_else(|| yaml_value_as_f64(value).and_then(whole_f64_to_i64))
}

/// When `count` is a non-integer number such as `1.5`, return that value for diagnostics.
pub(crate) fn yaml_non_whole_count(value: &dbt_yaml::Value) -> Option<String> {
    if yaml_value_to_i64(value).is_some() {
        return None;
    }
    if let Some(n) = value.as_f64() {
        return Some(format_freshness_count_number(n, value));
    }
    let s = value.as_str()?;
    s.parse::<f64>()
        .ok()
        .is_some_and(|f| f.is_finite())
        .then_some(s.to_string())
}

fn yaml_value_as_f64(value: &dbt_yaml::Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|s| s.parse::<f64>().ok()))
}

fn whole_f64_to_i64(f: f64) -> Option<i64> {
    if !f.is_finite() || f.fract() != 0.0 {
        return None;
    }
    if f < i64::MIN as f64 || f >= 2_f64.powi(63) {
        return None;
    }
    let i = f as i64;
    (i as f64 == f).then_some(i)
}

fn format_freshness_count_number(n: f64, value: &dbt_yaml::Value) -> String {
    if let dbt_yaml::Value::Number(number, _) = value {
        number.to_string()
    } else {
        n.to_string()
    }
}
