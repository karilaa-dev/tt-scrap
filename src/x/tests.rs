use super::*;
use crate::{
    model::{Assets, Details, Kind, Route},
    platform::{
        normalize,
        resolve::{self, Platform},
    },
    test_support::{self, Server, x_post},
};
use axum::{Json, Router, extract::Request, http::StatusCode, response::IntoResponse};
use serde_json::{Value, json};

#[test]
fn status_links_are_strict_and_attachment_indices_are_one_based() {
    for (raw, index) in [
        ("https://x.com/Example_2/status/123", None),
        ("https://twitter.com/i/web/status/123/?s=20", None),
        ("https://mobile.twitter.com/i/status/123/video/2", Some(1)),
        (
            "HTTPS://WWW.X.COM:443/example/statuses/123/photo/1#fragment",
            Some(0),
        ),
        (
            "https://x.com/A_1234567890123/status/123/photo/99/",
            Some(98),
        ),
    ] {
        assert_eq!(resolve::detect(raw).unwrap(), Platform::X);
        let link = resolve::x(raw).unwrap();
        assert_eq!(link.id, "123");
        assert_eq!(link.index, index);
    }
    for raw in [
        "http://x.com/u/status/123",
        "https://x.com.bad.example/u/status/123",
        "https://u@x.com/u/status/123",
        "https://x.com:8080/u/status/123",
        "https://x.com/user",
        "https://x.com/u/status/-123",
        "https://x.com/u/status/0123",
        "https://x.com/i/status/18446744073709551616",
        "https://x.com/u/status/1/photo/0",
        "https://x.com/u/status/1/photo/01",
        "https://x.com/u/status/1/photo/100",
        "https://x.com/u/status/123//",
        "https://x.com/u/status/123/photo/1//",
        "https://x.com/1234567890123456/status/123",
        "https://x.com/I/web/status/123",
        "https://x.com/u/status/123/replies",
        "https://x.com/u/../u/status/1",
        "https://fxtwitter.com/u/status/123",
    ] {
        assert!(resolve::x(raw).is_err(), "{raw}");
    }
}

#[test]
fn mixed_media_uses_post_counters_and_actual_progressive_renditions() {
    let assets = Assets::new(&Config::fixture());
    let batch = assets.batch(Route::X(3));
    let wrapped = json!({"__typename":"TweetWithVisibilityResults","tweet":x_post("123")});
    let post = normalize::x(&batch, "123", &wrapped, 5).unwrap();
    assert_eq!(post.creator_username.as_deref(), Some("example"));
    assert_eq!((post.likes, post.views), (Some(17), Some(4_294_967_296)));
    assert_eq!(post.content_type, "carousel");
    assert!(post.width.is_none() && post.height.is_none() && post.duration_seconds.is_none());
    let Details::X {
        caption,
        comments,
        created_at,
        media,
    } = &post.details
    else {
        panic!()
    };
    assert_eq!(caption.as_deref(), Some("Light & shade"));
    assert_eq!(*comments, Some(0));
    assert_eq!(
        created_at.unwrap().to_rfc3339(),
        "2026-01-01T13:45:21+00:00"
    );
    assert_eq!(media.len(), 2);
    assert_eq!((media[0].media_type, media[0].position), (Kind::Image, 0));
    assert_eq!((media[1].media_type, media[1].position), (Kind::Video, 1));
    assert_eq!(media[1].quality.as_deref(), Some("640x360"));
    assert_eq!(media[1].duration_seconds, Some(5));
    assert_eq!(
        assets.get_id(media[0].asset.asset_id).unwrap().urls,
        ["https://pbs.twimg.com/media/example?format=jpg&name=orig"]
    );
    assert_eq!(
        assets.get_id(media[1].asset.asset_id).unwrap().urls,
        ["https://video.twimg.com/vid/avc1/640x360/main.mp4?tag=12"]
    );
    assert!(assets.post_live(&post));
    for asset in media
        .iter()
        .flat_map(|m| [&m.asset, m.thumbnail.as_ref().unwrap()])
        .chain(&post.cover)
    {
        let source = assets.get_id(asset.asset_id).unwrap();
        assert!(matches!(*source.route, Route::X(3)));
        assert_eq!(source.extraction_id, batch.id);
    }
    assert!(!serde_json::to_string(&post).unwrap().contains("twimg.com"));
}

