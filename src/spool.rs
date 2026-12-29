//! Parallel downloads publish only a contiguous prefix. Known-size transfers
//! reserve their memory budget up front and retain incoming `Bytes` chunks
//! without copying or zero-filling gaps. Streamed single-consumer video
//! transfers additionally validate MP4 container headers incrementally and
//! reclaim already-uploaded `mdat` payload chunks immediately to bound RSS.
//! Unknown-length transfers grow until they need to spill. Disk access runs
//! off the async executor.
mod movie;
pub(crate) use movie::Movie;
use movie::Mp4StreamTracker;

use crate::{Config, Error, Result};
use bytes::{Bytes, BytesMut};
use parking_lot::Mutex;
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::Notify;

pub const CHUNK: usize = 128 << 10;
const MAX_MEMORY_SEGMENTS: usize = 4096;
const INCLUDED_SEGMENTS: usize = 16;
const SEGMENT_META_BYTES: u64 = 128;
const MAX_SEGMENT_META: u64 = (MAX_MEMORY_SEGMENTS - INCLUDED_SEGMENTS) as u64 * SEGMENT_META_BYTES;
const COALESCE_LIMIT: usize = 8192;
const COALESCE_TARGET: usize = 32768;

#[derive(Clone)]
pub struct Store(Arc<Budget>);

struct Budget {
    max: u64,
    per_file: u64,
    used: AtomicU64,
    dir: String,
}

impl Store {
    pub fn new(cfg: &Config) -> Self {
        Self(Arc::new(Budget {
            max: cfg.memory_total,
            per_file: cfg.memory_file,
            used: AtomicU64::new(0),
            dir: cfg.temp_dir.clone(),
        }))
    }
    pub fn used(&self) -> u64 {
        self.0.used.load(Ordering::Relaxed)
    }
    fn temp(&self) -> io::Result<File> {
        if self.0.dir.is_empty() {
            tempfile::tempfile()
        } else {
            tempfile::tempfile_in(&self.0.dir)
        }
    }
    pub async fn open(&self, size: Option<u64>) -> Result<Writer> {
        let initial = size.unwrap_or(0);
        let backing = if let Some(reservation) = Reservation::try_new(self.clone(), initial) {
            Backing::Writable(Memory::new(Arc::new(reservation), initial))
        } else {
            let store = self.clone();
            Backing::Disk(Disk::new(Arc::new(blocking(move || store.temp()).await?)))
        };
        Ok(Writer {
            buffer: Buffer(Arc::new(Inner {
                state: Mutex::new(State {
                    backing,
                    expected: size,
                    ..State::default()
                }),
                changed: Notify::new(),
            })),
        })
    }
}

/// Budget reservation kept alive through all zero-copy slices via `HeldChunk`,
/// even after the original `Writer` and `Buffer` have been dropped.
struct Reservation {
    store: Store,
    reserved: AtomicU64,
}

impl Reservation {
    fn try_new(store: Store, initial: u64) -> Option<Self> {
        let b = &store.0;
        if initial > b.per_file || initial > isize::MAX as u64 {
            return None;
        }
        if initial > 0
            && b.used
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                    v.checked_add(initial).filter(|n| *n <= b.max)
                })
                .is_err()
        {
            return None;
        }
        Some(Self {
            store,
            reserved: AtomicU64::new(initial),
        })
    }

    #[cfg(test)]
    fn reserved(&self) -> u64 {
        self.reserved.load(Ordering::Relaxed)
    }

    fn grow(&self, end: u64, expected: Option<u64>) -> bool {
        let cur = self.reserved.load(Ordering::Relaxed);
        if end <= cur {
            return true;
        }
        let b = &self.store.0;
        let limit = b.per_file.min(isize::MAX as u64);
        if end > limit {
            return false;
        }
        // Known payloads were fully reserved at open. Grow just their segment
        // metadata. Doubling the payload here can force a needless disk spill.
        let preferred = match expected {
            Some(size) => {
                let meta = (cur - size).saturating_mul(2).clamp(
                    INCLUDED_SEGMENTS as u64 * SEGMENT_META_BYTES,
                    MAX_SEGMENT_META,
                );
                size.saturating_add(meta)
            }
            None => cur.saturating_mul(2).max(64 << 10),
        }
        .clamp(end, limit);
        let reserve = |next: u64| {
            let delta = next - cur;
            if b.used
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                    v.checked_add(delta).filter(|n| *n <= b.max)
                })
                .is_err()
            {
                return false;
            }
            self.reserved.store(next, Ordering::Relaxed);
            true
        };
        // If rounding exceeds the shared budget, try just the required bytes.
        reserve(preferred) || (preferred > end && reserve(end))
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let n = self.reserved.load(Ordering::Relaxed);
        if n > 0 {
            self.store.0.used.fetch_sub(n, Ordering::Relaxed);
        }
    }
}

