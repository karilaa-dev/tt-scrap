use super::*;
use crate::Config;
use serde_json::json;

#[test]
fn selects_playable_video_and_keeps_backups() {
    let v = json!({
        "is_bytevc1":2,
        "play_addr":{"width":3840,"height":2160,"url_list":["bad"]},
        "play_addr_h264":{"width":960,"height":720,"url_list":["avc","backup"]},
        "bit_rate":[{"fps":60,"bit_rate":600000,"play_addr":{"width":960,"height":720,"url_key":"x_bytevc2_720p_649635","url_list":["bad"]}}]
    });
    assert_eq!(select_video(&v).unwrap().urls, ["avc", "backup"]);
    assert!(select_video(&json!({"play_addr_bytevc2":{"url_list":["bad"]}})).is_none());
    let mut video = json!({
        "play_addr_h264":{"width":1280,"height":720,"fps":60,"bit_rate":9000,"url_list":["small"]},
        "play_addr":{"width":1920,"height":1080,"fps":30,"bit_rate":8000,"url_list":["full"]},
        "bit_rate":[{"fps":59.94,"bit_rate":5000,"play_addr":{"width":1920,"height":1080,"url_list":["smooth"]}}]
    });
    assert_eq!(select_video(&video).unwrap().urls, ["smooth"]);
    video["bit_rate"][0]["fps"] = json!(30);
    assert_eq!(select_video(&video).unwrap().urls, ["full"]);
}

