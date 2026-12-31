use super::*;
use crate::{
    media::mp4,
    test_support::{self, Server},
};
use axum::{body::to_bytes, http::StatusCode, response::IntoResponse};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;
use uuid::Uuid;

mod pinterest;
mod x;

const RESOLVE: &str = "/v1/tiktok/resolutions";
const EXTRACT: &str = "/v1/tiktok/extractions";
const AUTO_EXTRACT: &str = "/v1/extractions";
const DOWNLOAD: &str = "/v1/downloads";
const TT_DOWNLOAD: &str = "/v1/tiktok/downloads";
const IG_DOWNLOAD: &str = "/v1/instagram/downloads";
const SEND: &str = "/v1/tiktok/telegram-deliveries";
const AUTO_SEND: &str = "/v1/telegram-deliveries";
const INPUT: &str = r#"{"url":" HTTPS://WWW.TIKTOK.COM:443/@x/video/1234567890123456789 "}"#;
const AUTH: &str = "bEaReR fixture-api-key-only";

fn request(method: &str, path: &str, auth: bool) -> axum::http::request::Builder {
    let mut r = Request::builder()
        .method(method)
        .uri(path)
        .header("x-request-id", "fixture-request");
    if auth {
        r = r.header("authorization", AUTH);
    }
    r
}

async fn execute(app: &Router, request: Request) -> (u16, HeaderMap, Bytes) {
    let r = app.clone().oneshot(request).await.unwrap();
    let (parts, body) = r.into_parts();
    let bytes = to_bytes(body, 2 << 20).await.unwrap();
    assert_eq!(parts.headers["x-request-id"], "fixture-request");
    if parts
        .headers
        .get("content-type")
        .is_none_or(|v| v != operation::NDJSON)
    {
        assert!(
            parts.headers["server-timing"]
                .to_str()
                .unwrap()
                .starts_with("app;dur=")
        );
    }
    (parts.status.as_u16(), parts.headers, bytes)
}

#[test]
fn authentication_correlation_and_path_redaction() {
    let mut h = HeaderMap::new();
    assert!(Uuid::parse_str(&request_id(&h)).is_ok());
    h.insert("x-request-id", "a".repeat(129).parse().unwrap());
    assert_eq!(request_id(&h).len(), 128);
    for token in [
        "",
        "Bearer",
        "Basic key",
        "Bearer  key",
        "Bearer key ",
        "Bearer wrong",
    ] {
        h.insert("authorization", token.parse().unwrap());
        assert!(authenticate(&h, "key").is_err());
    }
    h.insert("authorization", "bEaReR key".parse().unwrap());
    authenticate(&h, "key").unwrap();
    for (path, expected) in [
        ("/v1/assets/private", "/v1/assets/{token}"),
        ("/other/private", "/unknown"),
    ] {
        let log = RequestLog::new(
            "id",
            &Method::GET,
            Endpoint::lookup(path),
            Instant::now(),
            CancellationToken::new(),
        );
        assert_eq!(log.path, expected);
    }
}

