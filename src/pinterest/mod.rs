//! Anonymous public Pin lookups. Only numeric Pin IDs go to the metadata API.
//! The shortener, metadata and CDN each have separate URL allowlists.
mod page;

use crate::{
    Config, Error, Result, identity,
    media::{mp4, redirects::Policy},
    net::{self, Transport},
    operation::Operation,
    platform::{
        normalize::pinterest::{Prepared, prepare},
        routes::{Lookup, RouteState, Routes},
    },
};
use parking_lot::Mutex;
use reqwest::{
    Response, Url,
    header::{self, HeaderMap, HeaderValue},
};
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;
use tokio::time::{Instant, timeout};

const ERROR_DRAIN_LIMIT: usize = 4096;
const ERROR_DRAIN_TIMEOUT: Duration = Duration::from_millis(50);
const TIER_PROBE_BYTES: usize = 65536;

#[derive(Debug, PartialEq)]
pub(crate) enum Link<'a> {
    Id(&'a str),
    Short(&'a str),
}

fn site(host: &str) -> bool {
    let domain = match host.split_once('.') {
        Some(("pinterest", _)) => host,
        Some((subdomain, domain))
            if matches!(subdomain, "www" | "m")
                || subdomain.len() == 2 && subdomain.bytes().all(|c| c.is_ascii_lowercase()) =>
        {
            domain
        }
        _ => return false,
    };
    const SUFFIXES: &[&str] = &[
        "com", "fr", "de", "ch", "jp", "cl", "ca", "it", "co.uk", "nz", "ru", "com.au", "at", "pt",
        "co.kr", "es", "com.mx", "dk", "ph", "th", "com.uy", "co", "nl", "info", "kr", "ie", "vn",
        "com.vn", "ec", "mx", "in", "pe", "co.at", "hu", "co.in", "co.nz", "id", "com.ec",
        "com.py", "tw", "be", "uk", "com.bo", "com.pe", "com.br",
    ];
    domain
        .strip_prefix("pinterest.")
        .is_some_and(|suffix| SUFFIXES.contains(&suffix))
}

pub(crate) fn link<'a>(raw: &'a str, url: &Url) -> Option<Link<'a>> {
    if !net::https(url) || url.port().is_some() {
        return None;
    }
    let host = url.host_str()?;
    // Parse the submitted path, before URL normalization removes dot segments.
    let path = crate::platform::resolve::input_path(raw).strip_prefix('/')?;
    if raw.contains('\\') {
        return None;
    }
    let path = path.strip_suffix('/').unwrap_or(path);
    if host == "pin.it" {
        return ((1..=64).contains(&path.len())
            && path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
        .then_some(Link::Short(path));
    }
    if !site(host) {
        return None;
    }
    let path = path.strip_prefix("pin/")?;
    let path = path.strip_suffix("/sent").unwrap_or(path);
    if path.contains('/') {
        return None;
    }
    let id = path.rsplit_once("--").map_or(path, |(_, id)| id);
    ((1..=20).contains(&id.len()) && !id.starts_with('0') && id.bytes().all(|c| c.is_ascii_digit()))
        .then_some(Link::Id(id))
}

pub(crate) fn media_host(host: &str) -> bool {
    matches!(
        host,
        "i.pinimg.com" | "v.pinimg.com" | "v1.pinimg.com" | "v2.pinimg.com" | "v3.pinimg.com"
    )
}

pub(crate) fn media_url(url: &Url) -> bool {
    net::https(url) && url.port().is_none() && url.host_str().is_some_and(media_host)
}

/// Recover missing duration and actual encoded size from fast-start MP4s.
pub(crate) async fn video_info(
    http: &Transport,
    raw: &str,
    op: &Operation,
) -> Option<mp4::VideoInfo> {
    let url = Url::parse(raw).ok()?;
    // Optional metadata must leave time for a successful response even when
    // the media route stalls. Use at most a quarter of the remaining budget.
    let mut wait = Duration::from_secs(1);
    if let Some(deadline) = op.deadline {
        wait = wait.min(deadline.saturating_duration_since(Instant::now()) / 4);
    }
    let mut headers = HeaderMap::with_capacity(3);
    headers.insert(header::USER_AGENT, HeaderValue::from_static(net::BROWSER));
    headers.insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("identity"),
    );
    headers.insert(header::RANGE, HeaderValue::from_static("bytes=0-65535"));
    timeout(wait, async {
        let mut response = Policy::Pinterest
            .fetch(http, url, &headers, wait, 5)
            .await
            .ok()?;
        if !matches!(response.response.status().as_u16(), 200 | 206) {
            if response
                .length
                .is_none_or(|n| n <= ERROR_DRAIN_LIMIT as u64)
            {
                let _ = timeout(
                    ERROR_DRAIN_TIMEOUT,
                    response.read(ERROR_DRAIN_LIMIT, ERROR_DRAIN_TIMEOUT),
                )
                .await;
            }
            return None;
        }
        let prefix = response.peek(TIER_PROBE_BYTES, wait).await.ok()?;
        mp4::prefix_info(prefix)
    })
    .await
    .ok()
    .flatten()
}