#[test]
fn exact_ids_nullable_stats_and_private_routes() {
    let assets = Assets::new(&Config::fixture());
    let data: Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/instagram-video.json")).unwrap();
    let code = "DYm5N7px50o";
    let id = instagram_id(code).unwrap();
    assert_eq!(id, "3902057773219159336");
    assert!(instagram_detail(&data, "3902057773219159337", code).is_err());
    assert!(instagram_detail(&data, &id, "mismatch").is_err());
    let v = instagram_detail(&data, &id, code).unwrap();
    let batch = assets.batch(Route::Instagram("account-1".into()));
    let post = instagram(&batch, code, v, 0).unwrap();
    let out = serde_json::to_value(&post).unwrap();
    assert_eq!(out["platform"], "instagram");
    assert_eq!(out["created_at"], "2025-06-15T15:06:40Z");
    assert_eq!(out["likes"], 0);
    assert_eq!(out["views"], 12345678901i64);
    assert_eq!(out["third_party_download_eligible"], false);
    assert_eq!(out["duration_seconds"], 13);
    assert_eq!(out["media"][0]["quality"], "1280x720");
    assert_eq!(out["music"]["title"], "Track");
    assert!(out["music"]["audio"].is_null());
    assert!(!out.to_string().contains("cdn.example"));
    assert!(!out.to_string().contains("account-1"));
    let asset = assets
        .get(out["media"][0]["asset"]["asset_id"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        asset.urls,
        [
            "https://cdn.example/high.mp4",
            "https://cdn.example/fallback.mp4"
        ]
    );
    assert_eq!(asset.extraction_id, batch.id);
    assert!(matches!(&*asset.route, Route::Instagram(s) if s=="account-1"));
    assert_eq!(instagram(&batch, code, v, 12).unwrap_err().status, 413);
}

#[test]
fn ordered_carousel_is_all_or_nothing() {
    let assets = Assets::new(&Config::fixture());
    let batch = assets.batch(Route::Instagram("one".into()));
    let mut data = json!({"media_type":8,"carousel_media_count":2,"carousel_media":[
        {"media_type":1,"image_versions2":{"candidates":[{"url":"https://cdn/a.jpg"},{"url":"https://cdn/tied.jpg"}]}},
        {"media_type":2,"video_duration":1.4,"video_versions":[{"url":"https://cdn/b.mp4"}]}
    ]});
    let post = instagram(&batch, "code", &data, 0).unwrap();
    assert_eq!(post.content_type, "carousel");
    assert!(post.duration_seconds.is_none());
    let Details::Instagram { media, .. } = post.details else {
        unreachable!()
    };
    assert_eq!(
        assets
            .get(&media[0].asset.asset_id.to_string())
            .unwrap()
            .urls,
        ["https://cdn/a.jpg"]
    );
    assert_eq!(media[1].duration_seconds, Some(2));
    data["carousel_media_count"] = json!(3);
    assert!(instagram(&batch, "code", &data, 0).is_err());
    data["carousel_media_count"] = json!(2);
    data["carousel_media"][1]["video_versions"][0]["url"] = json!("file:///invalid");
    assert!(instagram(&batch, "code", &data, 0).is_err());
}

#[test]
fn slides_and_carousels_keep_the_same_ordered_prefix_across_providers() {
    let assets = Assets::new(&Config::fixture());
    let tt = assets.batch(Route::TikTok {
        identity: "i".into(),
        user_agent: "ua".into(),
        referer: "url".into(),
    });
    let ig = assets.batch(Route::Instagram("one".into()));
    let items: Vec<_> = (0..51)
        .map(|i| {
            let url = format!("https://cdn/{i}.jpg");
            json!({
                "display_image":{"url_list":[url]},
                "media_type":1, "image_versions2":{"candidates":[{"url":url}]},
                "url":url
            })
        })
        .collect();
    let data = json!({"aweme_id":"123","image_post_info":{"images":items}});
    let parsed = crate::tiktok::detail::parse_aweme(&serde_json::to_vec(&data).unwrap()).unwrap();
    let carousel = json!({"carousel_media_count":51,"carousel_media":items});
    for post in [
        tiktok(&tt, "123", &data, 0).unwrap(),
        tiktok_aweme(&tt, "123", parsed, 0).unwrap(),
        instagram(&ig, "code", &carousel, 0).unwrap(),
        legacy(
            &assets.batch(Route::Legacy),
            "code",
            &json!({"media":items}),
        )
        .unwrap(),
    ] {
        let value = serde_json::to_value(post).unwrap();
        let media = value["media"].as_array().unwrap();
        assert_eq!(media.len(), 50);
        for (i, item) in media.iter().enumerate() {
            let asset = item.get("asset").unwrap_or(item);
            assert_eq!(asset["position"], i);
            let source = assets.get(asset["asset_id"].as_str().unwrap()).unwrap();
            assert_eq!(source.urls[0], format!("https://cdn/{i}.jpg"));
        }
    }
}

#[test]
fn tiktok_slides_music_and_large_numeric_id() {
    let a = Assets::new(&Config::fixture());
    let batch = a.batch(Route::TikTok {
        identity: "i".into(),
        user_agent: "ua".into(),
        referer: "url".into(),
    });
    let response = json!({"aweme_details":[{"aweme_id":7685286340551855380i64,
        "author":{"unique_id":" x "},"statistics":{"digg_count":"42"},
        "image_post_info":{"images":[{"display_image":{"url_list":["image1"]}},{"owner_watermark_image":"image2"}]},
        "music":{"title":"Track","play_url":{"url_list":["audio"]}}}]});
    let id = "7685286340551855380";
    let data = tiktok_detail(&response, id).unwrap();
    let post = tiktok(&batch, id, data, 0).unwrap();
    let v = serde_json::to_value(post).unwrap();
    assert_eq!(v["platform"], "tiktok");
    assert_eq!(v["creator_username"], "x");
    assert_eq!(v["media"][1]["filename"], format!("{id}_2.jpg"));
    assert_eq!(v["music"]["audio"]["content_type"], "audio/mpeg");
    assert_eq!(v["likes"], 42);
    assert!(v["views"].is_null());
}

#[test]
fn streaming_tiktok_parser_matches_value_normalization_on_fixtures_and_edge_cases() {
    use crate::tiktok::detail;

    fn strip_dynamic(v: &mut Value) {
        match v {
            Value::Object(m) => {
                for key in ["extraction_id", "asset_id", "download_url", "expires_at"] {
                    if m.contains_key(key) {
                        m.insert(key.into(), json!("<dyn>"));
                    }
                }
                for child in m.values_mut() {
                    strip_dynamic(child);
                }
            }
            Value::Array(a) => {
                for child in a {
                    strip_dynamic(child);
                }
            }
            _ => {}
        }
    }

    let cfg = Config::fixture();
    let assets_v = Assets::new(&cfg);
    let assets_s = Assets::new(&cfg);
    let route = || Route::TikTok {
        identity: "i".into(),
        user_agent: "ua".into(),
        referer: "ref".into(),
    };

    // 1. Every TikTok fixture in tests/fixtures/extractions.json
    let fixtures: Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/extractions.json")).unwrap();
    for fx in fixtures.as_array().unwrap() {
        if fx["expected"]["method"].is_string() {
            continue;
        }
        let id = fx["expected"]["source_id"].as_str().unwrap();
        let raw = serde_json::to_vec(&fx["input"]).unwrap();
        let p_val = tiktok(&assets_v.batch(route()), id, &fx["input"], 0).unwrap();
        let aweme = detail::parse_aweme(&raw).unwrap();
        let p_str = tiktok_aweme(&assets_s.batch(route()), id, aweme, 0).unwrap();
        let (mut jv, mut js) = (
            serde_json::to_value(p_val).unwrap(),
            serde_json::to_value(p_str).unwrap(),
        );
        strip_dynamic(&mut jv);
        strip_dynamic(&mut js);
        assert_eq!(js, jv, "fixture {}", fx["name"]);
    }

    // 2. Edge cases: ByteVC2 filtering, lexicographical play_addr tie-break,
    // huge numeric IDs, arbitrary-precision floats in object slots, null/empty
    // fallbacks, slideshow first() short-circuiting, escaped keys/strings.
    let cases: &[(&str, &str)] = &[
        (
            "7685286340551855380",
            r#"{"status_code":0,"aweme_details":[{"aweme_id":7685286340551855380,
                "author":{"unique_id":"  creator_1  "},
                "statistics":{"digg_count":"42","play_count":null},
                "image_post_info":{"images":[
                    {"display_image":{"url_list":["https://cdn/1.jpg"]}},
                    {"display_image":"","owner_watermark_image":"https://cdn/2.jpg"},
                    {"display_image":{},"owner_watermark_image":"https://cdn/never.jpg"}
                ]},
                "music":{"title":12345,"author":"a\\b","duration":"19","play_url":{"url_list":["https://cdn/a.mp3"]}}}]}"#,
        ),
        (
            "1234567890123456789012345",
            r#"{"aweme_detail":{"aweme_id":1234567890123456789012345,
                "author":{"unique_id":999},
                "statistics":{"digg_count":0,"play_count":1e4},
                "image_post_info":1.5,
                "music":1.5,
                "video":{
                    "duration":15500.9,
                    "is_bytevc1":2,
                    "play_addr":{"width":3840,"height":2160,"url_list":["https://cdn/bvc2.mp4"]},
                    "play_addr_h264":{"width":1280,"height":720,"fps":30,"bit_rate":8000,"url_list":["https://cdn/h264.mp4"]},
                    "play_addr_a":{"width":1280,"height":720,"fps":30,"bit_rate":8000,"url_list":["https://cdn/lex_first.mp4"]},
                    "bit_rate":[
                        {"fps":60,"bit_rate":9000,"play_addr":{"width":1920,"height":1080,"url_key":"x_bytevc2_1080","url_list":["https://cdn/bad.mp4"]}},
                        {"fps":59.94,"bit_rate":5000,"play_addr":{"width":1920,"height":1080,"url_list":["https://cdn/smooth.mp4","https://cdn/backup.mp4"]}}
                    ],
                    "cover":null,
                    "origin_cover":{"url_list":["https://cdn/cover.jpg"]}
                }}}"#,
        ),
        (
            "7412345678901234567",
            r#"{"aweme_id":"7412345678901234567",
                "video":{
                    "duration":5000,
                    "bit_rate":1234.5,
                    "fps":"",
                    "play_addr_z":{"width":720,"height":1280,"fps":"25","url_list":["https://cdn/z.mp4"]},
                    "play_addr":{"width":720,"height":1280,"fps":"25","url_list":["https://cdn/a.mp4"]}
                },
                "music":{}}"#,
        ),
    ];

    for &(id, raw) in cases {
        let val: Value = serde_json::from_str(raw).unwrap();
        let detail_v = tiktok_detail(&val, id).unwrap();
        let p_val = tiktok(&assets_v.batch(route()), id, detail_v, 0).unwrap();

        let env = detail::parse_envelope(raw.as_bytes()).unwrap();
        let aweme = env.into_aweme(id).unwrap();
        let p_str = tiktok_aweme(&assets_s.batch(route()), id, aweme, 0).unwrap();

        // Check selected URLs match too!
        let urls_v = match &p_val.details {
            Details::TikTok { media } => media
                .iter()
                .map(|m| assets_v.get_id(m.asset.asset_id).unwrap().urls.clone())
                .collect::<Vec<_>>(),
            _ => unreachable!(),
        };
        let urls_s = match &p_str.details {
            Details::TikTok { media } => media
                .iter()
                .map(|m| assets_s.get_id(m.asset.asset_id).unwrap().urls.clone())
                .collect::<Vec<_>>(),
            _ => unreachable!(),
        };
        assert_eq!(urls_s, urls_v, "urls mismatch for {id}");

        let (mut jv, mut js) = (
            serde_json::to_value(p_val).unwrap(),
            serde_json::to_value(p_str).unwrap(),
        );
        strip_dynamic(&mut jv);
        strip_dynamic(&mut js);
        assert_eq!(js, jv, "post mismatch for {id}");
    }

    // 3. Non-object JSON rejected and error metadata preserved.
    for bad in [b"[]" as &[u8], b"null", b"1.5", b"\"str\"", b"{broken"] {
        assert!(detail::parse_envelope(bad).is_none());
    }
    let err_env =
        detail::parse_envelope(br#"{"status_code":"10204","status_msg":"","message":"region"}"#)
            .unwrap();
    assert_eq!(err_env.status_code, 10204);
    assert_eq!(err_env.message(), "region");
}

