//! Bounded caches with independent recency and expiry order, plus request
//! coalescing. Uses a contiguous slab with intrusive LRU links and an O(1)
//! monotonic expiry list that upgrades to a 4-ary indexed min-heap only if
//! out-of-order expiries arrive. No task is spawned for a lookup: dropping the
//! leader releases its slot and a waiting caller can take over with its own
//! remaining budget.
mod expiry;
use expiry::Expiry;

use std::{
    borrow::Borrow,
    collections::HashMap,
    hash::{BuildHasher, Hash, Hasher, RandomState},
    sync::Arc,
    time::Duration,
};

use parking_lot::Mutex;
use rand::RngCore;
use tokio::{
    sync::{Semaphore, SemaphorePermit, watch},
    time::Instant,
};
use uuid::Uuid;

use crate::{Error, Result};

// Half the entry budget is shared by five memo tables (three platforms,
// TikTok resolution and music) and three extraction-ID tables. Assets get
// the remaining half, including the remainder from integer division.
const RESPONSE_CACHES: usize = 8;

pub(crate) fn response_capacity(total: usize) -> usize {
    total / (2 * RESPONSE_CACHES)
}

pub(crate) fn asset_capacity(total: usize) -> usize {
    // A full TikTok slideshow can register one still and one motion clip per
    // slide plus the music track and cover before its first liveness check.
    let full_post = 2 * crate::model::MAX_POST_MEDIA + 2;
    (total - RESPONSE_CACHES * response_capacity(total)).max(full_post)
}

/// Fast CSPRNG-backed RFC-4122 v4 UUID using thread-local ChaCha12 instead of
/// issuing a kernel `getrandom` syscall on every identifier.
#[inline]
pub(crate) fn fast_uuid() -> Uuid {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}

/// Fast non-cryptographic hasher for server-generated CSPRNG UUID keys.
/// Random v4 UUIDs already contain 122 bits of uniform entropy, so mixing the
/// two 64-bit halves avoids SipHash overhead on every asset/extraction lookup.
#[derive(Clone, Default)]
pub struct UuidBuildHasher;

#[derive(Default)]
pub struct UuidHasher(u64);

impl Hasher for UuidHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() == 16 {
            let a = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
            let b = u64::from_ne_bytes(bytes[8..16].try_into().unwrap());
            self.0 = a.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ b;
        } else {
            let mut h = self.0;
            for &b in bytes {
                h = h.wrapping_mul(0x100_0000_01b3) ^ u64::from(b);
            }
            self.0 = h;
        }
    }
}

impl BuildHasher for UuidBuildHasher {
    type Hasher = UuidHasher;
    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        UuidHasher::default()
    }
}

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

const NONE: u32 = u32::MAX;

struct Slot<T, K> {
    key: K,
    value: Arc<T>,
    expires: Instant,
    prev: u32,
    next: u32,
    // Expiry index metadata: used as doubly-linked list pointers in monotonic
    // mode, or `exp_prev = heap_pos` once upgraded to the 4-ary min-heap.
    exp_prev: u32,
    exp_next: u32,
}

pub struct Cache<T, K = Arc<str>, S = RandomState> {
    inner: Mutex<Entries<T, K, S>>,
}

struct Entries<T, K, S> {
    cap: usize,
    slots: Vec<Option<Slot<T, K>>>,
    free: Vec<u32>,
    index: HashMap<K, u32, S>,
    // Intrusive doubly-linked LRU: head = most recent, tail = least recent.
    head: u32,
    tail: u32,
    expiry: Expiry,
}

impl<T, K: Eq + Hash + Clone, S: BuildHasher> Entries<T, K, S> {
    fn with_hasher(capacity: usize, hasher: S) -> Self {
        let cap = capacity.max(1);
        let prealloc = cap.min(1024);
        Self {
            cap,
            slots: Vec::with_capacity(prealloc),
            free: Vec::new(),
            index: HashMap::with_capacity_and_hasher(prealloc, hasher),
            head: NONE,
            tail: NONE,
            expiry: Expiry::new(),
        }
    }

