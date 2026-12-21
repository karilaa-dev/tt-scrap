use super::*;
use futures_util::future::join_all;
use tokio::time::sleep_until;

const INTERVAL: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, Serialize)]
pub struct Preparation {
    pub state: &'static str,
    pub proxies: usize,
    pub target: usize,
    pub ready: usize,
    pub failed: usize,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
}

// The public Preparation is a snapshot. Only this phase is mutable, so an
// idle or running job cannot have a finish time or a stale failure count.
#[derive(Clone, Copy)]
pub(super) enum Phase {
    Idle,
    Running {
        started: DateTime<Utc>,
    },
    Completed {
        started: DateTime<Utc>,
        finished: DateTime<Utc>,
    },
    Failed {
        started: DateTime<Utc>,
        finished: DateTime<Utc>,
        failed: usize,
    },
}

impl Schedule {
    fn registered(&self) -> usize {
        self.slots.iter().filter(|slot| slot.registered).count()
    }

    fn status(&self) -> Preparation {
        let (state, started_at, finished_at, failed) = match self.preparation {
            Phase::Idle => ("idle", None, None, 0),
            Phase::Running { started } => ("running", Some(started), None, 0),
            Phase::Completed { started, finished } => {
                ("completed", Some(started), Some(finished), 0)
            }
            Phase::Failed {
                started,
                finished,
                failed,
            } => ("failed", Some(started), Some(finished), failed),
        };
        Preparation {
            state,
            started_at,
            finished_at,
            failed,
            proxies: self.proxies.len(),
            target: self.slots.len(),
            ready: self.registered(),
        }
    }

    fn begin_preparation(&mut self) -> bool {
        match self.preparation {
            Phase::Running { .. } => return false,
            Phase::Completed { .. } if self.registered() == self.slots.len() => return false,
            _ => {}
        }
        self.preparation = Phase::Running {
            started: Utc::now(),
        };
        true
    }
}

struct Run {
    pool: Arc<Pool>,
    finished: bool,
}

impl Run {
    async fn prepare(mut self) {
        let pool = &self.pool;
        let work = join_all((0..pool.shared.proxies.len()).map(|i| pool.prepare_proxy(i)));
        tokio::select! {
            _ = pool.shared.stopping.cancelled() => {}
            _ = work => self.finished = true,
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let pool = &self.pool;
        let mut s = pool.shared.schedule.lock();
        let Phase::Running { started } = s.preparation else {
            return;
        };
        let failed = s.slots.len() - s.registered();
        let finished = Utc::now();
        s.preparation = if self.finished && failed == 0 && pool.ready() {
            Phase::Completed { started, finished }
        } else {
            Phase::Failed {
                started,
                finished,
                failed,
            }
        };
        drop(s);
        pool.shared.prepared.notify_waiters();
    }
}

impl Pool {
    pub fn status(&self) -> Preparation {
        self.shared.schedule.lock().status()
    }

    pub fn start(self: &Arc<Self>) -> Result<Preparation> {
        let mut job = self.preparation.lock();
        let mut s = self.shared.schedule.lock();
        if !self.ready() {
            return Err(Error::unavailable("The identity pool is unavailable."));
        }
        let begin = s.begin_preparation();
        let status = s.status();
        drop(s);
        if begin {
            let run = Run {
                pool: self.clone(),
                finished: false,
            };
            *job = Some(tokio::spawn(run.prepare()));
        }
        Ok(status)
    }

    pub async fn prepare(self: &Arc<Self>) -> std::result::Result<(), &'static str> {
        self.start().map_err(|_| "identity pool unavailable")?;
        loop {
            let done = self.shared.prepared.notified();
            let phase = self.shared.schedule.lock().preparation;
            match phase {
                Phase::Running { .. } => done.await,
                Phase::Completed { .. } => return Ok(()),
                Phase::Idle | Phase::Failed { .. } => {
                    return Err(
                        "identity preparation failed; saved progress will be reused on retry",
                    );
                }
            }
        }
    }

    async fn prepare_proxy(&self, proxy: usize) {
        for index in proxy * SLOTS..(proxy + 1) * SLOTS {
            for _ in 0..3 {
                let (id, next) = {
                    let s = self.shared.schedule.lock();
                    let entry = &s.slots[index];
                    if entry.registered {
                        break;
                    }
                    (entry.id.to_string(), s.proxies[proxy].next_registration)
                };
                sleep_until(next).await;
                let result = timeout(self.shared.cfg.app_timeout, async {
                    let mut lease = loop {
                        let until = {
                            let s = self.shared.schedule.lock();
                            s.cooldown_until(&s.slots[index])
                        };
                        let delay = until.saturating_sub(Utc::now().timestamp_millis());
                        if delay > 0 {
                            tokio::time::sleep(Duration::from_millis(delay as u64)).await;
                        }
                        match self.acquire(Some(&id)).await {
                            Err(e) if e.status == 429 => continue,
                            result => break result?,
                        }
                    };
                    let result = lease.app.register().await;
                    if let Err(e) = &result {
                        lease.recover(e, &Operation::default());
                    }
                    lease.finish(result.as_ref().err());
                    result
                })
                .await;
                self.shared.schedule.lock().proxies[proxy].next_registration =
                    Instant::now() + INTERVAL;
                if matches!(result, Ok(Ok(()))) {
                    break;
                }
            }
        }
    }
}
