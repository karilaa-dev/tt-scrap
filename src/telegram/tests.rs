use super::*;
use crate::{
    media::mp4,
    model::Route,
    operation::Delivery,
    platform::normalize,
    test_support::{self, Server, TestDb},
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
    let Some(mut t) = TestDb::new().await else {
        return;
    };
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
    t.cfg.telegram_url = mock.url.clone();
    t.cfg.bot_token = "fixture".into();
    let s = test_support::service(t.cfg.clone(), &mock.url).await;
    let dl = Downloader::new(s.clone()).unwrap();
    let tg = Telegram::new(dl.clone()).unwrap();
    let plan = plan(
        &dl,
        json!([{"url":format!("{}/video",mock.url),"type":"video"}]),
        json!({"chat_id":42}),
        false,
    );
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
    assert_eq!(dl.store.used(), 0);
    assert!(expected.len() > 250000);
    test_support::close(&s).await;
    t.close().await;
}

#[tokio::test]
async fn documents_preflight_every_item_convert_webp_and_report_partial_delivery() {
    let Some(mut t) = TestDb::new().await else {
        return;
    };
    t.cfg.download_attempts = 1;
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
    t.cfg.telegram_url = server.url.clone();
    t.cfg.bot_token = "fixture".into();
    let s = test_support::service(t.cfg.clone(), &server.url).await;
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
    t.close().await;
}
