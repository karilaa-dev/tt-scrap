pub mod mp4;
pub(crate) mod redirects;
use crate::model::Kind;

pub fn detect(bytes: &[u8], kind: Kind) -> Option<&'static str> {
    Some(match bytes {
        [0xff, 0xd8, 0xff, ..] => "image/jpeg",
        b if b.starts_with(b"\x89PNG\r\n\x1a\n") => "image/png",
        b if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP") => "image/webp",
        b if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") => "image/gif",
        b if b.starts_with(b"II*\0") || b.starts_with(b"MM\0*") => "image/tiff",
        b if b.starts_with(b"BM") => "image/bmp",
        b if b.len() >= 12 && &b[4..8] == b"ftyp" => match &b[8..12] {
            b"avif" | b"avis" => "image/avif",
            b"heic" | b"heix" | b"hevc" | b"hevx" | b"heim" | b"heis" => "image/heic",
            b"mif1" | b"msf1" => "image/heif",
            _ if kind == Kind::Audio => "audio/mp4",
            _ => "video/mp4",
        },
        b if b.len() >= 3 && (b.starts_with(b"ID3") || b[0] == 255 && b[1] & 224 == 224) => {
            "audio/mpeg"
        }
        b if b.starts_with(b"OggS") => "audio/ogg",
        _ => return None,
    })
}

pub fn filename(name: &str, mime: &str) -> String {
    let ext = match mime.split(';').next().unwrap_or("") {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/heic" => "heic",
        "image/heif" => "heif",
        "image/avif" => "avif",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        "video/mp4" => "mp4",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "audio/ogg" => "ogg",
        _ => return name.into(),
    };
    let stem = name.rsplit_once('.').map_or(name, |(base, _)| base);
    format!("{stem}.{ext}")
}

#[derive(Clone)]
pub struct MediaFile {
    pub data: crate::spool::Buffer,
    pub filename: String,
    pub mime: &'static str,
    pub size: u64,
}

mod images;
pub(crate) use images::PreparedImage;
pub use images::{Mode, Processor};
