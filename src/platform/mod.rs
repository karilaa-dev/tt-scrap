pub mod normalize;
pub mod resolve;
pub(crate) mod routes;

use serde_json::Value;

pub fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

#[inline]
pub fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

#[inline]
pub(crate) fn fast_i64_str(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    if !bytes.is_empty() && bytes.len() <= 18 {
        let mut n = 0i64;
        let mut ok = true;
        for &b in bytes {
            let d = b.wrapping_sub(b'0');
            if d > 9 {
                ok = false;
                break;
            }
            n = n * 10 + i64::from(d);
        }
        if ok {
            return Some(n);
        }
    }
    s.parse().ok()
}

#[inline]
pub fn integer(value: &Value) -> i64 {
    match value {
        Value::Number(n) => {
            if let Some(v) = fast_i64_str(n.as_str()) {
                return v;
            }
            n.as_f64()
                .filter(|v| *v < i64::MAX as f64 && *v >= i64::MIN as f64)
                .map_or(0, |v| v as i64)
        }
        Value::String(s) => fast_i64_str(s).unwrap_or(0),
        _ => 0,
    }
}

#[inline]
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
