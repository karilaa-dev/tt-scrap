use crate::Config;
use axum::{Router, body::Bytes, extract::Request};
use sqlx::PgPool;
use std::collections::HashMap;
use tokio::task::JoinHandle;
use uuid::Uuid;

#[path = "../benches/support/http.rs"]
mod benchmark;

#[path = "../tests/support/mod.rs"]
mod support;

pub struct TestDb {
    pub cfg: Config,
    pub db: PgPool,
}

impl TestDb {
    pub async fn new() -> Self {
        let mut cfg = Config::fixture();
        cfg.db_url = support::test_db_url();
        cfg.schema = format!("scrap_test_{}", Uuid::new_v4().simple());
        cfg.include_host = true;
        let db = PgPool::connect(&cfg.db_url).await.unwrap();
        sqlx::query(&format!("CREATE SCHEMA {}", cfg.schema))
            .execute(&db)
            .await
            .unwrap();
        Self { cfg, db }
    }
    pub async fn close(self) {
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.cfg.schema))
            .execute(&self.db)
            .await
            .unwrap();
        self.db.close().await;
    }
}

pub struct Server {
    task: JoinHandle<()>,
    pub url: String,
}

impl Server {
    pub async fn new(router: Router) -> Self {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { url, task }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub async fn service(cfg: Config, origin: &str) -> std::sync::Arc<crate::platform::Service> {
    use crate::{identity, instagram, platform::Service};
    let cfg = std::sync::Arc::new(cfg);
    let tt = identity::Pool::fixture(cfg.clone(), origin);
    let ig = instagram::Pool::fixture(cfg.clone(), origin).await;
    Service::new(cfg, tt, ig).unwrap()
}

pub async fn close(service: &crate::platform::Service) {
    service.ig.close().await.unwrap();
    assert!(service.tt.close().await);
}

pub async fn proxy_service(
    cfg: Config,
    proxies: &[&str],
) -> std::sync::Arc<crate::platform::Service> {
    let cfg = std::sync::Arc::new(cfg);
    let tt = crate::identity::Pool::fixture_proxies(cfg.clone(), proxies);
    let ig = crate::instagram::Pool::fixture(cfg.clone(), "http://127.0.0.1:1").await;
    crate::platform::Service::new(cfg, tt, ig).unwrap()
}

/// Synthetic mixed post, with an abbreviated entities list and a quoted
/// post that must never contribute attachments or counters.
pub fn x_post(id: &str) -> serde_json::Value {
    serde_json::json!({
        "__typename": "Tweet",
        "rest_id": id,
        "core": {"user_results": {"result": {"core": {"screen_name": "example"}}}},
        "views": {"state": "EnabledWithCount", "count": "4294967296"},
        "quoted_status_result": {"result": {"legacy": {"favorite_count": 99}}},
        "legacy": {
            "id_str": id,
            "created_at": "Thu Jan 01 13:45:21 +0000 2026",
            "favorite_count": 17, "reply_count": 0,
            "full_text": "Light &amp; shade https://t.co/photo",
            "entities": {"media": [{"type": "photo"}]},
            "extended_entities": {"media": [
                {"type": "photo", "url": "https://t.co/photo",
                 "media_url_https": "https://pbs.twimg.com/media/example.jpg",
                 "original_info": {"width": 320, "height": 180}},
                {"type": "video", "media_url_https": "https://pbs.twimg.com/cover.jpg",
                 "original_info": {"width": 1920, "height": 1080},
                 "video_info": {"duration_millis": 4001, "variants": [
                     {"content_type": "application/x-mpegURL", "url": "https://video.twimg.com/list.m3u8"},
                     {"content_type": "video/mp4", "bitrate": 850000, "url": "https://video.twimg.com/vid/avc1/640x360/main.mp4?tag=12"},
                     {"content_type": "video/mp4", "bitrate": 400000, "url": "https://video.twimg.com/vid/320x180/low.mp4"}
                 ]}}
            ]}
        }
    })
}

pub async fn parts(req: Request) -> HashMap<String, Bytes> {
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

pub fn jpeg(w: u16, h: u16) -> Bytes {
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
