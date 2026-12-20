//! Keep persistent HTTP clients connected between requests without giving a
//! slow client the entire keep-alive interval to finish sending its headers.
use axum::Router;
use hyper::{
    rt::{Sleep, Timer},
    server::conn::http1,
};
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time,
};
use tokio_util::{io::InspectReader, sync::CancellationToken};

const HEADER: Duration = Duration::from_secs(5);
const IDLE: Duration = Duration::from_secs(90);

pub async fn serve(
    io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    router: Router,
    drain: CancellationToken,
) {
    let received = Arc::new(AtomicBool::new(false));
    let timer = HeaderTimer(received.clone());
    let io = InspectReader::new(io, move |bytes| {
        if !bytes.is_empty() {
            received.store(true, Ordering::Relaxed);
        }
    });
    let connection = http1::Builder::new()
        .timer(timer)
        .header_read_timeout(HEADER)
        .max_header_size(32 * 1024)
        .serve_connection(TokioIo::new(io), TowerToHyperService::new(router));
    tokio::pin!(connection);
    tokio::select! {
        _ = &mut connection => {}
        _ = drain.cancelled() => {
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        }
    }
}

// Hyper starts the first header timer on accept and resets the same timer
// after a completed request. Only these subsequent requests may idle.
struct HeaderTimer(Arc<AtomicBool>);
struct Deadline {
    received: Arc<AtomicBool>,
    idle: bool,
    timer: Pin<Box<time::Sleep>>,
}

impl Timer for HeaderTimer {
    fn now(&self) -> Instant {
        time::Instant::now().into()
    }
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Sleep>> {
        self.sleep_until(self.now() + duration)
    }
    fn sleep_until(&self, deadline: Instant) -> Pin<Box<dyn Sleep>> {
        Box::pin(Deadline {
            received: self.0.clone(),
            idle: false,
            timer: Box::pin(time::sleep_until(deadline.into())),
        })
    }
    fn reset(&self, sleep: &mut Pin<Box<dyn Sleep>>, deadline: Instant) {
        let Some(mut d) = sleep.as_mut().downcast_mut_pin::<Deadline>() else {
            *sleep = self.sleep_until(deadline);
            return;
        };
        d.received.store(false, Ordering::Relaxed);
        d.idle = true;
        d.timer.as_mut().reset(time::Instant::now() + IDLE);
    }
}
impl Sleep for Deadline {}
impl Future for Deadline {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.idle && self.received.load(Ordering::Relaxed) {
            self.idle = false;
            self.timer.as_mut().reset(time::Instant::now() + HEADER);
        }
        self.timer.as_mut().poll(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    fn client() -> DuplexStream {
        let (client, server) = tokio::io::duplex(65536);
        let app = Router::new().fallback(|| async { "ready" });
        tokio::spawn(serve(server, app, CancellationToken::new()));
        client
    }
    async fn get(io: &mut DuplexStream) {
        io.write_all(b"GET / HTTP/1.1\r\nHost: fixture\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        while !response.ends_with(b"ready") {
            assert_ne!(io.read_buf(&mut response).await.unwrap(), 0);
        }
        assert!(response.starts_with(b"HTTP/1.1 200"));
    }
    async fn closes_after(io: &mut DuplexStream, expected: Duration) {
        let before = time::Instant::now();
        assert_eq!(io.read(&mut [0; 1]).await.unwrap(), 0);
        assert_eq!(before.elapsed(), expected);
    }
    #[tokio::test(start_paused = true)]
    async fn initial_headers_idle_reuse_and_partial_headers_have_separate_deadlines() {
        closes_after(&mut client(), HEADER).await;
        let mut io = client();
        get(&mut io).await;
        time::advance(Duration::from_secs(70)).await;
        get(&mut io).await;
        closes_after(&mut io, IDLE).await;
        let mut io = client();
        get(&mut io).await;
        time::advance(Duration::from_secs(40)).await;
        io.write_all(b"GET / HTTP/1.1\r\nHost:").await.unwrap();
        tokio::task::yield_now().await;
        time::advance(Duration::from_secs(3)).await;
        io.write_all(b" fixture").await.unwrap();
        closes_after(&mut io, Duration::from_secs(2)).await;
    }
}
