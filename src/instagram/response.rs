//! Only explicit, complete API responses can change account health.
use crate::{Error, Result, net::header};
use reqwest::header::HeaderMap;
use serde_json::{Map, Value};
use std::time::Duration;

pub fn login_error(code: &'static str) -> Error {
    Error::new(
        code,
        "Instagram account login failed; check account status before retrying",
        502,
    )
}

pub(super) fn retry_delay(value: &str) -> Duration {
    let v = value.trim();
    const MAX: Duration = Duration::from_nanos(i64::MAX as u64);
    if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
        let secs = v.parse::<u64>().unwrap_or(u64::MAX);
        if secs != 0 {
            return Duration::from_secs(secs).min(MAX);
        }
    }
    httpdate::parse_http_date(v)
        .ok()
        .and_then(|t| t.duration_since(std::time::SystemTime::now()).ok())
        .filter(|d| !d.is_zero())
        .unwrap_or(Duration::from_secs(60))
        .min(MAX)
}

pub fn throttle(h: &HeaderMap) -> Error {
    login_error("upstream_rate_limited").limited(retry_delay(header(h, "retry-after")))
}

fn set(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_i64() == Some(1),
        Value::String(s) => s == "1" || s.eq_ignore_ascii_case("true"),
        Value::Object(m) => !m.is_empty(),
        _ => false,
    }
}

pub fn marker(value: &Value, names: &[&str]) -> bool {
    ["message", "error_type", "error_title"].iter().any(|k| {
        value[*k]
            .as_str()
            .is_some_and(|s| names.iter().any(|n| s.trim().eq_ignore_ascii_case(n)))
    })
}
#[derive(Copy, Clone, PartialEq, Eq)]
enum Problem {
    Verify(&'static str, &'static str),
    Expired,
    Throttle,
    Deleted,
    Failed,
}
fn classify(v: &Value) -> Option<Problem> {
    if set(&v["challenge_required"])
        || set(&v["checkpoint_required"])
        || set(&v["challenge"])
        || marker(
            v,
            &[
                "challenge_required",
                "checkpoint_required",
                "checkpoint_challenge_required",
                "security_requirement",
            ],
        )
    {
        return Some(Problem::Verify(
            "challenge_required",
            "Instagram session requires verification before further requests",
        ));
    }
    if set(&v["feedback_required"]) || marker(v, &["feedback_required"]) {
        return Some(Problem::Verify(
            "feedback_required",
            "Instagram account requires review before further requests",
        ));
    }
    if marker(
        v,
        &["account_disabled", "account_suspended", "inactive_user"],
    ) {
        return Some(Problem::Verify(
            "account_restricted",
            "Instagram account is restricted",
        ));
    }
    if marker(v, &["login_required", "session_expired"]) {
        return Some(Problem::Expired);
    }
    let text = ["message", "error_type", "error_title"]
        .iter()
        .filter_map(|k| v[*k].as_str())
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if ["rate_limit", "throttl", "please wait"]
        .iter()
        .any(|m| text.contains(m))
    {
        return Some(Problem::Throttle);
    }
    let text = text.replace('_', " ");
    if text.contains("media")
        && ["not found", "unavailable", "not available", "deleted"]
            .iter()
            .any(|m| text.contains(m))
    {
        return Some(Problem::Deleted);
    }
    (v["status"] == "fail").then_some(Problem::Failed)
}

pub fn check_login(v: &Value, status: u16, h: &HeaderMap) -> Result<()> {
    let retry = header(h, "retry-after");
    let e = match classify(v) {
        Some(Problem::Verify(reason, _)) => login_error(reason),
        _ if status == 429 => return Err(throttle(h)),
        Some(Problem::Throttle) => return Err(throttle(h)),
        Some(Problem::Expired) => login_error("session_expired"),
        _ => return Ok(()),
    };
    Err(if status == 429 || !retry.is_empty() {
        e.limited(retry_delay(retry))
    } else {
        e
    })
}

pub struct Failure {
    pub error: Error,
    pub disable: Option<&'static str>,
    pub retry: bool,
}

