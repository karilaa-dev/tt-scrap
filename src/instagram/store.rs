use super::{
    accounts::{self, Seed},
    credentials::{Backup, cookie_session},
    device::Device,
    session::State,
};
use crate::{Config, Error, Result, database};
use chrono::{DateTime, Utc};
use futures_util::TryStreamExt;
use parking_lot::Mutex;
use serde_json::Value;
use sqlx::{PgPool, Row, postgres::PgPoolOptions, types::Json};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio_util::task::TaskTracker;
use uuid::Uuid;

#[derive(Default, Clone)]
pub struct Stored {
    pub id: String,
    pub username: String,
    pub user_id: String,
    pub proxy: String,
    pub ip: String,
    pub auth: String,
    pub cookies: Option<Arc<Value>>,
    pub device: Option<Device>,
    pub backup: Option<Backup>,
    pub state: State,
    pub dead: bool,
    pub reason: String,
    pub cooldown: Option<DateTime<Utc>>,
}

impl Stored {
    fn stored_auth(&self) -> Option<&str> {
        self.cookies.is_none().then_some(self.auth.as_str())
    }
}

pub fn unavailable() -> Error {
    Error::new(
        "instagram_database_unavailable",
        "Instagram account database is unavailable",
        503,
    )
}
fn failed(_: sqlx::Error) -> Error {
    unavailable()
}
fn updated(result: sqlx::postgres::PgQueryResult) -> Result<()> {
    if result.rows_affected() != 1 {
        return Err(unavailable());
    }
    Ok(())
}
#[derive(Default, Clone, PartialEq, Eq)]
struct Health {
    reason: Option<String>,
    until: Option<DateTime<Utc>>,
}

pub struct Store {
    pub(super) db: PgPool,
    pub tasks: TaskTracker,
    pending: Mutex<HashMap<String, Health>>,
    flush_lock: tokio::sync::Mutex<()>,
    #[cfg(test)]
    pub(crate) fixture_attempts: Option<Mutex<Vec<(bool, bool)>>>,
}
impl Store {
    #[cfg(test)]
    pub(crate) async fn fixture() -> Arc<Self> {
        // No sockets, even if a test unexpectedly takes a persistence path.
        // Only the attempt journal is needed for loopback extraction tests.
        let db = PgPool::connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
        db.close().await;
        Arc::new(Self {
            fixture_attempts: Some(Mutex::default()),
            ..Self::new(db)
        })
    }

    fn new(db: PgPool) -> Self {
        Self {
            db,
            tasks: TaskTracker::new(),
            pending: Mutex::default(),
            flush_lock: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            fixture_attempts: None,
        }
    }

