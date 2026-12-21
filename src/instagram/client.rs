use super::{
    credentials::Credentials,
    device, login,
    pool::{Account, Lease, Pool},
    response::{self, Failure, login_error},
    store,
};
use crate::{Error, Result, net};
use chrono::Utc;
use reqwest::Url;
use serde_json::Value;
use std::{collections::HashSet, sync::Arc, time::Duration};

type Lookup = std::result::Result<Value, Failure>;

/// New imports have no saved account until verification. For existing
/// sessions, even cancellation midway through a 429 body must retain the
/// server's cooldown. An incomplete body alone never disables the session.
#[derive(Clone, Copy)]
pub(super) struct Private<'a> {
    pub http: &'a net::Transport,
    saved: Option<(&'a Account, &'a Arc<store::Store>)>,
}

impl<'a> Private<'a> {
    pub fn fresh(http: &'a net::Transport) -> Self {
        Self { http, saved: None }
    }

    pub fn saved(account: &'a Account, store: &'a Arc<store::Store>) -> Self {
        Self {
            http: &account.private,
            saved: Some((account, store)),
        }
    }

    pub async fn read(self, res: reqwest::Response) -> Result<bytes::Bytes> {
        let pending = match (res.status().as_u16(), self.saved) {
            (429, Some((account, store))) => {
                let delay = response::retry_delay(net::header(res.headers(), "retry-after"));
                let until = Utc::now() + chrono::Duration::from_std(delay).unwrap();
                Some(CanceledThrottle {
                    account,
                    store,
                    until,
                })
            }
            _ => None,
        };
        let mut guard = Reading(pending);
        let result = net::read_limited(res, net::METADATA_LIMIT).await;
        // Normal completion classifies the full response and persists the
        // cooldown together with any observed restriction.
        guard.0 = None;
        result
    }
}

struct CanceledThrottle<'a> {
    account: &'a Account,
    store: &'a Arc<store::Store>,
    until: chrono::DateTime<Utc>,
}
struct Reading<'a>(Option<CanceledThrottle<'a>>);
impl Drop for Reading<'_> {
    fn drop(&mut self) {
        let Some(CanceledThrottle {
            account,
            store,
            until,
        }) = self.0.take()
        else {
            return;
        };
        let mut live = account.live.lock();
        if live.row.cooldown >= Some(until) {
            return;
        }
        live.row.cooldown = Some(until);
        store.record(&account.id, None, Some(until));
        let pending = store.clone();
        store.tasks.spawn(async move {
            if pending.flush().await.is_err() {
                tracing::warn!("Instagram cooldown pending persistence");
            }
        });
    }
}

impl Pool {
    pub async fn detail(self: &Arc<Self>, id: &str) -> Result<(Value, String)> {
        if id.is_empty() || id.len() > 40 || !id.bytes().all(|c| c.is_ascii_digit()) {
            return Err(Error::link("A numeric Instagram media ID is required"));
        }
        self.store.flush().await?;
        let mut tried = HashSet::new();
        let mut last = None;
        for i in 0..self.cfg.ig_attempts {
            let lease = match self.acquire(None, &tried).await {
                Ok(v) => v,
                Err(e) => return Err(last.unwrap_or(e)),
            };
            let account = lease.account.clone();
            tried.insert(account.id.clone());
            let (mut auth, mut result) = self.lookup(&account, id).await;
            if result
                .as_ref()
                .is_err_and(|f| f.disable == Some("session_expired"))
                && account.live.lock().row.backup.is_some()
            {
                match Box::pin(self.renew(&account, &auth)).await {
                    Ok(()) => (auth, result) = self.lookup(&account, id).await,
                    Err(error) => result = Err(Failure::recovery(error)),
                }
            }
            let reason = result.as_ref().err().and_then(|f| f.disable);
            let delay = result.as_ref().err().and_then(|f| f.error.cooldown);
            if reason.is_some() || delay.is_some() || account.live.lock().dirty {
                // A known restriction must survive a disconnected caller.
                // The lease remains held through publication and persistence.
                let pool = self.clone();
                self.store
                    .tasks
                    .spawn(async move { pool.finish(lease, auth, reason, delay).await })
                    .await
                    .map_err(|_| store::unavailable())??;
            } else {
                drop(lease);
            }
            match result {
                Ok(value) => return Ok((value, account.id.clone())),
                Err(f) if !f.retry => return Err(f.error),
                Err(f) => last = Some(f.error),
            }
            if i + 1 < self.cfg.ig_attempts && !self.cfg.ig_retry_delay.is_zero() {
                tokio::time::sleep(self.cfg.ig_retry_delay).await;
            }
        }
        Err(last.unwrap_or_else(Error::network))
    }

