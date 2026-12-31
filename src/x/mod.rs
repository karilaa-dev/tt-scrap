//! Public X post lookups. The guest session belongs to one shared proxy
//! route only. Media requests never carry X API headers or cookies.
pub(crate) mod detail;
mod graphql;
pub(crate) use detail::TweetResult;
pub(crate) use graphql::unavailable;

use crate::platform::routes::{Lookup, RouteState, Routes};
use crate::{Config, Error, Result, identity, net, operation::Operation};
use parking_lot::Mutex;
use std::{sync::Arc, time::Duration};
use tokio::{sync::Mutex as AsyncMutex, time::Instant};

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
    routes: Routes<Session>,
}

fn limited() -> Error {
    Error::new("upstream_rate_limited", "X rate limit exceeded", 429)
}

impl RouteState for Session {
    fn cooling_at(&self, now: Instant) -> bool {
        self.state.lock().cooldown.is_some_and(|until| until > now)
    }
    fn limited() -> Error {
        limited()
    }
}

impl Client {
    pub(crate) fn new(pool: &identity::Pool) -> Self {
        Self {
            routes: Routes::new(pool),
        }
    }

    pub(crate) async fn detail(
        &self,
        pool: &identity::Pool,
        cfg: &Config,
        id: &str,
        op: &Operation,
    ) -> Result<(usize, Box<TweetResult>)> {
        self.routes
            .run(
                pool,
                cfg,
                op,
                Lookup::Extract(cfg.x_timeout),
                |session, http, _| session.lookup(http, id),
            )
            .await
    }
}

#[cfg(test)]
mod tests;