struct HeldChunk {
    data: Bytes,
    _reservation: Arc<Reservation>,
}

impl AsRef<[u8]> for HeldChunk {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

fn track(data: Bytes, reservation: &Arc<Reservation>) -> Bytes {
    Bytes::from_owner(HeldChunk {
        data,
        _reservation: reservation.clone(),
    })
}

#[derive(Clone)]
pub(crate) struct Segment {
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) data: Bytes,
}

fn segments_read_exact(segments: &[Segment], offset: u64, mut dst: &mut [u8]) -> bool {
    if dst.is_empty() {
        return true;
    }
    let idx = segments.partition_point(|s| s.end <= offset);
    let mut pos = offset;
    for seg in segments.get(idx..).unwrap_or(&[]) {
        if seg.data.is_empty() || pos < seg.start || pos >= seg.end {
            return false;
        }
        let rel = (pos - seg.start) as usize;
        let take = (seg.data.len() - rel).min(dst.len());
        dst[..take].copy_from_slice(&seg.data[rel..rel + take]);
        dst = &mut dst[take..];
        pos += take as u64;
        if dst.is_empty() {
            return true;
        }
    }
    false
}

fn segments_slice_or_copy<'a>(
    segments: &'a [Segment],
    offset: u64,
    len: usize,
) -> Option<Cow<'a, [u8]>> {
    if len == 0 {
        return Some(Cow::Borrowed(&[]));
    }
    let idx = segments.partition_point(|s| s.end <= offset);
    let first = segments.get(idx)?;
    if first.data.is_empty() || offset < first.start || offset >= first.end {
        return None;
    }
    let rel = (offset - first.start) as usize;
    if first.data.len() - rel >= len {
        return Some(Cow::Borrowed(&first.data[rel..rel + len]));
    }
    let mut out = Vec::with_capacity(len);
    let mut remaining = len;
    let mut pos = offset;
    for seg in &segments[idx..] {
        if seg.data.is_empty() || pos < seg.start || pos >= seg.end {
            return None;
        }
        let rel = (pos - seg.start) as usize;
        let take = (seg.data.len() - rel).min(remaining);
        out.extend_from_slice(&seg.data[rel..rel + take]);
        pos += take as u64;
        remaining -= take;
        if remaining == 0 {
            return Some(Cow::Owned(out));
        }
    }
    None
}

struct Memory {
    reservation: Arc<Reservation>,
    ready: Vec<Segment>,
    pending: BTreeMap<u64, Bytes>,
}

enum MemoryWrite {
    Extended(u64),
    Pending,
    Spill(Bytes),
}

impl Memory {
    fn new(reservation: Arc<Reservation>, initial: u64) -> Self {
        let capacity = initial.div_ceil(CHUNK as u64).min(INCLUDED_SEGMENTS as u64);
        Self {
            reservation,
            ready: Vec::with_capacity(capacity as usize),
            pending: BTreeMap::new(),
        }
    }

    /// Store one range or return the untouched bytes for a disk spill.
    fn write(
        &mut self,
        ready: u64,
        expected: Option<u64>,
        offset: u64,
        end: u64,
        data: Bytes,
    ) -> MemoryWrite {
        let coalesce = offset == ready
            && data.len() <= COALESCE_LIMIT
            && self.ready.last().is_some_and(|last| {
                !last.data.is_empty()
                    && last.end == offset
                    && last.data.len() + data.len() <= COALESCE_TARGET
            });
        let segments = self.ready.len() + self.pending.len() + usize::from(!coalesce);
        let metadata = segments.saturating_sub(INCLUDED_SEGMENTS) as u64 * SEGMENT_META_BYTES;
        if segments > MAX_MEMORY_SEGMENTS
            || (expected.is_none() || metadata > 0)
                && !self
                    .reservation
                    .grow(expected.unwrap_or(end).saturating_add(metadata), expected)
        {
            return MemoryWrite::Spill(data);
        }
        if offset != ready {
            self.pending.insert(offset, track(data, &self.reservation));
            return MemoryWrite::Pending;
        }
        if coalesce {
            let last = self.ready.last_mut().unwrap();
            let mut combined = BytesMut::with_capacity(last.data.len() + data.len());
            combined.extend_from_slice(&last.data);
            combined.extend_from_slice(&data);
            last.data = track(combined.freeze(), &self.reservation);
            last.end = end;
        } else {
            self.ready.push(Segment {
                start: offset,
                end,
                data: track(data, &self.reservation),
            });
        }
        let mut through = end;
        while let Some(next) = self.pending.first_entry()
            && *next.key() == through
        {
            let (start, data) = next.remove_entry();
            through = start + data.len() as u64;
            self.ready.push(Segment {
                start,
                end: through,
                data,
            });
        }
        MemoryWrite::Extended(through)
    }

