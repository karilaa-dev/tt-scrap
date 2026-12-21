//! HTTP API layer. Route/method checks and bounded JSON parsing happen
//! before authentication.
mod response;
use crate::{
    Error, Result,
    cache::fast_uuid,
    download::Downloader,
    endpoint::{Action, Endpoint, Methods, Route, Target},
    model::{Details, Extraction},
    operation::{self, Operation},
    platform::{
        Service,
        resolve::{self, Platform},
    },
    telegram::Telegram,
    validation::{self, Fields},
};
use axum::{
    Router,
    body::{Body, Bytes, HttpBody},
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, request::Parts},
    response::Response,
};
use futures_util::FutureExt;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use percent_encoding::percent_decode_str;
use response::{Reply, RequestLog};
use serde_json::Value;
use std::{borrow::Cow, panic::AssertUnwindSafe, sync::Arc, time::Duration};
use subtle::ConstantTimeEq;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

const LIMIT: usize = 1 << 20;

pub struct Api {
    service: Arc<Service>,
    downloader: Arc<Downloader>,
    telegram: Arc<Telegram>,
    shutdown: CancellationToken,
}

fn build_router(service: Arc<Service>, shutdown: CancellationToken, warm: bool) -> Result<Router> {
    let downloader = Downloader::new(service.clone())?;
    let telegram = Arc::new(Telegram::new(downloader.clone())?);
    if warm {
        telegram.spawn_warmer(shutdown.clone());
    }
    let api = Arc::new(Api {
        service,
        downloader,
        telegram,
        shutdown,
    });
    Ok(Router::new().fallback(handle).with_state(api))
}

pub fn router(service: Arc<Service>, shutdown: CancellationToken) -> Result<Router> {
    build_router(service, shutdown, false)
}

/// Production router that pre-warms idle Telegram API connection shards.
pub fn live_router(service: Arc<Service>, shutdown: CancellationToken) -> Result<Router> {
    build_router(service, shutdown, true)
}

fn get_header<'a>(h: &'a HeaderMap, key: &str) -> &'a str {
    h.get(key).and_then(|s| s.to_str().ok()).unwrap_or("")
}
fn authenticate(h: &HeaderMap, key: &str) -> Result<()> {
    let value = get_header(h, "authorization");
    if let Some((scheme, token)) = value.split_once(' ')
        && scheme.eq_ignore_ascii_case("bearer")
        && !token.is_empty()
        && bool::from(token.as_bytes().ct_eq(key.as_bytes()))
    {
        return Ok(());
    }
    Err(Error::new(
        "authentication_required",
        "A valid bearer token is required",
        401,
    ))
}
fn request_id(h: &HeaderMap) -> String {
    let s = get_header(h, "x-request-id").trim();
    if s.is_empty() {
        let mut buf = [0u8; 36];
        fast_uuid().hyphenated().encode_lower(&mut buf).to_owned()
    } else if s.len() <= 128 && s.is_ascii() {
        s.to_owned()
    } else {
        s.chars().take(128).collect()
    }
}

enum Admitted<'a> {
    Done(Reply),
    Asset(&'a str),
    Work(Action, Fields),
}
async fn body_bytes(body: &mut Body, deadline: Instant) -> Result<Bytes> {
    timeout_at(deadline, Limited::new(body, LIMIT).collect())
        .await?
        .map(|frames| frames.to_bytes())
        .map_err(|e| {
            if e.is::<LengthLimitError>() {
                Error::invalid()
            } else {
                Error::new("request_canceled", "Request canceled by caller", 499)
            }
        })
}

// HTTP/1 clients may send a small body on a GET or a rejected request. If
// it arrives separately from the headers, dropping it can silently break
// keep-alive. Drain only bounded, non-sensitive bodies and otherwise
// explicitly signal that the connection will close.
async fn reusable(body: &mut Body, headers: &HeaderMap, start: Instant) -> bool {
    if body.is_end_stream() {
        return true;
    }
    let Some(n) = body.size_hint().upper().filter(|n| *n <= 65536) else {
        return false;
    };
    if headers.contains_key("expect") {
        return false;
    }
    timeout_at(
        start + Duration::from_millis(250),
        Limited::new(body, n as usize).collect(),
    )
    .await
    .is_ok_and(|r| r.is_ok())
}

