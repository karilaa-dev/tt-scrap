//! Header-first decoding and conversion. CPU work runs on the blocking pool.
// Both admission permits move into the job, so cancellation cannot release
//! capacity while a codec is still holding its working memory.
use super::{MediaFile, detect, filename};
use crate::{
    Config, Error, Result,
    model::Kind,
    spool::{Buffer, Reader},
};
use fast_image_resize::{
    FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
    images::{Image, ImageRef},
};
use image::{
    DynamicImage, GenericImageView, ImageDecoder, ImageFormat, ImageReader, Limits, Rgb, RgbImage,
};
use std::{
    io::{BufReader, Read, Seek, SeekFrom},
    sync::Arc,
};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

const MAX_PIXELS: u64 = 100_000_000;
const PHOTO_LIMIT: u64 = 10 << 20;
const UNIT: u64 = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Photo,
    Thumbnail,
    Document,
}
fn invalid() -> Error {
    Error::new(
        "image_conversion_failed",
        "Unsupported or corrupt Telegram photo",
        502,
    )
}
fn units(bytes: u64) -> u32 {
    bytes.div_ceil(UNIT).clamp(1, u32::MAX as u64) as u32
}

pub struct Processor {
    slots: Arc<Semaphore>,
    memory: Arc<Semaphore>,
    capacity: u32,
}
impl Processor {
    pub fn new(cfg: &Config) -> Self {
        let capacity = units(cfg.image_memory);
        Self {
            slots: Arc::new(Semaphore::new(cfg.image_workers)),
            memory: Arc::new(Semaphore::new(capacity as usize)),
            capacity,
        }
    }
    pub async fn prepare(&self, file: MediaFile, mode: Mode) -> Result<MediaFile> {
        let slot = self
            .slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Error::internal())?;
        let (slot, file, info) = tokio::task::spawn_blocking(move || {
            let info = Info::read(&file, mode)?;
            Ok::<_, Error>((slot, file, info))
        })
        .await
        .map_err(|_| invalid())??;
        // An image larger than the budget gets the entire pool exclusively.
        let permit = self
            .memory
            .clone()
            .acquire_many_owned(units(info.cost).min(self.capacity))
            .await
            .map_err(|_| Error::internal())?;
        let cancel = CancellationToken::new();
        let _cancel = cancel.clone().drop_guard();
        tokio::task::spawn_blocking(move || {
            let _guards = (slot, permit);
            convert(file, mode, info, &cancel)
        })
        .await
        .map_err(|_| invalid())?
    }
}

struct Info {
    width: u32,
    height: u32,
    mime: &'static str,
    format: Option<ImageFormat>,
    pass: bool,
    cost: u64,
}

fn jpeg_dimensions(input: &mut (impl Read + Seek)) -> Option<(u32, u32, bool)> {
    input.seek(SeekFrom::Start(2)).ok()?;
    for _ in 0..1024 {
        let mut marker = [0; 2];
        input.read_exact(&mut marker).ok()?;
        if marker[0] != 255 {
            return None;
        }
        while marker[1] == 255 {
            input.read_exact(&mut marker[1..]).ok()?;
        }
        if matches!(marker[1], 0xd9 | 0xda) {
            return None;
        }
        let mut size = [0; 2];
        input.read_exact(&mut size).ok()?;
        let length = u16::from_be_bytes(size).checked_sub(2)?;
        if matches!(marker[1], 0xc0..=0xc2) {
            if length < 5 {
                return None;
            }
            let mut body = [0; 5];
            input.read_exact(&mut body).ok()?;
            return Some((
                u16::from_be_bytes([body[3], body[4]]).into(),
                u16::from_be_bytes([body[1], body[2]]).into(),
                marker[1] == 0xc2,
            ));
        }
        input.seek(SeekFrom::Current(i64::from(length))).ok()?;
    }
    None
}

fn image_reader(reader: Reader, format: ImageFormat, max: u64) -> ImageReader<BufReader<Reader>> {
    let mut input = ImageReader::with_format(BufReader::new(reader), format);
    let mut limits = Limits::default();
    limits.max_alloc = Some(max);
    limits.max_image_width = Some(MAX_PIXELS as u32);
    limits.max_image_height = Some(MAX_PIXELS as u32);
    input.limits(limits);
    input
}

