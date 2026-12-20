//! Header-first decoding and conversion. CPU work runs on the blocking pool.
//! Both admission permits move into the job, so cancellation cannot release
//! capacity while a codec is still holding its working memory.
use super::{MediaFile, detect, filename};
use crate::{
    Config, Error, Result,
    model::Kind,
    spool::{Buffer, Reader, ReadyMemory},
};
use fast_image_resize::{
    FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
    images::{Image, ImageRef},
};
use image::{
    DynamicImage, GenericImageView, ImageDecoder, ImageFormat, ImageReader, Limits, Rgb, RgbImage,
    metadata::Orientation,
};
use std::{
    borrow::Cow,
    cell::RefCell,
    io::{BufReader, Cursor, Read, Seek, SeekFrom},
    sync::Arc,
};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use zune_core::{
    bytestream::ZCursor,
    colorspace::ColorSpace,
    options::{DecoderOptions, JpegScale},
};

const MAX_PIXELS: u64 = 100_000_000;
const PHOTO_LIMIT: u64 = 10 << 20;
const UNIT: u64 = 4096;

thread_local! {
    // Reuse fast_image_resize scratch buffers on blocking worker threads.
    static RESIZER: RefCell<Resizer> = RefCell::new(Resizer::new());
}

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
        // For in-memory non-HEIF images, header inspection touches only a few
        // hundred bytes in RAM; run it inline to eliminate a blocking-pool hop.
        let (slot, file, info) = match file.data.memory()? {
            Some(mem) if !is_heif_prefix(&mem) => {
                let info = Info::read_memory(&mem, file.size, mode)?;
                (slot, file, info)
            }
            _ => tokio::task::spawn_blocking(move || {
                let info = Info::read(&file, mode)?;
                Ok::<_, Error>((slot, file, info))
            })
            .await
            .map_err(|_| invalid())??,
        };
        // An image larger than the budget gets the entire pool exclusively.
        let need = units(info.cost).min(self.capacity);
        let permit = match self.memory.clone().try_acquire_many_owned(need) {
            Ok(permit) => permit,
            Err(_) => self
                .memory
                .clone()
                .acquire_many_owned(need)
                .await
                .map_err(|_| Error::internal())?,
        };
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

fn is_heif_prefix(mem: &ReadyMemory) -> bool {
    let mut prefix = [0u8; 12];
    let n = mem.len().min(12) as usize;
    if n < 12 || !mem.read_exact_at(0, &mut prefix) {
        return false;
    }
    &prefix[4..8] == b"ftyp"
        && matches!(
            &prefix[8..12],
            b"avif"
                | b"avis"
                | b"heic"
                | b"heix"
                | b"hevc"
                | b"hevx"
                | b"heim"
                | b"heis"
                | b"mif1"
                | b"msf1"
        )
}

struct Info {
    width: u32,
    height: u32,
    mime: &'static str,
    format: Option<ImageFormat>,
    pass: bool,
    cost: u64,
}

fn jpeg_dimensions_slice(data: &[u8]) -> Option<(u32, u32, bool)> {
    let mut i = 2usize;
    for _ in 0..1024 {
        let mut marker = [*data.get(i)?, *data.get(i + 1)?];
        i += 2;
        if marker[0] != 255 {
            return None;
        }
        while marker[1] == 255 {
            marker[1] = *data.get(i)?;
            i += 1;
        }
        if matches!(marker[1], 0xd9 | 0xda) {
            return None;
        }
        let len_bytes = data.get(i..i + 2)?;
        i += 2;
        let length = usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]).checked_sub(2)?);
        if matches!(marker[1], 0xc0..=0xc2) {
            if length < 5 {
                return None;
            }
            let body = data.get(i..i + 5)?;
            return Some((
                u16::from_be_bytes([body[3], body[4]]).into(),
                u16::from_be_bytes([body[1], body[2]]).into(),
                marker[1] == 0xc2,
            ));
        }
        i = i.checked_add(length)?;
    }
    None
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

fn limits(max: u64) -> Limits {
    let mut limits = Limits::default();
    limits.max_alloc = Some(max);
    limits.max_image_width = Some(MAX_PIXELS as u32);
    limits.max_image_height = Some(MAX_PIXELS as u32);
    limits
}

