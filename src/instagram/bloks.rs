//! Parse only static values in the login response. No upstream expressions run.
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use std::sync::LazyLock;

use super::response::{login_error, marker};
use crate::{Error, Result};

pub const ENTRY: &str = "com.bloks.www.two_step_verification.entrypoint";
static QUOTED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""(?:\\.|[^"\\])*""#).unwrap());

fn literals(s: &str) -> impl Iterator<Item = String> + '_ {
    QUOTED
        .find_iter(s)
        .filter_map(|m| serde_json::from_str::<String>(m.as_str()).ok())
}

pub fn access_context(value: &Value) -> Option<String> {
    for node in value.pointer("/layout/bloks_payload/data")?.as_array()? {
        let d = &node["data"];
        if d["key"] != "CAA_ACCOUNT_ACCESS_CONTEXT:aac" {
            continue;
        }
        if let Some(v) = d["initial"].as_str().filter(|s| !s.is_empty()) {
            return Some(v.into());
        }
        if let Some(s) = d["initial_lispy"].as_str()
            && let Some(v) = literals(s).find(|s| !s.is_empty())
        {
            return Some(v);
        }
    }
    None
}

fn expression(value: &str) -> Option<&str> {
    let mut depth = 0u8;
    let (mut quoted, mut escaped) = (false, false);
    for (i, b) in value.bytes().enumerate() {
        if quoted {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                quoted = false;
            }
        } else {
            match b {
                b'"' => quoted = true,
                b'(' if depth < 64 => depth += 1,
                b'(' => return None,
                b')' => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(&value[..=i]);
                    }
                }
                _ => {}
            }
        }
    }
    None
}
fn parts(text: &str) -> Option<Vec<&str>> {
    let mut body = text.strip_prefix('(')?.strip_suffix(')')?.trim_ascii();
    let mut out = Vec::new();
    while !body.is_empty() {
        let s = match body.as_bytes()[0] {
            b'(' => expression(body)?,
            b'"' => QUOTED.find(body).filter(|m| m.start() == 0)?.as_str(),
            _ => {
                &body[..body
                    .find(|c: char| c.is_ascii_whitespace() || matches!(c, '(' | ')' | '"'))
                    .unwrap_or(body.len())]
            }
        };
        if s.is_empty() || out.len() >= 2048 {
            return None;
        }
        out.push(s);
        body = body[s.len()..].trim_ascii_start();
    }
    Some(out)
}
const CONTEXT: &str = "two_step_verification_context";
fn from_map(mut text: &str) -> Option<String> {
    for _ in 0..8 {
        let items = parts(text)?;
        if items.len() != 3 || items[0] != "f4i" {
            return None;
        }
        let keys = parts(items[1])?;
        let vals = parts(items[2])?;
        if keys.len() != vals.len() || keys.first() != Some(&"dkc") || vals.first() != Some(&"dkc")
        {
            return None;
        }
        let mut nested = None;
        for (k, v) in keys.into_iter().zip(vals).skip(1) {
            match serde_json::from_str::<String>(k).ok().as_deref() {
                Some(CONTEXT) => {
                    return serde_json::from_str::<String>(v)
                        .ok()
                        .filter(|s| !s.is_empty());
                }
                Some("server_params") => nested = Some(v),
                _ => {}
            }
        }
        text = nested?;
    }
    None
}
pub fn two_step(v: &Value) -> Option<String> {
    fn visit(v: &Value, depth: u8) -> Option<String> {
        if depth > 32 {
            return None;
        }
        match v {
            Value::Object(m) => v[CONTEXT]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from)
                .or_else(|| m.values().find_map(|v| visit(v, depth + 1))),
            Value::Array(a) => a.iter().find_map(|v| visit(v, depth + 1)),
            Value::String(s) => {
                if s.len() < 10000
                    && s.contains(CONTEXT)
                    && let Ok(embedded) = serde_json::from_str::<Value>(s)
                    && !embedded.is_string()
                    && let Some(result) = visit(&embedded, depth + 1)
                {
                    return Some(result);
                }
                for tail in s.split(&format!("\"{ENTRY}\"")).skip(1) {
                    let segment = tail.split("com.bloks.").next()?;
                    if let Some(start) = segment.find("(f4i")
                        && let Some(map) = expression(&segment[start..])
                        && let Some(result) = from_map(map)
                    {
                        return Some(result);
                    }
                }
                None
            }
            _ => None,
        }
    }
    visit(v, 0)
}

