//! Exercise the actual executable from an empty directory. A complete
//! synthetic pool ensures startup has no reason to contact a real upstream.
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    process::Command,
    time::{sleep, timeout},
};
use tt_scrap::{net, tiktok::session::Session};
use uuid::Uuid;

fn command(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tt-scrap"));
    cmd.current_dir(dir).env_clear().kill_on_drop(true);
    cmd
}

#[tokio::test]
async fn missing_secrets_and_bad_healthcheck_port_fail_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let result = command(tmp.path()).output().await.unwrap();
    assert_eq!(result.status.code(), Some(1));
    let error: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(error["error"], "invalid configuration: TT_SCRAP_API_KEY");
    for port in ["0", "65536", "-1", "arbitrary"] {
        let r = command(tmp.path())
            .arg("healthcheck")
            .env("PORT", port)
            .output()
            .await
            .unwrap();
        assert_eq!(r.status.code(), Some(1));
        assert_eq!(r.stderr, b"service is not ready\n");
        assert!(r.stdout.is_empty());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn restart_retains_prepared_pool_and_releases_ownership() {
    let Ok(db_url) = std::env::var("TIKTOK_APP_TEST_DB_URL") else {
        return;
    };
    if db_url.is_empty() {
        return;
    }
    let db = sqlx::PgPool::connect(&db_url).await.unwrap();
    let schema = format!("scrap_cli_{}", Uuid::new_v4().simple());
    let mut tx = db.begin().await.unwrap();
    sqlx::raw_sql(&format!(
        "CREATE SCHEMA {schema}; SET LOCAL search_path={schema}; {}",
        include_str!("../src/identity/schema.sql")
    ))
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO scrap_proxies(server_key) VALUES ('direct')")
        .execute(&mut *tx)
        .await
        .unwrap();
    for ordinal in 0..10_i16 {
        let mut session = Session::fresh();
        session.identity.kind = "registered".into();
        session.identity.device_id = format!("1234567890{ordinal}");
        session.identity.install_id = format!("2234567890{ordinal}");
        session.identity.registered_at = Some(chrono::Utc::now());
        assert!(session.valid());
        sqlx::query("INSERT INTO scrap_identities(id,proxy_id,ordinal,session) VALUES($1,1,$2,$3)")
            .bind(Uuid::new_v4())
            .bind(ordinal)
            .bind(sqlx::types::Json(session))
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join(".env"),
        "host=127.0.0.1\nport=0\nINSTAGRAM_METHOD=legacy\n",
    )
    .unwrap();
    let client = net::client("", 1).unwrap();
    for _ in 0..2 {
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let port = addr.port().to_string();
        let start = || {
            let mut c = command(tmp.path());
            c.env("PORT", &port)
                .env("DB_URL", &db_url)
                .env("DB_SCHEMA", &schema)
                .env("TT_SCRAP_API_KEY", "test-key-never-log")
                .env("RAPIDAPI_KEY", "test-rapid-never-log")
                .env("TEMP_DIR", tmp.path().join("media"))
                .env("LOG_LEVEL", "DEBUG");
            c
        };
        let mut server = start()
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        timeout(Duration::from_secs(10), async {
            loop {
                assert!(
                    server.try_wait().unwrap().is_none(),
                    "service failed to start"
                );
                if client
                    .get(format!("http://{addr}/health/live"))
                    .send()
                    .await
                    .is_ok()
                {
                    return;
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        let health = command(tmp.path())
            .arg("healthcheck")
            .env("PORT", &port)
            .output()
            .await
            .unwrap();
        assert!(health.status.success());
        let removed = client
            .post(format!("http://{addr}/v1/tiktok/identities/preparations"))
            .bearer_auth("test-key-never-log")
            .send()
            .await
            .unwrap();
        assert_eq!(removed.status(), 404);
        let resolved = client
            .post(format!("http://{addr}/v1/tiktok/resolutions"))
            .bearer_auth("test-key-never-log")
            .json(&serde_json::json!({"url":"https://www.tiktok.com/@x/video/1234567890123456789"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resolved.status(), 200);
        let duplicate = start().output().await.unwrap();
        assert_eq!(duplicate.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&duplicate.stdout).contains("another process owns"));
        let response = client
            .get(format!("http://{addr}/v1/assets/test-asset-never-log"))
            .bearer_auth("test-key-never-log")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
        assert!(
            Command::new("kill")
                .arg("-TERM")
                .arg(server.id().unwrap().to_string())
                .status()
                .await
                .unwrap()
                .success()
        );
        let output = timeout(Duration::from_secs(12), server.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(output.status.success());
        let logs = String::from_utf8(output.stdout).unwrap();
        assert!(logs.contains("service stopping"));
        assert!(logs.contains("/v1/assets/{token}"));
        assert!(!logs.contains("never-log"));
        assert!(!logs.contains(&db_url));
        assert!(output.stderr.is_empty());
    }
    let count: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {schema}.scrap_identities"))
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(count, 10);
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&db)
        .await
        .unwrap();
    db.close().await;
}