fn image_reader(reader: Reader, format: ImageFormat, max: u64) -> ImageReader<BufReader<Reader>> {
    let mut input = ImageReader::with_format(BufReader::new(reader), format);
    input.limits(limits(max));
    input
}

struct HeaderMeta<'a> {
    width: u32,
    height: u32,
    mime: &'static str,
    format: Option<ImageFormat>,
    native: bool,
    progressive: bool,
    prefix: &'a [u8],
}

enum Decoded {
    VerifiedPass,
    Rgb { image: RgbImage, target: (u32, u32) },
    Dynamic(DynamicImage),
}

impl Info {
    fn build(meta: HeaderMeta<'_>, size: u64, mode: Mode) -> Result<Self> {
        let HeaderMeta {
            width,
            height,
            mime,
            format,
            native,
            progressive,
            prefix,
        } = meta;
        let pixels = u64::from(width) * u64::from(height);
        if pixels == 0 || pixels > MAX_PIXELS {
            return Err(invalid());
        }
        let pass = match mode {
            Mode::Photo => {
                native
                    && size <= PHOTO_LIMIT
                    && width + height <= 10_000
                    && width.max(height) <= 20 * width.min(height)
            }
            Mode::Thumbnail => mime == "image/jpeg" && width.max(height) <= 320 && size < 200_000,
            Mode::Document => false,
        };
        let decode = match mime {
            "image/jpeg" if progressive => 20,
            "image/jpeg" | "image/webp" if native => 8,
            "image/png"
                if prefix.get(24).is_some_and(|b| *b <= 8) && prefix.get(28) == Some(&0) =>
            {
                4
            }
            _ => 16,
        };
        let mut cost = decode * pixels + size.saturating_mul(2).min(i64::MAX as u64);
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

    fn read_memory(mem: &ReadyMemory, size: u64, mode: Mode) -> Result<Self> {
        let mut prefix = [0u8; 32];
        let n = mem.len().min(32) as usize;
        if !mem.read_exact_at(0, &mut prefix[..n]) {
            return Err(invalid());
        }
        let mime = detect(&prefix[..n], Kind::Image)
            .filter(|s| s.starts_with("image/"))
            .ok_or_else(invalid)?;
        let format = image::guess_format(&prefix[..n]).map_err(|_| invalid())?;
        let mut native = matches!(mime, "image/jpeg" | "image/png" | "image/webp");
        let mut progressive = false;
        let single = mem.as_single_slice();
        let (width, height) = match format {
            ImageFormat::Jpeg => {
                let (w, h, p) = if let Some(slice) = single {
                    jpeg_dimensions_slice(slice).ok_or_else(invalid)?
                } else {
                    let head = mem
                        .slice_or_copy(0, mem.len().min(65536) as usize)
                        .ok_or_else(invalid)?;
                    match jpeg_dimensions_slice(&head) {
                        Some(v) => v,
                        None => {
                            let full = mem
                                .slice_or_copy(0, mem.len() as usize)
                                .ok_or_else(invalid)?;
                            jpeg_dimensions_slice(&full).ok_or_else(invalid)?
                        }
                    }
                };
                progressive = p;
                (w, h)
            }
            ImageFormat::Png => {
                let data = match single {
                    Some(slice) => Cow::Borrowed(slice),
                    None => mem
                        .slice_or_copy(0, mem.len() as usize)
                        .ok_or_else(invalid)?,
                };
                let decoder = image::codecs::png::PngDecoder::new(Cursor::new(data.as_ref()))
                    .map_err(|_| invalid())?;
                native = !decoder.is_apng().map_err(|_| invalid())?;
                decoder.dimensions()
            }
            ImageFormat::WebP => {
                let data = match single {
                    Some(slice) => Cow::Borrowed(slice),
                    None => mem
                        .slice_or_copy(0, mem.len() as usize)
                        .ok_or_else(invalid)?,
                };
                let decoder = image::codecs::webp::WebPDecoder::new(Cursor::new(data.as_ref()))
                    .map_err(|_| invalid())?;
                native = !decoder.has_animation();
                decoder.dimensions()
            }
            f => {
                let data = match single {
                    Some(slice) => Cow::Borrowed(slice),
                    None => mem
                        .slice_or_copy(0, mem.len() as usize)
                        .ok_or_else(invalid)?,
                };
                let mut reader = ImageReader::with_format(Cursor::new(data.as_ref()), f);
                reader.limits(limits(MAX_PIXELS * 8));
                reader.into_dimensions().map_err(|_| invalid())?
            }
        };
        Self::build(
            HeaderMeta {
                width,
                height,
                mime,
                format: Some(format),
                native,
                progressive,
                prefix: &prefix[..n],
            },
            size,
            mode,
        )
    }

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
        Self::build(
            HeaderMeta {
                width,
                height,
                mime,
                format,
                native,
                progressive,
                prefix: &prefix[..n],
            },
            file.size,
            mode,
        )
    }

