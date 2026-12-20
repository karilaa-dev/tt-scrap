//! Bounded caches with independent recency and expiry order, plus request
//! coalescing. Uses a contiguous slab with intrusive LRU links and an O(1)
//! monotonic expiry list that upgrades to a 4-ary indexed min-heap only if
//! out-of-order expiries arrive. No task is spawned for a lookup: dropping the
//! leader releases its slot and a waiting caller can take over with its own
//! remaining budget.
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
    // Expiry order: O(1) doubly-linked list while monotonic; lazily upgraded
    // to a cache-friendly 4-ary min-heap if out-of-order TTLs are inserted.
    monotonic: bool,
    exp_head: u32,
    exp_tail: u32,
    expiries: Vec<(Instant, u32)>,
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
            monotonic: true,
            exp_head: NONE,
            exp_tail: NONE,
            expiries: Vec::new(),
        }
    }

    #[cfg(test)]
    fn expiry_count(&self) -> usize {
        if self.monotonic {
            self.index.len()
        } else {
            self.expiries.len()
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

    // ---- O(1) monotonic expiry list ----

    #[inline]
    fn exp_list_detach(&mut self, idx: u32) {
        let (prev, next) = {
            let s = self.slot(idx);
            (s.exp_prev, s.exp_next)
        };
        if prev != NONE {
            self.slot_mut(prev).exp_next = next;
        } else {
            self.exp_head = next;
        }
        if next != NONE {
            self.slot_mut(next).exp_prev = prev;
        } else {
            self.exp_tail = prev;
        }
        let s = self.slot_mut(idx);
        s.exp_prev = NONE;
        s.exp_next = NONE;
    }

    #[inline]
    fn exp_list_push_back(&mut self, idx: u32) {
        let old_tail = self.exp_tail;
        {
            let s = self.slot_mut(idx);
            s.exp_prev = old_tail;
            s.exp_next = NONE;
        }
        if old_tail != NONE {
            self.slot_mut(old_tail).exp_next = idx;
        } else {
            self.exp_head = idx;
        }
        self.exp_tail = idx;
    }

    fn upgrade_to_heap(&mut self) {
        self.monotonic = false;
        self.expiries.clear();
        self.expiries.reserve(self.index.len());
        let mut cur = self.exp_head;
        while cur != NONE {
            let (exp, next) = {
                let s = self.slot(cur);
                (s.expires, s.exp_next)
            };
            let pos = self.expiries.len();
            self.expiries.push((exp, cur));
            let s = self.slot_mut(cur);
            s.exp_prev = pos as u32;
            s.exp_next = NONE;
            cur = next;
        }
        self.exp_head = NONE;
        self.exp_tail = NONE;
    }

    // ---- 4-ary indexed min-heap (only used on non-monotonic TTLs) ----

    fn heap_sift_up(&mut self, mut pos: usize) {
        let item = self.expiries[pos];
        while pos > 0 {
            let parent = (pos - 1) >> 2;
            let parent_item = self.expiries[parent];
            if item.0 >= parent_item.0 {
                break;
            }
            self.expiries[pos] = parent_item;
            self.slot_mut(parent_item.1).exp_prev = pos as u32;
            pos = parent;
        }
        self.expiries[pos] = item;
        self.slot_mut(item.1).exp_prev = pos as u32;
    }

    fn heap_sift_down(&mut self, mut pos: usize) {
        let len = self.expiries.len();
        let item = self.expiries[pos];
        loop {
            let first = (pos << 2) + 1;
            if first >= len {
                break;
            }
            let last = (first + 4).min(len);
            let mut smallest = first;
            let mut smallest_item = self.expiries[first];
            for (offset, &c_item) in self.expiries[(first + 1)..last].iter().enumerate() {
                if c_item.0 < smallest_item.0 {
                    smallest = first + 1 + offset;
                    smallest_item = c_item;
                }
            }
            if smallest_item.0 >= item.0 {
                break;
            }
            self.expiries[pos] = smallest_item;
            self.slot_mut(smallest_item.1).exp_prev = pos as u32;
            pos = smallest;
        }
        self.expiries[pos] = item;
        self.slot_mut(item.1).exp_prev = pos as u32;
    }

    fn heap_push(&mut self, idx: u32, exp: Instant) {
        let pos = self.expiries.len();
        self.expiries.push((exp, idx));
        self.slot_mut(idx).exp_prev = pos as u32;
        self.heap_sift_up(pos);
    }

    fn heap_remove(&mut self, pos: usize) {
        let last = self.expiries.pop().expect("non-empty heap");
        if pos < self.expiries.len() {
            self.expiries[pos] = last;
            self.slot_mut(last.1).exp_prev = pos as u32;
            if pos > 0 && last.0 < self.expiries[(pos - 1) >> 2].0 {
                self.heap_sift_up(pos);
            } else {
                self.heap_sift_down(pos);
            }
        }
    }

    #[inline]
    fn expiry_insert(&mut self, idx: u32, exp: Instant) {
        if self.monotonic {
            if self.exp_tail == NONE || exp >= self.slot(self.exp_tail).expires {
                self.exp_list_push_back(idx);
                return;
            }
            self.upgrade_to_heap();
        }
        self.heap_push(idx, exp);
    }

    #[inline]
    fn expiry_remove(&mut self, idx: u32) {
        if self.monotonic {
            self.exp_list_detach(idx);
        } else {
            let pos = self.slot(idx).exp_prev as usize;
            self.heap_remove(pos);
        }
    }

    fn expiry_update(&mut self, idx: u32, old_exp: Instant, new_exp: Instant) {
        if self.monotonic {
            if new_exp == old_exp {
                return;
            }
            self.exp_list_detach(idx);
            self.expiry_insert(idx, new_exp);
        } else {
            let pos = self.slot(idx).exp_prev as usize;
            self.expiries[pos].0 = new_exp;
            if new_exp < old_exp {
                self.heap_sift_up(pos);
            } else if new_exp > old_exp {
                self.heap_sift_down(pos);
            }
        }
    }

    fn remove_slot(&mut self, idx: u32) {
        self.lru_detach(idx);
        self.expiry_remove(idx);
        let removed = self.slots[idx as usize].take().expect("occupied slot");
        self.index.remove(&removed.key);
        self.free.push(idx);
    }

    #[inline]
    fn purge_expired(&mut self, now: Instant) {
        if self.monotonic {
            while self.exp_head != NONE && self.slot(self.exp_head).expires <= now {
                let idx = self.exp_head;
                self.remove_slot(idx);
            }
        } else {
            while let Some(&(exp, idx)) = self.expiries.first() {
                if exp > now {
                    break;
                }
                self.remove_slot(idx);
            }
        }
    }

    fn insert_at(&mut self, key: K, value: Arc<T>, until: Instant, now: Instant) {
        self.purge_expired(now);
        if until <= now {
            if let Some(&idx) = self.index.get(&key) {
                self.remove_slot(idx);
            }
            return;
        }
        if let Some(&idx) = self.index.get(&key) {
            let old_exp = {
                let s = self.slot_mut(idx);
                let old = s.expires;
                s.value = value;
                s.expires = until;
                old
            };
            self.expiry_update(idx, old_exp, until);
            self.lru_touch(idx);
            return;
        }
        if self.index.len() >= self.cap {
            let victim = self.tail;
            debug_assert!(victim != NONE);
            self.lru_detach(victim);
            self.expiry_remove(victim);
            let old = self.slots[victim as usize].as_mut().expect("occupied slot");
            self.index.remove(&old.key);
            old.key = key.clone();
            old.value = value;
            old.expires = until;
            old.prev = NONE;
            old.next = NONE;
            old.exp_prev = NONE;
            old.exp_next = NONE;
            self.index.insert(key, victim);
            self.lru_push_front(victim);
            self.expiry_insert(victim, until);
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
        self.expiry_insert(idx, until);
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
        let idx = *inner.index.get(key)?;
        if inner.slot(idx).expires > Instant::now() {
            let value = inner.slot(idx).value.clone();
            inner.lru_touch(idx);
            return Some(value);
        }
        inner.remove_slot(idx);
        None
    }

    pub fn insert_key(&self, key: K, value: Arc<T>, until: Instant) {
        let now = Instant::now();
        self.inner.lock().insert_at(key, value, until, now);
    }

    pub fn insert_key_at(&self, key: K, value: Arc<T>, until: Instant, now: Instant) {
        self.inner.lock().insert_at(key, value, until, now);
    }
}

impl<T> Cache<T, Arc<str>, RandomState> {
    pub fn insert(&self, key: &str, value: Arc<T>, until: Instant) {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        if until <= now {
            if let Some(&idx) = inner.index.get(key) {
                inner.remove_slot(idx);
            }
            return;
        }
        if inner.index.contains_key(key) {
            inner.purge_expired(now);
            if let Some(&idx) = inner.index.get(key) {
                let old_exp = {
                    let s = inner.slot_mut(idx);
                    let old = s.expires;
                    s.value = value;
                    s.expires = until;
                    old
                };
                inner.expiry_update(idx, old_exp, until);
                inner.lru_touch(idx);
                return;
            }
        }
        inner.insert_at(Arc::from(key), value, until, now);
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
        assert!(!c.inner.lock().monotonic);
        assert_eq!(c.inner.lock().expiry_count(), 2);
        advance(Duration::from_secs(4)).await;
        assert!(c.get("e").is_none());
        assert_eq!(c.inner.lock().expiry_count(), 1);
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
