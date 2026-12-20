//! Bounded caches with independent recency and expiry order, plus request
//! coalescing. No task is spawned for a lookup: dropping the leader releases
//! its slot and a waiting caller can take over with its own remaining budget.
use std::{
    collections::{BTreeSet, HashMap},
    num::NonZeroUsize,
    sync::Arc,
    time::Duration,
};

use lru::LruCache;
use parking_lot::Mutex;
use tokio::{
    sync::{Semaphore, SemaphorePermit, watch},
    time::Instant,
};

use crate::{Error, Result};

pub struct Gate {
    slots: Semaphore,
    queue: Semaphore,
}

impl Gate {
    pub fn new(slots: usize, waiting: usize) -> Self {
        Self {
            slots: Semaphore::new(slots),
            queue: Semaphore::new(waiting),
        }
    }
    pub fn try_acquire(&self) -> Option<SemaphorePermit<'_>> {
        self.slots.try_acquire().ok()
    }
    pub async fn acquire(&self) -> Result<SemaphorePermit<'_>> {
        if let Some(permit) = self.try_acquire() {
            return Ok(permit);
        }
        let _waiting = self.queue.try_acquire().map_err(|_| Error::busy())?;
        self.slots.acquire().await.map_err(|_| Error::busy())
    }
}

pub struct Cache<T> {
    inner: Mutex<Entries<T>>,
}

struct Entries<T> {
    items: LruCache<Arc<str>, (Instant, Arc<T>)>,
    expiries: BTreeSet<(Instant, Arc<str>)>,
}

impl<T> Cache<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(Entries {
                items: LruCache::new(NonZeroUsize::new(capacity).unwrap_or(NonZeroUsize::MIN)),
                expiries: BTreeSet::new(),
            }),
        }
    }

    pub fn get(&self, key: &str) -> Option<Arc<T>> {
        let mut inner = self.inner.lock();
        let (expires, value) = inner.items.get(key)?;
        if *expires > Instant::now() {
            return Some(value.clone());
        }
        if let Some((key, (expires, _))) = inner.items.pop_entry(key) {
            inner.expiries.remove(&(expires, key));
        }
        None
    }

    pub fn insert(&self, key: &str, value: Arc<T>, until: Instant) {
        let mut inner = self.inner.lock();
        let now = Instant::now();
        while inner
            .expiries
            .first()
            .is_some_and(|(expiry, _)| *expiry <= now)
        {
            let (_, key) = inner.expiries.pop_first().unwrap();
            inner.items.pop(key.as_ref());
        }
        if until <= now {
            if let Some((key, (expires, _))) = inner.items.pop_entry(key) {
                inner.expiries.remove(&(expires, key));
            }
            return;
        }
        let key: Arc<str> = key.into();
        if let Some((old, (expires, _))) = inner.items.push(key.clone(), (until, value)) {
            inner.expiries.remove(&(expires, old));
        }
        inner.expiries.insert((until, key));
    }
}

type Pending<T> = Mutex<HashMap<String, watch::Sender<Option<Result<Arc<T>>>>>>;

pub struct Memo<T> {
    pub cache: Cache<T>,
    pending: Pending<T>,
    max: usize,
    ttl: Duration,
}

struct Leader<'a, T> {
    key: &'a str,
    pending: &'a Pending<T>,
}

impl<T> Drop for Leader<'_, T> {
    fn drop(&mut self) {
        // Closing the sender wakes waiters even on timeout, panic or disconnect.
        self.pending.lock().remove(self.key);
    }
}

impl<T> Memo<T> {
    pub fn new(total: usize, ttl: Duration) -> Self {
        Self {
            cache: Cache::new(total / 12),
            pending: Mutex::default(),
            max: total,
            ttl,
        }
    }

