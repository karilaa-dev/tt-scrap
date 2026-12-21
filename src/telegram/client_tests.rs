use super::*;
use crate::{operation::Delivery, spool::Buffer, test_support::Server};
use axum::{
    Router,
    body::to_bytes,
    extract::Request,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use futures_util::StreamExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::time::Instant;

fn budget() -> Operation {
    let mut h = HeaderMap::new();
    h.insert("x-tt-operation-budget-ms", "15000".parse().unwrap());
    Operation::parse(&h, "/v1/tiktok/telegram-deliveries", Instant::now()).unwrap()
}

fn upload(size: u64) -> Upload {
    Upload {
        field: "document_file".into(),
        file: MediaFile {
            data: Buffer::from_bytes(vec![5; size as usize]),
            mime: "image/jpeg",
            size,
            filename: "fixture.jpg".into(),
        },
    }
}

#[tokio::test]
async fn delivery_commit_waits_for_the_verified_tail_and_consumed_notice() {
    let op = budget();
    let mut rx = op.observe();
    assert_eq!(rx.recv().await.unwrap().stage, "admission");
    let (tx, hold) = oneshot::channel();
    let committed = Arc::new(AtomicBool::new(false));
    let multipart = Multipart::new(Fields::new(), vec![upload(HOLD + 33)]).unwrap();
    let mut stream = Box::pin(multipart.stream(Some(hold), op.clone(), committed.clone()));
    assert!(stream.next().await.unwrap().is_ok());
    assert_eq!(stream.next().await.unwrap().unwrap().len(), 33);
    op.start_upload();
    assert!(futures_util::poll!(stream.next()).is_pending());
    assert!(rx.try_recv().is_err());
    tx.send(()).unwrap();
    assert!(futures_util::poll!(stream.next()).is_pending());
    let event = rx.try_recv().unwrap();
    assert_eq!(event.kind, "delivery_commit");
    assert!(!op.may_retry());
    assert!(futures_util::poll!(stream.next()).is_pending());
    event.flushed.unwrap().send(()).unwrap();
    assert_eq!(stream.next().await.unwrap().unwrap().len(), HOLD as usize);
    assert!(stream.next().await.unwrap().is_ok());
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn canceled_preparation_and_full_upload_queue_never_commit() {
    let op = budget();
    let mut rx = op.observe();
    rx.recv().await.unwrap();
    let (tx, hold) = oneshot::channel();
    drop(tx);
    let committed = Arc::new(AtomicBool::new(false));
    let multipart = Multipart::new(Fields::new(), vec![upload(256)]).unwrap();
    let mut stream = Box::pin(multipart.stream(Some(hold), op.clone(), committed));
    op.start_upload();
    assert!(stream.next().await.unwrap().is_ok());
    assert!(stream.next().await.unwrap().is_err());
    assert!(rx.try_recv().is_err());
    let t = op.finish(504, "failed", "upstream_timeout").unwrap();
    assert_eq!(t.delivery_state, Delivery::Uncommitted);
    assert!(t.safe_to_retry);

    let op = budget();
    let mut cfg = Config::fixture();
    cfg.bot_token = "fixture".into();
    cfg.telegram_url = "http://127.0.0.1:1".into();
    cfg.uploads = 1;
    cfg.upload_max = 1024;
    let c = Client::new(Arc::new(cfg)).unwrap();
    let _permit = c.gate.acquire().await.unwrap();
    let (tx, hold) = oneshot::channel();
    tx.send(()).unwrap();
    let call = c.call(
        &op,
        "sendDocument",
        Fields::new(),
        vec![upload(200)],
        Some(hold),
    );
    assert!(futures_util::poll!(std::pin::pin!(call)).is_pending());
    let t = op.finish(504, "failed", "upstream_timeout").unwrap();
    assert_eq!(t.delivery_state, Delivery::NotStarted);
    assert!(t.safe_to_retry);
    let op = budget();
    let e = c
        .call(&op, "sendDocument", Fields::new(), vec![upload(2048)], None)
        .await
        .err()
        .unwrap();
    assert_eq!(e.code, "asset_too_large");
    assert_eq!(
        op.finish(413, "failed", e.code).unwrap().delivery_state,
        Delivery::NotStarted
    );
}

#[tokio::test]
async fn telegram_confirmation_requires_a_single_valid_response_and_never_replays() {
    let count = Arc::new(AtomicUsize::new(0));
    let requests = count.clone();
    let server = Server::new(Router::new().fallback(move |r: Request| {
        let requests = requests.clone();
        async move {
            requests.fetch_add(1, Ordering::SeqCst);
            let (parts, body) = r.into_parts();
            let data = to_bytes(body, 65536).await.unwrap();
            assert_eq!(parts.headers["content-length"], data.len().to_string());
            let (status, data) = match parts.uri.path() {
                "/botfixture/success" => (200, r#"{"ok":true,"result":{"message_id":1}}"#),
                "/botfixture/rejected" => (400, r#"{"ok":false,"error_code":400}"#),
                "/botfixture/soft" => (200, r#"{"ok":false,"error_code":429}"#),
                "/botfixture/trailing" => (200, r#"{"ok":true} {"ok":false}"#),
                "/botfixture/bad" => (200, "not JSON"),
                "/botfixture/array" => (200, "[true,null]"),
                "/botfixture/duplicate" => (200, r#"{"ok":true,"ok":false,"error_code":400}"#),
                "/botfixture/conflict" => (200, r#"{"ok":true,"error_code":400}"#),
                "/botfixture/wrong_type" => (400, r#"{"ok":false,"error_code":"400"}"#),
                "/botfixture/server" => (500, r#"{"ok":false,"error_code":500}"#),
                "/botfixture/redirect" => {
                    return (
                        StatusCode::TEMPORARY_REDIRECT,
                        [("location", "/botfixture/success")],
                    )
                        .into_response();
                }
                _ => panic!("unexpected mock request"),
            };
            (StatusCode::from_u16(status).unwrap(), data).into_response()
        }
    }))
    .await;
    let mut cfg = Config::fixture();
    cfg.bot_token = "fixture".into();
    cfg.telegram_url = server.url.clone();
    let client = Client::new(Arc::new(cfg)).unwrap();
    for (n, (name, state, safe)) in [
        ("success", Delivery::Confirmed, false),
        ("rejected", Delivery::Rejected, true),
        ("soft", Delivery::Rejected, true),
        ("trailing", Delivery::Unknown, false),
        ("bad", Delivery::Unknown, false),
        ("array", Delivery::Unknown, false),
        ("duplicate", Delivery::Unknown, false),
        ("conflict", Delivery::Unknown, false),
        ("wrong_type", Delivery::Unknown, false),
        ("server", Delivery::Unknown, false),
        ("redirect", Delivery::Unknown, false),
    ]
    .into_iter()
    .enumerate()
    {
        let op = budget();
        let res = client
            .call(&op, name, Fields::new(), vec![upload(42)], None)
            .await
            .unwrap();
        let reply = Response::collect(vec![res.accept()]).unwrap();
        let t = op.finish(reply.status, reply.outcome, "").unwrap();
        assert_eq!(t.delivery_state, state, "{name}");
        assert_eq!(t.safe_to_retry, safe, "{name}");
        assert_eq!(count.load(Ordering::SeqCst), n + 1, "{name}");
    }
}

#[tokio::test]
async fn rejected_reply_for_a_failed_download_cannot_poison_its_replacement() {
    let mut cfg = Config::fixture();
    let writer = crate::spool::Store::new(&cfg)
        .open(Some(HOLD))
        .await
        .unwrap();
    let buffer = writer.buffer.clone();
    let writer = Arc::new(Mutex::new(Some(writer)));
    let server = Server::new(Router::new().fallback(move |r: Request| {
        let writer = writer.clone();
        async move {
            if r.uri().path() == "/botfixture/old" {
                // Fail the source before the early reply. All bytes are still
                // withheld, so no bytes from the failed spool are required.
                drop(writer.lock().take());
                return (StatusCode::BAD_REQUEST, r#"{"ok":false,"error_code":400}"#);
            }
            to_bytes(r.into_body(), 65536).await.unwrap();
            (StatusCode::OK, r#"{"ok":true}"#)
        }
    }))
    .await;
    cfg.bot_token = "fixture".into();
    cfg.telegram_url = server.url.clone();
    let client = Client::new(Arc::new(cfg)).unwrap();
    let op = budget();
    let mut first = upload(HOLD);
    first.file.data = buffer.clone();
    let (_release, hold) = oneshot::channel();
    let stale = client
        .call(&op, "old", Fields::new(), vec![first], Some(hold))
        .await
        .unwrap();
    assert!(buffer.failed());
    assert_eq!(stale.call.ack, Acknowledgement::Rejected);
    drop(stale);
    assert!(op.retry("media"));
    let replacement = client
        .call(&op, "new", Fields::new(), vec![upload(HOLD)], None)
        .await
        .unwrap();
    let reply = Response::collect(vec![replacement.accept()]).unwrap();
    let terminal = op.finish(reply.status, reply.outcome, "").unwrap();
    assert_eq!(terminal.attempt, 2);
    assert_eq!(terminal.delivery_state, Delivery::Confirmed);
    assert!(!terminal.safe_to_retry);
}

#[tokio::test]
async fn warm_shards_opens_idle_connections_and_skips_recently_used() {
    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    let server = Server::new(Router::new().fallback(move |r: Request| {
        let count = count.clone();
        async move {
            if r.uri().path() == "/botfixture/getMe" {
                count.fetch_add(1, Ordering::SeqCst);
                return (StatusCode::OK, r#"{"ok":true,"result":{"id":1}}"#).into_response();
            }
            StatusCode::NOT_FOUND.into_response()
        }
    }))
    .await;
    let mut cfg = Config::fixture();
    cfg.bot_token = "fixture".into();
    cfg.telegram_url = server.url.clone();
    cfg.uploads = 8;
    let client = Client::new(Arc::new(cfg)).unwrap();
    assert_eq!(client.pool.len(), POOL_SHARDS);
    assert_eq!(HOLD, 4096);
    let get_me = client.urls.as_ref().unwrap().get_me.clone();
    warm_shards(&client.pool, &get_me, client.started, true).await;
    assert_eq!(hits.load(Ordering::SeqCst), WARM_SHARDS);
    // Recently-warmed shards are skipped on idle sweeps.
    warm_shards(&client.pool, &get_me, client.started, false).await;
    assert_eq!(hits.load(Ordering::SeqCst), WARM_SHARDS);
}

#[tokio::test]
async fn premature_telegram_success_before_tail_commit_is_rejected_while_early_4xx_still_works() {
    let server = Server::new(Router::new().fallback(|r: Request| async move {
        // Respond immediately without reading the streamed multipart tail.
        match r.uri().path() {
            "/botfixture/early_ok" => {
                (StatusCode::OK, r#"{"ok":true,"result":{"message_id":99}}"#).into_response()
            }
            "/botfixture/early_reject" => (
                StatusCode::BAD_REQUEST,
                r#"{"ok":false,"error_code":400,"description":"Bad Request"}"#,
            )
                .into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }))
    .await;
    let mut cfg = Config::fixture();
    cfg.bot_token = "fixture".into();
    cfg.telegram_url = server.url.clone();
    let client = Client::new(Arc::new(cfg)).unwrap();

    // Early 200 ok:true while hold is still unreleased MUST fail closed and NEVER confirm.
    let op = budget();
    let (_tx, hold) = oneshot::channel();
    let err = client
        .call(
            &op,
            "early_ok",
            Fields::new(),
            vec![upload(HOLD + 64)],
            Some(hold),
        )
        .await
        .err()
        .expect("premature success must fail closed");
    assert_eq!(err.code, "telegram_network_error");
    let t = op.finish(err.status, "failed", err.code).unwrap();
    assert_eq!(t.delivery_state, Delivery::Uncommitted);
    assert!(t.safe_to_retry);

    // Early 400 rejection while hold is unreleased MUST still short-circuit as rejected.
    let op = budget();
    let (_tx, hold) = oneshot::channel();
    let call = client
        .call(
            &op,
            "early_reject",
            Fields::new(),
            vec![upload(HOLD + 64)],
            Some(hold),
        )
        .await
        .unwrap();
    let call = call.accept();
    assert_eq!(call.ack, Acknowledgement::Rejected);
    assert_eq!(call.status, 400);
    let reply = Response::collect(vec![call]).unwrap();
    let t = op.finish(reply.status, reply.outcome, "").unwrap();
    assert_eq!(t.delivery_state, Delivery::Rejected);
    assert!(t.safe_to_retry);
}

#[test]
fn pick_shard_pins_sequential_to_shard_zero_and_fans_out_bursts() {
    let mut cfg = Config::fixture();
    cfg.bot_token = "fixture".into();
    cfg.uploads = 8;
    let client = Client::new(Arc::new(cfg)).unwrap();
    assert_eq!(client.pool.len(), POOL_SHARDS);

    // Sequential picks always reuse shard 0 once prior call completes.
    for _ in 0..4 {
        let g = client.pick_shard();
        assert_eq!(g.index, 0);
    }

    // Concurrent picks fan out across all 8 idle shards.
    let mut guards = Vec::new();
    for expected in 0..POOL_SHARDS {
        let g = client.pick_shard();
        assert_eq!(g.index, expected);
        guards.push(g);
    }

    // Dropping shard 0 makes the next pick immediately prefer shard 0 again.
    guards.remove(0);
    let g_next = client.pick_shard();
    assert_eq!(g_next.index, 0);
    drop((guards, g_next));
    assert!(
        client
            .pool
            .iter()
            .all(|s| s.in_flight.load(Ordering::Acquire) == 0)
    );
}

#[tokio::test]
async fn pick_shard_cas_spreads_simultaneous_tasks_across_distinct_idle_shards() {
    let mut cfg = Config::fixture();
    cfg.bot_token = "fixture".into();
    cfg.uploads = POOL_SHARDS;
    let client = Arc::new(Client::new(Arc::new(cfg)).unwrap());
    let start = Arc::new(tokio::sync::Barrier::new(POOL_SHARDS));
    let hold = Arc::new(tokio::sync::Barrier::new(POOL_SHARDS));
    let mut tasks = Vec::new();
    for _ in 0..POOL_SHARDS {
        let c = client.clone();
        let s = start.clone();
        let h = hold.clone();
        tasks.push(tokio::spawn(async move {
            s.wait().await;
            let guard = c.pick_shard();
            let idx = guard.index;
            h.wait().await;
            drop(guard);
            idx
        }));
    }
    let mut picked = Vec::new();
    for t in tasks {
        picked.push(t.await.unwrap());
    }
    picked.sort_unstable();
    assert_eq!(picked, (0..POOL_SHARDS).collect::<Vec<_>>());
}
