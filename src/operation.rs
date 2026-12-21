use crate::{Error, Result};
use axum::http::HeaderMap;
use parking_lot::Mutex;
use serde::Serialize;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{Notify, mpsc, oneshot},
    time::Instant,
};

pub const NDJSON: &str = "application/x-ndjson";
pub const ATTEMPT: &str = "x-tt-operation-attempt";
pub const MAX_ATTEMPTS: u8 = 3;

struct SharedSubscriber {
    id: u64,
    op: Operation,
    evicted: Option<Error>,
}

struct SharedGroupState {
    next_id: u64,
    subs: Vec<SharedSubscriber>,
}

/// Coordinates retry budgets and stall policies across multiple subscribers
/// sharing one live `Downloader::stream_shared` transfer.
pub(crate) struct SharedGroup {
    state: Mutex<SharedGroupState>,
    changed: Arc<Notify>,
    on_retry: Arc<dyn Fn() + Send + Sync>,
}

impl SharedGroup {
    pub(crate) fn new(
        changed: Arc<Notify>,
        on_retry: impl Fn() + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SharedGroupState {
                next_id: 1,
                subs: Vec::new(),
            }),
            changed,
            on_retry: Arc::new(on_retry),
        })
    }

    pub(crate) fn join(&self, op: Operation) -> u64 {
        let mut s = self.state.lock();
        let id = s.next_id;
        s.next_id += 1;
        s.subs.push(SharedSubscriber {
            id,
            op,
            evicted: None,
        });
        id
    }

    pub(crate) fn leave(&self, id: u64) {
        let mut s = self.state.lock();
        if let Some(pos) = s.subs.iter().position(|sub| sub.id == id) {
            s.subs.swap_remove(pos);
        }
    }

    pub(crate) fn evicted_error(&self, id: u64) -> Option<Error> {
        self.state
            .lock()
            .subs
            .iter()
            .find(|sub| sub.id == id)
            .and_then(|sub| sub.evicted.clone())
    }

    fn has_budgeted(&self) -> bool {
        self.state
            .lock()
            .subs
            .iter()
            .any(|sub| sub.evicted.is_none() && sub.op.is_budgeted())
    }

    fn may_retry(&self, err: Option<&Error>) -> bool {
        let mut any = false;
        let mut evicted_any = false;
        {
            let mut s = self.state.lock();
            for sub in &mut s.subs {
                if sub.evicted.is_some() {
                    continue;
                }
                if sub.op.may_retry() {
                    any = true;
                } else if let Some(e) = err {
                    sub.evicted = Some(e.clone());
                    evicted_any = true;
                }
            }
        }
        if evicted_any {
            self.changed.notify_waiters();
        }
        any
    }

    fn retry(&self, stage: &'static str, err: Option<&Error>) -> bool {
        let mut any = false;
        let mut evicted_any = false;
        {
            let mut s = self.state.lock();
            for sub in &mut s.subs {
                if sub.evicted.is_some() {
                    continue;
                }
                if sub.op.retry(stage) {
                    any = true;
                } else {
                    sub.evicted = Some(err.cloned().unwrap_or_else(Error::timeout));
                    evicted_any = true;
                }
            }
        }
        (self.on_retry)();
        if evicted_any || any {
            self.changed.notify_waiters();
        }
        any
    }
}

#[derive(Clone, Default)]
pub struct Operation {
    inner: Option<Arc<Mutex<State>>>,
    shared: Option<Arc<SharedGroup>>,
    pub deadline: Option<Instant>,
    optional: bool,
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    #[default]
    NotStarted,
    Uncommitted,
    Unknown,
    Confirmed,
    Rejected,
    Partial,
}

impl Delivery {
    pub fn name(self) -> &'static str {
        match self {
            Self::NotStarted => "not_started",
            Self::Uncommitted => "uncommitted",
            Self::Unknown => "unknown",
            Self::Confirmed => "confirmed",
            Self::Rejected => "rejected",
            Self::Partial => "partial",
        }
    }
}

#[derive(Serialize, Debug)]
pub struct Progress {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub attempt: u8,
    pub max_attempts: u8,
    pub stage: &'static str,
    #[serde(skip)]
    pub(crate) flushed: Option<oneshot::Sender<()>>,
}

#[derive(Serialize, Debug)]
pub struct Terminal {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub attempt: u8,
    pub max_attempts: u8,
    pub status: u16,
    pub outcome: &'static str,
    pub error_code: &'static str,
    pub delivery_state: Delivery,
    pub safe_to_retry: bool,
}

struct State {
    attempt: u8,
    delivery: Delivery,
    finished: bool,
    observer: Option<mpsc::UnboundedSender<Progress>>,
}

