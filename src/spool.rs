//! Parallel downloads publish only a contiguous prefix. Known-size transfers
//! reserve their memory budget up front and retain incoming `Bytes` chunks
//! without copying or zero-filling gaps. Streamed single-consumer video
//! transfers additionally validate MP4 container headers incrementally and
//! reclaim already-uploaded `mdat` payload chunks immediately to bound RSS.
//! Unknown-length transfers grow until they need to spill. Disk access runs
//! off the async executor.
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
const MP4_MOOV_LIMIT: u64 = 8 << 20;
const MP4_MAX_BOXES: usize = 10000;
const MAX_MEMORY_SEGMENTS: usize = 4096;
const SEGMENT_META_BYTES: u64 = 128;
const MAX_SEGMENT_META: u64 = (MAX_MEMORY_SEGMENTS.saturating_sub(16) as u64) * SEGMENT_META_BYTES;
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
            Backing::Writable(Memory::new(Arc::new(reservation)))
        } else {
            let store = self.clone();
            Backing::Disk(Arc::new(blocking(move || store.temp()).await?))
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

    fn grow(&self, end: u64) -> bool {
        let cur = self.reserved.load(Ordering::Relaxed);
        if end <= cur {
            return true;
        }
        let b = &self.store.0;
        let next = (cur.saturating_mul(2))
            .max(64 << 10)
            .min(b.per_file)
            .max(end);
        if next > b.per_file || next > isize::MAX as u64 {
            return false;
        }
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

#[derive(Default)]
struct Mp4StreamTracker {
    next_box: u64,
    boxes_seen: usize,
    dims: Option<(u32, u32)>,
    invalid: bool,
}

impl Mp4StreamTracker {
    fn is_discardable(&self, end: u64) -> bool {
        !self.invalid && end <= self.next_box
    }

    fn advance(&mut self, segments: &[Segment], ready: u64, total: u64) {
        let mut h = [0u8; 8];
        while !self.invalid && self.next_box + 8 <= ready {
            if self.boxes_seen >= MP4_MAX_BOXES {
                if self.dims.is_none() {
                    self.invalid = true;
                }
                break;
            }
            if !segments_read_exact(segments, self.next_box, &mut h) {
                break;
            }
            let raw_size = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
            let kind = [h[4], h[5], h[6], h[7]];
            let (size, header) = match raw_size {
                0 => {
                    if self.dims.is_none() {
                        self.invalid = true;
                    }
                    break;
                }
                1 => {
                    if self.next_box + 16 > ready {
                        break;
                    }
                    let mut ext = [0u8; 8];
                    if !segments_read_exact(segments, self.next_box + 8, &mut ext) {
                        break;
                    }
                    (u64::from_be_bytes(ext), 16u64)
                }
                n => (u64::from(n), 8u64),
            };
            let Some(remaining) = total.checked_sub(self.next_box) else {
                if self.dims.is_none() {
                    self.invalid = true;
                }
                break;
            };
            if size < header || size > remaining {
                if self.dims.is_none() {
                    self.invalid = true;
                }
                break;
            }
            let box_end = self.next_box + size;
            if &kind == b"mdat" {
                self.next_box = box_end;
                self.boxes_seen += 1;
            } else if &kind == b"moov" {
                if self.dims.is_some() {
                    self.next_box = box_end;
                    self.boxes_seen += 1;
                    continue;
                }
                if size > MP4_MOOV_LIMIT {
                    self.invalid = true;
                    break;
                }
                if box_end > ready {
                    break;
                }
                let Some(body) = segments_slice_or_copy(
                    segments,
                    self.next_box + header,
                    (size - header) as usize,
                ) else {
                    self.invalid = true;
                    break;
                };
                match crate::media::mp4::parse_movie_dimensions(&body) {
                    Some(dims) => self.dims = Some(dims),
                    None => {
                        self.invalid = true;
                        break;
                    }
                }
                self.next_box = box_end;
                self.boxes_seen += 1;
            } else {
                self.next_box = box_end;
                self.boxes_seen += 1;
            }
        }
    }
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
    stored: u64,
}

impl Memory {
    fn new(reservation: Arc<Reservation>) -> Self {
        Self {
            reservation,
            ready: Vec::new(),
            pending: BTreeMap::new(),
            stored: 0,
        }
    }
}

pub(crate) struct ReadyMemory {
    segments: Vec<Segment>,
    size: u64,
    reservation: Option<Arc<Reservation>>,
    streamed_mp4: Option<Option<(u32, u32)>>,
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
            streamed_mp4: None,
        }
    }

    pub(crate) fn len(&self) -> u64 {
        self.size
    }

    pub(crate) fn streamed_mp4_dimensions(&self) -> Option<Option<(u32, u32)>> {
        self.streamed_mp4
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

#[derive(Default)]
struct ReclaimCursor {
    hint: usize,
    reclaimed: usize,
    taken_until: u64,
    any_reclaimed: bool,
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
                cursor.any_reclaimed = true;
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
        cursor.any_reclaimed = true;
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
) -> Bytes {
    let idx = segments.partition_point(|s| s.end <= offset);
    let first = &segments[idx];
    let rel = (offset - first.start) as usize;
    if first.data.len() - rel >= n {
        return first.data.slice(rel..rel + n);
    }
    let mut out = BytesMut::with_capacity(n);
    let mut remaining = n;
    let mut pos = offset;
    for seg in &segments[idx..] {
        let rel = (pos - seg.start) as usize;
        let take = (seg.data.len() - rel).min(remaining);
        out.extend_from_slice(&seg.data[rel..rel + take]);
        pos += take as u64;
        remaining -= take;
        if remaining == 0 {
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
    Disk(Arc<File>),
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
    shared: bool,
    sealed: bool,
    verified: bool,
    failed: bool,
}
impl State {
    fn check(&self, from: u64, to: u64) -> Result<()> {
        if self.failed
            || self.sealed
            || from < self.ready
            || self.expected.is_some_and(|size| to > size)
            || self.expected.is_none() && from != self.ready
            || self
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
        if let Some((&start, &end)) = self.pending.range(..from).next_back()
            && end == from
        {
            self.pending.remove(&start);
            from = start;
        }
        if let Some(end) = self.pending.remove(&to) {
            to = end;
        }
        if from == self.ready {
            self.ready = to;
            true
        } else {
            self.pending.insert(from, to);
            false
        }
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
impl Drop for Writer {
    fn drop(&mut self) {
        let mut s = self.buffer.0.state.lock();
        if !s.verified {
            s.failed = true;
            drop(s);
            self.buffer.0.changed.notify_waiters();
        }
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
        if !s.shared
            && let Some(expected) = s.expected
            && let Backing::Writable(m) = &mut s.backing
            && m.reservation
                .grow(expected.saturating_add(MAX_SEGMENT_META))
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
        let backing = loop {
            let wait = {
                let mut s = inner.state.lock();
                s.check(offset, end)?;
                let expected = s.expected;
                let fixed = expected.is_some();
                let ready_before = s.ready;
                let State {
                    backing,
                    mp4,
                    cursor,
                    ..
                } = &mut *s;
                match backing {
                    Backing::Writable(m) => {
                        let has_reclaimed = cursor.any_reclaimed;
                        if has_reclaimed && m.ready.len() >= MAX_MEMORY_SEGMENTS {
                            if let Some(tracker) = mp4.as_ref()
                                && !tracker.invalid
                            {
                                let clear_until = cursor.taken_until.min(tracker.next_box);
                                for seg in &mut m.ready {
                                    if seg.end > clear_until {
                                        break;
                                    }
                                    if !seg.data.is_empty() {
                                        seg.data = Bytes::new();
                                    }
                                }
                            }
                            let mut write_idx = 0usize;
                            for read_idx in 0..m.ready.len() {
                                if write_idx > 0
                                    && m.ready[write_idx - 1].data.is_empty()
                                    && m.ready[read_idx].data.is_empty()
                                {
                                    m.ready[write_idx - 1].end = m.ready[read_idx].end;
                                } else {
                                    if write_idx != read_idx {
                                        m.ready.swap(write_idx, read_idx);
                                    }
                                    write_idx += 1;
                                }
                            }
                            if write_idx < m.ready.len() {
                                m.ready.truncate(write_idx);
                                cursor.hint = 0;
                                cursor.reclaimed = 0;
                            }
                            if m.ready.len() >= MAX_MEMORY_SEGMENTS {
                                // If the reader stalled after reclaiming a segment
                                // while thousands of non-empty segments arrived,
                                // merge consecutive non-empty segments pairwise so
                                // metadata stays within MAX_MEMORY_SEGMENTS without
                                // failing the transfer or increasing payload bytes.
                                let mut merged = Vec::with_capacity(m.ready.len().div_ceil(2) + 1);
                                let mut iter = std::mem::take(&mut m.ready).into_iter();
                                while let Some(first) = iter.next() {
                                    if first.data.is_empty() {
                                        merged.push(first);
                                        continue;
                                    }
                                    if let Some(second) = iter.next() {
                                        if second.data.is_empty() {
                                            merged.push(first);
                                            merged.push(second);
                                        } else {
                                            let mut buf = BytesMut::with_capacity(
                                                first.data.len() + second.data.len(),
                                            );
                                            buf.extend_from_slice(&first.data);
                                            buf.extend_from_slice(&second.data);
                                            merged.push(Segment {
                                                start: first.start,
                                                end: second.end,
                                                data: track(buf.freeze(), &m.reservation),
                                            });
                                        }
                                    } else {
                                        merged.push(first);
                                    }
                                }
                                m.ready = merged;
                                cursor.hint = 0;
                                cursor.reclaimed = 0;
                            }
                        }
                        let coalesce = offset == ready_before
                            && data.len() <= COALESCE_LIMIT
                            && m.ready.last().is_some_and(|last| {
                                !last.data.is_empty()
                                    && last.end == offset
                                    && last.data.len() + data.len() <= COALESCE_TARGET
                            });
                        let seg_count = m.ready.len() + m.pending.len() + usize::from(!coalesce);
                        let meta = seg_count.saturating_sub(16) as u64 * SEGMENT_META_BYTES;
                        let target = end.max(expected.unwrap_or(0)).saturating_add(meta);
                        let fits_segs = seg_count <= MAX_MEMORY_SEGMENTS;
                        let fits_budget = (fixed && meta == 0) || m.reservation.grow(target);
                        if fits_segs && fits_budget {
                            m.stored += end - offset;
                            if offset == ready_before {
                                if coalesce {
                                    let last = m.ready.last_mut().unwrap();
                                    let mut combined =
                                        BytesMut::with_capacity(last.data.len() + data.len());
                                    combined.extend_from_slice(&last.data);
                                    combined.extend_from_slice(&data);
                                    last.data = track(combined.freeze(), &m.reservation);
                                    last.end = end;
                                } else {
                                    let tracked = track(data, &m.reservation);
                                    m.ready.push(Segment {
                                        start: offset,
                                        end,
                                        data: tracked,
                                    });
                                }
                                let mut cursor = end;
                                while let Some(entry) = m.pending.first_entry() {
                                    if *entry.key() != cursor {
                                        break;
                                    }
                                    let (seg_start, seg_data) = entry.remove_entry();
                                    let seg_end = seg_start + seg_data.len() as u64;
                                    m.ready.push(Segment {
                                        start: seg_start,
                                        end: seg_end,
                                        data: seg_data,
                                    });
                                    cursor = seg_end;
                                }
                                if let (Some(tracker), Some(total)) = (mp4.as_mut(), expected) {
                                    tracker.advance(&m.ready, cursor, total);
                                }
                                let published = s.publish(offset, end);
                                debug_assert!(published && s.ready == cursor);
                                drop(s);
                                inner.changed.notify_waiters();
                            } else {
                                let tracked = track(data, &m.reservation);
                                m.pending.insert(offset, tracked);
                                let published = s.publish(offset, end);
                                debug_assert!(!published);
                            }
                            return Ok(());
                        }
                        if has_reclaimed {
                            s.failed = true;
                            drop(s);
                            inner.changed.notify_waiters();
                            return Err(Error::network());
                        }
                        break std::mem::take(backing);
                    }
                    Backing::Disk(file) => break Backing::Disk(file.clone()),
                    Backing::Spilling => inner.changed.notified(),
                    _ => return Err(Error::internal()),
                }
            };
            wait.await;
        };
        struct SpillGuard<'a> {
            inner: &'a Inner,
            active: bool,
        }
        impl Drop for SpillGuard<'_> {
            fn drop(&mut self) {
                if self.active {
                    let mut s = self.inner.state.lock();
                    s.failed = true;
                    drop(s);
                    self.inner.changed.notify_waiters();
                }
            }
        }
        let mut guard = SpillGuard {
            inner,
            active: matches!(backing, Backing::Writable(_)),
        };
        let file = blocking(move || {
            let file = match backing {
                Backing::Writable(m) => {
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
                Backing::Disk(f) => f,
                _ => unreachable!(),
            };
            write_file(&file, &data, offset)?;
            Ok(file)
        })
        .await?;
        let mut s = inner.state.lock();
        let finished_spill = if matches!(s.backing, Backing::Spilling) {
            s.backing = Backing::Disk(file);
            guard.active = false;
            true
        } else {
            false
        };
        let checked = s.check(offset, end);
        if checked.is_err() {
            drop(s);
            if finished_spill {
                inner.changed.notify_waiters();
            }
            return checked;
        }
        let published = s.publish(offset, end);
        drop(s);
        if published || finished_spill {
            inner.changed.notify_waiters();
        }
        Ok(())
    }

    pub fn seal(&self) -> Result<u64> {
        let mut s = self.buffer.0.state.lock();
        if s.failed
            || s.sealed
            || !s.pending.is_empty()
            || s.expected.is_some_and(|n| n != s.ready)
            || matches!(s.backing, Backing::Spilling)
        {
            return Err(Error::network());
        }
        if matches!(s.backing, Backing::Writable(_)) {
            let Backing::Writable(m) = std::mem::take(&mut s.backing) else {
                unreachable!()
            };
            debug_assert!(m.pending.is_empty());
            let streamed_mp4 = s.mp4.take().map(|mut tracker| {
                tracker.advance(&m.ready, s.ready, s.ready);
                if tracker.invalid { None } else { tracker.dims }
            });
            s.backing = Backing::Ready(Arc::new(ReadyMemory {
                segments: m.ready,
                size: s.ready,
                reservation: Some(m.reservation),
                streamed_mp4,
            }));
        }
        s.sealed = true;
        s.expected = Some(s.ready);
        let ready = s.ready;
        drop(s);
        self.buffer.0.changed.notify_waiters();
        Ok(ready)
    }

    /// Publish the final byte to Telegram only after all format checks pass.
    pub fn verify(&self) -> Result<()> {
        let mut s = self.buffer.0.state.lock();
        if !s.sealed || s.failed {
            return Err(Error::internal());
        }
        s.verified = true;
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
                sealed: true,
                verified: true,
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
        self.0.state.lock().failed
    }
    pub fn in_memory(&self) -> bool {
        matches!(
            self.0.state.lock().backing,
            Backing::Writable(_) | Backing::Ready(_)
        )
    }
    pub(crate) fn memory(&self) -> Result<Option<Arc<ReadyMemory>>> {
        let s = self.0.state.lock();
        if !s.sealed || s.failed {
            return Err(Error::network());
        }
        match &s.backing {
            Backing::Ready(mem) => Ok(Some(mem.clone())),
            Backing::Disk(_) => Ok(None),
            _ => Err(Error::internal()),
        }
    }
    pub async fn verified(&self) -> Result<()> {
        {
            let s = self.0.state.lock();
            if s.failed {
                return Err(Error::network());
            }
            if s.verified {
                return Ok(());
            }
        }
        loop {
            let ready = self.0.changed.notified();
            {
                let s = self.0.state.lock();
                if s.failed {
                    return Err(Error::network());
                }
                if s.verified {
                    return Ok(());
                }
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
        if s.cursor.any_reclaimed || s.failed {
            return false;
        }
        s.shared = true;
        s.mp4 = None;
        true
    }

    fn try_read_chunk(&self, offset: u64, limit: usize, mode: ReadMode) -> Result<ChunkStep> {
        let mut s = self.0.state.lock();
        if s.failed {
            return Err(Error::network());
        }
        let n = (s.ready.saturating_sub(offset)).min(limit as u64) as usize;
        if n == 0 {
            if s.sealed || limit == 0 {
                return Ok(ChunkStep::Ready(Bytes::new()));
            }
            return Ok(ChunkStep::Wait);
        }
        let State {
            backing,
            mp4,
            cursor,
            shared,
            verified,
            ..
        } = &mut *s;
        let effective = if *shared && matches!(mode, ReadMode::Take) {
            ReadMode::Single
        } else {
            mode
        };
        match backing {
            Backing::Ready(mem) => {
                let bytes = match effective {
                    ReadMode::Exact => {
                        read_segments_exact(&mem.segments, offset, n, mem.reservation.as_ref())
                    }
                    ReadMode::Single => {
                        read_segment_one(&mem.segments, offset, n, &mut cursor.hint)
                    }
                    ReadMode::Take => {
                        if (*verified || mem.streamed_mp4.is_some())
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
                    ReadMode::Exact => {
                        read_segments_exact(&m.ready, offset, n, Some(&m.reservation))
                    }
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
            Backing::Disk(file) => Ok(ChunkStep::Disk(file.clone(), n)),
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
        if !s.sealed || s.failed {
            return Err(Error::network());
        }
        let source = match &s.backing {
            Backing::Ready(mem) => Contents::Memory(mem.clone()),
            Backing::Disk(f) => Contents::Disk(f.clone()),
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
mod tests {
    use super::*;
    use std::time::Duration;
    #[tokio::test]
    async fn out_of_order_ranges_publish_only_the_contiguous_prefix() {
        for disk in [false, true] {
            let mut cfg = Config::fixture();
            if disk {
                cfg.memory_total = 0;
            }
            let store = Store::new(&cfg);
            let writer = store.open(Some(12)).await.unwrap();
            let b = writer.buffer.clone();
            assert_eq!(b.in_memory(), !disk);
            let (left, right) = tokio::join!(
                writer.write(8, "ijkl".into()),
                writer.write(4, "efgh".into())
            );
            left.unwrap();
            right.unwrap();
            assert!(writer.seal().is_err());
            assert!(
                tokio::time::timeout(Duration::from_millis(5), b.chunk(0, CHUNK))
                    .await
                    .is_err()
            );
            writer.write(0, "ab".into()).await.unwrap();
            assert_eq!(b.chunk(0, CHUNK).await.unwrap(), "ab");
            assert!(writer.write(0, "overlap".into()).await.is_err());
            writer.write(2, "cd".into()).await.unwrap();
            assert_eq!(writer.seal().unwrap(), 12);
            let part = b.chunk(1, 10).await.unwrap();
            assert_eq!(part, "bcdefghijk");
            writer.verify().unwrap();
            let mut reader = b.reader().unwrap();
            reader.seek(SeekFrom::End(-3)).unwrap();
            let mut data = String::new();
            reader.read_to_string(&mut data).unwrap();
            assert_eq!(data, "jkl");
            drop((b, writer, reader));
            assert_eq!(store.used(), if disk { 0 } else { 12 });
            drop(part);
            assert_eq!(store.used(), 0);
        }
    }
    #[tokio::test]
    async fn sequential_writes_initialize_only_the_received_prefix() {
        let store = Store::new(&Config::fixture());
        let size = 8 << 20;
        let writer = store.open(Some(size)).await.unwrap();
        let stored = || {
            let state = writer.buffer.0.state.lock();
            let Backing::Writable(memory) = &state.backing else {
                panic!("expected RAM");
            };
            assert!(memory.reservation.reserved() >= size);
            memory.stored
        };
        assert_eq!(store.used(), size);
        assert_eq!(stored(), 0);
        writer.write(0, Bytes::from_static(b"start")).await.unwrap();
        assert_eq!(stored(), 5);
        writer.write(5, Bytes::from_static(b"more")).await.unwrap();
        assert_eq!(stored(), 9);
        assert_eq!(writer.buffer.chunk(0, CHUNK).await.unwrap(), "startmore");
        drop(writer);
        assert_eq!(store.used(), 0);
    }

    #[tokio::test]
    async fn spill_is_anonymous_and_does_not_overcommit() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::fixture();
        cfg.temp_dir = dir.path().display().to_string();
        cfg.memory_file = 16;
        cfg.memory_total = 16;
        let store = Store::new(&cfg);
        let w = store.open(None).await.unwrap();
        w.write(0, "abcdefgh".into()).await.unwrap();
        assert_eq!(store.used(), 16);
        let extra = store.open(Some(1)).await.unwrap();
        assert!(!extra.buffer.in_memory());
        w.write(8, "ijklmnopq".into()).await.unwrap();
        assert_eq!(store.used(), 0);
        assert_eq!(w.seal().unwrap(), 17);
        w.verify().unwrap();
        assert_eq!(w.buffer.chunk(0, CHUNK).await.unwrap(), "abcdefghijklmnopq");
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    }
    #[tokio::test]
    async fn interrupted_writer_releases_all_waiters_even_after_seal() {
        for sealed in [false, true] {
            let w = Store::new(&Config::fixture()).open(Some(2)).await.unwrap();
            let b = w.buffer.clone();
            if sealed {
                w.write(0, "xx".into()).await.unwrap();
                w.seal().unwrap();
            }
            let task = tokio::spawn(async move { b.verified().await });
            tokio::task::yield_now().await;
            drop(w);
            assert!(
                tokio::time::timeout(Duration::from_millis(200), task)
                    .await
                    .unwrap()
                    .unwrap()
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn mp4_streaming_reclaims_mdat_and_still_rejects_invalid_mp4() {
        fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
            [
                &((body.len() + 8) as u32).to_be_bytes(),
                kind.as_slice(),
                body,
            ]
            .concat()
        }
        let mut sample = vec![0u8; 24];
        sample.extend(1080u16.to_be_bytes());
        sample.extend(1920u16.to_be_bytes());
        let stsd = atom(b"stsd", &[vec![0u8; 8], atom(b"avc1", &sample)].concat());
        let moov = atom(
            b"moov",
            &atom(
                b"trak",
                &atom(
                    b"mdia",
                    &[
                        atom(b"hdlr", b"\0\0\0\0\0\0\0\0vide"),
                        atom(b"minf", &atom(b"stbl", &stsd)),
                    ]
                    .concat(),
                ),
            ),
        );
        let ftyp = atom(b"ftyp", b"isom");
        let mdat = atom(b"mdat", &vec![42u8; 64 << 10]);

        for faststart in [true, false] {
            let bytes = if faststart {
                [ftyp.as_slice(), moov.as_slice(), mdat.as_slice()].concat()
            } else {
                [ftyp.as_slice(), mdat.as_slice(), moov.as_slice()].concat()
            };
            let store = Store::new(&Config::fixture());
            let w = store.open(Some(bytes.len() as u64)).await.unwrap();
            w.enable_mp4_streaming();
            let b = w.buffer.clone();
            let mut uploaded = Vec::with_capacity(bytes.len());
            let mut read_off = 0u64;
            let mut write_off = 0u64;
            let hold = bytes.len().saturating_sub(1024) as u64;

            for chunk in bytes.chunks(8192) {
                w.write(write_off, Bytes::copy_from_slice(chunk))
                    .await
                    .unwrap();
                write_off += chunk.len() as u64;
                while read_off < write_off.min(hold) {
                    let take = b
                        .take_chunk(read_off, (write_off.min(hold) - read_off) as usize)
                        .await
                        .unwrap();
                    read_off += take.len() as u64;
                    uploaded.extend_from_slice(&take);
                }
            }
            // Before seal(), at least some mdat segments were already cleared in RAM.
            {
                let s = b.0.state.lock();
                let Backing::Writable(m) = &s.backing else {
                    panic!("expected Writable");
                };
                assert!(
                    m.ready.iter().any(|seg| seg.data.is_empty()),
                    "expected in-flight mdat reclamation (faststart={faststart})"
                );
            }
            w.seal().unwrap();
            assert_eq!(
                crate::media::mp4::dimensions(&b).await.unwrap(),
                (1080, 1920)
            );
            w.verify().unwrap();
            while read_off < bytes.len() as u64 {
                let take = b.take_chunk(read_off, 8192).await.unwrap();
                read_off += take.len() as u64;
                uploaded.extend_from_slice(&take);
            }
            assert_eq!(uploaded, bytes);
            // Post-seal take_chunk also cleared the remaining segments.
            {
                let s = b.0.state.lock();
                let Backing::Ready(mem) = &s.backing else {
                    panic!("expected Ready");
                };
                assert!(mem.segments.iter().all(|seg| seg.data.is_empty()));
            }
            drop((b, w));
            assert_eq!(store.used(), 0);
        }

        // Corrupt MP4 (missing moov) must still fail validation cleanly.
        let bad = [ftyp.as_slice(), mdat.as_slice()].concat();
        let store = Store::new(&Config::fixture());
        let w = store.open(Some(bad.len() as u64)).await.unwrap();
        w.enable_mp4_streaming();
        w.write(0, Bytes::from(bad)).await.unwrap();
        w.seal().unwrap();
        assert!(crate::media::mp4::dimensions(&w.buffer).await.is_err());
    }

    #[tokio::test]
    async fn tiny_chunks_coalesce_and_excess_segments_spill_cleanly() {
        let store = Store::new(&Config::fixture());
        let w = store.open(None).await.unwrap();
        let mut expected = Vec::new();
        for i in 0..3000u64 {
            let chunk = format!("{i:08}");
            expected.extend_from_slice(chunk.as_bytes());
            w.write(i * 8, Bytes::from(chunk)).await.unwrap();
        }
        // Coalescing collapses 3000 tiny 8-byte chunks into a handful of segments in RAM.
        {
            let s = w.buffer.0.state.lock();
            let Backing::Writable(m) = &s.backing else {
                panic!("expected Writable after coalescing");
            };
            assert!(
                m.ready.len() < 16,
                "expected coalesced segments, got {}",
                m.ready.len()
            );
        }
        assert_eq!(w.seal().unwrap(), expected.len() as u64);
        w.verify().unwrap();
        assert_eq!(
            w.buffer.chunk(0, expected.len()).await.unwrap().as_ref(),
            expected.as_slice()
        );
    }

    #[tokio::test]
    async fn concurrent_range_writers_survive_segment_cap_spill() {
        let mut cfg = Config::fixture();
        // Force a spill once segment metadata grows past the small budget while
        // four range writers are actively writing out-of-order chunks.
        let chunk_size = 16usize;
        let per_worker = 64usize;
        let workers = 4usize;
        let total = (chunk_size * per_worker * workers) as u64;
        cfg.memory_file = total + 64;
        cfg.memory_total = total + 64;
        let store = Store::new(&cfg);
        let w = Arc::new(store.open(Some(total)).await.unwrap());
        let mut expected = vec![0u8; total as usize];
        let mut tasks = Vec::new();
        for worker in 0..workers {
            let w = w.clone();
            let base = worker * per_worker * chunk_size;
            for i in 0..per_worker {
                let off = base + i * chunk_size;
                let fill = ((worker * 67 + i) % 251) as u8;
                expected[off..off + chunk_size].fill(fill);
            }
            tasks.push(tokio::spawn(async move {
                // Write chunks in reverse order so out-of-order pending entries
                // trigger the segment-metadata spill concurrently across workers.
                for i in (0..per_worker).rev() {
                    let off = (base + i * chunk_size) as u64;
                    let fill = ((worker * 67 + i) % 251) as u8;
                    w.write(off, Bytes::from(vec![fill; chunk_size]))
                        .await
                        .unwrap();
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        assert!(!w.buffer.in_memory(), "expected spill to disk");
        assert_eq!(w.seal().unwrap(), total);
        w.verify().unwrap();
        assert_eq!(
            w.buffer.chunk(0, total as usize).await.unwrap().as_ref(),
            expected.as_slice()
        );
    }

    #[tokio::test]
    async fn shared_buffer_disables_reclaim_for_concurrent_readers_and_rejects_late_share_after_reclaim()
     {
        let data = crate::media::mp4::fixture(64 << 10);
        let total = data.len() as u64;
        let store = Store::new(&Config::fixture());

        // Case 1: sharing before any chunk is reclaimed lets two concurrent
        // take_chunk consumers read every byte cleanly and verify MP4 dimensions.
        let w = store.open(Some(total)).await.unwrap();
        w.enable_mp4_streaming();
        assert!(w.buffer.try_share());
        w.write(0, Bytes::from(data.clone())).await.unwrap();
        w.seal().unwrap();
        assert_eq!(
            crate::media::mp4::dimensions(&w.buffer).await.unwrap(),
            (1280, 720)
        );
        w.verify().unwrap();
        for _ in 0..2 {
            let mut out = Vec::new();
            let mut off = 0u64;
            while off < total {
                let chunk = w.buffer.take_chunk(off, 8192).await.unwrap();
                out.extend_from_slice(&chunk);
                off += chunk.len() as u64;
            }
            assert_eq!(out, data);
        }
        drop(w);
        assert_eq!(store.used(), 0);

        // Case 2: once sole-consumer take_chunk has reclaimed an mdat segment,
        // try_share must refuse late joiners instead of handing them missing bytes.
        let w2 = store.open(Some(total)).await.unwrap();
        w2.enable_mp4_streaming();
        w2.write(0, Bytes::from(data.clone())).await.unwrap();
        let mut off = 0u64;
        while off < total {
            let chunk = w2.buffer.take_chunk(off, 8192).await.unwrap();
            off += chunk.len() as u64;
        }
        assert!(!w2.buffer.try_share());
        drop(w2);
        assert_eq!(store.used(), 0);
    }

    #[tokio::test]
    async fn tight_budget_mp4_streaming_spills_instead_of_failing_after_reclamation() {
        let data = crate::media::mp4::fixture(256 << 10);
        let total = data.len() as u64;
        // Budget fits the payload itself, but NOT worst-case segment metadata.
        let mut cfg = Config::fixture();
        cfg.memory_file = total + 128;
        cfg.memory_total = total + 128;
        let store = Store::new(&cfg);
        let w = store.open(Some(total)).await.unwrap();
        // enable_mp4_streaming must decline destructive reclamation when
        // metadata headroom does not fit in the tight budget.
        w.enable_mp4_streaming();
        // Feed >30 distinct chunks (>COALESCE_LIMIT each so they do not coalesce)
        // while reading concurrently via take_chunk; metadata growth must spill cleanly.
        let step = COALESCE_LIMIT + 1;
        let mut off = 0usize;
        let mut read_off = 0u64;
        let mut collected = Vec::new();
        while off < data.len() {
            let end = (off + step).min(data.len());
            w.write(off as u64, Bytes::copy_from_slice(&data[off..end]))
                .await
                .unwrap();
            off = end;
            while read_off < off as u64 {
                let chunk = w.buffer.take_chunk(read_off, step).await.unwrap();
                collected.extend_from_slice(&chunk);
                read_off += chunk.len() as u64;
            }
        }
        assert!(
            !w.buffer.in_memory(),
            "expected clean disk spill on tight budget"
        );
        assert_eq!(w.seal().unwrap(), total);
        assert_eq!(
            crate::media::mp4::dimensions(&w.buffer).await.unwrap(),
            (1280, 720)
        );
        w.verify().unwrap();
        assert_eq!(collected, data);
        drop(w);
        assert_eq!(store.used(), 0);
    }

    #[tokio::test]
    async fn mp4_reclamation_compacts_non_empty_segments_when_reader_stalls_past_segment_cap() {
        let step = COALESCE_LIMIT + 1;
        // Enough payload for > MAX_MEMORY_SEGMENTS non-coalescing chunks.
        let payload_len = step * (MAX_MEMORY_SEGMENTS + 32);
        let data = crate::media::mp4::fixture(payload_len);
        let total = data.len() as u64;
        let mut cfg = Config::fixture();
        cfg.memory_file = total + MAX_SEGMENT_META + (1 << 20);
        cfg.memory_total = cfg.memory_file;
        let store = Store::new(&cfg);
        let w = store.open(Some(total)).await.unwrap();
        w.enable_mp4_streaming();

        let mut off = 0usize;
        let mut read_off = 0u64;
        let mut collected = Vec::new();
        // Write and consume the first 8 chunks so an early mdat segment is reclaimed.
        for _ in 0..8 {
            let end = (off + step).min(data.len());
            w.write(off as u64, Bytes::copy_from_slice(&data[off..end]))
                .await
                .unwrap();
            off = end;
            while read_off < off as u64 {
                let chunk = w.buffer.take_chunk(read_off, step).await.unwrap();
                collected.extend_from_slice(&chunk);
                read_off += chunk.len() as u64;
            }
        }
        assert!(w.buffer.0.state.lock().cursor.any_reclaimed);

        // Now stall the reader completely while writing > MAX_MEMORY_SEGMENTS chunks.
        while off < data.len() {
            let end = (off + step).min(data.len());
            w.write(off as u64, Bytes::copy_from_slice(&data[off..end]))
                .await
                .unwrap();
            off = end;
        }
        assert_eq!(w.seal().unwrap(), total);
        assert_eq!(
            crate::media::mp4::dimensions(&w.buffer).await.unwrap(),
            (1280, 720)
        );
        w.verify().unwrap();
        while read_off < total {
            let chunk = w.buffer.take_chunk(read_off, 64 << 10).await.unwrap();
            collected.extend_from_slice(&chunk);
            read_off += chunk.len() as u64;
        }
        assert_eq!(collected, data);
        drop(w);
        assert_eq!(store.used(), 0);
    }

    #[tokio::test]
    async fn mp4_reclamation_handles_many_mdat_boxes_split_into_header_and_payload_chunks() {
        // Construct a valid MP4 with 2,100 mdat boxes (> MAX_MEMORY_SEGMENTS / 2),
        // writing each box as a separate header chunk + payload chunk while streaming
        // through take_chunk, followed by the moov box at the end.
        let base = crate::media::mp4::fixture(64);
        // Extract ftyp (first box) and moov (last box) from the standard fixture.
        let ftyp_len = u32::from_be_bytes(base[0..4].try_into().unwrap()) as usize;
        let ftyp = &base[..ftyp_len];
        let mut pos = ftyp_len;
        let mut moov = Vec::new();
        while pos + 8 <= base.len() {
            let sz = u32::from_be_bytes(base[pos..pos + 4].try_into().unwrap()) as usize;
            if &base[pos + 4..pos + 8] == b"moov" {
                moov.extend_from_slice(&base[pos..pos + sz]);
            }
            pos += sz;
        }
        assert!(!moov.is_empty());

        let mdat_count = MAX_MEMORY_SEGMENTS / 2 + 64;
        let payload_len = COALESCE_LIMIT + 1;
        let box_size = (8 + payload_len) as u32;
        let mut mdat_hdr = [0u8; 8];
        mdat_hdr[..4].copy_from_slice(&box_size.to_be_bytes());
        mdat_hdr[4..8].copy_from_slice(b"mdat");
        let payload = vec![0xABu8; payload_len];

        let total = ftyp.len() as u64 + (mdat_count as u64) * (box_size as u64) + moov.len() as u64;
        let mut cfg = Config::fixture();
        cfg.memory_file = total + MAX_SEGMENT_META + (1 << 20);
        cfg.memory_total = cfg.memory_file;
        let store = Store::new(&cfg);
        let w = store.open(Some(total)).await.unwrap();
        w.enable_mp4_streaming();

        let mut off = 0u64;
        let mut read_off = 0u64;
        w.write(off, Bytes::copy_from_slice(ftyp)).await.unwrap();
        off += ftyp.len() as u64;
        for _ in 0..mdat_count {
            w.write(off, Bytes::copy_from_slice(&mdat_hdr))
                .await
                .unwrap();
            off += 8;
            w.write(off, Bytes::copy_from_slice(&payload))
                .await
                .unwrap();
            off += payload_len as u64;
            while read_off < off {
                let chunk = w.buffer.take_chunk(read_off, 64 << 10).await.unwrap();
                read_off += chunk.len() as u64;
            }
        }
        w.write(off, Bytes::copy_from_slice(&moov)).await.unwrap();
        off += moov.len() as u64;
        assert_eq!(off, total);
        while read_off < total {
            let chunk = w.buffer.take_chunk(read_off, 64 << 10).await.unwrap();
            read_off += chunk.len() as u64;
        }
        assert_eq!(w.seal().unwrap(), total);
        assert_eq!(
            crate::media::mp4::dimensions(&w.buffer).await.unwrap(),
            (1280, 720)
        );
        w.verify().unwrap();
        drop(w);
        assert_eq!(store.used(), 0);
    }
}