impl Failure {
    pub fn retry(error: Error) -> Self {
        Self {
            error,
            retry: true,
            disable: None,
        }
    }
    pub fn recovery(mut error: Error) -> Self {
        match error.code {
            "challenge_required" | "feedback_required" | "account_restricted" => Self {
                disable: Some(error.code),
                error,
                retry: false,
            },
            "session_expired"
            | "account_mismatch"
            | "login_rejected"
            | "unsupported_two_factor" => Self {
                disable: Some(error.code),
                error,
                retry: true,
            },
            _ => {
                error.cooldown.get_or_insert(Duration::from_secs(60));
                Self::retry(error)
            }
        }
    }
    fn deleted() -> Self {
        Self {
            error: Error::new("content_deleted", "Instagram post is unavailable", 404),
            disable: None,
            retry: false,
        }
    }
}
fn api_error(v: &Value, status: u16, retry: &str) -> Option<Failure> {
    let auth = |reason, msg, again| Failure {
        error: Error::new("upstream_authentication_error", msg, 502),
        disable: Some(reason),
        retry: again,
    };
    match classify(v) {
        Some(Problem::Verify(reason, msg)) => {
            let mut failure = auth(reason, msg, false);
            if status == 429 || !retry.is_empty() {
                failure.error.cooldown = Some(retry_delay(retry));
            }
            Some(failure)
        }
        p if status == 429 || p == Some(Problem::Throttle) => Some(Failure::retry(
            Error::new(
                "upstream_rate_limited",
                "Instagram account is rate limited",
                429,
            )
            .limited(retry_delay(retry)),
        )),
        Some(Problem::Expired) => Some(auth(
            "session_expired",
            "Instagram session requires renewal",
            true,
        )),
        Some(Problem::Deleted) => Some(Failure::deleted()),
        Some(Problem::Failed) => Some(Failure::retry(Error::upstream(
            "Instagram returned an API failure",
        ))),
        _ => None,
    }
}

pub fn metadata(
    status: u16,
    retry: &str,
    body: Option<&[u8]>,
) -> std::result::Result<Value, Failure> {
    let invalid = |msg| Failure::retry(Error::upstream(msg));
    if matches!(status, 404 | 410) {
        return Err(Failure::deleted());
    }
    if matches!(status, 400 | 401 | 403 | 429) {
        let v = body
            .and_then(|b| serde_json::from_slice(b).ok())
            .unwrap_or(Value::Null);
        if let Some(e) = api_error(&v, status, retry) {
            return Err(e);
        }
    }
    if status != 200 {
        return Err(invalid(
            "Instagram metadata returned an unsuccessful response",
        ));
    }
    let Some(body) = body else {
        return Err(invalid(
            "Instagram metadata response is incomplete or too large",
        ));
    };
    let mut merged = None;
    // The common single record is returned without copying its tree. The API
    // may stream successive JSON documents sharing the same array fields.
    for record in serde_json::Deserializer::from_slice(body).into_iter::<Value>() {
        let Ok(Value::Object(m)) = record else {
            return Err(invalid("Instagram returned malformed metadata"));
        };
        let record = Value::Object(m);
        if let Some(e) = api_error(&record, status, retry) {
            return Err(e);
        }
        let Value::Object(m) = record else {
            unreachable!()
        };
        if let Some(old) = &mut merged {
            merge(old, m);
        } else {
            merged = Some(m);
        }
    }
    merged
        .map(Value::Object)
        .ok_or_else(|| invalid("Instagram returned empty metadata"))
}

fn merge(old: &mut Map<String, Value>, m: Map<String, Value>) {
    for (k, mut v) in m {
        if matches!(k.as_str(), "items" | "clips_items")
            && let Some(Value::Array(dest)) = old.get_mut(&k)
            && let Value::Array(src) = &mut v
        {
            dest.append(src);
        } else {
            old.insert(k, v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn response_decisions_require_evidence() {
        for (status, data, disabled, retry) in [
            (
                401,
                r#"{"message":"challenge service unavailable"}"#,
                None,
                true,
            ),
            (503, r#"{"message":"challenge_required"}"#, None, true),
            (
                429,
                r#"{"message":"challenge_required"}"#,
                Some("challenge_required"),
                false,
            ),
            (
                429,
                r#"{"message":"challenge_required"}invalid"#,
                None,
                true,
            ),
            (429, r#"{"message":"login_required"}"#, None, true),
            (
                200,
                r#"{"feedback_required":true}"#,
                Some("feedback_required"),
                false,
            ),
            (400, r#"{"message":"media_not_found"}"#, None, false),
            (
                403,
                r#"{"message":"login_required"}"#,
                Some("session_expired"),
                true,
            ),
        ] {
            let failure = metadata(status, "172800", Some(data.as_bytes()))
                .err()
                .unwrap();
            assert_eq!((failure.disable, failure.retry), (disabled, retry));
            if status == 429 {
                assert_eq!(failure.error.cooldown, Some(Duration::from_secs(172800)));
            }
        }
        assert_eq!(
            retry_delay("999999999999999999999999"),
            Duration::from_nanos(i64::MAX as u64)
        );
    }
    #[test]
    fn multi_record_metadata_is_lossless() {
        let value=metadata(200,"",Some(br#"{"items":[111111111111111111111111],"status":"ok"}{"items":[2],"clips_items":[3]}"#)).ok().unwrap();
        assert_eq!(value["items"][0].to_string(), "111111111111111111111111");
        assert_eq!(value["items"][1], 2);
    }
}