fn resource_url(id: &str) -> Url {
    let mut url = Url::parse("https://www.pinterest.com/resource/PinResource/get/").unwrap();
    let query = format!(
        r#"{{"options":{{"id":"{id}","field_set_key":"unauth_react_main_pin"}},"context":{{}}}}"#
    );
    url.query_pairs_mut()
        .append_pair("source_url", &format!("/pin/{id}/"))
        .append_pair("data", &query);
    url
}

#[derive(Deserialize)]
struct ResourceEnvelope {
    resource_response: ResourceResponse,
}

#[derive(Deserialize)]
struct ResourceResponse {
    #[serde(default)]
    data: Value,
}

async fn drain_small(response: Response) {
    if response
        .content_length()
        .is_none_or(|n| n <= ERROR_DRAIN_LIMIT as u64)
    {
        let _ = timeout(
            ERROR_DRAIN_TIMEOUT,
            net::read_limited(response, ERROR_DRAIN_LIMIT),
        )
        .await;
    }
}

#[derive(Default)]
struct Session(Mutex<Option<Instant>>);

impl RouteState for Session {
    fn cooling_at(&self, now: Instant) -> bool {
        self.0.lock().is_some_and(|at| at > now)
    }
    fn limited() -> Error {
        Error::new(
            "upstream_rate_limited",
            "Pinterest rate limit exceeded",
            429,
        )
    }
}

impl Session {
    async fn get(&self, http: &Transport, url: &str, api: bool) -> Result<Response> {
        let response = http
            .send(|c| {
                let req = c
                    .get(url)
                    .header(header::USER_AGENT, HeaderValue::from_static(net::BROWSER))
                    .header(
                        header::ACCEPT_LANGUAGE,
                        HeaderValue::from_static("en-US,en;q=0.9"),
                    );
                if api {
                    req.header(
                        "x-pinterest-pws-handler",
                        HeaderValue::from_static("www/[username]/pin.js"),
                    )
                    .header(header::ACCEPT, HeaderValue::from_static("application/json"))
                } else {
                    req
                }
            })
            .await?;
        match response.status().as_u16() {
            429 => {
                let wait = net::retry_after(net::header(response.headers(), "retry-after"));
                let wait = if wait.is_zero() {
                    Duration::from_secs(60)
                } else {
                    wait
                };
                drain_small(response).await;
                let until = Instant::now() + wait;
                let mut cooldown = self.0.lock();
                *cooldown = Some(cooldown.map_or(until, |prev| prev.max(until)));
                Err(Self::limited().limited(wait))
            }
            status if status >= 400 => {
                drain_small(response).await;
                Err(Error::status(status, "Pinterest Pin"))
            }
            _ => Ok(response),
        }
    }

    async fn follow(&self, http: &Transport, code: &str) -> Result<String> {
        let mut url = format!("https://pin.it/{code}");
        // Stop as soon as the redirect identifies a Pin. Never fetch a
        // user-supplied redirect destination, board or outbound product link.
        for hop in 0..2 {
            let response = self.get(http, &url, false).await?;
            if !response.status().is_redirection() {
                drain_small(response).await;
                break;
            }
            let location = net::header(response.headers(), "location");
            let next =
                Url::parse(location).map_err(|_| Error::link("Invalid Pinterest redirect"))?;
            let id = match link(location, &next) {
                Some(Link::Id(id)) => Some(id.to_owned()),
                _ => None,
            };
            drain_small(response).await;
            if let Some(id) = id {
                return Ok(id);
            }
            if hop == 1 {
                break;
            }
            url = format!("https://api.pinterest.com/url_shortener/{code}/redirect/");
            if next[..url::Position::AfterPath] != url {
                break;
            }
        }
        Err(Error::link("Pinterest share link does not identify a Pin"))
    }

    async fn resource(&self, http: &Transport, id: &str) -> Result<Value> {
        let url = resource_url(id);
        let response = self.get(http, url.as_str(), true).await?;
        let bytes = net::read_limited(response, net::METADATA_LIMIT).await?;
        let envelope: ResourceEnvelope = serde_json::from_slice(&bytes)
            .map_err(|_| Error::upstream("Invalid Pinterest resource"))?;
        let pin = envelope.resource_response.data;
        if pin["id"].as_str() != Some(id) {
            return Err(Error::upstream(
                "Pinterest did not return the requested Pin",
            ));
        }
        Ok(pin)
    }

    async fn page(&self, http: &Transport, id: &str, want_data: bool) -> Result<Pin> {
        let response = self
            .get(http, &format!("https://www.pinterest.com/pin/{id}/"), false)
            .await?;
        let bytes = net::read_limited(response, net::METADATA_LIMIT).await?;
        page::parse(&bytes, id, want_data)
    }

