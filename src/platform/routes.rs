//! Retry public lookups on the shared proxy pool. Each platform owns its
//! own rotation and rate limits. TikTok device sessions are never borrowed.
use crate::{Config, Error, Result, identity, net, operation::Operation};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tokio::time::{Instant, sleep, timeout_at};

pub(crate) trait RouteState: Default {
    fn cooling_at(&self, now: Instant) -> bool;
    fn limited() -> Error;
}

pub(crate) enum Lookup {
    Resolve,
    Extract(Duration),
}

pub(crate) struct Routes<S> {
    pub(crate) sessions: Vec<S>,
    next: AtomicUsize,
}

impl<S: RouteState> Routes<S> {
    pub(crate) fn new(pool: &identity::Pool) -> Self {
        Self {
            sessions: (0..pool.proxy_count()).map(|_| S::default()).collect(),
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
            return Err(Error::unavailable("No proxy route is configured"));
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
        Err(S::limited())
    }

    pub(crate) async fn run<'a, T, F>(
        &'a self,
        pool: &'a identity::Pool,
        cfg: &Config,
        op: &Operation,
        lookup: Lookup,
        request: impl Fn(&'a S, &'a net::Transport, Instant) -> F,
    ) -> Result<(usize, T)>
    where
        F: Future<Output = Result<T>>,
    {
        let (stage, attempts, limit) = match lookup {
            Lookup::Resolve => ("resolution", cfg.resolve_attempts, cfg.resolve_timeout),
            Lookup::Extract(limit) => ("extraction", cfg.info_attempts, limit),
        };
        let mut last = Error::network();
        // Rotate the first attempt globally. A retry advances from the route
        // this request used, even if other requests have since rotated it.
        let mut start = self.next.fetch_add(1, Ordering::Relaxed);
        let (mut index, mut http) = self.select(pool, start)?;
        let mut failed_routes = Vec::new();
        for attempt in 0..attempts {
            if attempt > 0 && !op.retry_with_error(stage, Some(&last)) {
                break;
            }
            let session = &self.sessions[index];
            let mut wait = limit;
            if let Some(deadline) = op.deadline
                && attempt + 1 < attempts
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
            let end = Instant::now() + wait;
            let deadline = op.deadline.map_or(end, |at| at.min(end));
            last = match timeout_at(deadline, request(session, http, deadline)).await {
                Ok(Ok(value)) => return Ok((index, value)),
                Ok(Err(error)) => error,
                Err(_) => Error::timeout(),
            };
            if attempt + 1 == attempts || !last.retryable() || !op.check_may_retry(&last) {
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