    // After reclaiming bytes spilling to disk is no longer possible. Bound
    // segment metadata even when the single reader stops making progress.
    #[cold]
    fn compact(&mut self, cursor: &mut ReclaimCursor, tracker: Option<&Mp4StreamTracker>) {
        if let Some(tracker) = tracker {
            for seg in &mut self.ready {
                if seg.end > cursor.taken_until || !tracker.is_discardable(seg.end) {
                    break;
                }
                seg.data = Bytes::new();
                cursor.readers.reclaim(seg.end);
            }
        }
        self.ready.dedup_by(|current, previous| {
            if previous.data.is_empty() && current.data.is_empty() {
                previous.end = current.end;
                return true;
            }
            false
        });
        cursor.hint = 0;
        cursor.reclaimed = 0;
        if self.ready.len() < MAX_MEMORY_SEGMENTS {
            return;
        }
        // Join pairs of adjacent live segments without crossing discarded spans.
        let mut merged = Vec::with_capacity(self.ready.len().div_ceil(2) + 1);
        let mut iter = self.ready.drain(..).peekable();
        while let Some(mut first) = iter.next() {
            if !first.data.is_empty()
                && let Some(second) = iter.next_if(|next| !next.data.is_empty())
            {
                let mut data = BytesMut::with_capacity(first.data.len() + second.data.len());
                data.extend_from_slice(&first.data);
                data.extend_from_slice(&second.data);
                first.data = track(data.freeze(), &self.reservation);
                first.end = second.end;
            }
            merged.push(first);
        }
        drop(iter);
        self.ready = merged;
    }
}

pub(crate) struct ReadyMemory {
    segments: Vec<Segment>,
    size: u64,
    reservation: Option<Arc<Reservation>>,
    pub(crate) movie: Movie,
}

impl ReadyMemory {
    fn from_bytes(data: Bytes) -> Self {
        let size = data.len() as u64;
        let segments = if data.is_empty() {
            Vec::new()
        } else {
            vec![Segment {
                start: 0,
                end: size,
                data,
            }]
        };
        Self {
            segments,
            size,
            reservation: None,
            movie: Movie::Unparsed,
        }
    }

    pub(crate) fn len(&self) -> u64 {
        self.size
    }

    pub(crate) fn as_single_slice(&self) -> Option<&[u8]> {
        match self.segments.as_slice() {
            [] => Some(&[]),
            [only] if !only.data.is_empty() => Some(&only.data),
            _ => None,
        }
    }

    /// Borrow a subrange without copying when it resides within one segment;
    /// otherwise copy only the requested range.
    pub(crate) fn slice_or_copy(&self, offset: u64, len: usize) -> Option<Cow<'_, [u8]>> {
        if len == 0 {
            return Some(Cow::Borrowed(&[]));
        }
        let end = offset.checked_add(len as u64)?;
        if end > self.size {
            return None;
        }
        segments_slice_or_copy(&self.segments, offset, len)
    }

    pub(crate) fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> bool {
        if dst.is_empty() {
            return offset <= self.size;
        }
        let Some(end) = offset.checked_add(dst.len() as u64) else {
            return false;
        };
        if end > self.size {
            return false;
        }
        segments_read_exact(&self.segments, offset, dst)
    }
}

#[inline]
fn find_segment(segments: &[Segment], offset: u64, hint: usize) -> usize {
    if let Some(seg) = segments.get(hint)
        && offset >= seg.start
        && offset < seg.end
    {
        return hint;
    }
    if let Some(seg) = segments.get(hint + 1)
        && offset >= seg.start
        && offset < seg.end
    {
        return hint + 1;
    }
    segments.partition_point(|s| s.end <= offset)
}

fn read_segment_one(segments: &[Segment], offset: u64, limit: usize, hint: &mut usize) -> Bytes {
    let idx = find_segment(segments, offset, *hint);
    let seg = &segments[idx];
    let rel = (offset - seg.start) as usize;
    let take = (seg.data.len() - rel).min(limit);
    *hint = if rel + take == seg.data.len() {
        idx + 1
    } else {
        idx
    };
    seg.data.slice(rel..rel + take)
}

enum Discard<'a> {
    All,
    Tracker(Option<&'a Mp4StreamTracker>),
}

