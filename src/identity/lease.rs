use super::*;

impl Pool {
    pub async fn acquire(&self, id: Option<&str>) -> Result<Lease> {
        let shared = &self.shared;
        let pinned = if let Some(id) = id {
            Some(
                Uuid::parse_str(id)
                    .ok()
                    .and_then(|id| shared.schedule.lock().by_id.get(&id).copied())
                    .ok_or_else(|| Error::upstream("The requested identity is unavailable."))?,
            )
        } else {
            None
        };
        let mut wait = None;
        loop {
            let changed = shared.changed.notified();
            {
                let mut s = shared.schedule.lock();
                if !self.ready() {
                    return Err(Error::unavailable("The identity pool is unavailable."));
                }
                if let Some(index) = s.select(pinned)? {
                    s.sequence = s.sequence.wrapping_add(1);
                    let sequence = s.sequence;
                    let e = &mut s.slots[index];
                    e.busy = true;
                    if pinned.is_none() {
                        e.assignments = e.assignments.saturating_add(1);
                        e.selected = sequence;
                    }
                    return Ok(Lease {
                        shared: shared.clone(),
                        index,
                        id: e.id,
                        app: e.app.clone(),
                        proxy_version: s.proxies[s.slots[index].proxy].version,
                        outcome: Outcome::Cancelled,
                    });
                }
                if wait.is_none() {
                    if s.queued >= shared.cfg.max_queue {
                        return Err(Error::new(
                            "service_busy",
                            "The identity request queue is full.",
                            503,
                        ));
                    }
                    s.queued += 1;
                    if let Some(i) = pinned {
                        s.slots[i].waiting += 1;
                    }
                    wait = Some(Reservation { shared, pinned });
                }
            }
            changed.await;
        }
    }
}

struct Reservation<'a> {
    shared: &'a Shared,
    pinned: Option<usize>,
}
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let mut s = self.shared.schedule.lock();
        s.queued -= 1;
        if let Some(index) = self.pinned {
            let slot = &mut s.slots[index];
            slot.waiting -= 1;
            if slot.waiting == 0 && !slot.busy {
                self.shared.changed.notify_waiters();
            }
        }
    }
}

pub(super) enum Outcome {
    Cancelled,
    Success,
    ProxyFailure(Error),
    IdentityFailure(Error),
    UnrelatedFailure,
}

impl Outcome {
    pub(super) fn finished(error: Option<&Error>) -> Self {
        let Some(e) = error else { return Self::Success };
        match e.code {
            "upstream_network_error" | "upstream_timeout" => Self::ProxyFailure(e.clone()),
            "upstream_rate_limited"
            | "upstream_unavailable"
            | "upstream_invalid_response"
            | "upstream_blocked"
            | "upstream_rejected"
            | "identity_rejected"
            | "signature_rejected" => Self::IdentityFailure(e.clone()),
            _ => Self::UnrelatedFailure,
        }
    }
}

pub struct Lease {
    shared: Arc<Shared>,
    index: usize,
    pub(super) id: Uuid,
    pub app: Arc<App>,
    proxy_version: u64,
    outcome: Outcome,
}

impl Lease {
    pub fn finish(&mut self, error: Option<&Error>) {
        self.outcome = Outcome::finished(error);
    }
    pub fn recover(&self, e: &Error, op: &Operation) -> bool {
        let Some(action) = failure::recovery(e) else {
            return false;
        };
        if !op.retry_with_error("identity_recovery", Some(e)) {
            return false;
        }
        let label = match action {
            failure::Recovery::Recreate => {
                *self.app.session.lock() = Session::fresh();
                "recreate"
            }
            failure::Recovery::Refresh => {
                self.app.session.lock().sdk = None;
                "refresh"
            }
        };
        let now = Utc::now();
        let mut s = self.shared.schedule.lock();
        let slot = &mut s.slots[self.index];
        if action == failure::Recovery::Recreate {
            slot.registered = false;
        }
        slot.health.last_recovery = Some(label.into());
        slot.health.last_recovery_at = Some(now);
        slot.health.last_failure_at = Some(now);
        slot.health.last_failure_code = Some(e.code.into());
        true
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Snapshot the session state outside the scheduler lock, deferring JSON
        // serialization to the background database writer so rapid requests on
        // the same identity coalesce without blocking the hot request path.
        let session = self.app.session.lock().clone();
        let registered = session.registered();
        let mut s = self.shared.schedule.lock();
        let Schedule {
            slots,
            proxies,
            dirty,
            ..
        } = &mut *s;
        let entry = &mut slots[self.index];
        let proxy = &mut proxies[entry.proxy];
        entry.busy = false;
        entry.registered = registered;
        proxy.report(self.proxy_version, &self.outcome);
        match &self.outcome {
            Outcome::Success => entry.health.reset(),
            Outcome::IdentityFailure(error) => entry.health.failed(error),
            // Even cancellation checkpoints the session without a health penalty.
            Outcome::Cancelled | Outcome::ProxyFailure(_) | Outcome::UnrelatedFailure => {}
        }
        dirty.insert(
            entry.id,
            Arc::new(Checkpoint {
                id: entry.id,
                proxy_id: self.shared.proxies[entry.proxy].id,
                ordinal: entry.ordinal,
                session,
                assignments: entry.assignments,
                health: entry.health.clone(),
                finished: Utc::now(),
            }),
        );
        drop(s);
        self.shared.changed.notify_waiters();
        self.shared.persist.notify_one();
    }
}
