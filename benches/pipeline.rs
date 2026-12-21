//! Deterministic offline workloads. Fixture construction is outside the timed
//! section. Metadata measurements include selection, IDs and cache eviction.
use axum::{
    Router,
    extract::Request,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    hint::black_box,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tt_scrap::{
    Config, api, identity, instagram,
    media::{MediaFile, Mode, Processor, mp4},
    model::{Assets, Details, Extraction, Route},
    net, operation,
    platform::{Service, normalize},
    spool::{Buffer, CHUNK, Store},
    tiktok::detail,
};
use uuid::Uuid;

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

fn mp4_fixture(mdat_bytes: usize) -> Vec<u8> {
    fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        [
            &((body.len() + 8) as u32).to_be_bytes(),
            kind.as_slice(),
            body,
        ]
        .concat()
    }
    let mut sample = vec![0; 24];
    sample.extend(1080u16.to_be_bytes());
    sample.extend(1920u16.to_be_bytes());
    let description = atom(b"stsd", &[vec![0; 8], atom(b"avc1", &sample)].concat());
    let info = atom(b"minf", &atom(b"stbl", &description));
    let handler = atom(b"hdlr", b"\0\0\0\0\0\0\0\0vide");
    let movie = atom(
        b"moov",
        &atom(b"trak", &atom(b"mdia", &[handler, info].concat())),
    );
    [
        atom(b"ftyp", b"isom"),
        atom(b"mdat", &vec![17u8; mdat_bytes]),
        movie,
    ]
    .concat()
}

fn jpeg_fixture(width: u16, height: u16) -> Bytes {
    let mut rgb = vec![0u8; usize::from(width) * usize::from(height) * 3];
    for (i, chunk) in rgb.as_chunks_mut::<3>().0.iter_mut().enumerate() {
        chunk[0] = (i % 251) as u8;
        chunk[1] = ((i / 7) % 251) as u8;
        chunk[2] = ((i / 29) % 251) as u8;
    }
    let mut encoded = Vec::new();
    jpeg_encoder::Encoder::new(&mut encoded, 85)
        .encode(&rgb, width, height, jpeg_encoder::ColorType::Rgb)
        .unwrap();
    Bytes::from(encoded)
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

fn proc_rss_kib() -> (u64, u64) {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return (0, 0);
    };
    let parse = |prefix: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(prefix))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    (parse("VmRSS:"), parse("VmHWM:"))
}