/// Sharing and destructive reads are mutually exclusive. Track the boundary
/// so a stale reader cannot index an already released segment.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Readers {
    #[default]
    Exclusive,
    Shared,
    ReclaimedThrough(u64),
}

impl Readers {
    fn reclaim(&mut self, end: u64) {
        let through = match *self {
            Self::Exclusive => end,
            Self::ReclaimedThrough(previous) => previous.max(end),
            Self::Shared => unreachable!("shared buffers use non-destructive reads"),
        };
        *self = Self::ReclaimedThrough(through);
    }
    fn reclaimed(self) -> bool {
        matches!(self, Self::ReclaimedThrough(_))
    }
}

#[derive(Default)]
struct ReclaimCursor {
    hint: usize,
    reclaimed: usize,
    taken_until: u64,
    readers: Readers,
}

fn take_segment_one(
    segments: &mut [Segment],
    offset: u64,
    limit: usize,
    cursor: &mut ReclaimCursor,
    discard: Discard<'_>,
) -> Bytes {
    let idx = find_segment(segments, offset, cursor.hint);
    let discard_all = matches!(discard, Discard::All);
    if discard_all {
        while cursor.reclaimed < idx {
            if !segments[cursor.reclaimed].data.is_empty() {
                segments[cursor.reclaimed].data = Bytes::new();
                cursor.readers.reclaim(segments[cursor.reclaimed].end);
            }
            cursor.reclaimed += 1;
        }
    }
    let seg = &mut segments[idx];
    let rel = (offset - seg.start) as usize;
    let take = (seg.data.len() - rel).min(limit);
    let finished_seg = rel + take == seg.data.len();
    if offset == cursor.taken_until {
        cursor.taken_until = offset + take as u64;
    }
    cursor.hint = if finished_seg { idx + 1 } else { idx };
    let can_discard = match discard {
        Discard::All => true,
        Discard::Tracker(t) => t.is_some_and(|t| t.is_discardable(seg.end)),
    };
    if finished_seg && can_discard {
        if cursor.reclaimed == idx {
            cursor.reclaimed = idx + 1;
        }
        cursor.readers.reclaim(seg.end);
        let full = std::mem::take(&mut seg.data);
        if rel == 0 {
            full
        } else {
            full.slice(rel..rel + take)
        }
    } else {
        seg.data.slice(rel..rel + take)
    }
}

fn read_segments_exact(
    segments: &[Segment],
    offset: u64,
    n: usize,
    reservation: Option<&Arc<Reservation>>,
    hint: &mut usize,
) -> Bytes {
    let idx = find_segment(segments, offset, *hint);
    let first = &segments[idx];
    let rel = (offset - first.start) as usize;
    if first.data.len() - rel >= n {
        *hint = idx + usize::from(rel + n == first.data.len());
        return first.data.slice(rel..rel + n);
    }
    let mut out = BytesMut::with_capacity(n);
    let mut remaining = n;
    let mut pos = offset;
    for (i, seg) in segments.iter().enumerate().skip(idx) {
        let rel = (pos - seg.start) as usize;
        let take = (seg.data.len() - rel).min(remaining);
        out.extend_from_slice(&seg.data[rel..rel + take]);
        pos += take as u64;
        remaining -= take;
        if remaining == 0 {
            *hint = i + usize::from(rel + take == seg.data.len());
            break;
        }
    }
    let frozen = out.freeze();
    match reservation {
        Some(res) => track(frozen, res),
        None => frozen,
    }
}

#[derive(Default)]
enum Backing {
    #[default]
    Spilling,
    Writable(Memory),
    Ready(Arc<ReadyMemory>),
    Disk(Disk),
}

struct Disk {
    file: Arc<File>,
    // These spans are being written by blocking workers. They must never
    // overlap each other or count as published bytes until the worker returns.
    writing: Vec<std::ops::Range<u64>>,
}

impl Disk {
    fn new(file: Arc<File>) -> Self {
        Self {
            file,
            writing: Vec::new(),
        }
    }

    fn reserve(&mut self, from: u64, to: u64) -> Result<Arc<File>> {
        if self.writing.iter().any(|r| from < r.end && r.start < to) {
            return Err(Error::network());
        }
        self.writing.push(from..to);
        Ok(self.file.clone())
    }

    fn finish(&mut self, from: u64) {
        let index = self
            .writing
            .iter()
            .position(|r| r.start == from)
            .expect("reserved disk write");
        self.writing.swap_remove(index);
    }
}

enum DiskWrite {
    Spill(Memory),
    Range(Arc<File>),
}

