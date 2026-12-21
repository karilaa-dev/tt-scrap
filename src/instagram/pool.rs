use super::{
    accounts, device,
    health::{Availability, Refresh},
    login::{self, Endpoints},
    store::{self, Store, Stored},
};
use crate::{
    Config, Error, Result,
    net::{self, MediaResponse},
};
use chrono::Utc;
use parking_lot::Mutex;
use reqwest::{
    Url,
    header::{ACCEPT, ACCEPT_ENCODING, HeaderMap, IF_RANGE, RANGE},
};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Mutex as AsyncMutex, Notify, Semaphore};

pub(super) struct Live {
    pub row: Stored,
    pub dirty: bool,
}

pub(super) struct Account {
    pub id: String,
    pub live: Mutex<Live>,
    pub private: net::Transport,
    media: net::Transport,
    pub refresh: Arc<AsyncMutex<Refresh>>,
}

// Pause admission before waiting for the outstanding metadata leases. Media
// has an independent quota and can keep using already signed URLs.
enum Metadata {
    Open(usize),
    Draining(usize),
}

impl Metadata {
    fn count(&self) -> usize {
        match *self {
            Self::Open(n) | Self::Draining(n) => n,
        }
    }

    fn release(&mut self) {
        match self {
            Self::Open(n) | Self::Draining(n) => *n -= 1,
        }
    }
}

struct Slot {
    account: Arc<Account>,
    metadata: Metadata,
    downloads: usize,
}

#[derive(Default)]
struct Registry {
    slots: Vec<Slot>,
    by_id: HashMap<String, usize>,
    next: usize,
    closed: bool,
}

pub struct Pool {
    pub(super) cfg: Arc<Config>,
    pub store: Arc<Store>,
    pub(super) endpoints: Endpoints,
    pub(super) routes: Vec<String>,
    pub(super) importing: Arc<AsyncMutex<()>>,
    registry: Mutex<Registry>,
    changed: Notify,
    waiting: Semaphore,
}

#[derive(Serialize)]
pub struct Status {
    pub id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    username: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    egress_ip: String,
    pub state: &'static str,
    device_profile: String,
}

impl Pool {
    pub async fn open(cfg: Arc<Config>, routes: Vec<String>) -> Result<Arc<Self>> {
        Self::connect(cfg, routes, Endpoints::default()).await
    }
    pub(super) async fn connect(
        cfg: Arc<Config>,
        routes: Vec<String>,
        endpoints: Endpoints,
    ) -> Result<Arc<Self>> {
        let seeds = accounts::load(&cfg).map_err(Error::unavailable)?;
        let store = Store::open(&cfg, &seeds).await?;
        let pool = Self::new(cfg, routes, endpoints, store);
        for row in pool.store.load().await? {
            pool.add(row)?;
        }
        Ok(pool)
    }

    #[cfg(test)]
    pub(crate) async fn fixture(cfg: Arc<Config>, origin: &str) -> Arc<Self> {
        let seeds = accounts::load(&cfg).unwrap();
        let pool = Self::new(
            cfg,
            vec![String::new()],
            Endpoints::fixture(origin),
            Store::fixture().await,
        );
        for seed in seeds {
            pool.add(Stored {
                id: seed.id,
                auth: seed.authorization,
                proxy: seed.proxy_url.unwrap_or_default(),
                device: seed.device,
                state: seed.session_state.unwrap_or_default(),
                ..Default::default()
            })
            .unwrap();
        }
        pool
    }

