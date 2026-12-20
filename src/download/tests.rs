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
