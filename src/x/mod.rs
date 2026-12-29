//! Public X post lookups. The guest session belongs to one shared proxy
//! route only. Media requests never carry X API headers or cookies.
pub(crate) mod detail;
mod graphql;
pub(crate) use detail::TweetResult;
pub(crate) use graphql::unavailable;

use crate::{Config, Error, Result, identity, net, operation::Operation};
use parking_lot::Mutex;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::Mutex as AsyncMutex,
    time::{Instant, sleep, timeout},
};

const GUEST_TTL: Duration = Duration::from_secs(3 * 60 * 60);
pub(crate) const IMAGES: &str = "pbs.twimg.com";
pub(crate) const VIDEOS: &str = "video.twimg.com";

/// Apply the same origin restrictions to metadata URLs and CDN redirects.
pub(crate) fn media_url(url: &url::Url) -> bool {
    net::https(url) && url.port().is_none() && matches!(url.host_str(), Some(IMAGES | VIDEOS))
}

struct Guest {
    token: Arc<str>,
    expires: Instant,
}

#[derive(Default)]
struct SessionState {
    guest: Option<Guest>,
    // X limits belong to this route on X, never to a TikTok device.
    cooldown: Option<Instant>,
}

#[derive(Default)]
struct Session {
    state: Mutex<SessionState>,
    // Serializes only guest activations so warm lookups and invalidations
    // never wait on an async mutex or an in-flight activation request.
    activating: AsyncMutex<()>,
}

impl Session {
    fn observe_limit(&self, err: &Error) {
        if err.status == 429 {
            let until = Instant::now() + err.cooldown.unwrap_or(Duration::from_secs(60));
            let mut state = self.state.lock();
            state.cooldown = Some(state.cooldown.map_or(until, |previous| previous.max(until)));
        }
    }

    fn cooling_at(&self, now: Instant) -> bool {
        self.state.lock().cooldown.is_some_and(|until| until > now)
    }

    #[cfg(test)]
    fn cooling(&self) -> bool {
        self.cooling_at(Instant::now())
    }

    fn cached_token(&self) -> Result<Option<Arc<str>>> {
        let now = Instant::now();
        let state = self.state.lock();
        if state.cooldown.is_some_and(|until| until > now) {
            return Err(limited());
        }
        Ok(state
            .guest
            .as_ref()
            .filter(|g| g.expires > now)
            .map(|g| g.token.clone()))
    }

    fn invalidate(&self, token: &Arc<str>) {
        // Never discard a replacement on a late rejection of the old guest.
        let mut state = self.state.lock();
        if state
            .guest
            .as_ref()
            .is_some_and(|g| Arc::ptr_eq(&g.token, token))
        {
            state.guest = None;
        }
    }

    /// Returns `(token, from_cache)`. Warm lookups read the cached token under
    /// a short synchronous lock without touching the activation mutex.
    async fn token(&self, http: &net::Transport) -> Result<(Arc<str>, bool)> {
        if let Some(token) = self.cached_token()? {
            return Ok((token, true));
        }
        // Hold the async lock only during activation. Concurrent post lookups
        // share the resulting token, and a cancelled activation releases it.
        let _guard = self.activating.lock().await;
        if let Some(token) = self.cached_token()? {
            return Ok((token, false));
        }
        let token = graphql::activate(http)
            .await
            .inspect_err(|e| self.observe_limit(e))?;
        self.state.lock().guest = Some(Guest {
            token: token.clone(),
            expires: Instant::now() + GUEST_TTL,
        });
        Ok((token, false))
    }

    async fn lookup(&self, http: &net::Transport, id: &str) -> Result<Box<TweetResult>> {
        let (mut token, mut from_cache) = self.token(http).await?;
        loop {
            let result = graphql::post(http, &token, id)
                .await
                .inspect_err(|e| self.observe_limit(e));
            match result {
                Err(err) if err.code == "upstream_authentication_error" => {
                    self.invalidate(&token);
                    if !from_cache {
                        return Err(err);
                    }
                    // Refresh a stale cached guest once in place without
                    // sleeping or spending a route/operation retry.
                    (token, _) = self.token(http).await?;
                    from_cache = false;
                }
                other => return other,
            }
        }
    }
}