    pub async fn open(cfg: &Config, seeds: &[Seed]) -> Result<Arc<Self>> {
        let db = PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(database::options(cfg, 5000).map_err(|_| unavailable())?)
            .await
            .map_err(failed)?;
        let mut tx = db.begin().await.map_err(failed)?;
        sqlx::raw_sql(include_str!("schema.sql"))
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        // The database assigns ordinals in input order. Existing sessions
        // remain authoritative when a manifest is mounted on every restart.
        for chunk in seeds.chunks(256) {
            let mut query = sqlx::QueryBuilder::new(
                "INSERT INTO scrap_instagram_accounts
                    (id, android_authorization, proxy_url, device, session_state) ",
            );
            query.push_values(chunk, |mut values, seed| {
                values
                    .push_bind(&seed.id)
                    .push_bind(&seed.authorization)
                    .push_bind(seed.proxy_url.as_deref().unwrap_or(""))
                    .push_bind(seed.device.as_ref().map(Json))
                    .push_bind(seed.session_state.as_ref().map(Json));
            });
            query.push(" ON CONFLICT DO NOTHING");
            query.build().execute(&mut *tx).await.map_err(failed)?;
        }
        tx.commit().await.map_err(failed)?;
        Ok(Arc::new(Self::new(db)))
    }
    pub async fn close(&self) -> Result<()> {
        self.tasks.close();
        self.tasks.wait().await;
        let result = self.flush().await;
        self.db.close().await;
        result
    }
    pub async fn load(&self) -> Result<Vec<Stored>> {
        let mut rows = sqlx::query(
            "SELECT id, COALESCE(android_authorization, '') AS auth, proxy_url,
                    COALESCE(username, '') AS username, COALESCE(user_id, '') AS user_id,
                    egress_ip, dead, device, cookies, login_credentials,
                    COALESCE(dead_reason, '') AS reason, cooldown_until, session_state
             FROM scrap_instagram_accounts ORDER BY ordinal",
        )
        .fetch(&self.db);
        let mut accounts = Vec::new();
        while let Some(row) = rows.try_next().await.map_err(failed)? {
            let mut a = Stored {
                id: row.try_get("id").map_err(failed)?,
                username: row.try_get("username").map_err(failed)?,
                user_id: row.try_get("user_id").map_err(failed)?,
                proxy: row.try_get("proxy_url").map_err(failed)?,
                ip: row.try_get("egress_ip").map_err(failed)?,
                auth: row.try_get("auth").map_err(failed)?,
                cookies: row
                    .try_get::<Option<Value>, _>("cookies")
                    .map_err(failed)?
                    .map(Arc::new),
                device: row
                    .try_get::<Option<Json<Device>>, _>("device")
                    .map_err(failed)?
                    .map(|d| d.0),
                backup: row
                    .try_get::<Option<Json<Backup>>, _>("login_credentials")
                    .map_err(failed)?
                    .map(|d| d.0),
                state: row
                    .try_get::<Option<Json<State>>, _>("session_state")
                    .map_err(failed)?
                    .map(|d| d.0)
                    .unwrap_or_default(),
                dead: row.try_get("dead").map_err(failed)?,
                reason: row.try_get("reason").map_err(failed)?,
                cooldown: row.try_get("cooldown_until").map_err(failed)?,
            };
            if !accounts::valid_id(&a.id)
                || a.cookies.is_some() && !a.auth.is_empty()
                || a.device.as_ref().is_some_and(|d| !d.valid())
                || !a.state.validate()
                || a.backup.as_ref().is_some_and(|b| {
                    b.username.is_empty() || b.password.is_empty() || b.user_id != a.user_id
                })
            {
                return Err(unavailable());
            }
            if let Some(raw) = &a.cookies {
                match cookie_session(raw, false) {
                    Ok((auth, id)) if id == a.user_id => a.auth = auth,
                    _ => {
                        a.auth.clear();
                        if a.backup.is_none() && !a.dead {
                            a.dead = true;
                            a.reason = "session_expired".into();
                            self.record(&a.id, Some(&a.reason), None);
                        }
                    }
                }
            } else if !accounts::valid_authorization(&a.auth) {
                return Err(unavailable());
            }
            accounts.push(a);
        }
        drop(rows);
        self.flush().await?;
        Ok(accounts)
    }
    pub async fn insert(&self, a: &Stored) -> Result<bool> {
        let result = sqlx::query(
            "INSERT INTO scrap_instagram_accounts
                (id, username, user_id, android_authorization, proxy_url, egress_ip,
                 device, cookies, login_credentials, session_state)
             VALUES ($1, lower($2), $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT DO NOTHING",
        )
        .bind(&a.id)
        .bind(&a.username)
        .bind(&a.user_id)
        .bind(a.stored_auth())
        .bind(&a.proxy)
        .bind(&a.ip)
        .bind(a.device.as_ref().map(Json))
        .bind(a.cookies.as_deref())
        .bind(a.backup.as_ref().map(Json))
        .bind(Json(&a.state))
        .execute(&self.db)
        .await
        .map_err(failed)?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn set_backup(&self, id: &str, backup: &Backup) -> Result<()> {
        let result = sqlx::query(
            "UPDATE scrap_instagram_accounts SET login_credentials = $2
             WHERE id = $1 AND user_id = $3",
        )
        .bind(id)
        .bind(Json(backup))
        .bind(&backup.user_id)
        .execute(&self.db)
        .await
        .map_err(failed)?;
        updated(result)
    }

    pub async fn replace(&self, a: &Stored, revive: bool) -> Result<()> {
        let result = sqlx::query(
            "UPDATE scrap_instagram_accounts SET
                android_authorization = $3, cookies = $4, device = $5,
                login_credentials = COALESCE($6::jsonb, login_credentials),
                session_state = $7, dead = false, dead_reason = NULL, dead_at = NULL
             WHERE id = $1 AND user_id = $2 AND ($8 OR NOT dead)",
        )
        .bind(&a.id)
        .bind(&a.user_id)
        .bind(a.stored_auth())
        .bind(a.cookies.as_deref())
        .bind(a.device.as_ref().map(Json))
        .bind(a.backup.as_ref().map(Json))
        .bind(Json(&a.state))
        .bind(revive)
        .execute(&self.db)
        .await
        .map_err(failed)?;
        updated(result)
    }
    // Compare the session in the UPDATE itself. A response from an old login
    // cannot overwrite the new jar, including cookie-backed sessions.
    pub async fn checkpoint(&self, a: &Stored) -> Result<()> {
        sqlx::query(
            "UPDATE scrap_instagram_accounts SET session_state=$2 WHERE id=$1
          AND android_authorization IS NOT DISTINCT FROM $3 AND cookies IS NOT DISTINCT FROM $4",
        )
        .bind(&a.id)
        .bind(Json(&a.state))
        .bind(a.stored_auth())
        .bind(a.cookies.as_deref())
        .execute(&self.db)
        .await
        .map_err(failed)?;
        Ok(())
    }
    pub fn dirty(&self) -> bool {
        !self.pending.lock().is_empty()
    }
    pub fn record(&self, id: &str, reason: Option<&str>, until: Option<DateTime<Utc>>) {
        let mut pending = self.pending.lock();
        let p = pending.entry(id.to_owned()).or_default();
        if let Some(reason) = reason {
            p.reason = Some(reason.to_owned());
        }
        p.until = p.until.max(until);
    }
    pub async fn flush(&self) -> Result<()> {
        if !self.dirty() {
            return Ok(());
        }
        let _guard = self.flush_lock.lock().await;
        // A second restriction may arrive during a write. Remove only the
        // exact state committed, leaving any stricter deadline queued.
        loop {
            let entry = self
                .pending
                .lock()
                .iter()
                .next()
                .map(|(id, p)| (id.clone(), p.clone()));
            let Some((id, p)) = entry else {
                return Ok(());
            };
            let result = sqlx::query(
                "UPDATE scrap_instagram_accounts SET
                     dead = dead OR $2::text IS NOT NULL, dead_reason = COALESCE($2, dead_reason),
                     dead_at = CASE WHEN $2 IS NULL THEN dead_at
                                    ELSE COALESCE(dead_at, clock_timestamp()) END,
                     cooldown_until = GREATEST(cooldown_until, $3::timestamptz)
                 WHERE id = $1",
            )
            .bind(&id)
            .bind(&p.reason)
            .bind(p.until)
            .execute(&self.db)
            .await
            .map_err(failed)?;
            updated(result)?;
            let mut pending = self.pending.lock();
            if pending.get(&id) == Some(&p) {
                pending.remove(&id);
            }
        }
    }
    pub async fn attempt<T>(
        self: &Arc<Self>,
        source: &str,
        legacy: bool,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        #[cfg(test)]
        if let Some(attempts) = &self.fixture_attempts {
            let result = work.await;
            attempts.lock().push((legacy, result.is_ok()));
            return result;
        }
        // Dropping a SQLx query does not guarantee PostgreSQL canceled it.
        // Finish the INSERT before creating the cancellation guard so that
        // its UPDATE cannot run ahead of a still-uncommitted INSERT.
        let store = self.clone();
        let source = source.to_owned();
        let guard = self
            .tasks
            .spawn(async move {
                let id = Uuid::new_v4();
                sqlx::query(
                    "INSERT INTO scrap_instagram_attempts (id, source_id, legacy_used)
                     VALUES ($1, $2, $3)",
                )
                .bind(id)
                .bind(source)
                .bind(legacy)
                .execute(&store.db)
                .await
                .map_err(failed)?;
                Ok::<_, Error>(Attempt {
                    pending: Some(id),
                    _active: store.tasks.token(),
                    store,
                })
            })
            .await
            .map_err(|_| unavailable())??;
        let result = work.await;
        let code = result.as_ref().err().map(|e| e.code);
        guard.finish(code).await.map_err(|_| unavailable())??;
        result
    }
}

struct Attempt {
    _active: tokio_util::task::task_tracker::TaskTrackerToken,
    store: Arc<Store>,
    pending: Option<Uuid>,
}
impl Attempt {
    fn finish(mut self, code: Option<&'static str>) -> tokio::task::JoinHandle<Result<()>> {
        let id = self.pending.take().expect("attempt is consumed once");
        self.submit(id, code)
    }

    fn submit(&self, id: Uuid, code: Option<&'static str>) -> tokio::task::JoinHandle<Result<()>> {
        let db = self.store.db.clone();
        self.store.tasks.spawn(async move {
            let result = sqlx::query(
                "UPDATE scrap_instagram_attempts SET
                     succeeded = $2, error_code = $3, finished_at = clock_timestamp()
                 WHERE id = $1",
            )
            .bind(id)
            .bind(code.is_none())
            .bind(code)
            .execute(&db)
            .await
            .map_err(failed)?;
            updated(result)
        })
    }
}
impl Drop for Attempt {
    fn drop(&mut self) {
        if let Some(id) = self.pending.take() {
            drop(self.submit(id, Some("request_canceled")));
        }
    }
}
#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