#[test]
fn is_fast_https_matches_url_parse_across_edge_cases() {
    let valid_fast = [
        "https://cdn.example/video.mp4?expires=1793100000&sig=abc_123-def",
        "https://v16-webapp-prime.tiktok.com/video/tos/useast2a/v09044g40000/?a=1&b=2#frag",
        "https://a.b/c",
        "https://example.com",
        "https://sub-1.cdn2.example.co.uk/path/file.jpg",
    ];
    for s in valid_fast {
        assert!(is_fast_https(s), "expected fast path for {s}");
        assert!(Url::parse(s).is_ok_and(|u| net::https(&u)));
    }
    let tricky = [
        "http://cdn.example/video.mp4",
        "https://",
        "https:///path",
        "https://user:pass@cdn.example/v.mp4",
        "https://cdn.example:443/v.mp4",
        "https://127.0.0.1/v.mp4",
        "https://[::1]/v.mp4",
        "https://example.123/v.mp4",
        "https://xn--bcher-kva.example/v.mp4",
        "https://CDN.EXAMPLE/v.mp4",
        "https://cdn..example/v.mp4",
        "https://.cdn.example/v.mp4",
        "https://cdn.example./v.mp4",
        "https://-cdn.example/v.mp4",
        "https://cdn-.example/v.mp4",
        "https://cdn.example/a b",
        "https://cdn.example/a\nb",
        "https://cdn.example/%ZZ",
        "https://cdn.example\\path",
        "https://localhost/v.mp4",
        "https://12345/v.mp4",
    ];
    for s in tricky {
        if is_fast_https(s) {
            assert!(
                Url::parse(s).is_ok_and(|u| net::https(&u)),
                "is_fast_https accepted invalid/non-https URL: {s}"
            );
        }
    }
}

