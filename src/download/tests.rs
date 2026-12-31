use super::*;
use crate::{
    media::mp4,
    test_support::{self, Server},
};
use axum::{
    Router,
    body::Body,
    http::{StatusCode, Uri},
    response::IntoResponse,
};
use bytes::Bytes;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::mpsc;

pub fn fixture(dl: &Downloader, url: &str, kind: Kind) -> Arc<Source> {
    let batch = dl.service.assets.batch(Route::Legacy);
    let asset = batch.register(vec![url.into()], kind, "fixture.jpg".into(), 0, 1);
    dl.service.assets.get(&asset.asset_id.to_string()).unwrap()
}

#[tokio::test]
async fn pinterest_size_limit_tries_unseen_renditions_before_returning_413() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let proxy = Server::new(Router::new().fallback(move |uri: Uri| {
        count.fetch_add(1, Ordering::Relaxed);
        async move {
            match uri.path() {
                "/large.mp4" => mp4::video_fixture(4096, 1080, 1920, true).into_response(),
                "/small.mp4" => mp4::video_fixture(100, 360, 640, true).into_response(),
                "/missing.mp4" => StatusCode::FORBIDDEN.into_response(),
                _ => panic!("unexpected request"),
            }
        }
    }))
    .await;
    let mut cfg = crate::Config::fixture();
    cfg.download_attempts = 5;
    cfg.retry_delay = Duration::ZERO;
    let service = test_support::proxy_service(cfg, &[&proxy.url]).await;
    let dl = Downloader::new(service.clone()).unwrap();
    for (names, op, succeeds, expected_requests) in [
        (vec!["large", "small"], budgeted_op(10_000, 2), true, 2),
        (vec!["large", "small"], budgeted_op(10_000, 3), false, 1),
        (
            vec!["large", "missing", "small"],
            Operation::default(),
            true,
            3,
        ),
        (vec!["large", "large"], Operation::default(), false, 2),
        (vec!["large", "missing"], Operation::default(), false, 2),
    ] {
        requests.store(0, Ordering::Relaxed);
        let batch = service.assets.batch(Route::Pinterest(0));
        let urls = names
            .iter()
            .map(|name| format!("https://v1.pinimg.com/{name}.mp4"))
            .collect();
        let asset = batch.register(urls, Kind::Video, "pin.mp4".into(), 0, 5);
        let source = service.assets.get_id(asset.asset_id).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let result = dl
            .batch(source.route.clone())
            .await
            .unwrap()
            .transfer(&source, &op, 1024, false, Some(&tx))
            .await;
        if succeeds {
            let downloaded = result.unwrap();
            assert_eq!((downloaded.width, downloaded.height), (360, 640));
            assert!(rx.try_recv().unwrap().size <= 1024);
        } else {
            let error = result.err().unwrap();
            assert_eq!((error.status, error.code), (413, "asset_too_large"));
        }
        assert!(rx.try_recv().is_err());
        assert_eq!(requests.load(Ordering::Relaxed), expected_requests);
    }
    test_support::close(&service).await;
}

#[tokio::test]
async fn public_post_data_only_keeps_metadata_proxied_and_sends_assets_and_covers_directly() {
    let proxy = Server::new(Router::new().fallback(|uri: Uri| async move {
        if uri.host() == Some("www.pinterest.com") {
            return axum::Json(serde_json::json!({"resource_response":{"data":{
                "id":"123","images":{"orig":{"url":"https://i.pinimg.com/originals/1.jpg"}}
            }}}));
        }
        assert_eq!(uri.host(), Some("api.x.com"));
        if uri.path().ends_with("activate.json") {
            axum::Json(serde_json::json!({"guest_token":"123456"}))
        } else {
            axum::Json(
                serde_json::json!({"data":{"tweetResult":{"result":test_support::x_post("123")}}}),
            )
        }
    }))
    .await;
    let direct = Server::new(Router::new().fallback(|uri: Uri| async move {
        assert!(matches!(uri.host(), Some("pbs.twimg.com" | "i.pinimg.com")));
        test_support::jpeg(320, 180)
    }))
    .await;
    let mut cfg = crate::Config::fixture();
    cfg.data_only = true;
    let s = test_support::proxy_service(cfg, &[&proxy.url]).await;
    let op = Operation::default();
    let post = s
        .x("https://x.com/i/status/123", false, &op)
        .await
        .unwrap()
        .post;
    let pin = s
        .pinterest("https://pinterest.com/pin/123", false, &op)
        .await
        .unwrap()
        .post;
    // A TikTok request can cool this route after public extraction. Neither
    // the direct photo nor its cover needs that proxy to stay available.
    s.tt.cool_proxy(0, Duration::from_secs(60));
    assert_eq!(s.tt.shared_proxy(0).err().unwrap().status, 429);
    // Capture the downloader's direct route with a second local test server.
    let mut dl = Downloader::new(s.clone()).unwrap();
    let dl = Arc::get_mut(&mut dl).unwrap();
    dl.direct = net::Transport::open_media(&direct.url, 1).unwrap();
    dl.direct.mock_loopback_proxy();
    for post in [post, pin] {
        let cover = s
            .assets
            .get_id(post.cover.as_ref().unwrap().asset_id)
            .unwrap();
        assert!(
            dl.fetch_cover(&cover, 64 << 10, Duration::from_secs(1))
                .await
                .is_some()
        );
        let (crate::model::Details::X { media, .. }
        | crate::model::Details::Pinterest { media, .. }) = &post.details
        else {
            panic!()
        };
        let photo = s.assets.get_id(media[0].asset.asset_id).unwrap();
        assert_eq!(dl.asset(&photo, &op).await.unwrap().file.mime, "image/jpeg");
    }
    test_support::close(&s).await;
}

