//! Route-pinned transfers. The first connection owns one transfer slot.
//! Additional byte ranges borrow idle slots only, never queuing behind a
//! download which may itself be waiting for a free connection.
mod ranges;
mod shared;
use crate::{
    Error, Result,
    cache::Gate,
    identity, instagram,
    media::{self, MediaFile, redirects::Policy},
    model::{Kind, Route, Source},
    net::{self, MediaResponse},
    operation::Operation,
    platform::Service,
    spool::{Store, Writer},
    tiktok::{client::classify_media_response, failure, session::is_app_host_name},
};
use parking_lot::Mutex;
use reqwest::{
    Url,
    header::{HeaderMap, HeaderValue},
};
use sha2::{Digest, Sha256};
pub use shared::SharedHold;
use std::{collections::HashMap, ops::ControlFlow, sync::Arc, time::Duration};
use tokio::{
    sync::mpsc::UnboundedSender,
    time::{Instant, sleep, timeout},
};

const FIRST_PART: u64 = 1 << 20;
const WEAK_ETAG_TTL: Duration = Duration::from_secs(600);
const WEAK_ETAG_CAP: usize = 128;

#[derive(Clone, Copy)]
enum Output<'a> {
    Buffered,
    Stream(&'a UnboundedSender<MediaFile>),
    Shared(&'a shared::SharedDownload),
}

impl Output<'_> {
    fn streamed(self) -> bool {
        !matches!(self, Self::Buffered)
    }
    fn announce(self, file: MediaFile) {
        match self {
            Self::Buffered => {}
            Self::Stream(tx) => {
                let _ = tx.send(file);
            }
            Self::Shared(transfer) => transfer.announce(file),
        }
    }
}

pub struct Downloader {
    pub service: Arc<Service>,
    pub store: Store,
    gate: Gate,
    direct: net::Transport,
    weak_etag_hosts: Mutex<HashMap<String, Instant>>,
    in_flight: shared::Registry,
}
enum Binding {
    TikTok(identity::Lease),
    TikTokMedia {
        identity: String,
        proxy_version: u64,
        transport: net::Transport,
        user_agent: String,
        referer: String,
    },
    Instagram(instagram::Lease),
    Public(net::Transport, Policy),
    Direct,
}
enum Pass {
    Initial,
    Recovered,
}

pub struct Batch<'a> {
    dl: &'a Downloader,
    route: Arc<Route>,
    binding: Binding,
    pass: Pass,
    // Concurrent album items report the last required identity failure,
    // even if another item finishes with a different error.
    recovery: Mutex<Option<Error>>,
}
#[derive(Clone)]
pub struct Downloaded {
    pub file: MediaFile,
    pub width: u32,
    pub height: u32,
    pub sha256: Option<String>,
}

