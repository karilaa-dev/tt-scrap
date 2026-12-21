//! Deterministic offline workloads. Fixture construction is outside the timed
//! section. Metadata measurements include selection, IDs and cache eviction.
#[path = "support/media.rs"]
mod fixtures;
use bytes::Bytes;
use fixtures::{jpeg_fixture, mp4_fixture};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    hint::black_box,
    sync::Arc,
    time::{Duration, Instant},
};
use tt_scrap::{
    Config,
    media::{MediaFile, Mode, Processor, mp4},
    model::{Assets, Details, Extraction, Route},
    platform::normalize,
    spool::{Buffer, CHUNK, Store},
    tiktok::detail,
};

fn instagram(kind: &str) -> Value {
    let images = [1080, 750, 640, 480, 320, 240, 150, 1080, 640, 480, 320, 240]
        .into_iter()
        .enumerate()
        .map(|(i, width)| {
            json!({
                "width": width,
                "height": width * 16 / 9,
                "url": format!("https://cdn.example/image-{i}.jpg?expires=1793100000&signature=fixture"),
            })
        })
        .collect::<Vec<_>>();
    let mut data = json!({
        "id":"3902057773219159336_123","media_type":1,
        "image_versions2":{"candidates":images},
        "user":{"username":"creator"},"like_count":92819,"play_count":2753477,
        "comment_count":361,"caption":{"text":"Benchmark fixture"}
    });
    if kind == "video" {
        data["media_type"] = json!(2);
        data["video_duration"] = json!(50.366);
        data["video_versions"] = [720, 720, 640, 640, 480, 480]
            .into_iter()
            .enumerate()
            .map(|(i, width)| {
                json!({
                    "width": width,
                    "height": width * 16 / 9,
                    "bandwidth": 2000000 - i * 100000,
                    "type": 101 + i % 3,
                    "url": format!("https://cdn.example/video-{i}.mp4?expires=1793100000&signature=fixture"),
                    "fallback": format!("https://fallback.example/video-{i}.mp4?expires=1793100000&signature=fixture"),
                })
            })
            .collect();
    } else if kind == "carousel" {
        data["media_type"] = json!(8);
        data["carousel_media_count"] = json!(5);
        data["carousel_media"] = ["photo", "photo", "video", "photo", "photo"]
            .map(instagram)
            .into_iter()
            .collect();
    }
    data
}

fn tiktok_video_json(video_url: &str, cover_url: &str) -> Value {
    json!({
        "aweme_id": "7412345678901234567",
        "author": { "unique_id": "creator_bench" },
        "statistics": { "digg_count": 92819, "play_count": 2753477, "comment_count": 361 },
        "video": {
            "duration": 18400,
            "cover": { "url_list": [cover_url] },
            "origin_cover": { "url_list": [cover_url] },
            "play_addr": {
                "width": 720,
                "height": 1280,
                "url_key": "v09044g40000_h264_720p",
                "url_list": [video_url, "https://fallback.example/v1.mp4"]
            },
            "bit_rate": [
                {
                    "bit_rate": 3200000,
                    "fps": 60,
                    "is_bytevc1": 2,
                    "play_addr": {
                        "width": 1080,
                        "height": 1920,
                        "url_key": "v09044g40000_bytevc2_1080p",
                        "url_list": ["https://cdn.example/bytevc2.mp4"]
                    }
                },
                {
                    "bit_rate": 2400000,
                    "fps": 30,
                    "is_bytevc1": 1,
                    "play_addr": {
                        "width": 1080,
                        "height": 1920,
                        "url_key": "v09044g40000_bytevc1_1080p",
                        "url_list": [video_url, "https://fallback.example/v2.mp4"]
                    }
                },
                {
                    "bit_rate": 1200000,
                    "fps": 30,
                    "is_bytevc1": 0,
                    "play_addr": {
                        "width": 720,
                        "height": 1280,
                        "url_key": "v09044g40000_h264_720p",
                        "url_list": [video_url]
                    }
                }
            ]
        },
        "music": {
            "title": "original sound - creator",
            "author": "creator_bench",
            "duration": 18,
            "play_url": { "url_list": ["https://cdn.example/audio.mp3"] },
            "cover_large": { "url_list": [cover_url] }
        }
    })
}

fn jpeg_photo_fixture(width: u16, height: u16) -> Bytes {
    let (w, h) = (usize::from(width), usize::from(height));
    let mut rgb = vec![0u8; w * h * 3];
    for y in 0..h {
        let gy = ((y * 255) / h) as u8;
        let row = &mut rgb[y * w * 3..(y + 1) * w * 3];
        for (x, px) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let gx = ((x * 255) / w) as u8;
            px[0] = gx.saturating_add(gy / 3);
            px[1] = gy;
            px[2] = 255u8.saturating_sub(gx / 2);
        }
    }
    let mut encoded = Vec::new();
    jpeg_encoder::Encoder::new(&mut encoded, 82)
        .encode(&rgb, width, height, jpeg_encoder::ColorType::Rgb)
        .unwrap();
    Bytes::from(encoded)
}

