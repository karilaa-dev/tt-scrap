//! A transfer may outlive any one request. Each subscriber spends its own
//! attempts and keeps the failure that exhausted its budget.
use super::Operation;
use crate::Error;
use parking_lot::Mutex;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::Notify;

enum Subscriber {
    Active(Operation),
    Evicted(Error),
}

enum Retry {
    Check,
    Charge(&'static str),
}

#[derive(Default)]
struct Members {
    next_id: u64,
    by_id: HashMap<u64, Subscriber>,
}

pub(crate) struct SharedGroup {
    members: Mutex<Members>,
    budgeted: bool,
    changed: Arc<Notify>,
    on_retry: Box<dyn Fn() + Send + Sync>,
}

impl SharedGroup {
    pub(crate) fn new(
        changed: Arc<Notify>,
        budgeted: bool,
        on_retry: impl Fn() + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            members: Mutex::default(),
            budgeted,
            changed,
            on_retry: Box::new(on_retry),
        })
    }

    pub(crate) fn join(&self, op: Operation) -> u64 {
        debug_assert_eq!(op.is_budgeted(), self.budgeted);
        let mut members = self.members.lock();
        members.next_id += 1;
        let id = members.next_id;
        members.by_id.insert(id, Subscriber::Active(op));
        id
    }

    pub(crate) fn leave(&self, id: u64) {
        self.members.lock().by_id.remove(&id);
    }

    pub(crate) fn evicted_error(&self, id: u64) -> Option<Error> {
        match self.members.lock().by_id.get(&id) {
            Some(Subscriber::Evicted(error)) => Some(error.clone()),
            _ => None,
        }
    }

    pub(super) fn has_budgeted(&self) -> bool {
        // Budget class is part of the transfer key. Avoid a group lock on
        // every header and idle deadline.
        self.budgeted
    }

    pub(super) fn may_retry(&self, err: Option<&Error>) -> bool {
        self.apply(Retry::Check, err)
    }

    pub(super) fn retry(&self, stage: &'static str, err: Option<&Error>) -> bool {
        self.apply(Retry::Charge(stage), err)
    }

    // Checking is read-only unless a failure is supplied. Charging an attempt
    // rechecks every operation because another stage can spend its last retry.
    fn apply(&self, action: Retry, err: Option<&Error>) -> bool {
        let charge = matches!(action, Retry::Charge(_));
        let mut any = false;
        let mut evicted = false;
        for sub in self.members.lock().by_id.values_mut() {
            let Subscriber::Active(op) = sub else {
                continue;
            };
            let allowed = match action {
                Retry::Check => op.may_retry(),
                Retry::Charge(stage) => op.retry(stage),
            };
            if allowed {
                any = true;
            } else if charge || err.is_some() {
                *sub = Subscriber::Evicted(err.cloned().unwrap_or_else(Error::timeout));
                evicted = true;
            }
        }
        // Never take the download's progress lock while holding the group lock.
        if charge {
            (self.on_retry)();
        }
        if evicted || charge && any {
            self.changed.notify_waiters();
        }
        any
    }
}
