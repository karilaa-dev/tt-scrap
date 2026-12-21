use super::{
    client::Private,
    credentials::{Credentials, cookie_session},
    health::Refresh,
    login,
    pool::{Account, Pool},
    response::login_error,
    store::{self, Stored},
};
use crate::{Error, Result, net};
use chrono::Utc;
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    sync::Arc,
    time::Duration,
};
use tokio::sync::OwnedMutexGuard;
use uuid::Uuid;

#[derive(Default, Serialize)]
pub struct ImportResult {
    row: usize,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub account_id: String,
    pub status: &'static str,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub error_code: &'static str,
}

enum BatchState {
    Running,
    RateLimited,
    VerificationRequired,
}

impl BatchState {
    fn after_failure(code: &str) -> Self {
        match code {
            "upstream_rate_limited" => Self::RateLimited,
            "challenge_required" | "feedback_required" | "account_restricted" => {
                Self::VerificationRequired
            }
            _ => Self::Running,
        }
    }

    fn skip_code(&self) -> Option<&'static str> {
        match self {
            Self::Running => None,
            Self::RateLimited => Some("batch_rate_limited"),
            Self::VerificationRequired => Some("batch_verification_required"),
        }
    }
}

struct Batch {
    gate: Arc<OwnedMutexGuard<()>>,
    usernames: HashMap<String, String>,
    ids: HashMap<String, String>,
    unavailable: HashSet<String>,
    assigned: HashMap<String, usize>,
}

impl Batch {
    fn remember(&mut self, a: &Stored) {
        if !a.user_id.is_empty() {
            self.ids.insert(a.user_id.clone(), a.id.clone());
        }
        if !a.username.is_empty() {
            self.usernames
                .insert(a.username.to_lowercase(), a.id.clone());
        }
        if !a.dead {
            *self.assigned.entry(a.proxy.clone()).or_default() += 1;
        }
    }
    async fn probe(&mut self, pool: &Pool) -> Result<(String, String)> {
        let mut candidates = pool
            .routes
            .iter()
            .filter(|proxy| !self.unavailable.contains(*proxy))
            .collect::<Vec<_>>();
        candidates.sort_by_key(|proxy| self.assigned.get(*proxy).copied().unwrap_or(0));
        for proxy in candidates {
            let ip = async {
                let client = net::client(proxy, pool.cfg.connections).ok()?;
                let res = client
                    .get(&pool.endpoints.probe)
                    .timeout(Duration::from_secs(10))
                    .send()
                    .await
                    .ok()?;
                if res.status() != 200 {
                    return None;
                }
                let data = net::read_limited(res, 1024).await.ok()?;
                let record: Value = serde_json::from_slice(&data).ok()?;
                record["ip"].as_str()?.parse::<IpAddr>().ok()
            }
            .await;
            if let Some(ip) = ip {
                return Ok((proxy.clone(), ip.to_string()));
            }
            self.unavailable.insert(proxy.clone());
        }
        Err(login_error("proxy_check_failed"))
    }
}

impl Pool {
    pub async fn import(
        self: &Arc<Self>,
        credentials: Vec<Credentials>,
    ) -> Result<Vec<ImportResult>> {
        let gate = self.importing.clone().try_lock_owned().map_err(|_| {
            Error::new(
                "import_busy",
                "An Instagram account import is already running",
                409,
            )
        })?;
        let mut batch = Batch {
            gate: Arc::new(gate),
            usernames: HashMap::new(),
            ids: HashMap::new(),
            assigned: HashMap::new(),
            unavailable: HashSet::new(),
        };
        for row in self.store.load().await? {
            batch.remember(&row);
            self.add(row)?;
        }
        let mut results = Vec::with_capacity(credentials.len());
        let mut state = BatchState::Running;
        for (i, c) in credentials.into_iter().enumerate() {
            let mut row = ImportResult {
                row: i + 1,
                ..Default::default()
            };
            if let Some(skipped) = state.skip_code() {
                row.status = "skipped";
                row.error_code = skipped;
            } else {
                match self.import_one(&mut batch, c, &mut row.account_id).await {
                    Ok(status) => row.status = status,
                    Err(e) if e.code == "instagram_database_unavailable" => return Err(e),
                    Err(e) => {
                        row.status = "failed";
                        row.error_code = e.code;
                        state = BatchState::after_failure(e.code);
                    }
                }
            }
            results.push(row);
        }
        Ok(results)
    }

