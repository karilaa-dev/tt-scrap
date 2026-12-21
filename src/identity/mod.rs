//! TikTok identities have one owner per schema. Leases are held for the
//! lifetime of the work (including a batch's response bodies). Their Drop
//! releases waiting callers and queues one immutable snapshot for the writer.
mod preparation;
mod store;

use crate::net::Transport;
use crate::{
    Config, Error, Result,
    operation::Operation,
    tiktok::{client::App, detail::Aweme, failure, session::Session},
};
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
pub use preparation::Preparation;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, sync::Arc, time::Duration};
use store::{Checkpoint, Store};
use tokio::{
    sync::Notify,
    task::JoinHandle,
    time::{Instant, timeout},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const SLOTS: usize = 10;

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Health {
    failures: u32,
    cooldown_until: i64,
    last_failure_at: Option<DateTime<Utc>>,
    last_failure_code: Option<String>,
    last_recovery_at: Option<DateTime<Utc>>,
    last_recovery: Option<String>,
}

impl Health {
    fn reset(&mut self) {
        self.failures = 0;
        self.cooldown_until = 0;
    }
    fn failed(&mut self, e: &Error, network: bool) {
        self.failures = self.failures.saturating_add(1);
        let now = Utc::now();
        self.last_failure_at = Some(now);
        self.last_failure_code = Some(e.code.into());
        let base = if network || e.code == "upstream_unavailable" {
            1
        } else {
            5
        };
        let delay = e.cooldown.unwrap_or_else(|| {
            Duration::from_secs((base << ((self.failures - 1).min(8))).min(300))
        });
        self.cooldown_until = self.cooldown_until.max((now + delay).timestamp_millis());
    }
}
struct Proxy {
    id: i64,
    address: String,
    http: Transport,
    media: Transport,
}

impl Proxy {
    fn new(
        id: i64,
        address: String,
        connections: usize,
    ) -> std::result::Result<Self, &'static str> {
        Ok(Self {
            id,
            http: Transport::open_media_single(&address, connections)
                .map_err(|_| "invalid proxy settings")?,
            media: Transport::open_media(&address, connections)
                .map_err(|_| "invalid proxy settings")?,
            address,
        })
    }
}

struct ProxyState {
    health: Health,
    version: u64,
    saved: u64,
    next_registration: Instant,
}

impl ProxyState {
    fn new(health: Health) -> Self {
        Self {
            health,
            version: 0,
            saved: 0,
            next_registration: Instant::now(),
        }
    }
}

struct Slot {
    id: Uuid,
    proxy: usize,
    ordinal: i16,
    app: Arc<App>,
    assignments: i64,
    selected: u64,
    busy: bool,
    registered: bool,
    waiting: usize,
    health: Health,
}

struct Schedule {
    slots: Vec<Slot>,
    proxies: Vec<ProxyState>,
    by_id: HashMap<Uuid, usize>,
    queued: usize,
    sequence: u64,
    connected: bool,
    writable: bool,
    dirty: HashMap<Uuid, Arc<Checkpoint>>,
    preparation: Preparation,
}

type SavedSlot = (Uuid, Session, i64, Health);

impl Schedule {
    fn new(
        cfg: &Config,
        proxies: &[Proxy],
        states: Vec<ProxyState>,
        slots: Vec<Option<SavedSlot>>,
    ) -> std::result::Result<Self, &'static str> {
        let direct = cfg
            .data_only
            .then(|| Transport::open_media("", cfg.connections))
            .transpose()
            .map_err(|_| "cannot create media client")?;
        let slots = slots
            .into_iter()
            .enumerate()
            .map(|(i, row)| {
                let proxy = i / SLOTS;
                let (id, session, assignments, health) =
                    row.unwrap_or_else(|| (Uuid::new_v4(), Session::fresh(), 0, Health::default()));
                let registered = session.registered();
                let app = Arc::new(App::new(
                    session,
                    proxies[proxy].http.clone(),
                    Some(
                        direct
                            .clone()
                            .unwrap_or_else(|| proxies[proxy].media.clone()),
                    ),
                ));
                Slot {
                    id,
                    proxy,
                    ordinal: (i % SLOTS) as i16,
                    app,
                    assignments,
                    health,
                    registered,
                    selected: 0,
                    busy: false,
                    waiting: 0,
                }
            })
            .collect::<Vec<_>>();
        Ok(Self {
            by_id: slots.iter().enumerate().map(|(i, e)| (e.id, i)).collect(),
            slots,
            proxies: states,
            queued: 0,
            sequence: 0,
            connected: true,
            writable: true,
            dirty: HashMap::new(),
            preparation: Preparation::idle(proxies.len()),
        })
    }

    fn select(&self, pinned: Option<usize>) -> Result<Option<usize>> {
        if !self.connected {
            return Err(Error::unavailable(
                "The identity pool is reconnecting to its database.",
            ));
        }
        if !self.writable {
            return Err(Error::unavailable(
                "The identity pool cannot save its state.",
            ));
        }
        let now = Utc::now().timestamp_millis();
        let available = |e: &Slot| {
            e.health.cooldown_until <= now && self.proxies[e.proxy].health.cooldown_until <= now
        };
        let cooling = || {
            Error::new(
                "upstream_rate_limited",
                "All eligible identities are temporarily cooling down.",
                429,
            )
        };
        if let Some(index) = pinned {
            let e = &self.slots[index];
            if !available(e) {
                return Err(cooling());
            }
            return Ok((!e.busy).then_some(index));
        }
        let mut eligible = false;
        let selected = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                if !available(e) {
                    return false;
                }
                eligible = true;
                !e.busy && e.waiting == 0
            })
            .min_by_key(|(_, e)| (e.assignments, e.selected, e.ordinal, e.proxy))
            .map(|(i, _)| i);
        if !eligible {
            return Err(cooling());
        }
        Ok(selected)
    }
}

