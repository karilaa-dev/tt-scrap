use crate::{
    Config, Error, Result, cache::Gate, media::MediaFile, net, operation::Operation, spool::CHUNK,
    validation::Fields,
};
use bytes::{Bytes, BytesMut};
use futures_util::Stream;
use parking_lot::Mutex;
use rand::Rng;
use reqwest::{Body, Url};
use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, MapAccess, Visitor},
};
use serde_json::{Value, json};
use std::{
    fmt,
    fmt::Write,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::oneshot,
    time::{Instant, interval, timeout},
};
use tokio_util::sync::CancellationToken;

const HOLD: u64 = 4 << 10;
const RESPONSE_LIMIT: usize = 8 << 20;
const POOL_SHARDS: usize = 8;
const WARM_SHARDS: usize = 4;
const WARM_INTERVAL: Duration = Duration::from_secs(30);
const WARM_IDLE_SECS: u64 = 45;

struct StandardUrls {
    send_video: Url,
    send_photo: Url,
    send_document: Url,
    send_audio: Url,
    send_media_group: Url,
    get_me: Url,
}

struct Shard {
    http: Mutex<Option<reqwest::Client>>,
    per_shard: usize,
    in_flight: AtomicUsize,
    last_used: AtomicU64,
}

impl Shard {
    fn client(&self) -> Result<reqwest::Client> {
        let mut slot = self.http.lock();
        if let Some(c) = slot.as_ref() {
            return Ok(c.clone());
        }
        let built = net::client("", self.per_shard)?;
        *slot = Some(built.clone());
        Ok(built)
    }
}

struct ShardGuard<'a> {
    shard: &'a Shard,
    started: Instant,
    #[cfg(test)]
    index: usize,
}

impl Drop for ShardGuard<'_> {
    fn drop(&mut self) {
        self.shard.last_used.store(
            self.started.elapsed().as_secs().saturating_add(1),
            Ordering::Relaxed,
        );
        self.shard.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) struct Client {
    cfg: Arc<Config>,
    pool: Arc<[Shard]>,
    started: Instant,
    gate: Gate,
    base_url: String,
    urls: Option<StandardUrls>,
}
pub(super) struct Upload {
    pub field: String,
    pub file: MediaFile,
}
pub(super) struct Call {
    pub method: &'static str,
    pub status: u16,
    pub body: Bytes,
    pub mime: String,
    pub error_code: i64,
    pub ok: bool,
}

/// Zero-allocation parser for Telegram Bot API JSON envelopes. Strictly
/// validates single-document JSON syntax while ignoring the `result` payload.
#[derive(Default)]
struct EnvelopeMeta {
    ok: Option<bool>,
    error_code: Option<i64>,
}

enum AnyField {
    Bool(bool),
    I64(i64),
    Other,
}

impl<'de> Deserialize<'de> for AnyField {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct AnyVisitor;
        impl<'de> Visitor<'de> for AnyVisitor {
            type Value = AnyField;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any json value")
            }
            fn visit_bool<E>(self, v: bool) -> std::result::Result<AnyField, E> {
                Ok(AnyField::Bool(v))
            }
            fn visit_i64<E>(self, v: i64) -> std::result::Result<AnyField, E> {
                Ok(AnyField::I64(v))
            }
            fn visit_u64<E>(self, v: u64) -> std::result::Result<AnyField, E> {
                Ok(i64::try_from(v).map_or(AnyField::Other, AnyField::I64))
            }
            fn visit_f64<E>(self, _: f64) -> std::result::Result<AnyField, E> {
                Ok(AnyField::Other)
            }
            fn visit_str<E>(self, _: &str) -> std::result::Result<AnyField, E> {
                Ok(AnyField::Other)
            }
            fn visit_unit<E>(self) -> std::result::Result<AnyField, E> {
                Ok(AnyField::Other)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<AnyField, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(AnyField::Other)
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<AnyField, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(AnyField::Other)
            }
        }
        deserializer.deserialize_any(AnyVisitor)
    }
}