#[test]
fn photos_gifs_and_unknown_stats_keep_their_meaning() {
    let assets = Assets::new(&Config::fixture());
    let batch = assets.batch(Route::X(0));
    let mut data = x_post("123");
    data["core"]["user_results"]["result"] = json!({"legacy":{"screen_name":"old"}});
    data["views"] = json!({"state":"Enabled"});
    data["legacy"]["favorite_count"] = json!(0);
    data["legacy"]["extended_entities"] = Value::Null;
    data["legacy"]["entities"]["media"] = json!([{
        "type":"photo", "media_url_https":"https://pbs.twimg.com/media/p?format=png&name=large",
        "original_info":{"width":1200,"height":900}
    }]);
    data["note_tweet"] = json!({"note_tweet_results":{"result":{"text":"Full note"}}});
    let photo = normalize::x(&batch, "123", &data, 0).unwrap();
    assert_eq!((photo.likes, photo.views), (Some(0), None));
    assert_eq!(photo.creator_username.as_deref(), Some("old"));
    assert_eq!((photo.width, photo.height), (Some(1200), Some(900)));
    let Details::X { media, caption, .. } = photo.details else {
        panic!()
    };
    assert_eq!(caption.as_deref(), Some("Full note"));
    assert_eq!(media[0].asset.filename, "123.png");
    assert!(
        assets.get_id(media[0].asset.asset_id).unwrap().urls[0].ends_with("?format=png&name=orig")
    );
    data.as_object_mut().unwrap().remove("views");
    data["view_count_info"] = json!({"state":"EnabledWithCount","count":"0"});
    data["legacy"]["favorite_count"] = Value::Null;
    data["legacy"]["entities"]["media"] = json!([{
        "type":"animated_gif", "original_info":{"width":420,"height":180},
        "video_info":{"variants":[{"content_type":"video/mp4","bitrate":0,
            "url":"https://video.twimg.com/tweet_video/animation.mp4"}]}
    }]);
    let gif = normalize::x(&batch, "123", &data, 0).unwrap();
    assert_eq!(gif.content_type, "video");
    assert_eq!(
        (gif.width, gif.height, gif.duration_seconds),
        (Some(420), Some(180), None)
    );
    assert_eq!((gif.likes, gif.views), (None, Some(0)));
}

#[test]
fn rejects_unavailable_or_incomplete_posts_and_untrusted_urls() {
    let assets = Assets::new(&Config::fixture());
    let batch = assets.batch(Route::X(0));
    let code = |d: &Value| normalize::x(&batch, "123", d, 0).unwrap_err().code;
    assert_eq!(
        code(&json!({"__typename":"TweetUnavailable","reason":"Protected"})),
        "content_private"
    );
    assert_eq!(
        code(&json!({"__typename":"TweetTombstone"})),
        "content_deleted"
    );
    assert_eq!(code(&x_post("321")), "upstream_extraction_error");
    let mut data = x_post("123");
    assert_eq!(
        normalize::x(&batch, "123", &data, 4).unwrap_err().code,
        "content_too_long"
    );
    data["legacy"]["extended_entities"]["media"][1]["video_info"]["variants"] = json!([]);
    assert_eq!(code(&data), "upstream_extraction_error");
    data["legacy"]["extended_entities"]["media"] = json!([]);
    assert_eq!(code(&data), "no_media");
    for bad in [
        "http://pbs.twimg.com/p.jpg",
        "https://pbs.twimg.com.evil.example/p.jpg",
        "https://pbs.twimg.com:444/p.jpg",
        "https://u@pbs.twimg.com/p.jpg",
        "https://127.0.0.1/p.jpg",
    ] {
        data["legacy"]["extended_entities"]["media"] =
            json!([{"type":"photo","media_url_https":bad}]);
        assert_eq!(code(&data), "upstream_extraction_error");
    }
}