struct Shared {
    cfg: Arc<Config>,
    schedule: Mutex<Schedule>,
    proxies: Vec<Proxy>,
    changed: Notify,
    persist: Notify,
    stopping: CancellationToken,
    lost: CancellationToken,
    save_stop: CancellationToken,
    prepared: Notify,
}

pub struct Pool {
    shared: Arc<Shared>,
    writer: Mutex<Option<JoinHandle<bool>>>,
    preparation: Mutex<Option<JoinHandle<()>>>,
}

pub enum MediaRoute {
    Proxy(Transport),
    Direct,
}

impl Pool {
    pub async fn open(cfg: Arc<Config>) -> std::result::Result<Arc<Self>, &'static str> {
        let (db, schedule, proxies) = timeout(Duration::from_secs(15), Store::open(&cfg))
            .await
            .map_err(|_| "identity database connection failed")??;
        let pool = Self::from_schedule(cfg, schedule, proxies);
        *pool.writer.lock() = Some(tokio::spawn(db.run(pool.shared.clone())));
        Ok(pool)
    }

    #[cfg(test)]
    pub(crate) fn fixture(cfg: Arc<Config>, origin: &str) -> Arc<Self> {
        let proxies = vec![Proxy::new(1, String::new(), cfg.connections).unwrap()];
        let states = vec![ProxyState::new(Health::default())];
        let schedule = Schedule::new(&cfg, &proxies, states, vec![None; SLOTS]).unwrap();
        let pool = Self::from_schedule(cfg, schedule, proxies);
        pool.set_origin(origin);
        pool
    }

    fn from_schedule(cfg: Arc<Config>, schedule: Schedule, proxies: Vec<Proxy>) -> Arc<Self> {
        let shared = Arc::new(Shared {
            cfg,
            schedule: Mutex::new(schedule),
            proxies,
            changed: Notify::new(),
            persist: Notify::new(),
            stopping: CancellationToken::new(),
            lost: CancellationToken::new(),
            save_stop: CancellationToken::new(),
            prepared: Notify::new(),
        });
        Arc::new(Self {
            shared,
            writer: Mutex::new(None),
            preparation: Mutex::new(None),
        })
    }
    #[cfg(test)]
    pub fn set_origin(&self, origin: &str) {
        for slot in &mut self.shared.schedule.lock().slots {
            Arc::get_mut(&mut slot.app)
                .expect("set test origin before starting workers")
                .set_origins(origin);
        }
    }
    #[cfg(test)]
    pub fn first_id(&self) -> Option<String> {
        self.shared
            .schedule
            .lock()
            .slots
            .first()
            .map(|s| s.id.to_string())
    }
    pub fn clients(&self) -> Vec<Transport> {
        self.shared.proxies.iter().map(|p| p.http.clone()).collect()
    }
    /// Return the configured media transport for a known identity without
    /// acquiring its lease. Returns `None` when the identity is unknown or
    /// unavailable so callers never silently bypass proxy routing.
    pub fn media_transport(&self, id: &str) -> Option<MediaRoute> {
        let uuid = Uuid::parse_str(id).ok()?;
        let s = self.shared.schedule.lock();
        let &index = s.by_id.get(&uuid)?;
        if self.shared.cfg.data_only {
            return Some(MediaRoute::Direct);
        }
        Some(MediaRoute::Proxy(
            self.shared.proxies[s.slots[index].proxy].media.clone(),
        ))
    }

    /// Resolve a TikTok identity's CDN media transport without locking its
    /// exclusive API lease (`busy`), while still enforcing pool readiness and
    /// identity/proxy cooldowns. Also returns the proxy's current health
    /// version for concurrency-safe outcome reporting.
    pub fn media_route(&self, id: &str) -> Result<(MediaRoute, u64)> {
        if !self.ready() {
            return Err(Error::unavailable("The identity pool is unavailable."));
        }
        let uuid = Uuid::parse_str(id)
            .map_err(|_| Error::upstream("The requested identity is unavailable."))?;
        let s = self.shared.schedule.lock();
        if !s.connected {
            return Err(Error::unavailable(
                "The identity pool is reconnecting to its database.",
            ));
        }
        if !s.writable {
            return Err(Error::unavailable(
                "The identity pool cannot save its state.",
            ));
        }
        let &index = s
            .by_id
            .get(&uuid)
            .ok_or_else(|| Error::upstream("The requested identity is unavailable."))?;
        let e = &s.slots[index];
        let proxy = &s.proxies[e.proxy];
        let now = Utc::now().timestamp_millis();
        if e.health.cooldown_until > now || proxy.health.cooldown_until > now {
            return Err(Error::new(
                "upstream_rate_limited",
                "All eligible identities are temporarily cooling down.",
                429,
            ));
        }
        let route = if self.shared.cfg.data_only {
            MediaRoute::Direct
        } else {
            MediaRoute::Proxy(self.shared.proxies[e.proxy].media.clone())
        };
        Ok((route, proxy.version))
    }

    /// Concurrency-safe proxy health update for lease-free TikTok CDN transfers.
    pub fn report_media_outcome(&self, id: &str, proxy_version: u64, error: Option<&Error>) {
        if self.shared.cfg.data_only {
            return;
        }
        let Ok(uuid) = Uuid::parse_str(id) else {
            return;
        };
        let mut s = self.shared.schedule.lock();
        let Some(&index) = s.by_id.get(&uuid) else {
            return;
        };
        let proxy_index = s.slots[index].proxy;
        let proxy = &mut s.proxies[proxy_index];
        match error {
            None => {
                if proxy.version == proxy_version && proxy.health.failures > 0 {
                    proxy.health.reset();
                    proxy.version += 1;
                }
            }
            Some(e) if matches!(e.code, "upstream_network_error" | "upstream_timeout") => {
                proxy.health.failed(e, true);
                proxy.version += 1;
            }
            _ => {}
        }
    }
    pub fn addresses(&self) -> Vec<String> {
        self.shared
            .proxies
            .iter()
            .map(|p| p.address.clone())
            .collect()
    }
    pub fn ready(&self) -> bool {
        !self.shared.stopping.is_cancelled()
    }
    pub async fn lost(&self) {
        self.shared.lost.cancelled().await;
    }

    pub async fn close(&self) -> bool {
        self.shared.stopping.cancel();
        self.shared.changed.notify_waiters();
        let task = self.preparation.lock().take();
        if let Some(job) = task {
            let _ = job.await;
        }
        self.shared.save_stop.cancel();
        let Some(mut writer) = self.writer.lock().take() else {
            return true;
        };
        match timeout(Duration::from_secs(10), &mut writer).await {
            Ok(Ok(saved)) => saved,
            Ok(Err(_)) => false,
            Err(_) => {
                writer.abort();
                let _ = writer.await;
                false
            }
        }
    }

    pub async fn acquire(&self, id: Option<&str>) -> Result<Lease> {
        let shared = &self.shared;
        let pinned = if let Some(id) = id {
            Some(
                Uuid::parse_str(id)
                    .ok()
                    .and_then(|id| shared.schedule.lock().by_id.get(&id).copied())
                    .ok_or_else(|| Error::upstream("The requested identity is unavailable."))?,
            )
        } else {
            None
        };
        let mut wait = Reservation {
            shared,
            pinned,
            active: false,
        };
        loop {
            let changed = shared.changed.notified();
            {
                let mut s = shared.schedule.lock();
                if !self.ready() {
                    return Err(Error::unavailable("The identity pool is unavailable."));
                }
                if let Some(index) = s.select(pinned)? {
                    s.sequence = s.sequence.wrapping_add(1);
                    let sequence = s.sequence;
                    let e = &mut s.slots[index];
                    e.busy = true;
                    if pinned.is_none() {
                        e.assignments = e.assignments.saturating_add(1);
                        e.selected = sequence;
                    }
                    return Ok(Lease {
                        shared: shared.clone(),
                        index,
                        id: e.id,
                        app: e.app.clone(),
                        proxy_version: s.proxies[s.slots[index].proxy].version,
                        outcome: None,
                    });
                }
                if !wait.active {
                    if s.queued >= shared.cfg.max_queue {
                        return Err(Error::new(
                            "service_busy",
                            "The identity request queue is full.",
                            503,
                        ));
                    }
                    s.queued += 1;
                    if let Some(i) = pinned {
                        s.slots[i].waiting += 1;
                    }
                    wait.active = true;
                }
            }
            changed.await;
        }
    }

    pub async fn detail(&self, id: &str, op: &Operation) -> Result<(Aweme, String, String)> {
        let mut lease = self.acquire(None).await?;
        let mut result = lease.app.detail(id, &self.shared.cfg.session_id).await;
        if let Err(e) = &result
            && lease.recover(e, op)
        {
            result = lease.app.detail(id, &self.shared.cfg.session_id).await;
        }
        lease.finish(result.as_ref().err());
        Ok((
            result.map_err(failure::public)?,
            lease.id.to_string(),
            lease.app.session.lock().profile.user_agent(),
        ))
    }

    pub async fn feed(&self, op: &Operation) -> Result<Value> {
        let mut lease = self.acquire(None).await?;
        let mut result = lease.app.feed_page("0", 0).await;
        if let Err(e) = &result
            && lease.recover(e, op)
        {
            result = lease.app.feed_page("0", 0).await;
        }
        lease.finish(result.as_ref().err());
        result.map_err(failure::public)
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shared.stopping.cancel();
        self.shared.save_stop.cancel();
    }
}

