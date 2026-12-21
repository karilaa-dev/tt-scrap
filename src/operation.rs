//! One deadline and retry ledger across extraction, downloads and Telegram.
//! The first terminal snapshot closes the observer and freezes the result.
mod delivery;
mod shared;
use delivery::SendPhase;
pub(crate) use shared::SharedGroup;

use crate::{Error, Result};
use axum::http::HeaderMap;
use parking_lot::Mutex;
use serde::Serialize;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};

pub const NDJSON: &str = "application/x-ndjson";
pub const ATTEMPT: &str = "x-tt-operation-attempt";
pub const MAX_ATTEMPTS: u8 = 3;

#[derive(Clone, Default)]
enum Scope {
    #[default]
    Untracked,
    Request(Arc<Mutex<State>>),
    Shared(Arc<SharedGroup>),
}

#[derive(Clone, Default)]
pub struct Operation {
    scope: Scope,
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

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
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

enum State {
    Active(Active),
    Finished(Terminal),
}

struct Active {
    attempt: u8,
    delivery: SendPhase,
    observer: Option<mpsc::UnboundedSender<Progress>>,
}

impl Active {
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
        self.attempt < MAX_ATTEMPTS && self.delivery.can_retry()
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
            scope: Scope::Request(Arc::new(Mutex::new(State::Active(Active {
                attempt: n,
                delivery: SendPhase::Preparing,
                observer: None,
            })))),
            optional: false,
        })
    }

    pub(crate) fn shared(group: Arc<SharedGroup>) -> Self {
        Self {
            scope: Scope::Shared(group),
            ..Self::default()
        }
    }

    pub fn is_budgeted(&self) -> bool {
        match &self.scope {
            Scope::Request(_) => true,
            Scope::Shared(group) => group.has_budgeted(),
            Scope::Untracked => false,
        }
    }

    pub fn observe(&self) -> mpsc::UnboundedReceiver<Progress> {
        // At most three attempts plus one commit per (bounded) album batch.
        let (tx, rx) = mpsc::unbounded_channel();
        if let Scope::Request(state) = &self.scope
            && let State::Active(active) = &mut *state.lock()
            && active.observer.is_none()
        {
            active.observer = Some(tx);
            active.emit("attempt", "admission");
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
        self.retry_allowed(None)
    }
    pub(crate) fn check_may_retry(&self, err: &Error) -> bool {
        self.retry_allowed(Some(err))
    }
    fn retry_allowed(&self, err: Option<&Error>) -> bool {
        match &self.scope {
            Scope::Untracked => true,
            Scope::Shared(group) => !self.optional && group.may_retry(err),
            Scope::Request(state) => {
                !self.optional
                    && !self.expired()
                    && matches!(&*state.lock(), State::Active(active) if active.can_retry())
            }
        }
    }
    pub fn retry(&self, stage: &'static str) -> bool {
        self.retry_with_error(stage, None)
    }
    pub(crate) fn retry_with_error(&self, stage: &'static str, err: Option<&Error>) -> bool {
        let state = match &self.scope {
            Scope::Untracked => return true,
            Scope::Shared(group) => return !self.optional && group.retry(stage, err),
            Scope::Request(state) => state,
        };
        let mut state = state.lock();
        let State::Active(active) = &mut *state else {
            return false;
        };
        if self.optional || self.expired() || !active.can_retry() {
            return false;
        }
        active.attempt += 1;
        active.emit("attempt", stage);
        true
    }

    fn transition(&self, update: fn(&mut SendPhase)) {
        if let Scope::Request(state) = &self.scope
            && let State::Active(active) = &mut *state.lock()
        {
            update(&mut active.delivery);
        }
    }

    pub fn start_upload(&self) {
        self.transition(SendPhase::start_upload);
    }
    /// An NDJSON caller must receive the commit notice before an upload can
    /// finish. Wait for the response stream to advance past that frame.
    pub async fn commit(&self) -> Result<()> {
        let Scope::Request(s) = &self.scope else {
            return Ok(());
        };
        let ack = {
            let mut guard = s.lock();
            let State::Active(state) = &mut *guard else {
                return Err(Error::timeout());
            };
            if self.expired() || !state.delivery.commit() {
                return Err(Error::timeout());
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
            match self.deadline {
                Some(until) => tokio::time::timeout_at(until, rx).await?,
                None => rx.await,
            }
            .map_err(|_| Error::timeout())?;
            if self.expired()
                || !matches!(&*s.lock(), State::Active(active)
                if matches!(active.delivery, SendPhase::AwaitingAck | SendPhase::AwaitingNextAck))
            {
                return Err(Error::timeout());
            }
        }
        Ok(())
    }
    pub fn confirm(&self) {
        self.transition(SendPhase::confirm);
    }
    pub fn reject(&self) {
        self.transition(SendPhase::reject);
    }

    pub fn finish(
        &self,
        status: u16,
        outcome: &'static str,
        code: &'static str,
    ) -> Option<Terminal> {
        let Scope::Request(state) = &self.scope else {
            return None;
        };
        let mut state = state.lock();
        match &*state {
            State::Finished(terminal) => Some(*terminal),
            State::Active(active) => {
                let terminal = active
                    .delivery
                    .terminal(active.attempt, status, outcome, code);
                *state = State::Finished(terminal);
                Some(terminal)
            }
        }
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
    async fn terminal_is_immutable_across_clones_and_late_events() {
        let op = operation();
        let late = op.clone();
        let first = op.finish(499, "canceled", "request_canceled").unwrap();
        late.start_upload();
        late.confirm();
        late.reject();
        assert!(!late.retry("media"));
        assert!(late.commit().await.is_err());
        assert_eq!(late.finish(200, "succeeded", ""), Some(first));
        assert_eq!(first.delivery_state, Delivery::NotStarted);
        assert!(first.safe_to_retry);
        assert!(late.observe().recv().await.is_none());
    }

    #[tokio::test]
    async fn only_acknowledged_batches_allow_another_commit() {
        for confirmed in 0..=3 {
            let op = operation();
            for _ in 0..confirmed {
                op.commit().await.unwrap();
                assert!(op.commit().await.is_err());
                op.confirm();
            }
            op.commit().await.unwrap();
            assert!(!op.may_retry());
            assert!(op.commit().await.is_err());
            let t = op.finish(504, "failed", "upstream_timeout").unwrap();
            assert_eq!(
                t.delivery_state,
                if confirmed == 0 {
                    Delivery::Unknown
                } else {
                    Delivery::Partial
                }
            );
            assert!(!t.safe_to_retry);
        }
        let op = operation();
        op.start_upload();
        op.reject();
        op.confirm();
        assert!(op.commit().await.is_err());
        assert_eq!(
            op.finish(400, "rejected", "").unwrap().delivery_state,
            Delivery::Rejected
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_observer_cannot_extend_the_deadline() {
        let op = operation();
        let mut observer = op.observe();
        let _ = observer.recv().await;
        assert!(op.commit().await.is_err());
        assert!(op.expired());
        let notice = observer.recv().await.unwrap();
        assert!(notice.flushed.unwrap().send(()).is_err());
        assert!(
            !op.finish(504, "failed", "upstream_timeout")
                .unwrap()
                .safe_to_retry
        );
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