#[test]
fn streaming_tiktok_parser_bounds_aweme_details_and_play_addr_keys() {
    use std::fmt::Write;
    // Build a detail response with 100 play_addr_* keys and 120 aweme_details items.
    let mut play_addrs = String::new();
    for i in 0..100 {
        let _ = write!(
            play_addrs,
            r#","play_addr_{i:03}":{{"url_list":["https://cdn.example/v{i}.mp4"]}}"#
        );
    }
    let mut details = String::from("[");
    for i in 0..120 {
        if i > 0 {
            details.push(',');
        }
        let id = if i == 10 { "7777777777" } else { "9999999999" };
        let _ = write!(
            details,
            r#"{{"aweme_id":"{id}","video":{{"duration":1000{play_addrs}}}}}"#
        );
    }
    details.push(']');
    let body = format!(r#"{{"status_code":0,"aweme_details":{details}}}"#);
    let env = crate::tiktok::detail::parse_envelope_for(body.as_bytes(), "7777777777").unwrap();
    // Only the matching aweme is retained.
    assert_eq!(env.aweme_details.len(), 1);
    let aweme = env.into_aweme("7777777777").unwrap();
    // play_addrs is bounded to at most 32 entries.
    assert!(aweme.video.play_addrs.len() <= 32);
    assert!(!aweme.video.play_addrs.is_empty());
}

#[test]
fn detail_shapes_preserve_numeric_ids_and_validate_after_a_match() {
    use crate::tiktok::detail;
    let number = "123456789012345678901234567890";
    for missing in [
        "null", "true", "false", "0", "-1", "1.25", number, r#""x""#, "[]", "{}",
    ] {
        let json =
            format!(r#"{{"aweme_id":{number},"image_post_info":{missing},"music":{missing}}}"#);
        let parsed = detail::parse_aweme(json.as_bytes()).unwrap();
        assert_eq!(parsed.aweme_id.as_deref(), Some(number));
        assert!(parsed.music.is_none(), "music = {missing}");
        assert!(parsed.image_post_info.is_none(), "images = {missing}");
    }
    let raw = br#"{"aweme_details":[{"aweme_id":"42","music":{"title":"track"}}, null],"message":"after"}"#;
    let parsed = detail::parse_envelope_for(raw, "42").unwrap();
    assert_eq!(parsed.message(), "after");
    assert_eq!(
        parsed.into_aweme("42").unwrap().music.unwrap().title,
        "track"
    );
    for broken in [
        br#"{"aweme_details":[{"aweme_id":"42"}, invalid]}"#.as_slice(),
        br#"{"aweme_details":[{"aweme_id":"42"}]} {}"#,
    ] {
        assert!(detail::parse_envelope_for(broken, "42").is_none());
    }
}

#[test]
fn tiktok_live_photos_keep_their_still_and_an_opaque_motion_asset() {
    let assets = Assets::new(&Config::fixture());
    let data = json!({"aweme_id":"123","image_post_info":{"images":[
        {"display_image":"still", "live_photo_info":{"is_live_photo":true,"live_photo":{
            "duration":3645, "play_addr_h264":{"url_list":["avc","backup"]}, "play_addr":"other"
        }}},
        {"display_image":"plain"},
        {"display_image":"boundary","live_photo_info":{"is_live_photo":true,"live_photo":{"duration":10000,"play_addr":"fallback"}}},
        {"display_image":"long","live_photo_info":{"is_live_photo":true,"live_photo":{"duration":10001,"play_addr":"long"}}},
        {"display_image":"disabled","live_photo_info":{"is_live_photo":false,"live_photo":{"duration":1,"play_addr":"disabled"}}},
        {"display_image":"malformed","live_photo_info":{"is_live_photo":true,"live_photo":42}},
        {"display_image":"missing","live_photo_info":{"is_live_photo":true,"live_photo":{"duration":1000}}}
    ]}});
    let parsed = crate::tiktok::detail::parse_aweme(&serde_json::to_vec(&data).unwrap()).unwrap();
    for post in [
        tiktok(&assets.batch(Route::Legacy), "123", &data, 0).unwrap(),
        tiktok_aweme(&assets.batch(Route::Legacy), "123", parsed, 0).unwrap(),
    ] {
        assert!(assets.post_live(&post));
        let public = serde_json::to_value(post).unwrap();
        let media = public["media"].as_array().unwrap();
        assert_eq!(media.len(), 7);
        for (index, slide) in media.iter().enumerate() {
            assert_eq!(slide["kind"], "image");
            assert_eq!(slide.get("live_photo").is_some(), matches!(index, 0 | 2));
            if let Some(clip) = slide.get("live_photo") {
                assert_eq!(clip["kind"], "video");
                assert_eq!(clip["position"], index);
                assert!(
                    clip["download_url"]
                        .as_str()
                        .unwrap()
                        .starts_with("/v1/assets/")
                );
                let src = assets.get(clip["asset_id"].as_str().unwrap()).unwrap();
                assert_eq!(
                    src.urls,
                    if index == 0 {
                        vec!["avc", "backup"]
                    } else {
                        vec!["fallback"]
                    }
                );
            }
        }
    }
}