#[tokio::test]
async fn concurrent_posts_share_a_guest_and_rejections_refresh_it() {
    let activated = Arc::new(AtomicUsize::new(0));
    let count = activated.clone();
    let server = Server::new(Router::new().fallback(move |r: Request| {
        let count = count.clone();
        async move {
            assert_eq!(r.uri().host(), Some("api.x.com"));
            if r.method() == "POST" {
                let guest = count.fetch_add(1, Ordering::SeqCst) + 1;
                tokio::task::yield_now().await;
                return Json(json!({"guest_token":guest.to_string()}));
            }
            let variables = url::form_urlencoded::parse(r.uri().query().unwrap().as_bytes())
                .find(|(k, _)| k == "variables")
                .unwrap()
                .1;
            let v: Value = serde_json::from_str(&variables).unwrap();
            let id = v["tweetId"].as_str().unwrap();
            if r.headers()["x-guest-token"] == "1" && id == "3" {
                return Json(json!({"errors":[{"code":239,"message":"sensitive"}]}));
            }
            Json(json!({"data":{"tweetResult":{"result":x_post(id)}}}))
        }
    }))
    .await;
    let mut cfg = Config::fixture();
    cfg.retry_delay = Duration::ZERO;
    let s = test_support::x_service(cfg, &[&server.url]).await;
    let op = Operation::default();
    let (a, b, alias) = tokio::join!(
        s.x("https://x.com/i/status/1", false, &op),
        s.x("https://x.com/i/status/2", false, &op),
        s.x("https://twitter.com/user/status/1/photo/1", false, &op)
    );
    assert!(Arc::ptr_eq(&a.unwrap().post, &alias.unwrap().post));
    assert_eq!(b.unwrap().post.source_id, "2");
    assert_eq!(activated.load(Ordering::SeqCst), 1);
    s.x("https://x.com/i/status/3", false, &op).await.unwrap();
    assert_eq!(activated.load(Ordering::SeqCst), 2);
    test_support::close(&s).await;
}

#[tokio::test]
async fn concurrent_lookups_do_not_rotate_a_retry_back_to_a_failed_route() {
    let started = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let (begin, finish) = (started.clone(), resume.clone());
    let bad = Server::new(Router::new().fallback(move || {
        let wait = finish.clone();
        begin.notify_one();
        async move {
            wait.notified().await;
            StatusCode::BAD_GATEWAY
        }
    }))
    .await;
    let good = Server::new(Router::new().fallback(|request: Request| async move {
        if request.method() == "POST" {
            Json(json!({"guest_token":"21"}))
        } else {
            Json(json!({"data":{"tweetResult":{"result":{"__typename":"Tweet"}}}}))
        }
    }))
    .await;
    let mut cfg = Config::fixture();
    cfg.retry_delay = Duration::ZERO;
    cfg.info_attempts = 2;
    let cfg = Arc::new(cfg);
    let pool = identity::Pool::fixture_proxies(cfg.clone(), &[&bad.url, &good.url]);
    let client = Client::new(&pool);
    let op = Operation::default();
    let first = client.detail(&pool, &cfg, "1", &op);
    let concurrent = async {
        started.notified().await;
        let result = client.detail(&pool, &cfg, "2", &op).await;
        resume.notify_one();
        result
    };
    let (a, b) = timeout(Duration::from_secs(3), async {
        tokio::join!(first, concurrent)
    })
    .await
    .unwrap();
    assert_eq!(a.unwrap().0, 1);
    assert_eq!(b.unwrap().0, 1);
    assert!(pool.close().await);
}

#[tokio::test]
async fn x_reset_time_applies_to_one_route_and_does_not_consume_a_spurious_retry() {
    let proxy = Server::new(Router::new().fallback(|| async {
        let reset = chrono::Utc::now().timestamp() + 300;
        (
            StatusCode::TOO_MANY_REQUESTS,
            [("x-rate-limit-reset", reset.to_string())],
        )
    }))
    .await;
    let cfg = Arc::new(Config::fixture());
    let pool = identity::Pool::fixture_proxies(cfg.clone(), &[&proxy.url]);
    let client = Client::new(&pool);
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("x-tt-operation-budget-ms", "5000".parse().unwrap());
    let op = Operation::parse(&headers, "/v1/extractions", Instant::now()).unwrap();
    let mut events = op.observe();
    assert_eq!(events.try_recv().unwrap().stage, "admission");
    let err = client.detail(&pool, &cfg, "123", &op).await.unwrap_err();
    assert_eq!(err.status, 429);
    assert!((290..=300).contains(&err.cooldown.unwrap().as_secs()));
    assert!(events.try_recv().is_err());
    assert!(client.sessions[0].cooling());
    assert!(pool.shared_proxy(0).is_ok());
    assert!(pool.close().await);
}

