use super::{Api, bounded};
use crate::{
    Error, Result,
    download::Downloaded,
    operation::{self, Operation, Progress, Terminal},
    spool::{Buffer, CHUNK},
    validation::Fields,
};
use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, HeaderValue, Method, StatusCode},
    response::Response,
};
use bytes::BytesMut;
use serde::Serialize;
use serde_json::{json, value::RawValue};
use std::{convert::Infallible, fmt::Write as _, io::Write as _, sync::Arc, time::Duration};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub(super) struct RequestLog {
    id: String,
    method: Method,
    pub(super) path: &'static str,
    start: Instant,
    stop: CancellationToken,
    wire: u16,
    bytes: u64,
    finished: bool,
}

impl RequestLog {
    pub fn new(
        id: &str,
        method: &Method,
        path: &str,
        start: Instant,
        stop: CancellationToken,
    ) -> Self {
        Self {
            id: id.into(),
            method: method.clone(),
            path: super::route_label(path),
            start,
            stop,
            wire: 0,
            bytes: 0,
            finished: false,
        }
    }
    fn finish(&mut self, status: u16, code: &str) {
        if self.finished {
            return;
        }
        self.finished = true;
        macro_rules! record {
            ($level:expr) => {
                tracing::event!(
                    $level,
                    request_id = %self.id,
                    method = %self.method,
                    path = %self.path,
                    status,
                    wire_status = self.wire,
                    duration_ms = self.start.elapsed().as_secs_f64() * 1000.,
                    bytes = self.bytes,
                    error_code = code,
                    "Request completed"
                )
            };
        }
        if status >= 500 {
            record!(tracing::Level::ERROR);
        } else if status == 499 {
            record!(tracing::Level::WARN);
        } else if self.path.starts_with("/health/") {
            record!(tracing::Level::DEBUG);
        } else {
            record!(tracing::Level::INFO);
        }
    }
}

impl Drop for RequestLog {
    fn drop(&mut self) {
        if !self.finished {
            if self.stop.is_cancelled() {
                self.finish(503, "service_shutting_down");
            } else {
                self.finish(499, "request_canceled");
            }
        }
    }
}

