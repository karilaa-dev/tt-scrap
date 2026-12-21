//! Seek over media data and read at most 8 MiB of movie metadata. The video
//! sample entry describes the encoded dimensions, even for rotated tracks.
use crate::{
    Error, Result,
    spool::{Buffer, Movie, ReadyMemory},
};
use std::io::{Read, Seek, SeekFrom};

pub(crate) const MOOV_LIMIT: u64 = 8 << 20;
pub(crate) const MAX_BOXES: usize = 10000;
type Dimensions = (u32, u32);

fn invalid() -> Error {
    Error::new(
        "upstream_network_error",
        "Upstream MP4 is invalid or incomplete",
        502,
    )
}

pub async fn dimensions(buffer: &Buffer) -> Result<Dimensions> {
    // In-memory MP4 validation scans a handful of box headers without blocking
    // I/O, avoiding blocking-pool hops on the critical video delivery path.
    if let Some(mem) = buffer.memory()? {
        return match mem.movie {
            Movie::Unparsed => read_memory(&mem).ok_or_else(invalid),
            Movie::Dimensions(width, height) => Ok((width, height)),
            Movie::Invalid => Err(invalid()),
        };
    }
    let reader = buffer.reader()?;
    tokio::task::spawn_blocking(move || read(reader).ok_or_else(invalid))
        .await
        .map_err(|_| Error::internal())?
}

fn read_memory(mem: &ReadyMemory) -> Option<Dimensions> {
    let total = mem.len();
    let mut offset = 0u64;
    let mut h = [0u8; 8];
    for _ in 0..MAX_BOXES {
        if !mem.read_exact_at(offset, &mut h) {
            return None;
        }
        let movie = &h[4..8] == b"moov";
        let (size, header) = match u32::from_be_bytes([h[0], h[1], h[2], h[3]]) {
            0 => return None,
            1 => {
                if !mem.read_exact_at(offset.checked_add(8)?, &mut h) {
                    return None;
                }
                (u64::from_be_bytes(h), 16u64)
            }
            n => (u64::from(n), 8u64),
        };
        if size < header || size > total.checked_sub(offset)? {
            return None;
        }
        if movie {
            if size > MOOV_LIMIT {
                return None;
            }
            let data = mem.slice_or_copy(offset + header, (size - header) as usize)?;
            return movie_dimensions(&data);
        }
        offset += size;
    }
    None
}

fn read(mut file: impl Read + Seek) -> Option<Dimensions> {
    let total = file.seek(SeekFrom::End(0)).ok()?;
    let mut offset = 0;
    let mut h = [0; 8];
    for _ in 0..MAX_BOXES {
        file.seek(SeekFrom::Start(offset)).ok()?;
        file.read_exact(&mut h).ok()?;
        let movie = &h[4..8] == b"moov";
        let (size, header) = match u32::from_be_bytes(h[..4].try_into().ok()?) {
            0 => return None,
            1 => {
                file.read_exact(&mut h).ok()?;
                (u64::from_be_bytes(h), 16)
            }
            n => (u64::from(n), 8),
        };
        if size < header || size > total.checked_sub(offset)? {
            return None;
        }
        if movie {
            if size > MOOV_LIMIT {
                return None;
            }
            let mut data = vec![0; (size - header) as usize];
            file.read_exact(&mut data).ok()?;
            return movie_dimensions(&data);
        }
        offset += size;
    }
    None
}

#[derive(Clone, Copy)]
struct Atom<'a> {
    kind: &'a [u8],
    body: &'a [u8],
}

#[derive(Clone, Copy)]
struct BoxIter<'a> {
    data: &'a [u8],
}

impl<'a> Iterator for BoxIter<'a> {
    type Item = Atom<'a>;
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.data.is_empty() {
            return None;
        }
        let kind = &self.data[4..8];
        let (size, header) =
            match u32::from_be_bytes([self.data[0], self.data[1], self.data[2], self.data[3]]) {
                0 => (self.data.len(), 8),
                1 => (
                    u64::from_be_bytes(self.data[8..16].try_into().unwrap()) as usize,
                    16,
                ),
                n => (n as usize, 8),
            };
        let body = &self.data[header..size];
        self.data = &self.data[size..];
        Some(Atom { kind, body })
    }
}

