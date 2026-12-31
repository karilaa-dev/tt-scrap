use super::*;
use crate::test_support::{jpeg, parts, x_post};
use axum::Json;

const POST: &str = "https://x.com/example/status/123";
const ALIAS: &str = "https://twitter.com/i/web/status/123/video/2?s=20";

async fn post(app: &Router, path: &str, input: Value) -> (u16, HeaderMap, Bytes) {
    execute(
        app,
        request("POST", path, true)
            .body(Body::from(input.to_string()))
            .unwrap(),
    )
    .await
}

#[derive(Clone, Copy, PartialEq)]
enum Fixture {
    Album,
    OversizedAlbum,
    RotatedVideo,
    Gif,
}

async fn proxy(r: Request, lookups: Arc<AtomicUsize>, fixture: Fixture) -> Response {
    let host = r.uri().host().unwrap();
    assert_eq!(r.headers()["user-agent"], crate::net::BROWSER);
    assert!(!r.headers().contains_key("cookie"));
    if host == "api.x.com" {
        assert!(r.headers().contains_key("authorization"));
        if r.uri().path() == "/1.1/guest/activate.json" {
            assert_eq!(r.method(), Method::POST);
            assert!(!r.headers().contains_key("x-guest-token"));
            return Json(json!({"guest_token":"7654321"})).into_response();
        }
        assert_eq!(r.method(), Method::GET);
        assert!(r.uri().path().ends_with("/TweetResultByRestId"));
        assert_eq!(r.headers()["x-guest-token"], "7654321");
        let params: std::collections::HashMap<_, _> =
            url::form_urlencoded::parse(r.uri().query().unwrap().as_bytes()).collect();
        let variables: Value = serde_json::from_str(&params["variables"]).unwrap();
        assert_eq!(variables["tweetId"], "123");
        let features: Value = serde_json::from_str(&params["features"]).unwrap();
        assert_eq!(features["view_counts_everywhere_api_enabled"], true);
        lookups.fetch_add(1, Ordering::SeqCst);
        let mut tweet = x_post("123");
        if fixture == Fixture::OversizedAlbum {
            tweet["legacy"]["extended_entities"]["media"] = Value::Array(
                (0..51)
                    .map(|i| {
                        json!({
                            "type": "photo",
                            "media_url_https": format!("https://pbs.twimg.com/media/{i}.jpg")
                        })
                    })
                    .collect(),
            );
        } else if fixture != Fixture::Album {
            tweet["legacy"]["extended_entities"]["media"]
                .as_array_mut()
                .unwrap()
                .remove(0);
        }
        if fixture == Fixture::Gif {
            let gif = &mut tweet["legacy"]["extended_entities"]["media"][0];
            gif["type"] = json!("animated_gif");
            gif["video_info"]
                .as_object_mut()
                .unwrap()
                .remove("duration_millis");
        }
        return Json(json!({"data":{"tweetResult":{"result":tweet}}})).into_response();
    }
    for header in [
        "authorization",
        "x-guest-token",
        "x-twitter-active-user",
        "x-twitter-client-language",
    ] {
        assert!(!r.headers().contains_key(header));
    }
    match (host, r.uri().path()) {
        ("pbs.twimg.com", path) if fixture == Fixture::OversizedAlbum => {
            let index: u16 = path.strip_prefix("/media/").unwrap().parse().unwrap();
            jpeg(100 + index, 100).into_response()
        }
        ("pbs.twimg.com", "/media/example") => {
            assert!(matches!(
                r.uri().query(),
                Some("format=jpg&name=orig" | "format=jpg&name=small")
            ));
            jpeg(320, 180).into_response()
        }
        ("pbs.twimg.com", "/cover.jpg") => {
            if fixture == Fixture::RotatedVideo {
                // The JPEG can arrive after the usual 50 ms streaming grace.
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                return jpeg(180, 320).into_response();
            }
            jpeg(320, 180).into_response()
        }
        ("video.twimg.com", "/vid/avc1/640x360/main.mp4") => {
            assert_eq!(r.uri().query(), Some("tag=12"));
            if fixture == Fixture::RotatedVideo {
                // The trailing transform rotates the 640x360 rendition to portrait.
                let bytes = Bytes::from(mp4::rotated_fixture(250_000));
                let length = bytes.len().to_string();
                let stream = async_stream::stream! {
                    yield Ok::<_, std::io::Error>(bytes.slice(..150_000));
                    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
                    yield Ok(bytes.slice(150_000..));
                };
                return ([("content-length", length)], Body::from_stream(stream)).into_response();
            }
            mp4::video_fixture(140_000, 640, 360, true).into_response()
        }
        _ => panic!("unexpected upstream request"),
    }
}

