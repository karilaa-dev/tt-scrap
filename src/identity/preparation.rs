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

impl Preparation {
    pub(super) fn idle(proxies: usize) -> Self {
        Self {
            state: "idle",
            proxies,
            target: proxies * SLOTS,
            ready: 0,
            failed: 0,
            started_at: None,
            finished_at: None,
        }
    }
}

impl Schedule {
    fn status(&self) -> Preparation {
        let mut status = self.preparation.clone();
        status.ready = self.slots.iter().filter(|e| e.registered).count();
        status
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
        let current = s.status();
        if current.state == "running"
            || current.state == "completed" && current.ready == current.target
        {
            return Ok(current);
        }
        s.preparation = Preparation {
            state: "running",
            started_at: Some(Utc::now()),
            ..Preparation::idle(s.proxies.len())
        };
        let pool = self.clone();
        *job = Some(tokio::spawn(async move {
            let work = join_all((0..pool.shared.proxies.len()).map(|i| pool.prepare_proxy(i)));
            tokio::select! {
                _ = pool.shared.stopping.cancelled() => {}
                _ = work => {}
            }
            let mut s = pool.shared.schedule.lock();
            let status = s.status();
            s.preparation.failed = status.target - status.ready;
            s.preparation.state = if s.preparation.failed == 0 && pool.ready() {
                "completed"
            } else {
                "failed"
            };
            s.preparation.finished_at = Some(Utc::now());
            pool.shared.prepared.notify_waiters();
        }));
        Ok(s.status())
    }
    pub async fn prepare(self: &Arc<Self>) -> std::result::Result<(), &'static str> {
        let done = self.shared.prepared.notified();
        let status = self.start().map_err(|_| "identity pool unavailable")?;
        if status.state == "running" {
            done.await;
        }
        if self.status().state != "completed" {
            return Err("identity preparation failed; saved progress will be reused on retry");
        }
        Ok(())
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
                            s.slots[index]
                                .health
                                .cooldown_until
                                .max(s.proxies[proxy].health.cooldown_until)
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
