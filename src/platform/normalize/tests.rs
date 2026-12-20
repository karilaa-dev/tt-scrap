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
