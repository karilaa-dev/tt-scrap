//! Coalesce uploads of one asset while at least one caller still holds it.
//! Lock order for joining is registry, progress, retry group. The group drops
//! its lock before calling back into progress on a retry.
use super::{Downloaded, Downloader, Output, limit};
use crate::{
    Error, Result,
    media::MediaFile,
    model::Source,
    operation::{Operation, SharedGroup},
    tiktok::failure,
};
use parking_lot::Mutex;
use std::{collections::HashMap, sync::Arc};
use tokio::{
    sync::{Notify, mpsc::UnboundedSender},
    time::{Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Key {
    asset: Uuid,
    maximum: u64,
    budgeted: bool,
}

pub(super) type Registry = Mutex<HashMap<Key, Slot>>;
pub(super) struct Slot {
    transfer: Arc<SharedDownload>,
    subscribers: usize,
}

#[derive(Default)]
enum Phase {
    #[default]
    Waiting,
    Streaming(MediaFile),
    Complete(Result<Downloaded>),
}

#[derive(Default)]
struct Progress {
    phase: Phase,
    generation: u64,
    // Once a second reader joins, all subsequent attempts must also retain
    // their prefixes. Losing one subscriber cannot revert that promise.
    shared: bool,
}

impl Progress {
    fn share(&mut self) -> bool {
        let possible = match &self.phase {
            Phase::Waiting => true,
            Phase::Streaming(file) => file.data.try_share(),
            Phase::Complete(Ok(done)) => done.file.data.try_share(),
            Phase::Complete(Err(_)) => false,
        };
        self.shared |= possible;
        possible
    }

    fn snapshot(&self, seen: &mut u64) -> Phase {
        match &self.phase {
            Phase::Streaming(file) if self.generation != *seen && !file.data.failed() => {
                *seen = self.generation;
                Phase::Streaming(file.clone())
            }
            Phase::Complete(result) => Phase::Complete(result.clone()),
            _ => Phase::Waiting,
        }
    }
}

pub(super) struct SharedDownload {
    key: Key,
    progress: Arc<Mutex<Progress>>,
    changed: Arc<Notify>,
    group: Arc<SharedGroup>,
    cancel: CancellationToken,
}

impl SharedDownload {
    fn new(key: Key) -> Arc<Self> {
        let progress = Arc::new(Mutex::new(Progress::default()));
        let changed = Arc::new(Notify::new());
        let retry = progress.clone();
        let group = SharedGroup::new(changed.clone(), key.budgeted, move || {
            retry.lock().phase = Phase::Waiting;
        });
        Arc::new(Self {
            key,
            progress,
            changed,
            group,
            cancel: CancellationToken::new(),
        })
    }

    pub(super) fn announce(&self, file: MediaFile) {
        let mut progress = self.progress.lock();
        if progress.shared {
            // This callback runs before the writer publishes its first byte.
            let shared = file.data.try_share();
            debug_assert!(shared);
        }
        progress.generation += 1;
        progress.phase = Phase::Streaming(file);
        drop(progress);
        self.changed.notify_waiters();
    }
}

/// A completed download stays available to late callers until the last
/// Telegram upload releases it. Independent transfers need no registry entry.
pub struct SharedHold {
    _subscription: Option<Subscription>,
}

struct Subscription {
    dl: Arc<Downloader>,
    transfer: Arc<SharedDownload>,
    // A caller joining an already completed transfer spends no retries.
    member: Option<u64>,
}

impl Subscription {
    async fn wait(
        &self,
        op: &Operation,
        started: &UnboundedSender<MediaFile>,
    ) -> Result<Downloaded> {
        let transfer = &self.transfer;
        let default = Instant::now() + self.dl.service.cfg.download_timeout;
        let deadline = op.deadline.map_or(default, |d| d.min(default));
        let mut seen = 0;
        loop {
            let notified = transfer.changed.notified();
            let snapshot = transfer.progress.lock().snapshot(&mut seen);
            // An evicted subscriber cannot see the next generation, including
            // a retry that completed before this waiter resumed.
            if let Some(id) = self.member
                && let Some(err) = transfer.group.evicted_error(id)
            {
                return Err(failure::public(err));
            }
            match snapshot {
                Phase::Waiting => {}
                Phase::Streaming(file) => {
                    let _ = started.send(file);
                }
                Phase::Complete(result) => return result,
            }
            timeout_at(deadline, notified).await?;
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let transfer = &self.transfer;
        let mut registry = self.dl.in_flight.lock();
        if let Some(id) = self.member {
            transfer.group.leave(id);
        }
        if let Some(slot) = registry.get_mut(&transfer.key)
            && Arc::ptr_eq(&slot.transfer, transfer)
        {
            slot.subscribers -= 1;
            if slot.subscribers == 0 {
                registry.remove(&transfer.key);
                transfer.cancel.cancel();
            }
        }
    }
}

// This guard exists before spawning. Cancellation or unwinding retires the
// failed generation and wakes every waiter, even if the task was never polled.
struct Worker {
    dl: Arc<Downloader>,
    transfer: Arc<SharedDownload>,
}

impl Worker {
    async fn run(self, source: Arc<Source>) {
        let transfer = &self.transfer;
        let op = Operation::shared(transfer.group.clone());
        let result = tokio::select! {
            biased;
            _ = transfer.cancel.cancelled() => Err(Error::network()),
            result = self.dl.download(&source, &op, transfer.key.maximum, false, Output::Shared(transfer)) => result,
        };
        // The batch and its permits are gone before the result is visible.
        self.publish(result);
    }

    fn publish(&self, result: Result<Downloaded>) {
        let transfer = &self.transfer;
        if result.is_err() {
            let mut registry = self.dl.in_flight.lock();
            if registry
                .get(&transfer.key)
                .is_some_and(|slot| Arc::ptr_eq(&slot.transfer, transfer))
            {
                registry.remove(&transfer.key);
            }
        }
        let mut progress = transfer.progress.lock();
        if progress.shared
            && let Ok(done) = &result
        {
            let shared = done.file.data.try_share();
            debug_assert!(shared);
        }
        progress.phase = Phase::Complete(result);
        drop(progress);
        transfer.changed.notify_waiters();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if !matches!(self.transfer.progress.lock().phase, Phase::Complete(_)) {
            self.publish(Err(Error::network()));
        }
    }
}

enum Join {
    Start(Subscription, Worker),
    Follow(Subscription),
    Independent,
}

impl Downloader {
    fn subscribe(self: &Arc<Self>, key: Key, op: &Operation) -> Join {
        let mut registry = self.in_flight.lock();
        if let Some(slot) = registry.get_mut(&key) {
            let mut progress = slot.transfer.progress.lock();
            if !progress.share() {
                return Join::Independent;
            }
            slot.subscribers += 1;
            let member = (!matches!(progress.phase, Phase::Complete(_)))
                .then(|| slot.transfer.group.join(op.clone()));
            return Join::Follow(Subscription {
                dl: self.clone(),
                transfer: slot.transfer.clone(),
                member,
            });
        }
        let transfer = SharedDownload::new(key);
        let member = Some(transfer.group.join(op.clone()));
        registry.insert(
            key,
            Slot {
                transfer: transfer.clone(),
                subscribers: 1,
            },
        );
        Join::Start(
            Subscription {
                dl: self.clone(),
                transfer: transfer.clone(),
                member,
            },
            Worker {
                dl: self.clone(),
                transfer,
            },
        )
    }

    /// Share a single fetch and spool. If the sole reader has already
    /// reclaimed bytes, a late caller gets an independent transfer.
    pub async fn stream_shared(
        self: &Arc<Self>,
        source: Arc<Source>,
        maximum: u64,
        op: &Operation,
        started: &UnboundedSender<MediaFile>,
    ) -> Result<(Downloaded, SharedHold)> {
        if op.expired() {
            return Err(Error::timeout());
        }
        let key = Key {
            asset: source.asset.asset_id,
            maximum: limit(maximum, self.service.cfg.max_bytes),
            budgeted: op.is_budgeted(),
        };
        let subscription = match self.subscribe(key, op) {
            Join::Start(subscription, worker) => {
                tokio::spawn(worker.run(source));
                subscription
            }
            Join::Follow(subscription) => subscription,
            Join::Independent => {
                let done = self
                    .download(&source, op, maximum, false, Output::Stream(started))
                    .await?;
                return Ok((
                    done,
                    SharedHold {
                        _subscription: None,
                    },
                ));
            }
        };
        let done = subscription.wait(op, started).await?;
        Ok((
            done,
            SharedHold {
                _subscription: Some(subscription),
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, test_support};

    #[tokio::test]
    async fn cancellation_before_poll_and_old_waiters_cannot_retire_a_new_worker() {
        let service = test_support::service(Config::fixture(), "http://127.0.0.1").await;
        let dl = Downloader::new(service.clone()).unwrap();
        let op = Operation::default();
        let key = Key {
            asset: Uuid::new_v4(),
            maximum: 1000,
            budgeted: false,
        };
        let Join::Start(old, worker) = dl.subscribe(key, &op) else {
            panic!()
        };
        drop(worker);
        assert!(dl.in_flight.lock().is_empty());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(old.wait(&op, &tx).await.is_err());
        let Join::Start(current, worker) = dl.subscribe(key, &op) else {
            panic!()
        };
        drop(old);
        assert!(!worker.transfer.cancel.is_cancelled());
        assert_eq!(dl.in_flight.lock().len(), 1);
        drop(current);
        assert!(worker.transfer.cancel.is_cancelled());
        assert!(dl.in_flight.lock().is_empty());
        drop(worker);
        test_support::close(&service).await;
    }
}
