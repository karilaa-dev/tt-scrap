use super::*;
use crate::{database, net};
use futures_util::TryStreamExt;
use sqlx::{Connection, PgConnection, Row, postgres::PgConnectOptions, types::Json};

#[derive(Serialize)]
pub(super) struct Checkpoint {
    pub id: Uuid,
    pub proxy_id: i64,
    pub ordinal: i16,
    pub session: Session,
    pub assignments: i64,
    pub health: Health,
    pub finished: DateTime<Utc>,
}

#[derive(Serialize)]
struct ProxyCheckpoint {
    id: i64,
    health: Health,
    #[serde(skip)]
    index: usize,
    #[serde(skip)]
    version: u64,
}

struct Batch {
    checkpoints: Vec<Arc<Checkpoint>>,
    health: Vec<ProxyCheckpoint>,
}

impl Batch {
    fn collect(shared: &Shared) -> Self {
        let s = shared.schedule.lock();
        Self {
            checkpoints: s.dirty.values().cloned().collect(),
            health: s
                .proxies
                .iter()
                .enumerate()
                .filter(|(_, p)| p.version > p.saved)
                .map(|(index, p)| ProxyCheckpoint {
                    id: shared.proxies[index].id,
                    index,
                    version: p.version,
                    health: p.health.clone(),
                })
                .collect(),
        }
    }
    fn empty(&self) -> bool {
        self.checkpoints.is_empty() && self.health.is_empty()
    }
    async fn save(
        &self,
        db: &mut PgConnection,
        shared: &Shared,
    ) -> std::result::Result<(), Failure> {
        let mut tx = db.begin().await?;
        for part in self.checkpoints.chunks(128) {
            let result = sqlx::query(include_str!("save.sql"))
                .bind(Json(part))
                .execute(&mut *tx)
                .await?;
            if result.rows_affected() != part.len() as u64 {
                return Err(Failure::Conflict);
            }
        }
        for part in self.health.chunks(128) {
            let result = sqlx::query(
                "UPDATE scrap_proxies AS p SET health = h.health, updated_at = clock_timestamp()
                 FROM jsonb_to_recordset($1::jsonb) AS h(id BIGINT, health JSONB)
                 WHERE p.id = h.id",
            )
            .bind(Json(part))
            .execute(&mut *tx)
            .await?;
            if result.rows_affected() != part.len() as u64 {
                return Err(Failure::Conflict);
            }
        }
        tx.commit().await?;
        let mut s = shared.schedule.lock();
        for saved in &self.checkpoints {
            if s.dirty
                .get(&saved.id)
                .is_some_and(|pending| Arc::ptr_eq(pending, saved))
            {
                s.dirty.remove(&saved.id);
            }
        }
        for p in &self.health {
            s.proxies[p.index].saved = p.version;
        }
        Ok(())
    }
}

pub(super) struct Store {
    db: Option<PgConnection>,
    options: PgConnectOptions,
    key: String,
    token: Uuid,
    owner: Backend,
}

type Backend = (i32, DateTime<Utc>);

#[derive(PartialEq, Eq)]
enum Failure {
    Conflict,
    Disconnected,
    Unwritable,
    Retry,
}

impl From<sqlx::Error> for Failure {
    fn from(e: sqlx::Error) -> Self {
        match e {
            sqlx::Error::Database(db) => {
                match db.code().as_deref().and_then(|code| code.get(..2)) {
                    Some("23") => Self::Conflict,
                    Some("42" | "3F") => Self::Unwritable,
                    Some("08" | "57") if db.code().as_deref() != Some("57014") => {
                        Self::Disconnected
                    }
                    _ => Self::Retry,
                }
            }
            sqlx::Error::RowNotFound => Self::Conflict,
            _ => Self::Disconnected,
        }
    }
}

async fn claim(
    db: &mut PgConnection,
    key: &str,
) -> std::result::Result<Option<Backend>, sqlx::Error> {
    let (owned, pid, started): (bool, i32, DateTime<Utc>) = sqlx::query_as(
        "SELECT pg_try_advisory_lock(hashtextextended($1,0)),pg_backend_pid(),
         (SELECT backend_start FROM pg_stat_activity WHERE pid=pg_backend_pid())",
    )
    .bind(key)
    .fetch_one(db)
    .await?;
    Ok(owned.then_some((pid, started)))
}

