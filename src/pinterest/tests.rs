use super::*;
use crate::{
    model::{Assets, Details, Kind, MAX_POST_MEDIA, Route},
    platform::resolve::{Platform, detect},
    test_support::{self, Server},
};
use axum::{
    Json, Router,
    extract::Request,
    http::StatusCode,
    response::{IntoResponse, Redirect},
};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[test]
fn urls_require_trusted_hosts_and_single_pin_paths() {
    for raw in [
        "https://www.pinterest.com/pin/123/",
        "https://pinterest.com/pin/123?foo=45",
        "https://de.pinterest.com/pin/a-test--123/sent/",
        "https://www.pinterest.co.uk/pin/123",
        "https://jp.pinterest.com/pin/123/#abc",
    ] {
        assert_eq!(detect(raw).unwrap(), Platform::Pinterest);
        assert_eq!(link(raw, &Url::parse(raw).unwrap()), Some(Link::Id("123")));
    }
    assert_eq!(
        link(
            "https://pin.it/AbC_-3?extra=1",
            &Url::parse("https://pin.it/AbC_-3?extra=1").unwrap()
        ),
        Some(Link::Short("AbC_-3"))
    );
    for raw in [
        "https://pinterest.com/creator/board/",
        "https://pin.it/a/b",
        "https://pin.it/",
        "https://www.pinterest.com/pin/3/extra/",
        "https://pinterest.com/pin/01",
        "https://pinterest.com/pin/123456789012345678901",
        "https://pinterest.com/pin/1e5",
        "https://pinterest.com/x/../pin/123",
        "https://pin.it/bad/%2e%2e/abc",
        "https://pinterest.com.evil.org/pin/123",
        "https://pinterest.com@evil.com/pin/123",
        "https://bad@pin.it/abc",
        "http://pin.it/abc",
        "https://pinterest.com:444/pin/123",
        "https://pin.it/a%2fb",
    ] {
        assert!(detect(raw).is_err(), "{raw}");
    }
    for raw in [
        "https://i.pinimg.com.attacker.example/1.jpg",
        "https://user@v1.pinimg.com/1.mp4",
        "http://i.pinimg.com/a",
        "https://i.pinimg.com:8080/x",
        "https://pin.it/abc",
    ] {
        assert!(!media_url(&Url::parse(raw).unwrap()));
    }
}

fn image(i: usize) -> Value {
    json!({"images":{"orig":{"url":format!("https://i.pinimg.com/originals/{i}.jpg"),"width":1600,"height":900},
        "736x":{"url":format!("https://i.pinimg.com/736x/{i}.jpg"),"width":736,"height":414}}})
}

fn rendition(name: &str, width: i64, height: i64) -> Value {
    json!({"url":format!("https://v1.pinimg.com/videos/{name}"),"width":width,"height":height,"duration":4100,"thumbnail":"https://i.pinimg.com/thumb.jpg"})
}

fn video() -> Value {
    json!({"video_list":{
        "hls":rendition("main.m3u8",3840,2160),
        "tier":rendition("expMp4/best_t2.mp4",1080,1920),
        "tier1":rendition("expMp4/best_t1.mp4",1080,1920),
        "small":rendition("low.mp4",720,1280),
        "smallest":rendition("low_t1.mp4",540,960),
        "720p":rendition("best.mp4",1080,1920),
        "other":{"url":"https://evil.test/video.mp4","width":4096,"height":2160}
    }})
}