    pub async fn lookup<F>(
        &self,
        key: &str,
        refresh: bool,
        fetch: impl FnOnce() -> F,
    ) -> Result<Arc<T>>
    where
        F: Future<Output = Result<(Arc<T>, Instant)>>,
    {
        // A hot lookup needs only the LRU lock. Recheck misses under the
        // flight lock in case another leader just published its result.
        if !refresh && let Some(hit) = self.cache.get(key) {
            return Ok(hit);
        }
        loop {
            let rx = {
                let mut flights = self.pending.lock();
                if !refresh && let Some(hit) = self.cache.get(key) {
                    return Ok(hit);
                }
                if let Some(active) = flights.get(key) {
                    Some(active.subscribe())
                } else {
                    if flights.len() >= self.max {
                        return Err(Error::new(
                            "service_busy",
                            "The metadata request queue is full",
                            503,
                        ));
                    }
                    flights.insert(key.to_owned(), watch::channel(None).0);
                    None
                }
            };
            let Some(mut rx) = rx else {
                break;
            };
            // A refresh may have completed between subscription and polling.
            if let Ok(value) = rx.wait_for(Option::is_some).await {
                return value.as_ref().unwrap().clone();
            }
        }
        let _leader = Leader {
            key,
            pending: &self.pending,
        };
        // Only the elected leader allocates the upstream future. A cached
        // lookup or a coalesced waiter carries just the captured references.
        let result = Box::pin(fetch()).await.map(|(value, expiry)| {
            self.cache
                .insert(key, value.clone(), expiry.min(Instant::now() + self.ttl));
            value
        });
        if let Some(tx) = self.pending.lock().get(key) {
            tx.send_replace(Some(result.clone()));
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::advance;

    #[tokio::test(start_paused = true)]
    async fn ttl_is_independent_of_access_and_updates() {
        let c = Cache::new(2);
        let now = Instant::now();
        let put = |k, n| c.insert(k, Arc::new(n), now + Duration::from_secs(n));
        put("a", 1);
        put("b", 8);
        put("b", 10);
        assert_eq!(*c.get("a").unwrap(), 1);
        advance(Duration::from_secs(2)).await;
        put("c", 20);
        assert!(c.get("a").is_none());
        assert_eq!(*c.get("b").unwrap(), 10);
        put("d", 21);
        assert!(c.get("c").is_none());
        assert_eq!(c.inner.lock().expiries.len(), 2);
    }

    #[tokio::test]
    async fn coalesces_refresh_and_releases_canceled_leaders() {
        let memo = Memo::new(100, Duration::from_secs(60));
        let load = || async {
            tokio::task::yield_now().await;
            Ok((Arc::new(42), Instant::now() + Duration::from_secs(2)))
        };
        let (a, b) = tokio::join!(
            memo.lookup("k", true, load),
            memo.lookup("k", true, || async { panic!("duplicate request") })
        );
        assert!(Arc::ptr_eq(&a.unwrap(), &b.unwrap()));
        {
            let mut future = Box::pin(memo.lookup("x", false, std::future::pending));
            assert!(futures_util::poll!(&mut future).is_pending());
        }
        assert!(memo.pending.lock().is_empty());
        assert_eq!(
            memo.lookup("x", false, || async { Err(Error::timeout()) })
                .await
                .unwrap_err()
                .status,
            504
        );
    }

    #[tokio::test]
    async fn bounded_admission_is_cancellation_safe() {
        let g = Gate::new(1, 1);
        let active = g.acquire().await.unwrap();
        let mut wait = Box::pin(g.acquire());
        assert!(futures_util::poll!(&mut wait).is_pending());
        assert_eq!(g.acquire().await.unwrap_err().code, "service_busy");
        drop(wait);
        drop(active);
        assert!(g.try_acquire().is_some());
    }

    #[tokio::test]
    async fn a_canceled_leader_hands_all_waiters_to_one_replacement() {
        use futures_util::{future::join_all, poll};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let memo = Memo::new(512, Duration::from_secs(60));
        let mut leader = Box::pin(memo.lookup("shared", false, std::future::pending));
        assert!(poll!(&mut leader).is_pending());
        let calls = AtomicUsize::new(0);
        let waiters = (0..128).map(|_| {
            memo.lookup("shared", false, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                Ok((Arc::new(42), Instant::now() + Duration::from_secs(60)))
            })
        });
        let mut group = Box::pin(join_all(waiters));
        assert!(poll!(&mut group).is_pending());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        drop(leader);
        let results = tokio::time::timeout(Duration::from_secs(2), group)
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let cached = memo
            .lookup("shared", false, || async { panic!("cached result lost") })
            .await
            .unwrap();
        for result in results {
            assert!(Arc::ptr_eq(&cached, &result.unwrap()));
        }
    }
}