impl DiskWrite {
    async fn commit(self, inner: &Inner, offset: u64, end: u64, data: Bytes) -> Result<()> {
        // Dropping a blocking task's handle does not stop its file writes.
        // No reader can rely on a buffer with an abandoned range or spill.
        struct WriteGuard<'a>(Option<&'a Inner>);
        impl Drop for WriteGuard<'_> {
            fn drop(&mut self) {
                if let Some(inner) = self.0 {
                    inner.abort();
                }
            }
        }
        let mut guard = WriteGuard(Some(inner));
        let file = blocking(move || {
            let file = match self {
                DiskWrite::Spill(m) => {
                    let f = m.reservation.store.temp()?;
                    for seg in &m.ready {
                        write_file(&f, &seg.data, seg.start)?;
                    }
                    for (&seg_start, seg_data) in &m.pending {
                        write_file(&f, seg_data, seg_start)?;
                    }
                    drop(m);
                    Arc::new(f)
                }
                DiskWrite::Range(f) => f,
            };
            write_file(&file, &data, offset)?;
            Ok(file)
        })
        .await?;
        let mut s = inner.state.lock();
        let finished_spill = match &mut s.backing {
            Backing::Spilling => {
                s.backing = Backing::Disk(Disk::new(file));
                true
            }
            Backing::Disk(disk) => {
                disk.finish(offset);
                false
            }
            _ => return Err(Error::internal()),
        };
        s.check(offset, end)?;
        let published = s.publish(offset, end);
        guard.0 = None;
        drop(s);
        if published || finished_spill {
            inner.changed.notify_waiters();
        }
        Ok(())
    }
}

/// Storage location and validation are independent. Sealing makes bytes
/// seekable for format checks, verification authorizes the withheld tail.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Phase {
    #[default]
    Writing,
    Sealed,
    Verified,
    Failed,
}

impl Phase {
    fn sealed(self) -> bool {
        matches!(self, Self::Sealed | Self::Verified)
    }
}

#[derive(Default)]
struct State {
    backing: Backing,
    expected: Option<u64>,
    ready: u64,
    // Only ranges ahead of the prefix are tracked. Consecutive writes to
    // the same part extend an existing span instead of growing the map.
    pending: BTreeMap<u64, u64>,
    mp4: Option<Mp4StreamTracker>,
    cursor: ReclaimCursor,
    phase: Phase,
}
impl State {
    fn check(&self, from: u64, to: u64) -> Result<()> {
        if self.phase != Phase::Writing
            || from < self.ready
            || self.expected.is_some_and(|size| to > size)
            || self.expected.is_none() && from != self.ready
            || !self.pending.is_empty()
                && self
                    .pending
                    .range(..to)
                    .next_back()
                    .is_some_and(|(_, end)| *end > from)
        {
            return Err(Error::network());
        }
        Ok(())
    }
    fn publish(&mut self, mut from: u64, mut to: u64) -> bool {
        // Only out-of-order writes can have a preceding pending range.
        if from == self.ready {
            self.ready = if self.pending.is_empty() {
                to
            } else {
                self.pending.remove(&to).unwrap_or(to)
            };
            return true;
        }
        if let Some((&start, &end)) = self.pending.range(..from).next_back()
            && end == from
        {
            self.pending.remove(&start);
            from = start;
        }
        if let Some(end) = self.pending.remove(&to) {
            to = end;
        }
        self.pending.insert(from, to);
        false
    }
}

struct Inner {
    state: Mutex<State>,
    changed: Notify,
}

#[derive(Clone)]
pub struct Buffer(Arc<Inner>);