impl Api {
    async fn admit<'a>(
        &self,
        endpoint: Endpoint<'a>,
        path: &str,
        parts: &Parts,
        body: &mut Body,
        started: Instant,
    ) -> Result<Admitted<'a>> {
        if let Some(allowed) = endpoint.methods()
            && !allowed.accepts(&parts.method)
        {
            return Ok(Admitted::Done(
                Reply::static_json(405, br#"{"detail":"Method Not Allowed"}"#)
                    .header("allow", allowed.allow())?,
            ));
        }
        let reply = match endpoint.route {
            Route::Missing => {
                if let Some(trimmed) = path.strip_suffix('/')
                    && matches!(
                        Endpoint::lookup(trimmed).methods(),
                        Some(Methods::Get | Methods::Post)
                    )
                {
                    let target = match parts.uri.query() {
                        Some(q) => format!("{trimmed}?{q}"),
                        None => trimmed.into(),
                    };
                    Reply::empty(307).header("location", &target)?
                } else {
                    Reply::static_json(404, br#"{"detail":"Not Found"}"#)
                }
            }
            Route::Live => Reply::static_json(200, br#"{"status":"ok"}"#),
            Route::Ready => {
                if !self.service.instagram_ready() {
                    return Err(Error::unavailable("Instagram backend is not ready"));
                }
                if !self.service.tt.ready() {
                    return Err(Error::unavailable("TikTok identities are not ready"));
                }
                Reply::static_json(200, br#"{"status":"ready"}"#)
            }
            Route::OpenApi => Reply::bytes(
                200,
                "application/json",
                Bytes::from_static(include_bytes!("../../openapi.json")),
            )?,
            Route::Docs => Reply::html(include_str!("docs.html"))?,
            Route::Redoc => Reply::html(include_str!("redoc.html"))?,
            Route::Oauth => Reply::html(include_str!("oauth.html"))?,
            Route::Asset(token) => {
                authenticate(&parts.headers, &self.service.cfg.api_key)?;
                return Ok(Admitted::Asset(token));
            }
            Route::Post(action) => {
                let mime = get_header(&parts.headers, "content-type");
                let data = body_bytes(body, started + Duration::from_secs(15)).await?;
                let fields = validation::object(&data, mime, false)?;
                authenticate(&parts.headers, &self.service.cfg.api_key)?;
                return Ok(Admitted::Work(action, fields));
            }
        };
        Ok(Admitted::Done(reply))
    }

    async fn extract_for(
        &self,
        platform: Platform,
        url: &str,
        refresh: bool,
        op: &Operation,
    ) -> Result<Extraction> {
        match platform {
            Platform::TikTok => self.service.tiktok(url, refresh, op).await,
            Platform::Instagram => self.service.instagram(url, refresh).await,
        }
    }

    async fn download_for(
        &self,
        platform: Platform,
        url: &str,
        index: usize,
        refresh: bool,
        op: &Operation,
    ) -> Result<Reply> {
        let extraction = self.extract_for(platform, url, refresh, op).await?;
        let asset_id = match &extraction.post.details {
            Details::TikTok { media } => media.get(index).map(|a| a.asset_id),
            Details::Instagram { media, .. } => media.get(index).map(|m| m.asset.asset_id),
        }
        .ok_or_else(Error::missing_asset)?;
        let source = self.service.assets.get_id(asset_id)?;
        let downloaded = self.downloader.asset(&source, op).await?;
        let platform_name = match platform {
            Platform::TikTok => "tiktok",
            Platform::Instagram => "instagram",
        };
        Reply::asset(downloaded)?
            .header("x-platform", platform_name)?
            .header("x-source-id", &extraction.post.source_id)
    }

    fn detect_telegram_platform(&self, fields: &Fields) -> Result<Platform> {
        let source = fields
            .get("source")
            .filter(|v| v.is_object())
            .ok_or_else(Error::invalid)?;
        match (
            !source["url"].is_null(),
            !source["extraction_id"].is_null(),
            !source["video_id"].is_null(),
        ) {
            (true, false, false) => {
                let url = validation::http_url(&source["url"])?;
                resolve::detect(&url)
            }
            (false, true, false) => {
                let id = source["extraction_id"]
                    .as_str()
                    .ok_or_else(Error::invalid)?
                    .trim();
                self.service.find_platform(id)
            }
            (false, false, true) => Ok(Platform::TikTok),
            _ => Err(Error::invalid()),
        }
    }

    async fn asset(&self, token: &str, op: &Operation) -> Result<Reply> {
        let id = percent_decode_str(token)
            .decode_utf8()
            .map_err(|_| Error::missing_asset())?;
        let source = self.service.assets.get(&id)?;
        Reply::asset(self.downloader.asset(&source, op).await?)
    }

    async fn execute(&self, action: Action, fields: Fields, op: &Operation) -> Result<Reply> {
        let url = || validation::http_url(fields.get("url").unwrap_or(&Value::Null));
        match action {
            Action::Resolve => {
                let url = url()?;
                Reply::json(200, &self.service.resolver.resolve(&url, false, op).await?)
            }
            Action::Extract(target) => {
                let url = url()?;
                let refresh = validation::refresh(&fields)?;
                let extraction = self
                    .extract_for(target.platform(&url)?, &url, refresh, op)
                    .await?;
                self.telegram
                    .prefetch_cover(&extraction.post, &self.shutdown);
                Reply::json(200, &extraction)
            }
            Action::Download(target) => {
                let url = url()?;
                let refresh = validation::refresh(&fields)?;
                let index = validation::media_index(&fields)?;
                self.download_for(target.platform(&url)?, &url, index, refresh, op)
                    .await
            }
            Action::Deliver(target) => {
                let platform = match target {
                    Target::Auto => self.detect_telegram_platform(&fields)?,
                    Target::Fixed(platform) => platform,
                };
                let is_ig = platform == Platform::Instagram;
                let request = validation::telegram(fields, is_ig)?;
                let result = Box::pin(self.telegram.deliver(request, is_ig, op)).await?;
                let mut reply = Reply::bytes(result.status, &result.mime, result.body)?;
                if let Some(method) = result.method {
                    reply = reply.header("x-telegram-method", method)?;
                }
                reply.outcome = result.outcome;
                Ok(reply)
            }
        }
    }
}

async fn bounded<T, F: Future<Output = Result<T>>>(
    op: &Operation,
    f: impl FnOnce() -> F,
) -> Result<T> {
    let future = AssertUnwindSafe(f()).catch_unwind();
    let result = if let Some(d) = op.deadline {
        if op.expired() {
            return Err(Error::timeout());
        }
        timeout_at(d, future).await?
    } else {
        future.await
    };
    result.map_err(|_| Error::internal())?
}

async fn handle(State(api): State<Arc<Api>>, req: Request) -> Response {
    let started = Instant::now();
    let (parts, mut body) = req.into_parts();
    let raw_path = parts.uri.path();
    let path: Cow<'_, str> = if raw_path.as_bytes().contains(&b'%') {
        percent_decode_str(raw_path).decode_utf8_lossy()
    } else {
        Cow::Borrowed(raw_path)
    };
    let id = request_id(&parts.headers);
    let endpoint = Endpoint::lookup(&path);
    let log = RequestLog::new(&id, &parts.method, endpoint, started, api.shutdown.clone());
    let head = parts.method == Method::HEAD;
    let supported = endpoint.supports_operation();
    let stream = supported && get_header(&parts.headers, "accept") == operation::NDJSON;
    let (op, admission) = match Operation::parse_for(&parts.headers, supported, started) {
        Ok(op) => {
            let result = bounded(&op, || {
                api.admit(endpoint, &path, &parts, &mut body, started)
            })
            .await;
            (op, result)
        }
        Err(e) => (Operation::default(), Err(e)),
    };
    let reuse = !op.expired() && reusable(&mut body, &parts.headers, started).await;
    drop(body);
    let reply = match admission {
        Err(e) => Reply::error(e, &id),
        Ok(Admitted::Done(reply)) => reply,
        Ok(Admitted::Asset(token)) => bounded(&op, || api.asset(token, &op))
            .await
            .unwrap_or_else(|e| Reply::error(e, &id)),
        Ok(Admitted::Work(action, fields)) if stream => {
            return response::stream(api, action, fields, op, log);
        }
        Ok(Admitted::Work(action, fields)) => bounded(&op, || api.execute(action, fields, &op))
            .await
            .unwrap_or_else(|e| Reply::error(e, &id)),
    };
    let mut response = reply.respond(&op, head, log);
    if !reuse {
        response
            .headers_mut()
            .insert("connection", HeaderValue::from_static("close"));
    }
    response
}

#[cfg(test)]
mod tests;
