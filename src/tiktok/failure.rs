use crate::{
    Error, Result,
    net::{self, MediaResponse},
    platform::integer,
};
use regex::Regex;
use serde_json::Value;
use std::{sync::LazyLock, time::Duration};

static IDENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:invalid|expired|unregistered|revoked)[ _-]+(?:device(?:[ _-]?id)?|install[ _-]?id)\b|\b(?:device(?:[ _-]?id)?|install[ _-]?id)[ _-]+(?:is[ _-]+)?(?:invalid|expired|unregistered|revoked|not registered)\b").unwrap()
});
static SIGNATURE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:invalid|expired)[ _-]+(?:signature|seed|sdk[ _-]?token|x[ _-]argus)\b|\b(?:signature|seed|sdk[ _-]?token|x[ _-]argus)[ _-]+(?:is[ _-]+)?(?:invalid|expired|error|rejected)\b").unwrap()
});
static RATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"rate[ _-]?limit|too many requests").unwrap());
static RESTRICTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"age[ _-]?(?:restrict|limit|verif)|(?:content|video|post)[ _-]+(?:is[ _-]+)?(?:restricted|private)|(?:log[ _-]?in|sign[ _-]?in|authentication)[ _-]+(?:is[ _-]+)?required|(?:requires?|must)[ _-]+(?:log[ _-]?in|sign[ _-]?in)|(?:log[ _-]?in|sign[ _-]?in) to (?:view|watch|access|see)|not (?:authorized|allowed|permitted) to (?:view|watch)|not available (?:in your|for your) (?:country|region)").unwrap()
});

pub fn restricted(e: &Error) -> bool {
    matches!(
        e.code,
        "content_private" | "content_restricted" | "region_blocked"
    )
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Recovery {
    Recreate,
    Refresh,
}

pub(crate) fn recovery(e: &Error) -> Option<Recovery> {
    match e.code {
        "identity_rejected" => Some(Recovery::Recreate),
        "signature_rejected" => Some(Recovery::Refresh),
        _ => None,
    }
}

pub fn recoverable(e: &Error) -> bool {
    recovery(e).is_some()
}
pub fn public(mut e: Error) -> Error {
    if e.code == "invalid_media_url" {
        e.code = "upstream_network_error";
    } else if matches!(
        e.code,
        "upstream_unavailable"
            | "upstream_blocked"
            | "upstream_invalid_response"
            | "upstream_rejected"
            | "signature_rejected"
            | "identity_rejected"
    ) {
        e.code = "upstream_extraction_error";
    }
    e
}
pub fn message(data: &Value) -> &str {
    data["status_msg"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| data["message"].as_str())
        .unwrap_or("")
}
pub fn classify(status: u16, app: i64, message: &str, blocked: bool) -> Error {
    let msg = message.to_ascii_lowercase();
    let (code, text, n) = match () {
        _ if status == 429 || RATE.is_match(&msg) => (
            "upstream_rate_limited",
            "The upstream service rate limited the request.",
            429,
        ),
        _ if status >= 500 || status == 408 => (
            "upstream_unavailable",
            "The upstream service is temporarily unavailable.",
            502,
        ),
        _ if status == 404 => (
            "content_deleted",
            "The requested content is unavailable or deleted.",
            404,
        ),
        _ if !blocked && matches!(app, 10216 | 10222) => {
            ("content_private", "The requested content is private.", 403)
        }
        _ if !blocked && app == 10204 => (
            "region_blocked",
            "The requested content is unavailable in this region.",
            451,
        ),
        _ if IDENTITY.is_match(&msg) => (
            "identity_rejected",
            "The upstream service rejected the device registration.",
            502,
        ),
        _ if SIGNATURE.is_match(&msg) => (
            "signature_rejected",
            "The upstream service rejected the signing credentials.",
            502,
        ),
        _ if !blocked && RESTRICTED.is_match(&msg) => (
            "content_restricted",
            "The requested content requires an account with access.",
            403,
        ),
        _ if blocked || matches!(status, 401 | 403) => (
            "upstream_blocked",
            "The upstream service did not accept the request.",
            502,
        ),
        _ => (
            "upstream_rejected",
            "The upstream service rejected the request.",
            502,
        ),
    };
    Error::new(code, text, n)
}

pub async fn json_response(response: MediaResponse, limit: usize, idle: Duration) -> Result<Value> {
    let status = response.response.status();
    let headers = response.response.headers();
    let blocked = !net::header(headers, "tt_block").is_empty();
    let retry = net::retry_after(net::header(headers, "retry-after"));
    let data = match response.read(limit, idle).await {
        Ok(b) => serde_json::from_slice::<Value>(&b)
            .ok()
            .filter(Value::is_object),
        Err(e) if e.status == 504 => return Err(e),
        Err(_) => None,
    };
    let code = data.as_ref().map_or(0, |v| integer(&v["status_code"]));
    if !status.is_success() || blocked || code != 0 {
        let mut e = classify(
            status.as_u16(),
            code,
            data.as_ref().map_or("", message),
            blocked,
        );
        if !retry.is_zero() {
            e.cooldown = Some(retry);
        }
        return Err(e);
    }
    data.ok_or_else(super::codec::invalid)
}

pub async fn detail_response(
    response: MediaResponse,
    limit: usize,
    idle: Duration,
    target_id: &str,
) -> Result<super::detail::DetailEnvelope> {
    let status = response.response.status();
    let headers = response.response.headers();
    let blocked = !net::header(headers, "tt_block").is_empty();
    let retry = net::retry_after(net::header(headers, "retry-after"));
    let data = match response.read(limit, idle).await {
        Ok(b) => super::detail::parse_envelope_for(&b, target_id),
        Err(e) if e.status == 504 => return Err(e),
        Err(_) => None,
    };
    let code = data.as_ref().map_or(0, |d| d.status_code);
    if !status.is_success() || blocked || code != 0 {
        let mut e = classify(
            status.as_u16(),
            code,
            data.as_ref()
                .map_or("", super::detail::DetailEnvelope::message),
            blocked,
        );
        if !retry.is_zero() {
            e.cooldown = Some(retry);
        }
        return Err(e);
    }
    data.ok_or_else(super::codec::invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restrictions_are_separate_from_session_failures() {
        for (status, app, msg, blocked, expected) in [
            (429, 0, "expired signature", false, "upstream_rate_limited"),
            (503, 0, "invalid device", false, "upstream_unavailable"),
            (200, 10204, "", false, "region_blocked"),
            (200, 10222, "", false, "content_private"),
            (200, 0, "invalid device id", false, "identity_rejected"),
            (403, 0, "signature is expired", false, "signature_rejected"),
            (403, 0, "login required", true, "upstream_blocked"),
            (200, 0, "log in to view", false, "content_restricted"),
        ] {
            assert_eq!(classify(status, app, msg, blocked).code, expected);
        }
    }
}