#[test]
fn original_photos_and_whole_videos_use_real_dimensions_and_bounded_alternates() {
    let data = json!({"reaction_counts":{"1":0,"11":12},"aggregated_pin_data":{"aggregated_stats":{"saves":200},"comment_count":17},
        "pinner":{"username":"owner"},"description":" text ","created_at":"Thu, 25 Jun 2020 08:27:02 +0000",
        "carousel_data":{"carousel_slots":[image(0),{"videos":video()}]}});
    let pin = Pin {
        data,
        relay: Value::Null,
    };
    assert_eq!(prepare(&pin, 4).err().unwrap().code, "content_too_long");
    let assets = Assets::new(&Config::fixture());
    let post = prepare(&pin, 5)
        .unwrap()
        .register(&assets.batch(Route::Pinterest(3)), "42");
    assert_eq!(post.content_type, "carousel");
    assert_eq!((post.likes, post.views), (Some(0), None));
    assert_eq!(post.creator_username.as_deref(), Some("owner"));
    assert!(assets.post_live(&post));
    assert!(!serde_json::to_string(&post).unwrap().contains("pinimg.com"));
    let Details::Pinterest {
        media,
        caption,
        created_at,
        comments,
    } = &post.details
    else {
        panic!()
    };
    assert_eq!(caption.as_deref(), Some("text"));
    assert_eq!(*comments, Some(17));
    assert_eq!(created_at.unwrap().timestamp(), 1593073622);
    let first = assets.get_id(media[0].asset.asset_id).unwrap();
    assert_eq!(
        first.urls,
        [
            "https://i.pinimg.com/originals/0.jpg",
            "https://i.pinimg.com/1200x/0.jpg",
            "https://i.pinimg.com/736x/0.jpg"
        ]
    );
    let second = assets.get_id(media[1].asset.asset_id).unwrap();
    assert_eq!(
        second.urls,
        [
            "https://v1.pinimg.com/videos/best.mp4",
            "https://v1.pinimg.com/videos/expMp4/best_t2.mp4",
            "https://v1.pinimg.com/videos/expMp4/best_t1.mp4",
            "https://v1.pinimg.com/videos/low.mp4",
            "https://v1.pinimg.com/videos/low_t1.mp4"
        ]
    );
    assert_eq!(media[1].duration_seconds, Some(5));
    assert_eq!(media[1].quality.as_deref(), Some("1080x1920"));
    assert!(matches!(*second.route, Route::Pinterest(3)));
    assert_eq!(
        assets
            .get_id(media[1].thumbnail.as_ref().unwrap().asset_id)
            .unwrap()
            .urls,
        ["https://i.pinimg.com/thumb.jpg"]
    );
}

#[test]
fn story_pages_keep_order_skip_stickers_and_obey_the_shared_limit() {
    let pages: Vec<_> = (0..55)
        .map(|i| json!({"blocks":[{"text":"skip"},{"image":image(i)},{"sticker_id":"123"}]}))
        .collect();
    let mut pin = Pin {
        data: json!({"story_pin_data":{"page_count":55,"pages":pages}}),
        relay: Value::Null,
    };
    let assets = Assets::new(&Config::fixture());
    let post = prepare(&pin, 0)
        .unwrap()
        .register(&assets.batch(Route::Pinterest(0)), "123");
    let Details::Pinterest { media, .. } = post.details else {
        panic!()
    };
    assert_eq!(media.len(), MAX_POST_MEDIA);
    for (i, m) in media.iter().enumerate() {
        assert_eq!((m.position, m.media_type), (i, Kind::Image));
        assert!(assets.get_id(m.asset.asset_id).unwrap().urls[0].ends_with(&format!("/{i}.jpg")));
    }
    pin.data["story_pin_data"]["page_count"] = json!(56);
    assert!(prepare(&pin, 0).is_err());
    pin.data["story_pin_data"]["page_count"] = json!(55);
    pin.data["story_pin_data"]["pages"][3]["blocks"][1] =
        json!({"video":{"video_list":{"HLS":rendition("stream.m3u8",1,2)}}});
    assert!(prepare(&pin, 0).is_err());
}

#[test]
fn missing_story_pages_do_not_turn_the_cover_into_a_photo_pin() {
    let mut pin = Pin {
        data: image(0),
        relay: Value::Null,
    };
    pin.data["story_pin_data"] = json!({"page_count":2});
    assert_eq!(
        prepare(&pin, 0).err().unwrap().code,
        "upstream_extraction_error"
    );
    pin.data["story_pin_data"] = Value::Null;
    pin.relay = json!({"storyPinData":{"pageCount":2,"pages":[]}});
    assert!(prepare(&pin, 0).is_err());
    pin.relay["storyPinData"]["pageCount"] = json!(0);
    assert!(prepare(&pin, 0).is_ok());
}

