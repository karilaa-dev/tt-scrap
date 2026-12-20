use crate::{
    Config, Error, Result, cache::Gate, media::MediaFile, net, operation::Operation, spool::CHUNK,
    validation::Fields,
};
use bytes::{Bytes, BytesMut};
use futures_util::Stream;
use reqwest::Body;
use serde_json::{Value, json};
use std::{fmt::Write, sync::Arc};
use tokio::{sync::oneshot, time::timeout};
use uuid::Uuid;

const HOLD: u64 = 64 << 10;
const RESPONSE_LIMIT: usize = 8 << 20;

pub(super) struct Client {
    cfg: Arc<Config>,
    http: reqwest::Client,
    gate: Gate,
}
pub(super) struct Upload {
    pub field: String,
    pub file: MediaFile,
}
pub(super) struct Call {
    pub method: &'static str,
    pub status: u16,
    pub body: Bytes,
    pub mime: String,
    pub value: Value,
    pub ok: bool,
}

pub struct Response {
    pub method: Option<&'static str>,
    pub status: u16,
    pub body: Bytes,
    pub mime: String,
    pub outcome: &'static str,
}
impl Response {
    pub(super) fn collect(mut calls: Vec<Call>) -> Result<Self> {
        if calls.is_empty() {
            return Err(Error::internal());
        }
        if calls.len() == 1 {
            let call = calls.pop().unwrap();
            return Ok(Self {
                method: Some(call.method),
                status: call.status,
                body: call.body,
                mime: call.mime,
                outcome: if call.ok { "succeeded" } else { "rejected" },
            });
        }
        let ok = calls.iter().all(|c| c.ok);
        let partial = !ok && calls.iter().any(|c| c.ok);
        let results = calls
            .into_iter()
            .map(|c| json!({"method":c.method,"status_code":c.status,"response":c.value}))
            .collect::<Vec<_>>();
        let data = json!({"ok":ok,"partial":partial,"deliveries":results});
        Ok(Self {
            method: None,
            status: if ok { 200 } else { 207 },
            mime: "application/json".into(),
            body: data.to_string().into(),
            outcome: if ok {
                "succeeded"
            } else if partial {
                "partial"
            } else {
                "rejected"
            },
        })
    }
}

pub(super) fn too_large() -> Error {
    Error::new(
        "asset_too_large",
        "Telegram upload exceeds TELEGRAM_UPLOAD_MAX_MB",
        413,
    )
}
fn failed(msg: &'static str) -> Error {
    Error::new("telegram_network_error", msg, 502)
}
fn timed_out() -> Error {
    Error::new("telegram_timeout", "Telegram upload timed out", 504)
}

impl Client {
    pub fn new(cfg: Arc<Config>) -> Result<Self> {
        let http = net::client("", cfg.uploads.max(20))?;
        Ok(Self {
            http,
            gate: Gate::new(cfg.uploads, cfg.max_queue),
            cfg,
        })
    }
    pub async fn call(
        &self,
        op: &Operation,
        method: &'static str,
        fields: Fields,
        uploads: Vec<Upload>,
        hold: Option<oneshot::Receiver<()>>,
    ) -> Result<Call> {
        if self.cfg.bot_token.is_empty() {
            return Err(Error::unavailable("Telegram delivery is not configured"));
        }
        if self.cfg.upload_max > 0 && uploads.iter().any(|u| u.file.size > self.cfg.upload_max) {
            return Err(too_large());
        }
        let _permit = self.gate.acquire().await?;
        timeout(self.cfg.upload_timeout, async {
            let streamed = hold.is_some();
            let multipart = Multipart::new(fields, uploads)?;
            let url = format!(
                "{}/bot{}/{}",
                self.cfg.telegram_url, self.cfg.bot_token, method
            );
            let request = self
                .http
                .post(url)
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={}", multipart.boundary),
                )
                .header("content-length", multipart.size)
                .body(Body::wrap_stream(multipart.stream(hold, op.clone())))
                .build()
                .map_err(|_| failed("Telegram upload failed before a response"))?;
            if !streamed {
                op.commit().await?;
            }
            op.start_upload();
            let mut response = self.http.execute(request).await.map_err(|e| {
                if e.is_timeout() {
                    timed_out()
                } else {
                    failed("Telegram upload failed before a response")
                }
            })?;
            let status = response.status().as_u16();
            let mime = response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .filter(|s| !s.is_empty())
                .unwrap_or("application/json")
                .to_owned();
            let mut data = BytesMut::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| failed("Telegram response could not be read"))?
            {
                if chunk.len() > RESPONSE_LIMIT - data.len() {
                    return Err(failed("Telegram response exceeds size limit"));
                }
                data.extend_from_slice(&chunk);
            }
            let body = data.freeze();
            let value = match serde_json::from_slice::<Value>(&body) {
                Ok(Value::Number(_) | Value::Bool(_)) | Err(_) => {
                    Value::String(String::from_utf8_lossy(&body).into_owned())
                }
                Ok(v) => v,
            };
            let ok = (200..300).contains(&status) && value["ok"] == true;
            if ok {
                op.confirm();
            } else if status < 500
                && value["ok"] == false
                && value["error_code"]
                    .as_i64()
                    .is_some_and(|n| (400..500).contains(&n))
            {
                op.reject();
            }
            Ok(Call {
                method,
                status,
                body,
                mime,
                value,
                ok,
            })
        })
        .await
        .map_err(|_| timed_out())?
    }
}