pub struct Writer {
    pub buffer: Buffer,
}
impl Inner {
    fn abort(&self) {
        let mut s = self.state.lock();
        if matches!(s.phase, Phase::Writing | Phase::Sealed) {
            s.phase = Phase::Failed;
            drop(s);
            self.changed.notify_waiters();
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.buffer.0.abort();
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| Error::internal())?
        .map_err(|_| Error::internal())
}

#[cfg(unix)]
fn read_file(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}
#[cfg(unix)]
fn write_file(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset)
}
#[cfg(windows)]
fn read_file(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_read(buf, offset)
}
#[cfg(windows)]
fn write_file(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

impl Writer {
    /// Enable incremental MP4 container scanning and streaming reclamation of
    /// uploaded `mdat` payload segments for sole-consumer Telegram uploads.
    /// Only activates when the full worst-case segment metadata headroom fits
    /// in the memory budget so later metadata growth cannot fail a transfer
    /// after reclamation has made disk spill impossible.
    pub(crate) fn enable_mp4_streaming(&self) {
        let mut s = self.buffer.0.state.lock();
        if s.cursor.readers == Readers::Exclusive
            && s.phase == Phase::Writing
            && let Some(expected) = s.expected
            && let Backing::Writable(m) = &mut s.backing
            && m.reservation
                .grow(expected.saturating_add(MAX_SEGMENT_META), Some(expected))
        {
            s.mp4 = Some(Mp4StreamTracker::default());
        }
    }

    pub async fn write(&self, offset: u64, data: Bytes) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let inner = &self.buffer.0;
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(Error::network)?;
        let (write, data) = loop {
            let wait = {
                let mut s = inner.state.lock();
                s.check(offset, end)?;
                let expected = s.expected;
                let ready = s.ready;
                let State {
                    backing,
                    mp4,
                    cursor,
                    ..
                } = &mut *s;
                match backing {
                    Backing::Writable(m) => {
                        let reclaimed = cursor.readers.reclaimed();
                        if reclaimed && m.ready.len() >= MAX_MEMORY_SEGMENTS {
                            m.compact(cursor, mp4.as_ref());
                        }
                        match m.write(ready, expected, offset, end, data) {
                            MemoryWrite::Extended(through) => {
                                if let (Some(tracker), Some(total)) = (mp4.as_mut(), expected) {
                                    tracker.advance(&m.ready, through, total);
                                }
                                let published = s.publish(offset, end);
                                debug_assert!(published && s.ready == through);
                                drop(s);
                                inner.changed.notify_waiters();
                                return Ok(());
                            }
                            MemoryWrite::Pending => {
                                let published = s.publish(offset, end);
                                debug_assert!(!published);
                                return Ok(());
                            }
                            MemoryWrite::Spill(_) if reclaimed => {
                                // A partial file can no longer be copied to disk.
                                s.phase = Phase::Failed;
                                drop(s);
                                inner.changed.notify_waiters();
                                return Err(Error::network());
                            }
                            MemoryWrite::Spill(bytes) => {
                                let Backing::Writable(memory) = std::mem::take(backing) else {
                                    unreachable!()
                                };
                                break (DiskWrite::Spill(memory), bytes);
                            }
                        }
                    }
                    Backing::Disk(disk) => {
                        break (DiskWrite::Range(disk.reserve(offset, end)?), data);
                    }
                    Backing::Spilling => inner.changed.notified(),
                    _ => return Err(Error::internal()),
                }
            };
            wait.await;
        };
        write.commit(inner, offset, end, data).await
    }

    pub fn seal(&self) -> Result<u64> {
        let mut s = self.buffer.0.state.lock();
        if s.phase != Phase::Writing
            || !s.pending.is_empty()
            || s.expected.is_some_and(|n| n != s.ready)
            || matches!(s.backing, Backing::Spilling)
            || matches!(&s.backing, Backing::Disk(disk) if !disk.writing.is_empty())
        {
            return Err(Error::network());
        }
        if matches!(s.backing, Backing::Writable(_)) {
            let Backing::Writable(m) = std::mem::take(&mut s.backing) else {
                unreachable!()
            };
            debug_assert!(m.pending.is_empty());
            let movie = s
                .mp4
                .take()
                .map_or(Movie::Unparsed, |tracker| tracker.finish(&m.ready, s.ready));
            s.backing = Backing::Ready(Arc::new(ReadyMemory {
                segments: m.ready,
                size: s.ready,
                reservation: Some(m.reservation),
                movie,
            }));
        }
        s.phase = Phase::Sealed;
        s.expected = Some(s.ready);
        let ready = s.ready;
        drop(s);
        self.buffer.0.changed.notify_waiters();
        Ok(ready)
    }

    /// Publish the final byte to Telegram only after all format checks pass.
    pub fn verify(&self) -> Result<()> {
        let mut s = self.buffer.0.state.lock();
        match s.phase {
            Phase::Sealed => s.phase = Phase::Verified,
            Phase::Verified => return Ok(()),
            Phase::Writing | Phase::Failed => return Err(Error::internal()),
        }
        drop(s);
        self.buffer.0.changed.notify_waiters();
        Ok(())
    }
}

enum ChunkStep {
    Ready(Bytes),
    Disk(Arc<File>, usize),
    Wait,
}

#[derive(Clone, Copy)]
enum ReadMode {
    Exact,
    Single,
    Take,
}