#[tokio::test]
async fn redux_can_complete_pin_media_without_losing_resource_metadata_or_returning_a_poster() {
    for case in ["story", "video", "poster"] {
        let server = Server::new(Router::new().fallback(move |req: Request| async move {
            let mut data = image(0);
            data["id"] = json!("123");
            match req.uri().path() {
                "/resource/PinResource/get/" => {
                    data["reaction_counts"] = json!({"1":75});
                    data["description"] = json!("Original caption");
                    if case == "story" {
                        data["story_pin_data"] = json!({"page_count":2});
                    } else {
                        data["videos"] = json!({"seo_view_count":901,"video_list":{
                            "hls":rendition("main.m3u8",720,1280)
                        }});
                    }
                    Json(json!({"resource_response":{"data":data}})).into_response()
                }
                "/pin/123/" => {
                    if case == "story" {
                        data["story_pin_data"] = json!({"pages":[
                            {"blocks":[{"image":image(1)}]}, {"blocks":[{"image":image(2)}]}
                        ]});
                    } else if case == "video" {
                        data["videos"] = video();
                    }
                    let props = json!({"initialReduxState":{"pins":{"123":data}}});
                    format!(r#"<script id="__PWS_INITIAL_PROPS__">{props}</script>"#)
                        .into_response()
                }
                _ => panic!("unexpected request"),
            }
        }))
        .await;
        let mut cfg = Config::fixture();
        cfg.info_attempts = 1;
        let service = test_support::proxy_service(cfg, &[&server.url]).await;
        let result = service
            .pinterest(
                "https://pinterest.com/pin/123",
                false,
                &Operation::default(),
            )
            .await;
        if case == "poster" {
            assert_eq!(result.unwrap_err().code, "upstream_extraction_error");
        } else {
            let post = result.unwrap().post;
            let Details::Pinterest { media, caption, .. } = &post.details else {
                panic!()
            };
            assert_eq!(post.likes, Some(75));
            assert_eq!(caption.as_deref(), Some("Original caption"));
            if case == "story" {
                assert_eq!(media.len(), 2);
                for (idx, m) in media.iter().enumerate() {
                    let src = service.assets.get_id(m.asset.asset_id).unwrap();
                    assert!(src.urls[0].ends_with(&format!("/{}.jpg", idx + 1)));
                }
            } else {
                assert_eq!(post.content_type, "video");
                assert_eq!(post.views, Some(901));
            }
        }
        test_support::close(&service).await;
    }
}

#[test]
fn relay_metadata_must_belong_to_the_requested_pin_and_never_uses_recommendations() {
    let data = json!({"entityId":"123","reactionCountsData":[{"reactionType":1,"reactionCount":32}],
        "storyPinData":{"pages":[{"blocks":[{"videoDataV2":{"seoViewCount":"4002","videoList720P":{"v720P":rendition("full.mp4",640,1138)}}}]}]}});
    let page_script = |d: Value| {
        format!(
            r#"<script>window.__PWS_RELAY_REGISTER_COMPLETED_REQUEST__("query", {{"data":{{"v3GetPinQueryv2":{{"data":{d}}}}}}});</script>"#
        )
    };
    let unrelated = page_script(json!({"entityId":"999","title":"123","videos":video()}));
    assert!(page::parse(unrelated.as_bytes(), "123", true).is_err());
    let page = format!("{unrelated}{}{unrelated}", page_script(data));
    let pin = page::parse(page.as_bytes(), "123", true).unwrap();
    let assets = Assets::new(&Config::fixture());
    let post = prepare(&pin, 0)
        .unwrap()
        .register(&assets.batch(Route::Pinterest(0)), "123");
    assert_eq!((post.likes, post.views), (Some(32), Some(4002)));
    assert_eq!(post.content_type, "video");
    for private in [
        json!({"privacy":"secret"}),
        json!({"is_hidden":true}),
        json!({"isViewerRestricted":true}),
    ] {
        assert_eq!(
            check_visibility(&private).unwrap_err().code,
            "content_private"
        );
    }
}

#[tokio::test]
async fn pin_rate_limit_fails_over_without_disabling_other_platforms() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    let bad = Server::new(Router::new().fallback(move || {
        count.fetch_add(1, Ordering::SeqCst);
        async { (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "60")]) }
    }))
    .await;
    let good = Server::new(Router::new().fallback(|| async {
        let mut data = image(0);
        data["id"] = json!("123");
        Json(json!({"resource_response":{"data":data}}))
    }))
    .await;
    let cfg = Config::fixture();
    let service = test_support::proxy_service(cfg, &[&bad.url, &good.url]).await;
    let url = "https://www.pinterest.com/pin/123";
    let op = Operation::default();
    for _ in 0..3 {
        let post = service.pinterest(url, true, &op).await.unwrap();
        let cover = service
            .assets
            .get_id(post.post.cover.as_ref().unwrap().asset_id)
            .unwrap();
        assert!(matches!(*cover.route, Route::Pinterest(1)));
    }
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert!(service.tt.shared_proxy(0).is_ok());
    test_support::close(&service).await;
}