#[tokio::test]
async fn pinned_parallel_ranges_and_single_connection_disk_fallback() {
    let data = Bytes::from(mp4::fixture(4 << 20));
    let expected = hex::encode(Sha256::digest(&data));
    let attempts = Arc::new(AtomicUsize::new(0));
    let calls = attempts.clone();
    let server = Server::new(Router::new().fallback(move |uri: Uri, h: HeaderMap| {
        let data = data.clone();
        let calls = calls.clone();
        async move {
            calls.fetch_add(1, Ordering::Relaxed);
            let Some(s) = h.get("range") else {
                assert_eq!(uri.path(), "/weak");
                return data.into_response();
            };
            let (left, right) = s
                .to_str()
                .unwrap()
                .strip_prefix("bytes=")
                .unwrap()
                .split_once('-')
                .unwrap();
            let from = left.parse::<usize>().unwrap();
            let end = right.parse::<usize>().unwrap() + 1;
            if from > 0 {
                assert_eq!(h["if-range"], "\"v1\"");
            }
            let tag = match uri.path() {
                "/weak" => "W/\"weak\"",
                "/changed" if from > 0 => "\"v2\"",
                _ => "\"v1\"",
            };
            let span = format!("bytes {from}-{}/{}", end - 1, data.len());
            (
                StatusCode::PARTIAL_CONTENT,
                [("content-range", span.as_str()), ("etag", tag)],
                data.slice(from..end),
            )
                .into_response()
        }
    }))
    .await;
    for (disk, connections) in [(true, 1), (false, 1), (false, 4)] {
        let mut cfg = crate::Config::fixture();
        cfg.download_attempts = 1;
        cfg.connections = connections;
        cfg.retry_delay = Duration::ZERO;
        if disk {
            cfg.memory_total = 0;
            cfg.download_concurrency = 1;
        }
        let platform = test_support::service(cfg, &server.url).await;
        let dl = Downloader::new(platform.clone()).unwrap();
        let op = Operation::default();
        for path in ["parallel", "weak", "changed"] {
            dl.weak_etag_hosts.lock().clear();
            attempts.store(0, Ordering::Relaxed);
            let src = fixture(&dl, &format!("{}/{path}", server.url), Kind::Video);
            let result = timeout(Duration::from_secs(10), dl.asset(&src, &op))
                .await
                .unwrap();
            if path == "changed" {
                assert_eq!(
                    result.err().unwrap().message,
                    "Media changed during download"
                );
                assert_eq!(dl.store.used(), 0);
                continue;
            }
            let downloaded = result.unwrap();
            assert_eq!(downloaded.sha256.as_deref(), Some(expected.as_str()));
            assert_eq!((downloaded.width, downloaded.height), (1280, 720));
            assert_eq!(downloaded.file.data.in_memory(), !disk);
            assert_eq!(downloaded.file.filename, "fixture.mp4");
            assert_eq!(
                attempts.load(Ordering::Relaxed),
                if path == "weak" { 2 } else { 5 }
            );
            drop(downloaded);
            assert_eq!(dl.store.used(), 0);
        }
        test_support::close(&platform).await;
    }
}