    async fn import_one(
        self: &Arc<Self>,
        batch: &mut Batch,
        mut c: Credentials,
        result_id: &mut String,
    ) -> Result<&'static str> {
        let username = c.username.to_lowercase();
        let existing = if let Some(cookies) = &c.cookies {
            let (_, id) = cookie_session(cookies, true)?;
            batch.ids.get(&id)
        } else {
            batch.usernames.get(&username)
        };
        if let Some(id) = existing {
            result_id.clone_from(id);
            let account = self.find(id).ok_or_else(store::unavailable)?;
            let dead = account.live.lock().row.dead;
            let status = self.update(batch, account.clone(), c).await?;
            let live = account.live.lock();
            if dead && !live.row.dead {
                *batch.assigned.entry(live.row.proxy.clone()).or_default() += 1;
            }
            return Ok(status);
        }
        let (proxy, ip) = batch.probe(self).await?;
        let client = login::private_client(&proxy, self.cfg.connections, Duration::from_secs(30))?;
        let verified =
            login::authenticate(Private::fresh(&client), &self.endpoints, &c, None).await?;
        if let Some(id) = batch.ids.get(&verified.user_id) {
            result_id.clone_from(id);
            let a = self.find(id).ok_or_else(store::unavailable)?;
            c.cookies = None;
            batch.usernames.insert(username, id.clone());
            return self.update(batch, a, c).await;
        }
        let row = Stored {
            id: Uuid::new_v4().to_string(),
            username: verified.username,
            backup: c.backup(&verified.user_id),
            user_id: verified.user_id,
            device: Some(verified.device),
            auth: verified.auth,
            state: verified.state,
            proxy,
            ip,
            cookies: if verified.cookies {
                c.cookies.map(Arc::new)
            } else {
                None
            },
            ..Default::default()
        };
        let pool = self.clone();
        let gate = batch.gate.clone();
        let account = self
            .store
            .tasks
            .spawn(async move {
                let _gate = gate;
                if !pool.store.insert(&row).await? {
                    return Ok(None);
                }
                pool.add(row).map(Some)
            })
            .await
            .map_err(|_| store::unavailable())??;
        let Some(account) = account else {
            return Ok("duplicate");
        };
        result_id.clone_from(&account.id);
        if !username.is_empty() {
            batch.usernames.insert(username, account.id.clone());
        }
        batch.remember(&account.live.lock().row);
        Ok("imported")
    }

    async fn update(
        self: &Arc<Self>,
        batch: &Batch,
        a: Arc<Account>,
        c: Credentials,
    ) -> Result<&'static str> {
        let paused = self.pause(a.clone()).await?;
        let mut refresh = a.refresh.clone().lock_owned().await;
        let mut row = a.live.lock().row.clone();
        let backup = c.backup(&row.user_id);
        let backup_changed = backup.is_some() && backup != row.backup;
        let session_changed = c.cookies.as_ref().is_some_and(|raw| {
            row.dead
                || row.cookies.as_deref() != Some(raw)
                || !cookie_session(raw, false).is_ok_and(|(auth, _)| auth == row.auth)
        });
        if !session_changed && !backup_changed {
            return Ok("duplicate");
        }
        if let Some(backup) = backup {
            row.backup = Some(backup);
        }
        if session_changed {
            if row.cooldown.is_some_and(|until| until > Utc::now()) {
                return Err(login_error("upstream_rate_limited"));
            }
            let candidate = login::authenticate(
                Private::saved(&a, &self.store),
                &self.endpoints,
                &c,
                row.device.as_ref(),
            )
            .await;
            let verified = match candidate {
                Ok(v) => v,
                Err(e) => {
                    if let Some(delay) = e.cooldown {
                        let until = Utc::now() + chrono::Duration::from_std(delay).unwrap();
                        if a.live.lock().row.extend_cooldown(until) {
                            self.store.record(&a.id, None, Some(until));
                            self.store.flush().await?;
                        }
                    }
                    return Err(e);
                }
            };
            if verified.user_id != row.user_id {
                return Err(login_error("account_mismatch"));
            }
            row.auth = verified.auth;
            row.cookies = if verified.cookies {
                c.cookies.map(Arc::new)
            } else {
                None
            };
            row.device = Some(verified.device);
            row.state = verified.state;
            row.revive();
        }
        let store = self.store.clone();
        let gate = batch.gate.clone();
        self.store
            .tasks
            .spawn(async move {
                // Keep import serialization and the pause until the DB and in-memory
                // session agree, even if the HTTP caller drops the connection.
                let _gate = gate;
                let _paused = paused;
                if session_changed {
                    store.replace(&row, true).await?;
                } else {
                    store
                        .set_backup(&row.id, row.backup.as_ref().expect("changed backup"))
                        .await?;
                }
                let mut live = a.live.lock();
                live.row = row;
                if session_changed {
                    live.dirty = false;
                }
                *refresh = Refresh::Ready;
                Ok("updated")
            })
            .await
            .map_err(|_| store::unavailable())?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_account_restrictions_and_throttles_stop_the_batch() {
        for code in [
            "challenge_required",
            "feedback_required",
            "account_restricted",
        ] {
            assert_eq!(
                BatchState::after_failure(code).skip_code(),
                Some("batch_verification_required")
            );
        }
        assert_eq!(
            BatchState::after_failure("upstream_rate_limited").skip_code(),
            Some("batch_rate_limited")
        );
        for code in [
            "account_mismatch",
            "session_expired",
            "upstream_network_error",
        ] {
            assert_eq!(BatchState::after_failure(code).skip_code(), None);
        }
    }
}