    fn new(
        cfg: Arc<Config>,
        routes: Vec<String>,
        endpoints: Endpoints,
        store: Arc<Store>,
    ) -> Arc<Self> {
        Arc::new(Self {
            waiting: Semaphore::new(cfg.max_queue),
            cfg,
            store,
            endpoints,
            routes,
            importing: Arc::default(),
            registry: Mutex::default(),
            changed: Notify::new(),
        })
    }
    pub(super) fn add(&self, row: Stored) -> Result<Arc<Account>> {
        if let Some(a) = self.find(&row.id) {
            return Ok(a);
        }
        let (_, proxy) = net::endpoint(&row.proxy)
            .map_err(|_| Error::unavailable("Invalid Instagram account proxy configuration"))?;
        let account = Arc::new(Account {
            id: row.id.clone(),
            private: login::private_client(&proxy, self.cfg.connections, self.cfg.ig_timeout)?,
            media: net::Transport::open_media(&proxy, self.cfg.connections)?,
            live: Mutex::new(Live { row, dirty: false }),
            refresh: Arc::default(),
        });
        let mut r = self.registry.lock();
        let index = r.slots.len();
        if r.closed {
            return Err(closed());
        }
        if let Some(&i) = r.by_id.get(&account.id) {
            return Ok(r.slots[i].account.clone());
        }
        r.by_id.insert(account.id.clone(), index);
        r.slots.push(Slot {
            account: account.clone(),
            metadata: Metadata::Open(0),
            downloads: 0,
        });
        self.changed.notify_waiters();
        Ok(account)
    }
    pub(super) fn find(&self, id: &str) -> Option<Arc<Account>> {
        let r = self.registry.lock();
        r.by_id.get(id).map(|&i| r.slots[i].account.clone())
    }
    /// Return an active, non-cooled-down account's CDN media transport without
    /// acquiring a slot lease.
    pub fn media_transport(&self, id: &str) -> Option<net::Transport> {
        let account = {
            let r = self.registry.lock();
            if r.closed {
                return None;
            }
            r.by_id.get(id).map(|&i| r.slots[i].account.clone())
        }?;
        let live = account.live.lock();
        if live.row.availability(Utc::now()) != Availability::Ready {
            return None;
        }
        Some(account.media.clone())
    }
    pub fn ready(&self) -> bool {
        let r = self.registry.lock();
        !r.closed && !self.store.dirty() && r.slots.iter().any(|s| !s.account.live.lock().row.dead)
    }
    pub fn count(&self) -> usize {
        self.registry.lock().slots.len()
    }
    pub fn status(&self) -> Vec<Status> {
        let r = self.registry.lock();
        let mut active = 0;
        r.slots
            .iter()
            .map(|s| {
                let live = s.account.live.lock();
                let a = &live.row;
                let state = if a.dead {
                    "dead"
                } else if self.cfg.active_accounts == 0 || active < self.cfg.active_accounts {
                    active += 1;
                    "active"
                } else {
                    "reserve"
                };
                Status {
                    id: a.id.clone(),
                    username: a.username.clone(),
                    egress_ip: a.ip.clone(),
                    state,
                    device_profile: a
                        .device
                        .as_ref()
                        .map(|d| d.profile_id.as_str())
                        .unwrap_or(device::DEFAULT)
                        .into(),
                }
            })
            .collect()
    }
    pub async fn close(&self) -> Result<()> {
        self.registry.lock().closed = true;
        self.changed.notify_waiters();
        self.store.close().await
    }