impl<'de> Deserialize<'de> for EnvelopeMeta {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct EnvelopeVisitor;
        impl<'de> Visitor<'de> for EnvelopeVisitor {
            type Value = EnvelopeMeta;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a Telegram JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<EnvelopeMeta, A::Error> {
                let mut meta = EnvelopeMeta::default();
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    match key.as_ref() {
                        "ok" => {
                            if let AnyField::Bool(b) = map.next_value::<AnyField>()? {
                                meta.ok = Some(b);
                            } else {
                                meta.ok = None;
                            }
                        }
                        "error_code" => {
                            if let AnyField::I64(n) = map.next_value::<AnyField>()? {
                                meta.error_code = Some(n);
                            } else {
                                meta.error_code = None;
                            }
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(meta)
            }
        }
        deserializer.deserialize_map(EnvelopeVisitor)
    }
}

fn album_value(body: &Bytes) -> Value {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Number(_) | Value::Bool(_)) | Err(_) => {
            Value::String(String::from_utf8_lossy(body).into_owned())
        }
        Ok(v) => v,
    }
}

pub struct Response {
    pub method: Option<&'static str>,
    pub status: u16,
    pub body: Bytes,
    pub mime: String,
    pub outcome: &'static str,
}
impl Response {
    pub(super) fn collect(mut calls: Vec<Call>) -> Result<Self> {
        if calls.is_empty() {
            return Err(Error::internal());
        }
        if calls.len() == 1 {
            let call = calls.pop().unwrap();
            return Ok(Self {
                method: Some(call.method),
                status: call.status,
                body: call.body,
                mime: call.mime,
                outcome: if call.ok { "succeeded" } else { "rejected" },
            });
        }
        let ok = calls.iter().all(|c| c.ok);
        let partial = !ok && calls.iter().any(|c| c.ok);
        let results = calls
            .into_iter()
            .map(|c| {
                json!({
                    "method": c.method,
                    "status_code": c.status,
                    "response": album_value(&c.body),
                })
            })
            .collect::<Vec<_>>();
        let data = json!({"ok":ok,"partial":partial,"deliveries":results});
        Ok(Self {
            method: None,
            status: if ok { 200 } else { 207 },
            mime: "application/json".into(),
            body: serde_json::to_vec(&data)
                .map_err(|_| Error::internal())?
                .into(),
            outcome: if ok {
                "succeeded"
            } else if partial {
                "partial"
            } else {
                "rejected"
            },
        })
    }
}

pub(super) fn too_large() -> Error {
    Error::new(
        "asset_too_large",
        "Telegram upload exceeds TELEGRAM_UPLOAD_MAX_MB",
        413,
    )
}
fn failed(msg: &'static str) -> Error {
    Error::new("telegram_network_error", msg, 502)
}
fn timed_out() -> Error {
    Error::new("telegram_timeout", "Telegram upload timed out", 504)
}

impl Client {
    pub fn new(cfg: Arc<Config>) -> Result<Self> {
        let shards = cfg.uploads.clamp(1, POOL_SHARDS);
        let per_shard = (cfg.uploads / shards).max(8);
        let mut pool = Vec::with_capacity(shards);
        for i in 0..shards {
            let http = if i < WARM_SHARDS {
                Some(net::client("", per_shard)?)
            } else {
                None
            };
            pool.push(Shard {
                http: Mutex::new(http),
                per_shard,
                in_flight: AtomicUsize::new(0),
                last_used: AtomicU64::new(0),
            });
        }
        let base_url = format!("{}/bot{}/", cfg.telegram_url, cfg.bot_token);
        let urls = (!cfg.bot_token.is_empty())
            .then(|| {
                Some(StandardUrls {
                    send_video: Url::parse(&format!("{base_url}sendVideo")).ok()?,
                    send_photo: Url::parse(&format!("{base_url}sendPhoto")).ok()?,
                    send_document: Url::parse(&format!("{base_url}sendDocument")).ok()?,
                    send_audio: Url::parse(&format!("{base_url}sendAudio")).ok()?,
                    send_media_group: Url::parse(&format!("{base_url}sendMediaGroup")).ok()?,
                    get_me: Url::parse(&format!("{base_url}getMe")).ok()?,
                })
            })
            .flatten();
        Ok(Self {
            pool: pool.into(),
            started: Instant::now(),
            gate: Gate::new(cfg.uploads, cfg.max_queue),
            base_url,
            urls,
            cfg,
        })
    }

