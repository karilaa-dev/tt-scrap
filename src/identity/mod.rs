//! TikTok identities have one owner per schema. Leases are held for the
//! lifetime of the work (including a batch's response bodies). Their Drop
//! releases waiting callers and queues one immutable snapshot for the writer.
mod lease;
mod preparation;
mod store;

use crate::net::Transport;
use crate::{
    Config, Error, Result,
    operation::Operation,
    tiktok::{client::App, detail::Aweme, failure, session::Session},
};
use chrono::{DateTime, Utc};
pub use lease::Lease;
use lease::Outcome;
use parking_lot::Mutex;
pub use preparation::Preparation;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, sync::Arc, time::Duration};
use store::{Access, Checkpoint, Store};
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
    fn failed(&mut self, e: &Error) {
        self.failures = self.failures.saturating_add(1);
        let now = Utc::now();
        self.last_failure_at = Some(now);
        self.last_failure_code = Some(e.code.into());
        let base = if matches!(
            e.code,
            "upstream_network_error" | "upstream_timeout" | "upstream_unavailable"
        ) {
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

    // A success only clears failures that predate its lease. A late success
    // cannot erase a more recent network failure from another CDN transfer.
    fn report(&mut self, version: u64, outcome: &Outcome) -> bool {
        match outcome {
            Outcome::Success if self.version == version && self.health.failures > 0 => {
                self.health.reset()
            }
            Outcome::ProxyFailure(error) => self.health.failed(error),
            _ => return false,
        }
        self.version += 1;
        true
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

enum Availability {
    Cooling,
    Leased,
    Reserved,
    Free,
}

fn cooling() -> Error {
    Error::new(
        "upstream_rate_limited",
        "All eligible identities are temporarily cooling down.",
        429,
    )
}

struct Schedule {
    slots: Vec<Slot>,
    proxies: Vec<ProxyState>,
    by_id: HashMap<Uuid, usize>,
    queued: usize,
    sequence: u64,
    access: Access,
    dirty: HashMap<Uuid, Arc<Checkpoint>>,
    preparation: preparation::Phase,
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
            access: Access::Ready,
            dirty: HashMap::new(),
            preparation: preparation::Phase::Idle,
        })
    }

    fn cooldown_until(&self, slot: &Slot) -> i64 {
        slot.health
            .cooldown_until
            .max(self.proxies[slot.proxy].health.cooldown_until)
    }

    fn availability(&self, slot: &Slot, now: i64) -> Availability {
        if self.cooldown_until(slot) > now {
            Availability::Cooling
        } else if slot.busy {
            Availability::Leased
        } else if slot.waiting > 0 {
            Availability::Reserved
        } else {
            Availability::Free
        }
    }

    fn select(&self, pinned: Option<usize>) -> Result<Option<usize>> {
        self.access.require_ready()?;
        let now = Utc::now().timestamp_millis();
        if let Some(index) = pinned {
            return match self.availability(&self.slots[index], now) {
                Availability::Cooling => Err(cooling()),
                Availability::Leased => Ok(None),
                Availability::Reserved | Availability::Free => Ok(Some(index)),
            };
        }
        let mut waiting = false;
        let selected = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| match self.availability(slot, now) {
                Availability::Cooling => false,
                Availability::Leased | Availability::Reserved => {
                    waiting = true;
                    false
                }
                Availability::Free => true,
            })
            .min_by_key(|(_, e)| (e.assignments, e.selected, e.ordinal, e.proxy))
            .map(|(i, _)| i);
        if selected.is_none() && !waiting {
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

impl MediaRoute {
    pub(crate) fn transport(self, direct: &Transport) -> Transport {
        match self {
            Self::Proxy(media) => media,
            Self::Direct => direct.clone(),
        }
    }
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
        let pool = Self::fixture_proxies(cfg, &[""]);
        pool.set_origin(origin);
        pool
    }

    #[cfg(test)]
    pub(crate) fn fixture_proxies(cfg: Arc<Config>, addresses: &[&str]) -> Arc<Self> {
        let mut proxies = Vec::new();
        let mut states = Vec::new();
        for (i, &address) in addresses.iter().enumerate() {
            let mut proxy = Proxy::new(i as i64 + 1, address.into(), cfg.connections).unwrap();
            if !address.is_empty() {
                proxy.http.mock_loopback_proxy();
                proxy.media.mock_loopback_proxy();
            }
            proxies.push(proxy);
            states.push(ProxyState::new(Health::default()));
        }
        let slots = vec![None; SLOTS * proxies.len()];
        let schedule = Schedule::new(&cfg, &proxies, states, slots).unwrap();
        Self::from_schedule(cfg, schedule, proxies)
    }

    #[cfg(test)]
    pub(crate) fn cool_proxy(&self, index: usize, delay: Duration) {
        self.shared.schedule.lock().proxies[index]
            .health
            .cooldown_until = (Utc::now() + delay).timestamp_millis();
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
    pub(crate) fn proxy_count(&self) -> usize {
        self.shared.proxies.len()
    }

    /// Other platforms can use a saved route without borrowing a TikTok
    /// device, its session or its assignment counter. Route indices are
    /// stable for the lifetime of the pool and the in-memory asset cache.
    pub(crate) fn shared_proxy(&self, index: usize) -> Result<&Transport> {
        Ok(&self.shared_route(index, true)?.http)
    }

    pub(crate) fn shared_media_route(&self, index: usize) -> Result<MediaRoute> {
        // Direct CDN requests still require a live pool, but don't use the
        // metadata proxy and shouldn't inherit its network cooldown.
        let direct = self.shared.cfg.data_only;
        let proxy = self.shared_route(index, !direct)?;
        Ok(if direct {
            MediaRoute::Direct
        } else {
            MediaRoute::Proxy(proxy.media.clone())
        })
    }

    fn shared_route(&self, index: usize, via_proxy: bool) -> Result<&Proxy> {
        let proxy = self
            .shared
            .proxies
            .get(index)
            .filter(|_| self.ready())
            .ok_or_else(|| Error::unavailable("The proxy route is unavailable."))?;
        let schedule = self.shared.schedule.lock();
        schedule.access.require_ready()?;
        if via_proxy
            && schedule.proxies[index].health.cooldown_until > Utc::now().timestamp_millis()
        {
            return Err(Error::new(
                "upstream_rate_limited",
                "The proxy is cooling down.",
                429,
            ));
        }
        Ok(proxy)
    }
    /// Return the configured media transport for a known identity without
    /// acquiring its lease. Returns `None` when the identity is unknown or
    /// unavailable so callers never silently bypass proxy routing.
    pub fn media_transport(&self, id: &str) -> Option<MediaRoute> {
        self.media_route(id).ok().map(|(route, _)| route)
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
        s.access.require_ready()?;
        let &index = s
            .by_id
            .get(&uuid)
            .ok_or_else(|| Error::upstream("The requested identity is unavailable."))?;
        let e = &s.slots[index];
        let proxy = &s.proxies[e.proxy];
        let now = Utc::now().timestamp_millis();
        if matches!(s.availability(e, now), Availability::Cooling) {
            return Err(cooling());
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
        if s.proxies[proxy_index].report(proxy_version, &Outcome::finished(error)) {
            drop(s);
            self.shared.persist.notify_one();
            self.shared.changed.notify_waiters();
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

#[cfg(test)]
mod tests;