fn needs_tiktok_lease(urls: &[String]) -> bool {
    urls.iter()
        .any(|raw| Url::parse(raw).as_ref().map_or(true, is_app_host_name))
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
            direct: service.direct_media.clone(),
            gate: Gate::new(cfg.download_concurrency, cfg.max_queue),
            weak_etag_hosts: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(HashMap::new()),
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

    fn record_weak_etag(&self, original: &str, final_url: &Url) {
        let now = Instant::now();
        let mut map = self.weak_etag_hosts.lock();
        if map.len() >= WEAK_ETAG_CAP {
            map.retain(|_, until| *until > now);
            if map.len() >= WEAK_ETAG_CAP {
                map.clear();
            }
        }
        let until = now + WEAK_ETAG_TTL;
        if let Ok(parsed) = Url::parse(original)
            && let Some(host) = parsed.host_str()
        {
            map.insert(host.to_ascii_lowercase(), until);
        }
        if let Some(host) = final_url.host_str() {
            map.insert(host.to_ascii_lowercase(), until);
        }
    }
    pub async fn batch(&self, route: Arc<Route>) -> Result<Batch<'_>> {
        self.batch_for_sources(route, &[]).await
    }

    fn shared_transport(&self, proxy: usize) -> Result<net::Transport> {
        Ok(self
            .service
            .tt
            .shared_media_route(proxy)?
            .transport(&self.direct))
    }

    /// Acquire a transfer batch for a known set of sources. When every TikTok
    /// source points to a non-app CDN host (never needing request signing or
    /// session cookies), route through the identity's dedicated media transport
    /// without locking its exclusive API lease (`busy`).
    pub async fn batch_for_sources(
        &self,
        route: Arc<Route>,
        sources: &[&Source],
    ) -> Result<Batch<'_>> {
        let binding = match &*route {
            Route::TikTok {
                identity,
                user_agent,
                referer,
            } if !sources.is_empty() && sources.iter().all(|s| !needs_tiktok_lease(&s.urls)) => {
                let (route, proxy_version) = self.service.tt.media_route(identity)?;
                let transport = route.transport(&self.direct);
                Binding::TikTokMedia {
                    identity: identity.clone(),
                    proxy_version,
                    transport,
                    user_agent: user_agent.clone(),
                    referer: referer.clone(),
                }
            }
            Route::TikTok { identity, .. } => {
                Binding::TikTok(self.service.tt.acquire(Some(identity)).await?)
            }
            Route::Instagram(id) => Binding::Instagram(self.service.ig.media(id).await?),
            Route::X(proxy) => Binding::Public(self.shared_transport(*proxy)?, Policy::X),
            Route::Pinterest(proxy) => {
                Binding::Public(self.shared_transport(*proxy)?, Policy::Pinterest)
            }
            Route::Legacy => Binding::Direct,
        };
        Ok(Batch {
            dl: self,
            route,
            binding,
            pass: Pass::Initial,
            recovery: Mutex::new(None),
        })
    }

    pub async fn asset(&self, source: &Source, op: &Operation) -> Result<Downloaded> {
        self.download(source, op, 0, true, Output::Buffered).await
    }

    async fn download(
        &self,
        source: &Source,
        op: &Operation,
        maximum: u64,
        checksum: bool,
        output: Output<'_>,
    ) -> Result<Downloaded> {
        let mut batch = self
            .batch_for_sources(source.route.clone(), &[source])
            .await?;
        loop {
            let result = batch
                .transfer_to(source, op, maximum, checksum, output)
                .await;
            if let ControlFlow::Break(done) = batch.complete(result, op) {
                return done;
            }
        }
    }

    /// Lightweight lease-free cover fetch for background thumbnail prefetch
    /// and standalone thumbnail preparation. Enforces route readiness and
    /// cooldown checks, HTTPS redirect policies, TikTok app-host exclusion,
    /// and spool memory accounting.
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
        let (transport, policy) = match &*source.route {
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
                let (route, _) = self.service.tt.media_route(identity).ok()?;
                let t = route.transport(&self.direct);
                (t, Policy::TikTokCdn)
            }
            Route::Instagram(id) => {
                headers.insert("user-agent", HeaderValue::from_static(net::BROWSER));
                let t = self.service.ig.media_transport(id)?;
                (t, Policy::Instagram)
            }
            Route::Pinterest(proxy) => {
                headers.insert("user-agent", HeaderValue::from_static(net::BROWSER));
                (self.shared_transport(*proxy).ok()?, Policy::Pinterest)
            }
            Route::X(proxy) => {
                headers.insert("user-agent", HeaderValue::from_static(net::BROWSER));
                (self.shared_transport(*proxy).ok()?, Policy::X)
            }
            Route::Legacy => {
                headers.insert("user-agent", HeaderValue::from_static(net::BROWSER));
                (self.direct.clone(), Policy::Legacy)
            }
        };
        if cap == 0 {
            return None;
        }
        let limits = BodyLimits {
            maximum: cap as u64,
            idle: wait,
        };
        for raw in &source.urls {
            let Ok(url) = Url::parse(raw) else {
                continue;
            };
            let fetch = async {
                let mut response = policy
                    .fetch(&transport, url, &headers, wait, 5)
                    .await
                    .ok()?;
                let end = response.length;
                if response.response.status() != 200 || end.is_some_and(|n| n > limits.maximum) {
                    return None;
                }
                let prefix = response
                    .peek(end.unwrap_or(512).min(512) as usize, wait)
                    .await
                    .ok()?;
                let mime = media::detect(prefix, Kind::Cover)?;
                let writer = self.store.open(end).await.ok()?;
                let mut offset = 0;
                limits
                    .copy(&writer, response, &mut offset, end, None)
                    .await
                    .ok()?;
                let size = writer.seal().ok()?;
                if size == 0 {
                    return None;
                }
                writer.verify().ok()?;
                Some(MediaFile {
                    size,
                    data: writer.buffer.clone(),
                    filename: media::filename(&source.asset.filename, mime),
                    mime,
                })
            };
            if let Ok(Some(file)) = timeout(wait, fetch).await {
                return Some(file);
            }
        }
        None
    }
}