#[tokio::test]
async fn unknown_lengths_content_validation_and_byte_budgets() {
    let mut cfg = crate::Config::fixture();
    let server = Server::new(Router::new().fallback(|uri: Uri| async move {
        if uri.path() == "/large" {
            return Bytes::from(vec![2; 2048]).into_response();
        }
        if uri.path() == "/html" {
            return "<html>blocked</html>".into_response();
        }
        let stream = async_stream::stream! {
            yield Ok::<_,std::io::Error>(Bytes::from_static(b"ID3fixture"));
            if uri.path()=="/growing"{yield Ok(Bytes::from(vec![0;2048]));}
        };
        Body::from_stream(stream).into_response()
    }))
    .await;
    cfg.max_bytes = 1024;
    cfg.download_attempts = 1;
    let platform = test_support::service(cfg, &server.url).await;
    let dl = Downloader::new(platform.clone()).unwrap();
    let op = Operation::default();
    for (path, code) in [
        ("large", "asset_too_large"),
        ("growing", "asset_too_large"),
        ("html", "upstream_network_error"),
    ] {
        let src = fixture(&dl, &format!("{}/{path}", server.url), Kind::Audio);
        let e = dl.asset(&src, &op).await.err().unwrap();
        assert_eq!(e.code, code, "{path}");
        assert_eq!(dl.store.used(), 0);
    }
    let src = fixture(&dl, &server.url, Kind::Audio);
    let result = dl
        .batch(src.route.clone())
        .await
        .unwrap()
        .transfer(&src, &op, 0, false, None)
        .await
        .unwrap();
    assert_eq!(result.file.size, 10);
    assert!(result.sha256.is_none());
    test_support::close(&platform).await;
}

#[tokio::test]
async fn stalled_headers_and_body_expire_at_their_own_deadlines() {
    let request_seen = Arc::new(tokio::sync::Notify::new());
    let seen = request_seen.clone();
    let server = Server::new(Router::new().fallback(move |uri: Uri| {
        let seen = seen.clone();
        async move {
            if uri.path() == "/headers" {
                seen.notify_one();
                std::future::pending::<()>().await;
            }
            let stream = async_stream::stream! {
                let mut audio = vec![0; 512];
                audio[..3].copy_from_slice(b"ID3");
                yield Ok::<_, std::io::Error>(Bytes::from(audio));
                std::future::pending::<()>().await;
            };
            ([("content-length", "1024")], Body::from_stream(stream)).into_response()
        }
    }))
    .await;
    let mut cfg = crate::Config::fixture();
    cfg.download_attempts = 1;
    cfg.download_timeout = Duration::from_secs(90);
    cfg.header_timeout = Duration::from_secs(20);
    cfg.idle_timeout = Duration::from_secs(10);
    let deadlines = [("headers", cfg.header_timeout), ("body", cfg.idle_timeout)];
    let platform = test_support::service(cfg, &server.url).await;
    let dl = Downloader::new(platform.clone()).unwrap();
    let op = Operation::default();
    for (path, deadline) in deadlines {
        let src = fixture(&dl, &format!("{}/{path}", server.url), Kind::Audio);
        let batch = dl.batch(src.route.clone()).await.unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let transfer = batch.transfer(&src, &op, 0, false, Some(&tx));
        tokio::pin!(transfer);
        // Keep real time until the loopback connection reaches the exact
        // stall. Then advance only the timer, independent of scheduler load.
        tokio::select! {
            _ = &mut transfer => panic!("transfer ended before {path} stall"),
            _ = request_seen.notified(), if path == "headers" => {}
            _ = async {
                let file = rx.recv().await.unwrap();
                assert_eq!(file.data.chunk(0, 3).await.unwrap(), "ID3");
            }, if path == "body" => {}
        }
        tokio::time::pause();
        let result = timeout(deadline + Duration::from_secs(1), &mut transfer).await;
        tokio::time::resume();
        assert_eq!(
            result.unwrap().err().unwrap().code,
            "upstream_timeout",
            "{path}"
        );
        assert_eq!(dl.store.used(), 0);
    }
    test_support::close(&platform).await;
}

