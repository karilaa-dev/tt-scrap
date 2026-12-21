use super::*;
use crate::spool::Store;
use image::{Rgba, RgbaImage};
use std::io::Cursor;

fn file(bytes: impl Into<bytes::Bytes>) -> MediaFile {
    let bytes = bytes.into();
    MediaFile {
        size: bytes.len() as u64,
        data: Buffer::from_bytes(bytes),
        mime: "image/jpeg",
        filename: "test.jpg".into(),
    }
}
fn decode(file: &MediaFile) -> DynamicImage {
    ImageReader::new(BufReader::new(file.data.reader().unwrap()))
        .with_guessed_format()
        .unwrap()
        .decode()
        .unwrap()
}
fn png(w: u32, h: u32) -> Vec<u8> {
    let mut bytes = Cursor::new(Vec::new());
    RgbaImage::from_pixel(w, h, Rgba([255, 0, 0, 255]))
        .write_to(&mut bytes, ImageFormat::Png)
        .unwrap();
    bytes.into_inner()
}

#[tokio::test]
async fn heic_avif_grid_and_animation_use_real_decoder_from_disk_and_ram() {
    let mut cfg = Config::fixture();
    cfg.memory_total = 0;
    let store = Store::new(&cfg);
    let processor = Processor::new(&cfg);
    for (label, bytes) in [
        (
            "heic",
            include_bytes!("../../tests/fixtures/media/sample.heic").as_slice(),
        ),
        (
            "avif",
            include_bytes!("../../tests/fixtures/media/sample.avif").as_slice(),
        ),
        (
            "grid",
            include_bytes!("../../tests/fixtures/media/grid.avif").as_slice(),
        ),
        (
            "animated png",
            include_bytes!("../../tests/fixtures/media/animated.png").as_slice(),
        ),
        (
            "animated webp",
            include_bytes!("../../tests/fixtures/media/animated.webp").as_slice(),
        ),
    ] {
        for disk in [true, false] {
            let mut src = file(bytes);
            if disk {
                let w = store.open(Some(src.size)).await.unwrap();
                w.write(0, bytes.into()).await.unwrap();
                w.seal().unwrap();
                w.verify().unwrap();
                src.data = w.buffer.clone();
                assert!(!src.data.in_memory());
            }
            let prepared = processor
                .prepare(src, Mode::Photo)
                .await
                .unwrap_or_else(|e| panic!("{label} disk={disk} failed: {e}"));
            assert_eq!(prepared.mime, "image/jpeg");
            let image = decode(&prepared);
            assert!(image.width() > 0 && image.height() > 0);
            if label.starts_with("animated") {
                assert_eq!(image.dimensions(), (16, 12));
                let p = image.get_pixel(8, 6);
                assert!(p[0] > 195 && p[2] < 45, "{label} first frame must be red");
            }
        }
    }
}

#[tokio::test]
async fn fitting_photos_keep_exact_bytes_and_documents_retain_full_dimensions() {
    let p = Processor::new(&Config::fixture());
    let webp = include_bytes!("../../tests/fixtures/media/static.webp").as_slice();
    let out = p.prepare(file(webp), Mode::Photo).await.unwrap();
    assert_eq!(
        (out.mime, out.filename.as_str()),
        ("image/webp", "test.webp")
    );
    assert_eq!(out.data.chunk(0, webp.len()).await.unwrap().as_ref(), webp);
    let doc = p.prepare(file(webp), Mode::Document).await.unwrap();
    assert_eq!(doc.mime, "image/jpeg");
    let doc = decode(&doc);
    assert_eq!(doc.dimensions(), (400, 301));
    assert!(doc.get_pixel(0, 0).0.iter().all(|v| *v > 240));
    let input = png(1000, 10);
    for (mode, dims) in [
        (Mode::Photo, (1000, 50)),
        (Mode::Document, (1000, 10)),
        (Mode::Thumbnail, (320, 3)),
    ] {
        let out = p.prepare(file(input.clone()), mode).await.unwrap();
        assert_eq!(out.mime, "image/jpeg");
        assert_eq!(decode(&out).dimensions(), dims);
    }
}

#[tokio::test]
async fn fragmented_signature_and_whole_image_follow_the_same_output_policy() {
    let cfg = Config::fixture();
    let store = Store::new(&cfg);
    let processor = Processor::new(&cfg);
    let bytes = bytes::Bytes::from(png(16, 12));
    let writer = store.open(Some(bytes.len() as u64)).await.unwrap();
    // Out-of-order writes force distinct segments across the PNG signature.
    writer.write(1, bytes.slice(1..)).await.unwrap();
    writer.write(0, bytes.slice(..1)).await.unwrap();
    writer.seal().unwrap();
    writer.verify().unwrap();
    let mut split = file(bytes.clone());
    split.data = writer.buffer.clone();
    assert!(
        split
            .data
            .memory()
            .unwrap()
            .unwrap()
            .as_single_slice()
            .is_none()
    );
    for mode in [Mode::Photo, Mode::Document, Mode::Thumbnail] {
        let whole = processor.prepare(file(bytes.clone()), mode).await.unwrap();
        let segmented = processor.prepare(split.clone(), mode).await.unwrap();
        assert_eq!((whole.mime, whole.size), (segmented.mime, segmented.size));
        assert_eq!(
            whole.data.chunk(0, whole.size as usize).await.unwrap(),
            segmented
                .data
                .chunk(0, segmented.size as usize)
                .await
                .unwrap()
        );
        if mode == Mode::Photo {
            assert!(segmented.data.same(&split.data));
            assert_eq!(segmented.mime, "image/png");
        }
    }
}

