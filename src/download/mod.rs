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
    operation::{Operation, SharedGroup},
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
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{
        Notify,
        mpsc::{self, UnboundedSender},
    },
    time::{Instant, sleep, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const FIRST_PART: u64 = 1 << 20;
const WEAK_ETAG_TTL: Duration = Duration::from_secs(600);
const WEAK_ETAG_CAP: usize = 128;

type SharedKey = (Uuid, u64, bool);

#[derive(Default)]
struct SharedProgress {
    shared: bool,
    started: Option<MediaFile>,
    generation: u64,
    done: Option<Result<Downloaded>>,
}

struct SharedDownload {
    key: SharedKey,
    progress: Arc<Mutex<SharedProgress>>,
    changed: Arc<Notify>,
    group: Arc<SharedGroup>,
    cancel: CancellationToken,
}

impl SharedDownload {
    fn new(key: SharedKey) -> Arc<Self> {
        let progress = Arc::new(Mutex::new(SharedProgress::default()));
        let changed = Arc::new(Notify::new());
        let progress_retry = progress.clone();
        let group = SharedGroup::new(changed.clone(), move || {
            progress_retry.lock().started = None;
        });
        Arc::new(Self {
            key,
            progress,
            changed,
            group,
            cancel: CancellationToken::new(),
        })
    }
}

struct InFlightSlot {
    shared: Arc<SharedDownload>,
    subscribers: usize,
}

/// Keeps a shared download alive in `Downloader::in_flight` while the caller
/// finishes streaming its Telegram upload. Dropping the final hold removes the
/// entry and cancels the background download if it is still running.
pub struct SharedHold {
    dl: Arc<Downloader>,
    entry: Option<Arc<SharedDownload>>,
    sub_id: Option<u64>,
}

impl Drop for SharedHold {
    fn drop(&mut self) {
        let Some(entry) = self.entry.take() else {
            return;
        };
        if let Some(id) = self.sub_id.take() {
            entry.group.leave(id);
        }
        let mut map = self.dl.in_flight.lock();
        if let Some(slot) = map.get_mut(&entry.key)
            && Arc::ptr_eq(&slot.shared, &entry)
        {
            slot.subscribers = slot.subscribers.saturating_sub(1);
            if slot.subscribers == 0 {
                map.remove(&entry.key);
                entry.cancel.cancel();
            }
        }
    }
}

pub struct Downloader {
    pub service: Arc<Service>,
    pub store: Store,
    gate: Gate,
    direct: net::Transport,
    weak_etag_hosts: Mutex<HashMap<String, Instant>>,
    in_flight: Mutex<HashMap<SharedKey, InFlightSlot>>,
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
    Direct,
}
pub struct Batch<'a> {
    dl: &'a Downloader,
    route: Arc<Route>,
    binding: Binding,
    recovery: Mutex<Option<Error>>,
    local_rejection: AtomicBool,
    retried: bool,
}
#[derive(Clone)]
pub struct Downloaded {
    pub file: MediaFile,
    pub width: u32,
    pub height: u32,
    pub sha256: Option<String>,
}

