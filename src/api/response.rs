use super::{Api, bounded};
use crate::{
    Error, Result,
    download::Downloaded,
    endpoint::{Action, Endpoint},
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

#[derive(Clone, Copy)]
enum ResponsePhase {
    Pending,
    Asset(u16),
    Ndjson,
    Finished,
}

pub(super) struct RequestLog {
    id: String,
    method: Method,
    pub(super) path: &'static str,
    start: Instant,
    stop: CancellationToken,
    phase: ResponsePhase,
    bytes: u64,
}

impl RequestLog {
    pub fn new(
        id: &str,
        method: &Method,
        endpoint: Endpoint<'_>,
        start: Instant,
        stop: CancellationToken,
    ) -> Self {
        Self {
            id: id.into(),
            method: method.clone(),
            path: endpoint.label(),
            start,
            stop,
            phase: ResponsePhase::Pending,
            bytes: 0,
        }
    }
    fn finish(&mut self, status: u16, code: &str) {
        let wire = match std::mem::replace(&mut self.phase, ResponsePhase::Finished) {
            ResponsePhase::Pending => 0,
            ResponsePhase::Asset(original) if original == status => 0,
            ResponsePhase::Asset(original) => original,
            ResponsePhase::Ndjson => 200,
            ResponsePhase::Finished => return,
        };
        macro_rules! record {
            ($level:expr) => {
                tracing::event!(
                    $level,
                    request_id = %self.id,
                    method = %self.method,
                    path = %self.path,
                    status,
                    wire_status = wire,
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
        if !matches!(self.phase, ResponsePhase::Finished) {
            if self.stop.is_cancelled() {
                self.finish(503, "service_shutting_down");
            } else {
                self.finish(499, "request_canceled");
            }
        }
    }
}

enum Payload {
    // Locally serialized JSON can be appended to a terminal line as is.
    CompactJson(Bytes),
    Bytes(Bytes),
    Asset(Buffer),
}

impl Payload {
    fn len(&self) -> u64 {
        match self {
            Self::CompactJson(data) | Self::Bytes(data) => data.len() as u64,
            Self::Asset(file) => file.size().unwrap_or_default(),
        }
    }
}

pub(super) struct Reply {
    status: u16,
    headers: HeaderMap,
    payload: Payload,
    pub outcome: &'static str,
    code: &'static str,
}
impl Reply {
    pub fn empty(status: u16) -> Self {
        Self {
            status,
            headers: HeaderMap::with_capacity(6),
            payload: Payload::Bytes(Bytes::new()),
            outcome: "succeeded",
            code: "",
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
        reply.payload = Payload::Bytes(data);
        Ok(reply)
    }
    pub fn static_json(status: u16, data: &'static [u8]) -> Self {
        let mut reply = Self::empty(status);
        reply
            .headers
            .insert("content-type", HeaderValue::from_static("application/json"));
        reply.payload = Payload::CompactJson(Bytes::from_static(data));
        reply
    }
    pub fn json(status: u16, value: &impl Serialize) -> Result<Self> {
        let mut buf = Vec::with_capacity(512);
        serde_json::to_writer(&mut buf, value).map_err(|_| Error::internal())?;
        let mut reply = Self::empty(status);
        reply
            .headers
            .insert("content-type", HeaderValue::from_static("application/json"));
        reply.payload = Payload::CompactJson(buf.into());
        Ok(reply)
    }
    pub fn html(data: &'static str) -> Result<Self> {
        let mut reply = Self::empty(200);
        reply.headers.insert(
            "content-type",
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        reply.payload = Payload::Bytes(Bytes::from_static(data.as_bytes()));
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
        result.payload = Payload::Asset(file.data);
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
        let size = self.payload.len();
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
        let body = match self.payload {
            _ if head => {
                log.finish(status, code);
                Body::empty()
            }
            Payload::CompactJson(data) | Payload::Bytes(data) => {
                log.bytes = size;
                log.finish(status, code);
                Body::from(data)
            }
            Payload::Asset(buffer) => {
                log.phase = ResponsePhase::Asset(status);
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
            }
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
    action: Action,
    fields: Fields,
    op: Operation,
    mut log: RequestLog,
) -> Response {
    let mut rx = op.observe();
    let request_id = log.id.clone();
    log.phase = ResponsePhase::Ndjson;
    let body = Body::from_stream(async_stream::stream! {
        let work = bounded(&op, || api.execute(action, fields, &op));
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
        let data = match reply.payload {
            Payload::CompactJson(data) => terminal_line(terminal, &data, true),
            Payload::Bytes(data) => terminal_line(terminal, &data, false),
            // Downloads are never admitted as NDJSON.
            Payload::Asset(_) => terminal_line(terminal, b"null", true),
        };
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

    #[tokio::test]
    async fn documented_traces_match_the_live_ledger_and_wire_encoder() {
        use serde_json::Value;
        const SUCCESS: &str = include_str!("../../docs/fixtures/operation-success.ndjson");
        const TIMEOUT: &str = include_str!("../../docs/fixtures/operation-timeout.ndjson");
        const UNKNOWN: &str = include_str!("../../docs/fixtures/operation-unknown.ndjson");
        const REJECTED: &str = include_str!("../../docs/fixtures/operation-rejected.ndjson");
        const PARTIAL: &str = include_str!("../../docs/fixtures/operation-partial.ndjson");
        for (trace, status, outcome, code) in [
            (SUCCESS, 200, "succeeded", ""),
            (TIMEOUT, 504, "failed", "upstream_timeout"),
            (UNKNOWN, 502, "failed", "telegram_network_error"),
            (REJECTED, 400, "rejected", ""),
            (PARTIAL, 207, "partial", ""),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("x-tt-operation-budget-ms", "14000".parse().unwrap());
            if trace == TIMEOUT {
                headers.insert(operation::ATTEMPT, "2".parse().unwrap());
            }
            let op = Operation::parse(&headers, "/v1/tiktok/telegram-deliveries", Instant::now())
                .unwrap();
            let mut rx = op.observe();
            let send = async {
                op.start_upload();
                if matches!(trace, SUCCESS | TIMEOUT) {
                    assert!(op.retry("media"));
                }
                if trace != TIMEOUT {
                    op.commit().await.unwrap();
                }
                if matches!(trace, SUCCESS | PARTIAL) {
                    op.confirm();
                }
                if trace == PARTIAL {
                    op.commit().await.unwrap();
                }
                if matches!(trace, REJECTED | PARTIAL) {
                    op.reject();
                }
                op.finish(status, outcome, code).unwrap()
            };
            let receive = async {
                let mut frames = Vec::<Value>::new();
                while let Some(event) = rx.recv().await {
                    frames.push(serde_json::from_slice(&progress_line(&event)).unwrap());
                    if let Some(ack) = event.flushed {
                        ack.send(()).unwrap();
                    }
                }
                frames
            };
            let (terminal, mut actual) = tokio::join!(send, receive);
            let expected: Vec<Value> = trace
                .lines()
                .map(|s| serde_json::from_str(s).unwrap())
                .collect();
            let result = serde_json::to_vec(&expected.last().unwrap()["result"]).unwrap();
            let line = terminal_line(terminal, &result, false);
            actual.push(serde_json::from_slice(&line).unwrap());
            assert_eq!(actual, expected);
        }
    }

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