#[tokio::test]
async fn rate_limited_guest_skips_its_route_without_disabling_tiktok() {
    let limited = Arc::new(AtomicUsize::new(0));
    let calls = limited.clone();
    let first = Server::new(Router::new().fallback(move || {
        calls.fetch_add(1, Ordering::SeqCst);
        async { (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "60")]) }
    }))
    .await;
    let second = Server::new(Router::new().fallback(|r: Request| async move {
        if r.method() == "POST" {
            return Json(json!({"guest_token":"42"})).into_response();
        }
        assert_eq!(r.headers()["x-guest-token"], "42");
        Json(json!({"data":{"tweetResult":{"result":x_post("123")}}})).into_response()
    }))
    .await;
    let mut cfg = Config::fixture();
    cfg.retry_delay = Duration::ZERO;
    let s = test_support::x_service(cfg, &[&first.url, &second.url]).await;
    let op = Operation::default();
    let url = "https://twitter.com/i/status/123";
    let a = s.x(url, false, &op).await.unwrap();
    let b = s.x(url, true, &op).await.unwrap();
    assert_ne!(a.post.extraction_id, b.post.extraction_id);
    let cover = s
        .assets
        .get_id(b.post.cover.as_ref().unwrap().asset_id)
        .unwrap();
    assert!(matches!(*cover.route, Route::X(1)));
    assert_eq!(limited.load(Ordering::SeqCst), 1);
    assert!(s.tt.shared_proxy(0).is_ok());
    test_support::close(&s).await;
}

#[tokio::test]
async fn concurrent_stale_guest_rejection_coalesces_refresh_without_sleeping_or_burning_retries() {
    let activated = Arc::new(AtomicUsize::new(0));
    let count = activated.clone();
    let server = Server::new(Router::new().fallback(move |r: Request| {
        let count = count.clone();
        async move {
            if r.method() == "POST" {
                let guest = count.fetch_add(1, Ordering::SeqCst) + 1;
                tokio::task::yield_now().await;
                return Json(json!({"guest_token": guest.to_string()})).into_response();
            }
            let variables = url::form_urlencoded::parse(r.uri().query().unwrap().as_bytes())
                .find(|(k, _)| k == "variables")
                .unwrap()
                .1;
            let v: Value = serde_json::from_str(&variables).unwrap();
            let id = v["tweetId"].as_str().unwrap();
            if id != "1" && r.headers()["x-guest-token"] == "1" {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({"errors": [{"code": 239}]})),
                )
                    .into_response();
            }
            Json(json!({"data": {"tweetResult": {"result": x_post(id)}}})).into_response()
        }
    }))
    .await;
    let mut cfg = Config::fixture();
    // Large retry_delay + single info_attempt prove stale-token refresh does
    // not sleep or spend a route retry.
    cfg.retry_delay = Duration::from_secs(5);
    cfg.info_attempts = 1;
    let s = test_support::x_service(cfg, &[&server.url]).await;
    let warmup = Operation::default();
    s.x("https://x.com/i/status/1", false, &warmup)
        .await
        .unwrap();
    assert_eq!(activated.load(Ordering::SeqCst), 1);

    // Exhausted operation attempt (attempt 3 of 3): in-place refresh must still
    // succeed and emit no extra retry progress event.
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("x-tt-operation-budget-ms", "5000".parse().unwrap());
    headers.insert("x-tt-operation-attempt", "3".parse().unwrap());
    let op = Operation::parse(&headers, "/v1/extractions", Instant::now()).unwrap();
    let mut events = op.observe();
    assert_eq!(events.try_recv().unwrap().stage, "admission");

    let (r2, r3, r4, r5) = timeout(Duration::from_secs(2), async {
        tokio::join!(
            s.x("https://x.com/i/status/2", false, &op),
            s.x("https://x.com/i/status/3", false, &op),
            s.x("https://x.com/i/status/4", false, &op),
            s.x("https://x.com/i/status/5", false, &op),
        )
    })
    .await
    .unwrap();
    for (res, expected) in [(r2, "2"), (r3, "3"), (r4, "4"), (r5, "5")] {
        assert_eq!(res.unwrap().post.source_id, expected);
    }
    assert_eq!(activated.load(Ordering::SeqCst), 2);
    assert!(events.try_recv().is_err());
    test_support::close(&s).await;
}

