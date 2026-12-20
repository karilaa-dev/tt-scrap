//! Route-pinned transfers. The first connection owns one transfer slot.
//! Additional byte ranges borrow idle slots only, never queuing behind a
//! download which may itself be waiting for a free connection.
mod ranges;
use crate::{
    Error, Result,
    cache::Gate,
    identity, instagram,
    media::{self, MediaFile},
    model::{Kind, Route, Source},
    net::{self, MediaResponse},
    operation::Operation,
    platform::Service,
    spool::{Buffer, Store, Writer},
    tiktok::{failure, session::app_host},
};
use parking_lot::Mutex;
use reqwest::{
    Url,
    header::{HeaderMap, HeaderValue},
};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    sync::mpsc::UnboundedSender,
    time::{Instant, sleep, timeout},
};

const FIRST_PART: u64 = 1 << 20;
#[cfg(not(test))]
const WEAK_ETAG_TTL: Duration = Duration::from_secs(600);
#[cfg(not(test))]
const WEAK_ETAG_CAP: usize = 128;

pub struct Downloader {
    pub service: Arc<Service>,
    pub store: Store,
    gate: Gate,
    direct: net::Transport,
    weak_etag_hosts: Mutex<HashMap<String, Instant>>,
}
enum Binding {
    TikTok(identity::Lease),
    Instagram(instagram::Lease),
    Direct,
}
pub struct Batch<'a> {
    dl: &'a Downloader,
    route: Arc<Route>,
    binding: Binding,
    recovery: Mutex<Option<Error>>,
    retried: bool,
}
pub struct Downloaded {
    pub file: MediaFile,
    pub width: u32,
    pub height: u32,
    pub sha256: Option<String>,
}

fn limit(a: u64, b: u64) -> u64 {
    if a == 0 || b == 0 { a.max(b) } else { a.min(b) }
}
fn invalid(msg: &'static str) -> Error {
    Error::new("upstream_network_error", msg, 502)
}
fn too_large() -> Error {
    Error::new(
        "asset_too_large",
        "Media exceeds the configured download limit",
        413,
    )
}
fn truncated() -> Error {
    invalid("Media download is empty or truncated")
}

impl Downloader {
    pub fn new(service: Arc<Service>) -> Result<Arc<Self>> {
        let cfg = &service.cfg;
        Ok(Arc::new(Self {
            store: Store::new(cfg),
            direct: net::Transport::open_media("", cfg.connections)?,
            gate: Gate::new(cfg.download_concurrency, cfg.max_queue),
            weak_etag_hosts: Mutex::new(HashMap::new()),
            service,
        }))
    }

    fn ranged_allowed(&self, raw: &str) -> bool {
        let Ok(url) = Url::parse(raw) else {
            return true;
        };
        let Some(host) = url.host_str() else {
            return true;
        };
        let key = host.to_ascii_lowercase();
        let mut map = self.weak_etag_hosts.lock();
        if let Some(&until) = map.get(&key) {
            if Instant::now() < until {
                return false;
            }
            map.remove(&key);
        }
        true
    }