#[tokio::test]
async fn share_redirect_rejects_unapproved_destinations_and_cdn_redirects_are_rechecked() {
    let server = Server::new(Router::new().fallback(|r: Request| async move {
        match r.uri().path() {
            "/offsite" => Redirect::temporary("https://outside.example/pin/123/").into_response(),
            "/other" => {
                Redirect::temporary("https://api.pinterest.com/url_shortener/changed/redirect/")
                    .into_response()
            }
            "/bad.jpg" => Redirect::temporary("https://outside.example/file.jpg").into_response(),
            _ => panic!("untrusted redirect followed"),
        }
    }))
    .await;
    let s = test_support::proxy_service(Config::fixture(), &[&server.url]).await;
    for code in ["offsite", "other"] {
        let result = s
            .pinterest(
                &format!("https://pin.it/{code}"),
                false,
                &Operation::default(),
            )
            .await;
        assert_eq!(result.unwrap_err().code, "invalid_link");
    }
    let mut proxy = Transport::open_media(&server.url, 1).unwrap();
    proxy.mock_loopback_proxy();
    let error = crate::media::redirects::Policy::Pinterest
        .fetch(
            &proxy,
            Url::parse("https://i.pinimg.com/bad.jpg").unwrap(),
            &Default::default(),
            Duration::from_secs(1),
            3,
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.message, "Invalid Pinterest media URL");
    test_support::close(&s).await;
}

#[test]
fn story_selection_uses_larger_renderings_without_duplicating_the_cover() {
    let mut tiny = image(1);
    tiny["images"]["orig"]["width"] = json!(225);
    tiny["images"]["orig"]["height"] = json!(400);
    tiny["images"].as_object_mut().unwrap().remove("736x");
    let pin = Pin {
        data: json!({"story_pin_data":{"pages":[
            {"image":image(2),"blocks":[{"image":tiny}]},
            {"image":image(3),"blocks":[{"image":image(4)},{"image":image(5)}]},
            {"image":image(6),"blocks":[{"video":video()}]}
        ]}}),
        relay: Value::Null,
    };
    let assets = Assets::new(&Config::fixture());
    let post = prepare(&pin, 0)
        .unwrap()
        .register(&assets.batch(Route::Pinterest(0)), "42");
    let Details::Pinterest { media, .. } = post.details else {
        panic!()
    };
    assert_eq!(media.len(), 4);
    for (m, expected) in media.iter().zip(["2.jpg", "4.jpg", "5.jpg", "best.mp4"]) {
        assert!(assets.get_id(m.asset.asset_id).unwrap().urls[0].ends_with(expected));
    }
}

#[tokio::test]
async fn optional_stats_timeout_preserves_the_video_and_external_players_are_not_fetched() {
    let server = Server::new(Router::new().fallback(|r: Request| async move {
        match r.uri().path() {
            "/resource/PinResource/get/" => {
                let external = r.uri().query().unwrap().contains("999");
                let mut data = image(1);
                if external {
                    data["id"] = json!("999");
                    data["is_video"] = json!(true);
                    data["embed"] = json!({"src":"https://player.example/video/123"});
                } else {
                    data["id"] = json!("123");
                    data["videos"] = video();
                }
                Json(json!({"resource_response":{"data":data}})).into_response()
            }
            "/pin/123/" => std::future::pending::<axum::response::Response>().await,
            _ => panic!("unexpected request"),
        }
    }))
    .await;
    let mut cfg = Config::fixture();
    cfg.pinterest_timeout = Duration::from_millis(600);
    cfg.info_attempts = 1;
    let service = test_support::proxy_service(cfg, &[&server.url]).await;
    let op = Operation::default();
    let result = service
        .pinterest("https://pinterest.com/pin/123/", false, &op)
        .await
        .unwrap();
    assert_eq!(result.post.content_type, "video");
    assert_eq!(result.post.views, None);
    assert_eq!(result.post.duration_seconds, Some(5));
    let result = service
        .pinterest("https://pinterest.com/pin/999/", false, &op)
        .await;
    assert_eq!(result.unwrap_err().code, "no_media");
    test_support::close(&service).await;
}

#[test]
fn page_filtering_skips_unneeded_redux_and_relay_payloads() {
    let id = "1098245059138853643";
    let props = json!({
        "initialReduxState": {
            "feeds": {"home": [1, 2, 3]},
            "pins": {
                "999": {"id": "999", "privacy": "secret"},
                id: {"id": id, "images": image(0)["images"]}
            }
        }
    });
    let related = format!(
        r#"<script>window.__PWS_RELAY_REGISTER_COMPLETED_REQUEST__("rel", {{"data":{{"v3RelatedPinsQuery":{{"parent":"{id}","items":[1,2,3]}}}}}});</script>"#
    );
    let detail = json!({"entityId": id, "viewCount": 77, "reactionCountsData": [{"reactionType": 1, "reactionCount": 9}]});
    let relay = format!(
        r#"<script>window.__PWS_RELAY_REGISTER_COMPLETED_REQUEST__("q", {{"data":{{"v3GetPinQueryv2":{{"data":{detail}}},"otherQuery":{{"id":"{id}"}}}},"extensions":{{"unused":true}}}});</script>"#
    );
    let html = format!(
        r#"<script id="__PWS_INITIAL_PROPS__" type="application/json">{props}</script>{related}{relay}"#
    );

    // When PinResource already succeeded (want_data = false), skip __PWS_INITIAL_PROPS__
    // and extract only the matching Relay query.
    let relay_only = page::parse(html.as_bytes(), id, false).unwrap();
    assert!(relay_only.data.is_null());
    assert_eq!(relay_only.relay["viewCount"], 77);

    // When fallback data is requested (want_data = true), extract only the requested Pin
    // from __PWS_INITIAL_PROPS__ without tripping on unrelated private pins.
    let both = page::parse(html.as_bytes(), id, true).unwrap();
    assert_eq!(both.data["id"], id);
    assert_eq!(both.relay["viewCount"], 77);
}