#[tokio::test]
async fn cold_start_rejected_proxy_fails_over_immediately_without_reactivating_or_sleeping() {
    let bad_activations = Arc::new(AtomicUsize::new(0));
    let count = bad_activations.clone();
    let bad = Server::new(Router::new().fallback(move |r: Request| {
        let count = count.clone();
        async move {
            if r.method() == "POST" {
                count.fetch_add(1, Ordering::SeqCst);
                return Json(json!({"guest_token": "11"})).into_response();
            }
            StatusCode::FORBIDDEN.into_response()
        }
    }))
    .await;
    let good = Server::new(Router::new().fallback(|r: Request| async move {
        if r.method() == "POST" {
            Json(json!({"guest_token": "22"})).into_response()
        } else {
            Json(json!({"data": {"tweetResult": {"result": x_post("123")}}})).into_response()
        }
    }))
    .await;
    let mut cfg = Config::fixture();
    cfg.retry_delay = Duration::from_secs(5);
    cfg.info_attempts = 2;
    let cfg = Arc::new(cfg);
    let pool = identity::Pool::fixture_proxies(cfg.clone(), &[&bad.url, &good.url]);
    let client = Client::new(&pool);
    let op = Operation::default();
    let (route, _) = timeout(
        Duration::from_secs(2),
        client.detail(&pool, &cfg, "123", &op),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(route, 1);
    assert_eq!(bad_activations.load(Ordering::SeqCst), 1);
    assert!(pool.close().await);
}

#[tokio::test]
async fn budgeted_stalled_proxy_leaves_time_for_a_second_route() {
    let stalled = Server::new(Router::new().fallback(std::future::pending::<StatusCode>)).await;
    let good = Server::new(Router::new().fallback(|r: Request| async move {
        if r.method() == "POST" {
            Json(json!({"guest_token": "22"}))
        } else {
            Json(json!({"data": {"tweetResult": {"result": x_post("123")}}}))
        }
    }))
    .await;
    assert_budgeted_failover(&[&stalled.url, &good.url], "2500", 1, 2).await;

    // A previous failure must not prevent reserving time for a third, untried route.
    let bad = Server::new(Router::new().fallback(|| async { StatusCode::BAD_GATEWAY })).await;
    assert_budgeted_failover(&[&bad.url, &stalled.url, &good.url], "2500", 2, 3).await;
}

#[tokio::test]
async fn budgeted_lookup_does_not_interrupt_a_working_route_to_retry_a_failed_one() {
    let bad = Server::new(Router::new().fallback(|| async { StatusCode::BAD_GATEWAY })).await;
    let slow = Server::new(Router::new().fallback(|r: Request| async move {
        if r.method() == "POST" {
            Json(json!({"guest_token": "22"}))
        } else {
            sleep(Duration::from_secs(4)).await;
            Json(json!({"data": {"tweetResult": {"result": x_post("123")}}}))
        }
    }))
    .await;
    assert_budgeted_failover(&[&bad.url, &slow.url], "15000", 1, 2).await;
}

#[tokio::test]
async fn budgeted_lookup_can_retry_a_recovered_route_after_the_second_stalls() {
    let activations = Arc::new(AtomicUsize::new(0));
    let count = activations.clone();
    let transient = Server::new(Router::new().fallback(move |r: Request| {
        let count = count.clone();
        async move {
            if r.method() == "POST" {
                if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    return StatusCode::BAD_GATEWAY.into_response();
                }
                return Json(json!({"guest_token": "22"})).into_response();
            }
            Json(json!({"data": {"tweetResult": {"result": x_post("123")}}})).into_response()
        }
    }))
    .await;
    let stalled = Server::new(Router::new().fallback(std::future::pending::<StatusCode>)).await;
    assert_budgeted_failover(&[&transient.url, &stalled.url], "2500", 0, 3).await;
    assert_eq!(activations.load(Ordering::SeqCst), 2);
}