    /// Pre-warm idle Telegram API shards so concurrent uploads get independent
    /// warm TCP/TLS/HTTP2 connections with zero cold-handshake stall.
    pub fn spawn_warmer(&self, shutdown: CancellationToken) {
        let Some(url) = self.urls.as_ref().map(|u| u.get_me.clone()) else {
            return;
        };
        let pool = self.pool.clone();
        let started = self.started;
        tokio::spawn(async move {
            warm_shards(&pool, &url, started, true).await;
            let mut ticker = interval(WARM_INTERVAL);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = ticker.tick() => {
                        warm_shards(&pool, &url, started, false).await;
                    }
                }
            }
        });
    }

    /// Select the least-busy shard, preferring the lowest shard index (Shard 0)
    /// when idle so sequential/sporadic uploads reuse the hottest TCP CWND while
    /// concurrent bursts immediately fan out across independent shards.
    fn pick_shard(&self) -> ShardGuard<'_> {
        let mut best_idx = None;
        for (i, shard) in self.pool.iter().enumerate() {
            if shard
                .in_flight
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                best_idx = Some(i);
                break;
            }
        }
        let idx = match best_idx {
            Some(i) => i,
            None => {
                let mut best_idx = 0usize;
                let mut best_load = usize::MAX;
                for (i, shard) in self.pool.iter().enumerate() {
                    let load = shard.in_flight.load(Ordering::Acquire);
                    if load < best_load {
                        best_load = load;
                        best_idx = i;
                    }
                }
                self.pool[best_idx].in_flight.fetch_add(1, Ordering::AcqRel);
                best_idx
            }
        };
        let shard = &self.pool[idx];
        shard.last_used.store(
            self.started.elapsed().as_secs().saturating_add(1),
            Ordering::Relaxed,
        );
        ShardGuard {
            shard,
            started: self.started,
            #[cfg(test)]
            index: idx,
        }
    }

    fn endpoint_url(&self, method: &str) -> Result<Url> {
        if let Some(urls) = &self.urls {
            match method {
                "sendVideo" => return Ok(urls.send_video.clone()),
                "sendPhoto" => return Ok(urls.send_photo.clone()),
                "sendDocument" => return Ok(urls.send_document.clone()),
                "sendAudio" => return Ok(urls.send_audio.clone()),
                "sendMediaGroup" => return Ok(urls.send_media_group.clone()),
                _ => {}
            }
        }
        Url::parse(&format!("{}{method}", self.base_url))
            .map_err(|_| failed("Telegram upload failed before a response"))
    }

    pub async fn call(
        &self,
        op: &Operation,
        method: &'static str,
        fields: Fields,
        uploads: Vec<Upload>,
        hold: Option<oneshot::Receiver<()>>,
    ) -> Result<Call> {
        if self.cfg.bot_token.is_empty() {
            return Err(Error::unavailable("Telegram delivery is not configured"));
        }
        if self.cfg.upload_max > 0 && uploads.iter().any(|u| u.file.size > self.cfg.upload_max) {
            return Err(too_large());
        }
        let _permit = self.gate.acquire().await?;
        timeout(self.cfg.upload_timeout, async {
            let streamed = hold.is_some();
            let tail_committed = Arc::new(AtomicBool::new(!streamed));
            let multipart = Multipart::new(fields, uploads)?;
            let url = self.endpoint_url(method)?;
            let mut content_type = String::with_capacity(30 + multipart.boundary.len());
            content_type.push_str("multipart/form-data; boundary=");
            content_type.push_str(&multipart.boundary);
            let shard_guard = self.pick_shard();
            let http = shard_guard.shard.client()?;
            let request = http
                .post(url)
                .header("content-type", content_type)
                .header("content-length", multipart.size)
                .body(Body::wrap_stream(multipart.stream(
                    hold,
                    op.clone(),
                    tail_committed.clone(),
                )))
                .build()
                .map_err(|_| failed("Telegram upload failed before a response"))?;
            if !streamed {
                op.commit().await?;
            }
            op.start_upload();
            let mut response = http.execute(request).await.map_err(|e| {
                if e.is_timeout() {
                    timed_out()
                } else {
                    failed("Telegram upload failed before a response")
                }
            })?;
            let status = response.status().as_u16();
            let mime = response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .filter(|s| !s.is_empty())
                .unwrap_or("application/json")
                .to_owned();
            let body = match response
                .chunk()
                .await
                .map_err(|_| failed("Telegram response could not be read"))?
            {
                None => Bytes::new(),
                Some(first) => {
                    if first.len() > RESPONSE_LIMIT {
                        return Err(failed("Telegram response exceeds size limit"));
                    }
                    match response
                        .chunk()
                        .await
                        .map_err(|_| failed("Telegram response could not be read"))?
                    {
                        None => first,
                        Some(second) => {
                            if second.len() > RESPONSE_LIMIT - first.len() {
                                return Err(failed("Telegram response exceeds size limit"));
                            }
                            let cap = response
                                .content_length()
                                .unwrap_or((first.len() + second.len()) as u64)
                                .min(RESPONSE_LIMIT as u64)
                                .min(65536) as usize;
                            let mut data =
                                BytesMut::with_capacity(cap.max(first.len() + second.len()));
                            data.extend_from_slice(&first);
                            data.extend_from_slice(&second);
                            while let Some(chunk) = response
                                .chunk()
                                .await
                                .map_err(|_| failed("Telegram response could not be read"))?
                            {
                                if chunk.len() > RESPONSE_LIMIT - data.len() {
                                    return Err(failed("Telegram response exceeds size limit"));
                                }
                                data.extend_from_slice(&chunk);
                            }
                            data.freeze()
                        }
                    }
                }
            };
            let meta = serde_json::from_slice::<EnvelopeMeta>(&body).unwrap_or_default();
            let ok = (200..300).contains(&status) && meta.ok == Some(true);
            let error_code = meta.error_code.unwrap_or(0);
            let committed = tail_committed.load(Ordering::Acquire);
            if ok {
                if !committed {
                    return Err(failed(
                        "Telegram responded before upload verification completed",
                    ));
                }
                op.confirm();
            } else if status < 500 && meta.ok == Some(false) && (400..500).contains(&error_code) {
                op.reject();
            }
            Ok(Call {
                method,
                status,
                body,
                mime,
                error_code,
                ok,
            })
        })
        .await
        .map_err(|_| timed_out())?
    }
}

