use super::*;
use crate::{
    media::mp4,
    model::Route,
    operation::Delivery,
    platform::normalize,
    test_support::{self, Server},
};
use axum::{
    Router,
    body::{Body, Bytes},
    extract::Request,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use futures_util::StreamExt;
use std::{
    collections::HashMap,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tokio::{sync::Notify, time::timeout};

fn budget() -> Operation {
    let mut h = HeaderMap::new();
    h.insert("x-tt-operation-budget-ms", "15000".parse().unwrap());
    Operation::parse(
        &h,
        "/v1/tiktok/telegram-deliveries",
        tokio::time::Instant::now(),
    )
    .unwrap()
}

async fn parts(req: Request) -> HashMap<String, Bytes> {
    let boundary = multer::parse_boundary(req.headers()["content-type"].to_str().unwrap()).unwrap();
    let size = req.headers()["content-length"]
        .to_str()
        .unwrap()
        .parse::<usize>()
        .unwrap();
    let bytes = axum::body::to_bytes(req.into_body(), size).await.unwrap();
    assert_eq!(bytes.len(), size);
    let mut parser = multer::Multipart::new(
        futures_util::stream::once(async move { Ok::<_, std::io::Error>(bytes) }),
        boundary,
    );
    let mut values = HashMap::new();
    while let Some(field) = parser.next_field().await.unwrap() {
        let name = field.name().unwrap().to_string();
        assert!(values.insert(name, field.bytes().await.unwrap()).is_none());
    }
    values
}

fn plan(dl: &Downloader, media: Value, fields: Value, document: bool) -> Plan {
    let b = dl.service.assets.batch(Route::Legacy);
    let post = normalize::legacy(&b, "source", &json!({"media":media})).unwrap();
    Plan::from_post(
        &dl.service,
        &post,
        fields.as_object().unwrap().clone(),
        document,
    )
    .unwrap()
}

#[test]
fn no_album_has_a_single_item_tail() {
    for total in 2..=500 {
        let mut n = total;
        let mut count = 0;
        while n != 0 {
            let batch = batch_size(n);
            assert!((2..=10).contains(&batch));
            n -= batch;
            count += 1;
        }
        assert_eq!(count, total.div_ceil(10));
    }
}

#[tokio::test]
async fn streaming_upload_overlaps_download_and_observes_early_response() {
    let mut cfg = crate::Config::fixture();
    let started = Arc::new(Notify::new());
    let bytes = Bytes::from(mp4::fixture(250_000));
    let expected = bytes.clone();
    let unblock = started.clone();
    let uploads = Arc::new(AtomicUsize::new(0));
    let requests = uploads.clone();
    let mock = Server::new(Router::new().fallback(move |req: Request| {
        let signal = unblock.clone();
        let bytes = bytes.clone();
        let calls = requests.clone();
        async move {
            if req.uri().path() == "/cover" {
                return jpeg(160, 90).into_response();
            }
            if req.uri().path() == "/video" {
                let length = bytes.len().to_string();
                let stream = async_stream::stream! {
                    yield Ok::<_,std::io::Error>(bytes.slice(..150_000));
                    signal.notified().await;
                    yield Ok(bytes.slice(150_000..));
                };
                return ([("content-length", length)], Body::from_stream(stream)).into_response();
            }
            assert_eq!(req.uri().path(), "/botfixture/sendVideo");
            calls.fetch_add(1, Ordering::Relaxed);
            let boundary =
                multer::parse_boundary(req.headers()["content-type"].to_str().unwrap()).unwrap();
            let mut body = req.into_body().into_data_stream();
            let mut all = Vec::new();
            while let Some(chunk) = body.next().await {
                all.extend_from_slice(&chunk.unwrap());
                if all.len() > 4096 {
                    signal.notify_one();
                }
            }
            let mut parser = multer::Multipart::new(
                futures_util::stream::once(
                    async move { Ok::<_, std::io::Error>(Bytes::from(all)) },
                ),
                boundary,
            );
            let mut found = false;
            while let Some(field) = parser.next_field().await.unwrap() {
                // The movie header is after the blocked media body. Neither
                // the cover nor guesses about the video should be forwarded.
                assert!(!matches!(
                    field.name(),
                    Some("width" | "height" | "thumbnail" | "cover" | "thumbnail_file")
                ));
                if field.name() == Some("video_file") {
                    assert_eq!(field.bytes().await.unwrap(), bytes);
                    found = true;
                }
            }
            assert!(found);
            (
                StatusCode::OK,
                [("content-type", "application/json; charset=utf-8")],
                r#"{"ok":true,"result":{"message_id":90071992547409931}}"#,
            )
                .into_response()
        }
    }))
    .await;
    cfg.telegram_url = mock.url.clone();
    cfg.bot_token = "fixture".into();
    let s = test_support::service(cfg, &mock.url).await;
    let dl = Downloader::new(s.clone()).unwrap();
    let tg = Telegram::new(dl.clone()).unwrap();
    let plan = plan(
        &dl,
        json!([{"url":format!("{}/video",mock.url),"type":"video","thumbnail":format!("{}/cover",mock.url)}]),
        json!({"chat_id":42}),
        false,
    );
    tg.thumbnail(&plan.items[0], false, None).await.unwrap();
    let cached_cover = dl.store.used();
    let op = budget();
    let mut event = Event::default();
    let result = timeout(Duration::from_secs(4), tg.send(plan, &op, &mut event))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.method, Some("sendVideo"));
    assert_eq!(result.mime, "application/json; charset=utf-8");
    assert_eq!(
        result.body,
        r#"{"ok":true,"result":{"message_id":90071992547409931}}"#
    );
    assert_eq!(
        op.finish(200, result.outcome, "").unwrap().delivery_state,
        Delivery::Confirmed
    );
    assert_eq!(uploads.load(Ordering::Relaxed), 1);
    assert_eq!(dl.store.used(), cached_cover);
    drop(tg);
    assert_eq!(dl.store.used(), 0);
    assert!(expected.len() > 250000);
    test_support::close(&s).await;
}

#[tokio::test]
async fn documents_preflight_every_item_convert_webp_and_report_partial_delivery() {
    let mut cfg = crate::Config::fixture();
    cfg.download_attempts = 1;
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let server = Server::new(Router::new().fallback(move |req: Request| {
        let calls = observed.clone();
        async move {
            match req.uri().path() {
                "/image" => include_bytes!("../../tests/fixtures/media/animated.webp")
                    .as_slice()
                    .into_response(),
                "/invalid" => "<html>bad media</html>".into_response(),
                "/botfixture/sendMediaGroup" => {
                    let n = calls.fetch_add(1, Ordering::Relaxed);
                    let values = parts(req).await;
                    let media: Value = serde_json::from_slice(&values["media"]).unwrap();
                    assert_eq!(values.contains_key("reply_parameters"), n == 0);
                    assert_eq!(media.as_array().unwrap().len(), if n == 0 { 9 } else { 2 });
                    for (i, item) in media.as_array().unwrap().iter().enumerate() {
                        assert_eq!(item["type"], "document");
                        assert_eq!(item["disable_content_type_detection"], true);
                        assert_eq!(item["caption"].is_string(), n == 0 && i == 0);
                        assert!(values[&format!("media_{n}_{i}")].starts_with(&[255, 216, 255]));
                    }
                    if n == 0 {
                        r#"{"ok":true,"result":[]}"#.into_response()
                    } else {
                        (StatusCode::BAD_REQUEST, r#"{"ok":false,"error_code":400}"#)
                            .into_response()
                    }
                }
                _ => panic!("unexpected mock request"),
            }
        }
    }))
    .await;
    cfg.telegram_url = server.url.clone();
    cfg.bot_token = "fixture".into();
    let s = test_support::service(cfg, &server.url).await;
    let dl = Downloader::new(s.clone()).unwrap();
    let tg = Telegram::new(dl.clone()).unwrap();
    let mut items = vec![json!({"url":format!("{}/image",server.url)}); 11];
    let fields = json!({"chat_id":1,"reply_parameters":{"message_id":99},"caption":"only once"});
    items[10]["url"] = json!(format!("{}/invalid", server.url));
    let bad = plan(&dl, json!(items), fields.clone(), true);
    assert!(
        tg.send(bad, &budget(), &mut Event::default())
            .await
            .is_err()
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    items[10] = items[0].clone();
    let good = plan(&dl, json!(items), fields, true);
    let op = budget();
    let mut event = Event::default();
    let out = tg.send(good, &op, &mut event).await.unwrap();
    assert_eq!(out.status, 207);
    assert_eq!(out.outcome, "partial");
    let body: Value = serde_json::from_slice(&out.body).unwrap();
    assert_eq!(body["deliveries"][1]["status_code"], 400);
    assert_eq!(event.succeeded, 1);
    assert_eq!(event.attempts, 2);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    let terminal = op.finish(207, out.outcome, "").unwrap();
    assert_eq!(terminal.delivery_state, Delivery::Partial);
    assert!(!terminal.safe_to_retry);
    assert_eq!(dl.store.used(), 0);
    test_support::close(&s).await;
}

#[tokio::test]
async fn single_permit_upload_does_not_deadlock_after_failed_streamed_attempt_and_unknown_length_retry()
 {
    let mut cfg = crate::Config::fixture();
    let good_bytes = Bytes::from(mp4::fixture(64 << 10));
    let mut bad_bytes = mp4::fixture(64 << 10);
    bad_bytes.truncate(bad_bytes.len() - 1);
    let bad_bytes = Bytes::from(bad_bytes);
    let media_calls = Arc::new(AtomicUsize::new(0));
    let tg_calls = Arc::new(AtomicUsize::new(0));
    let first_prefix_seen = Arc::new(Notify::new());
    let (mc, tc, seen) = (
        media_calls.clone(),
        tg_calls.clone(),
        first_prefix_seen.clone(),
    );
    let server = Server::new(Router::new().fallback(move |req: Request| {
        let good = good_bytes.clone();
        let bad = bad_bytes.clone();
        let (mc, tc, seen) = (mc.clone(), tc.clone(), seen.clone());
        async move {
            if req.uri().path() == "/video" {
                let n = mc.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Known-length attempt that streams prefix, waits until Telegram
                    // begins reading (acquiring the sole upload permit), then fails truncation.
                    let declared = (bad.len() + 1).to_string();
                    let stream = async_stream::stream! {
                        yield Ok::<_, std::io::Error>(bad.slice(..16384));
                        seen.notified().await;
                        yield Ok::<_, std::io::Error>(bad.slice(16384..));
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
                // Retry succeeds with unknown length (no early announcement).
                let stream = async_stream::stream! {
                    yield Ok::<_, std::io::Error>(good);
                };
                return ([("content-type", "video/mp4")], Body::from_stream(stream))
                    .into_response();
            }
            assert_eq!(req.uri().path(), "/botfixture/sendVideo");
            let attempt = tc.fetch_add(1, Ordering::SeqCst);
            let mut body = req.into_body().into_data_stream();
            let mut total = 0usize;
            while let Some(chunk) = body.next().await {
                match chunk {
                    Ok(b) => {
                        total += b.len();
                        if attempt == 0 && total > 4096 {
                            seen.notify_one();
                        }
                    }
                    Err(_) => {
                        return (StatusCode::BAD_REQUEST, r#"{"ok":false,"error_code":400}"#)
                            .into_response();
                    }
                }
            }
            (
                StatusCode::OK,
                [("content-type", "application/json")],
                r#"{"ok":true,"result":{"message_id":77}}"#,
            )
                .into_response()
        }
    }))
    .await;
    cfg.telegram_url = server.url.clone();
    cfg.bot_token = "fixture".into();
    cfg.uploads = 1;
    cfg.download_attempts = 2;
    cfg.retry_delay = Duration::ZERO;
    let s = test_support::service(cfg, &server.url).await;
    let dl = Downloader::new(s.clone()).unwrap();
    let tg = Telegram::new(dl.clone()).unwrap();
    let plan = plan(
        &dl,
        json!([{"url": format!("{}/video", server.url), "type": "video"}]),
        json!({"chat_id": 42}),
        false,
    );
    let op = budget();
    let mut event = Event::default();
    let res = timeout(Duration::from_secs(5), tg.send(plan, &op, &mut event))
        .await
        .expect("single-permit fallback upload must not deadlock")
        .unwrap();
    assert_eq!(res.status, 200);
    assert_eq!(media_calls.load(Ordering::SeqCst), 2);
    assert_eq!(tg_calls.load(Ordering::SeqCst), 2);
    assert_eq!(dl.store.used(), 0);
    test_support::close(&s).await;
}

fn jpeg(w: u16, h: u16) -> Bytes {
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, 85)
        .encode(
            &vec![180; usize::from(w) * usize::from(h) * 3],
            w,
            h,
            jpeg_encoder::ColorType::Rgb,
        )
        .unwrap();
    Bytes::from(out)
}

#[tokio::test]
async fn portrait_reel_uses_video_dimensions_and_drops_square_covers() {
    let video = Bytes::from(mp4::video_fixture(250_000, 720, 1280, true));
    let portrait = jpeg(640, 1136);
    let square = jpeg(320, 320);
    let mut cfg = crate::Config::fixture();
    let server = Server::new(Router::new().fallback(move |req: Request| {
        let (video, portrait, square) = (video.clone(), portrait.clone(), square.clone());
        async move {
            match req.uri().path() {
                "/video" => return video.into_response(),
                "/square" => return square.into_response(),
                "/portrait" => return portrait.into_response(),
                "/botfixture/sendVideo" => {
                    let fields = parts(req).await;
                    assert_eq!(fields["video_file"], video);
                    assert_eq!(fields["width"], "720");
                    assert_eq!(fields["height"], "1280");
                    let matched = fields["chat_id"] == "1";
                    for key in ["thumbnail", "cover", "thumbnail_file"] {
                        assert_eq!(fields.contains_key(key), matched, "{key}");
                    }
                }
                "/botfixture/sendMediaGroup" => {
                    let fields = parts(req).await;
                    let media: Value = serde_json::from_slice(&fields["media"]).unwrap();
                    for (i, entry) in media.as_array().unwrap().iter().enumerate() {
                        assert_eq!(entry["width"], 720);
                        assert_eq!(entry["height"], 1280);
                        assert_eq!(entry.get("cover").is_some(), i == 0);
                        assert_eq!(entry.get("thumbnail").is_some(), i == 0);
                        assert_eq!(fields.contains_key(&format!("thumbnail_0_{i}")), i == 0);
                    }
                }
                _ => panic!("unexpected request"),
            }
            axum::Json(json!({"ok":true,"result":{}})).into_response()
        }
    }))
    .await;
    cfg.telegram_url = server.url.clone();
    cfg.bot_token = "fixture".into();
    let s = test_support::service(cfg, &server.url).await;
    let dl = Downloader::new(s.clone()).unwrap();
    let tg = Telegram::new(dl.clone()).unwrap();
    let reel = |cover: &str| json!({"url":format!("{}/video",server.url), "type":"video","thumbnail":format!("{}/{cover}",server.url)});
    for (chat, items) in [
        (1, json!([reel("portrait")])),
        (2, json!([reel("square")])),
        (3, json!([reel("portrait"), reel("square")])),
    ] {
        let plan = plan(&dl, items, json!({"chat_id":chat}), false);
        // Make cover selection deterministic even on a loaded CI worker.
        for item in &plan.items {
            tg.thumbnail(item, false, None).await.unwrap();
        }
        let mut event = Event::default();
        let res = tg
            .send(plan, &Operation::default(), &mut event)
            .await
            .unwrap();
        assert_eq!(res.status, 200);
    }
    test_support::close(&s).await;
}

#[tokio::test]
async fn standalone_thumbnails_coalesce_concurrent_misses_and_account_spool_memory() {
    let mut cfg = crate::Config::fixture();
    let cover_bytes =
        Bytes::from_static(include_bytes!("../../tests/fixtures/media/animated.webp"));
    let cover_calls = Arc::new(AtomicUsize::new(0));
    let cover_entered = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let (cc, ce, g) = (cover_calls.clone(), cover_entered.clone(), gate.clone());
    let server = Server::new(Router::new().fallback(move |req: Request| {
        let cover = cover_bytes.clone();
        let (cc, ce, g) = (cc.clone(), ce.clone(), g.clone());
        async move {
            match req.uri().path() {
                "/cover" => {
                    cc.fetch_add(1, Ordering::SeqCst);
                    ce.notify_one();
                    g.notified().await;
                    ([("content-type", "image/webp")], cover).into_response()
                }
                "/video" => (
                    [("content-type", "video/mp4")],
                    Bytes::from(mp4::video_fixture(32 << 10, 640, 480, true)),
                )
                    .into_response(),
                "/botfixture/sendVideo" => {
                    let fields = parts(req).await;
                    assert!(
                        fields.contains_key("thumbnail_file"),
                        "expected thumbnail_file in multipart upload"
                    );
                    (
                        StatusCode::OK,
                        [("content-type", "application/json")],
                        r#"{"ok":true,"result":{"message_id":88}}"#,
                    )
                        .into_response()
                }
                other => panic!("unexpected path {other}"),
            }
        }
    }))
    .await;
    cfg.telegram_url = server.url.clone();
    cfg.bot_token = "fixture".into();
    cfg.thumbnail_wait = Duration::from_secs(3);
    let s = test_support::service(cfg, &server.url).await;
    let dl = Downloader::new(s.clone()).unwrap();
    let tg = Arc::new(Telegram::new(dl.clone()).unwrap());
    let b = s.assets.batch(Route::Legacy);
    let post = normalize::legacy(
        &b,
        "source",
        &json!({
            "media": [{
                "url": format!("{}/video", server.url),
                "type": "video",
                "thumbnail": format!("{}/cover", server.url)
            }]
        }),
    )
    .unwrap();
    let p1 = Plan::from_post(
        &s,
        &post,
        json!({"chat_id": 1}).as_object().unwrap().clone(),
        false,
    )
    .unwrap();
    let p2 = Plan::from_post(
        &s,
        &post,
        json!({"chat_id": 2}).as_object().unwrap().clone(),
        false,
    )
    .unwrap();

    let tg1 = tg.clone();
    let t1 = tokio::spawn(async move {
        let op = Operation::default();
        let mut ev = Event::default();
        tg1.send(p1, &op, &mut ev).await
    });
    // The publisher must own the cover key before the second delivery starts.
    timeout(Duration::from_secs(2), cover_entered.notified())
        .await
        .unwrap();
    let op = Operation::default();
    let mut event = Event::default();
    let second = tg.send(p2, &op, &mut event);
    tokio::pin!(second);
    assert!(futures_util::poll!(&mut second).is_pending());
    gate.notify_waiters();
    let (first, second) = tokio::join!(t1, second);
    first.unwrap().unwrap();
    second.unwrap();
    assert_eq!(cover_calls.load(Ordering::SeqCst), 1);
    assert_eq!(dl.store.used(), 0);
    test_support::close(&s).await;
}