async fn assert_budgeted_failover(
    routes: &[&str],
    budget_ms: &str,
    expected_route: usize,
    attempts: usize,
) {
    let mut cfg = Config::fixture();
    cfg.info_attempts = 3;
    cfg.x_timeout = Duration::from_secs(15);
    let cfg = Arc::new(cfg);
    let pool = identity::Pool::fixture_proxies(cfg.clone(), routes);
    let client = Client::new(&pool);
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("x-tt-operation-budget-ms", budget_ms.parse().unwrap());
    let op = Operation::parse(&headers, "/v1/extractions", Instant::now()).unwrap();
    let mut events = op.observe();
    let (route, _) =
        tokio::time::timeout_at(op.deadline.unwrap(), client.detail(&pool, &cfg, "123", &op))
            .await
            .expect("a proxy exhausted the entire operation budget")
            .unwrap();
    assert_eq!(route, expected_route);
    assert_eq!(events.try_recv().unwrap().stage, "admission");
    for attempt in 2..=attempts {
        let retry = events.try_recv().unwrap();
        assert_eq!(retry.stage, "extraction");
        assert_eq!(usize::from(retry.attempt), attempt);
    }
    assert!(events.try_recv().is_err());
    assert!(pool.close().await);
}

#[tokio::test]
async fn mixed_x_and_tiktok_cooldown_breaks_immediately_preserving_x_cooldown() {
    let proxy0 = Server::new(Router::new().fallback(|| async {
        let reset = chrono::Utc::now().timestamp() + 300;
        (
            StatusCode::TOO_MANY_REQUESTS,
            [("x-rate-limit-reset", reset.to_string())],
        )
    }))
    .await;
    let proxy1 = Server::new(
        Router::new().fallback(|| async { panic!("cooling TikTok proxy should not be called") }),
    )
    .await;
    let mut cfg = Config::fixture();
    cfg.retry_delay = Duration::from_secs(5);
    cfg.info_attempts = 3;
    let cfg = Arc::new(cfg);
    let pool = identity::Pool::fixture_proxies(cfg.clone(), &[&proxy0.url, &proxy1.url]);
    pool.cool_proxy(1, Duration::from_secs(60));
    let client = Client::new(&pool);
    let op = Operation::default();
    let err = timeout(
        Duration::from_secs(2),
        client.detail(&pool, &cfg, "123", &op),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(err.status, 429);
    assert!((290..=300).contains(&err.cooldown.unwrap().as_secs()));
    assert!(pool.close().await);
}

#[tokio::test]
async fn cancelled_activation_releases_lock_for_waiting_lookup() {
    let started = Arc::new(tokio::sync::Notify::new());
    let activations = Arc::new(AtomicUsize::new(0));
    let (begin, count) = (started.clone(), activations.clone());
    let server = Server::new(Router::new().fallback(move |r: Request| {
        let begin = begin.clone();
        let count = count.clone();
        async move {
            if r.method() == "POST" {
                let n = count.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    begin.notify_one();
                    std::future::pending::<()>().await;
                }
                return Json(json!({"guest_token": "99"})).into_response();
            }
            assert_eq!(r.headers()["x-guest-token"], "99");
            Json(json!({"data": {"tweetResult": {"result": x_post("123")}}})).into_response()
        }
    }))
    .await;
    let mut cfg = Config::fixture();
    cfg.retry_delay = Duration::ZERO;
    let cfg = Arc::new(cfg);
    let pool = identity::Pool::fixture_proxies(cfg.clone(), &[&server.url]);
    let client = Client::new(&pool);
    let op = Operation::default();

    let mut first = Box::pin(client.detail(&pool, &cfg, "123", &op));
    let mut second = Box::pin(client.detail(&pool, &cfg, "123", &op));
    tokio::select! {
        _ = &mut first => panic!("first activation should stay pending"),
        _ = started.notified() => {}
    }
    assert!(futures_util::poll!(&mut second).is_pending());
    drop(first);
    let (route, _) = timeout(Duration::from_secs(2), second)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(route, 0);
    assert_eq!(activations.load(Ordering::SeqCst), 2);
    assert!(pool.close().await);
}

