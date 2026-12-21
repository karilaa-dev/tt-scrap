use super::*;
use crate::test_support::TestDb;
use serde_json::json;

#[tokio::test]
#[ignore = "local PostgreSQL (make test-db)"]
async fn persisted_session_checks_identity_and_keeps_health_until_flushed() {
    let t = TestDb::new().await;
    let store = Store::open(&t.cfg, &[]).await.unwrap();
    let mut a = Stored {
        id: "fixture".into(),
        username: "Name".into(),
        user_id: "123".into(),
        cookies: Some(Arc::new(json!([
            {"name":"sessionid","value":"fixture","domain":".instagram.com","path":"/"},
            {"name":"ds_user_id","value":"123","domain":".instagram.com","path":"/"}
        ]))),
        device: Some(Device::new("random").unwrap()),
        ..Default::default()
    };
    assert!(store.insert(&a).await.unwrap());
    assert!(!store.insert(&a).await.unwrap());
    let mut old = store.load().await.unwrap().remove(0);
    assert_eq!(old.username, "name");
    assert!(!old.auth.is_empty());
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT android_authorization IS NULL FROM scrap_instagram_accounts"
        )
        .fetch_one(&store.db)
        .await
        .unwrap()
    );
    a.cookies = None;
    a.auth = "Bearer IGT:2:new".into();
    a.state.mid = "new".into();
    store.replace(&a, false).await.unwrap();
    old.state.mid = "stale".into();
    store.checkpoint(&old).await.unwrap();
    let until = Utc::now() + chrono::Duration::hours(48);
    sqlx::query("ALTER TABLE scrap_instagram_accounts RENAME TO temporarily_unavailable")
        .execute(&store.db)
        .await
        .unwrap();
    store.record(&a.id, Some("challenge_required"), Some(until));
    assert!(store.flush().await.is_err());
    assert!(store.dirty());
    sqlx::query("ALTER TABLE temporarily_unavailable RENAME TO scrap_instagram_accounts")
        .execute(&store.db)
        .await
        .unwrap();
    store.record(&a.id, None, Some(Utc::now()));
    store.close().await.unwrap();
    let store = Store::open(&t.cfg, &[]).await.unwrap();
    let restored = store.load().await.unwrap().remove(0);
    assert_eq!(restored.state.mid, "new");
    assert_eq!(restored.reason, "challenge_required");
    assert!(restored.dead);
    assert_eq!(
        restored.cooldown.unwrap().timestamp_micros(),
        until.timestamp_micros()
    );
    assert!(store.replace(&a, false).await.is_err());
    store.replace(&a, true).await.unwrap();
    assert!(!store.load().await.unwrap()[0].dead);
    store.close().await.unwrap();
    t.close().await;
}

#[tokio::test]
#[ignore = "local PostgreSQL (make test-db)"]
async fn logs_success_failure_and_canceled_attempts() {
    let t = TestDb::new().await;
    let store = Store::open(&t.cfg, &[]).await.unwrap();
    store.attempt("1", false, async { Ok(()) }).await.unwrap();
    assert!(
        store
            .attempt::<()>("2", true, async { Err(Error::timeout()) })
            .await
            .is_err()
    );
    let (tx, rx) = tokio::sync::oneshot::channel();
    let background = store.clone();
    let task = tokio::spawn(async move {
        background
            .attempt::<()>("3", false, async {
                tx.send(()).unwrap();
                std::future::pending().await
            })
            .await
    });
    rx.await.unwrap();
    task.abort();
    let _ = task.await;
    store.tasks.close();
    store.tasks.wait().await;
    let rows=sqlx::query_as::<_,(bool,bool,String)>("SELECT legacy_used,succeeded,coalesce(error_code,'') FROM scrap_instagram_attempts WHERE finished_at IS NOT NULL ORDER BY source_id")
        .fetch_all(&store.db).await.unwrap();
    assert_eq!(
        rows,
        vec![
            (false, true, "".into()),
            (true, false, "upstream_timeout".into()),
            (false, false, "request_canceled".into())
        ]
    );
    store.close().await.unwrap();
    t.close().await;
}

#[tokio::test]
#[ignore = "local PostgreSQL (make test-db)"]
async fn cancellation_while_insert_is_locked_still_finishes_the_attempt() {
    use tokio::time::{Duration, timeout};
    let t = TestDb::new().await;
    let store = Store::open(&t.cfg, &[]).await.unwrap();
    let mut lock = store.db.begin().await.unwrap();
    sqlx::query("LOCK TABLE scrap_instagram_attempts IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let worker = store.clone();
    let task = tokio::spawn(async move {
        worker
            .attempt::<()>("pending", false, async {
                panic!("canceled request must not fetch metadata")
            })
            .await
    });
    timeout(Duration::from_secs(2), async {
        loop {
            let waiting:bool=sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE relation='scrap_instagram_attempts'::regclass AND NOT granted)"
            ).fetch_one(&mut *lock).await.unwrap();
            if waiting{break;}
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    lock.commit().await.unwrap();
    timeout(Duration::from_secs(3), store.close())
        .await
        .unwrap()
        .unwrap();
    let result:(bool,String,bool)=sqlx::query_as(&format!(
        "SELECT succeeded,error_code,finished_at IS NOT NULL FROM {}.scrap_instagram_attempts WHERE source_id='pending'",t.cfg.schema))
        .fetch_one(&t.db).await.unwrap();
    assert_eq!(result, (false, "request_canceled".to_owned(), true));
    t.close().await;
}

#[tokio::test]
#[ignore = "local PostgreSQL (make test-db)"]
async fn batched_manifest_retains_ordinal_and_skips_existing_sessions() {
    let t = TestDb::new().await;
    let mut seeds = (0..520)
        .map(|n| {
            serde_json::from_value::<Seed>(json!({
                "id":format!("account-{n}"),
                "authorization":format!("Bearer IGT:2:synthetic-{n}"),
                "session_state":{"mid":format!("test-{n}")}
            }))
            .unwrap()
        })
        .collect::<Vec<_>>();
    let store = Store::open(&t.cfg, &seeds).await.unwrap();
    store.close().await.unwrap();
    seeds.reverse();
    seeds[0].authorization = "Bearer IGT:2:obsolete".into();
    let store = Store::open(&t.cfg, &seeds).await.unwrap();
    let accounts = store.load().await.unwrap();
    assert_eq!(accounts.len(), 520);
    for (i, a) in accounts.iter().enumerate() {
        assert_eq!(a.id, format!("account-{i}"));
        assert_eq!(a.auth, format!("Bearer IGT:2:synthetic-{i}"));
        assert_eq!(a.state.mid, format!("test-{i}"));
    }
    store.close().await.unwrap();
    t.close().await;
}