    async fn detail(
        &self,
        http: &Transport,
        id: &str,
        max: i64,
        deadline: Instant,
    ) -> Result<Prepared> {
        let data = match self.resource(http, id).await {
            Ok(data) => data,
            Err(e) if e.code == "upstream_extraction_error" => {
                return prepare(&self.page(http, id, true).await?, max);
            }
            Err(e) => return Err(e),
        };
        check_visibility(&data)?;
        // An offsite player (for example Vimeo) is not downloadable Pin media.
        // Its image is only a poster. Never follow the external embed URL.
        if data["is_video"] == true
            && data["embed"]["src"].is_string()
            && !data["videos"].is_object()
            && !data["story_pin_data"].is_object()
            && !data["carousel_data"].is_object()
        {
            return Err(Error::new(
                "no_media",
                "Pinterest Pin only embeds external media",
                422,
            ));
        }
        let mut pin = Pin {
            data,
            relay: Value::Null,
        };
        let primary = prepare(&pin, max);
        // The smaller JSON response usually suffices. Story video plays
        // and complete MP4s can be exclusive to the page's Relay data.
        match &primary {
            Ok(post) if !post.needs_page() => return primary,
            Err(e) if !e.retryable() && e.code != "no_media" => return primary,
            _ => {}
        }
        // A slow optional page must not discard a complete, playable video.
        // Leave time to register the primary result within this route's budget.
        // Skip parsing __PWS_INITIAL_PROPS__ when PinResource already succeeded.
        let want_data = primary.is_err();
        let page = self.page(http, id, want_data);
        let extra = if primary.is_ok() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let budget = (remaining * 3 / 4).min(Duration::from_secs(3));
            match timeout(budget, page).await {
                Ok(Ok(extra)) => extra,
                Ok(Err(e)) if !e.retryable() => return Err(e),
                _ => return primary,
            }
        } else {
            page.await?
        };
        pin.relay = extra.relay;
        match prepare(&pin, max) {
            Err(e) if e.retryable() && primary.is_ok() => primary,
            Err(e) if !extra.data.is_null() && (e.retryable() || e.code == "no_media") => {
                // Try PinResource + Relay first. Only use Redux to fill gaps
                // if that pair still lacks playable media.
                supplement(&mut pin.data, extra.data);
                prepare(&pin, max)
            }
            result => result,
        }
    }
}

// Both inputs have already passed the ID and visibility checks. Preserve
// PinResource metadata and video markers even if Redux only has a poster.
// Story pages, blocks and carousel slots are positional, as in normalization.
fn supplement(resource: &mut Value, redux: Value) {
    match (resource, redux) {
        (slot @ Value::Null, value) => *slot = value,
        (Value::Object(target), Value::Object(fields)) => {
            for (key, value) in fields {
                let positional = matches!(key.as_str(), "pages" | "blocks" | "carousel_slots");
                let field = target.entry(key).or_insert(Value::Null);
                if positional || !field.is_array() {
                    supplement(field, value);
                }
            }
        }
        (Value::Array(items), Value::Array(extra)) => {
            for (index, item) in extra.into_iter().enumerate() {
                if let Some(existing) = items.get_mut(index) {
                    supplement(existing, item);
                } else {
                    items.push(item);
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn check_visibility(data: &Value) -> Result<()> {
    if data["privacy"].as_str().is_some_and(|p| p != "public")
        || data["is_hidden"] == true
        || data["isHidden"] == true
        || data["isViewerRestricted"] == true
    {
        Err(Error::new(
            "content_private",
            "Pinterest Pin is unavailable",
            403,
        ))
    } else {
        Ok(())
    }
}

pub(crate) struct Pin {
    pub data: Value,
    pub relay: Value,
}

pub(crate) struct Client(Routes<Session>);

impl Client {
    pub(crate) fn new(pool: &identity::Pool) -> Self {
        Self(Routes::new(pool))
    }
    pub(crate) async fn resolve(
        &self,
        pool: &identity::Pool,
        cfg: &Config,
        code: &str,
        op: &Operation,
    ) -> Result<String> {
        self.0
            .run(pool, cfg, op, Lookup::Resolve, |s, http, _| {
                s.follow(http, code)
            })
            .await
            .map(|(_, id)| id)
    }
    pub(crate) async fn detail(
        &self,
        pool: &identity::Pool,
        cfg: &Config,
        id: &str,
        op: &Operation,
    ) -> Result<(usize, Prepared)> {
        self.0
            .run(
                pool,
                cfg,
                op,
                Lookup::Extract(cfg.pinterest_timeout),
                |s, http, deadline| s.detail(http, id, cfg.max_duration, deadline),
            )
            .await
    }
}

#[cfg(test)]
mod tests;
