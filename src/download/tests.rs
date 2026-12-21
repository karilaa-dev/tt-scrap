use super::*;
use crate::{
    media::mp4,
    test_support::{self, Server, TestDb},
};
use axum::{
    Router,
    body::Body,
    http::{StatusCode, Uri},
    response::IntoResponse,
};
use bytes::Bytes;
use std::sync::atomic::{AtomicUsize, Ordering};

pub fn fixture(dl: &Downloader, url: &str, kind: Kind) -> Arc<Source> {
    let batch = dl.service.assets.batch(Route::Legacy);
    let asset = batch.register(vec![url.into()], kind, "fixture.jpg".into(), 0, 1);
    dl.service.assets.get(&asset.asset_id.to_string()).unwrap()
}

#[tokio::test]
async fn pinned_parallel_ranges_and_single_connection_disk_fallback() {
    let Some(t) = TestDb::new().await else {
        return;
    };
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
        let mut cfg = t.cfg.clone();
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
    t.close().await;
}

#[tokio::test]
async fn unknown_lengths_idle_deadline_and_byte_budgets() {
    let Some(mut t) = TestDb::new().await else {
        return;
    };
    let server = Server::new(Router::new().fallback(|uri: Uri| async move {
        if uri.path() == "/headers" {
            sleep(Duration::from_secs(1)).await;
        }
        if uri.path() == "/large" {
            return Bytes::from(vec![2; 2048]).into_response();
        }
        if uri.path() == "/html" {
            return "<html>blocked</html>".into_response();
        }
        let stream = async_stream::stream! {
            yield Ok::<_,std::io::Error>(Bytes::from_static(b"ID3fixture"));
            if uri.path()=="/idle"{sleep(Duration::from_secs(1)).await;}
            if uri.path()=="/growing"{yield Ok(Bytes::from(vec![0;2048]));}
        };
        Body::from_stream(stream).into_response()
    }))
    .await;
    t.cfg.max_bytes = 1024;
    t.cfg.download_attempts = 1;
    t.cfg.idle_timeout = Duration::from_millis(100);
    t.cfg.header_timeout = Duration::from_millis(100);
    let platform = test_support::service(t.cfg.clone(), &server.url).await;
    let dl = Downloader::new(platform.clone()).unwrap();
    let op = Operation::default();
    for (path, code) in [
        ("headers", "upstream_timeout"),
        ("idle", "upstream_timeout"),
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
    t.close().await;
}

#[tokio::test]
async fn corrupt_media_wakes_early_consumer_without_final_byte() {
    let Some(mut t) = TestDb::new().await else {
        return;
    };
    let server = Server::new(Router::new().fallback(|| async {
        let mut bytes = mp4::fixture(1024);
        bytes.pop();
        Bytes::from(bytes)
    }))
    .await;
    t.cfg.download_attempts = 1;
    let platform = test_support::service(t.cfg.clone(), &server.url).await;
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
    t.close().await;
}

#[tokio::test]
async fn streamed_delivery_skips_range_probe_for_single_continuous_get() {
    let Some(mut t) = TestDb::new().await else {
        return;
    };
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
    t.cfg.parts = 4;
    let platform = test_support::service(t.cfg.clone(), &server.url).await;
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
    t.close().await;
}

#[tokio::test]
async fn stream_shared_coalesces_concurrent_burst_and_survives_leader_cancel() {
    let Some(t) = TestDb::new().await else {
        return;
    };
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
    let platform = test_support::service(t.cfg.clone(), &server.url).await;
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
    t.close().await;
}

#[tokio::test]
async fn tiktok_non_app_cdn_downloads_run_concurrently_without_exclusive_identity_lease() {
    let Some(t) = TestDb::new().await else {
        return;
    };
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
    let platform = test_support::service(t.cfg.clone(), &server.url).await;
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
    t.close().await;
}