    #[cfg(test)]
    fn expiry_count(&self) -> usize {
        match &self.expiry {
            Expiry::Ordered { .. } => self.index.len(),
            Expiry::Heap(heap) => heap.len(),
        }
    }

    #[inline]
    fn slot(&self, idx: u32) -> &Slot<T, K> {
        self.slots[idx as usize].as_ref().expect("occupied slot")
    }

    #[inline]
    fn slot_mut(&mut self, idx: u32) -> &mut Slot<T, K> {
        self.slots[idx as usize].as_mut().expect("occupied slot")
    }

    #[inline]
    fn lru_detach(&mut self, idx: u32) {
        let (prev, next) = {
            let s = self.slot(idx);
            (s.prev, s.next)
        };
        if prev != NONE {
            self.slot_mut(prev).next = next;
        } else {
            self.head = next;
        }
        if next != NONE {
            self.slot_mut(next).prev = prev;
        } else {
            self.tail = prev;
        }
        let s = self.slot_mut(idx);
        s.prev = NONE;
        s.next = NONE;
    }

    #[inline]
    fn lru_push_front(&mut self, idx: u32) {
        let old_head = self.head;
        {
            let s = self.slot_mut(idx);
            s.prev = NONE;
            s.next = old_head;
        }
        if old_head != NONE {
            self.slot_mut(old_head).prev = idx;
        } else {
            self.tail = idx;
        }
        self.head = idx;
    }

    #[inline]
    fn lru_touch(&mut self, idx: u32) {
        if self.head == idx {
            return;
        }
        self.lru_detach(idx);
        self.lru_push_front(idx);
    }

    fn remove_slot(&mut self, idx: u32) {
        self.lru_detach(idx);
        self.expiry.remove(&mut self.slots, idx);
        let removed = self.slots[idx as usize].take().expect("occupied slot");
        self.index.remove(&removed.key);
        self.free.push(idx);
    }

    #[inline]
    fn purge_expired(&mut self, now: Instant) {
        while let Some((expires, idx)) = self.expiry.first(&self.slots) {
            if expires > now {
                break;
            }
            self.remove_slot(idx);
        }
    }

    fn touch<Q>(&mut self, key: &Q, now: Instant) -> Option<u32>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = *self.index.get(key)?;
        if self.slot(idx).expires <= now {
            self.remove_slot(idx);
            return None;
        }
        self.lru_touch(idx);
        Some(idx)
    }

    // Borrow a key for updates and allocate its owned form only on insertion.
    fn insert_at<Q>(
        &mut self,
        key: impl Borrow<Q> + Into<K>,
        value: Arc<T>,
        until: Instant,
        now: Instant,
    ) where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.purge_expired(now);
        if until <= now {
            if let Some(&idx) = self.index.get(key.borrow()) {
                self.remove_slot(idx);
            }
            return;
        }
        if let Some(&idx) = self.index.get(key.borrow()) {
            let old_exp = {
                let s = self.slot_mut(idx);
                let old = s.expires;
                s.value = value;
                s.expires = until;
                old
            };
            self.expiry
                .update(&mut self.slots, idx, old_exp, self.index.len());
            self.lru_touch(idx);
            return;
        }
        let key = key.into();
        if self.index.len() >= self.cap {
            let victim = self.tail;
            debug_assert!(victim != NONE);
            self.lru_detach(victim);
            self.expiry.remove(&mut self.slots, victim);
            let old = self.slots[victim as usize].as_mut().expect("occupied slot");
            self.index.remove::<K>(&old.key);
            old.key = key.clone();
            old.value = value;
            old.expires = until;
            old.prev = NONE;
            old.next = NONE;
            old.exp_prev = NONE;
            old.exp_next = NONE;
            self.index.insert(key, victim);
            self.lru_push_front(victim);
            self.expiry
                .insert(&mut self.slots, victim, self.index.len());
            return;
        }
        let idx = if let Some(idx) = self.free.pop() {
            idx
        } else {
            let idx = self.slots.len() as u32;
            self.slots.push(None);
            idx
        };
        self.slots[idx as usize] = Some(Slot {
            key: key.clone(),
            value,
            expires: until,
            prev: NONE,
            next: NONE,
            exp_prev: NONE,
            exp_next: NONE,
        });
        self.index.insert(key, idx);
        self.lru_push_front(idx);
        self.expiry.insert(&mut self.slots, idx, self.index.len());
    }
}

