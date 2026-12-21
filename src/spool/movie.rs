//! Only discard a segment after parsing every MP4 header it contains. Once a
//! movie is found, continue scanning box boundaries for the reclaim cursor.
use super::{Segment, segments_read_exact, segments_slice_or_copy};
use crate::media::mp4::{MAX_BOXES, MOOV_LIMIT, parse_movie_dimensions};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Movie {
    #[default]
    Unparsed,
    Dimensions(u32, u32),
    Invalid,
}

#[derive(Default)]
pub(super) struct Mp4StreamTracker {
    next_box: u64,
    boxes_seen: usize,
    movie: Movie,
}

impl Mp4StreamTracker {
    // A skipped box extending past the ready prefix (usually mdat) means
    // waiting for the movie could block the upload until the end of the file.
    pub(super) fn preview(&self, ready: u64) -> Option<Movie> {
        if self.movie == Movie::Unparsed && self.next_box > ready {
            return None;
        }
        Some(self.movie)
    }

    pub(super) fn is_discardable(&self, end: u64) -> bool {
        self.movie != Movie::Invalid && end <= self.next_box
    }

    pub(super) fn finish(mut self, segments: &[Segment], total: u64) -> Movie {
        self.advance(segments, total, total);
        match self.movie {
            Movie::Unparsed => Movie::Invalid,
            movie => movie,
        }
    }

    // Like the seekable parser, accept the first complete movie. Malformed
    // data after it stops reclamation without invalidating known dimensions.
    fn stop(&mut self) {
        if self.movie == Movie::Unparsed {
            self.movie = Movie::Invalid;
        }
    }

    pub(super) fn advance(&mut self, segments: &[Segment], ready: u64, total: u64) {
        let mut h = [0u8; 8];
        while self.movie != Movie::Invalid && ready.saturating_sub(self.next_box) >= 8 {
            if self.boxes_seen >= MAX_BOXES {
                self.stop();
                break;
            }
            if !segments_read_exact(segments, self.next_box, &mut h) {
                break;
            }
            let (size, header) = match u32::from_be_bytes(h[..4].try_into().unwrap()) {
                0 => {
                    self.stop();
                    break;
                }
                1 => {
                    let mut ext = [0u8; 8];
                    if ready - self.next_box < 16
                        || !segments_read_exact(segments, self.next_box + 8, &mut ext)
                    {
                        break;
                    }
                    (u64::from_be_bytes(ext), 16u64)
                }
                n => (u64::from(n), 8u64),
            };
            if size < header || size > total.saturating_sub(self.next_box) {
                self.stop();
                break;
            }
            let box_end = self.next_box + size;
            if &h[4..] == b"moov" && self.movie == Movie::Unparsed {
                if size > MOOV_LIMIT {
                    self.stop();
                    break;
                }
                if box_end > ready {
                    break;
                }
                let Some((width, height)) = segments_slice_or_copy(
                    segments,
                    self.next_box + header,
                    (size - header) as usize,
                )
                .and_then(|body| parse_movie_dimensions(&body)) else {
                    self.stop();
                    break;
                };
                self.movie = Movie::Dimensions(width, height);
            }
            self.next_box = box_end;
            self.boxes_seen += 1;
        }
    }
}