struct Reservation<'a> {
    shared: &'a Shared,
    pinned: Option<usize>,
    active: bool,
}
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut s = self.shared.schedule.lock();
            s.queued -= 1;
            if let Some(index) = self.pinned {
                let slot = &mut s.slots[index];
                slot.waiting -= 1;
                if slot.waiting == 0 && !slot.busy {
                    self.shared.changed.notify_waiters();
                }
            }
        }
    }
}

pub struct Lease {
    shared: Arc<Shared>,
    index: usize,
    id: Uuid,
    pub app: Arc<App>,
    proxy_version: u64,
    // None denotes cancellation: persist session mutations without penalizing
    // or resetting the route's health.
    outcome: Option<Result<()>>,
}

impl Lease {
    pub fn finish(&mut self, error: Option<&Error>) {
        self.outcome = Some(error.cloned().map_or(Ok(()), Err));
    }
    pub fn recover(&self, e: &Error, op: &Operation) -> bool {
        if !failure::recoverable(e) || !op.retry_with_error("identity_recovery", Some(e)) {
            return false;
        }
        let recreate = e.code == "identity_rejected";
        if recreate {
            *self.app.session.lock() = Session::fresh();
        } else {
            self.app.session.lock().sdk = None;
        }
        let now = Utc::now();
        let mut s = self.shared.schedule.lock();
        let slot = &mut s.slots[self.index];
        if recreate {
            slot.registered = false;
        }
        slot.health.last_recovery = Some(if recreate { "recreate" } else { "refresh" }.into());
        slot.health.last_recovery_at = Some(now);
        slot.health.last_failure_at = Some(now);
        slot.health.last_failure_code = Some(e.code.into());
        true
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Snapshot the session state outside the scheduler lock, deferring JSON
        // serialization to the background database writer so rapid requests on
        // the same identity coalesce without blocking the hot request path.
        let session = self.app.session.lock().clone();
        let registered = session.registered();
        let mut s = self.shared.schedule.lock();
        let Schedule {
            slots,
            proxies,
            dirty,
            ..
        } = &mut *s;
        let entry = &mut slots[self.index];
        let proxy = &mut proxies[entry.proxy];
        entry.busy = false;
        entry.registered = registered;
        match &self.outcome {
            Some(Ok(())) => {
                entry.health.reset();
                if proxy.version == self.proxy_version && proxy.health.failures > 0 {
                    proxy.health.reset();
                    proxy.version += 1;
                }
            }
            Some(Err(e)) if matches!(e.code, "upstream_network_error" | "upstream_timeout") => {
                proxy.health.failed(e, true);
                proxy.version += 1;
            }
            Some(Err(e))
                if matches!(
                    e.code,
                    "upstream_rate_limited"
                        | "upstream_unavailable"
                        | "upstream_invalid_response"
                        | "upstream_blocked"
                        | "upstream_rejected"
                        | "identity_rejected"
                        | "signature_rejected"
                ) =>
            {
                entry.health.failed(e, false)
            }
            _ => {}
        }
        dirty.insert(
            entry.id,
            Arc::new(Checkpoint {
                id: entry.id,
                proxy_id: self.shared.proxies[entry.proxy].id,
                ordinal: entry.ordinal,
                session,
                assignments: entry.assignments,
                health: entry.health.clone(),
                finished: Utc::now(),
            }),
        );
        drop(s);
        self.shared.changed.notify_waiters();
        self.shared.persist.notify_one();
    }
}

#[cfg(test)]
mod tests;
