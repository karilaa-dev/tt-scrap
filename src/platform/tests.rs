use crate::{
    model::{Details, Route},
    operation::Operation,
    platform::resolve::Platform,
    test_support::{self, Server, TestDb},
};
use axum::{
    Router,
    http::{HeaderMap, Uri},
    response::IntoResponse,
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[tokio::test]
async fn tiktok_registration_and_shared_music_metadata() {
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    let server=Server::new(Router::new().fallback(move|uri:Uri|{
        let calls=calls.clone();
        async move {
            match uri.path() {
                "/service/2/device_register/"=>r#"{"device_id_str":"1234567890123456","install_id_str":"2345678901234567"}"#.into_response(),
                "/ms/get_seed"=>include_bytes!("../../tests/fixtures/sdk-seed.bin").as_slice().into_response(),
                "/aweme/v1/aweme/detail/"=>{
                    calls.fetch_add(1,Ordering::SeqCst);
                    r#"{"aweme_detail":{"aweme_id":"1234567890123456789","music":{"title":"song","play_url":{"url_list":["https://cdn.example/test.mp3"]}},"video":{"duration":3000,"play_addr":{"url_list":["https://cdn.example/video.mp4"]}}}}"#.into_response()
                }
                _=>panic!("unexpected mock path"),
            }
        }
    })).await;
    let mut cfg = crate::Config::fixture();
    cfg.cache_max = 100;
    let s = test_support::service(cfg, &server.url).await;
    let op = Operation::default();
    let url = "https://www.tiktok.com/@name/video/1234567890123456789";
    let alias = format!("{url}?alias=1");
    let (first, second) = tokio::join!(s.tiktok(url, false, &op), s.tiktok(&alias, false, &op));
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(second.source_url, alias);
    assert!(Arc::ptr_eq(&first.post, &second.post));
    let music = s.music(&first.post.source_id, false, &op).await.unwrap();
    assert_eq!(music.extraction_id, first.post.extraction_id);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let audio = s
        .assets
        .get(&music.music.audio.as_ref().unwrap().asset_id.to_string())
        .unwrap();
    assert!(matches!(*audio.route, Route::TikTok { .. }));
    assert!(
        s.get(&first.post.extraction_id.to_string(), Platform::TikTok)
            .is_ok()
    );
    assert!(
        s.get(&first.post.extraction_id.to_string(), Platform::Instagram)
            .is_err()
    );
    assert_eq!(s.tt.status().ready, 1);
    let refreshed = s.tiktok(url, true, &op).await.unwrap();
    assert_ne!(first.post.extraction_id, refreshed.post.extraction_id);
    assert_eq!(count.load(Ordering::SeqCst), 2);

    // Evict the assets independently of the metadata. Aliases should join
    // the same refresh and publish only the usable replacement.
    let unrelated = s.assets.batch(Route::Legacy);
    for _ in 0..crate::cache::asset_capacity(s.cfg.cache_max) {
        unrelated.register(
            vec!["https://cdn.example/a".into()],
            crate::model::Kind::Image,
            "a.jpg".into(),
            0,
            0,
        );
    }
    assert!(!s.assets.post_live(&refreshed.post));
    let (a, b) = tokio::join!(s.tiktok(url, false, &op), s.tiktok(&alias, false, &op));
    let (a, b) = (a.unwrap(), b.unwrap());
    assert!(Arc::ptr_eq(&a.post, &b.post));
    assert!(s.assets.post_live(&a.post));
    assert_ne!(a.post.extraction_id, refreshed.post.extraction_id);
    assert_eq!(count.load(Ordering::SeqCst), 3);
    assert!(
        s.get(&a.post.extraction_id.to_string(), Platform::TikTok)
            .is_ok()
    );
    test_support::close(&s).await;
}

#[tokio::test]
async fn instagram_aliases_and_fallback_share_attempts() {
    check_instagram(None).await;
}

#[tokio::test]
#[ignore = "local PostgreSQL (make test-db)"]
async fn instagram_aliases_and_fallback_have_exact_attempt_rows() {
    check_instagram(Some(TestDb::new().await)).await;
}

async fn check_instagram(db: Option<TestDb>) {
    let mut cfg = db
        .as_ref()
        .map_or_else(crate::Config::fixture, |t| t.cfg.clone());
    let server = Server::new(Router::new().fallback(|uri: Uri, h: HeaderMap| async move {
        match uri.path() {
            "/api/v1/media/3902057773219159336/info/" => {
                assert_eq!(h["authorization"], "Bearer IGT:2:fixture");
                include_str!("../../tests/fixtures/instagram-video.json")
            }
            "/convert" => {
                assert_eq!(h["x-rapidapi-key"], "test-only");
                assert!(!h.contains_key("authorization"));
                r#"{"media":[{"url":"https://cdn.example/story.jpg"}]}"#
            }
            _ => panic!("unexpected mock path"),
        }
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let manifest = dir.path().join("accounts.json");
    std::fs::write(
        &manifest,
        r#"{"accounts":[{"id":"fixture","authorization":"IGT:2:fixture"}]}"#,
    )
    .unwrap();
    cfg.accounts_file = manifest.display().to_string();
    cfg.legacy_fallback = true;
    cfg.rapid_key = "test-only".into();
    cfg.rapid_url = server.url.clone();
    let s = if db.is_some() {
        let cfg = Arc::new(cfg);
        let tt = crate::identity::Pool::fixture(cfg.clone(), &server.url);
        let ig = crate::instagram::Pool::at(cfg.clone(), &server.url)
            .await
            .unwrap();
        crate::platform::Service::new(cfg, tt, ig).unwrap()
    } else {
        test_support::service(cfg, &server.url).await
    };
    let (a, b) = tokio::join!(
        s.instagram("https://www.instagram.com/p/DYm5N7px50o/", false),
        s.instagram("https://instagram.com/reel/DYm5N7px50o?tracking=1", false)
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert!(Arc::ptr_eq(&a.post, &b.post));
    assert_ne!(a.resolved_url, b.resolved_url);
    assert!(matches!(
        &a.post.details,
        Details::Instagram { method: "app", .. }
    ));
    let story = s
        .instagram("https://instagram.com/stories/name/123/", false)
        .await
        .unwrap();
    assert!(matches!(
        &story.post.details,
        Details::Instagram {
            method: "legacy",
            ..
        }
    ));
    let rows = if let Some(t) = &db {
        sqlx::query_as::<_, (bool, bool)>(&format!(
            "SELECT legacy_used,succeeded FROM {}.scrap_instagram_attempts ORDER BY created_at",
            t.cfg.schema
        ))
        .fetch_all(&t.db)
        .await
        .unwrap()
    } else {
        s.ig.store.fixture_attempts.as_ref().unwrap().lock().clone()
    };
    assert_eq!(rows, [(false, true), (false, false), (true, true)]);
    test_support::close(&s).await;
    if let Some(t) = db {
        t.close().await;
    }
}