pub(super) struct Reply {
    status: u16,
    headers: HeaderMap,
    data: Bytes,
    file: Option<Buffer>,
    pub outcome: &'static str,
    code: &'static str,
    compact_json: bool,
}
impl Reply {
    pub fn empty(status: u16) -> Self {
        Self {
            status,
            headers: HeaderMap::with_capacity(6),
            data: Bytes::new(),
            file: None,
            outcome: "succeeded",
            code: "",
            compact_json: false,
        }
    }
    pub fn header(mut self, name: &'static str, value: &str) -> Result<Self> {
        self.headers.insert(
            name,
            HeaderValue::from_str(value).map_err(|_| Error::internal())?,
        );
        Ok(self)
    }
    pub fn bytes(status: u16, mime: &str, data: Bytes) -> Result<Self> {
        let mut reply = Self::empty(status);
        reply.headers.insert(
            "content-type",
            if mime == "application/json" {
                HeaderValue::from_static("application/json")
            } else {
                HeaderValue::from_str(mime).map_err(|_| Error::internal())?
            },
        );
        reply.data = data;
        Ok(reply)
    }
    pub fn static_json(status: u16, data: &'static [u8]) -> Self {
        let mut reply = Self::empty(status);
        reply
            .headers
            .insert("content-type", HeaderValue::from_static("application/json"));
        reply.data = Bytes::from_static(data);
        reply.compact_json = true;
        reply
    }
    pub fn json(status: u16, value: &impl Serialize) -> Result<Self> {
        let mut buf = Vec::with_capacity(512);
        serde_json::to_writer(&mut buf, value).map_err(|_| Error::internal())?;
        let mut reply = Self::empty(status);
        reply
            .headers
            .insert("content-type", HeaderValue::from_static("application/json"));
        reply.data = buf.into();
        reply.compact_json = true;
        Ok(reply)
    }
    pub fn html(data: &'static str) -> Result<Self> {
        let mut reply = Self::empty(200);
        reply.headers.insert(
            "content-type",
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        reply.data = Bytes::from_static(data.as_bytes());
        Ok(reply)
    }
    pub fn error(e: Error, id: &str) -> Self {
        let mut reply = Self::json(
            e.status,
            &json!({"error":{"code":e.code,"message":e.message,"request_id":id}}),
        )
        .expect("serializable error");
        reply.code = e.code;
        reply.outcome = if e.status == 499 {
            "canceled"
        } else {
            "failed"
        };
        reply
    }
    pub fn asset(download: Downloaded) -> Result<Self> {
        let hash = download.sha256.ok_or_else(Error::internal)?;
        let file = download.file;
        let name = file.filename.replace(['\r', '\n', '"', '\\'], "_");
        let mut result = Self::empty(200)
            .header("content-type", file.mime)?
            .header(
                "content-disposition",
                &format!("attachment; filename=\"{name}\""),
            )?
            .header("etag", &format!("\"{hash}\""))?
            .header("x-content-sha256", &hash)?
            .header("cache-control", "private, no-store")?;
        result.file = Some(file.data);
        Ok(result)
    }
    pub fn respond(mut self, op: &Operation, head: bool, mut log: RequestLog) -> Response {
        let status = self.status;
        let code = self.code;
        if let Some(t) = op.finish(status, self.outcome, code) {
            self.headers
                .insert(operation::ATTEMPT, HeaderValue::from(u16::from(t.attempt)));
            self.headers.insert(
                "x-tt-delivery-state",
                HeaderValue::from_static(t.delivery_state.name()),
            );
            self.headers.insert(
                "x-tt-safe-to-retry",
                HeaderValue::from_static(if t.safe_to_retry { "true" } else { "false" }),
            );
        }
        let size = self
            .file
            .as_ref()
            .and_then(Buffer::size)
            .unwrap_or(self.data.len() as u64);
        self.headers.insert("content-length", size.into());
        self.headers.insert("x-request-id", log.id.parse().unwrap());
        let mut timing = [0u8; 32];
        let mut cur = std::io::Cursor::new(&mut timing[..]);
        let _ = write!(
            cur,
            "app;dur={:.3}",
            log.start.elapsed().as_secs_f64() * 1000.
        );
        let timing_len = cur.position() as usize;
        self.headers.insert(
            "server-timing",
            HeaderValue::from_bytes(&timing[..timing_len]).unwrap(),
        );
        let body = if head {
            log.finish(status, code);
            Body::empty()
        } else if let Some(buffer) = self.file {
            log.wire = status;
            let deadline = Instant::now() + Duration::from_secs(300);
            Body::from_stream(async_stream::stream! {
                while log.bytes < size {
                    if Instant::now() >= deadline {
                        log.finish(504, "stream_timeout");
                        yield Err(Error::timeout());
                        break;
                    }
                    match buffer.next_chunk(log.bytes, CHUNK).await {
                        Ok(data) if !data.is_empty() => {
                            log.bytes += data.len() as u64;
                            if log.bytes == size {
                                log.wire = 0;
                                log.finish(status, code);
                            }
                            yield Ok::<_, Error>(data);
                        }
                        _ => {
                            log.finish(500, "internal_error");
                            yield Err(Error::internal());
                            break;
                        }
                    }
                }
            })
        } else {
            log.bytes = size;
            log.finish(status, code);
            Body::from(self.data)
        };
        let mut result = Response::new(body);
        *result.status_mut() =
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        *result.headers_mut() = self.headers;
        result
    }
}

fn progress_line(p: &Progress) -> Bytes {
    let mut out = BytesMut::with_capacity(96);
    let _ = writeln!(
        out,
        "{{\"type\":\"{}\",\"attempt\":{},\"max_attempts\":{},\"stage\":\"{}\"}}",
        p.kind, p.attempt, p.max_attempts, p.stage
    );
    out.freeze()
}

fn write_terminal_prefix(out: &mut BytesMut, t: &Terminal) {
    let _ = write!(
        out,
        "{{\"type\":\"{}\",\"attempt\":{},\"max_attempts\":{},\"status\":{},\"outcome\":\"{}\",\"error_code\":\"{}\",\"delivery_state\":\"{}\",\"safe_to_retry\":{},\"result\":",
        t.kind,
        t.attempt,
        t.max_attempts,
        t.status,
        t.outcome,
        t.error_code,
        t.delivery_state.name(),
        if t.safe_to_retry { "true" } else { "false" }
    );
}

// A Telegram response can be pretty-printed JSON. Keep one physical line
// per event while leaving compact responses borrowed and lossless.
fn terminal_line(terminal: Terminal, data: &[u8], compact_json: bool) -> Bytes {
    if compact_json {
        let mut out = BytesMut::with_capacity(192 + data.len());
        write_terminal_prefix(&mut out, &terminal);
        out.extend_from_slice(data);
        out.extend_from_slice(b"}\n");
        return out.freeze();
    }
    if !data.contains(&b'\n') && !data.contains(&b'\r') {
        if let Ok(raw) = serde_json::from_slice::<&RawValue>(data) {
            let trimmed = raw.get().as_bytes();
            let mut out = BytesMut::with_capacity(192 + trimmed.len());
            write_terminal_prefix(&mut out, &terminal);
            out.extend_from_slice(trimmed);
            out.extend_from_slice(b"}\n");
            return out.freeze();
        }
        let mut out = BytesMut::with_capacity(196);
        write_terminal_prefix(&mut out, &terminal);
        out.extend_from_slice(b"null}\n");
        return out.freeze();
    }
    let mut out = BytesMut::with_capacity(196 + data.len());
    write_terminal_prefix(&mut out, &terminal);
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(data) {
        let _ = serde_json::to_writer((&mut out).writer(), &value);
    } else {
        out.extend_from_slice(b"null");
    }
    out.extend_from_slice(b"}\n");
    out.freeze()
}

use bytes::BufMut as _;

pub(super) fn stream(
    api: Arc<Api>,
    path: String,
    fields: Fields,
    op: Operation,
    mut log: RequestLog,
) -> Response {
    let mut rx = op.observe();
    let request_id = log.id.clone();
    log.wire = 200;
    let body = Body::from_stream(async_stream::stream! {
        let work = bounded(&op, || api.execute(&path, fields, &op));
        tokio::pin!(work);
        let reply = loop {
            tokio::select! {
                biased;
                Some(progress) = rx.recv() => {
                    let data = progress_line(&progress);
                    log.bytes += data.len() as u64;
                    yield Ok::<_, Infallible>(data);
                    if let Some(tx) = progress.flushed {
                        let _ = tx.send(());
                    }
                }
                result = &mut work => {
                    break result.unwrap_or_else(|e| Reply::error(e, &log.id));
                }
            }
        };
        let terminal = op.finish(reply.status, reply.outcome, reply.code).expect("admitted budget");
        while let Ok(progress) = rx.try_recv() {
            let data = progress_line(&progress);
            log.bytes += data.len() as u64;
            yield Ok(data);
        }
        let data = terminal_line(terminal, &reply.data, reply.compact_json);
        log.bytes += data.len() as u64;
        log.finish(reply.status, reply.code);
        yield Ok(data);
    });
    Response::builder()
        .status(200)
        .header("content-type", operation::NDJSON)
        .header("cache-control", "no-store")
        .header("x-accel-buffering", "no")
        .header("x-request-id", request_id)
        .body(body)
        .expect("valid response headers")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operation::Delivery;

    #[test]
    fn one_terminal_line_for_pretty_or_malformed_json() {
        let terminal = || Terminal {
            kind: "terminal",
            attempt: 1,
            max_attempts: 3,
            status: 200,
            outcome: "succeeded",
            error_code: "",
            delivery_state: Delivery::Confirmed,
            safe_to_retry: false,
        };
        let line = terminal_line(
            terminal(),
            b"{\r\n   \"ok\": true,\n \"id\": 9007199254740993123456\n}",
            false,
        );
        assert_eq!(line.iter().filter(|v| **v == b'\n').count(), 1);
        let value: serde_json::Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(value["result"]["id"].to_string(), "9007199254740993123456");
        for raw in [b"{}".as_slice(), b"not json", b"{}{}"] {
            let data = terminal_line(terminal(), raw, false);
            let value: serde_json::Value = serde_json::from_slice(&data).unwrap();
            assert_eq!(value["result"].is_null(), raw != b"{}");
        }
    }
}