#[tokio::test]
async fn oversized_x_album_delivers_the_first_fifty_photos_in_order() {
    let calls = Arc::new(AtomicUsize::new(0));
    let transport = Server::new(
        Router::new().fallback(move |r: Request| proxy(r, calls.clone(), Fixture::OversizedAlbum)),
    )
    .await;
    let uploads = Arc::new(AtomicUsize::new(0));
    let sent = uploads.clone();
    let telegram = Server::new(Router::new().fallback(move |r: Request| {
        let batch = sent.fetch_add(1, Ordering::SeqCst);
        async move {
            assert_eq!(r.uri().path(), "/botfixture/sendMediaGroup");
            let args = parts(r).await;
            let media: Vec<Value> = serde_json::from_slice(&args["media"]).unwrap();
            assert_eq!(media.len(), 10);
            for (i, item) in media.iter().enumerate() {
                let field = format!("media_{batch}_{i}");
                assert_eq!(item["type"], "photo");
                assert_eq!(item["media"], format!("attach://{field}"));
                assert_eq!(args[&field], jpeg(100 + (batch * 10 + i) as u16, 100));
            }
            Json(json!({"ok":true,"result":[]}))
        }
    }))
    .await;
    let mut cfg = crate::Config::fixture();
    cfg.telegram_url = telegram.url.clone();
    cfg.bot_token = "fixture".into();
    let service = test_support::proxy_service(cfg, &[&transport.url]).await;
    let app = router(service.clone(), CancellationToken::new()).unwrap();
    let (status, _, data) = post(
        &app,
        "/v1/x/telegram-deliveries",
        json!({"source":{"url":POST},"telegram":{"chat_id":123}}),
    )
    .await;
    assert_eq!(status, 200, "{data:?}");
    assert_eq!(uploads.load(Ordering::SeqCst), 5);
    test_support::close(&service).await;
}

#[tokio::test]
async fn x_gif_sends_an_animation_or_the_complete_mp4_document() {
    let calls = Arc::new(AtomicUsize::new(0));
    let transport = Server::new(
        Router::new().fallback(move |r: Request| proxy(r, calls.clone(), Fixture::Gif)),
    )
    .await;
    let telegram = Server::new(Router::new().fallback(move |r: Request| async move {
        let method = r.uri().path().to_owned();
        let args = parts(r).await;
        assert_eq!(args["caption"], "source");
        for key in [
            "supports_streaming",
            "start_timestamp",
            "cover",
            "video",
            "duration",
        ] {
            assert!(!args.contains_key(key));
        }
        let expected = mp4::video_fixture(140_000, 640, 360, true);
        match method.as_str() {
            "/botfixture/sendAnimation" => {
                assert_eq!(args["animation"], "attach://animation_file");
                assert_eq!(args["animation_file"], expected);
                assert_eq!(args["width"], "640");
                assert_eq!(args["height"], "360");
            }
            "/botfixture/sendDocument" => {
                assert_eq!(args["document"], "attach://document_file");
                assert_eq!(args["document_file"], expected);
                assert_eq!(args["disable_content_type_detection"], "true");
                assert!(!args.contains_key("animation"));
            }
            _ => panic!("unexpected method {method}"),
        }
        Json(json!({"ok":true,"result":{"message_id":1}}))
    }))
    .await;
    let mut cfg = crate::Config::fixture();
    cfg.telegram_url = telegram.url.clone();
    cfg.bot_token = "fixture".into();
    let service = test_support::proxy_service(cfg, &[&transport.url]).await;
    let app = router(service.clone(), CancellationToken::new()).unwrap();
    let (status, _, data) = post(&app, "/v1/x/extractions", json!({"url":POST})).await;
    assert_eq!(status, 200, "{data:?}");
    let body: Value = serde_json::from_slice(&data).unwrap();
    assert_eq!(body["media"][0]["is_animated_gif"], true);
    assert_eq!(body["media"][0]["asset"]["filename"], "123.mp4");
    for (mode, method) in [("media", "sendAnimation"), ("document", "sendDocument")] {
        let mut telegram = json!({"chat_id":123,"caption":"source"});
        if mode == "media" {
            telegram["supports_streaming"] = json!(true);
        }
        let (status, headers, data) = post(&app, "/v1/x/telegram-deliveries",
            json!({"source":{"extraction_id":body["extraction_id"]},"delivery":mode,"telegram":telegram})).await;
        assert_eq!(status, 200, "{data:?}");
        assert_eq!(headers["x-telegram-method"], method);
    }
    test_support::close(&service).await;
}