    async fn lookup(&self, a: &Account, id: &str) -> (String, Lookup) {
        let url = Url::parse(&format!("{}/api/v1/media/{id}/info/", self.endpoints.api))
            .expect("fixed API origin");
        let (auth, headers) = {
            let live = a.live.lock();
            let row = &live.row;
            let auth = row.auth.clone();
            if row.dead || auth.is_empty() {
                return (auth, Err(Failure::recovery(login_error("session_expired"))));
            }
            if let Some(wait) = row
                .cooldown
                .and_then(|until| (until - Utc::now()).to_std().ok())
            {
                return (
                    auth,
                    Err(Failure::retry(
                        login_error("upstream_rate_limited").limited(wait),
                    )),
                );
            }
            let mut h = device::headers(row.device.as_ref());
            row.state.apply(&url, &mut h);
            (auth, h)
        };
        let client = Private::saved(a, &self.store);
        let Ok(res) = client
            .http
            .send(|c| {
                c.get(url.clone())
                    .header("authorization", &auth)
                    .headers(headers)
            })
            .await
        else {
            return (
                auth,
                Err(Failure::retry(Error::new(
                    "upstream_network_error",
                    "Instagram metadata request failed",
                    502,
                ))),
            );
        };
        let h = res.headers();
        if [
            "set-cookie",
            "ig-set-x-mid",
            "x-ig-set-www-claim",
            "ig-set-ig-u-rur",
        ]
        .iter()
        .any(|name| h.contains_key(*name))
        {
            let mut live = a.live.lock();
            if live.row.auth == auth {
                let before = live.row.state.clone();
                live.row.state.observe(&url, h);
                live.dirty |= before != live.row.state;
            }
        }
        let retry = net::header(h, "retry-after").to_owned();
        let status = res.status().as_u16();
        let body = client.read(res).await.ok();
        (auth, response::metadata(status, &retry, body.as_deref()))
    }

    async fn renew(&self, account: &Arc<Account>, rejected: &str) -> Result<()> {
        let mut gate = account.refresh.clone().lock_owned().await;
        let mut row = account.live.lock().row.clone();
        if row.dead {
            return Err(login_error("session_expired"));
        }
        if let Some(wait) = row
            .cooldown
            .and_then(|until| (until - Utc::now()).to_std().ok())
        {
            return Err(login_error("upstream_rate_limited").limited(wait));
        }
        if row.auth != rejected {
            return Ok(());
        }
        if let Some((after, error)) = gate.as_ref()
            && *after > Utc::now()
        {
            let mut error = error.clone();
            if error.cooldown.is_some() {
                error.cooldown = (*after - Utc::now()).to_std().ok();
            }
            return Err(error);
        }
        let backup = row
            .backup
            .as_ref()
            .ok_or_else(|| login_error("session_expired"))?;
        let c = Credentials {
            username: backup.username.clone(),
            password: backup.password.clone(),
            totp_secret: backup.totp_secret.clone(),
            device_profile: row
                .device
                .as_ref()
                .map(|v| v.profile_id.as_str())
                .unwrap_or(device::DEFAULT)
                .into(),
            cookies: None,
        };
        let result = login::authenticate(
            Private::saved(account, &self.store),
            &self.endpoints,
            &c,
            row.device.as_ref(),
        )
        .await
        .and_then(|v| {
            if v.user_id != row.user_id {
                return Err(login_error("account_mismatch"));
            }
            Ok(v)
        });
        let e = result
            .as_ref()
            .err()
            .cloned()
            .unwrap_or_else(|| login_error("session_expired"));
        let delay = e.cooldown.unwrap_or_default().max(Duration::from_secs(60));
        *gate = Some((Utc::now() + chrono::Duration::from_std(delay).unwrap(), e));
        let verified = result?;
        row.auth = verified.auth;
        row.state = verified.state;
        row.device = Some(verified.device);
        row.cookies = None;
        let store = self.store.clone();
        let a = account.clone();
        self.store
            .tasks
            .spawn(async move {
                if let Err(e) = store.replace(&row, false).await {
                    *gate = Some((Utc::now() + chrono::Duration::minutes(1), e.clone()));
                    return Err(e);
                }
                let mut live = a.live.lock();
                // A canceled parallel lookup may have observed a throttle
                // while this session was being saved.
                row.cooldown = row.cooldown.max(live.row.cooldown);
                live.row = row;
                live.dirty = false;
                Ok(())
            })
            .await
            .map_err(|_| store::unavailable())?
    }

    async fn finish(
        &self,
        lease: Lease,
        auth: String,
        reason: Option<&'static str>,
        delay: Option<Duration>,
    ) -> Result<()> {
        let a = &lease.account;
        let until = delay.map(|d| Utc::now() + chrono::Duration::from_std(d).unwrap());
        let _gate = a.refresh.lock().await;
        let snapshot = {
            let mut live = a.live.lock();
            let row = &mut live.row;
            let mut dead = None;
            // Expiry belongs to the rejected session. A throttle belongs to
            // the account and cannot be cleared by refreshing that session.
            if let Some(reason) = reason
                && row.auth == auth
            {
                row.dead = true;
                if row.reason.is_empty() || row.reason == "session_expired" {
                    row.reason = reason.into();
                }
                dead = Some(row.reason.as_str());
                tracing::warn!(account_id = %row.id, reason = %row.reason, "Instagram account disabled");
            }
            let until = until.filter(|t| Some(*t) > row.cooldown);
            if until.is_some() {
                row.cooldown = until;
            }
            if dead.is_some() || until.is_some() {
                self.store.record(&row.id, dead, until);
            }
            live.dirty.then(|| live.row.clone())
        };
        self.store.flush().await?;
        if let Some(row) = snapshot {
            self.store.checkpoint(&row).await?;
            let mut live = a.live.lock();
            if live.row.state == row.state {
                live.dirty = false;
            }
        }
        Ok(())
    }
}