fn tiktok_120kib_response() -> Vec<u8> {
    let mut detail = tiktok_video_json(
        "https://cdn.example/video.mp4?expires=1793100000&sig=fixture",
        "https://cdn.example/cover.jpg?expires=1793100000&sig=fixture",
    );
    // Add realistic unused TikTok API fields (~120 KiB total: share templates,
    // badges, stickers, cha_list, text_extra, telemetry, dynamic covers).
    let tags: Vec<Value> = (0..220)
        .map(|i| {
            json!({
                "cid": format!("700000000000000{i:04}"),
                "cha_name": format!("trending_tag_{i}"),
                "desc": "Unused TikTok challenge description payload for realistic API response sizing",
                "user_count": 100000 + i * 37,
                "view_count": 9876543210i64 + i * 113,
                "is_commerce": false,
                "sub_type": 0,
                "extra_urls": [
                    format!("https://p16-sign.tiktokcdn.com/obj/tos-maliva/tag_{i}_a.jpeg?x-expires=1793100000"),
                    format!("https://p19-sign.tiktokcdn.com/obj/tos-maliva/tag_{i}_b.jpeg?x-expires=1793100000")
                ]
            })
        })
        .collect();
    detail["cha_list"] = Value::Array(tags);
    detail["share_info"] = json!({
        "share_url": "https://www.tiktok.com/@creator_bench/video/7412345678901234567",
        "share_desc": "Check out this video on TikTok!",
        "share_title": "Creator video caption with hashtags #fyp #viral",
        "bool_persist": 1
    });
    serde_json::to_vec(&json!({
        "status_code": 0,
        "status_msg": "",
        "extra": { "now": 1793000000000i64, "logid": "20261219000000ABCDEF0123456789" },
        "log_pb": { "impr_id": "20261219000000ABCDEF0123456789" },
        "aweme_detail": detail
    }))
    .unwrap()
}

fn measure<T>(name: &str, batch: usize, mut work: impl FnMut() -> T) {
    if let Ok(filter) = std::env::var("BENCH_FILTER")
        && !filter.is_empty()
        && !name.contains(&filter)
    {
        return;
    }
    black_box(work());
    if !std::env::args().any(|a| a == "--bench") {
        return;
    }
    for _ in 0..batch * 8 {
        black_box(work());
    }
    let mut ns = [0u64; 5];
    for sample in &mut ns {
        let mut iterations = 0u64;
        let start = Instant::now();
        loop {
            for _ in 0..batch {
                black_box(work());
            }
            iterations += batch as u64;
            let elapsed = start.elapsed();
            if elapsed >= Duration::from_millis(700) {
                *sample = elapsed.as_nanos() as u64 / iterations;
                break;
            }
        }
    }
    ns.sort_unstable();
    println!("{name:<30} {:>10} ns/op median    samples {ns:?}", ns[2]);
}