impl Batch<'_> {
    /// Continue repeats the entire batch once on the same recovered identity.
    pub(crate) fn complete<T>(
        &mut self,
        result: Result<T>,
        op: &Operation,
    ) -> ControlFlow<Result<T>> {
        match &mut self.binding {
            Binding::TikTok(lease) => {
                let recovery = self.recovery.get_mut().take();
                let error = recovery.as_ref().or_else(|| result.as_ref().err());
                if matches!(self.pass, Pass::Initial)
                    && let Some(e) = error
                    && lease.recover(e, op)
                {
                    self.pass = Pass::Recovered;
                    return ControlFlow::Continue(());
                }
                lease.finish(error);
            }
            Binding::TikTokMedia {
                identity,
                proxy_version,
                ..
            } => {
                self.dl.service.tt.report_media_outcome(
                    identity,
                    *proxy_version,
                    result.as_ref().err(),
                );
            }
            _ => {}
        }
        ControlFlow::Break(result.map_err(failure::public))
    }
    pub async fn transfer(
        &self,
        source: &Source,
        op: &Operation,
        maximum: u64,
        checksum: bool,
        started: Option<&UnboundedSender<MediaFile>>,
    ) -> Result<Downloaded> {
        self.transfer_to(
            source,
            op,
            maximum,
            checksum,
            started.map_or(Output::Buffered, Output::Stream),
        )
        .await
    }

    async fn transfer_to(
        &self,
        source: &Source,
        op: &Operation,
        maximum: u64,
        checksum: bool,
        output: Output<'_>,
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
            limits: BodyLimits {
                maximum: limit(maximum, cfg.max_bytes),
                idle: op.stall_limit(cfg.idle_timeout),
            },
            checksum,
            output,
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
    limits: BodyLimits,
    checksum: bool,
    output: Output<'a>,
}
impl Transfer<'_> {
    async fn run(&self) -> Result<Downloaded> {
        let urls = &self.source.urls;
        if urls.is_empty() {
            return Err(Error::missing_asset());
        }
        let attempts = urls.len().max(self.batch.dl.service.cfg.download_attempts);
        let pinterest = matches!(self.batch.binding, Binding::Public(_, Policy::Pinterest));
        let mut oversized = None;
        let mut last = Error::network();
        for i in 0..attempts {
            if i > 0 && !self.op.retry_with_error("media", Some(&last)) {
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
            // Pinterest alternatives are distinct encodes. A smaller one can
            // fit the same upload budget. Never cycle back to a known oversize
            // file, and keep the 413 if the remaining variants are unavailable.
            let alternate = pinterest && i + 1 < urls.len();
            if last.code == "asset_too_large" {
                if !alternate {
                    break;
                }
                oversized = Some(last.clone());
            }
            if failure::recoverable(&last)
                || last.code == "service_not_configured"
                || (oversized.is_some() && !alternate)
                || !self.op.check_may_retry(&last)
            {
                break;
            }
            if i + 1 < attempts && !alternate {
                sleep(self.delay(i)).await;
            }
        }
        Err(oversized.unwrap_or(last))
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
        let url = Url::parse(source).map_err(|_| invalid("Media URL is invalid"))?;
        match &self.batch.binding {
            Binding::TikTok(lease) => {
                if let Route::TikTok { referer, .. } = &*self.source.route {
                    h.insert("referer", referer.parse().map_err(|_| Error::network())?);
                }
                lease.app.media(url, h, &cfg.session_id, wait, idle).await
            }
            Binding::TikTokMedia {
                transport,
                user_agent,
                referer,
                ..
            } => {
                if let Ok(v) = user_agent.parse() {
                    h.insert("user-agent", v);
                }
                if let Ok(v) = referer.parse() {
                    h.insert("referer", v);
                }
                let response = Policy::TikTokCdn
                    .fetch(transport, url, &h, wait, 10)
                    .await?;
                classify_media_response(response, idle).await
            }
            Binding::Instagram(lease) => lease.open(url, &h, wait).await,
            Binding::Public(transport, policy) => {
                h.insert("user-agent", HeaderValue::from_static(net::BROWSER));
                policy.fetch(transport, url, &h, wait, 10).await
            }
            Binding::Direct => {
                h.insert("user-agent", HeaderValue::from_static(net::BROWSER));
                Policy::Legacy.fetch(&dl.direct, url, &h, wait, 10).await
            }
        }
    }

    async fn once(&self, source: &str) -> Result<Downloaded> {
        let cfg = &self.batch.dl.service.cfg;
        // Streamed Telegram uploads consume bytes sequentially from byte 0;
        // skipping Range probing avoids weak/missing-ETag double fetches and
        // mid-stream 1 MiB stall gaps on cold connections.
        let ranged = !self.output.streamed()
            && cfg.parts > 1
            && !matches!(self.source.asset.kind, Kind::Cover | Kind::Thumbnail)
            && self.batch.dl.ranged_allowed(source);
        let (mut response, plan) = self.begin(source, ranged).await?;
        let (end, total) = plan.lengths();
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
        if matches!(self.batch.binding, Binding::Public(..))
            && asset.kind != Kind::Video
            && !mime.starts_with("image/")
        {
            return Err(invalid("Upstream returned invalid image data"));
        }
        let writer = self.batch.dl.store.open(total).await?;
        if asset.kind == Kind::Video && self.output.streamed() && total.is_some() {
            writer.enable_mp4_streaming();
        }
        let file = |size| MediaFile {
            data: writer.buffer.clone(),
            filename: media::filename(&asset.filename, mime),
            mime,
            size,
        };
        if self.output.streamed()
            && let Some(n) = total
        {
            self.output.announce(file(n));
        }
        let digest = if let ranges::Plan::Parallel { end, total, tag } = plan {
            self.ranges(&writer, response, source, tag, end, total)
                .await?
        } else {
            let mut hash = self.checksum.then(Sha256::new);
            let mut offset = 0;
            self.limits
                .copy(&writer, response, &mut offset, end, hash.as_mut())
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
}

struct BodyLimits {
    maximum: u64,
    idle: Duration,
}

impl BodyLimits {
    async fn copy(
        &self,
        writer: &Writer,
        mut res: MediaResponse,
        offset: &mut u64,
        end: Option<u64>,
        mut hash: Option<&mut Sha256>,
    ) -> Result<()> {
        let mut prefix = (!res.prefix.is_empty()).then_some(res.prefix);
        loop {
            let bytes = if let Some(b) = prefix.take() {
                b
            } else {
                let Some(b) = timeout(self.idle, res.response.chunk()).await?? else {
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