    // Slots are append-only. A signed media route can still be leased after
    // the associated metadata session has expired or entered cooldown.
    fn choose(
        &self,
        r: &mut Registry,
        pinned: Option<&str>,
        avoid: &HashSet<String>,
    ) -> Result<Option<usize>> {
        if r.closed {
            return Err(closed());
        }
        if let Some(id) = pinned {
            let index = *r.by_id.get(id).ok_or_else(Error::missing_asset)?;
            return Ok((r.slots[index].downloads < self.cfg.account_downloads).then_some(index));
        }
        if self.store.dirty() {
            return Err(store::unavailable());
        }
        if r.slots.is_empty() {
            return Err(Error::unavailable("Instagram accounts are not configured"));
        }
        let mut end = r.slots.len();
        if self.cfg.active_accounts != 0 {
            let mut remaining = self.cfg.active_accounts;
            for (i, slot) in r.slots.iter().enumerate() {
                if !slot.account.live.lock().row.dead {
                    remaining -= 1;
                    if remaining == 0 {
                        end = i + 1;
                        break;
                    }
                }
            }
        }
        let now = Utc::now();
        let mut best = None;
        let mut available = false;
        let mut load = (usize::MAX, usize::MAX);
        for n in 0..end {
            let index = (r.next + n) % end;
            let slot = &r.slots[index];
            let a = &slot.account;
            let live = a.live.lock();
            if live.row.availability(now) != Availability::Ready || avoid.contains(&a.id) {
                continue;
            }
            available = true;
            let Metadata::Open(busy) = slot.metadata else {
                continue;
            };
            if busy >= self.cfg.account_concurrency {
                continue;
            }
            if (busy, slot.downloads) < load {
                load = (busy, slot.downloads);
                best = Some(index);
                if load == (0, 0) {
                    break;
                }
            }
        }
        if !available {
            return Err(Error::new(
                "upstream_rate_limited",
                "No Instagram account is currently available; refresh challenged sessions or retry after cooldown",
                503,
            ));
        }
        if let Some(i) = best {
            r.next = (i + 1) % r.slots.len();
        }
        Ok(best)
    }
    pub(super) async fn acquire(
        self: &Arc<Self>,
        pinned: Option<&str>,
        avoid: &HashSet<String>,
    ) -> Result<Lease> {
        let mut queue = None;
        loop {
            let changed = self.changed.notified();
            {
                let mut r = self.registry.lock();
                if let Some(index) = self.choose(&mut r, pinned, avoid)? {
                    let slot = &mut r.slots[index];
                    let use_for = if pinned.is_some() {
                        slot.downloads += 1;
                        Use::Media
                    } else {
                        let Metadata::Open(busy) = &mut slot.metadata else {
                            unreachable!("only open slots are selected")
                        };
                        *busy += 1;
                        Use::Metadata
                    };
                    return Ok(Lease {
                        pool: self.clone(),
                        index,
                        account: slot.account.clone(),
                        use_for,
                    });
                }
            }
            if queue.is_none() {
                queue = Some(self.waiting.try_acquire().map_err(|_| {
                    Error::new("service_busy", "The Instagram account queue is full", 503)
                })?);
            }
            changed.await;
        }
    }
    pub async fn media(self: &Arc<Self>, id: &str) -> Result<Lease> {
        self.acquire(Some(id), &HashSet::new()).await
    }
    pub(super) async fn pause(self: &Arc<Self>, account: Arc<Account>) -> Result<Lease> {
        let lease = {
            let mut r = self.registry.lock();
            let index = r.by_id[&account.id];
            let slot = &mut r.slots[index];
            let Metadata::Open(busy) = slot.metadata else {
                return Err(Error::new(
                    "import_busy",
                    "An Instagram account import is already running",
                    409,
                ));
            };
            slot.metadata = Metadata::Draining(busy);
            Lease {
                pool: self.clone(),
                index,
                account,
                use_for: Use::Update,
            }
        };
        loop {
            let changed = self.changed.notified();
            {
                let r = self.registry.lock();
                if r.closed {
                    return Err(closed());
                }
                if r.slots[lease.index].metadata.count() == 0 {
                    break;
                }
            }
            changed.await;
        }
        self.store.flush().await?;
        Ok(lease)
    }
}

fn closed() -> Error {
    Error::unavailable("Instagram account pool is closed")
}

enum Use {
    Metadata,
    Media,
    Update,
}

pub struct Lease {
    pool: Arc<Pool>,
    index: usize,
    pub(super) account: Arc<Account>,
    use_for: Use,
}
impl Drop for Lease {
    fn drop(&mut self) {
        let mut r = self.pool.registry.lock();
        let slot = &mut r.slots[self.index];
        match self.use_for {
            Use::Media => slot.downloads -= 1,
            Use::Metadata => slot.metadata.release(),
            Use::Update => slot.metadata = Metadata::Open(slot.metadata.count()),
        }
        self.pool.changed.notify_waiters();
    }
}
impl Lease {
    pub async fn open(
        &self,
        url: Url,
        headers: &HeaderMap,
        wait: Duration,
    ) -> Result<MediaResponse> {
        if !matches!(self.use_for, Use::Media) {
            return Err(Error::missing_asset());
        }
        let ua = device::user_agent(self.account.live.lock().row.device.as_ref());
        // Rebuild from a small allow-list, including after each redirect.
        let mut clean = HeaderMap::new();
        for k in [RANGE, IF_RANGE, ACCEPT, ACCEPT_ENCODING] {
            if let Some(v) = headers.get(&k) {
                clean.insert(k, v.clone());
            }
        }
        clean.insert("user-agent", ua.parse().unwrap());
        crate::media::redirects::Policy::Instagram
            .fetch(&self.account.media, url, &clean, wait, 10)
            .await
    }
}