async fn warm_shards(pool: &[Shard], url: &Url, started: Instant, force: bool) {
    let now = started.elapsed().as_secs().saturating_add(1);
    let warm_count = pool.len().min(WARM_SHARDS);
    let jobs = pool[..warm_count].iter().filter_map(|shard| {
        let last = shard.last_used.load(Ordering::Relaxed);
        let idle = force || last == 0 || now.saturating_sub(last) >= WARM_IDLE_SECS;
        idle.then(|| {
            let http = shard.client().ok();
            let url = url.clone();
            let last_used = &shard.last_used;
            async move {
                let Some(http) = http else {
                    return;
                };
                let res = timeout(Duration::from_secs(5), async {
                    let mut resp = http.get(url).send().await.ok()?;
                    // Drain body so reqwest returns the connection to the keep-alive pool.
                    while resp.chunk().await.ok()?.is_some() {}
                    Some(())
                })
                .await;
                if matches!(res, Ok(Some(()))) {
                    last_used.store(
                        started.elapsed().as_secs().saturating_add(1),
                        Ordering::Relaxed,
                    );
                } else {
                    tracing::debug!("Telegram pool shard warm-up failed");
                }
            }
        })
    });
    futures_util::future::join_all(jobs).await;
}

fn write_quoted(out: &mut String, text: &str) {
    if !text
        .bytes()
        .any(|b| matches!(b, b'\\' | b'"' | b'\r' | b'\n' | 0))
    {
        out.push_str(text);
        return;
    }
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\r' | '\n' | '\0' => out.push('_'),
            _ => out.push(ch),
        }
    }
}

fn random_boundary() -> String {
    let n: u128 = rand::thread_rng().r#gen();
    let mut out = String::with_capacity(41);
    let _ = write!(out, "tt-scrap-{n:032x}");
    out
}

struct Multipart {
    boundary: String,
    size: u64,
    parts: Vec<(Bytes, MediaFile)>,
    tail: Bytes,
}

