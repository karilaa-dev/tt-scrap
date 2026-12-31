//! Seek over media data and read at most 8 MiB of movie metadata. A valid
//! video can have an ambiguous display size. Never guess a preview for it.
use crate::{
    Error, Result,
    spool::{Buffer, Movie, ReadyMemory},
};
use std::io::{Read, Seek, SeekFrom};

pub(crate) const MOOV_LIMIT: u64 = 8 << 20;
pub(crate) const MAX_BOXES: usize = 10000;
type Dimensions = (u32, u32);
// Downloaded uses a zero pair for absent dimensions. Invalid media is still
// rejected separately, before the upload can commit.
const UNKNOWN: Dimensions = (0, 0);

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

pub(crate) struct VideoInfo {
    pub dimensions: Dimensions,
    pub duration_seconds: Option<u32>,
}

/// Inspect a bounded fast-start prefix. An incomplete movie is inconclusive.
pub(crate) fn prefix_info(bytes: &[u8]) -> Option<VideoInfo> {
    let movie = read_movie(std::io::Cursor::new(bytes))?;
    Some(VideoInfo {
        dimensions: movie_dimensions(&movie)?,
        duration_seconds: movie_duration(&movie),
    })
}

fn movie_duration(movie: &[u8]) -> Option<u32> {
    let header = boxes(movie)?.find(|atom| atom.kind == b"mvhd")?.body;
    // Version 1 widens the timestamps and duration to 64 bits. All ones
    // is the ISO BMFF sentinel for an unknown duration in either version.
    let (start, ticks) = match header.first()? {
        0 => {
            let n = u32::from_be_bytes(header.get(16..20)?.try_into().ok()?);
            (12, u64::from((n != u32::MAX).then_some(n)?))
        }
        1 => {
            let n = u64::from_be_bytes(header.get(24..32)?.try_into().ok()?);
            (20, (n != u64::MAX).then_some(n)?)
        }
        _ => return None,
    };
    let scale = u32::from_be_bytes(header.get(start..start + 4)?.try_into().ok()?);
    if scale == 0 || ticks == 0 {
        return None;
    }
    ticks.div_ceil(u64::from(scale)).try_into().ok()
}

fn read(file: impl Read + Seek) -> Option<Dimensions> {
    movie_dimensions(&read_movie(file)?)
}

fn read_movie(mut file: impl Read + Seek) -> Option<Vec<u8>> {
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
            return Some(data);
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

// Track headers store an unrotated 16.16 display size and a transform.
// Accept orthogonal rotations/reflections. Omit ambiguous scaling, cropping
// and non-square pixels instead of treating encoded pixels as display units.
fn display_size(track: &[u8], encoded: Dimensions) -> Option<Dimensions> {
    let mut headers = boxes(track)?.filter(|v| v.kind == b"tkhd");
    let Some(header) = headers.next() else {
        return Some(encoded);
    };
    if headers.next().is_some() {
        return None;
    }
    let start = match header.body.first()? {
        0 => 40,
        1 => 52,
        _ => return None,
    };
    let values: &[[u8; 4]; 11] = header
        .body
        .get(start..start + 44)?
        .as_chunks()
        .0
        .try_into()
        .ok()?;
    let [a, b, u, c, d, v, _, _, scale, w, h] = values.map(i32::from_be_bytes);
    if (u, v, scale) != (0, 0, 1 << 30)
        || (w as u32, h as u32) != (encoded.0 << 16, encoded.1 << 16)
    {
        return None;
    }
    match (
        a.unsigned_abs(),
        b.unsigned_abs(),
        c.unsigned_abs(),
        d.unsigned_abs(),
    ) {
        (65536, 0, 0, 65536) => Some(encoded),
        (0, 65536, 65536, 0) => Some((encoded.1, encoded.0)),
        _ => None,
    }
}

fn sample_size(entry: Atom<'_>) -> Option<Dimensions> {
    let [a, b, c, d] = *entry.body.get(24..28)? else {
        return None;
    };
    let w = u16::from_be_bytes([a, b]);
    let h = u16::from_be_bytes([c, d]);
    if w == 0 || h == 0 {
        return None;
    }
    if let Some(extra) = entry.body.get(78..) {
        for ext in boxes(extra)? {
            match ext.kind {
                b"clap" => return None,
                b"pasp"
                    if ext.body.len() != 8
                        || ext.body[..4] != ext.body[4..]
                        || ext.body[..4] == [0; 4] =>
                {
                    return None;
                }
                _ => {}
            }
        }
    }
    Some((w.into(), h.into()))
}

fn samples(data: &[u8]) -> Option<Option<Dimensions>> {
    let mut found = None;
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
                if entry.body.len() < 28 {
                    continue;
                }
                let size = sample_size(entry).unwrap_or(UNKNOWN);
                if found.is_some_and(|previous| previous != size) {
                    return Some(Some(UNKNOWN));
                }
                found = Some(size);
            }
        }
    }
    Some(found)
}

pub(crate) fn parse_movie_dimensions(data: &[u8]) -> Option<Dimensions> {
    movie_dimensions(data)
}

fn movie_dimensions(data: &[u8]) -> Option<Dimensions> {
    let mut found = None;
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
                    if found.is_some() {
                        return Some(UNKNOWN);
                    }
                    found = Some(display_size(track.body, dimensions).unwrap_or(UNKNOWN));
                }
            }
        }
    }
    found
}

#[cfg(test)]
fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    [
        &((body.len() + 8) as u32).to_be_bytes(),
        kind.as_slice(),
        body,
    ]
    .concat()
}

