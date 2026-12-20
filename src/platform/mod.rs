pub mod normalize;
pub mod resolve;

use serde_json::Value;

pub fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

pub fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

pub fn integer(value: &Value) -> i64 {
    if let Some(s) = value.as_str() {
        return s.parse().unwrap_or(0);
    }
    value
        .as_i64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|v| *v < i64::MAX as f64 && *v >= i64::MIN as f64)
                .map(|v| v as i64)
        })
        .unwrap_or(0)
}

fn first<const N: usize>(values: [&Value; N]) -> &Value {
    values
        .into_iter()
        .find(|v| !v.is_null() && v.as_str() != Some(""))
        .unwrap_or(&Value::Null)
}

mod service;
pub use service::Service;
#[cfg(test)]
mod tests;