impl Multipart {
    fn new(fields: Fields, uploads: Vec<Upload>) -> Result<Self> {
        let boundary = random_boundary();
        let mut headers = String::with_capacity(512);
        for (key, value) in fields {
            if value.is_null() || uploads.iter().any(|u| u.field == key) {
                continue;
            }
            headers.push_str("--");
            headers.push_str(&boundary);
            headers.push_str("\r\nContent-Disposition: form-data; name=\"");
            write_quoted(&mut headers, &key);
            headers.push_str("\"\r\n\r\n");
            if let Value::String(s) = value {
                headers.push_str(&s);
            } else {
                let _ = write!(headers, "{value}");
            }
            headers.push_str("\r\n");
        }
        let mut size = 0u64;
        let mut parts = Vec::with_capacity(uploads.len());
        for Upload { field, file } in uploads {
            if file.data.size() != Some(file.size) {
                return Err(Error::internal());
            }
            headers.push_str("--");
            headers.push_str(&boundary);
            headers.push_str("\r\nContent-Disposition: form-data; name=\"");
            write_quoted(&mut headers, &field);
            headers.push_str("\"; filename=\"");
            write_quoted(&mut headers, &file.filename);
            headers.push_str("\"\r\nContent-Type: ");
            headers.push_str(file.mime);
            headers.push_str("\r\n\r\n");
            size = size
                .checked_add(headers.len() as u64)
                .and_then(|s| s.checked_add(file.size))
                .ok_or_else(too_large)?;
            parts.push((Bytes::from(headers), file));
            headers = String::with_capacity(128);
            headers.push_str("\r\n");
        }
        headers.push_str("--");
        headers.push_str(&boundary);
        headers.push_str("--\r\n");
        size = size
            .checked_add(headers.len() as u64)
            .ok_or_else(too_large)?;
        Ok(Self {
            boundary,
            size,
            parts,
            tail: headers.into(),
        })
    }
    fn stream(
        self,
        mut hold: Option<oneshot::Receiver<()>>,
        op: Operation,
        tail_committed: Arc<AtomicBool>,
    ) -> impl Stream<Item = Result<Bytes>> + Send + 'static {
        async_stream::try_stream! {
            for (headers, file) in self.parts {
                yield headers;
                let mut offset = 0;
                let before = if hold.is_some() {
                    file.size.saturating_sub(HOLD)
                } else {
                    file.size
                };
                let streaming = hold.is_some();
                for end in [before, file.size] {
                    while offset < end {
                        let size = (end - offset).min(CHUNK as u64) as usize;
                        let chunk = if streaming {
                            file.data.take_chunk(offset, size).await?
                        } else {
                            file.data.next_chunk(offset, size).await?
                        };
                        if chunk.is_empty() {
                            Err(Error::network())?;
                        }
                        offset += chunk.len() as u64;
                        yield chunk;
                    }
                    if let Some(release) = hold.take() {
                        release.await.map_err(|_| Error::network())?;
                        file.data.verified().await?;
                        // Commit only when the client is actually polling the
                        // verified tail. A queued or canceled upload cannot
                        // have delivered this file.
                        op.commit().await?;
                        tail_committed.store(true, Ordering::Release);
                    }
                }
            }
            yield self.tail;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spool::Buffer;
    use futures_util::StreamExt;
    #[tokio::test]
    async fn exact_length_and_last_block_barrier() {
        let data = Buffer::from_bytes(vec![42; HOLD as usize + 19]);
        let params = json!({"chat_id":-123,"custom":[1,2],"file":"ignored","ignore":null});
        let multipart = Multipart::new(
            params.as_object().unwrap().clone(),
            vec![Upload {
                field: "file".into(),
                file: MediaFile {
                    data,
                    filename: "a\r\n\"b.jpg".into(),
                    mime: "image/jpeg",
                    size: HOLD + 19,
                },
            }],
        )
        .unwrap();
        let size = multipart.size;
        let (tx, rx) = oneshot::channel();
        let committed = Arc::new(AtomicBool::new(false));
        let mut stream =
            Box::pin(multipart.stream(Some(rx), Operation::default(), committed.clone()));
        let header = stream.next().await.unwrap().unwrap();
        let s = std::str::from_utf8(&header).unwrap();
        assert!(
            s.contains("a__\\\"b.jpg")
                && !s.contains("ignored")
                && s.contains("-123")
                && s.contains("[1,2]")
        );
        let first = stream.next().await.unwrap().unwrap();
        assert_eq!(first.len(), 19);
        assert!(futures_util::poll!(stream.next()).is_pending());
        tx.send(()).unwrap();
        let mut count = header.len() + first.len();
        while let Some(v) = stream.next().await {
            count += v.unwrap().len();
        }
        assert_eq!(count as u64, size);
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod behavior;