impl Buffer {
    pub fn from_bytes(data: impl Into<Bytes>) -> Self {
        let data = data.into();
        let n = data.len() as u64;
        Self(Arc::new(Inner {
            state: Mutex::new(State {
                ready: n,
                expected: Some(n),
                phase: Phase::Verified,
                backing: Backing::Ready(Arc::new(ReadyMemory::from_bytes(data))),
                ..Default::default()
            }),
            changed: Notify::new(),
        }))
    }
    pub fn size(&self) -> Option<u64> {
        self.0.state.lock().expected
    }
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub fn failed(&self) -> bool {
        self.0.state.lock().phase == Phase::Failed
    }
    pub fn in_memory(&self) -> bool {
        matches!(
            self.0.state.lock().backing,
            Backing::Writable(_) | Backing::Ready(_)
        )
    }
    pub(crate) fn memory(&self) -> Result<Option<Arc<ReadyMemory>>> {
        let s = self.0.state.lock();
        if !s.phase.sealed() {
            return Err(Error::network());
        }
        match &s.backing {
            Backing::Ready(mem) => Ok(Some(mem.clone())),
            Backing::Disk(_) => Ok(None),
            _ => Err(Error::internal()),
        }
    }
    /// Wait only for leading MP4 metadata. A disk spill, a failed attempt or
    /// a trailing movie leaves the preview unspecified. Final validation still
    /// runs on the complete transfer before Telegram can receive the tail.
    /// A parsed (0, 0) means the display size is ambiguous, unlike a missing header.
    pub(crate) async fn preview_dimensions(&self) -> Option<(u32, u32)> {
        loop {
            let changed = self.0.changed.notified();
            {
                let state = self.0.state.lock();
                let movie = match &state.backing {
                    Backing::Writable(_) if state.phase == Phase::Writing => {
                        state.mp4.as_ref()?.preview(state.ready)?
                    }
                    Backing::Ready(mem) => mem.movie,
                    _ => return None,
                };
                match movie {
                    Movie::Unparsed if state.phase == Phase::Writing => {}
                    Movie::Dimensions(w, h) => return Some((w, h)),
                    _ => return None,
                }
            }
            changed.await;
        }
    }

    pub async fn verified(&self) -> Result<()> {
        loop {
            let ready = self.0.changed.notified();
            match self.0.state.lock().phase {
                Phase::Failed => return Err(Error::network()),
                Phase::Verified => return Ok(()),
                Phase::Writing | Phase::Sealed => {}
            }
            ready.await;
        }
    }

    /// Mark this buffer for multi-reader sharing, disabling destructive MP4
    /// `mdat` chunk reclamation so every concurrent reader receives bytes from
    /// offset 0 through EOF. Returns `false` if any segment was already
    /// reclaimed or the transfer failed.
    pub(crate) fn try_share(&self) -> bool {
        let mut s = self.0.state.lock();
        if s.cursor.readers.reclaimed() || s.phase == Phase::Failed {
            return false;
        }
        // Shared readers retain all bytes but can still use the parsed movie.
        s.cursor.readers = Readers::Shared;
        true
    }

    fn try_read_chunk(&self, offset: u64, limit: usize, mode: ReadMode) -> Result<ChunkStep> {
        let mut s = self.0.state.lock();
        if s.phase == Phase::Failed
            || matches!(s.cursor.readers, Readers::ReclaimedThrough(end) if offset < end && limit > 0)
        {
            return Err(Error::network());
        }
        let n = (s.ready.saturating_sub(offset)).min(limit as u64) as usize;
        if n == 0 {
            if s.phase.sealed() || limit == 0 {
                return Ok(ChunkStep::Ready(Bytes::new()));
            }
            return Ok(ChunkStep::Wait);
        }
        let State {
            backing,
            mp4,
            cursor,
            phase,
            ..
        } = &mut *s;
        let effective = if cursor.readers == Readers::Shared && matches!(mode, ReadMode::Take) {
            ReadMode::Single
        } else {
            mode
        };
        match backing {
            Backing::Ready(mem) => {
                let bytes = match effective {
                    ReadMode::Exact => read_segments_exact(
                        &mem.segments,
                        offset,
                        n,
                        mem.reservation.as_ref(),
                        &mut cursor.hint,
                    ),
                    ReadMode::Single => {
                        read_segment_one(&mem.segments, offset, n, &mut cursor.hint)
                    }
                    ReadMode::Take => {
                        if (*phase == Phase::Verified || mem.movie != Movie::Unparsed)
                            && let Some(owned) = Arc::get_mut(mem)
                        {
                            // MP4 validation already completed and no Reader
                            // holds a clone; reclaim every uploaded chunk.
                            take_segment_one(&mut owned.segments, offset, n, cursor, Discard::All)
                        } else {
                            read_segment_one(&mem.segments, offset, n, &mut cursor.hint)
                        }
                    }
                };
                Ok(ChunkStep::Ready(bytes))
            }
            Backing::Writable(m) => {
                let bytes = match effective {
                    ReadMode::Exact => read_segments_exact(
                        &m.ready,
                        offset,
                        n,
                        Some(&m.reservation),
                        &mut cursor.hint,
                    ),
                    ReadMode::Single => read_segment_one(&m.ready, offset, n, &mut cursor.hint),
                    ReadMode::Take => take_segment_one(
                        &mut m.ready,
                        offset,
                        n,
                        cursor,
                        Discard::Tracker(mp4.as_ref()),
                    ),
                };
                Ok(ChunkStep::Ready(bytes))
            }
            Backing::Disk(disk) => Ok(ChunkStep::Disk(disk.file.clone(), n)),
            Backing::Spilling => Ok(ChunkStep::Wait),
        }
    }