#[tokio::test]
async fn corrupt_media_wakes_early_consumer_without_final_byte() {
    let mut cfg = crate::Config::fixture();
    let server = Server::new(Router::new().fallback(|| async {
        let mut bytes = mp4::fixture(1024);
        bytes.pop();
        Bytes::from(bytes)
    }))
    .await;
    cfg.download_attempts = 1;
    let platform = test_support::service(cfg, &server.url).await;
    let dl = Downloader::new(platform.clone()).unwrap();
    let op = Operation::default();
    let src = fixture(&dl, &server.url, Kind::Video);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let result = dl
        .batch(src.route.clone())
        .await
        .unwrap()
        .transfer(&src, &op, 0, false, Some(&tx))
        .await;
    assert_eq!(result.err().unwrap().code, "upstream_network_error");
    let file = rx.recv().await.unwrap();
    assert!(file.data.verified().await.is_err());
    drop(file);
    assert_eq!(dl.store.used(), 0);
    test_support::close(&platform).await;
}

#[tokio::test]
async fn streamed_delivery_skips_range_probe_for_single_continuous_get() {
    let mut cfg = crate::Config::fixture();
    let data = Bytes::from(mp4::fixture(2 << 20));
    let expected_len = data.len() as u64;
    let calls = Arc::new(AtomicUsize::new(0));
    let range_seen = Arc::new(AtomicUsize::new(0));
    let (c, r) = (calls.clone(), range_seen.clone());
    let server = Server::new(Router::new().fallback(move |h: HeaderMap| {
        let data = data.clone();
        let (c, r) = (c.clone(), r.clone());
        async move {
            c.fetch_add(1, Ordering::SeqCst);
            if h.contains_key("range") {
                r.fetch_add(1, Ordering::SeqCst);
            }
            data.into_response()
        }
    }))
    .await;
    cfg.parts = 4;
    let platform = test_support::service(cfg, &server.url).await;
    let dl = Downloader::new(platform.clone()).unwrap();
    let op = Operation::default();
    let src = fixture(&dl, &server.url, Kind::Video);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let downloaded = dl
        .batch(src.route.clone())
        .await
        .unwrap()
        .transfer(&src, &op, 0, false, Some(&tx))
        .await
        .unwrap();
    assert!(rx.try_recv().is_ok());
    assert_eq!(downloaded.file.size, expected_len);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(range_seen.load(Ordering::SeqCst), 0);
    drop(downloaded);
    test_support::close(&platform).await;
}

#[tokio::test]
async fn stream_shared_coalesces_concurrent_burst_and_survives_leader_cancel() {
    let data = Bytes::from(mp4::fixture(256 << 10));
    let expected = data.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Notify::new());
    let (c, g) = (calls.clone(), gate.clone());
    let server = Server::new(Router::new().fallback(move || {
        let data = data.clone();
        let (c, g) = (c.clone(), g.clone());
        async move {
            c.fetch_add(1, Ordering::SeqCst);
            let half = data.len() / 2;
            let first = data.slice(..half);
            let second = data.slice(half..);
            let stream = async_stream::stream! {
                yield Ok::<_, std::io::Error>(first);
                g.notified().await;
                yield Ok::<_, std::io::Error>(second);
            };
            (
                [
                    ("content-type", "video/mp4"),
                    ("content-length", data.len().to_string().as_str()),
                ],
                Body::from_stream(stream),
            )
                .into_response()
        }
    }))
    .await;
    let platform = test_support::service(crate::Config::fixture(), &server.url).await;
    let dl = Downloader::new(platform.clone()).unwrap();
    let src = fixture(&dl, &server.url, Kind::Video);

    let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
    let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
    let (tx3, mut rx3) = tokio::sync::mpsc::unbounded_channel();

    let d1 = dl.clone();
    let s1 = src.clone();
    let mut leader = tokio::spawn(async move {
        let op = Operation::default();
        d1.stream_shared(s1, 0, &op, &tx1).await
    });
    let d2 = dl.clone();
    let s2 = src.clone();
    let w2 = tokio::spawn(async move {
        let op = Operation::default();
        d2.stream_shared(s2, 0, &op, &tx2).await
    });
    let d3 = dl.clone();
    let s3 = src.clone();
    let w3 = tokio::spawn(async move {
        let op = Operation::default();
        d3.stream_shared(s3, 0, &op, &tx3).await
    });

    // Wait until all 3 callers receive the live streaming MediaFile.
    let f1 = timeout(Duration::from_secs(5), rx1.recv())
        .await
        .unwrap()
        .unwrap();
    let f2 = timeout(Duration::from_secs(5), rx2.recv())
        .await
        .unwrap()
        .unwrap();
    let f3 = timeout(Duration::from_secs(5), rx3.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(f1.data.same(&f2.data) && f2.data.same(&f3.data));

    // Cancel the leader mid-stream; waiters 2 and 3 must finish cleanly.
    leader.abort();
    let _ = (&mut leader).await;
    drop(f1);
    gate.notify_waiters();

    let (done2, hold2) = timeout(Duration::from_secs(5), w2)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let (done3, hold3) = timeout(Duration::from_secs(5), w3)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Both waiters read identical complete bytes through take_chunk (non-destructive).
    for file in [&done2.file, &done3.file] {
        let mut out = Vec::new();
        let mut off = 0u64;
        while off < file.size {
            let chunk = file.data.take_chunk(off, 16384).await.unwrap();
            out.extend_from_slice(&chunk);
            off += chunk.len() as u64;
        }
        assert_eq!(out.as_slice(), expected.as_ref());
    }
    drop((f2, f3, done2, done3, hold2, hold3));
    assert!(dl.in_flight.lock().is_empty());
    assert_eq!(dl.store.used(), 0);
    test_support::close(&platform).await;
}