/// Validate all sibling box headers without heap allocation, then iterate them.
fn boxes(mut data: &[u8]) -> Option<BoxIter<'_>> {
    let orig = data;
    let mut count = 0usize;
    while !data.is_empty() {
        if count >= MAX_BOXES {
            return None;
        }
        data.get(4..8)?;
        let (size, header) = match u32::from_be_bytes([data[0], data[1], data[2], data[3]]) {
            0 => (data.len(), 8),
            1 => (
                usize::try_from(u64::from_be_bytes(data.get(8..16)?.try_into().ok()?)).ok()?,
                16,
            ),
            n => (n as usize, 8),
        };
        data.get(header..size)?;
        data = &data[size..];
        count += 1;
    }
    Some(BoxIter { data: orig })
}

fn samples(data: &[u8]) -> Option<Option<Dimensions>> {
    for table in boxes(data)?.filter(|v| v.kind == b"stbl") {
        for description in boxes(table.body)?.filter(|v| v.kind == b"stsd") {
            let Some(entries) = description.body.get(8..) else {
                continue;
            };
            for entry in boxes(entries)? {
                if !matches!(
                    entry.kind,
                    b"avc1"
                        | b"avc3"
                        | b"hvc1"
                        | b"hev1"
                        | b"hvc2"
                        | b"av01"
                        | b"mp4v"
                        | b"encv"
                        | b"bvc1"
                        | b"dvhe"
                        | b"dvh1"
                ) {
                    continue;
                }
                if let Some(&[a, b, c, d]) = entry.body.get(24..28) {
                    let w = u16::from_be_bytes([a, b]);
                    let h = u16::from_be_bytes([c, d]);
                    if w > 0 && h > 0 {
                        return Some(Some((w.into(), h.into())));
                    }
                }
            }
        }
    }
    Some(None)
}

pub(crate) fn parse_movie_dimensions(data: &[u8]) -> Option<Dimensions> {
    movie_dimensions(data)
}

fn movie_dimensions(data: &[u8]) -> Option<Dimensions> {
    for track in boxes(data)?.filter(|v| v.kind == b"trak") {
        for media in boxes(track.body)?.filter(|v| v.kind == b"mdia") {
            let children = boxes(media.body)?;
            if !children
                .into_iter()
                .any(|v| v.kind == b"hdlr" && v.body.get(8..12) == Some(b"vide"))
            {
                continue;
            }
            for info in children.filter(|v| v.kind == b"minf") {
                if let Some(dimensions) = samples(info.body)? {
                    return Some(dimensions);
                }
            }
        }
    }
    None
}

#[cfg(test)]
pub fn fixture(extra: usize) -> Vec<u8> {
    fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        [
            &((body.len() + 8) as u32).to_be_bytes(),
            kind.as_slice(),
            body,
        ]
        .concat()
    }
    let mut sample = vec![0; 24];
    sample.extend(1280u16.to_be_bytes());
    sample.extend(720u16.to_be_bytes());
    let description = atom(b"stsd", &[vec![0; 8], atom(b"avc1", &sample)].concat());
    let info = atom(b"minf", &atom(b"stbl", &description));
    let handler = atom(b"hdlr", b"\0\0\0\0\0\0\0\0vide");
    let movie = atom(
        b"moov",
        &atom(b"trak", &atom(b"mdia", &[handler, info].concat())),
    );
    [
        atom(b"ftyp", b"isom"),
        atom(b"mdat", &vec![17; extra]),
        movie,
    ]
    .concat()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    #[test]
    fn skip_mdat_and_reject_spoofed_or_truncated_video() {
        let mut movie = fixture(200_000);
        assert_eq!(read(Cursor::new(&movie)), Some((1280, 720)));
        assert!(read(Cursor::new(&movie[..movie.len() - 1])).is_none());
        let idx = movie.windows(4).position(|s| s == b"vide").unwrap();
        movie[idx..idx + 4].copy_from_slice(b"soun");
        assert!(read(Cursor::new(&movie)).is_none());
        for i in 0..=16 {
            let mut invalid = vec![0u8; 16];
            invalid[..4].copy_from_slice(&(i as u32).to_be_bytes());
            invalid[4..8].copy_from_slice(b"moov");
            assert!(read(Cursor::new(invalid)).is_none());
        }
    }
}
