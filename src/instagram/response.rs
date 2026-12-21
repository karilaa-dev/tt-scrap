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

// Account effects and retry policy form one decision. A verification
// challenge stops the request. Expiry can try a saved login once first.
enum Decision {
    Retry,
    Stop,
    Expired,
    DisableAndRetry(&'static str),
    DisableAndStop(&'static str),
}

pub struct Failure {
    pub error: Error,
    decision: Decision,
}

impl Failure {
    pub fn retry(error: Error) -> Self {
        Self {
            error,
            decision: Decision::Retry,
        }
    }

    pub fn recovery(mut error: Error) -> Self {
        let decision = match error.code {
            "challenge_required" | "feedback_required" | "account_restricted" => {
                Decision::DisableAndStop(error.code)
            }
            "session_expired" => Decision::Expired,
            "account_mismatch" | "login_rejected" | "unsupported_two_factor" => {
                Decision::DisableAndRetry(error.code)
            }
            _ => {
                error.cooldown.get_or_insert(Duration::from_secs(60));
                Decision::Retry
            }
        };
        Self { error, decision }
    }

    pub fn expired(&self) -> bool {
        matches!(self.decision, Decision::Expired)
    }

    pub fn disable_reason(&self) -> Option<&'static str> {
        match self.decision {
            Decision::Expired => Some("session_expired"),
            Decision::DisableAndRetry(reason) | Decision::DisableAndStop(reason) => Some(reason),
            Decision::Retry | Decision::Stop => None,
        }
    }

    pub fn can_retry(&self) -> bool {
        matches!(
            self.decision,
            Decision::Retry | Decision::Expired | Decision::DisableAndRetry(_)
        )
    }

    fn deleted() -> Self {
        Self {
            error: Error::new("content_deleted", "Instagram post is unavailable", 404),
            decision: Decision::Stop,
        }
    }
}

fn api_error(v: &Value, status: u16, retry: &str) -> Option<Failure> {
    let auth = |msg, decision| Failure {
        error: Error::new("upstream_authentication_error", msg, 502),
        decision,
    };
    match classify(v) {
        Some(Problem::Verify(reason, msg)) => {
            let mut failure = auth(msg, Decision::DisableAndStop(reason));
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
            "Instagram session requires renewal",
            Decision::Expired,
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
    // A health decision is provisional until every record is complete. Keep
    // the first failure but still validate trailing documents before acting.
    enum Records {
        Empty,
        Data(Map<String, Value>),
        Rejected(Failure),
    }
    let mut records = Records::Empty;
    for record in serde_json::Deserializer::from_slice(body).into_iter::<Value>() {
        let Ok(value @ Value::Object(_)) = record else {
            return Err(invalid("Instagram returned malformed metadata"));
        };
        if matches!(records, Records::Rejected(_)) {
            continue;
        }
        if let Some(error) = api_error(&value, status, retry) {
            records = Records::Rejected(error);
        } else if let Value::Object(m) = value {
            if let Records::Data(old) = &mut records {
                merge(old, m);
            } else {
                records = Records::Data(m);
            }
        }
    }
    match records {
        Records::Empty => Err(invalid("Instagram returned empty metadata")),
        Records::Rejected(error) => Err(error),
        Records::Data(m) => Ok(Value::Object(m)),
    }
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
            (200, r#"{"challenge_required":true}invalid"#, None, true),
            (200, r#"{"message":"login_required"}[]"#, None, true),
            (
                200,
                r#"{"status":"ok"}{"message":"login_required"}"#,
                Some("session_expired"),
                true,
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
            assert_eq!(
                (failure.disable_reason(), failure.can_retry()),
                (disabled, retry)
            );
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
