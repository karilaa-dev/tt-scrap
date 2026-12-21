use super::{Pool, credentials::Credentials, login::Endpoints, store::Stored};
use crate::test_support::{Server, TestDb};
use axum::{
    Router,
    http::{HeaderMap, StatusCode, Uri},
    response::IntoResponse,
};
use serde_json::json;
use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

fn fixture(id: &str) -> Stored {
    Stored {
        id: id.to_owned(),
        auth: format!("Bearer IGT:2:{id}"),
        username: id.to_owned(),
        user_id: id.to_owned(),
        ..Default::default()
    }
}

#[tokio::test]
async fn independent_slots_priority_and_cancel_safe_update() {
    let mut cfg = crate::Config::fixture();
    cfg.active_accounts = 1;
    cfg.account_concurrency = 1;
    cfg.account_downloads = 1;
    cfg.max_queue = 1;
    let p = Pool::fixture(Arc::new(cfg), "http://127.0.0.1:1").await;
    for id in ["1", "2"] {
        p.add(fixture(id)).unwrap();
    }
    assert_eq!(p.status()[1].state, "reserve");
    let lease = p.acquire(None, &HashSet::new()).await.unwrap();
    let account = lease.account.clone();
    let media = p.media("1").await.unwrap();
    let mut queued = Box::pin(p.media("1"));
    assert!(futures_util::poll!(&mut queued).is_pending());
    assert_eq!(
        p.acquire(None, &HashSet::new()).await.err().unwrap().code,
        "service_busy"
    );
    drop(queued);
    let mut pause = Box::pin(p.pause(account.clone()));
    assert!(futures_util::poll!(&mut pause).is_pending());
    assert_eq!(
        p.pause(account.clone()).await.err().unwrap().code,
        "import_busy"
    );
    drop(pause);
    drop(lease);
    let lease = p.acquire(None, &HashSet::new()).await.unwrap();
    assert_eq!(lease.account.id, "1");
    drop(lease);
    account.live.lock().row.cooldown = Some(chrono::Utc::now() + chrono::Duration::minutes(10));
    assert!(p.ready());
    assert_eq!(
        p.acquire(None, &HashSet::new()).await.err().unwrap().code,
        "upstream_rate_limited"
    );
    account.live.lock().row.dead = true;
    assert_eq!(
        p.acquire(None, &HashSet::new()).await.unwrap().account.id,
        "2"
    );
    drop(media);
    assert!(p.media("1").await.is_ok());
    p.close().await.unwrap();
}

#[tokio::test]
async fn malformed_trailing_record_does_not_disable_a_live_session() {
    let mut cfg = crate::Config::fixture();
    cfg.ig_attempts = 1;
    let server = Server::new(Router::new().fallback(|uri: Uri| async move {
        if uri.path().contains("/11/") {
            r#"{"challenge_required":true}{"status":"#
        } else {
            r#"{"items":[1]}{"items":[2]}"#
        }
    }))
    .await;
    let p = Pool::fixture(Arc::new(cfg), &server.url).await;
    let account = p.add(fixture("123")).unwrap();
    let error = p.detail("11").await.unwrap_err();
    assert_eq!(error.code, "upstream_extraction_error");
    assert!(p.ready() && !p.store.dirty());
    assert!(!account.live.lock().row.dead);
    assert_eq!(p.detail("12").await.unwrap().0["items"], json!([1, 2]));
    p.close().await.unwrap();
}

