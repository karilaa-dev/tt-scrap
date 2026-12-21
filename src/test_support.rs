use crate::Config;
use axum::Router;
use sqlx::PgPool;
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
