use super::*;
use crate::test_support::TestDb;

#[tokio::test]
#[ignore = "local PostgreSQL (make test-db)"]
async fn exclusive_ownership_and_pending_state_survive_restart() {
    let test = TestDb::new().await;
    let cfg = Arc::new(test.cfg.clone());
    let p = Pool::open(cfg.clone()).await.unwrap();
    assert_eq!(p.status().target, 10);
    assert_eq!(
        Pool::open(cfg.clone()).await.err(),
        Some("another process owns this identity pool")
    );
    let id = {
        let mut lease = p.acquire(None).await.unwrap();
        lease.app.session.lock().store_region = "fixture".into();
        lease.finish(None);
        lease.id
    };
    assert!(p.close().await);
    let p = Pool::open(cfg).await.unwrap();
    let pinned = p.acquire(Some(&id.to_string())).await.unwrap();
    assert_eq!(pinned.app.session.lock().store_region, "fixture");
    let other = p.acquire(None).await.unwrap();
    assert_ne!(other.id, id);
    drop((pinned, other));
    assert!(p.close().await);
    let count: i64 = sqlx::query_scalar(&format!(
        "SELECT assignment_count FROM {}.scrap_identities WHERE id=$1",
        test.cfg.schema
    ))
    .bind(id)
    .fetch_one(&test.db)
    .await
    .unwrap();
    assert_eq!(count, 1);
    test.close().await;
}

#[tokio::test]
async fn pinned_waiter_and_cancel_release_queue() {
    let mut cfg = Config::fixture();
    cfg.max_queue = 1;
    let p = Pool::fixture(Arc::new(cfg), "http://127.0.0.1:1");
    let mut active = Vec::new();
    for _ in 0..SLOTS {
        active.push(p.acquire(None).await.unwrap());
    }
    let held = active.pop().unwrap();
    let id = held.id.to_string();
    {
        let mut blocked = Box::pin(p.acquire(Some(&id)));
        assert!(futures_util::poll!(&mut blocked).is_pending());
        assert_eq!(p.acquire(None).await.err().unwrap().status, 503);
        drop(held);
        assert_eq!(p.acquire(None).await.err().unwrap().status, 503);
    }
    assert_eq!(p.acquire(None).await.unwrap().id.to_string(), id);
    drop(active);
    assert!(p.close().await);
}

#[tokio::test]
#[ignore = "local PostgreSQL (make test-db)"]
async fn pool_keeps_newer_checkpoint_while_old_write_waits() {
    let test = TestDb::new().await;
    let p = Pool::open(Arc::new(test.cfg.clone())).await.unwrap();
    let mut tx = test.db.begin().await.unwrap();
    sqlx::query(&format!(
        "LOCK TABLE {}.scrap_identities IN ACCESS EXCLUSIVE MODE",
        test.cfg.schema
    ))
    .execute(&mut *tx)
    .await
    .unwrap();
    let first = p.acquire(None).await.unwrap();
    let id = first.id.to_string();
    drop(first);
    tokio::time::sleep(Duration::from_millis(30)).await;
    let second = p.acquire(Some(&id)).await.unwrap();
    second.app.session.lock().store_region = "new".into();
    drop(second);
    tx.commit().await.unwrap();
    assert!(p.close().await);
    let last: String = sqlx::query_scalar(&format!(
        "SELECT session->>'storeRegion' FROM {}.scrap_identities",
        test.cfg.schema
    ))
    .fetch_one(&test.db)
    .await
    .unwrap();
    assert_eq!(last, "new");
    test.close().await;
}

