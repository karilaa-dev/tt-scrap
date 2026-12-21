//! Keep persistent HTTP clients connected between requests without giving a
//! slow client the entire keep-alive interval to finish sending its headers.
use axum::Router;
use hyper::{
    rt::{Sleep, Timer},
    server::conn::http1,
};
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use std::{
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    time,
};
use tokio_util::{io::InspectReader, sync::CancellationToken};

const HEADER: Duration = Duration::from_secs(5);
const IDLE: Duration = Duration::from_secs(90);
const WRITE_IDLE: Duration = Duration::from_secs(30);

pub async fn serve(
    io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    router: Router,
    drain: CancellationToken,
) {
    serve_with_write_idle(io, router, drain, WRITE_IDLE).await;
}

async fn serve_with_write_idle(
    io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    router: Router,
    drain: CancellationToken,
    write_idle: Duration,
) {
    let received = Arc::new(AtomicBool::new(false));
    let timer = HeaderTimer(received.clone());
    let io = WriteTimeoutIo::new(
        InspectReader::new(io, move |bytes| {
            if !bytes.is_empty() {
                received.store(true, Ordering::Relaxed);
            }
        }),
        write_idle,
    );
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

/// Abort connections whose response writes stay blocked past `limit`, preventing
/// slow or stalled HTTP consumers from pinning spool files indefinitely.
struct WriteTimeoutIo<T> {
    inner: T,
    limit: Duration,
    deadline: Option<Pin<Box<time::Sleep>>>,
}

impl<T> WriteTimeoutIo<T> {
    fn new(inner: T, limit: Duration) -> Self {
        Self {
            inner,
            limit,
            deadline: None,
        }
    }

    fn poll_stall(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let sleep = self
            .deadline
            .get_or_insert_with(|| Box::pin(time::sleep(self.limit)));
        if sleep.as_mut().poll(cx).is_ready() {
            self.deadline = None;
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP response write stalled",
            )));
        }
        Poll::Pending
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for WriteTimeoutIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for WriteTimeoutIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match Pin::new(&mut self.inner).poll_write(cx, buf) {
            Poll::Ready(res) => {
                self.deadline = None;
                Poll::Ready(res)
            }
            Poll::Pending => self.poll_stall(cx).map(|r| r.map(|()| 0)),
        }
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match Pin::new(&mut self.inner).poll_write_vectored(cx, bufs) {
            Poll::Ready(res) => {
                self.deadline = None;
                Poll::Ready(res)
            }
            Poll::Pending => self.poll_stall(cx).map(|r| r.map(|()| 0)),
        }
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.inner).poll_flush(cx) {
            Poll::Ready(res) => {
                self.deadline = None;
                Poll::Ready(res)
            }
            Poll::Pending => self.poll_stall(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.inner).poll_shutdown(cx) {
            Poll::Ready(res) => {
                self.deadline = None;
                Poll::Ready(res)
            }
            Poll::Pending => self.poll_stall(cx),
        }
    }
}

// Hyper starts the first header timer on accept and resets the same timer
// after a completed request. Only these subsequent requests may idle.
struct HeaderTimer(Arc<AtomicBool>);
enum HeaderPhase {
    Reading,
    KeepAlive,
}

struct Deadline {
    received: Arc<AtomicBool>,
    phase: HeaderPhase,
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
            phase: HeaderPhase::Reading,
            timer: Box::pin(time::sleep_until(deadline.into())),
        })
    }
    fn reset(&self, sleep: &mut Pin<Box<dyn Sleep>>, deadline: Instant) {
        let Some(mut d) = sleep.as_mut().downcast_mut_pin::<Deadline>() else {
            *sleep = self.sleep_until(deadline);
            return;
        };
        d.received.store(false, Ordering::Relaxed);
        d.phase = HeaderPhase::KeepAlive;
        d.timer.as_mut().reset(time::Instant::now() + IDLE);
    }
}
impl Sleep for Deadline {}
impl Future for Deadline {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if matches!(self.phase, HeaderPhase::KeepAlive) && self.received.load(Ordering::Relaxed) {
            self.phase = HeaderPhase::Reading;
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

    #[tokio::test(start_paused = true)]
    async fn stalled_response_writer_times_out_and_releases_connection() {
        let (mut client, server) = tokio::io::duplex(64);
        let app = Router::new().fallback(|| async { vec![b'x'; 4096] });
        let handle = tokio::spawn(serve_with_write_idle(
            server,
            app,
            CancellationToken::new(),
            Duration::from_secs(3),
        ));
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: fixture\r\n\r\n")
            .await
            .unwrap();
        // Let the server read the request and block writing into the full 64-byte duplex buffer.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        // Never drain the duplex buffer; the server write stalls and aborts at 3s.
        let before = time::Instant::now();
        handle.await.unwrap();
        assert_eq!(before.elapsed(), Duration::from_secs(3));
    }
}