impl<T, K: Eq + Hash + Clone> Cache<T, K, RandomState> {
    pub fn new(capacity: usize) -> Self {
        Self::with_hasher(capacity, RandomState::new())
    }
}

impl<T, K: Eq + Hash + Clone, S: BuildHasher> Cache<T, K, S> {
    pub fn with_hasher(capacity: usize, hasher: S) -> Self {
        Self {
            inner: Mutex::new(Entries::with_hasher(capacity, hasher)),
        }
    }

    pub fn get<Q>(&self, key: &Q) -> Option<Arc<T>>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let mut inner = self.inner.lock();
        let idx = inner.touch(key, Instant::now())?;
        Some(inner.slot(idx).value.clone())
    }

    /// Validate one response against a single cache snapshot. Preserve LRU
    /// access order without cloning the Arc for each source.
    pub(crate) fn contains_all<'a>(&self, keys: impl IntoIterator<Item = &'a K>) -> bool
    where
        K: 'a,
    {
        let mut inner = self.inner.lock();
        let now = Instant::now();
        keys.into_iter().all(|key| inner.touch(key, now).is_some())
    }

    pub fn insert_key(&self, key: K, value: Arc<T>, until: Instant) {
        let now = Instant::now();
        self.inner.lock().insert_at::<K>(key, value, until, now);
    }

    pub fn insert_key_at(&self, key: K, value: Arc<T>, until: Instant, now: Instant) {
        self.inner.lock().insert_at::<K>(key, value, until, now);
    }
}

impl<T> Cache<T, Arc<str>, RandomState> {
    pub fn insert(&self, key: &str, value: Arc<T>, until: Instant) {
        let now = Instant::now();
        self.inner.lock().insert_at::<str>(key, value, until, now);
    }
}

enum Publication<T> {
    Loading,
    Complete(Result<Arc<T>>),
}

type Pending<T> = Mutex<HashMap<String, watch::Receiver<Publication<T>>>>;

enum Claim<'a, T> {
    Cached(Arc<T>),
    Follow(watch::Receiver<Publication<T>>),
    Fetch(Leader<'a, T>),
}

pub struct Memo<T> {
    pub cache: Cache<T>,
    pending: Pending<T>,
    max: usize,
    ttl: Duration,
}