    /// Direct zero-copy zune-jpeg path: single header parse, zero read_to_end
    /// copy, and native scaled-IDCT decoding (1/8..1/2) when downscaling for
    /// thumbnails or oversized photos.
    fn decode_jpeg(&self, data: &Buffer, mode: Mode) -> Result<Decoded> {
        let owned_mem = data.memory()?;
        let bytes: Cow<'_, [u8]> = if let Some(mem) = &owned_mem {
            if let Some(slice) = mem.as_single_slice() {
                Cow::Borrowed(slice)
            } else {
                mem.slice_or_copy(0, mem.len() as usize)
                    .ok_or_else(invalid)?
            }
        } else {
            let mut reader = data.reader()?;
            let mut raw = Vec::new();
            reader.read_to_end(&mut raw).map_err(|_| invalid())?;
            Cow::Owned(raw)
        };
        let options = DecoderOptions::default()
            .set_strict_mode(false)
            .set_max_width(MAX_PIXELS as usize)
            .set_max_height(MAX_PIXELS as usize)
            .jpeg_set_out_colorspace(ColorSpace::RGB);
        let mut decoder = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(&*bytes), options);
        decoder.decode_headers().map_err(|_| invalid())?;
        if decoder.dimensions() != Some((self.width as usize, self.height as usize)) {
            return Err(invalid());
        }
        if self.pass {
            decoder.decode().map_err(|_| invalid())?;
            return Ok(Decoded::VerifiedPass);
        }
        let orientation = decoder
            .exif()
            .and_then(|exif| Orientation::from_exif_chunk(exif))
            .unwrap_or(Orientation::NoTransforms);
        let swapped = matches!(
            orientation,
            Orientation::Rotate90
                | Orientation::Rotate270
                | Orientation::Rotate90FlipH
                | Orientation::Rotate270FlipH
        );
        let (ow, oh) = if swapped {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        };
        let target = output_size(ow, oh, mode);
        let (need_w, need_h) = if swapped {
            (target.1 as usize, target.0 as usize)
        } else {
            (target.0 as usize, target.1 as usize)
        };
        let mut decoded: Option<(u32, u32, Vec<u8>)> = None;
        if need_w < self.width as usize || need_h < self.height as usize {
            for scale in [
                JpegScale::Eighth,
                JpegScale::Quarter,
                JpegScale::ThreeEighths,
                JpegScale::Half,
            ] {
                if let Some((sw, sh)) = decoder.scaled_dimensions(scale)
                    && sw >= need_w
                    && sh >= need_h
                    && let Some(buf_len) = decoder.scaled_output_buffer_size(scale)
                {
                    let mut out = vec![0u8; buf_len];
                    match decoder.decode_scaled_into(scale, &mut out) {
                        Ok(()) => {
                            decoded = Some((sw as u32, sh as u32, out));
                            break;
                        }
                        Err(zune_jpeg::errors::DecodeErrors::Unsupported(_)) => break,
                        Err(_) => return Err(invalid()),
                    }
                }
            }
        }
        let (dec_w, dec_h, raw) = match decoded {
            Some(v) => v,
            None => {
                let raw = decoder.decode().map_err(|_| invalid())?;
                (self.width, self.height, raw)
            }
        };
        let mut rgb = RgbImage::from_raw(dec_w, dec_h, raw).ok_or_else(invalid)?;
        if orientation != Orientation::NoTransforms {
            let mut dyn_img = DynamicImage::ImageRgb8(rgb);
            dyn_img.apply_orientation(orientation);
            rgb = dyn_img.into_rgb8();
        }
        Ok(Decoded::Rgb { image: rgb, target })
    }

    fn decode(&self, data: &Buffer, mode: Mode) -> Result<Decoded> {
        if self.format == Some(ImageFormat::Jpeg) {
            return self.decode_jpeg(data, mode);
        }
        let Some(format) = self.format else {
            let reader = data.reader()?;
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
                .map(|rgba| Decoded::Dynamic(DynamicImage::ImageRgba8(rgba)))
                .ok_or_else(invalid);
        };
        if let Some(mem) = data.memory()?
            && let Some(slice) = mem.as_single_slice()
        {
            let mut reader = ImageReader::with_format(Cursor::new(slice), format);
            reader.limits(limits(self.cost.max(1 << 20)));
            let mut decoder = reader.into_decoder().map_err(|_| invalid())?;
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
            return Ok(Decoded::Dynamic(image));
        }
        let reader = data.reader()?;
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
        Ok(Decoded::Dynamic(image))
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
    let count = pixels.len() / 4;
    for i in 0..count {
        let src = 4 * i;
        let dst = 3 * i;
        let a = u32::from(pixels[src + 3]);
        if a == 255 {
            pixels[dst] = pixels[src];
            pixels[dst + 1] = pixels[src + 1];
            pixels[dst + 2] = pixels[src + 2];
        } else if a == 0 {
            pixels[dst] = 255;
            pixels[dst + 1] = 255;
            pixels[dst + 2] = 255;
        } else {
            let inv = 255 * (255 - a) + 128;
            for c in 0..3 {
                let x = u32::from(pixels[src + c]) * a + inv;
                pixels[dst + c] = ((x + (x >> 8)) >> 8) as u8;
            }
        }
    }
    pixels.truncate(count * 3);
    RgbImage::from_raw(w, h, pixels).expect("RGB buffer length")
}

