use super::*;
use crate::test_support::{jpeg, parts};
use axum::{Json, response::Redirect};

const SHORT: &str = "https://pin.it/Abc4?source=share";
const CANONICAL: &str = "https://www.pinterest.com/pin/1098245059138853643/";

async fn post(app: &Router, path: &str, input: Value) -> (u16, HeaderMap, Bytes) {
    execute(
        app,
        request("POST", path, true)
            .body(Body::from(input.to_string()))
            .unwrap(),
    )
    .await
}

async fn upstream(req: Request, calls: Arc<AtomicUsize>) -> Response {
    let host = req.uri().host().unwrap();
    let path = req.uri().path();
    assert_eq!(req.headers()["user-agent"], crate::net::BROWSER);
    for h in ["authorization", "cookie", "x-guest-token"] {
        assert!(!req.headers().contains_key(h));
    }
    if host != "www.pinterest.com" {
        assert!(!req.headers().contains_key("x-pinterest-pws-handler"));
    }
    match (host, path) {
        ("pin.it", "/Abc4") => {
            Redirect::permanent("https://api.pinterest.com/url_shortener/Abc4/redirect/")
                .into_response()
        }
        ("api.pinterest.com", "/url_shortener/Abc4/redirect/") => {
            Redirect::temporary("https://www.pinterest.de/pin/1098245059138853643/sent/?sender=123")
                .into_response()
        }
        ("www.pinterest.com", "/resource/PinResource/get/") => {
            calls.fetch_add(1, Ordering::SeqCst);
            let params: std::collections::HashMap<_, _> =
                url::form_urlencoded::parse(req.uri().query().unwrap().as_bytes()).collect();
            let options: Value = serde_json::from_str(&params["data"]).unwrap();
            assert_eq!(options["options"]["id"], "1098245059138853643");
            assert_eq!(options["options"]["field_set_key"], "unauth_react_main_pin");
            Json(json!({"resource_response":{"data":{
                "id":"1098245059138853643","privacy":"public","reaction_counts":{"1":175,"5":100},
                "description":"Caption from PinResource",
                "story_pin_data":{"page_count":1,"pages":[{"blocks":[{"video":{"video_list":{"V_HLSV3_MOBILE":{"url":"https://v1.pinimg.com/videos/stream.m3u8","duration":14201}}}}]}]}
            }}})).into_response()
        }
        ("www.pinterest.com", "/pin/1098245059138853643/") => {
            let data = json!({"entityId":"1098245059138853643","storyPinData":{"pages":[{"blocks":[{"videoDataV2":{
                "seoViewCount":"184353",
                "videoList720P":{"v720P":{"url":"https://v1.pinimg.com/videos/clip.mp4","thumbnail":"https://i.pinimg.com/cover.jpg","duration":14201,"width":360,"height":640}}
            }}]}]}});
            let props = json!({"initialReduxState":{"pins":{"1098245059138853643":{
                "id":"1098245059138853643","images":{"orig":{"url":"https://i.pinimg.com/poster.jpg"}}
            }}}});
            format!(r#"<script id="__PWS_INITIAL_PROPS__">{props}</script><script>window.__PWS_RELAY_REGISTER_COMPLETED_REQUEST__("q", {{"data":{{"v3GetPinQueryv2":{{"data":{data}}}}}}});</script>"#).into_response()
        }
        ("v1.pinimg.com", "/videos/clip.mp4") => {
            mp4::video_fixture(160_000, 360, 640, true).into_response()
        }
        ("i.pinimg.com", "/cover.jpg") => jpeg(180, 320).into_response(),
        _ => panic!("unexpected Pinterest request {host}{path}"),
    }
}

#[tokio::test]
async fn pinterest_shares_use_the_proxy_for_resolution_post_fallback_cdn_and_cover() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let proxy = Server::new(Router::new().fallback(move |r| upstream(r, count.clone()))).await;
    let telegram = Server::new(Router::new().fallback(|req: Request| async move {
        let method = req.uri().path().to_owned();
        let fields = parts(req).await;
        match method.as_str() {
            "/botfixture/sendVideo" => {
                assert_eq!(fields["duration"], "15");
                assert_eq!(fields["width"], "360");
                assert_eq!(fields["height"], "640");
                assert_eq!(fields["thumbnail_file"], jpeg(180, 320));
                assert_eq!(
                    fields["video_file"],
                    mp4::video_fixture(160_000, 360, 640, true)
                );
            }
            "/botfixture/sendDocument" => {
                assert_eq!(
                    fields["document_file"],
                    mp4::video_fixture(160_000, 360, 640, true)
                );
                assert!(!fields.contains_key("duration"));
            }
            _ => panic!("unexpected Telegram method"),
        }
        Json(json!({"ok":true,"result":{"message_id":42}}))
    }))
    .await;
    let mut cfg = crate::Config::fixture();
    cfg.bot_token = "fixture".into();
    cfg.telegram_url = telegram.url.clone();
    let service = test_support::proxy_service(cfg, &[&proxy.url]).await;
    let app = router(service.clone(), CancellationToken::new()).unwrap();
    let (code, _, raw) = post(&app, AUTO_EXTRACT, json!({"url":SHORT})).await;
    assert_eq!(code, 200, "{raw:?}");
    let body: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(body["platform"], "pinterest");
    assert_eq!(body["source_url"], SHORT);
    assert_eq!(body["resolved_url"], CANONICAL);
    assert_eq!(body["source_id"], "1098245059138853643");
    assert_eq!(body["likes"], 175);
    assert_eq!(body["caption"], "Caption from PinResource");
    assert_eq!(body["views"], 184353);
    assert_eq!(body["duration_seconds"], 15);
    assert_eq!(body["media"][0]["quality"], "360x640");
    assert!(!body.to_string().contains("pinimg.com"));
    let thumb = body["media"][0]["thumbnail"]["download_url"]
        .as_str()
        .unwrap();
    let (code, _, bytes) = execute(
        &app,
        request("GET", thumb, true).body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(bytes, jpeg(180, 320));
    let (code, _, raw) = post(&app, "/v1/pinterest/extractions", json!({"url":CANONICAL})).await;
    assert_eq!(code, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&raw).unwrap()["extraction_id"],
        body["extraction_id"]
    );
    for path in [DOWNLOAD, "/v1/pinterest/downloads"] {
        let (code, h, bytes) = post(&app, path, json!({"url":SHORT})).await;
        assert_eq!(code, 200, "{bytes:?}");
        assert_eq!(h["x-platform"], "pinterest");
        assert_eq!(bytes, mp4::video_fixture(160_000, 360, 640, true));
    }
    for (path, delivery, method) in [
        (AUTO_SEND, "media", "sendVideo"),
        (
            "/v1/pinterest/telegram-deliveries",
            "document",
            "sendDocument",
        ),
    ] {
        let (code,h,raw)=post(&app,path,json!({"source":{"extraction_id":body["extraction_id"]},"delivery":delivery,"telegram":{"chat_id":123}})).await;
        assert_eq!(code, 200, "{raw:?}");
        assert_eq!(h["x-telegram-method"], method);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let (code, _, _) = post(
        &app,
        "/v1/pinterest/extractions",
        json!({"url":CANONICAL,"refresh":true}),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    test_support::close(&service).await;
}

#[tokio::test]
async fn pinterest_tiers_use_the_best_complete_encode_and_check_its_actual_size_once() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let proxy = Server::new(Router::new().fallback(move |req: Request| {
        let count = count.clone();
        async move {
            match (req.uri().host().unwrap(), req.uri().path()) {
                ("www.pinterest.com", "/resource/PinResource/get/") => {
                    let encode = |tier| json!({
                        "url":format!("https://v1.pinimg.com/videos/iht/expMp4/movie_t{tier}.mp4"),
                        "duration":15967, "width":1080, "height":1920,
                        "thumbnail":"https://i.pinimg.com/frame.jpg"
                    });
                    Json(json!({"resource_response":{"data":{
                        "id":"1098245059138853643","reaction_counts":{"1":1744},
                        "videos":{"seo_view_count":591058,"video_list":{
                            "V_EXP3":encode(1),"V_720P":encode(4),"V_EXP5":encode(3)
                        }}
                    }}})).into_response()
                }
                ("v1.pinimg.com", "/videos/iht/expMp4/movie_t4.mp4") => {
                    assert_eq!(req.headers()["range"], "bytes=0-65535");
                    if count.fetch_add(1, Ordering::SeqCst) == 0 {
                        let mut bytes = mp4::video_fixture(180_000, 720, 1280, true);
                        bytes.truncate(65536);
                        (StatusCode::PARTIAL_CONTENT, bytes).into_response()
                    } else {
                        StatusCode::RANGE_NOT_SATISFIABLE.into_response()
                    }
                }
                _ => panic!("unexpected request {:?}", req.uri()),
            }
        }
    })).await;
    let service = test_support::proxy_service(crate::Config::fixture(), &[&proxy.url]).await;
    let app = router(service.clone(), CancellationToken::new()).unwrap();
    for (refresh, quality) in [
        (false, "720x1280"),
        (false, "720x1280"),
        (true, "1080x1920"),
    ] {
        let (code, _, raw) = post(
            &app,
            AUTO_EXTRACT,
            json!({"url":CANONICAL,"refresh":refresh}),
        )
        .await;
        assert_eq!(code, 200, "{raw:?}");
        let pin: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(pin["media"][0]["quality"], quality);
        assert_eq!(pin["duration_seconds"], 16);
        assert_eq!(pin["views"], 591058);
        assert_eq!(pin["likes"], 1744);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    test_support::close(&service).await;
}

#[tokio::test]
async fn pinterest_image_uses_full_resolution_when_the_advertised_original_is_denied() {
    let proxy = Server::new(Router::new().fallback(|req: Request| async move {
        match (req.uri().host().unwrap(), req.uri().path()) {
            ("www.pinterest.com", "/resource/PinResource/get/") => Json(json!({
                "resource_response": { "data": {
                    "id": "1098245059138853643",
                    "images": {
                        "orig": {"width":750, "height":1333, "url":"https://i.pinimg.com/originals/large.jpg"},
                        "736x": {"width":736, "height":1308, "url":"https://i.pinimg.com/736x/large.jpg"}
                    }
                }}
            })).into_response(),
            ("i.pinimg.com", "/originals/large.jpg") => axum::http::StatusCode::FORBIDDEN.into_response(),
            ("i.pinimg.com", "/1200x/large.jpg") => jpeg(750,1333).into_response(),
            _ => panic!("unexpected request or quality downgrade"),
        }
    })).await;
    let service = test_support::proxy_service(crate::Config::fixture(), &[&proxy.url]).await;
    let app = router(service.clone(), CancellationToken::new()).unwrap();
    let (code, _, bytes) = post(&app, "/v1/pinterest/downloads", json!({"url":CANONICAL})).await;
    assert_eq!(code, 200);
    assert_eq!(bytes, jpeg(750, 1333));
    test_support::close(&service).await;
}