impl State {
    fn emit(&self, kind: &'static str, stage: &'static str) {
        if let Some(tx) = &self.observer {
            let _ = tx.send(Progress {
                kind,
                attempt: self.attempt,
                max_attempts: MAX_ATTEMPTS,
                stage,
                flushed: None,
            });
        }
    }
    fn can_retry(&self) -> bool {
        !self.finished
            && self.attempt < MAX_ATTEMPTS
            && matches!(self.delivery, Delivery::NotStarted | Delivery::Uncommitted)
    }
}

pub fn supported(path: &str) -> bool {
    matches!(
        path,
        "/v1/tiktok/resolutions"
            | "/v1/tiktok/extractions"
            | "/v1/extractions"
            | "/v1/tiktok/telegram-deliveries"
            | "/v1/telegram-deliveries"
    )
}

impl Operation {
    pub fn parse(headers: &HeaderMap, path: &str, start: Instant) -> Result<Self> {
        let field = |key| {
            headers
                .get(key)
                .map(|h| h.to_str().map_err(|_| Error::invalid()))
                .transpose()
                .map(|s| s.filter(|v| !v.is_empty()))
        };
        let budget = field("x-tt-operation-budget-ms")?;
        let attempt = field(ATTEMPT)?;
        let Some(ms) = budget else {
            if attempt.is_some()
                || supported(path) && headers.get("accept").is_some_and(|v| v == NDJSON)
            {
                return Err(Error::invalid());
            }
            return Ok(Self::default());
        };
        let ms = ms.parse::<u64>().map_err(|_| Error::invalid())?;
        let n = attempt
            .unwrap_or("1")
            .parse::<u8>()
            .map_err(|_| Error::invalid())?;
        if !supported(path) || !(1..=15000).contains(&ms) || !(1..=MAX_ATTEMPTS).contains(&n) {
            return Err(Error::invalid());
        }
        Ok(Self {
            deadline: Some(start + Duration::from_millis(ms)),
            inner: Some(Arc::new(Mutex::new(State {
                attempt: n,
                delivery: Delivery::NotStarted,
                finished: false,
                observer: None,
            }))),
            shared: None,
            optional: false,
        })
    }

    pub(crate) fn shared(group: Arc<SharedGroup>) -> Self {
        Self {
            inner: None,
            shared: Some(group),
            deadline: None,
            optional: false,
        }
    }

    pub fn is_budgeted(&self) -> bool {
        self.inner.is_some() || self.shared.as_ref().is_some_and(|g| g.has_budgeted())
    }