fn invalid() -> Error {
    login_error("invalid_login_response")
}
fn object(v: Value) -> Result<Value> {
    let v = if let Value::String(s) = v {
        serde_json::from_str(&s).map_err(|_| invalid())?
    } else {
        v
    };
    v.is_object().then_some(v).ok_or_else(invalid)
}

pub struct Reply {
    pub status: u16,
    pub value: Value,
    pub headers: HeaderMap,
}
impl Reply {
    pub fn parse(status: u16, mut headers: HeaderMap, raw: &[u8]) -> Result<Self> {
        let mut v = object(serde_json::from_slice(raw).map_err(|_| invalid())?)?;
        let mut payload = v
            .get_mut("payload")
            .map(Value::take)
            .filter(|p| !p.is_null());
        if payload.is_none()
            && let Some(action) = v
                .pointer("/layout/bloks_payload/action")
                .and_then(Value::as_str)
        {
            for s in literals(action) {
                let Ok(candidate) = serde_json::from_str::<Value>(&s) else {
                    continue;
                };
                if candidate["login_response"].is_null() {
                    continue;
                }
                if payload.as_ref().is_some_and(|old| old != &candidate) {
                    return Err(invalid());
                }
                payload = Some(candidate);
            }
        }
        if let Some(wrapper) = payload {
            v = object(wrapper)?;
            if let Some(h) = v.get_mut("headers").filter(|v| !v.is_null()) {
                let obj = object(h.take())?;
                for (name, value) in obj.as_object().unwrap() {
                    if let Some(s) = value.as_str() {
                        let name =
                            HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?;
                        let value = HeaderValue::from_str(s).map_err(|_| invalid())?;
                        headers.insert(name, value);
                    }
                }
            }
            if let Some(inner) = v.get_mut("login_response").filter(|v| !v.is_null()) {
                v = object(inner.take())?;
            }
        }
        Ok(Self {
            status,
            headers,
            value: v,
        })
    }
    pub fn ok(self) -> Result<Self> {
        if self.status != 200 || self.value["status"] == "fail" || !self.value["errors"].is_null() {
            if marker(
                &self.value,
                &["bad_password", "invalid_user", "invalid_credentials"],
            ) {
                return Err(login_error("login_rejected"));
            }
            return Err(invalid());
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn static_nested_context_with_untrusted_input() {
        let expression = format!(
            r#"(action "{ENTRY}" (f4i (dkc "server_params") (dkc (f4i (dkc "two_step_verification_context") (dkc "fixture-context")))))"#
        );
        assert_eq!(
            two_step(&json!({"layout":{"action":expression}})).as_deref(),
            Some("fixture-context")
        );
        assert!(two_step(&json!(expression.replace(ENTRY, "some.other.action"))).is_none());
        assert!(
            two_step(&json!(
                expression.replace("\"fixture-context\"", "(call code)")
            ))
            .is_none()
        );
    }
    #[test]
    fn nested_headers_and_ambiguous_results() {
        let a=json!({"login_response":"{\"status\":\"ok\"}","headers":{"ig-set-authorization":"Bearer IGT:2:fixture"}}).to_string();
        let literal = json!(a).to_string();
        let raw = json!({"layout":{"bloks_payload":{"action":format!("(action {literal})")}}})
            .to_string();
        let result = Reply::parse(200, HeaderMap::new(), raw.as_bytes())
            .unwrap()
            .ok()
            .unwrap();
        assert_eq!(
            result.headers["ig-set-authorization"],
            "Bearer IGT:2:fixture"
        );
        let raw=json!({"layout":{"bloks_payload":{"action":format!("(action {literal} {})",literal.replace("fixture","other"))}}}).to_string();
        assert!(Reply::parse(200, HeaderMap::new(), raw.as_bytes()).is_err());
    }
}