pub(crate) struct Client {
    sessions: Vec<Session>,
    next: AtomicUsize,
}

fn limited() -> Error {
    Error::new("upstream_rate_limited", "X rate limit exceeded", 429)
}

impl Client {
    pub(crate) fn new(pool: &identity::Pool) -> Self {
        Self {
            sessions: (0..pool.proxy_count())
                .map(|_| Session::default())
                .collect(),
            next: AtomicUsize::new(0),
        }
    }

    fn select<'a>(
        &self,
        pool: &'a identity::Pool,
        start: usize,
    ) -> Result<(usize, &'a net::Transport)> {
        let count = self.sessions.len();
        if count == 0 {
            return Err(Error::unavailable("No X proxy route is configured"));
        }
        let start = start % count;
        let now = Instant::now();
        for offset in 0..count {
            let index = (start + offset) % count;
            if self.sessions[index].cooling_at(now) {
                continue;
            }
            match pool.shared_proxy(index) {
                Ok(http) => return Ok((index, http)),
                Err(e) if e.status == 429 => continue,
                Err(e) => return Err(e),
            }
        }
        Err(limited())
    }

    pub(crate) async fn detail(
        &self,
        pool: &identity::Pool,
        cfg: &Config,
        id: &str,
        op: &Operation,
    ) -> Result<(usize, Box<TweetResult>)> {
        let mut last = Error::network();
        // Rotate the first attempt globally. A retry advances from the route
        // this request used, even if other requests have since rotated it.
        let mut start = self.next.fetch_add(1, Ordering::Relaxed);
        let (mut index, mut http) = self.select(pool, start)?;
        let mut failed_routes = Vec::new();
        for attempt in 0..cfg.info_attempts {
            if attempt > 0 && !op.retry_with_error("extraction", Some(&last)) {
                break;
            }
            let session = &self.sessions[index];
            let mut wait = cfg.x_timeout;
            if let Some(deadline) = op.deadline
                && attempt + 1 < cfg.info_attempts
                && self.sessions.len() > 1
                && op.may_retry()
                && let Ok((next, _)) = self.select(pool, index + 1)
                && next != index
            {
                let remaining = deadline.saturating_duration_since(Instant::now());
                wait = if failed_routes.contains(&next) {
                    // Prefer the current route, but keep a small retry window
                    // in case the previous failure was transient.
                    let reserve = (remaining / 4).min(Duration::from_secs(2));
                    wait.min(remaining - reserve)
                } else {
                    op.stall_limit(wait).min(remaining / 2)
                };
            }
            last = match timeout(wait, session.lookup(http, id)).await {
                Ok(Ok(value)) => return Ok((index, value)),
                Ok(Err(error)) => error,
                Err(_) => Error::timeout(),
            };
            if attempt + 1 == cfg.info_attempts || !last.retryable() || !op.check_may_retry(&last) {
                break;
            }
            failed_routes.push(index);
            start = index + 1;
            let (next_index, next_http) = match self.select(pool, start) {
                Ok(route) => route,
                Err(e) if last.status == 429 && e.status == 429 => break,
                Err(e) => return Err(e),
            };
            // Back off only when retrying the same route; failing over to a
            // distinct healthy proxy should not wait on retry_delay.
            if next_index == index {
                if !cfg.retry_delay.is_zero() {
                    if op
                        .deadline
                        .is_some_and(|deadline| Instant::now() + cfg.retry_delay >= deadline)
                    {
                        break;
                    }
                    sleep(cfg.retry_delay).await;
                }
                (index, http) = match self.select(pool, start) {
                    Ok(route) => route,
                    Err(e) if last.status == 429 && e.status == 429 => break,
                    Err(e) => return Err(e),
                };
            } else {
                index = next_index;
                http = next_http;
            }
        }
        Err(last)
    }
}

#[cfg(test)]
mod tests;