fn quoted(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n', '\0'], "_")
}
struct Multipart {
    boundary: String,
    size: u64,
    parts: Vec<(Bytes, MediaFile)>,
    tail: Bytes,
}

impl Multipart {
    fn new(fields: Fields, uploads: Vec<Upload>) -> Result<Self> {
        let boundary = format!("tt-scrap-{}", Uuid::new_v4().simple());
        let mut headers = String::new();
        for (key, value) in fields {
            if value.is_null() || uploads.iter().any(|u| u.field == key) {
                continue;
            }
            let text = if let Value::String(s) = value {
                s
            } else {
                value.to_string()
            };
            write!(
                headers,
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{text}\r\n",
                quoted(&key)
            )
            .unwrap();
        }
        let mut size = 0u64;
        let mut parts = Vec::with_capacity(uploads.len());
        for Upload { field, file } in uploads {
            if file.data.size() != Some(file.size) {
                return Err(Error::internal());
            }
            write!(
                headers,
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
                quoted(&field),
                quoted(&file.filename),
                file.mime,
            ).unwrap();
            size = size
                .checked_add(headers.len() as u64)
                .and_then(|s| s.checked_add(file.size))
                .ok_or_else(too_large)?;
            parts.push((Bytes::from(headers), file));
            headers = String::from("\r\n");
        }
        write!(headers, "--{boundary}--\r\n").unwrap();
        size = size
            .checked_add(headers.len() as u64)
            .ok_or_else(too_large)?;
        Ok(Self {
            boundary,
            size,
            parts,
            tail: headers.into(),
        })
    }
    fn stream(
        self,
        mut hold: Option<oneshot::Receiver<()>>,
        op: Operation,
    ) -> impl Stream<Item = Result<Bytes>> + Send + 'static {
        async_stream::try_stream! {
            for (headers, file) in self.parts {
                yield headers;
                let mut offset = 0;
                let before = if hold.is_some() {
                    file.size.saturating_sub(HOLD)
                } else {
                    file.size
                };
                for end in [before, file.size] {
                    while offset < end {
                        let size = (end - offset).min(CHUNK as u64) as usize;
                        let chunk = file.data.chunk(offset, size).await?;
                        if chunk.is_empty() {
                            Err(Error::network())?;
                        }
                        offset += chunk.len() as u64;
                        yield chunk;
                    }
                    if let Some(release) = hold.take() {
                        release.await.map_err(|_| Error::network())?;
                        file.data.verified().await?;
                        // Commit only when the client is actually polling the
                        // verified tail. A queued or canceled upload cannot
                        // have delivered this file.
                        op.commit().await?;
                    }
                }
            }
            yield self.tail;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spool::Buffer;
    use futures_util::StreamExt;
    #[tokio::test]
    async fn exact_length_and_last_block_barrier() {
        let data = Buffer::from_bytes(vec![42; HOLD as usize + 19]);
        let params = json!({"chat_id":-123,"custom":[1,2],"file":"ignored","ignore":null});
        let multipart = Multipart::new(
            params.as_object().unwrap().clone(),
            vec![Upload {
                field: "file".into(),
                file: MediaFile {
                    data,
                    filename: "a\r\n\"b.jpg".into(),
                    mime: "image/jpeg",
                    size: HOLD + 19,
                },
            }],
        )
        .unwrap();
        let size = multipart.size;
        let (tx, rx) = oneshot::channel();
        let mut stream = Box::pin(multipart.stream(Some(rx), Operation::default()));
        let header = stream.next().await.unwrap().unwrap();
        let s = std::str::from_utf8(&header).unwrap();
        assert!(
            s.contains("a__\\\"b.jpg")
                && !s.contains("ignored")
                && s.contains("-123")
                && s.contains("[1,2]")
        );
        let first = stream.next().await.unwrap().unwrap();
        assert_eq!(first.len(), 19);
        assert!(futures_util::poll!(stream.next()).is_pending());
        tx.send(()).unwrap();
        let mut count = header.len() + first.len();
        while let Some(v) = stream.next().await {
            count += v.unwrap().len();
        }
        assert_eq!(count as u64, size);
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod behavior;