#[tokio::test]
async fn tiktok_non_app_cdn_downloads_run_concurrently_without_exclusive_identity_lease() {
    let data = Bytes::from(mp4::fixture(64 << 10));
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let both_entered = Arc::new(tokio::sync::Barrier::new(2));
    let (a, p, b) = (active.clone(), peak.clone(), both_entered.clone());
    let server = Server::new(Router::new().fallback(move || {
        let data = data.clone();
        let (a, p, b) = (a.clone(), p.clone(), b.clone());
        async move {
            let cur = a.fetch_add(1, Ordering::SeqCst) + 1;
            p.fetch_max(cur, Ordering::SeqCst);
            b.wait().await;
            a.fetch_sub(1, Ordering::SeqCst);
            ([("content-type", "video/mp4")], data).into_response()
        }
    }))
    .await;
    let platform = test_support::service(crate::Config::fixture(), &server.url).await;
    let dl = Downloader::new(platform.clone()).unwrap();
    let identity_id = platform.tt.first_id().unwrap();
    let route = Route::TikTok {
        identity: identity_id,
        user_agent: "fixture-ua".into(),
        referer: "https://www.tiktok.com/".into(),
    };
    let batch_reg = platform.assets.batch(route);
    let a1 = batch_reg.register(
        vec![format!("{}/vid1", server.url)],
        Kind::Video,
        "v1.mp4".into(),
        0,
        1,
    );
    let a2 = batch_reg.register(
        vec![format!("{}/vid2", server.url)],
        Kind::Video,
        "v2.mp4".into(),
        1,
        1,
    );
    let s1 = platform.assets.get_id(a1.asset_id).unwrap();
    let s2 = platform.assets.get_id(a2.asset_id).unwrap();
    let op = Operation::default();
    let (r1, r2) = timeout(Duration::from_secs(5), async {
        tokio::join!(dl.asset(&s1, &op), dl.asset(&s2, &op))
    })
    .await
    .unwrap();
    r1.unwrap();
    r2.unwrap();
    assert_eq!(peak.load(Ordering::SeqCst), 2);
    test_support::close(&platform).await;
}

fn budgeted_op(budget_ms: u64, attempt: u8) -> Operation {
    let mut h = HeaderMap::new();
    h.insert(
        "x-tt-operation-budget-ms",
        budget_ms.to_string().parse().unwrap(),
    );
    h.insert(
        crate::operation::ATTEMPT,
        attempt.to_string().parse().unwrap(),
    );
    Operation::parse(&h, "/v1/tiktok/telegram-deliveries", Instant::now()).unwrap()
}