    fn record_weak_etag(&self, url: &Url) {
        #[cfg(not(test))]
        if let Some(host) = url.host_str() {
            let now = Instant::now();
            let mut map = self.weak_etag_hosts.lock();
            if map.len() >= WEAK_ETAG_CAP {
                map.retain(|_, until| *until > now);
                if map.len() >= WEAK_ETAG_CAP {
                    map.clear();
                }
            }
            map.insert(host.to_ascii_lowercase(), now + WEAK_ETAG_TTL);
        }
        #[cfg(test)]
        let _ = url;
    }
    pub async fn batch(&self, route: Arc<Route>) -> Result<Batch<'_>> {
        let binding = match &*route {
            Route::TikTok { identity, .. } => {
                Binding::TikTok(self.service.tt.acquire(Some(identity)).await?)
            }
            Route::Instagram(id) => Binding::Instagram(self.service.ig.media(id).await?),
            Route::Legacy => Binding::Direct,
        };
        Ok(Batch {
            dl: self,
            route,
            binding,
            recovery: Mutex::new(None),
            retried: false,
        })
    }

    pub async fn asset(&self, source: &Source, op: &Operation) -> Result<Downloaded> {
        let mut batch = self.batch(source.route.clone()).await?;
        loop {
            let result = batch.transfer(source, op, 0, true, None).await;
            if let Some(done) = batch.complete(result, op) {
                return done;
            }
        }
    }

    /// Lightweight lease-free cover fetch for background thumbnail prefetch.
    /// Never locks a TikTok identity or Instagram account slot, and skips any
    /// TikTok app-API host URLs so signing/cookies stay exclusively on leased
    /// transfers.
    pub async fn fetch_cover(
        &self,
        source: &Source,
        max_bytes: usize,
        wait: Duration,
    ) -> Option<MediaFile> {
        let cap = if self.service.cfg.max_bytes > 0 {
            max_bytes.min(self.service.cfg.max_bytes as usize)
        } else {
            max_bytes
        };
        let mut headers = HeaderMap::with_capacity(3);
        headers.insert("accept-encoding", HeaderValue::from_static("identity"));
        let (transport, is_tiktok, https_only) = match &*source.route {
            Route::TikTok {
                identity,
                user_agent,
                referer,
            } => {
                if let Ok(v) = user_agent.parse() {
                    headers.insert("user-agent", v);
                }
                if let Ok(v) = referer.parse() {
                    headers.insert("referer", v);
                }
                let t = match self.service.tt.media_transport(identity)? {
                    identity::MediaRoute::Proxy(t) => t,
                    identity::MediaRoute::Direct => self.direct.clone(),
                };
                (t, true, false)
            }
            Route::Instagram(id) => {
                headers.insert("user-agent", HeaderValue::from_static(net::BROWSER));
                let t = self.service.ig.media_transport(id)?;
                (t, false, true)
            }
            Route::Legacy => {
                headers.insert("user-agent", HeaderValue::from_static(net::BROWSER));
                (self.direct.clone(), false, false)
            }
        };
        for raw in &source.urls {
            let Ok(mut url) = Url::parse(raw) else {
                continue;
            };
            let fetched = timeout(wait, async {
                for _ in 0..5 {
                    if !net::check_media_url(&url, https_only).await
                        || (is_tiktok && app_host(&url))
                    {
                        return None;
                    }
                    let res = transport
                        .send(|c| c.get(url.clone()).headers(headers.clone()))
                        .await
                        .ok()?;
                    let status = res.status().as_u16();
                    if matches!(status, 301 | 302 | 303 | 307 | 308) {
                        let loc = net::header(res.headers(), "location");
                        if loc.is_empty() {
                            return None;
                        }
                        url = url.join(loc).ok()?;
                        continue;
                    }
                    if status != 200 {
                        return None;
                    }
                    let bytes = net::read_limited(res, cap).await.ok()?;
                    if bytes.is_empty() {
                        return None;
                    }
                    let mime = media::detect(&bytes[..bytes.len().min(512)], Kind::Cover)?;
                    return Some(MediaFile {
                        size: bytes.len() as u64,
                        data: Buffer::from_bytes(bytes),
                        filename: media::filename(&source.asset.filename, mime),
                        mime,
                    });
                }
                None
            })
            .await
            .ok()
            .flatten();
            if fetched.is_some() {
                return fetched;
            }
        }
        None
    }
}