#[test]
fn relay_preload_likes_and_detail_video_can_be_in_separate_scripts() {
    let script = |data: Value| {
        format!(
            r#"<script> window.__PWS_RELAY_REGISTER_COMPLETED_REQUEST__("pin",{{"data":{{"v3GetPinQueryv2":{{"data":{data}}}}}}}); </script>"#
        )
    };
    let stats = script(json!({
        "entityId":"123","reactionCountsData":[{"reactionType":1,"reactionCount":42}]
    }));
    let movie = script(json!({
        "entityId":"123","videos":{"seoViewCount":1234,"videoList720P":{
            "v720P":rendition("iht/expMp4/movie_720w.mp4",606,1078)
        }}
    }));
    let unrelated = script(json!({"entityId":"321","description":"123","isHidden":true}));
    for html in [
        format!("{stats}{unrelated}{movie}"),
        format!("{movie}{unrelated}{stats}"),
    ] {
        let pin = page::parse(html.as_bytes(), "123", true).unwrap();
        let prepared = prepare(&pin, 0).unwrap();
        assert!(prepared.video_to_measure().unwrap().ends_with("_720w.mp4"));
        let assets = Assets::new(&Config::fixture());
        let post = prepared.register(&assets.batch(Route::Pinterest(0)), "123");
        assert_eq!(
            (post.likes, post.views, post.duration_seconds),
            (Some(42), Some(1234), Some(5))
        );
    }
}

#[test]
fn video_quality_prefers_resolution_then_bitrate_and_never_rewrites_signed_urls() {
    let mut best = rendition("720p/clip.mp4?signature=test", 1080, 1920);
    best["bitrate"] = json!(4000);
    let mut small = rendition("small.mp4", 720, 1280);
    small["bitrate"] = json!(6000);
    let pin = Pin {
        data: json!({"videos":{"video_list":{
            "higher_bitrate":small, "full":best, "lower":rendition("other.mp4",1080,1920)
        }}}),
        relay: Value::Null,
    };
    let prepared = prepare(&pin, 0).unwrap();
    assert_eq!(
        prepared.video_to_measure(),
        Some("https://v1.pinimg.com/videos/720p/clip.mp4?signature=test")
    );
    let assets = Assets::new(&Config::fixture());
    let post = prepared.register(&assets.batch(Route::Pinterest(0)), "123");
    let Details::Pinterest { media, .. } = post.details else {
        panic!()
    };
    let asset = assets.get_id(media[0].asset.asset_id).unwrap();
    assert_eq!(
        asset.urls,
        [
            "https://v1.pinimg.com/videos/720p/clip.mp4?signature=test",
            "https://v1.pinimg.com/videos/other.mp4",
            "https://v1.pinimg.com/videos/small.mp4"
        ]
    );
}

#[test]
fn measured_duration_fills_a_missing_value_and_respects_the_duration_limit() {
    let mut movie = rendition("complete.mp4", 720, 1280);
    movie["duration"] = Value::Null;
    let pin = Pin {
        data: json!({"videos":{"video_list":{"v":movie}}}),
        relay: Value::Null,
    };
    let info = || mp4::VideoInfo {
        dimensions: (720, 1280),
        duration_seconds: Some(9),
    };
    let mut prepared = prepare(&pin, 8).unwrap();
    assert!(prepared.video_to_measure().is_some());
    assert_eq!(
        prepared.apply_video_info(info(), 8).unwrap_err().code,
        "content_too_long"
    );
    let mut prepared = prepare(&pin, 9).unwrap();
    prepared.apply_video_info(info(), 9).unwrap();
    let assets = Assets::new(&Config::fixture());
    let post = prepared.register(&assets.batch(Route::Pinterest(0)), "123");
    assert_eq!(post.duration_seconds, Some(9));
}
