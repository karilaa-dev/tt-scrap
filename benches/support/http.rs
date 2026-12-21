//! Local-only throughput measurements. Use the test build so loopback media
//! and synthetic accounts stay separate from production URL validation.
#[path = "media.rs"]
mod media;
use crate::{Config, api, net, operation, test_support};
use axum::{Router, extract::Request, http::StatusCode, response::IntoResponse};
use bytes::Bytes;
use futures_util::StreamExt;
use media::{jpeg_fixture, mp4_fixture};
use serde_json::{Value, json};
use std::{
    hint::black_box,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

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

#[tokio::test(flavor = "multi_thread")]
#[ignore = "local HTTP benchmark (make bench-http)"]
async fn video_delivery() {
    let v4 = Bytes::from(mp4_fixture(4 << 20));
    let v16 = Bytes::from(mp4_fixture(16 << 20));
    let cv = jpeg_fixture(720, 1280);
    let large_uploads = Arc::new(AtomicUsize::new(0));
    let observed = large_uploads.clone();
    let mock_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mock_url = format!("http://{}", mock_listener.local_addr().unwrap());
    let origin = mock_url.clone();
    let mock_router = Router::new().fallback(move |req: Request| {
        let observed = observed.clone();
        let origin = origin.clone();
        let v4 = v4.clone();
        let v16 = v16.clone();
        let cv = cv.clone();
        async move {
            match req.uri().path() {
                "/convert" => {
                    let query = req.uri().query().unwrap_or("");
                    let path = if query.contains("BIG16M") { "/video16m" } else { "/video4m" };
                    axum::Json(json!({
                        "media": [{
                            "type": "video",
                            "url": format!("{origin}{path}"),
                            "thumbnail": format!("{origin}/cover"),
                            "quality": "1080x1920"
                        }]
                    })).into_response()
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
                    let declared: usize = req.headers()["content-length"].to_str().unwrap().parse().unwrap();
                    let mut stream = req.into_body().into_data_stream();
                    let mut received = 0usize;
                    while let Some(chunk) = stream.next().await {
                        received += chunk.unwrap().len();
                    }
                    assert_eq!(received, declared);
                    assert!(received >= 4 << 20);
                    if received >= 16 << 20 {
                        observed.fetch_add(1, Ordering::Relaxed);
                    }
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

    let mut cfg = Config::fixture();
    cfg.bot_token = "bench-token".into();
    cfg.telegram_url = mock_url.clone();
    cfg.metadata_ttl = Duration::from_secs(1);
    cfg.ig_method = crate::config::InstagramMethod::Legacy;
    cfg.rapid_key = "bench-rapid".into();
    cfg.rapid_url = mock_url.clone();
    let service = test_support::service(cfg, &mock_url).await;
    let stop = CancellationToken::new();
    let server =
        test_support::Server::new(api::router(service.clone(), stop.clone()).unwrap()).await;
    let api_url = &server.url;
    let http = net::client("", 16).unwrap();

    let extract_id = |code: &'static str| {
        let http = http.clone();
        async move {
            let ext: Value = http
                .post(format!("{api_url}/v1/instagram/extractions"))
                .header("authorization", "Bearer fixture-api-key-only")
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
        let url = format!("{api_url}/v1/instagram/telegram-deliveries");
        async move {
            let res = http
                .post(url)
                .header("authorization", "Bearer fixture-api-key-only")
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

    // Fresh cover for each delivery. Prefetch can overlap the timed send.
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

    // Reuse one extraction for the warm single-delivery measurements.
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

    // Count actual large uploads separately from potentially shared downloads.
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
    assert_eq!(large_uploads.load(Ordering::Relaxed), 8);
    let mib_s = 128.0 / elapsed.as_secs_f64();
    println!(
        "{:<30} {:>10} us total      {:.1} MiB/s  cpu={}ms  rss={}->{} KiB  hwm={} KiB",
        "e2e/deliver-16MiB-x8",
        elapsed.as_micros(),
        mib_s,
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
            .header("authorization", "Bearer fixture-api-key-only")
            .header("accept", operation::NDJSON)
            .header("x-tt-operation-budget-ms", "5000")
            .header(operation::ATTEMPT, "1")
            .json(&json!({ "url": "https://www.tiktok.com/@creator/video/7412345678901234567" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let body = res.bytes().await.unwrap();
        ndjson_times.push(t0.elapsed().as_micros() as u64);
        let line = body
            .trim_ascii_end()
            .rsplit(|&b| b == b'\n')
            .next()
            .unwrap();
        let terminal: Value = serde_json::from_slice(line).unwrap();
        assert_eq!(terminal["type"], "terminal");
        assert_eq!(terminal["outcome"], "succeeded");
    }
    ndjson_times.sort_unstable();
    println!(
        "{:<30} {:>10} us/op median    p95={} us",
        "e2e/resolve-ndjson-cached", ndjson_times[50], ndjson_times[95]
    );

    stop.cancel();
    drop(server);
    mock_task.abort();
    test_support::close(&service).await;
}
