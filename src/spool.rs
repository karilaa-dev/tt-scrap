//! Parallel downloads publish only a contiguous prefix. A known-size transfer
//! reserves its entire buffer up front. Unknown-length transfers grow until
//! they need to spill. Disk access runs off the async executor.
use crate::{Config, Error, Result};
use bytes::Bytes;
use parking_lot::Mutex;
use std::{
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
        let mut memory = Memory {
            store: self.clone(),
            reserved: 0,
            data: Vec::new(),
        };
        let backing = if memory.reserve(size.unwrap_or(0)) {
            Backing::Writable(memory)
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

// Bytes::from_owner keeps this reservation alive through all zero-copy
// response slices, even when the original download has already been dropped.
struct Memory {
    store: Store,
    reserved: u64,
    data: Vec<u8>,
}
impl Memory {
    fn reserve(&mut self, new: u64) -> bool {
        let b = &self.store.0;
        if new > b.per_file || new > isize::MAX as u64 {
            return false;
        }
        let delta = new - self.reserved;
        if b.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                v.checked_add(delta).filter(|n| *n <= b.max)
            })
            .is_err()
        {
            return false;
        }
        // Reserve capacity without touching the entire allocation before
        // the first packet. A failed allocation uses the same disk path
        // as a full budget. The reservation follows the memory until Drop.
        self.reserved = new;
        self.data
            .try_reserve_exact(new as usize - self.data.len())
            .is_ok()
    }
    fn grow(&mut self, end: u64) -> bool {
        if end <= self.reserved {
            return true;
        }
        let next = (self.reserved.saturating_mul(2))
            .max(64 << 10)
            .min(self.store.0.per_file)
            .max(end);
        self.reserve(next)
    }
}
impl AsRef<[u8]> for Memory {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}
impl Drop for Memory {
    fn drop(&mut self) {
        self.store
            .0
            .used
            .fetch_sub(self.reserved, Ordering::Relaxed);
    }
}

#[derive(Default)]
enum Backing {
    #[default]
    Spilling,
    Writable(Memory),
    Ready(Bytes),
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
    pub async fn write(&self, offset: u64, data: Bytes) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let inner = &self.buffer.0;
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(Error::network)?;
        let backing = {
            let mut s = inner.state.lock();
            s.check(offset, end)?;
            let fixed = s.expected.is_some();
            match &mut s.backing {
                Backing::Writable(m) => {
                    if fixed || m.grow(end) {
                        let start = offset as usize;
                        // The sequential path writes each byte just once. Only
                        // an out-of-order range can leave an unfilled gap.
                        if start >= m.data.len() {
                            m.data.resize(start, 0);
                            m.data.extend_from_slice(&data);
                        } else {
                            // check() ruled out overlapping a published range,
                            // so this entire write fits in a preceding gap.
                            m.data[start..end as usize].copy_from_slice(&data);
                        }
                        if s.publish(offset, end) {
                            inner.changed.notify_waiters();
                        }
                        return Ok(());
                    }
                    std::mem::take(&mut s.backing)
                }
                Backing::Disk(file) => Backing::Disk(file.clone()),
                _ => return Err(Error::internal()),
            }
        };
        let file = blocking(move || {
            let file = match backing {
                Backing::Writable(m) => {
                    let f = m.store.temp()?;
                    write_file(&f, &m.data, 0)?;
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
        if matches!(s.backing, Backing::Spilling) {
            s.backing = Backing::Disk(file);
        }
        s.check(offset, end)?;
        if s.publish(offset, end) {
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
            s.backing = Backing::Ready(Bytes::from_owner(m));
        }
        s.sealed = true;
        s.expected = Some(s.ready);
        self.buffer.0.changed.notify_waiters();
        Ok(s.ready)
    }
    /// Publish the final byte to Telegram only after all format checks pass.
    pub fn verify(&self) -> Result<()> {
        let mut s = self.buffer.0.state.lock();
        if !s.sealed || s.failed {
            return Err(Error::internal());
        }
        s.verified = true;
        self.buffer.0.changed.notify_waiters();
        Ok(())
    }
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
                backing: Backing::Ready(data),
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
    pub async fn verified(&self) -> Result<()> {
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
    pub async fn chunk(&self, offset: u64, limit: usize) -> Result<Bytes> {
        loop {
            let ready = self.0.changed.notified();
            let disk = {
                let s = self.0.state.lock();
                if s.failed {
                    return Err(Error::network());
                }
                let n = (s.ready.saturating_sub(offset)).min(limit as u64) as usize;
                if n == 0 {
                    if s.sealed || limit == 0 {
                        return Ok(Bytes::new());
                    }
                    None
                } else {
                    let start = offset as usize;
                    match &s.backing {
                        Backing::Ready(data) => return Ok(data.slice(start..start + n)),
                        Backing::Writable(m) => {
                            return Ok(Bytes::copy_from_slice(&m.data[start..start + n]));
                        }
                        Backing::Disk(file) => Some((file.clone(), n)),
                        Backing::Spilling => None,
                    }
                }
            };
            if let Some((file, n)) = disk {
                return blocking(move || {
                    let mut data = vec![0; n];
                    let read = read_file(&file, &mut data, offset)?;
                    if read == 0 {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                    data.truncate(read);
                    Ok(Bytes::from(data))
                })
                .await;
            }
            ready.await;
        }
    }
    /// Independent cursor for blocking image and container parsers.
    pub fn reader(&self) -> Result<Reader> {
        let s = self.0.state.lock();
        if !s.sealed || s.failed {
            return Err(Error::network());
        }
        let source = match &s.backing {
            Backing::Ready(b) => Contents::Memory(b.clone()),
            Backing::Disk(f) => Contents::Disk(f.clone()),
            _ => return Err(Error::internal()),
        };
        Ok(Reader {
            source,
            position: 0,
            size: s.ready,
        })
    }
}
enum Contents {
    Memory(Bytes),
    Disk(Arc<File>),
}
pub struct Reader {
    source: Contents,
    position: u64,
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
            Contents::Memory(b) => {
                let start = self.position as usize;
                output[..n].copy_from_slice(&b[start..start + n]);
                n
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
        let initialized = || {
            let state = writer.buffer.0.state.lock();
            let Backing::Writable(memory) = &state.backing else {
                panic!("expected RAM");
            };
            assert!(memory.data.capacity() >= size as usize);
            memory.data.len()
        };
        assert_eq!(store.used(), size);
        assert_eq!(initialized(), 0);
        writer.write(0, Bytes::from_static(b"start")).await.unwrap();
        assert_eq!(initialized(), 5);
        writer.write(5, Bytes::from_static(b"more")).await.unwrap();
        assert_eq!(initialized(), 9);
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
}