#[tokio::test]
async fn corrupt_images_and_cancelled_waiters_release_permits() {
    let mut cfg = Config::fixture();
    cfg.image_workers = 1;
    cfg.image_memory = 4096;
    let processor = Processor::new(&cfg);
    assert!(
        processor
            .prepare(file(vec![255, 216, 255, 0, 0]), Mode::Photo)
            .await
            .is_err()
    );
    let busy = processor.memory.acquire().await.unwrap();
    {
        let task = processor.prepare(file(png(50, 20)), Mode::Thumbnail);
        tokio::pin!(task);
        assert!(futures_util::poll!(&mut task).is_pending());
        assert_eq!(processor.slots.available_permits(), 0);
    }
    drop(busy);
    assert_eq!(processor.slots.available_permits(), 1);
    assert_eq!(processor.memory.available_permits(), 1);
}
#[test]
fn flatten_transparency_and_keep_photo_limits() {
    let src = RgbaImage::from_raw(3, 1, vec![0, 0, 0, 0, 255, 0, 0, 128, 5, 6, 7, 255]).unwrap();
    let out = opaque(DynamicImage::ImageRgba8(src));
    assert_eq!(out.as_raw(), &[255, 255, 255, 255, 127, 127, 5, 6, 7]);
    assert_eq!(output_size(8000, 12000, Mode::Photo), (4000, 6000));
    assert_eq!(padded_size(1000, 20, Mode::Photo), (1000, 50));
}

#[tokio::test]
async fn jpeg_exif_orientation_applied_to_converted_pixels() {
    let p = Processor::new(&Config::fixture());
    let mut raw = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut raw, 95);
    let exif = b"Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
    encoder.add_app_segment(1, exif.to_vec()).unwrap();
    encoder
        .encode(&[0; 45 * 19 * 3], 45, 19, jpeg_encoder::ColorType::Rgb)
        .unwrap();
    let rotated = p.prepare(file(raw), Mode::Document).await.unwrap();
    assert_eq!(decode(&rotated).dimensions(), (19, 45));
}

#[test]
fn photo_limits_include_aspect_ratio_padding() {
    for (w, h) in [
        (10000, 1),
        (1, 50000),
        (9999, 1),
        (8000, 2000),
        (6000, 6000),
        (1920, 1080),
    ] {
        let (ow, oh) = output_size(w, h, Mode::Photo);
        let (pw, ph) = padded_size(ow, oh, Mode::Photo);
        assert!(pw + ph <= 10000 && pw.max(ph) <= 20 * pw.min(ph));
        assert!(ow <= w && oh <= h);
    }
}

#[tokio::test]
async fn scaled_jpeg_thumbnails_match_output_size_with_and_without_exif_rotation() {
    let p = Processor::new(&Config::fixture());
    for (w, h, orient, expected) in [
        (720u16, 1280u16, None, (180u32, 320u32)),
        (1080, 1920, None, (180, 320)),
        (900, 1600, None, (180, 320)),
        // 1280x720 with EXIF Rotate90 becomes 720x1280 -> 180x320 thumbnail
        (1280, 720, Some(6u8), (180, 320)),
    ] {
        let rgb = vec![120u8; usize::from(w) * usize::from(h) * 3];
        let mut raw = Vec::new();
        let mut encoder = jpeg_encoder::Encoder::new(&mut raw, 85);
        if let Some(tag) = orient {
            let mut exif =
                *b"Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
            exif[26] = tag;
            encoder.add_app_segment(1, exif.to_vec()).unwrap();
        }
        encoder
            .encode(&rgb, w, h, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        let out = p.prepare(file(raw), Mode::Thumbnail).await.unwrap();
        assert_eq!(out.mime, "image/jpeg");
        assert!(out.size <= 199_999);
        assert_eq!(
            decode(&out).dimensions(),
            expected,
            "failed for {w}x{h} orient={orient:?}"
        );
    }
}

#[tokio::test]
async fn rejects_oversized_encoded_images_before_decoding() {
    let p = Processor::new(&Config::fixture());
    let oversized = MediaFile {
        size: MAX_ENCODED_IMAGE_BYTES + 1,
        data: Buffer::from_bytes(vec![0xff, 0xd8, 0xff, 0xd9]),
        mime: "image/jpeg",
        filename: "huge.jpg".into(),
    };
    assert!(p.prepare(oversized, Mode::Photo).await.is_err());
}