#[tokio::test]
async fn stream_shared_allows_continuous_download_beyond_3s_stall_limit_and_enforces_idle_stalls() {
    let mut cfg = crate::Config::fixture();
    let data = Bytes::from(mp4::fixture(64 << 10));
    let expected = data.clone();
    let server = Server::new(Router::new().fallback(move |uri: Uri| {
        let data = data.clone();
        async move {
            if uri.path() == "/slow-continuous" {
                // Deliver 5 chunks spaced 900ms apart (3.6s total > 3s stall_limit,
                // while every individual chunk arrives well within 3s and total < 10s budget).
                let total = data.len();
                let fifth = total / 5;
                let parts = vec![
                    data.slice(..fifth),
                    data.slice(fifth..fifth * 2),
                    data.slice(fifth * 2..fifth * 3),
                    data.slice(fifth * 3..fifth * 4),
                    data.slice(fifth * 4..),
                ];
                let stream = async_stream::stream! {
                    for (i, part) in parts.into_iter().enumerate() {
                        if i > 0 {
                            sleep(Duration::from_millis(900)).await;
                        }
                        yield Ok::<_, std::io::Error>(part);
                    }
                };
                return (
                    [
                        ("content-type", "video/mp4"),
                        ("content-length", total.to_string().as_str()),
                    ],
                    Body::from_stream(stream),
                )
                    .into_response();
            }
            // /stall: deliver headers then stall body longer than idle_timeout.
            let total = data.len();
            let first = data.slice(..1024);
            let stream = async_stream::stream! {
                yield Ok::<_, std::io::Error>(first);
                sleep(Duration::from_secs(5)).await;
            };
            (
                [
                    ("content-type", "video/mp4"),
                    ("content-length", total.to_string().as_str()),
                ],
                Body::from_stream(stream),
            )
                .into_response()
        }
    }))
    .await;
    cfg.download_attempts = 1;
    cfg.idle_timeout = Duration::from_secs(10);
    cfg.download_timeout = Duration::from_secs(20);
    let platform = test_support::service(cfg, &server.url).await;
    let dl = Downloader::new(platform.clone()).unwrap();

    // Continuous 3.6s download MUST succeed under a 10s budgeted operation.
    let op = budgeted_op(10_000, 1);
    let src = fixture(&dl, &format!("{}/slow-continuous", server.url), Kind::Video);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (done, hold) = timeout(Duration::from_secs(8), dl.stream_shared(src, 0, &op, &tx))
        .await
        .unwrap()
        .unwrap();
    assert!(rx.try_recv().is_ok());
    assert_eq!(done.file.size, expected.len() as u64);
    drop((done, hold));

    // Stalled body MUST fail promptly at the 3s budgeted stall limit (not 10s/20s).
    let op_stall = budgeted_op(10_000, 1);
    let src_stall = fixture(&dl, &format!("{}/stall", server.url), Kind::Video);
    let (tx2, rx2) = mpsc::unbounded_channel();
    let began = Instant::now();
    let err = timeout(
        Duration::from_secs(6),
        dl.stream_shared(src_stall, 0, &op_stall, &tx2),
    )
    .await
    .unwrap()
    .err()
    .unwrap();
    assert_eq!(err.code, "upstream_timeout");
    assert!(began.elapsed() < Duration::from_secs(5));
    drop((tx2, rx2));
    assert_eq!(dl.store.used(), 0);
    test_support::close(&platform).await;
}