impl Batch<'_> {
    /// Release the lease on success or final failure. None asks the caller to
    /// repeat the entire batch once on the same recovered TikTok identity.
    pub(crate) fn complete<T>(&mut self, result: Result<T>, op: &Operation) -> Option<Result<T>> {
        if let Binding::TikTok(lease) = &mut self.binding {
            let recovery = self.recovery.lock().take();
            let error = recovery.as_ref().or_else(|| result.as_ref().err());
            if !self.retried
                && let Some(e) = error
                && lease.recover(e, op)
            {
                self.retried = true;
                return None;
            }
            lease.finish(error);
        }
        Some(result.map_err(failure::public))
    }
    pub async fn transfer(
        &self,
        source: &Source,
        op: &Operation,
        maximum: u64,
        checksum: bool,
        started: Option<&UnboundedSender<MediaFile>>,
    ) -> Result<Downloaded> {
        if !Arc::ptr_eq(&source.route, &self.route)
            && !matches!(
                (&*source.route, &*self.route),
                (Route::Legacy, Route::Legacy)
            )
        {
            return Err(Error::upstream(
                "Media does not belong to the leased identity",
            ));
        }
        let cfg = &self.dl.service.cfg;
        let _permit = self.dl.gate.acquire().await?;
        let transfer = Transfer {
            batch: self,
            op,
            source,
            maximum: limit(maximum, cfg.max_bytes),
            checksum,
            started,
        };
        let outcome = timeout(cfg.download_timeout, transfer.run()).await?;
        if op.required()
            && let Err(e) = &outcome
            && failure::recoverable(e)
        {
            *self.recovery.lock() = Some(e.clone());
        }
        outcome
    }
}
struct Transfer<'a> {
    batch: &'a Batch<'a>,
    op: &'a Operation,
    source: &'a Source,
    maximum: u64,
    checksum: bool,
    started: Option<&'a UnboundedSender<MediaFile>>,
}
impl Transfer<'_> {
    async fn run(&self) -> Result<Downloaded> {
        let urls = &self.source.urls;
        if urls.is_empty() {
            return Err(Error::missing_asset());
        }
        let attempts = urls.len().max(self.batch.dl.service.cfg.download_attempts);
        let mut last = Error::network();
        for i in 0..attempts {
            if i > 0 && !self.op.retry("media") {
                break;
            }
            let began = Instant::now();
            last = match self.once(&urls[i % urls.len()]).await {
                Ok(download) => return Ok(download),
                Err(e) => e,
            };
            tracing::warn!(
                attempt = i + 1,
                source_index = i % urls.len(),
                elapsed_ms = began.elapsed().as_millis() as u64,
                error_code = last.code,
                "Media attempt failed"
            );
            if failure::recoverable(&last)
                || matches!(last.code, "asset_too_large" | "service_not_configured")
                || !self.op.may_retry()
            {
                break;
            }
            if i + 1 < attempts {
                sleep(self.delay(i)).await;
            }
        }
        Err(last)
    }
    fn delay(&self, i: usize) -> Duration {
        let cfg = &self.batch.dl.service.cfg;
        let factor = (1 << i.min(10)) as f64 * (1. + rand::random::<f64>() * 0.1);
        cfg.retry_delay.mul_f64(factor).min(cfg.download_timeout)
    }
    async fn open(
        &self,
        source: &str,
        range: Option<(u64, u64)>,
        etag: Option<&str>,
    ) -> Result<MediaResponse> {
        let dl = self.batch.dl;
        let cfg = &dl.service.cfg;
        let wait = self.op.stall_limit(cfg.header_timeout);
        let idle = self.op.stall_limit(cfg.idle_timeout);
        let mut h = HeaderMap::with_capacity(4);
        h.insert("accept-encoding", HeaderValue::from_static("identity"));
        if let Some((start, end)) = range {
            use std::io::Write;
            let mut buf = [0u8; 64];
            let mut cur = std::io::Cursor::new(&mut buf[..]);
            let _ = write!(cur, "bytes={start}-{}", end - 1);
            let len = cur.position() as usize;
            h.insert("range", HeaderValue::from_bytes(&buf[..len]).unwrap());
        }
        if let Some(tag) = etag {
            h.insert("if-range", tag.parse().map_err(|_| Error::network())?);
        }
        let mut url = Url::parse(source).map_err(|_| invalid("Media URL is invalid"))?;
        match &self.batch.binding {
            Binding::TikTok(lease) => {
                if let Route::TikTok { referer, .. } = &*self.source.route {
                    h.insert("referer", referer.parse().map_err(|_| Error::network())?);
                }
                lease.app.media(url, h, &cfg.session_id, wait, idle).await
            }
            Binding::Instagram(lease) => lease.open(url, &h, wait).await,
            Binding::Direct => {
                h.insert("user-agent", HeaderValue::from_static(net::BROWSER));
                for _ in 0..10 {
                    if !net::check_media_url(&url, false).await {
                        return Err(invalid("Media URL is invalid"));
                    }
                    let res = timeout(
                        wait,
                        dl.direct.send(|c| c.get(url.clone()).headers(h.clone())),
                    )
                    .await??;
                    if !matches!(res.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                        return Ok(res.into());
                    }
                    let loc = net::header(res.headers(), "location");
                    if loc.is_empty() {
                        return Err(Error::network());
                    }
                    url = url.join(loc).map_err(|_| Error::network())?;
                }
                Err(Error::network())
            }
        }
    }

    async fn once(&self, source: &str) -> Result<Downloaded> {
        let cfg = &self.batch.dl.service.cfg;
        // Streamed Telegram uploads consume bytes sequentially from byte 0;
        // skipping Range probing avoids weak/missing-ETag double fetches and
        // mid-stream 1 MiB stall gaps on cold connections.
        let ranged = self.started.is_none()
            && cfg.parts > 1
            && !matches!(self.source.asset.kind, Kind::Cover | Kind::Thumbnail)
            && self.batch.dl.ranged_allowed(source);
        let mut response = self
            .open(source, ranged.then_some((0, FIRST_PART)), None)
            .await?;
        let mut bounds = None;
        if response.response.status() == 206 && ranged {
            let (from, end, total) = ranges::bounds(&response)?;
            if from != 0 {
                return Err(ranges::invalid_range());
            }
            if self.maximum > 0 && total > self.maximum {
                return Err(too_large());
            }
            if total > end {
                if let Some(tag) = ranges::strong_etag(&response) {
                    bounds = Some((end, total, tag.to_owned()));
                } else {
                    // A weak or missing validator makes parallel assembly unsafe.
                    self.batch.dl.record_weak_etag(response.response.url());
                    drop(response);
                    response = self.open(source, None, None).await?;
                    if response.response.status() != 200 {
                        return Err(invalid("Media download returned an unsuccessful response"));
                    }
                }
            } else {
                bounds = Some((end, total, String::new()));
            }
        }
        let (end, total) = if let Some((end, total, _)) = bounds.as_ref() {
            (Some(*end), Some(*total))
        } else if response.response.status() == 200 {
            (response.length, response.length)
        } else {
            return Err(invalid("Media download returned an unsuccessful response"));
        };
        if self.maximum > 0 && total.is_some_and(|n| n > self.maximum) {
            return Err(too_large());
        }
        let prefix = response
            .peek(
                end.unwrap_or(512).min(512) as usize,
                self.op.stall_limit(cfg.idle_timeout),
            )
            .await?;
        if prefix.is_empty() {
            return Err(truncated());
        }
        let asset = &self.source.asset;
        let mime = media::detect(prefix, asset.kind)
            .ok_or_else(|| invalid("Upstream returned unsupported media bytes"))?;
        if asset.kind == Kind::Video && mime != "video/mp4" {
            return Err(invalid("Upstream video is not MP4"));
        }
        let writer = self.batch.dl.store.open(total).await?;
        if asset.kind == Kind::Video && self.started.is_some() && total.is_some() {
            writer.enable_mp4_streaming();
        }
        let file = |size| MediaFile {
            data: writer.buffer.clone(),
            filename: media::filename(&asset.filename, mime),
            mime,
            size,
        };
        if let Some(tx) = self.started
            && let Some(n) = total
        {
            let _ = tx.send(file(n));
        }
        let digest = if let Some((end, total, tag)) = bounds
            && end < total
        {
            self.ranges(&writer, response, source, tag, end, total)
                .await?
        } else {
            let mut hash = self.checksum.then(Sha256::new);
            let mut offset = 0;
            self.copy(&writer, response, &mut offset, end, hash.as_mut())
                .await?;
            hash
        };
        let size = writer.seal().map_err(|_| truncated())?;
        if size == 0 {
            return Err(truncated());
        }
        let (width, height) = if asset.kind == Kind::Video {
            media::mp4::dimensions(&writer.buffer).await?
        } else {
            (0, 0)
        };
        writer.verify()?;
        Ok(Downloaded {
            file: file(size),
            width,
            height,
            sha256: digest.map(|d| hex::encode(d.finalize())),
        })
    }

    async fn copy(
        &self,
        writer: &Writer,
        mut res: MediaResponse,
        offset: &mut u64,
        end: Option<u64>,
        mut hash: Option<&mut Sha256>,
    ) -> Result<()> {
        let idle = self.op.stall_limit(self.batch.dl.service.cfg.idle_timeout);
        let mut prefix = (!res.prefix.is_empty()).then_some(res.prefix);
        loop {
            let bytes = if let Some(b) = prefix.take() {
                b
            } else {
                let Some(b) = timeout(idle, res.response.chunk()).await?? else {
                    break;
                };
                b
            };
            let next = offset
                .checked_add(bytes.len() as u64)
                .ok_or_else(too_large)?;
            if self.maximum > 0 && next > self.maximum {
                return Err(too_large());
            }
            if end.is_some_and(|n| next > n) {
                return Err(invalid("Media download exceeds its declared length"));
            }
            if let Some(d) = &mut hash {
                d.update(&bytes);
            }
            writer.write(*offset, bytes).await?;
            *offset = next;
        }
        if end.is_some_and(|n| *offset != n) {
            return Err(truncated());
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests;