impl Store {
    pub(super) async fn open(
        cfg: &Config,
    ) -> std::result::Result<(Self, Schedule, Vec<Proxy>), &'static str> {
        let addresses = net::proxies(cfg)?;
        let options = database::options(cfg, 10000)?;
        let mut db = PgConnection::connect_with(&options)
            .await
            .map_err(|_| "identity database connection failed")?;
        let key = format!("{}.scrap_app.ram_pool", cfg.schema);
        let owner = claim(&mut db, &key)
            .await
            .map_err(|_| "identity ownership check failed")?
            .ok_or("another process owns this identity pool")?;
        let err = "identity schema migration failed";
        let mut tx = db.begin().await.map_err(|_| err)?;
        sqlx::raw_sql(include_str!("schema.sql"))
            .execute(&mut *tx)
            .await
            .map_err(|_| err)?;
        for chunk in addresses.chunks(256) {
            let mut query =
                sqlx::QueryBuilder::new("INSERT INTO scrap_proxies(server_key, proxy_url) ");
            query.push_values(chunk, |mut values, (key, address)| {
                values
                    .push_bind(key)
                    .push_bind((!address.is_empty()).then_some(address));
            });
            query.push(
                " ON CONFLICT(server_key) DO UPDATE SET
                  proxy_url = EXCLUDED.proxy_url, updated_at = clock_timestamp()",
            );
            query
                .build()
                .execute(&mut *tx)
                .await
                .map_err(|_| "proxy synchronization failed")?;
        }
        let rows =
            sqlx::query("SELECT id,server_key,proxy_url,health FROM scrap_proxies ORDER BY id")
                .fetch_all(&mut *tx)
                .await
                .map_err(|_| err)?;
        if rows.is_empty() {
            return Err("no proxy servers configured; set PROXY_FILE or PROXY_INCLUDE_HOST");
        }
        let mut proxies = Vec::with_capacity(rows.len());
        let mut states = Vec::with_capacity(rows.len());
        let mut indexes = HashMap::new();
        for row in rows {
            let id = row.try_get("id").map_err(|_| err)?;
            let address = row
                .try_get::<Option<String>, _>("proxy_url")
                .map_err(|_| err)?
                .unwrap_or_default();
            let (key, address) = net::endpoint(&address)?;
            if key != row.try_get::<&str, _>("server_key").map_err(|_| err)? {
                return Err("stored proxy does not match its permanent server key");
            }
            let Json(health) = row
                .try_get("health")
                .map_err(|_| "stored proxy health is invalid")?;
            let http = net::Transport::open_media_single(&address, cfg.connections)
                .map_err(|_| "invalid proxy settings")?;
            let media = net::Transport::open_media(&address, cfg.connections)
                .map_err(|_| "invalid proxy settings")?;
            indexes.insert(id, proxies.len());
            proxies.push(Proxy {
                id,
                address,
                http,
                media,
            });
            states.push(ProxyState {
                health,
                version: 0,
                saved: 0,
                next_registration: Instant::now(),
            });
        }
        let err = "stored identity has an invalid proxy slot";
        let mut slots = std::iter::repeat_with(|| None)
            .take(proxies.len() * SLOTS)
            .collect::<Vec<_>>();
        // Decode one row at a time. Keeping the full JSONB result set here
        // would duplicate the entire saved session pool during startup.
        let mut rows = sqlx::query(
            "SELECT id, proxy_id, ordinal, session, assignment_count, health FROM scrap_identities",
        )
        .fetch(&mut *tx);
        while let Some(row) = rows.try_next().await.map_err(|_| err)? {
            let proxy = *indexes
                .get(&row.try_get::<i64, _>("proxy_id").map_err(|_| err)?)
                .ok_or(err)?;
            let ordinal: i16 = row.try_get("ordinal").map_err(|_| err)?;
            if !(0..SLOTS as i16).contains(&ordinal) {
                return Err(err);
            }
            let index = proxy * SLOTS + ordinal as usize;
            if slots[index].is_some() {
                return Err(err);
            }
            let Json(session): Json<Session> = row
                .try_get("session")
                .map_err(|_| "stored identity session is invalid")?;
            if !session.valid() {
                return Err("stored identity session failed validation");
            }
            let Json(health) = row
                .try_get("health")
                .map_err(|_| "stored identity health is invalid")?;
            slots[index] = Some((
                row.try_get("id").map_err(|_| err)?,
                session,
                row.try_get("assignment_count").map_err(|_| err)?,
                health,
            ));
        }
        drop(rows);
        let direct = cfg
            .data_only
            .then(|| net::Transport::open_media("", cfg.connections))
            .transpose()
            .map_err(|_| "cannot create media client")?;
        let slots = slots
            .into_iter()
            .enumerate()
            .map(|(i, row)| {
                let proxy = i / SLOTS;
                let (id, session, assignments, health) =
                    row.unwrap_or_else(|| (Uuid::new_v4(), Session::fresh(), 0, Health::default()));
                let registered = session.registered();
                let app = Arc::new(App::new(
                    session,
                    proxies[proxy].http.clone(),
                    Some(
                        direct
                            .clone()
                            .unwrap_or_else(|| proxies[proxy].media.clone()),
                    ),
                ));
                Slot {
                    id,
                    proxy,
                    ordinal: (i % SLOTS) as i16,
                    app,
                    assignments,
                    health,
                    registered,
                    selected: 0,
                    busy: false,
                    waiting: 0,
                }
            })
            .collect::<Vec<_>>();
        let token = sqlx::query_scalar(
            "INSERT INTO scrap_ownership(singleton,token) VALUES(true,gen_random_uuid())
            ON CONFLICT(singleton) DO UPDATE SET token=EXCLUDED.token RETURNING token",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| "identity ownership update failed")?;
        tx.commit()
            .await
            .map_err(|_| "identity database commit failed")?;
        let schedule = Schedule {
            by_id: slots.iter().enumerate().map(|(i, e)| (e.id, i)).collect(),
            slots,
            proxies: states,
            queued: 0,
            sequence: 0,
            connected: true,
            writable: true,
            dirty: HashMap::new(),
            preparation: Preparation::idle(proxies.len()),
        };
        Ok((
            Self {
                db: Some(db),
                key,
                options,
                token,
                owner,
            },
            schedule,
            proxies,
        ))
    }