#[cfg(test)]
pub fn fixture(extra: usize) -> Vec<u8> {
    video_fixture(extra, 1280, 720, false)
}

#[cfg(test)]
pub fn video_fixture(extra: usize, width: u16, height: u16, faststart: bool) -> Vec<u8> {
    video_with_track_header(extra, width, height, faststart, Vec::new())
}

#[cfg(test)]
pub fn rotated_fixture(extra: usize) -> Vec<u8> {
    let one = 1_i32 << 16;
    let mut header = vec![0; 40];
    for value in [0, one, 0, -one, 0, 0, 0, 0, 1 << 30, 640 << 16, 360 << 16] {
        header.extend(value.to_be_bytes());
    }
    video_with_track_header(extra, 640, 360, false, atom(b"tkhd", &header))
}

#[cfg(test)]
fn video_with_track_header(
    extra: usize,
    width: u16,
    height: u16,
    faststart: bool,
    mut track: Vec<u8>,
) -> Vec<u8> {
    let mut sample = vec![0; 24];
    sample.extend(width.to_be_bytes());
    sample.extend(height.to_be_bytes());
    let description = atom(b"stsd", &[vec![0; 8], atom(b"avc1", &sample)].concat());
    let info = atom(b"minf", &atom(b"stbl", &description));
    let handler = atom(b"hdlr", b"\0\0\0\0\0\0\0\0vide");
    track.extend(atom(b"mdia", &[handler, info].concat()));
    let movie = atom(b"moov", &atom(b"trak", &track));
    let mut atoms = [
        atom(b"ftyp", b"isom"),
        atom(b"mdat", &vec![17; extra]),
        movie,
    ];
    if faststart {
        atoms.swap(1, 2);
    }
    atoms.concat()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn movie_duration_checks_timescale_versions_and_unknown_length() {
        let header = |version, scale: u32, ticks: u64| {
            let mut body = vec![0; if version == 1 { 20 } else { 12 }];
            body[0] = version;
            body.extend(scale.to_be_bytes());
            if version == 1 {
                body.extend(ticks.to_be_bytes());
            } else {
                body.extend((ticks as u32).to_be_bytes());
            }
            atom(b"mvhd", &body)
        };
        for version in [0, 1] {
            assert_eq!(movie_duration(&header(version, 1000, 8709)), Some(9));
            assert_eq!(movie_duration(&header(version, 1000, 9000)), Some(9));
            assert_eq!(movie_duration(&header(version, 1000, u64::MAX)), None);
            assert_eq!(movie_duration(&header(version, 0, 42)), None);
            assert_eq!(movie_duration(&header(version, 1000, 0)), None);
        }
        assert_eq!(movie_duration(&header(2, 1000, 10)), None);
        assert_eq!(movie_duration(&atom(b"mvhd", &[0; 10])), None);
        let mut prefix = video_fixture(100_000, 720, 1280, true);
        // This fixture starts with a 12-byte ftyp followed by moov.
        let duration = header(1, 1000, 8709);
        let size = u32::from_be_bytes(prefix[12..16].try_into().unwrap());
        prefix[12..16].copy_from_slice(&(size + duration.len() as u32).to_be_bytes());
        prefix.splice(20..20, duration);
        let info = prefix_info(&prefix[..65536]).unwrap();
        assert_eq!(info.dimensions, (720, 1280));
        assert_eq!(info.duration_seconds, Some(9));
        assert!(prefix_info(&prefix[..32]).is_none());
    }

    #[test]
    fn track_rotation_and_ambiguous_display_sizes() {
        let movie = video_fixture(0, 1280, 720, false);
        let start = movie.windows(4).position(|tag| tag == b"trak").unwrap() + 4;
        let track = &movie[start..];
        let with_header = |version: u8, matrix: [i32; 4], w: i32| {
            let [a, b, c, d] = matrix;
            let mut header = vec![0; if version == 1 { 52 } else { 40 }];
            header[0] = version;
            for value in [a, b, 0, c, d, 0, 0, 0, 1 << 30, w << 16, 720 << 16] {
                header.extend(value.to_be_bytes());
            }
            let data = [atom(b"tkhd", &header), track.to_vec()].concat();
            movie_dimensions(&atom(b"trak", &data))
        };
        let one = 1 << 16;
        assert_eq!(with_header(0, [one, 0, 0, one], 1280), Some((1280, 720)));
        assert_eq!(with_header(1, [0, one, -one, 0], 1280), Some((720, 1280)));
        assert_eq!(with_header(0, [0, -one, one, 0], 1280), Some((720, 1280)));
        assert_eq!(with_header(0, [one, 0, 0, one], 720), Some(UNKNOWN));
        assert_eq!(with_header(0, [one, one, 0, one], 1280), Some(UNKNOWN));
        let multi = [atom(b"trak", track), atom(b"trak", track)].concat();
        assert_eq!(movie_dimensions(&multi), Some(UNKNOWN));
    }

    #[test]
    fn non_square_pixels_do_not_supply_a_preview_size() {
        let mut sample = vec![0; 78];
        sample[24..28].copy_from_slice(&[5, 0, 2, 208]);
        sample.extend(atom(b"pasp", &[0, 0, 0, 4, 0, 0, 0, 3]));
        assert_eq!(
            sample_size(Atom {
                kind: b"avc1",
                body: &sample
            }),
            None
        );
        *sample.last_mut().unwrap() = 4;
        assert_eq!(
            sample_size(Atom {
                kind: b"avc1",
                body: &sample
            }),
            Some((1280, 720))
        );
    }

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