#[tokio::test]
#[ignore = "local PostgreSQL (make test-db)"]
async fn owner_token_prevents_writes_after_intervening_process() {
    let test = TestDb::new().await;
    let cfg = Arc::new(test.cfg.clone());
    let p = Pool::open(cfg.clone()).await.unwrap();
    let sql="SELECT pg_terminate_backend(a.pid) FROM pg_stat_activity a JOIN pg_locks l ON l.pid=a.pid
        WHERE l.locktype='advisory' AND a.application_name='tt-scrap' AND a.datname=current_database()
        AND l.classid=(hashtextextended($1,0)>>32)::int::oid AND l.objid=(hashtextextended($1,0)&4294967295)::oid";
    let ended: bool = sqlx::query_scalar(sql)
        .bind(format!("{}.scrap_app.ram_pool", cfg.schema))
        .fetch_one(&test.db)
        .await
        .unwrap();
    assert!(ended);
    p.shared.persist.notify_one();
    timeout(Duration::from_secs(2), async {
        while p.shared.schedule.lock().access == Access::Ready {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(p.acquire(None).await.err().unwrap().status, 503);
    let other = Pool::open(cfg).await.unwrap();
    assert!(other.close().await);
    timeout(Duration::from_secs(4), p.lost()).await.unwrap();
    assert!(!p.ready());
    assert!(!p.close().await);
    test.close().await;
}

#[tokio::test]
#[ignore = "local PostgreSQL (make test-db)"]
async fn proxy_batches_keep_slot_ownership_and_restore_independent_health() {
    let mut t = TestDb::new().await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("synthetic-routes");
    std::fs::write(&file, "127.0.0.1:2101\n127.0.0.1:2102\n127.0.0.1:2101\n").unwrap();
    t.cfg.proxy_file = file.to_string_lossy().into_owned();
    let p = Pool::open(Arc::new(t.cfg.clone())).await.unwrap();
    assert_eq!(p.status().target, 30);
    assert_eq!(p.proxy_count(), 3);
    let ids = {
        let s = p.shared.schedule.lock();
        [s.slots[0].id, s.slots[SLOTS].id]
    };
    for id in ids {
        let mut lease = p.acquire(Some(&id.to_string())).await.unwrap();
        lease.finish(Some(&Error::network()));
    }
    assert!(p.close().await);
    std::fs::write(&file, "127.0.0.1:2102\n127.0.0.1:2101\n127.0.0.1:2103\n").unwrap();
    let p = Pool::open(Arc::new(t.cfg.clone())).await.unwrap();
    assert_eq!(p.status().target, 40);
    assert_eq!(p.proxy_count(), 4);
    assert!(p.shared_proxy(3).is_ok());
    assert!(p.shared_proxy(4).is_err());
    {
        let s = p.shared.schedule.lock();
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(s.slots[i * SLOTS].id, *id);
            assert_eq!(s.proxies[i].health.failures, 1);
        }
        assert_eq!(s.proxies[2].health.failures, 0);
        assert_eq!(s.proxies[3].health.failures, 0);
    }
    assert!(p.close().await);
    t.close().await;
}

fn fixture() -> Arc<Pool> {
    Pool::fixture(Arc::new(Config::fixture()), "http://127.0.0.1:1")
}

#[tokio::test]
async fn database_access_gates_both_api_and_cdn_without_losing_pool_ownership() {
    let p = fixture();
    let id = p.first_id().unwrap();
    for access in [Access::Reconnecting, Access::Unwritable] {
        p.shared.schedule.lock().access = access;
        assert!(p.ready());
        let api = p.acquire(Some(&id)).await.err().unwrap();
        let media = p.media_route(&id).err().unwrap();
        assert_eq!(api.status, 503);
        assert_eq!(api.message, media.message);
        assert_eq!(p.shared_proxy(0).err().unwrap().status, 503);
        assert_eq!(p.shared_media_route(0).err().unwrap().status, 503);
        assert!(p.media_transport(&id).is_none());
    }
    p.shared.schedule.lock().access = Access::Ready;
    let lease = p.acquire(Some(&id)).await.unwrap();
    assert!(p.media_route(&id).is_ok());
    assert!(p.shared_proxy(0).is_ok());
    drop(lease);
    assert!(p.close().await);
    assert!(p.media_route(&id).is_err());
    assert!(p.shared_proxy(0).is_err());
}

#[tokio::test]
async fn late_proxy_success_never_overwrites_new_failures_and_cancellation_is_neutral() {
    let p = fixture();
    let id = p.first_id().unwrap();
    let mut lease = p.acquire(Some(&id)).await.unwrap();
    let (_, version) = p.media_route(&id).unwrap();
    let persist = p.shared.persist.notified();
    p.report_media_outcome(&id, version, Some(&Error::network()));
    assert!(futures_util::poll!(std::pin::pin!(persist)).is_ready());
    p.report_media_outcome(&id, version, None);
    lease.finish(None);
    drop(lease);
    assert_eq!(p.media_route(&id).err().unwrap().status, 429);
    assert_eq!(p.shared_proxy(0).err().unwrap().status, 429);
    assert_eq!(p.shared_media_route(0).err().unwrap().status, 429);
    assert_eq!(p.acquire(None).await.err().unwrap().status, 429);
    // Simulate expiry without a wall-clock delay.
    {
        let mut state = p.shared.schedule.lock();
        assert_eq!(state.proxies[0].health.failures, 1);
        state.proxies[0].health.cooldown_until = 0;
    }
    let cancelled = p.acquire(Some(&id)).await.unwrap();
    cancelled.app.session.lock().store_region = "checkpoint".into();
    drop(cancelled);
    {
        let s = p.shared.schedule.lock();
        assert_eq!(s.proxies[0].health.failures, 1);
        assert_eq!(s.dirty[&s.slots[0].id].session.store_region, "checkpoint");
    }
    let (_, current) = p.media_route(&id).unwrap();
    p.report_media_outcome(&id, current, None);
    assert_eq!(p.shared.schedule.lock().proxies[0].health.failures, 0);
    assert!(p.close().await);
}

#[tokio::test]
async fn preparation_is_idempotent_and_can_restart_after_losing_registration() {
    let p = fixture();
    let idle = p.status();
    assert_eq!(idle.state, "idle");
    assert!(idle.started_at.is_none() && idle.finished_at.is_none());
    for slot in &mut p.shared.schedule.lock().slots {
        slot.registered = true;
    }
    let run = p.start().unwrap();
    assert_eq!(run.state, "running");
    assert_eq!(p.start().unwrap().started_at, run.started_at);
    assert!(run.started_at.is_some() && run.finished_at.is_none());
    p.prepare().await.unwrap();
    let complete = p.start().unwrap();
    assert_eq!(complete.state, "completed");
    assert_eq!(complete.ready, complete.target);
    assert!(complete.finished_at.is_some());
    {
        let mut s = p.shared.schedule.lock();
        s.slots[0].registered = false;
        s.proxies[0].next_registration = Instant::now() + Duration::from_secs(60);
    }
    let pending = p.start().unwrap();
    assert_eq!(pending.state, "running");
    let done = p.shared.prepared.notified();
    assert!(p.close().await);
    assert!(futures_util::poll!(std::pin::pin!(done)).is_ready());
    let failed = p.status();
    assert_eq!(failed.state, "failed");
    assert_eq!(failed.failed, 1);
    assert!(failed.finished_at.is_some());
    assert!(p.start().is_err());
}