#[tokio::test]
async fn stream_shared_enforces_subscriber_retry_ledgers_and_clears_failed_buffers() {
    let mut cfg = crate::Config::fixture();
    let good = Bytes::from(mp4::fixture(128 << 10));
    let mut bad = mp4::fixture(128 << 10);
    bad.truncate(bad.len() - 1);
    let bad = Bytes::from(bad);
    let calls = Arc::new(AtomicUsize::new(0));
    let first_attempt_gate = Arc::new(tokio::sync::Notify::new());
    let (c, fg) = (calls.clone(), first_attempt_gate.clone());
    let server = Server::new(Router::new().fallback(move |uri: Uri| {
        let good = good.clone();
        let bad = bad.clone();
        let (c, fg) = (c.clone(), fg.clone());
        async move {
            let n = c.fetch_add(1, Ordering::SeqCst);
            if uri.path() == "/always-fail" {
                return (StatusCode::BAD_GATEWAY, "upstream down").into_response();
            }
            if n == 0 {
                // Known-length truncated attempt streamed so generation 1 is
                // allocated and observed by the subscriber before failing EOF.
                let declared = (bad.len() + 1).to_string();
                let first = bad.slice(..16384);
                let rest = bad.slice(16384..);
                let stream = async_stream::stream! {
                    yield Ok::<_, std::io::Error>(first);
                    fg.notified().await;
                    yield Ok::<_, std::io::Error>(rest);
                };
                return (
                    [
                        ("content-type", "video/mp4"),
                        ("content-length", declared.as_str()),
                    ],
                    Body::from_stream(stream),
                )
                    .into_response();
            }
            // Second attempt succeeds with unknown length (no new `started` emission).
            let stream = async_stream::stream! {
                yield Ok::<_, std::io::Error>(good);
            };
            ([("content-type", "video/mp4")], Body::from_stream(stream)).into_response()
        }
    }))
    .await;
    cfg.download_attempts = 3;
    cfg.retry_delay = Duration::ZERO;
    let platform = test_support::service(cfg, &server.url).await;
    let dl = Downloader::new(platform.clone()).unwrap();

    // Case 1: Caller already on attempt 3 of 3 MUST NOT trigger any retry upstream.
    calls.store(0, Ordering::SeqCst);
    let op3 = budgeted_op(10_000, 3);
    let src_fail = fixture(&dl, &format!("{}/always-fail", server.url), Kind::Video);
    let (tx, _rx) = mpsc::unbounded_channel();
    let err = dl
        .stream_shared(src_fail, 0, &op3, &tx)
        .await
        .err()
        .unwrap();
    assert_eq!(err.code, "upstream_network_error");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Case 2: Attempt 1 announces generation 1 (known length), fails verification
    // on truncation, and attempt 2 succeeds with unknown length. NDJSON observer
    // sees attempt 2, and `started` is cleared so only the winning buffer stays
    // resident while `hold` is alive.
    calls.store(0, Ordering::SeqCst);
    let op1 = budgeted_op(10_000, 1);
    let mut events = op1.observe();
    let src_retry = fixture(&dl, &format!("{}/flaky", server.url), Kind::Video);
    let (tx2, mut rx2) = mpsc::unbounded_channel();
    let dl_task = dl.clone();
    let retry_for_follower = src_retry.clone();
    let op_task = op1.clone();
    let shared_task =
        tokio::spawn(async move { dl_task.stream_shared(src_retry, 0, &op_task, &tx2).await });

    // Confirm first-generation buffer is announced and reserved, then let attempt 1 fail.
    let stale = timeout(Duration::from_secs(5), rx2.recv())
        .await
        .unwrap()
        .expect("expected first-generation buffer announcement");
    assert!(dl.store.used() >= stale.size);

    // Join on the last attempt. Deliberately don't poll this subscriber again
    // until after the leader succeeds, so the winning snapshot races eviction.
    let (follower_tx, mut follower_rx) = mpsc::unbounded_channel();
    let exhausted = budgeted_op(10_000, 3);
    let follower = dl.stream_shared(retry_for_follower, 0, &exhausted, &follower_tx);
    tokio::pin!(follower);
    assert!(futures_util::poll!(&mut follower).is_pending());
    assert!(follower_rx.try_recv().unwrap().data.same(&stale.data));
    first_attempt_gate.notify_one();

    let (done, hold) = timeout(Duration::from_secs(5), shared_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(stale.data.failed());
    assert_eq!(follower.await.err().unwrap().code, "upstream_network_error");
    assert!(follower_rx.try_recv().is_err());
    drop((stale, rx2));
    let used_with_hold = dl.store.used();
    assert!(
        used_with_hold < done.file.size * 2,
        "expected failed generation buffer to be dropped, used={used_with_hold} size={}",
        done.file.size
    );
    let mut seen_attempts = Vec::new();
    while let Ok(ev) = events.try_recv() {
        seen_attempts.push((ev.attempt, ev.stage));
    }
    assert_eq!(seen_attempts, vec![(1, "admission"), (2, "media")]);
    drop((done, hold));
    assert_eq!(dl.store.used(), 0);
    test_support::close(&platform).await;
}

#[tokio::test]
async fn tiktok_media_rejects_insecure_redirects_app_host_bypass_and_classifies_errors() {
    let mut cfg = crate::Config::fixture();
    assert!(needs_tiktok_lease(&[
        "http://api16-normal.tiktokv.com/aweme/v1/play/".into()
    ]));
    assert!(needs_tiktok_lease(&[
        "http://api16-normal.tiktokv.com./aweme/v1/play/".into()
    ]));
    assert!(needs_tiktok_lease(&[
        "https://api16-normal.tiktokv.com/aweme/v1/play/".into()
    ]));
    assert!(!needs_tiktok_lease(&[
        "https://v16-webapp.tiktokcdn.com/video.mp4".into()
    ]));

    let server = Server::new(Router::new().fallback(|uri: Uri| async move {
        match uri.path() {
            "/downgrade" => (
                StatusCode::FOUND,
                [("location", "http://127.0.0.1:9/plain.mp4")],
            )
                .into_response(),
            "/tt-not-found" => (StatusCode::NOT_FOUND, r#"{"status_code":404}"#).into_response(),
            "/tt-blocked" => (
                StatusCode::OK,
                [("tt_block", "1"), ("content-type", "application/json")],
                r#"{"status_code":10000,"status_msg":"blocked"}"#,
            )
                .into_response(),
            _ => (StatusCode::OK, "ok").into_response(),
        }
    }))
    .await;
    cfg.download_attempts = 1;
    let platform = test_support::service(cfg, &server.url).await;
    let dl = Downloader::new(platform.clone()).unwrap();
    let identity_id = platform.tt.first_id().unwrap();
    let route = Route::TikTok {
        identity: identity_id,
        user_agent: "fixture-ua".into(),
        referer: "https://www.tiktok.com/".into(),
    };
    let batch_reg = platform.assets.batch(route);
    let a_downgrade = batch_reg.register(
        vec![format!("{}/downgrade", server.url)],
        Kind::Video,
        "v.mp4".into(),
        0,
        1,
    );
    let a_404 = batch_reg.register(
        vec![format!("{}/tt-not-found", server.url)],
        Kind::Video,
        "v2.mp4".into(),
        1,
        1,
    );
    let a_block = batch_reg.register(
        vec![format!("{}/tt-blocked", server.url)],
        Kind::Video,
        "v3.mp4".into(),
        2,
        1,
    );
    let op = Operation::default();
    let err_downgrade = dl
        .asset(&platform.assets.get_id(a_downgrade.asset_id).unwrap(), &op)
        .await
        .err()
        .unwrap();
    assert_eq!(err_downgrade.code, "upstream_network_error");
    assert_eq!(err_downgrade.message, "Media URL is invalid");

    // Local redirect rejection must NOT trigger proxy cooldown for subsequent transfers.
    let err_404 = dl
        .asset(&platform.assets.get_id(a_404.asset_id).unwrap(), &op)
        .await
        .err()
        .unwrap();
    assert_eq!(err_404.code, "content_deleted");

    let err_block = dl
        .asset(&platform.assets.get_id(a_block.asset_id).unwrap(), &op)
        .await
        .err()
        .unwrap();
    assert_eq!(err_block.code, "upstream_extraction_error");
    test_support::close(&platform).await;
}

#[tokio::test]
async fn weak_etag_host_cache_records_original_and_final_hosts_across_redirects() {
    let mut cfg = crate::Config::fixture();
    let data = Bytes::from(mp4::fixture(2 << 20));
    let range_calls = Arc::new(AtomicUsize::new(0));
    let rc = range_calls.clone();
    let final_server = Server::new(Router::new().fallback(move |h: HeaderMap| {
        let data = data.clone();
        let rc = rc.clone();
        async move {
            if h.contains_key("range") {
                rc.fetch_add(1, Ordering::SeqCst);
                let span = format!("bytes 0-{}/{}", FIRST_PART - 1, data.len());
                return (
                    StatusCode::PARTIAL_CONTENT,
                    [("content-range", span.as_str()), ("etag", "W/\"weak\"")],
                    data.slice(..FIRST_PART as usize),
                )
                    .into_response();
            }
            data.into_response()
        }
    }))
    .await;
    let target = format!("{}/final.mp4", final_server.url);
    let redirect_server = Server::new(Router::new().fallback(move || {
        let target = target.clone();
        async move { (StatusCode::FOUND, [("location", target.as_str())]).into_response() }
    }))
    .await;

    cfg.parts = 4;
    let platform = test_support::service(cfg, &final_server.url).await;
    let dl = Downloader::new(platform.clone()).unwrap();
    let op = Operation::default();
    // Use `localhost` as the initial hostname redirecting to `127.0.0.1` so
    // original and final redirect hostnames are distinct.
    let start_url = format!(
        "{}/start",
        redirect_server.url.replacen("127.0.0.1", "localhost", 1)
    );
    let src = fixture(&dl, &start_url, Kind::Video);
    dl.asset(&src, &op).await.unwrap();
    assert_eq!(range_calls.load(Ordering::SeqCst), 1);

    // Second fetch against the original `localhost` URL skips the Range probe
    // because the original host was cached.
    let src2 = fixture(&dl, &start_url, Kind::Video);
    dl.asset(&src2, &op).await.unwrap();
    assert_eq!(range_calls.load(Ordering::SeqCst), 1);

    // Direct fetch against the final `127.0.0.1` redirect host also skips the
    // Range probe because both hosts were cached.
    let src3 = fixture(&dl, &format!("{}/final.mp4", final_server.url), Kind::Video);
    dl.asset(&src3, &op).await.unwrap();
    assert_eq!(range_calls.load(Ordering::SeqCst), 1);
    test_support::close(&platform).await;
}