fn main() {
    let cfg = Config::parse(&HashMap::from([
        ("TT_SCRAP_API_KEY".into(), "fixture-key-only".into()),
        ("DB_URL".into(), "postgresql://localhost/unused".into()),
    ]))
    .unwrap();
    for kind in ["photo", "video", "carousel"] {
        let input = instagram(kind);
        let store = Assets::new(&cfg);
        measure(&format!("instagram/{kind}"), 512, || {
            let batch = store.batch(Route::Instagram("benchmark".into()));
            let post = normalize::instagram(&batch, "DYm5N7px50o", black_box(&input), 0).unwrap();
            assert!(matches!(&post.details, Details::Instagram { media, .. } if !media.is_empty()));
            let url = "https://www.instagram.com/p/DYm5N7px50o/";
            Extraction {
                source_url: url.to_owned(),
                resolved_url: url.to_owned(),
                post: Arc::new(post),
            }
        });
    }
    let tt_input = tiktok_video_json(
        "https://cdn.example/video.mp4?expires=1793100000&sig=fixture",
        "https://cdn.example/cover.jpg?expires=1793100000&sig=fixture",
    );
    let tt_store = Assets::new(&cfg);
    measure("tiktok/normalize-video", 512, || {
        let batch = tt_store.batch(Route::TikTok {
            identity: "bench-id".into(),
            user_agent: "bench-ua".into(),
            referer: "https://www.tiktok.com/@creator/video/7412345678901234567".into(),
        });
        let post =
            normalize::tiktok(&batch, "7412345678901234567", black_box(&tt_input), 0).unwrap();
        assert!(matches!(&post.details, Details::TikTok { media } if media.len() == 1));
        post
    });

    let tt_raw_120k = tiktok_120kib_response();
    measure("tiktok/parse-120KiB-value", 32, || {
        let batch = tt_store.batch(Route::TikTok {
            identity: "bench-id".into(),
            user_agent: "bench-ua".into(),
            referer: "https://www.tiktok.com/@creator/video/7412345678901234567".into(),
        });
        let val: Value = serde_json::from_slice(black_box(&tt_raw_120k)).unwrap();
        let d = normalize::tiktok_detail(&val, "7412345678901234567").unwrap();
        normalize::tiktok(&batch, "7412345678901234567", d, 0).unwrap()
    });
    measure("tiktok/parse-120KiB-stream", 64, || {
        let batch = tt_store.batch(Route::TikTok {
            identity: "bench-id".into(),
            user_agent: "bench-ua".into(),
            referer: "https://www.tiktok.com/@creator/video/7412345678901234567".into(),
        });
        let env = detail::parse_envelope(black_box(&tt_raw_120k)).unwrap();
        let aweme = env.into_aweme("7412345678901234567").unwrap();
        normalize::tiktok_aweme(&batch, "7412345678901234567", aweme, 0).unwrap()
    });

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let store = Store::new(&cfg);
    let input = Bytes::from(vec![17; CHUNK]);
    let size = 4 << 20;
    measure("spool/4-MiB", 4, || {
        runtime.block_on(async {
            let w = store.open(Some(size)).await.unwrap();
            for offset in (0..size).step_by(CHUNK) {
                w.write(offset, input.clone()).await.unwrap();
            }
            assert_eq!(w.seal().unwrap(), size);
            w.verify().unwrap();
            for offset in (0..size).step_by(CHUNK) {
                black_box(w.buffer.chunk(offset, CHUNK).await.unwrap());
            }
        })
    });
    assert_eq!(store.used(), 0);

    // Streaming spool with 4 parallel out-of-order range writers + concurrent reader (Telegram::streamed pattern)
    let net_chunk = Bytes::from(vec![23u8; 16 << 10]);
    measure("spool/4-MiB-stream-4part", 2, || {
        runtime.block_on(async {
            let w = Arc::new(store.open(Some(size)).await.unwrap());
            let b = w.buffer.clone();
            let reader = async {
                let mut offset = 0u64;
                let hold = size - (64 << 10);
                while offset < hold {
                    let c = b
                        .next_chunk(offset, CHUNK.min((hold - offset) as usize))
                        .await
                        .unwrap();
                    offset += c.len() as u64;
                    black_box(c);
                }
                b.verified().await.unwrap();
                while offset < size {
                    let c = b
                        .next_chunk(offset, CHUNK.min((size - offset) as usize))
                        .await
                        .unwrap();
                    offset += c.len() as u64;
                    black_box(c);
                }
            };
            let writer = async {
                let part = size / 4;
                let mut parts = Vec::with_capacity(4);
                // Start parts in reverse-ish order to exercise out-of-order gap writes
                for p in [2u64, 3, 1, 0] {
                    let w = w.clone();
                    let net_chunk = net_chunk.clone();
                    parts.push(async move {
                        let start = p * part;
                        let end = start + part;
                        for off in (start..end).step_by(16 << 10) {
                            w.write(off, net_chunk.clone()).await.unwrap();
                        }
                    });
                }
                futures_util::future::join_all(parts).await;
                assert_eq!(w.seal().unwrap(), size);
                w.verify().unwrap();
            };
            tokio::join!(writer, reader);
        })
    });
    assert_eq!(store.used(), 0);

    // MP4 dimensions on a 4 MiB in-memory buffer
    let mp4_buf = Buffer::from_bytes(mp4_fixture(4 << 20));
    measure("mp4/dimensions-4MiB", 16, || {
        runtime.block_on(async {
            let dims = mp4::dimensions(black_box(&mp4_buf)).await.unwrap();
            assert_eq!(dims, (1080, 1920));
            dims
        })
    });

    // Thumbnail conversion on 720x1280 JPEG cover images (worst-case noise + realistic smooth photo)
    let cover_bytes = jpeg_fixture(720, 1280);
    let photo_cover_bytes = jpeg_photo_fixture(720, 1280);
    let processor = Processor::new(&cfg);
    measure("image/thumbnail-720p", 2, || {
        runtime.block_on(async {
            let file = MediaFile {
                size: cover_bytes.len() as u64,
                data: Buffer::from_bytes(cover_bytes.clone()),
                mime: "image/jpeg",
                filename: "cover.jpg".into(),
            };
            let out = processor.prepare(file, Mode::Thumbnail).await.unwrap();
            assert_eq!(out.mime, "image/jpeg");
            out
        })
    });
    measure("image/thumbnail-720p-photo", 4, || {
        runtime.block_on(async {
            let file = MediaFile {
                size: photo_cover_bytes.len() as u64,
                data: Buffer::from_bytes(photo_cover_bytes.clone()),
                mime: "image/jpeg",
                filename: "cover.jpg".into(),
            };
            let out = processor.prepare(file, Mode::Thumbnail).await.unwrap();
            assert_eq!(out.mime, "image/jpeg");
            out
        })
    });
}