impl Info {
    fn read(file: &MediaFile, mode: Mode) -> Result<Self> {
        let mut r = BufReader::new(file.data.reader()?);
        let mut prefix = [0; 32];
        let n = r.read(&mut prefix).map_err(|_| invalid())?;
        let mime = detect(&prefix[..n], Kind::Image)
            .filter(|s| s.starts_with("image/"))
            .ok_or_else(invalid)?;
        r.rewind().map_err(|_| invalid())?;
        let mut native = matches!(mime, "image/jpeg" | "image/png" | "image/webp");
        let mut progressive = false;
        let format = match mime {
            "image/heic" | "image/heif" | "image/avif" => None,
            _ => Some(image::guess_format(&prefix[..n]).map_err(|_| invalid())?),
        };
        let (width, height) = match format {
            None => {
                let info = heifer::read_info_reader(r).map_err(|_| invalid())?;
                if !info.has_primary_image {
                    return Err(invalid());
                }
                (info.width, info.height)
            }
            Some(ImageFormat::Jpeg) => {
                let (w, h, p) = jpeg_dimensions(&mut r).ok_or_else(invalid)?;
                progressive = p;
                (w, h)
            }
            Some(ImageFormat::Png) => {
                let decoder = image::codecs::png::PngDecoder::new(r).map_err(|_| invalid())?;
                native = !decoder.is_apng().map_err(|_| invalid())?;
                decoder.dimensions()
            }
            Some(ImageFormat::WebP) => {
                let decoder = image::codecs::webp::WebPDecoder::new(r).map_err(|_| invalid())?;
                native = !decoder.has_animation();
                decoder.dimensions()
            }
            Some(f) => image_reader(file.data.reader()?, f, MAX_PIXELS * 8)
                .into_dimensions()
                .map_err(|_| invalid())?,
        };
        let pixels = u64::from(width) * u64::from(height);
        if pixels == 0 || pixels > MAX_PIXELS {
            return Err(invalid());
        }
        let pass = match mode {
            Mode::Photo => {
                native
                    && file.size <= PHOTO_LIMIT
                    && width + height <= 10_000
                    && width.max(height) <= 20 * width.min(height)
            }
            Mode::Thumbnail => {
                mime == "image/jpeg" && width.max(height) <= 320 && file.size < 200_000
            }
            Mode::Document => false,
        };
        let decode = match mime {
            "image/jpeg" if progressive => 20,
            "image/jpeg" | "image/webp" if native => 8,
            "image/png" if prefix[24] <= 8 && prefix[28] == 0 => 4,
            _ => 16,
        };
        let mut cost = decode * pixels + file.size.saturating_mul(2).min(i64::MAX as u64);
        if !pass {
            let (w, h) = output_size(width, height, mode);
            let (w, h) = padded_size(w, h, mode);
            cost += 8 * pixels + u64::from(w) * u64::from(h) * 12;
        }
        Ok(Self {
            width,
            height,
            mime,
            format,
            pass,
            cost,
        })
    }

    fn decode(&self, data: &Buffer) -> Result<DynamicImage> {
        let reader = data.reader()?;
        let Some(format) = self.format else {
            let options = heifer::Options::new()
                .with_max_threads(1)
                .with_max_pixels(MAX_PIXELS)
                .with_max_memory_bytes(self.cost.max(1 << 20))
                .with_fallback_to_coded_color(true);
            let decoded =
                heifer::decode_reader_srgb_rgba8(reader, &options).map_err(|_| invalid())?;
            if (decoded.width, decoded.height) != (self.width, self.height) {
                return Err(invalid());
            }
            return image::RgbaImage::from_raw(decoded.width, decoded.height, decoded.data)
                .map(DynamicImage::ImageRgba8)
                .ok_or_else(invalid);
        };
        let mut decoder = image_reader(reader, format, self.cost.max(1 << 20))
            .into_decoder()
            .map_err(|_| invalid())?;
        if decoder.dimensions() != (self.width, self.height) {
            return Err(invalid());
        }
        let orientation = if self.pass {
            None
        } else {
            decoder.orientation().ok()
        };
        let mut image = DynamicImage::from_decoder(decoder).map_err(|_| invalid())?;
        if let Some(orientation) = orientation {
            image.apply_orientation(orientation);
        }
        Ok(image)
    }
}