struct Leader<'a, T> {
    key: &'a str,
    pending: &'a Pending<T>,
    publish: watch::Sender<Publication<T>>,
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
            cache: Cache::new(response_capacity(total)),
            pending: Mutex::default(),
            max: total,
            ttl,
        }
    }

    fn claim<'a>(&'a self, key: &'a str, refresh: bool) -> Result<Claim<'a, T>> {
        let mut flights = self.pending.lock();
        // An earlier producer can finish between the hot read and this lock.
        if !refresh && let Some(hit) = self.cache.get(key) {
            return Ok(Claim::Cached(hit));
        }
        if let Some(active) = flights.get(key) {
            return Ok(Claim::Follow(active.clone()));
        }
        if flights.len() >= self.max {
            return Err(Error::new(
                "service_busy",
                "The metadata request queue is full",
                503,
            ));
        }
        let (publish, wait) = watch::channel(Publication::Loading);
        flights.insert(key.to_owned(), wait);
        Ok(Claim::Fetch(Leader {
            key,
            pending: &self.pending,
            publish,
        }))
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
        let leader = loop {
            match self.claim(key, refresh)? {
                Claim::Cached(value) => return Ok(value),
                Claim::Fetch(leader) => break leader,
                Claim::Follow(mut wait) => loop {
                    if let Publication::Complete(result) = &*wait.borrow_and_update() {
                        return result.clone();
                    }
                    if wait.changed().await.is_err() {
                        // A canceled leader closed the channel. Compete for
                        // its place with the caller's own budget and fetch.
                        break;
                    }
                },
            }
        };
        // Only the elected leader allocates the upstream future. A cached
        // lookup or a coalesced waiter carries just the captured references.
        let result = Box::pin(fetch()).await.map(|(value, expiry)| {
            self.cache
                .insert(key, value.clone(), expiry.min(Instant::now() + self.ttl));
            value
        });
        leader
            .publish
            .send_replace(Publication::Complete(result.clone()));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::advance;

    #[tokio::test(start_paused = true)]
    async fn ttl_is_independent_of_access_and_updates() {
        let c: Cache<u64> = Cache::new(2);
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
        assert_eq!(c.inner.lock().expiry_count(), 2);
        // Also verify out-of-order TTL upgrade to the 4-ary min-heap
        put("e", 5);
        assert!(matches!(c.inner.lock().expiry, Expiry::Heap(_)));
        assert_eq!(c.inner.lock().expiry_count(), 2);
        advance(Duration::from_secs(4)).await;
        assert!(c.get("e").is_none());
        assert_eq!(c.inner.lock().expiry_count(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn indexed_expiry_and_lru_match_a_simple_reference_cache() {
        use rand::{Rng, SeedableRng};
        // Compare all live values and their recency order after every event.
        // The reference uses linear scans and no slot recycling.
        let capacity = 19;
        let cache: Cache<usize, u8> = Cache::new(capacity);
        let mut rng = rand::rngs::StdRng::seed_from_u64(741);
        let mut reference: Vec<(u8, usize, Instant)> = Vec::new();
        for step in 0..10_000 {
            advance(Duration::from_millis(rng.gen_range(0..=3))).await;
            let now = Instant::now();
            let key = rng.gen_range(0..=35);
            reference.retain(|entry| entry.2 > now);
            if rng.gen_bool(0.6) {
                let ttl = if step < 100 {
                    300
                } else {
                    rng.gen_range(0..=100)
                };
                let expiry = now + Duration::from_millis(ttl);
                cache.insert_key(key, Arc::new(step), expiry);
                reference.retain(|entry| entry.0 != key);
                if ttl > 0 {
                    reference.insert(0, (key, step, expiry));
                    reference.truncate(capacity);
                }
            } else {
                let expected = reference.iter().position(|e| e.0 == key).map(|idx| {
                    let hit = reference.remove(idx);
                    reference.insert(0, hit);
                    hit.1
                });
                assert_eq!(cache.get(&key).as_deref().copied(), expected);
            }
            let mut state = cache.inner.lock();
            state.purge_expired(now);
            assert_eq!(state.expiry_count(), reference.len());
            assert_eq!(state.index.len(), reference.len());
            if step < 100 {
                assert!(matches!(state.expiry, Expiry::Ordered { .. }));
            }
            let mut idx = state.head;
            for &(key, value, expiry) in &reference {
                let entry = state.slot(idx);
                assert_eq!(
                    (entry.key, *entry.value, entry.expires),
                    (key, value, expiry)
                );
                idx = entry.next;
            }
            assert_eq!(idx, NONE);
        }
        assert!(matches!(cache.inner.lock().expiry, Expiry::Heap(_)));
    }

    #[tokio::test(start_paused = true)]
    async fn grouped_membership_checks_touch_in_order_and_expire_at_the_boundary() {
        let cache: Cache<u8, u8> = Cache::new(3);
        let now = Instant::now();
        for i in 1..=3 {
            cache.insert_key(i, Arc::new(i), now + Duration::from_secs(i as u64));
        }
        assert!(cache.contains_all(&[2, 1]));
        cache.insert_key(4, Arc::new(4), now + Duration::from_secs(4));
        assert!(cache.get(&3).is_none());
        advance(Duration::from_secs(1)).await;
        assert!(!cache.contains_all(&[1, 2]));
        assert!(cache.contains_all(&[2, 4]));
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