    async fn reconnect(&mut self) -> std::result::Result<(), Failure> {
        let mut db = PgConnection::connect_with(&self.options).await?;
        let mut owner = claim(&mut db, &self.key).await?;
        if owner.is_none() {
            // A severed socket can leave *our* PostgreSQL backend holding the
            // lock. Match both PID and start time before retiring that backend.
            let old: Option<bool> = sqlx::query_scalar(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
                WHERE pid=$1 AND backend_start=$2 AND pid<>pg_backend_pid()",
            )
            .bind(self.owner.0)
            .bind(self.owner.1)
            .fetch_optional(&mut db)
            .await?;
            if old.is_some() {
                return Err(Failure::Disconnected);
            }
            owner = claim(&mut db, &self.key).await?;
        }
        let owner = owner.ok_or(Failure::Conflict)?;
        let token: Uuid = sqlx::query_scalar("SELECT token FROM scrap_ownership WHERE singleton")
            .fetch_one(&mut db)
            .await?;
        if token != self.token {
            return Err(Failure::Conflict);
        }
        self.owner = owner;
        self.db = Some(db);
        Ok(())
    }

    async fn sync(&mut self, shared: &Shared) -> std::result::Result<(), Failure> {
        if self.db.is_none() {
            self.reconnect().await?;
        }
        let db = self.db.as_mut().ok_or(Failure::Disconnected)?;
        let batch = Batch::collect(shared);
        if batch.empty() {
            db.ping().await?;
        } else {
            batch.save(db, shared).await?;
        }
        Ok(())
    }

    pub(super) async fn run(mut self, shared: Arc<Shared>) -> bool {
        let mut delay = 0;
        loop {
            if !shared.save_stop.is_cancelled() {
                if delay == 0 {
                    tokio::select! {
                        _ = shared.save_stop.cancelled() => {},
                        _ = shared.persist.notified() => {},
                        _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    }
                } else {
                    tokio::select! {
                        _ = shared.save_stop.cancelled() => {},
                        _ = tokio::time::sleep(Duration::from_secs(delay)) => {}
                    }
                }
            }
            if shared.save_stop.is_cancelled() && Batch::collect(&shared).empty() {
                if let Some(db) = self.db.take() {
                    let _ = db.close().await;
                }
                return true;
            }
            match timeout(Duration::from_secs(15), self.sync(&shared))
                .await
                .unwrap_or(Err(Failure::Disconnected))
            {
                Ok(()) => {
                    if delay != 0 {
                        tracing::info!("identity database restored");
                    }
                    delay = 0;
                    let mut s = shared.schedule.lock();
                    s.connected = true;
                    s.writable = true;
                }
                Err(Failure::Conflict) => {
                    tracing::error!("identity schema ownership lost");
                    shared.stopping.cancel();
                    shared.lost.cancel();
                    shared.changed.notify_waiters();
                    return false;
                }
                Err(e) => {
                    delay = (delay * 2).clamp(1, 30);
                    if e == Failure::Disconnected {
                        shared.schedule.lock().connected = false;
                        self.db.take();
                    }
                    if e == Failure::Unwritable {
                        shared.schedule.lock().writable = false;
                    }
                    shared.changed.notify_waiters();
                    tracing::warn!(retry_seconds = delay, "identity database save failed");
                    if shared.save_stop.is_cancelled() {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        }
    }
}