    pub fn observe(&self) -> mpsc::UnboundedReceiver<Progress> {
        // At most three attempts plus one commit per (bounded) album batch.
        let (tx, rx) = mpsc::unbounded_channel();
        if let Some(state) = &self.inner {
            let mut state = state.lock();
            state.observer = Some(tx);
            state.emit("attempt", "admission");
        }
        rx
    }
    pub fn optional(&self) -> Self {
        Self {
            optional: true,
            ..self.clone()
        }
    }
    pub(crate) fn required(&self) -> bool {
        !self.optional
    }
    pub fn stall_limit(&self, configured: Duration) -> Duration {
        if self.is_budgeted() {
            configured.min(Duration::from_secs(3))
        } else {
            configured
        }
    }
    pub fn expired(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
    }
    pub fn may_retry(&self) -> bool {
        if let Some(group) = &self.shared {
            return !self.optional && group.may_retry(None);
        }
        self.inner
            .as_ref()
            .is_none_or(|s| !self.optional && !self.expired() && s.lock().can_retry())
    }
    pub(crate) fn check_may_retry(&self, err: &Error) -> bool {
        if let Some(group) = &self.shared {
            return !self.optional && group.may_retry(Some(err));
        }
        self.may_retry()
    }
    pub fn retry(&self, stage: &'static str) -> bool {
        self.retry_with_error(stage, None)
    }
    pub(crate) fn retry_with_error(&self, stage: &'static str, err: Option<&Error>) -> bool {
        if let Some(group) = &self.shared {
            return !self.optional && group.retry(stage, err);
        }
        let Some(s) = &self.inner else {
            return true;
        };
        let mut state = s.lock();
        if self.optional || self.expired() || !state.can_retry() {
            return false;
        }
        state.attempt += 1;
        state.emit("attempt", stage);
        true
    }
    pub fn start_upload(&self) {
        if let Some(s) = &self.inner {
            let mut state = s.lock();
            if state.delivery == Delivery::NotStarted {
                state.delivery = Delivery::Uncommitted;
            }
        }
    }
    /// An NDJSON caller must receive the commit notice before an upload can
    /// finish. Wait for the response stream to advance past that frame.
    pub async fn commit(&self) -> Result<()> {
        let Some(s) = &self.inner else {
            return Ok(());
        };
        let ack = {
            let mut state = s.lock();
            if self.expired() || state.finished {
                return Err(Error::timeout());
            }
            if state.delivery != Delivery::Confirmed {
                state.delivery = Delivery::Unknown;
            }
            if let Some(observer) = &state.observer {
                let (tx, rx) = oneshot::channel();
                observer
                    .send(Progress {
                        kind: "delivery_commit",
                        attempt: state.attempt,
                        max_attempts: MAX_ATTEMPTS,
                        stage: "upload",
                        flushed: Some(tx),
                    })
                    .map_err(|_| Error::timeout())?;
                Some(rx)
            } else {
                None
            }
        };
        if let Some(rx) = ack {
            rx.await.map_err(|_| Error::timeout())?;
            if self.expired() || s.lock().finished {
                return Err(Error::timeout());
            }
        }
        Ok(())
    }
    pub fn confirm(&self) {
        if let Some(s) = &self.inner {
            s.lock().delivery = Delivery::Confirmed;
        }
    }
    pub fn reject(&self) {
        if let Some(s) = &self.inner {
            let mut state = s.lock();
            if state.delivery != Delivery::Confirmed {
                state.delivery = Delivery::Rejected;
            }
        }
    }
    pub fn finish(
        &self,
        status: u16,
        outcome: &'static str,
        code: &'static str,
    ) -> Option<Terminal> {
        let mut state = self.inner.as_ref()?.lock();
        state.finished = true;
        state.observer.take();
        let delivery = if outcome == "partial"
            || state.delivery == Delivery::Confirmed && outcome != "succeeded"
        {
            Delivery::Partial
        } else {
            state.delivery
        };
        let outcome = match (delivery, outcome) {
            (Delivery::Partial, _) => "partial",
            (Delivery::Rejected, "rejected") => "rejected",
            (_, "rejected") => "failed",
            _ => outcome,
        };
        Some(Terminal {
            kind: "terminal",
            attempt: state.attempt,
            max_attempts: MAX_ATTEMPTS,
            status,
            outcome,
            error_code: code,
            delivery_state: delivery,
            safe_to_retry: outcome != "succeeded"
                && matches!(
                    delivery,
                    Delivery::NotStarted | Delivery::Uncommitted | Delivery::Rejected
                ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    pub fn operation() -> Operation {
        let mut h = HeaderMap::new();
        h.insert("x-tt-operation-budget-ms", "14000".parse().unwrap());
        Operation::parse(&h, "/v1/tiktok/telegram-deliveries", Instant::now()).unwrap()
    }
    #[tokio::test]
    async fn shared_ledger_and_commit() {
        let op = operation();
        let mut rx = op.observe();
        assert!(!op.optional().retry("thumbnail"));
        assert!(op.retry("resolution"));
        assert!(op.clone().retry("download"));
        assert!(!op.retry("download"));
        op.start_upload();
        let consumer = async {
            for stage in ["admission", "resolution", "download", "upload"] {
                let ev = rx.recv().await.unwrap();
                assert_eq!(ev.stage, stage);
                if let Some(tx) = ev.flushed {
                    tx.send(()).unwrap();
                }
            }
        };
        let (result, ()) = tokio::join!(op.commit(), consumer);
        result.unwrap();
        let t = op.finish(504, "failed", "upstream_timeout").unwrap();
        assert_eq!(t.delivery_state, Delivery::Unknown);
        assert!(!t.safe_to_retry);
        assert!(op.commit().await.is_err());
        assert!(rx.try_recv().is_err());
    }
    #[tokio::test]
    async fn rejection_is_retryable_only_before_success() {
        for partial in [false, true] {
            let op = operation();
            op.start_upload();
            op.commit().await.unwrap();
            if partial {
                op.confirm();
                op.commit().await.unwrap();
            }
            op.reject();
            assert!(!op.retry("download"));
            let t = op.finish(400, "rejected", "").unwrap();
            assert_eq!(t.safe_to_retry, !partial);
            assert_eq!(t.outcome, if partial { "partial" } else { "rejected" });
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_or_late_commit_notice_cannot_authorize_the_upload_tail() {
        use futures_util::poll;
        use tokio::time::advance;
        for late in [false, true] {
            let mut headers = HeaderMap::new();
            headers.insert("x-tt-operation-budget-ms", "500".parse().unwrap());
            let op = Operation::parse(&headers, "/v1/tiktok/telegram-deliveries", Instant::now())
                .unwrap();
            let mut observer = op.observe();
            assert_eq!(observer.recv().await.unwrap().kind, "attempt");
            op.start_upload();
            let commit = op.commit();
            tokio::pin!(commit);
            assert!(poll!(&mut commit).is_pending());
            let event = observer.recv().await.unwrap();
            assert_eq!(event.kind, "delivery_commit");
            if late {
                advance(Duration::from_secs(1)).await;
                event.flushed.unwrap().send(()).unwrap();
            } else {
                drop(event);
            }
            assert!(commit.await.is_err());
            assert!(!op.may_retry());
            let outcome = op.finish(504, "failed", "upstream_timeout").unwrap();
            assert_eq!(outcome.delivery_state, Delivery::Unknown);
            assert!(!outcome.safe_to_retry);
            assert!(observer.recv().await.is_none());
        }
    }
}