#[tokio::test]
async fn x_video_uses_trailing_rotation_for_dimensions_and_cover() {
    let calls = Arc::new(AtomicUsize::new(0));
    let transport = Server::new(
        Router::new().fallback(move |r: Request| proxy(r, calls.clone(), Fixture::RotatedVideo)),
    )
    .await;
    let telegram = Server::new(Router::new().fallback(move |r: Request| async move {
        assert_eq!(r.uri().path(), "/botfixture/sendVideo");
        let args = parts(r).await;
        assert_eq!(args["width"], "360");
        assert_eq!(args["height"], "640");
        assert_eq!(args["duration"], "5");
        assert_eq!(args["thumbnail_file"], jpeg(180, 320));
        Json(json!({"ok":true,"result":{"message_id":1}}))
    }))
    .await;
    let mut cfg = crate::Config::fixture();
    cfg.telegram_url = telegram.url.clone();
    cfg.bot_token = "fixture".into();
    let service = test_support::proxy_service(cfg, &[&transport.url]).await;
    let app = router(service.clone(), CancellationToken::new()).unwrap();
    let (status, _, data) = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        post(
            &app,
            "/v1/x/telegram-deliveries",
            json!({"source":{"url":POST},"telegram":{"chat_id":123}}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(status, 200, "{data:?}");
    test_support::close(&service).await;
}

#[tokio::test]
async fn auto_and_fixed_routes_download_and_deliver_ordered_x_albums_through_the_shared_proxy() {
    let lookups = Arc::new(AtomicUsize::new(0));
    let calls = lookups.clone();
    let transport = Server::new(
        Router::new().fallback(move |r: Request| proxy(r, calls.clone(), Fixture::Album)),
    )
    .await;
    let uploads = Arc::new(AtomicUsize::new(0));
    let sent = uploads.clone();
    let telegram = Server::new(Router::new().fallback(move |r: Request| {
        let sent = sent.clone();
        async move {
            assert_eq!(r.uri().path(), "/botfixture/sendMediaGroup");
            let args = parts(r).await;
            let payload: Value = serde_json::from_slice(&args["media"]).unwrap();
            assert_eq!(payload.as_array().unwrap().len(), 2);
            assert_eq!(payload[0]["caption"], "album");
            assert!(payload[1]["caption"].is_null());
            assert_eq!(args["media_0_0"], jpeg(320, 180));
            assert_eq!(
                args["media_0_1"],
                mp4::video_fixture(140_000, 640, 360, true)
            );
            if sent.fetch_add(1, Ordering::SeqCst) == 0 {
                assert_eq!(payload[0]["type"], "photo");
                assert_eq!(payload[1]["type"], "video");
                assert_eq!(payload[1]["width"], 640);
                assert_eq!(payload[1]["height"], 360);
                assert_eq!(payload[1]["duration"], 5);
                assert!(payload[0].get("duration").is_none());
            } else {
                assert_eq!(payload[0]["type"], "document");
                assert_eq!(payload[1]["type"], "document");
                for key in ["width", "height", "duration", "thumbnail", "cover"] {
                    assert!(payload[1].get(key).is_none());
                }
            }
            Json(json!({"ok":true,"result":[{"message_id":1},{"message_id":2}]}))
        }
    }))
    .await;
    let mut cfg = crate::Config::fixture();
    cfg.telegram_url = telegram.url.clone();
    cfg.bot_token = "fixture".into();
    let service = test_support::proxy_service(cfg, &[&transport.url]).await;
    let app = router(service.clone(), CancellationToken::new()).unwrap();
    let (code, _, data) = post(&app, AUTO_EXTRACT, json!({"url":ALIAS})).await;
    assert_eq!(code, 200, "{data:?}");
    let body: Value = serde_json::from_slice(&data).unwrap();
    assert_eq!(body["platform"], "x");
    assert_eq!(body["source_url"], ALIAS);
    assert_eq!(body["source_id"], "123");
    assert_eq!(body["resolved_url"], POST);
    assert_eq!(body["likes"], 17);
    assert_eq!(body["views"], 4_294_967_296_i64);
    assert_eq!(body["media"].as_array().unwrap().len(), 2);
    for private in ["twimg.com", "7654321", "127.0.0.1", "authorization"] {
        assert!(!body.to_string().contains(private));
    }
    let (code, _, data) = post(&app, "/v1/x/extractions", json!({"url":POST})).await;
    assert_eq!(code, 200);
    let cached: Value = serde_json::from_slice(&data).unwrap();
    assert_eq!(cached["extraction_id"], body["extraction_id"]);
    let (code, headers, data) = execute(
        &app,
        request("POST", AUTO_EXTRACT, true)
            .header("accept", operation::NDJSON)
            .header("x-tt-operation-budget-ms", "5000")
            .body(Body::from(json!({"url":POST}).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(headers["content-type"], operation::NDJSON);
    let last: Value = serde_json::from_str(
        std::str::from_utf8(&data)
            .unwrap()
            .lines()
            .next_back()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(last["result"]["platform"], "x");
    assert_eq!(last["result"]["extraction_id"], body["extraction_id"]);
    let url = body["media"][0]["asset"]["download_url"].as_str().unwrap();
    let (code, _, photo) =
        execute(&app, request("GET", url, true).body(Body::empty()).unwrap()).await;
    assert_eq!(code, 200);
    assert_eq!(photo, jpeg(320, 180));
    for (path, request, expected) in [
        (
            DOWNLOAD,
            json!({"url":ALIAS}),
            Bytes::from(mp4::video_fixture(140_000, 640, 360, true)),
        ),
        ("/v1/x/downloads", json!({"url":ALIAS,"index":0}), photo),
    ] {
        let (status, headers, bytes) = post(&app, path, request).await;
        assert_eq!(status, 200);
        assert_eq!(headers["x-platform"], "x");
        assert_eq!(headers["x-source-id"], "123");
        assert_eq!(
            headers["x-content-sha256"],
            hex::encode(Sha256::digest(&expected))
        );
        assert_eq!(bytes, expected);
    }
    assert_eq!(
        post(&app, DOWNLOAD, json!({"url":POST,"index":2})).await.0,
        404
    );
    for (path, mode, source) in [
        (
            AUTO_SEND,
            "media",
            json!({"extraction_id":body["extraction_id"]}),
        ),
        (
            "/v1/x/telegram-deliveries",
            "document",
            json!({"url":ALIAS}),
        ),
    ] {
        let (status, headers, data) = post(
            &app,
            path,
            json!({"source":source,"delivery":mode,
            "telegram":{"chat_id":123,"caption":"album"}}),
        )
        .await;
        assert_eq!(status, 200, "{data:?}");
        assert_eq!(headers["x-telegram-method"], "sendMediaGroup");
    }
    assert_eq!(uploads.load(Ordering::SeqCst), 2);
    let invalid = json!({"source":{"url":POST},"delivery":"audio","telegram":{"chat_id":123}});
    assert_eq!(post(&app, AUTO_SEND, invalid).await.0, 422);
    let wrong_platform =
        json!({"source":{"extraction_id":body["extraction_id"]},"telegram":{"chat_id":123}});
    assert_eq!(post(&app, SEND, wrong_platform).await.0, 404);
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
    assert_eq!(service.tt.status().ready, 0);
    test_support::close(&service).await;
}