fn scale(image: RgbImage, w: u32, h: u32, filter: FilterType) -> Result<RgbImage> {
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
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(filter));
    RESIZER
        .with(|cell| cell.borrow_mut().resize(&input, &mut output, &options))
        .map_err(|_| invalid())?;
    RgbImage::from_raw(w, h, output.into_vec()).ok_or_else(invalid)
}
fn finish_rgb(image: RgbImage, (w, h): (u32, u32), mode: Mode) -> Result<RgbImage> {
    let (pw, ph) = padded_size(w, h, mode);
    let filter = if mode == Mode::Thumbnail {
        FilterType::Box
    } else {
        FilterType::Bilinear
    };
    let image = scale(image, w, h, filter)?;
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
    let decoded = info.decode(&file.data, mode)?;
    if cancel.is_cancelled() {
        return Err(Error::timeout());
    }
    if info.pass {
        file.filename = filename(&file.filename, info.mime);
        file.mime = info.mime;
        return Ok(file);
    }
    let mut rgb = match decoded {
        Decoded::VerifiedPass => unreachable!(),
        Decoded::Rgb { image, target } => finish_rgb(image, target, mode)?,
        Decoded::Dynamic(image) => {
            let target = output_size(image.width(), image.height(), mode);
            finish_rgb(opaque(image), target, mode)?
        }
    };
    let (limit, mut quality) = match mode {
        Mode::Thumbnail => (199999, 80),
        Mode::Photo => (PHOTO_LIMIT, 85),
        Mode::Document => (u64::MAX, 85),
    };
    let (init_w, init_h) = rgb.dimensions();
    let init_cap = match mode {
        Mode::Thumbnail => (init_w as usize)
            .saturating_mul(init_h as usize)
            .checked_div(4)
            .unwrap_or(8 << 10)
            .clamp(4 << 10, 48 << 10),
        _ => (init_w as usize)
            .saturating_mul(init_h as usize)
            .checked_div(4)
            .unwrap_or(16 << 10)
            .clamp(16 << 10, 512 << 10),
    };
    let mut encoded = Vec::with_capacity(init_cap);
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
                data: Buffer::from_bytes(encoded),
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
                FilterType::Bilinear,
            )?;
        }
    }
    Err(invalid())
}
#[cfg(test)]
#[path = "image_tests.rs"]
mod tests;