#[test]
fn counter_deserialization_keeps_zero_and_ignores_invalid_counts() {
    let cases = [
        ("0", Some(0)),
        (r#""\u0031\u0032""#, Some(12)),
        ("9007199254740993", Some(9_007_199_254_740_993)),
        ("-1", None),
        ("null", None),
        ("1.5", None),
        ("9223372036854775808", None),
        ("1234567890123456789012345", None),
        ("true", None),
        (r#"{"count":123}"#, None),
        ("[1,2,3]", None),
    ];
    for (raw, expected) in cases {
        let json = format!(r#"{{"views":{{"count":{raw}}},"legacy":{{"favorite_count":{raw}}}}}"#);
        let tweet = serde_json::from_str::<detail::TweetResult>(&json).unwrap();
        assert_eq!(
            tweet.views.and_then(detail::ViewCount::visible),
            expected,
            "{raw}"
        );
        assert_eq!(tweet.legacy.unwrap().favorite_count, expected, "{raw}");
    }
}

#[test]
fn post_envelopes_distinguish_unavailable_posts_from_changed_api_shapes() {
    use detail::{PostEnvelope, TweetResultField};
    for data in [
        json!({"tweetResult":null}),
        json!({"tweetResult":{}}),
        json!({"tweetResult":{"result":null}}),
    ] {
        let envelope: PostEnvelope = serde_json::from_value(json!({"data":data})).unwrap();
        assert!(matches!(
            envelope.tweet_result,
            TweetResultField::Unavailable
        ));
    }
    for data in [json!({}), json!({"tweetResult":{"renamed_field":{}}})] {
        let envelope: PostEnvelope = serde_json::from_value(json!({"data":data})).unwrap();
        assert!(matches!(envelope.tweet_result, TweetResultField::Invalid));
    }
    let envelope: PostEnvelope =
        serde_json::from_value(json!({"errors":[{"code":88},{"code":32}],"data":null})).unwrap();
    assert_eq!(envelope.first_error, Some(Some(88)));
}

#[test]
fn streaming_parser_matches_value_normalization_across_edge_cases() {
    let cfg = Config::fixture();
    let rich = json!({
        "__typename": "TweetWithVisibilityResults",
        "views": {"state": "EnabledWithCount", "count": "9007199254740993"},
        "extra_nested": {"deep": [1, 2, 3, {"huge_num": 12345678901234567890_u64}]},
        "tweet": {
            "__typename": "Tweet",
            "rest_id": "123",
            "views": null,
            "quoted_status_result": {
                "result": {
                    "legacy": {"favorite_count": 999, "full_text": "ignored"}
                }
            },
            "core": {
                "user_results": {
                    "result": {
                        "core": {"screen_name": "invalid-handle!"},
                        "legacy": {"screen_name": "fallback_ok", "description": "unused bio"}
                    }
                }
            },
            "legacy": {
                "id_str": "123",
                "created_at": "Thu Jan 01 13:45:21 +0000 2026",
                "favorite_count": 42,
                "reply_count": "7",
                "full_text": "A &amp;lt; B &gt; C &amp; D &unknown; https://t.co/img",
                "extended_entities": {
                    "media": [
                        {
                            "type": "photo",
                            "url": "https://t.co/img",
                            "media_url_https": "https://pbs.twimg.com/media/abc.jpeg:large",
                            "original_info": {"width": 1600, "height": 900},
                            "sizes": {"large": {"w": 1600, "h": 900}}
                        },
                        {
                            "type": "photo",
                            "url": "https://t.co/img",
                            "media_url_https": "https://pbs.twimg.com/media/def?format=webp&name=medium",
                            "original_info": {"width": 800, "height": 600}
                        }
                    ]
                }
            }
        }
    });
    let envelope_bytes = serde_json::to_vec(&json!({
        "data": {"tweetResult": {"result": rich}}
    }))
    .unwrap();
    let parsed: detail::PostEnvelope = serde_json::from_slice(&envelope_bytes).unwrap();
    let detail::TweetResultField::Present(streamed_tweet) = parsed.tweet_result else {
        panic!("expected present tweet");
    };
    let assets_stream = Assets::new(&cfg);
    let assets_value = Assets::new(&cfg);
    let p_stream =
        normalize::x_tweet(&assets_stream.batch(Route::X(0)), "123", *streamed_tweet, 0).unwrap();
    let p_value = normalize::x(&assets_value.batch(Route::X(0)), "123", &rich, 0).unwrap();

    assert_eq!(p_stream.creator_username.as_deref(), Some("fallback_ok"));
    assert_eq!(p_stream.creator_username, p_value.creator_username);
    assert_eq!(p_stream.likes, Some(42));
    assert_eq!(p_stream.likes, p_value.likes);
    assert_eq!(p_stream.views, Some(9_007_199_254_740_993));
    assert_eq!(p_stream.views, p_value.views);
    let Details::X {
        caption: c_s,
        comments: cm_s,
        created_at: ca_s,
        media: m_s,
    } = &p_stream.details
    else {
        panic!()
    };
    let Details::X {
        caption: c_v,
        comments: cm_v,
        created_at: ca_v,
        media: m_v,
    } = &p_value.details
    else {
        panic!()
    };
    assert_eq!(c_s.as_deref(), Some("A &lt; B > C & D &unknown;"));
    assert_eq!(c_s, c_v);
    assert_eq!(*cm_s, Some(7));
    assert_eq!(cm_s, cm_v);
    assert_eq!(ca_s, ca_v);
    assert_eq!(m_s.len(), 2);
    assert_eq!(m_s.len(), m_v.len());
    for (s_item, v_item) in m_s.iter().zip(m_v.iter()) {
        assert_eq!(s_item.media_type, v_item.media_type);
        assert_eq!(s_item.width, v_item.width);
        assert_eq!(s_item.height, v_item.height);
        assert_eq!(s_item.asset.filename, v_item.asset.filename);
        assert_eq!(
            assets_stream.get_id(s_item.asset.asset_id).unwrap().urls,
            assets_value.get_id(v_item.asset.asset_id).unwrap().urls
        );
        assert_eq!(
            assets_stream
                .get_id(s_item.thumbnail.as_ref().unwrap().asset_id)
                .unwrap()
                .urls,
            assets_value
                .get_id(v_item.thumbnail.as_ref().unwrap().asset_id)
                .unwrap()
                .urls
        );
    }
    assert_eq!(
        assets_stream.get_id(m_s[0].asset.asset_id).unwrap().urls,
        ["https://pbs.twimg.com/media/abc?format=jpg&name=orig"]
    );
    assert_eq!(
        assets_stream.get_id(m_s[1].asset.asset_id).unwrap().urls,
        ["https://pbs.twimg.com/media/def?format=webp&name=orig"]
    );

    // Error parity: invalid media list, >16 attachments, unavailable/restricted.
    let too_many: Vec<Value> = (0..17)
        .map(|i| {
            json!({
                "type": "photo",
                "media_url_https": format!("https://pbs.twimg.com/media/p{i}.jpg")
            })
        })
        .collect();
    let cases = [
        (
            json!({"__typename": "Tweet", "rest_id": "123", "legacy": {"id_str": "123", "extended_entities": {"media": null}, "entities": {"media": [{"type": "photo", "media_url_https": "https://pbs.twimg.com/media/a.jpg"}]}}}),
            "upstream_extraction_error",
        ),
        (
            json!({"__typename": "Tweet", "rest_id": "123", "legacy": {"id_str": "123", "extended_entities": {"media": too_many}}}),
            "upstream_extraction_error",
        ),
        (
            json!({"__typename": "TweetUnavailable", "reason": "LoggedOut"}),
            "content_restricted",
        ),
        (
            json!({"__typename": "TweetWithVisibilityResults", "tweet": {"__typename": "TweetUnavailable", "reason": "Protected"}}),
            "content_private",
        ),
    ];
    for (case, expected_code) in cases {
        let bytes = serde_json::to_vec(&case).unwrap();
        let streamed: detail::TweetResult = serde_json::from_slice(&bytes).unwrap();
        let err_s =
            normalize::x_tweet(&assets_stream.batch(Route::X(0)), "123", streamed, 0).unwrap_err();
        let err_v = normalize::x(&assets_value.batch(Route::X(0)), "123", &case, 0).unwrap_err();
        assert_eq!(err_s.code, expected_code);
        assert_eq!(err_s.code, err_v.code);
        assert_eq!(err_s.status, err_v.status);
    }
}