fn proc_cpu_ms() -> u64 {
    let Ok(stat) = std::fs::read_to_string("/proc/self/stat") else {
        return 0;
    };
    let Some(after) = stat.rsplit_once(')').map(|(_, s)| s) else {
        return 0;
    };
    let fields: Vec<&str> = after.split_whitespace().collect();
    // fields[11] = utime, fields[12] = stime in clock ticks (100 Hz on Linux)
    let utime = fields
        .get(11)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let stime = fields
        .get(12)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    (utime + stime) * 10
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

async fn bench_e2e_video_flow(db_url: &str) {
    let schema = format!("scrap_bench_{}", Uuid::new_v4().simple());
    let db = sqlx::PgPool::connect(db_url).await.unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&db)
        .await
        .unwrap();

    let video_4m = Bytes::from(mp4_fixture(4 << 20));
    let video_16m = Bytes::from(mp4_fixture(16 << 20));
    let cover_jpg = jpeg_fixture(720, 1280);

    let v4 = video_4m.clone();
    let v16 = video_16m.clone();
    let cv = cover_jpg.clone();
    let mock_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mock_url = format!("http://{}", mock_listener.local_addr().unwrap());
    let mock_router = Router::new().fallback(move |req: Request| {
        let v4 = v4.clone();
        let v16 = v16.clone();
        let cv = cv.clone();
        async move {
            match req.uri().path() {
                "/service/2/device_register/" => {
                    r#"{"device_id_str":"1234567890123456","install_id_str":"2345678901234567"}"#
                        .into_response()
                }
                "/ms/get_seed" => include_bytes!("../tests/fixtures/sdk-seed.bin")
                    .as_slice()
                    .into_response(),
                "/aweme/v1/aweme/detail/" => {
                    let host = req.headers()["host"].to_str().unwrap();
                    let query = req.uri().query().unwrap_or("");
                    let big = query.contains("7412345678901234568");
                    let id = if big {
                        "7412345678901234568"
                    } else {
                        "7412345678901234567"
                    };
                    let vpath = if big { "/video16m" } else { "/video4m" };
                    let mut detail = tiktok_video_json(
                        &format!("http://{host}{vpath}"),
                        &format!("http://{host}/cover"),
                    );
                    detail["aweme_id"] = json!(id);
                    axum::Json(json!({ "status_code": 0, "aweme_detail": detail })).into_response()
                }
                "/video4m" | "/video16m" => {
                    let data = if req.uri().path() == "/video16m" {
                        v16
                    } else {
                        v4
                    };
                    if let Some(range) = req.headers().get("range").and_then(|v| v.to_str().ok())
                        && let Some((a, b)) =
                            range.strip_prefix("bytes=").and_then(|s| s.split_once('-'))
                    {
                        let start = a.parse::<usize>().unwrap();
                        let end = (b.parse::<usize>().unwrap() + 1).min(data.len());
                        let span = format!("bytes {start}-{}/{}", end - 1, data.len());
                        return (
                            StatusCode::PARTIAL_CONTENT,
                            [
                                ("content-type", "video/mp4"),
                                ("content-range", span.as_str()),
                                ("etag", "\"bench-v1\""),
                            ],
                            data.slice(start..end),
                        )
                            .into_response();
                    }
                    ([("content-type", "video/mp4")], data).into_response()
                }
                "/cover" => ([("content-type", "image/jpeg")], cv).into_response(),
                "/botbench-token/sendVideo" => {
                    let mut stream = req.into_body().into_data_stream();
                    let mut received = 0usize;
                    while let Some(chunk) = stream.next().await {
                        received += chunk.unwrap().len();
                    }
                    black_box(received);
                    (
                        StatusCode::OK,
                        [("content-type", "application/json")],
                        r#"{"ok":true,"result":{"message_id":42,"chat":{"id":1,"type":"private"},"video":{"file_id":"BAACAgIAAxkBA","file_unique_id":"AgAD123","duration":18,"width":1080,"height":1920}}}"#,
                    )
                        .into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    });
    let mock_task = tokio::spawn(async move {
        axum::serve(mock_listener, mock_router).await.unwrap();
    });

    let mut cfg = Config::parse(&HashMap::from([
        ("TT_SCRAP_API_KEY".into(), "benchmark-api-key-only".into()),
        ("DB_URL".into(), db_url.into()),
        ("DB_SCHEMA".into(), schema.clone()),
        ("PROXY_INCLUDE_HOST".into(), "true".into()),
        ("TELEGRAM_BOT_TOKEN".into(), "bench-token".into()),
        ("TELEGRAM_API_BASE_URL".into(), mock_url.clone()),
    ]))
    .unwrap();
    cfg.metadata_ttl = Duration::from_secs(1);
    let cfg = Arc::new(cfg);

    let tt = identity::Pool::open(cfg.clone()).await.unwrap();
    // Prepare identities against mock origin? Note: Pool::set_origin is #[cfg(test)].
    // For the E2E bench we use real TikTok identity pool + legacy/direct CDN via
    // Downloader & Telegram endpoints OR Instagram legacy extraction -> Telegram delivery!
    let ig = instagram::Pool::open(cfg.clone(), tt.addresses())
        .await
        .unwrap();
    let mut ig_cfg = (*cfg).clone();
    ig_cfg.ig_method = tt_scrap::config::InstagramMethod::Legacy;
    ig_cfg.rapid_key = "bench-rapid".into();
    ig_cfg.rapid_url = mock_url.clone();
    let ig_cfg = Arc::new(ig_cfg);
    let service = Service::new(ig_cfg, tt.clone(), ig.clone()).unwrap();

    // Serve real HTTP API (same path as tt-bot calling tt-scrap!)
    let api_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let api_url = format!("http://{}", api_listener.local_addr().unwrap());
    let stop = CancellationToken::new();
    let router = api::router(service.clone(), stop.clone()).unwrap();
    let api_task = tokio::spawn(async move {
        axum::serve(api_listener, router).await.unwrap();
    });

    let http = net::client("", 16).unwrap();

    // Pre-register a 4 MiB and 16 MiB video post in the Service's asset/extraction caches
    // (simulating fresh extraction right before tt-bot sends POST /v1/tiktok/telegram-deliveries).
    let make_extraction = |video_path: &str, with_cover: bool| {
        let batch = service.assets.batch(Route::Legacy);
        let mut detail = tiktok_video_json(
            &format!("{mock_url}{video_path}"),
            &format!("{mock_url}/cover"),
        );
        if !with_cover {
            detail["video"]["cover"] = Value::Null;
            detail["video"]["origin_cover"] = Value::Null;
        }
        let post = normalize::tiktok(&batch, "7412345678901234567", &detail, 0).unwrap();
        let id = post.extraction_id.to_string();
        // Register in service via Direct extraction? Use public API /v1/tiktok/telegram-deliveries
        // with source.url or register via mock /convert on /v1/instagram/extractions!
        drop(post);
        id
    };
    let _ = make_extraction;

    // Spin up a second mock handler for /convert so /v1/instagram/extractions +
    // /v1/instagram/telegram-deliveries exercises the ENTIRE HTTP -> extraction ->
    // parallel 4-part CDN download -> zero-copy spool -> MP4 validation ->
    // thumbnail conversion -> streamed Telegram sendVideo pipeline!
    let legacy_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let legacy_url = format!("http://{}", legacy_listener.local_addr().unwrap());
    let m_url = mock_url.clone();
    let legacy_router = Router::new().fallback(move |req: Request| {
        let m_url = m_url.clone();
        async move {
            let query = req.uri().query().unwrap_or("");
            let path = if query.contains("BIG16M") {
                "/video16m"
            } else {
                "/video4m"
            };
            axum::Json(json!({
                "media": [{
                    "type": "video",
                    "url": format!("{m_url}{path}"),
                    "thumbnail": format!("{m_url}/cover"),
                    "quality": "1080x1920"
                }]
            }))
            .into_response()
        }
    });
    let legacy_task = tokio::spawn(async move {
        axum::serve(legacy_listener, legacy_router).await.unwrap();
    });

    // Build a second service pointed at legacy_url for full HTTP extraction + delivery E2E
    let mut cfg2 = (*cfg).clone();
    cfg2.ig_method = tt_scrap::config::InstagramMethod::Legacy;
    cfg2.rapid_key = "bench-rapid".into();
    cfg2.rapid_url = legacy_url.clone();
    let service2 = Service::new(Arc::new(cfg2), tt.clone(), ig.clone()).unwrap();
    let api2_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let api2_url = format!("http://{}", api2_listener.local_addr().unwrap());
    let router2 = api::router(service2.clone(), stop.clone()).unwrap();
    let api2_task = tokio::spawn(async move {
        axum::serve(api2_listener, router2).await.unwrap();
    });

    // Extract once and reuse extraction_id (exact tt-bot cache-miss delivery step!)
    let extract_id = |code: &'static str| {
        let http = http.clone();
        let api2_url = api2_url.clone();
        async move {
            let ext: Value = http
                .post(format!("{api2_url}/v1/instagram/extractions"))
                .header("authorization", "Bearer benchmark-api-key-only")
                .json(&json!({ "url": format!("https://www.instagram.com/reel/{code}/"), "refresh": true }))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            ext["extraction_id"].as_str().unwrap().to_owned()
        }
    };
    let deliver_id = |extraction_id: String| {
        let http = http.clone();
        let api2_url = api2_url.clone();
        async move {
            let res = http
                .post(format!("{api2_url}/v1/instagram/telegram-deliveries"))
                .header("authorization", "Bearer benchmark-api-key-only")
                .json(&json!({
                    "source": { "extraction_id": extraction_id },
                    "delivery": "media",
                    "telegram": {
                        "chat_id": 12345,
                        "caption": "Video from tt-bot",
                        "parse_mode": "HTML",
                        "supports_streaming": true
                    }
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 200);
            let body = res.bytes().await.unwrap();
            assert!(body.starts_with(br#"{"ok":true"#));
            body.len()
        }
    };

    let id_4m = extract_id("SMALL4M").await;
    let id_16m = extract_id("BIG16M").await;

    // Warmup
    for _ in 0..3 {
        black_box(deliver_id(id_4m.clone()).await);
    }

    // 1. Cold-thumbnail single 4 MiB delivery (fresh cover asset per video, measuring scaled-IDCT thumbnail + streaming delivery)
    let cpu0 = proc_cpu_ms();
    let mut cold_times = Vec::with_capacity(10);
    for _ in 0..10 {
        let fresh_id = extract_id("SMALL4M").await;
        let t0 = Instant::now();
        black_box(deliver_id(fresh_id).await);
        cold_times.push(t0.elapsed().as_micros() as u64);
    }
    let cpu1 = proc_cpu_ms();
    cold_times.sort_unstable();
    println!(
        "{:<30} {:>10} us/op median    p95={} us  cpu={}ms/10op",
        "e2e/deliver-4MiB-cold-thumb",
        cold_times[cold_times.len() / 2],
        cold_times[(cold_times.len() * 95) / 100],
        cpu1 - cpu0
    );

    // 2. Single-stream 4 MiB video delivery latency (30 iterations, delivery only - exact tt-bot sendVideo flow)
    let cpu0 = proc_cpu_ms();
    let (rss0, _) = proc_rss_kib();
    let mut times_us = Vec::with_capacity(30);
    for _ in 0..30 {
        let t0 = Instant::now();
        black_box(deliver_id(id_4m.clone()).await);
        times_us.push(t0.elapsed().as_micros() as u64);
    }
    let cpu1 = proc_cpu_ms();
    let (rss1, hwm1) = proc_rss_kib();
    times_us.sort_unstable();
    let med = times_us[times_us.len() / 2];
    let p95 = times_us[(times_us.len() * 95) / 100];
    println!(
        "{:<30} {:>10} us/op median    p95={} us  cpu={}ms/30op  rss={}->{} KiB  hwm={} KiB",
        "e2e/deliver-4MiB-to-tg",
        med,
        p95,
        cpu1 - cpu0,
        rss0,
        rss1,
        hwm1
    );

    // 2. Concurrent 8 x 16 MiB video-to-Telegram deliveries (128 MiB total transferred)
    let cpu0 = proc_cpu_ms();
    let (rss0, _) = proc_rss_kib();
    let t0 = Instant::now();
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..8 {
        set.spawn(deliver_id(id_16m.clone()));
    }
    while let Some(res) = set.join_next().await {
        black_box(res.unwrap());
    }
    let elapsed = t0.elapsed();
    let cpu1 = proc_cpu_ms();
    let (rss1, hwm1) = proc_rss_kib();
    let mb_s = 128.0 / elapsed.as_secs_f64();
    println!(
        "{:<30} {:>10} us total      {:.1} MB/s  cpu={}ms  rss={}->{} KiB  hwm={} KiB",
        "e2e/deliver-16MiB-x8",
        elapsed.as_micros(),
        mb_s,
        cpu1 - cpu0,
        rss0,
        rss1,
        hwm1
    );

    // Also measure NDJSON resolution + streaming frame overhead
    let mut ndjson_times = Vec::with_capacity(100);
    for _ in 0..100 {
        let t0 = Instant::now();
        let res = http
            .post(format!("{api_url}/v1/tiktok/resolutions"))
            .header("authorization", "Bearer benchmark-api-key-only")
            .header("accept", operation::NDJSON)
            .header("x-tt-operation-budget-ms", "5000")
            .header(operation::ATTEMPT, "1")
            .json(&json!({ "url": "https://www.tiktok.com/@creator/video/7412345678901234567" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        black_box(res.bytes().await.unwrap());
        ndjson_times.push(t0.elapsed().as_micros() as u64);
    }
    ndjson_times.sort_unstable();
    println!(
        "{:<30} {:>10} us/op median    p95={} us",
        "e2e/resolve-ndjson-cached", ndjson_times[50], ndjson_times[95]
    );

    stop.cancel();
    api_task.abort();
    api2_task.abort();
    legacy_task.abort();
    mock_task.abort();
    ig.close().await.unwrap();
    assert!(tt.close().await);
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&db)
        .await
        .unwrap();
    db.close().await;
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

    // The end-to-end benchmark is local only, even with an inherited test URL.
    if std::env::var_os("GITHUB_ACTIONS").is_none()
        && std::env::args().any(|a| a == "--bench")
        && let Ok(db_url) = std::env::var("TIKTOK_APP_TEST_DB_URL")
        && !db_url.is_empty()
    {
        runtime.block_on(bench_e2e_video_flow(&db_url));
    }

    // Keep unused import check quiet
    let _ = HeaderMap::new();
}