#[tokio::test]
async fn public_http_contract_and_preflight_failures() {
    let s = test_support::service(crate::Config::fixture(), "http://127.0.0.1:1").await;
    let app = router(s.clone(), CancellationToken::new()).unwrap();
    for (method, path, auth, body, expected, contains) in [
        ("GET", "/health/live", false, "", 200, r#""status":"ok""#),
        (
            "GET",
            "/health/ready",
            false,
            "",
            503,
            "Instagram backend is not ready",
        ),
        ("GET", "/docs", false, "", 200, "SwaggerUIBundle"),
        ("GET", "/redoc", false, "", 200, "disable-telemetry"),
        ("GET", "/openapi.json", false, "", 200, "3.1.0"),
        (
            "GET",
            "/docs/oauth2-redirect",
            false,
            "",
            200,
            "window.close",
        ),
        ("GET", "/missing", false, "", 404, "Not Found"),
        ("GET", "/v1/assets/token/extra", false, "", 404, "Not Found"),
        (
            "GET",
            "/v1/assets/unknown",
            true,
            "",
            404,
            "asset_not_found_or_expired",
        ),
        ("GET", EXTRACT, false, "", 405, "Method Not Allowed"),
        (
            "POST",
            RESOLVE,
            false,
            INPUT,
            401,
            "authentication_required",
        ),
        ("POST", RESOLVE, false, "{", 422, "validation_error"),
        ("POST", RESOLVE, false, "null", 422, "validation_error"),
        ("POST", RESOLVE, false, "[]", 422, "validation_error"),
        (
            "POST",
            RESOLVE,
            true,
            INPUT,
            200,
            "https://www.tiktok.com/@x/video/1234567890123456789",
        ),
        (
            "POST",
            EXTRACT,
            true,
            r#"{"url":"mailto:x@example.com"}"#,
            422,
            "validation_error",
        ),
        ("POST", EXTRACT, true, "{}", 422, "validation_error"),
        ("POST", AUTO_EXTRACT, true, "{}", 422, "validation_error"),
        (
            "POST",
            AUTO_EXTRACT,
            true,
            r#"{"url":"https://example.com/post/1"}"#,
            400,
            "invalid_link",
        ),
        (
            "POST",
            DOWNLOAD,
            true,
            r#"{"url":"https://www.tiktok.com/@x/video/123","index":-1}"#,
            422,
            "validation_error",
        ),
        (
            "POST",
            AUTO_SEND,
            true,
            r#"{"source":{"url":"https://www.tiktok.com/@x/video/123"},"telegram":{"chat_id":1}}"#,
            503,
            "service_not_configured",
        ),
        (
            "POST",
            "/v1/tiktok/music",
            true,
            r#"{"video_id":123}"#,
            404,
            "Not Found",
        ),
        (
            "GET",
            "/v1/instagram/device-profiles",
            true,
            "",
            404,
            "Not Found",
        ),
        ("GET", "/v1/instagram/accounts", true, "", 404, "Not Found"),
        (
            "POST",
            "/v1/instagram/accounts/imports",
            true,
            "{}",
            404,
            "Not Found",
        ),
        (
            "GET",
            "/v1/tiktok/identities/preparations",
            true,
            "",
            404,
            "Not Found",
        ),
        (
            "POST",
            "/v1/tiktok/identities/preparations",
            true,
            "{}",
            404,
            "Not Found",
        ),
        (
            "POST",
            SEND,
            true,
            r#"{"source":{"extraction_id":"a"},"telegram":{"chat_id":1}}"#,
            503,
            "service_not_configured",
        ),
    ] {
        let req = request(method, path, auth)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let (status, h, data) = execute(&app, req).await;
        assert_eq!(status, expected, "{path}, {data:?}");
        assert_eq!(h["content-length"], data.len().to_string());
        assert!(
            String::from_utf8_lossy(&data).contains(contains),
            "{path} expected {contains}"
        );
        if status == 405 {
            assert_eq!(h["allow"], "POST");
        }
        if status >= 400 && !matches!(status, 404 | 405) {
            assert_eq!(
                serde_json::from_slice::<Value>(&data).unwrap()["error"]["request_id"],
                "fixture-request"
            );
        }
    }
    let (status, h, body) = execute(
        &app,
        request("HEAD", "/openapi.json", false)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    assert!(body.is_empty());
    assert_eq!(
        h["content-length"],
        include_bytes!("../../openapi.json").len().to_string()
    );
    let (status, h, _) = execute(
        &app,
        request("POST", "/v1/extractions/?q=a%2Fb", false)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, 307);
    assert_eq!(h["location"], "/v1/extractions?q=a%2Fb");
    for (mime, expected) in [
        ("application/json; charset=utf-8", 200),
        ("application/vnd.test+json", 200),
        ("text/plain", 422),
    ] {
        let req = request("POST", RESOLVE, true)
            .header("content-type", mime)
            .body(Body::from(INPUT))
            .unwrap();
        assert_eq!(execute(&app, req).await.0, expected);
    }
    let req = request("POST", RESOLVE, true)
        .body(Body::from(vec![b'x'; LIMIT + 1]))
        .unwrap();
    assert_eq!(execute(&app, req).await.0, 422);
    for (path, budget, attempt, auth, expected) in [
        (RESOLVE, "", "", true, 422),
        (RESOLVE, "", "2", true, 422),
        (RESOLVE, "0", "1", true, 422),
        (RESOLVE, "15001", "1", true, 422),
        (RESOLVE, "15000", "4", true, 422),
        ("/v1/instagram/extractions", "15000", "", true, 422),
        (RESOLVE, "15000", "1", false, 401),
    ] {
        let req = request("POST", path, auth)
            .header("accept", operation::NDJSON)
            .header("x-tt-operation-budget-ms", budget)
            .header(operation::ATTEMPT, attempt)
            .body(Body::from("{}"))
            .unwrap();
        let (status, h, _) = execute(&app, req).await;
        assert_eq!(status, expected);
        assert_eq!(h["content-type"], "application/json");
        if status == 401 {
            assert_eq!(h[operation::ATTEMPT], "1");
            assert_eq!(h["x-tt-safe-to-retry"], "true");
        }
    }
    let slow = Body::from_stream(futures_util::stream::pending::<std::io::Result<Bytes>>());
    let req = request("POST", RESOLVE, true)
        .header("x-tt-operation-budget-ms", "20")
        .body(slow)
        .unwrap();
    let (status, h, _) = execute(&app, req).await;
    assert_eq!(status, 504);
    assert_eq!(h["x-tt-safe-to-retry"], "true");
    test_support::close(&s).await;
}

async fn ndjson(response: reqwest::Response) -> Vec<Value> {
    assert_eq!(response.status(), 200);
    let h = response.headers();
    assert_eq!(h["content-type"], operation::NDJSON);
    assert_eq!(h["cache-control"], "no-store");
    assert_eq!(h["x-accel-buffering"], "no");
    assert!(!h.contains_key("content-length"));
    let text = response.text().await.unwrap();
    assert!(text.ends_with('\n'));
    let rows: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows[0]["stage"], "admission");
    assert_eq!(rows.last().unwrap()["type"], "terminal");
    assert_eq!(rows.iter().filter(|r| r["type"] == "terminal").count(), 1);
    rows
}

#[tokio::test]
async fn extraction_download_and_confirmed_delivery_over_http() {
    let mut cfg = crate::Config::fixture();
    let count = Arc::new(AtomicUsize::new(0));
    let cover_hits = Arc::new(AtomicUsize::new(0));
    let deliveries = count.clone();
    let covers = cover_hits.clone();
    let mut cover_jpg = Vec::new();
    jpeg_encoder::Encoder::new(&mut cover_jpg, 85)
        .encode(&[180u8; 64 * 64 * 3], 64, 64, jpeg_encoder::ColorType::Rgb)
        .unwrap();
    let cover_bytes = Bytes::from(cover_jpg);
    let mock = Server::new(Router::new().fallback(move |r: Request| {
        let deliveries = deliveries.clone();
        let covers = covers.clone();
        let cover_bytes = cover_bytes.clone();
        async move {
            match r.uri().path() {
                "/service/2/device_register/" => {
                    r#"{"device_id_str":"1234567890123456","install_id_str":"2345678901234567"}"#
                        .into_response()
                }
                "/ms/get_seed" => include_bytes!("../../tests/fixtures/sdk-seed.bin")
                    .as_slice()
                    .into_response(),
                "/aweme/v1/aweme/detail/" => {
                    let host = r.headers()["host"].to_str().unwrap();
                    axum::Json(json!({"aweme_detail":{
                        "aweme_id":"1234567890123456789",
                        "music":{"title":"test","play_url":{"url_list":[format!("http://{host}/audio")]}},
                        "video":{
                            "duration":3100,
                            "cover":{"url_list":[format!("http://{host}/cover")]},
                            "play_addr":{"url_list":[format!("http://{host}/video")]}
                        }
                    }}))
                    .into_response()
                }
                "/convert" => {
                    let host = r.headers()["host"].to_str().unwrap();
                    axum::Json(json!({
                        "media":[{"type":"video","url":format!("http://{host}/video"),"thumbnail":format!("http://{host}/cover")}]
                    }))
                    .into_response()
                }
                "/video" => ([("content-type", "video/mp4")], mp4::video_fixture(160_000, 640, 640, true)).into_response(),
                "/audio" => ([("content-type", "audio/mpeg")], b"ID3\x03\x00\x00\x00\x00\x00\x00mp3".as_slice()).into_response(),
                "/cover" => {
                    covers.fetch_add(1, Ordering::SeqCst);
                    ([("content-type", "image/jpeg")], cover_bytes).into_response()
                }
                "/botfixture/sendVideo" => {
                    let data = to_bytes(r.into_body(), 2 << 20).await.unwrap();
                    let body = String::from_utf8_lossy(&data);
                    assert!(body.contains("attach://video_file"));
                    assert!(body.contains("attach://thumbnail_file"));
                    deliveries.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({"ok":true,"result":{"message_id":1}})).into_response()
                }
                "/botfixture/sendAudio" => {
                    let data = to_bytes(r.into_body(), 2 << 20).await.unwrap();
                    assert!(String::from_utf8_lossy(&data).contains("attach://audio_file"));
                    deliveries.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({"ok":true,"result":{"message_id":2}})).into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    }))
    .await;
    cfg.telegram_url = mock.url.clone();
    cfg.bot_token = "fixture".into();
    cfg.legacy_fallback = true;
    cfg.rapid_key = "fixture".into();
    cfg.rapid_url = mock.url.clone();
    let s = test_support::service(cfg, &mock.url).await;
    let server = Server::new(router(s.clone(), CancellationToken::new()).unwrap()).await;
    let client = crate::net::client_builder("", 4)
        .unwrap()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let get = |path: &str| {
        client
            .get(format!("{}{path}", server.url))
            .header("authorization", AUTH)
    };
    let post = |path: &str| {
        client
            .post(format!("{}{path}", server.url))
            .header("authorization", AUTH)
            .header("x-tt-operation-budget-ms", "4000")
            .header(operation::ATTEMPT, "2")
    };
    assert_eq!(get("/health/ready").send().await.unwrap().status(), 200);
    let res = post(EXTRACT).body(INPUT).send().await.unwrap();
    assert_eq!(res.headers()["x-tt-delivery-state"], "not_started");
    assert_eq!(res.headers()["x-tt-safe-to-retry"], "false");
    assert_eq!(res.headers()[operation::ATTEMPT], "2");
    let post_data: Value = res.json().await.unwrap();
    assert_eq!(post_data["source_id"], "1234567890123456789");
    assert_eq!(post_data["duration_seconds"], 3);
    assert!(!post_data.to_string().contains("127.0.0.1"));
    let url = post_data["media"][0]["download_url"].as_str().unwrap();
    let download = get(url).send().await.unwrap();
    let mp4 = mp4::video_fixture(160_000, 640, 640, true);
    let digest = hex::encode(Sha256::digest(&mp4));
    if download.status() != 200 {
        panic!("asset response {}", download.text().await.unwrap());
    }
    assert_eq!(download.headers()["x-content-sha256"], digest);
    assert_eq!(download.headers()["etag"], format!("\"{digest}\""));
    assert_eq!(download.headers()["cache-control"], "private, no-store");
    assert_eq!(download.headers()["content-type"], "video/mp4");
    assert_eq!(download.bytes().await.unwrap(), mp4);

    // Auto-detecting extraction (both TikTok and Instagram)
    let auto_tt: Value = post(AUTO_EXTRACT)
        .body(INPUT)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(auto_tt["platform"], "tiktok");
    assert_eq!(auto_tt["source_id"], "1234567890123456789");

    let ig_url = "https://www.instagram.com/reel/DYm5N7px50o/";
    let auto_ig: Value = client
        .post(format!("{}{AUTO_EXTRACT}", server.url))
        .header("authorization", AUTH)
        .json(&json!({"url": ig_url}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(auto_ig["platform"], "instagram");
    assert_eq!(auto_ig["source_id"], "DYm5N7px50o");

    // One-off download endpoints (auto-detect, TikTok, Instagram, and out-of-range index)
    for (path, req_url, expected_platform, expected_id) in [
        (
            DOWNLOAD,
            "https://www.tiktok.com/@x/video/1234567890123456789",
            "tiktok",
            "1234567890123456789",
        ),
        (
            TT_DOWNLOAD,
            "https://www.tiktok.com/@x/video/1234567890123456789",
            "tiktok",
            "1234567890123456789",
        ),
        (DOWNLOAD, ig_url, "instagram", "DYm5N7px50o"),
        (IG_DOWNLOAD, ig_url, "instagram", "DYm5N7px50o"),
    ] {
        let dl = client
            .post(format!("{}{path}", server.url))
            .header("authorization", AUTH)
            .json(&json!({"url": req_url}))
            .send()
            .await
            .unwrap();
        assert_eq!(dl.status(), 200, "{path}");
        assert_eq!(dl.headers()["x-platform"], expected_platform);
        assert_eq!(dl.headers()["x-source-id"], expected_id);
        assert_eq!(dl.headers()["x-content-sha256"], digest);
        assert_eq!(dl.bytes().await.unwrap(), mp4);
    }
    let oob = client
        .post(format!("{}{DOWNLOAD}", server.url))
        .header("authorization", AUTH)
        .json(&json!({"url": ig_url, "index": 5}))
        .send()
        .await
        .unwrap();
    assert_eq!(oob.status(), 404);

    // NDJSON validation failure on auto-detecting extraction
    let bad = post(AUTO_EXTRACT)
        .header("accept", operation::NDJSON)
        .body("{}")
        .send()
        .await
        .unwrap();
    let frames = ndjson(bad).await;
    assert_eq!(frames[1]["status"], 422);
    assert_eq!(frames[1]["outcome"], "failed");
    assert_eq!(frames[1]["error_code"], "validation_error");
    assert_eq!(frames[1]["safe_to_retry"], true);

    // TikTok Telegram delivery + coalesced cover-only prefetch (1 TikTok + 1 Instagram cover)
    let res = post(SEND)
        .header("accept", operation::NDJSON)
        .json(&json!({
            "source":{"extraction_id":post_data["extraction_id"]},"telegram":{"chat_id":1}
        }))
        .send()
        .await
        .unwrap();
    let frames = ndjson(res).await;
    assert_eq!(frames.len(), 3, "{frames:?}");
    assert_eq!(frames[1]["type"], "delivery_commit");
    assert_eq!(frames[2]["delivery_state"], "confirmed");
    assert_eq!(frames[2]["safe_to_retry"], false);
    assert_eq!(frames[2]["result"]["ok"], true);
    assert!(cover_hits.load(Ordering::SeqCst) <= 2);

    // Auto-detecting Telegram delivery: by extraction_id (Instagram), by url (TikTok), and by video_id (audio)
    let ig_deliv = client
        .post(format!("{}{AUTO_SEND}", server.url))
        .header("authorization", AUTH)
        .json(&json!({
            "source":{"extraction_id":auto_ig["extraction_id"]},"telegram":{"chat_id":1}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ig_deliv.status(), 200);
    assert_eq!(ig_deliv.headers()["x-telegram-method"], "sendVideo");
    // Instagram delivery also hit the prefetched thumbnail cache with zero extra cover fetches.
    assert_eq!(cover_hits.load(Ordering::SeqCst), 2);

    let audio_deliv = post(AUTO_SEND)
        .header("accept", operation::NDJSON)
        .json(&json!({
            "source":{"video_id":"1234567890123456789"},"delivery":"audio","telegram":{"chat_id":1}
        }))
        .send()
        .await
        .unwrap();
    let frames = ndjson(audio_deliv).await;
    assert_eq!(frames.last().unwrap()["delivery_state"], "confirmed");

    assert_eq!(count.load(Ordering::SeqCst), 3);
    drop(server);
    test_support::close(&s).await;
}

#[test]
fn extraction_schemas_share_the_post_media_limit() {
    let spec: Value = serde_json::from_str(include_str!("../../openapi.json")).unwrap();
    for platform in ["TikTok", "Instagram", "X"] {
        let schema = &spec["components"]["schemas"][format!("{platform}ExtractionResponse")];
        assert_eq!(
            schema["properties"]["media"]["maxItems"],
            crate::model::MAX_POST_MEDIA
        );
    }
}

#[test]
fn openapi_auto_telegram_source_one_of_is_mutually_exclusive() {
    let spec: Value = serde_json::from_str(include_str!("../../openapi.json")).unwrap();
    let branches = spec["components"]["schemas"]["AutoTelegramSource"]["oneOf"]
        .as_array()
        .expect("AutoTelegramSource.oneOf must be an array");
    assert_eq!(branches.len(), 3);
    let matches_branch = |branch: &Value, obj: &serde_json::Map<String, Value>| -> bool {
        let required = branch["required"].as_array().unwrap();
        let props = branch["properties"].as_object().unwrap();
        let no_extra = branch["additionalProperties"] == Value::Bool(false);
        assert!(
            no_extra,
            "each oneOf branch must forbid additionalProperties"
        );
        required
            .iter()
            .all(|k| obj.contains_key(k.as_str().unwrap()))
            && obj.keys().all(|k| props.contains_key(k))
    };
    for sample in [
        json!({"url": "https://www.tiktok.com/@a/video/1"}),
        json!({"extraction_id": "abc-123"}),
        json!({"video_id": 1234567890}),
    ] {
        let obj = sample.as_object().unwrap();
        let hits = branches.iter().filter(|b| matches_branch(b, obj)).count();
        assert_eq!(
            hits, 1,
            "selector {sample} must match exactly one oneOf branch"
        );
    }
    for invalid in [
        json!({}),
        json!({"url": "https://www.tiktok.com/@a/video/1", "extraction_id": "abc"}),
        json!({"url": "https://www.tiktok.com/@a/video/1", "extra": true}),
    ] {
        let obj = invalid.as_object().unwrap();
        let hits = branches.iter().filter(|b| matches_branch(b, obj)).count();
        assert_eq!(
            hits, 0,
            "invalid selector {invalid} must match zero branches"
        );
    }
    // Auto-extraction endpoint must declare NDJSON response media type.
    assert!(
        spec["paths"]["/v1/extractions"]["post"]["responses"]["200"]["content"]
            ["application/x-ndjson"]
            .is_object()
    );
}

#[tokio::test]
async fn shared_comment_resolution_matches_both_ids_and_survives_missing_text() {
    const DIRECT: &str =
        "https://www.tiktok.com/@user/video/123?share_comment_id=9223372036854775809";
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let proxy = Server::new(Router::new().fallback(move |r: Request| {
        let seen = seen.clone();
        async move {
            assert_eq!(r.uri().host(), Some("www.tiktok.com"));
            if r.uri().path() == "/t/example" {
                return axum::response::Redirect::temporary(DIRECT).into_response();
            }
            assert_eq!(r.uri().path(), "/api/comment/list/");
            assert!(!r.headers().contains_key("cookie"));
            assert_eq!(r.uri().query(), Some("aweme_id=123&count=1&cursor=0&aid=1988&insert_ids=9223372036854775809"));
            if seen.fetch_add(1, Ordering::SeqCst) == 1 {
                return StatusCode::TOO_MANY_REQUESTS.into_response();
            }
            axum::Json(json!({"status_code":0,"comments":[
                {"cid":"456","aweme_id":"123","text":"unrelated"},
                {"cid":"9223372036854775809","aweme_id":"456","text":"wrong post"},
                {"cid":"9223372036854775809","aweme_id":"123","text":"A & B","user":{"nickname":"private"}}
            ]})).into_response()
        }
    })).await;
    let service = test_support::proxy_service(crate::Config::fixture(), &[&proxy.url]).await;
    let app = router(service.clone(), CancellationToken::new()).unwrap();
    for (url, expected) in [
        ("https://www.tiktok.com/t/example", Some("A & B")),
        (DIRECT, None),
        (DIRECT, Some("A & B")),
        ("https://www.tiktok.com/@user/video/123", None),
        (
            "https://www.tiktok.com/@user/video/123?share_comment_id=bad",
            None,
        ),
    ] {
        let (status, _, data) = execute(
            &app,
            request("POST", RESOLVE, true)
                .body(Body::from(json!({"url":url}).to_string()))
                .unwrap(),
        )
        .await;
        assert_eq!(status, 200);
        let response: Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(response["source_id"], "123");
        assert_eq!(response["source_url"], url);
        assert_eq!(
            response.get("comment_text"),
            expected.map(Value::from).as_ref()
        );
        assert!(!response.to_string().contains("private"));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    test_support::close(&service).await;
}