    async fn read_chunk(&self, offset: u64, limit: usize, mode: ReadMode) -> Result<Bytes> {
        match self.try_read_chunk(offset, limit, mode)? {
            ChunkStep::Ready(b) => return Ok(b),
            ChunkStep::Disk(file, n) => return read_disk_chunk(file, offset, n).await,
            ChunkStep::Wait => {}
        }
        loop {
            let ready = self.0.changed.notified();
            match self.try_read_chunk(offset, limit, mode)? {
                ChunkStep::Ready(b) => return Ok(b),
                ChunkStep::Disk(file, n) => return read_disk_chunk(file, offset, n).await,
                ChunkStep::Wait => {}
            }
            ready.await;
        }
    }

    /// Return up to `limit` contiguous bytes starting at `offset`. Zero-copy
    /// whenever the requested span fits within a single received chunk.
    pub async fn chunk(&self, offset: u64, limit: usize) -> Result<Bytes> {
        self.read_chunk(offset, limit, ReadMode::Exact).await
    }

    /// Streaming fast path: return the next zero-copy chunk up to `limit`
    /// bytes without coalescing across incoming segment boundaries.
    pub async fn next_chunk(&self, offset: u64, limit: usize) -> Result<Bytes> {
        self.read_chunk(offset, limit, ReadMode::Single).await
    }

    /// Sole-consumer streaming fast path: return the next zero-copy chunk and
    /// immediately reclaim already-uploaded MP4 `mdat` payload segments from
    /// RAM before the full video finishes downloading.
    pub async fn take_chunk(&self, offset: u64, limit: usize) -> Result<Bytes> {
        self.read_chunk(offset, limit, ReadMode::Take).await
    }

    /// Independent cursor for blocking image and container parsers.
    pub fn reader(&self) -> Result<Reader> {
        let s = self.0.state.lock();
        if !s.phase.sealed() || s.cursor.readers.reclaimed() {
            return Err(Error::network());
        }
        let source = match &s.backing {
            Backing::Ready(mem) => Contents::Memory(mem.clone()),
            Backing::Disk(disk) => Contents::Disk(disk.file.clone()),
            _ => return Err(Error::internal()),
        };
        Ok(Reader {
            source,
            position: 0,
            cursor: 0,
            size: s.ready,
        })
    }
}

async fn read_disk_chunk(file: Arc<File>, offset: u64, n: usize) -> Result<Bytes> {
    blocking(move || {
        let mut data = vec![0; n];
        let read = read_file(&file, &mut data, offset)?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        data.truncate(read);
        Ok(Bytes::from(data))
    })
    .await
}

enum Contents {
    Memory(Arc<ReadyMemory>),
    Disk(Arc<File>),
}

pub struct Reader {
    source: Contents,
    position: u64,
    cursor: usize,
    size: u64,
}

impl Read for Reader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let n = self
            .size
            .saturating_sub(self.position)
            .min(output.len() as u64) as usize;
        if n == 0 {
            return Ok(0);
        }
        let read = match &self.source {
            Contents::Memory(mem) => {
                let segs = &mem.segments;
                let mut idx = self.cursor;
                if idx >= segs.len()
                    || self.position < segs[idx].start
                    || self.position >= segs[idx].end
                {
                    idx = segs.partition_point(|s| s.end <= self.position);
                    self.cursor = idx;
                }
                let seg = &segs[idx];
                let rel = (self.position - seg.start) as usize;
                let take = (seg.data.len() - rel).min(n);
                output[..take].copy_from_slice(&seg.data[rel..rel + take]);
                if rel + take == seg.data.len() {
                    self.cursor = idx + 1;
                }
                take
            }
            Contents::Disk(f) => read_file(f, &mut output[..n], self.position)?,
        };
        self.position += read as u64;
        Ok(read)
    }
}

impl Seek for Reader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.position = match pos {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(delta) => self.size.checked_add_signed(delta),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

#[cfg(test)]
mod tests;