fn output_size(w: u32, h: u32, mode: Mode) -> (u32, u32) {
    let (limit, divisor) = match mode {
        Mode::Thumbnail => (320, w.max(h)),
        Mode::Photo => {
            let (pw, ph) = padded_size(w, h, mode);
            (10_000, pw + ph)
        }
        Mode::Document => return (w, h),
    };
    if divisor <= limit {
        return (w, h);
    }
    let scale = |v: u32| ((u64::from(limit) * u64::from(v) / u64::from(divisor)) as u32).max(1);
    (scale(w), scale(h))
}
fn padded_size(w: u32, h: u32, mode: Mode) -> (u32, u32) {
    if mode != Mode::Photo {
        return (w, h);
    }
    (w.max(h.div_ceil(20)), h.max(w.div_ceil(20)))
}
fn opaque(image: DynamicImage) -> RgbImage {
    if !image.color().has_alpha() {
        return image.into_rgb8();
    }
    let (w, h) = image.dimensions();
    // The decoder owns the RGBA allocation. Compact to RGB in place, blending
    // transparent pixels over white before filtering to avoid dark fringes.
    let mut pixels = image.into_rgba8().into_raw();
    for i in 0..pixels.len() / 4 {
        let a = u32::from(pixels[4 * i + 3]);
        for c in 0..3 {
            let v = u32::from(pixels[4 * i + c]);
            pixels[3 * i + c] = ((v * a + 255 * (255 - a) + 127) / 255) as u8;
        }
    }
    pixels.truncate(pixels.len() / 4 * 3);
    RgbImage::from_raw(w, h, pixels).expect("RGB buffer length")
}

fn scale(image: RgbImage, w: u32, h: u32) -> Result<RgbImage> {
    if image.dimensions() == (w, h) {
        return Ok(image);
    }
    let input = ImageRef::new(
        image.width(),
        image.height(),
        image.as_raw(),
        PixelType::U8x3,
    )
    .map_err(|_| invalid())?;
    let mut output = Image::new(w, h, PixelType::U8x3);
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
    Resizer::new()
        .resize(&input, &mut output, &options)
        .map_err(|_| invalid())?;
    RgbImage::from_raw(w, h, output.into_vec()).ok_or_else(invalid)
}
fn pixels(image: DynamicImage, mode: Mode) -> Result<RgbImage> {
    let (w, h) = output_size(image.width(), image.height(), mode);
    let (pw, ph) = padded_size(w, h, mode);
    let image = scale(opaque(image), w, h)?;
    if (w, h) == (pw, ph) {
        return Ok(image);
    }
    let mut padded = RgbImage::from_pixel(pw, ph, Rgb([255; 3]));
    image::imageops::replace(
        &mut padded,
        &image,
        i64::from((pw - w) / 2),
        i64::from((ph - h) / 2),
    );
    Ok(padded)
}
fn convert(
    mut file: MediaFile,
    mode: Mode,
    info: Info,
    cancel: &CancellationToken,
) -> Result<MediaFile> {
    let image = info.decode(&file.data)?;
    if cancel.is_cancelled() {
        return Err(Error::timeout());
    }
    if info.pass {
        file.filename = filename(&file.filename, info.mime);
        file.mime = info.mime;
        return Ok(file);
    }
    let mut rgb = pixels(image, mode)?;
    let (limit, mut quality) = match mode {
        Mode::Thumbnail => (199999, 80),
        Mode::Photo => (PHOTO_LIMIT, 85),
        Mode::Document => (u64::MAX, 85),
    };
    let mut encoded = Vec::new();
    for attempt in 0..4 {
        if cancel.is_cancelled() {
            return Err(Error::timeout());
        }
        encoded.clear();
        let (w, h) = rgb.dimensions();
        jpeg_encoder::Encoder::new(&mut encoded, quality)
            .encode(
                rgb.as_raw(),
                w.try_into().map_err(|_| invalid())?,
                h.try_into().map_err(|_| invalid())?,
                jpeg_encoder::ColorType::Rgb,
            )
            .map_err(|_| invalid())?;
        if encoded.len() as u64 <= limit {
            let mime = "image/jpeg";
            return Ok(MediaFile {
                size: encoded.len() as u64,
                data: Buffer::from_bytes(encoded.into_boxed_slice()),
                mime,
                filename: filename(&file.filename, mime),
            });
        }
        quality = 75;
        if (1..3).contains(&attempt) {
            let f = (limit as f64 / encoded.len() as f64).sqrt() * 0.95;
            rgb = scale(
                rgb,
                ((w as f64 * f) as u32).max(1),
                ((h as f64 * f) as u32).max(1),
            )?;
        }
    }
    Err(invalid())
}
#[cfg(test)]
#[path = "image_tests.rs"]
mod tests;