fn needs_tiktok_lease(urls: &[String]) -> bool {
    urls.iter().any(|raw| {
        Url::parse(raw).is_err_and(|_| true) || Url::parse(raw).is_ok_and(|u| is_app_host_name(&u))
    })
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
            local_rejection: AtomicBool::new(false),
            retried: false,
        })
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
                let transport = match route {
                    identity::MediaRoute::Proxy(t) => t,
                    identity::MediaRoute::Direct => self.direct.clone(),
                };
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
            Route::Legacy => Binding::Direct,
        };
        Ok(Batch {
            dl: self,
            route,
            binding,
            recovery: Mutex::new(None),
            local_rejection: AtomicBool::new(false),
            retried: false,
        })
    }

    pub async fn asset(&self, source: &Source, op: &Operation) -> Result<Downloaded> {
        let mut batch = self
            .batch_for_sources(source.route.clone(), &[source])
            .await?;
        loop {
            let result = batch.transfer(source, op, 0, true, None).await;
            if let Some(done) = batch.complete(result, op) {
                return done;
            }
        }
    }

    /// Coalesce concurrent streamed Telegram downloads of the same asset onto a
    /// single upstream fetch and shared `spool::Buffer`. If a late caller cannot
    /// share because sole-consumer MP4 reclamation already discarded chunks, it
    /// transparently falls back to an independent transfer.
    pub async fn stream_shared(
        self: &Arc<Self>,
        source: Arc<Source>,
        maximum: u64,
        op: &Operation,
        started: &UnboundedSender<MediaFile>,
    ) -> Result<(Downloaded, SharedHold)> {
        if op.expired() {
            return Err(Error::timeout());
        }
        let effective_max = limit(maximum, self.service.cfg.max_bytes);
        let key: SharedKey = (source.asset.asset_id, effective_max, op.is_budgeted());
        enum Join {
            Joined(Arc<SharedDownload>, Option<u64>),
            Leader(Arc<SharedDownload>, u64),
            Fallback,
        }
        let join = {
            let mut map = self.in_flight.lock();
            if let Some(slot) = map.get_mut(&key) {
                let mut p = slot.shared.progress.lock();
                if matches!(p.done, Some(Err(_))) {
                    drop(p);
                    let entry = SharedDownload::new(key);
                    let sub_id = entry.group.join(op.clone());
                    *slot = InFlightSlot {
                        shared: entry.clone(),
                        subscribers: 1,
                    };
                    Join::Leader(entry, sub_id)
                } else {
                    let can_share = match (&p.done, &p.started) {
                        (Some(Ok(done)), _) => done.file.data.try_share(),
                        (_, Some(file)) => file.data.try_share(),
                        _ => true,
                    };
                    if can_share {
                        p.shared = true;
                        slot.subscribers += 1;
                        let sub_id = p.done.is_none().then(|| slot.shared.group.join(op.clone()));
                        Join::Joined(slot.shared.clone(), sub_id)
                    } else {
                        Join::Fallback
                    }
                }
            } else {
                let entry = SharedDownload::new(key);
                let sub_id = entry.group.join(op.clone());
                map.insert(
                    key,
                    InFlightSlot {
                        shared: entry.clone(),
                        subscribers: 1,
                    },
                );
                Join::Leader(entry, sub_id)
            }
        };

        let (entry, sub_id) = match join {
            Join::Joined(e, sub_id) => (e, sub_id),
            Join::Leader(e, sub_id) => {
                let dl = self.clone();
                let entry_task = e.clone();
                let source_task = source.clone();
                tokio::spawn(async move {
                    struct TaskCleanup {
                        dl: Arc<Downloader>,
                        entry: Arc<SharedDownload>,
                        finished: bool,
                    }
                    impl Drop for TaskCleanup {
                        fn drop(&mut self) {
                            if !self.finished {
                                {
                                    let mut map = self.dl.in_flight.lock();
                                    if map
                                        .get(&self.entry.key)
                                        .is_some_and(|s| Arc::ptr_eq(&s.shared, &self.entry))
                                    {
                                        map.remove(&self.entry.key);
                                    }
                                }
                                let mut p = self.entry.progress.lock();
                                p.started = None;
                                if p.done.is_none() {
                                    p.done = Some(Err(Error::network()));
                                }
                                drop(p);
                                self.entry.changed.notify_waiters();
                            }
                        }
                    }
                    let mut cleanup = TaskCleanup {
                        dl: dl.clone(),
                        entry: entry_task.clone(),
                        finished: false,
                    };
                    let (tx, mut rx) = mpsc::unbounded_channel::<MediaFile>();
                    let entry_fwd = entry_task.clone();
                    let forward = async move {
                        while let Some(file) = rx.recv().await {
                            let mut p = entry_fwd.progress.lock();
                            if p.shared {
                                let _ = file.data.try_share();
                            }
                            p.generation += 1;
                            p.started = Some(file);
                            drop(p);
                            entry_fwd.changed.notify_waiters();
                        }
                    };
                    let dl_fetch = dl.clone();
                    let shared_op = Operation::shared(entry_task.group.clone());
                    let fetch = async move {
                        let mut batch = dl_fetch
                            .batch_for_sources(source_task.route.clone(), &[&source_task])
                            .await?;
                        let out = loop {
                            let result = batch
                                .transfer(&source_task, &shared_op, maximum, false, Some(&tx))
                                .await;
                            if let Some(done) = batch.complete(result, &shared_op) {
                                break done;
                            }
                        };
                        drop(tx);
                        out
                    };
                    let result = tokio::select! {
                        biased;
                        _ = entry_task.cancel.cancelled() => Err(Error::network()),
                        res = async {
                            let (res, ()) = tokio::join!(fetch, forward);
                            res
                        } => res,
                    };
                    // `batch` (identity/account lease and transfer permit) has
                    // already been dropped above before publishing `done`.
                    if result.is_err() {
                        let mut map = dl.in_flight.lock();
                        if map
                            .get(&entry_task.key)
                            .is_some_and(|s| Arc::ptr_eq(&s.shared, &entry_task))
                        {
                            map.remove(&entry_task.key);
                        }
                    }
                    {
                        let mut p = entry_task.progress.lock();
                        // Clear any earlier generation's buffer before
                        // publishing completion so failed attempts never stay
                        // resident through a successful upload.
                        p.started = None;
                        if let Ok(ref d) = result
                            && p.shared
                        {
                            let _ = d.file.data.try_share();
                        }
                        p.done = Some(result);
                    }
                    cleanup.finished = true;
                    entry_task.changed.notify_waiters();
                });
                (e, Some(sub_id))
            }
            Join::Fallback => {
                let mut batch = self
                    .batch_for_sources(source.route.clone(), &[&source])
                    .await?;
                let done = loop {
                    let result = batch
                        .transfer(&source, op, maximum, false, Some(started))
                        .await;
                    if let Some(done) = batch.complete(result, op) {
                        break done?;
                    }
                };
                return Ok((
                    done,
                    SharedHold {
                        dl: self.clone(),
                        entry: None,
                        sub_id: None,
                    },
                ));
            }
        };

        let hold = SharedHold {
            dl: self.clone(),
            entry: Some(entry.clone()),
            sub_id,
        };
        let default_deadline = Instant::now() + self.service.cfg.download_timeout;
        let deadline = op
            .deadline
            .map_or(default_deadline, |d| d.min(default_deadline));
        let mut seen_gen = 0u64;
        loop {
            let notified = entry.changed.notified();
            let (next_file, next_gen, done) = {
                let p = entry.progress.lock();
                let f = (p.generation > seen_gen)
                    .then(|| p.started.clone())
                    .flatten();
                (f, p.generation, p.done.clone())
            };
            // Check eviction AFTER taking the progress snapshot so a subscriber
            // evicted before a retry started cannot slip through and receive a
            // subsequent attempt's result.
            if let Some(id) = hold.sub_id
                && let Some(err) = entry.group.evicted_error(id)
            {
                return Err(failure::public(err));
            }
            if let Some(file) = next_file {
                seen_gen = next_gen;
                let _ = started.send(file);
            }
            if let Some(result) = done {
                return result.map(|d| (d, hold));
            }
            timeout_at(deadline, notified)
                .await
                .map_err(|_| Error::timeout())?;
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
        let (transport, is_tiktok, require_https_all) = match &*source.route {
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
                let t = match route {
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
            let mut seen_https = url.scheme() == "https";
            let fetched = timeout(wait, async {
                for hop in 0..5 {
                    if url.scheme() == "https" {
                        seen_https = true;
                    }
                    let https_only = require_https_all || (hop > 0 && (is_tiktok || seen_https));
                    if !net::check_media_url(&url, https_only).await
                        || (is_tiktok && is_app_host_name(&url))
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
                    let mut media_res = MediaResponse::from(res);
                    if media_res.length.is_some_and(|n| n > cap as u64) {
                        return None;
                    }
                    let peek_len = media_res.length.unwrap_or(512).min(512) as usize;
                    let prefix = media_res.peek(peek_len, wait).await.ok()?;
                    if prefix.is_empty() {
                        return None;
                    }
                    let mime = media::detect(prefix, Kind::Cover)?;
                    let writer = self.store.open(media_res.length).await.ok()?;
                    let mut offset = 0u64;
                    let mut prefix_chunk =
                        (!media_res.prefix.is_empty()).then_some(media_res.prefix);
                    loop {
                        let bytes = if let Some(b) = prefix_chunk.take() {
                            b
                        } else {
                            let Some(b) = media_res.response.chunk().await.ok()? else {
                                break;
                            };
                            b
                        };
                        let next = offset.checked_add(bytes.len() as u64)?;
                        if next > cap as u64 || media_res.length.is_some_and(|n| next > n) {
                            return None;
                        }
                        writer.write(offset, bytes).await.ok()?;
                        offset = next;
                    }
                    if media_res.length.is_some_and(|n| offset != n) {
                        return None;
                    }
                    let size = writer.seal().ok()?;
                    if size == 0 {
                        return None;
                    }
                    writer.verify().ok()?;
                    return Some(MediaFile {
                        size,
                        data: writer.buffer.clone(),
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
        match &mut self.binding {
            Binding::TikTok(lease) => {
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
            Binding::TikTokMedia {
                identity,
                proxy_version,
                ..
            } if !self.local_rejection.load(Ordering::Relaxed) => {
                self.dl.service.tt.report_media_outcome(
                    identity,
                    *proxy_version,
                    result.as_ref().err(),
                );
            }
            _ => {}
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
            if failure::recoverable(&last)
                || matches!(last.code, "asset_too_large" | "service_not_configured")
                || !self.op.check_may_retry(&last)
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
                for hop in 0..10 {
                    let https_only = hop > 0;
                    if !net::check_media_url(&url, https_only).await || is_app_host_name(&url) {
                        self.batch.local_rejection.store(true, Ordering::Relaxed);
                        return Err(invalid("Media URL is invalid"));
                    }
                    let res = timeout(
                        wait,
                        transport.send(|c| c.get(url.clone()).headers(h.clone())),
                    )
                    .await??;
                    if !matches!(res.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                        return classify_media_response(res.into(), idle).await;
                    }
                    let loc = net::header(res.headers(), "location");
                    if loc.is_empty() {
                        return Err(Error::network());
                    }
                    url = url.join(loc).map_err(|_| Error::network())?;
                }
                Err(Error::network())
            }
            Binding::Instagram(lease) => lease.open(url, &h, wait).await,
            Binding::Direct => {
                h.insert("user-agent", HeaderValue::from_static(net::BROWSER));
                let mut seen_https = url.scheme() == "https";
                for hop in 0..10 {
                    if url.scheme() == "https" {
                        seen_https = true;
                    }
                    let https_only = hop > 0 && seen_https;
                    if !net::check_media_url(&url, https_only).await {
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
        self.batch.local_rejection.store(false, Ordering::Relaxed);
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
                    self.batch
                        .dl
                        .record_weak_etag(source, response.response.url());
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