#[tokio::test]
#[ignore = "local PostgreSQL (make test-db)"]
async fn metadata_uses_private_context_and_persists_restrictions() {
    let mut t = TestDb::new().await;
    t.cfg.ig_retry_delay = Duration::ZERO;
    let server = Server::new(Router::new().fallback(|uri: Uri, h: HeaderMap| async move {
        assert!(h.contains_key("authorization"));
        if uri.path().contains("/11/") {
            return (
                [
                    ("ig-set-x-mid", "machine"),
                    ("set-cookie", "key=yes; Path=/"),
                ],
                r#"{"items":[1]}{"items":[2]}"#,
            )
                .into_response();
        }
        assert_eq!(h["x-mid"], "machine");
        assert_eq!(h["cookie"], "key=yes");
        (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "7200")],
            r#"{"message":"challenge_required"}"#,
        )
            .into_response()
    }))
    .await;
    let p = Pool::connect(
        Arc::new(t.cfg.clone()),
        vec![],
        Endpoints {
            api: server.url.clone(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let item = fixture("123");
    p.store.insert(&item).await.unwrap();
    p.add(item).unwrap();
    let (v, id) = p.detail("11").await.unwrap();
    assert_eq!(id, "123");
    assert_eq!(v["items"], json!([1, 2]));
    let err = p.detail("12").await.unwrap_err();
    assert_eq!(err.code, "upstream_authentication_error");
    assert!(!p.ready());
    let a = p.store.load().await.unwrap().remove(0);
    assert_eq!(a.state.mid, "machine");
    assert_eq!(a.reason, "challenge_required");
    assert!(a.cooldown.unwrap() > chrono::Utc::now() + chrono::Duration::minutes(119));
    assert!(p.media(&id).await.is_ok());
    p.close().await.unwrap();
    t.close().await;
}

fn cookies(id: &str, session: &str) -> Credentials {
    Credentials {
        cookies: Some(json!([
            {"domain":".instagram.com","name":"ds_user_id","value":id,"path":"/"},
            {"domain":".instagram.com","name":"sessionid","value":session,"path":"/"}
        ])),
        ..Default::default()
    }
}

#[tokio::test]
#[ignore = "local PostgreSQL (make test-db)"]
async fn import_verifies_once_preserves_backup_and_stops_on_throttle() {
    let t = TestDb::new().await;
    let count = Arc::new(AtomicUsize::new(0));
    let requests = count.clone();
    let server = Server::new(Router::new().fallback(move |uri: Uri, h: HeaderMap| {
        let calls = requests.clone();
        async move {
            if uri.path() == "/probe" {
                assert!(!h.contains_key("authorization"));
                return r#"{"ip":"192.0.2.1"}"#.into_response();
            }
            assert!(h.contains_key("authorization"));
            if calls.fetch_add(1, Ordering::Relaxed) >= 2 {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("retry-after", "7200")],
                    "malformed",
                )
                    .into_response();
            }
            r#"{"user":{"pk":123,"username":"name"},"status":"ok"}"#.into_response()
        }
    }))
    .await;
    let pool = Pool::connect(
        Arc::new(t.cfg.clone()),
        vec![String::new()],
        Endpoints {
            api: server.url.clone(),
            probe: format!("{}/probe", server.url),
            bootstrap: server.url.clone(),
        },
    )
    .await
    .unwrap();
    let rows = pool.import(vec![cookies("123", "test")]).await.unwrap();
    assert_eq!(rows[0].status, "imported");
    let id = rows[0].account_id.clone();
    let rows = pool.import(vec![cookies("123", "test")]).await.unwrap();
    assert_eq!(rows[0].status, "duplicate");
    let login = Credentials {
        username: "NAME".into(),
        password: "fixture-secret".into(),
        ..Default::default()
    };
    let rows = pool.import(vec![login]).await.unwrap();
    assert_eq!(rows[0].status, "updated");
    assert_eq!(count.load(Ordering::Relaxed), 1);
    let rows = pool.import(vec![cookies("123", "replace")]).await.unwrap();
    assert_eq!(rows[0].status, "updated");
    assert_eq!(rows[0].account_id, id);
    let rows = pool
        .import(vec![cookies("123", "new"), cookies("456", "skipped")])
        .await
        .unwrap();
    assert_eq!(rows[0].error_code, "upstream_rate_limited");
    assert_eq!(rows[1].error_code, "batch_rate_limited");
    assert_eq!(
        pool.import(vec![cookies("123", "new")]).await.unwrap()[0].error_code,
        "upstream_rate_limited"
    );
    assert_eq!(count.load(Ordering::Relaxed), 3);
    let saved = pool.store.load().await.unwrap().remove(0);
    assert!(saved.backup.is_some() && saved.cooldown.is_some() && !saved.dead);
    let data = serde_json::to_string(&pool.status()).unwrap();
    for private in [
        "fixture-secret",
        "IGT:2:",
        "sessionid",
        "replace",
        "cookies",
        "android_id",
    ] {
        assert!(!data.contains(private));
    }
    pool.close().await.unwrap();
    t.close().await;
}

#[tokio::test]
#[ignore = "local PostgreSQL (make test-db)"]
async fn interrupted_metadata_retains_only_explicit_throttles_after_restart() {
    use axum::body::{Body, Bytes};
    use tokio::time::timeout;
    let t = TestDb::new().await;
    let server = Server::new(Router::new().fallback(|uri: Uri| async move {
        let status = if uri.path().contains("/11/") {
            StatusCode::OK
        } else {
            StatusCode::TOO_MANY_REQUESTS
        };
        let mid = if status == StatusCode::OK {
            "first"
        } else {
            "second"
        };
        let stalled = futures_util::stream::pending::<std::io::Result<Bytes>>();
        (
            status,
            [("ig-set-x-mid", mid), ("retry-after", "7200")],
            Body::from_stream(stalled),
        )
    }))
    .await;
    let cfg = Arc::new(t.cfg.clone());
    let pool = Pool::at(cfg.clone(), &server.url).await.unwrap();
    let item = fixture("123");
    pool.store.insert(&item).await.unwrap();
    let account = pool.add(item).unwrap();
    for (id, mid, limited) in [("11", "first", false), ("12", "second", true)] {
        let worker = pool.clone();
        let task = tokio::spawn(async move { worker.detail(id).await });
        timeout(Duration::from_secs(3), async {
            while account.live.lock().row.state.mid != mid {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(account.live.lock().row.cooldown.is_some(), limited);
    }
    pool.close().await.unwrap();
    let pool = Pool::at(cfg, &server.url).await.unwrap();
    let saved = pool.store.load().await.unwrap().remove(0);
    assert!(!saved.dead);
    assert!(saved.cooldown.unwrap() > chrono::Utc::now() + chrono::Duration::minutes(119));
    assert_eq!(
        pool.detail("13").await.unwrap_err().code,
        "upstream_rate_limited"
    );
    pool.close().await.unwrap();
    t.close().await;
}
