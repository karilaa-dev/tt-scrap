mod client;
mod plan;
mod prepare;

use crate::{
    Error, Result,
    cache::{Cache, Gate, UuidBuildHasher},
    download::Downloader,
    media::{MediaFile, Processor},
    model::{Kind, Post},
    operation::Operation,
    spool::Buffer,
    validation::{Fields, TelegramRequest},
};
pub use client::Response;
use client::{Call, Client, Upload};
use parking_lot::Mutex;
use plan::Plan;
use prepare::Prepared;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(super) type ThumbWatch = watch::Receiver<Option<Option<MediaFile>>>;

pub struct Telegram {
    dl: Arc<Downloader>,
    images: Processor,
    thumbnails: Cache<MediaFile, Uuid, UuidBuildHasher>,
    in_flight_thumbs: Mutex<HashMap<Uuid, ThumbWatch, UuidBuildHasher>>,
    prefetch_slots: Arc<Semaphore>,
    pipelines: Gate,
    client: Client,
}

#[derive(Default)]
struct Event {
    stage: &'static str,
    batches: usize,
    attempts: usize,
    succeeded: usize,
    telegram_status: u16,
    telegram_error: i64,
}
impl Event {
    fn record(&mut self, c: &Call) {
        if c.ok {
            self.succeeded += 1;
        } else {
            self.telegram_status = c.status;
            self.telegram_error = c.error_code;
        }
    }
    fn log(&self, result: &Result<Response>) {
        let outcome = match result {
            Ok(r) => r.outcome,
            Err(_) if self.succeeded > 0 => "partial",
            Err(_) => "failed",
        };
        let error_code = result.as_ref().err().map_or("", |e| e.code);
        tracing::info!(
            outcome,
            failed_stage = if outcome == "succeeded" {
                ""
            } else {
                self.stage
            },
            batches = self.batches,
            attempts = self.attempts,
            succeeded = self.succeeded,
            error_code,
            telegram_status = self.telegram_status,
            telegram_error_code = self.telegram_error,
            "Telegram delivery"
        );
    }
}

impl Telegram {
    pub fn new(dl: Arc<Downloader>) -> Result<Self> {
        let cfg = &dl.service.cfg;
        Ok(Self {
            images: Processor::new(cfg),
            thumbnails: Cache::with_hasher(256, UuidBuildHasher),
            in_flight_thumbs: Mutex::new(HashMap::with_hasher(UuidBuildHasher)),
            prefetch_slots: Arc::new(Semaphore::new(8)),
            pipelines: Gate::new(cfg.pipelines, cfg.max_queue),
            client: Client::new(cfg.clone())?,
            dl,
        })
    }
    pub fn spawn_warmer(&self, shutdown: CancellationToken) {
        self.client.spawn_warmer(shutdown);
    }
    pub fn prefetch_cover(self: &Arc<Self>, post: &Post, shutdown: &CancellationToken) {
        self.spawn_cover_prefetch(post, shutdown);
    }
    pub async fn deliver(
        &self,
        request: TelegramRequest,
        instagram: bool,
        op: &Operation,
    ) -> Result<Response> {
        let mut event = Event {
            stage: "admission",
            ..Default::default()
        };
        let result = async {
            if self.dl.service.cfg.bot_token.is_empty() {
                return Err(Error::unavailable("Telegram delivery is not configured"));
            }
            let _permit = self.pipelines.acquire().await?;
            event.stage = "extraction";
            let plan = Plan::resolve(&self.dl.service, request, instagram, op).await?;
            self.send(plan, op, &mut event).await
        }
        .await;
        event.log(&result);
        result
    }
    async fn send(&self, plan: Plan, op: &Operation, event: &mut Event) -> Result<Response> {
        event.stage = "preparation";
        event.batches = plan.items.len().div_ceil(10);
        if plan.items.len() == 1
            && (plan.document || plan.items[0].source.asset.kind != Kind::Image)
        {
            return self.streamed(plan, op, event).await;
        }
        let mut prepared = self.prepare_all(&plan, op).await?;
        let max = self.dl.service.cfg.upload_max;
        if max != 0 && prepared.iter().any(|v| v.file.size > max) {
            return Err(client::too_large());
        }
        event.stage = "upload";
        if prepared.len() == 1 {
            event.attempts += 1;
            let call = self
                .single(
                    op,
                    prepared.pop().unwrap(),
                    plan.fields,
                    plan.document,
                    None,
                )
                .await?;
            event.record(&call);
            return Response::collect(vec![call]);
        }
        self.albums(plan, prepared, op, event).await
    }

    async fn single(
        &self,
        op: &Operation,
        item: Prepared,
        mut fields: Fields,
        document: bool,
        hold: Option<oneshot::Receiver<()>>,
    ) -> Result<Call> {
        let (field, method) = match (document, item.kind) {
            (true, _) => ("document", "sendDocument"),
            (false, Kind::Video) => ("video", "sendVideo"),
            (false, Kind::Audio) => ("audio", "sendAudio"),
            _ => ("photo", "sendPhoto"),
        };
        let name = format!("{field}_file");
        fields.insert(field.into(), json!(format!("attach://{name}")));
        let mut files = vec![Upload {
            field: name,
            file: item.file,
        }];
        if field == "video"
            && item.width > 0
            && item.height > 0
            && !fields.contains_key("width")
            && !fields.contains_key("height")
        {
            fields.insert("width".into(), json!(item.width));
            fields.insert("height".into(), json!(item.height));
        }
        if let Some(thumb) = item.thumbnail {
            fields.insert("thumbnail".into(), json!("attach://thumbnail_file"));
            if field == "video" {
                fields.insert("cover".into(), json!("attach://thumbnail_file"));
            }
            files.push(Upload {
                field: "thumbnail_file".into(),
                file: thumb,
            });
        }
        self.client.call(op, method, fields, files, hold).await
    }

    async fn streamed(&self, plan: Plan, op: &Operation, event: &mut Event) -> Result<Response> {
        let item = &plan.items[0];
        let (tx, mut rx) = mpsc::unbounded_channel::<Prepared>();
        let download = self.prepare_streamed(item, plan.document, op, &tx);
        tokio::pin!(download);
        let mut upload = None;
        let mut current: Option<(Buffer, oneshot::Sender<()>)> = None;
        let (prepared, _shared_hold) = loop {
            tokio::select! {
                biased;
                Some(start) = rx.recv() => {
                    if start.file.data.failed() {
                        continue;
                    }
                    // Release the previous attempt's upload future and permit
                    // before creating the replacement upload.
                    drop(upload.take());
                    drop(current.take());
                    let (release, hold) = oneshot::channel();
                    current = Some((start.file.data.clone(), release));
                    upload = Some(Box::pin(self.single(
                        op, start, plan.fields.clone(), plan.document, Some(hold),
                    )));
                }
                result = async { upload.as_mut().unwrap().await }, if upload.is_some() => {
                    if current.as_ref().is_some_and(|(buffer, _)| buffer.failed()) {
                        upload = None;
                        current = None;
                        continue;
                    }
                    event.stage = "upload";
                    event.attempts += 1;
                    let call = result?;
                    if call.ok {
                        return Err(Error::new(
                            "telegram_network_error",
                            "Telegram responded before upload verification completed",
                            502,
                        ));
                    }
                    event.record(&call);
                    return Response::collect(vec![call]);
                }
                result = &mut download => break result?,
            }
        };
        // The shared download task has already dropped its batch (identity and
        // transfer permits) before publishing `done`. `_shared_hold` keeps the
        // already-resident buffer shareable for staggered burst callers until
        // this upload finishes, then drops it immediately.
        event.stage = "upload";
        event.attempts += 1;
        let matched = match (current, upload) {
            (Some((buffer, release)), Some(task)) if buffer.same(&prepared.file.data) => {
                Some((release, task))
            }
            (stale_current, stale_upload) => {
                // Drop any superseded streaming upload and its permit before
                // starting a fallback upload so TELEGRAM_UPLOAD_CONCURRENCY=1
                // cannot deadlock waiting on itself.
                drop(stale_current);
                drop(stale_upload);
                None
            }
        };
        let call = match matched {
            Some((release, task)) => {
                let _ = release.send(());
                task.await?
            }
            None => {
                self.single(op, prepared, plan.fields.clone(), plan.document, None)
                    .await?
            }
        };
        event.record(&call);
        Response::collect(vec![call])
    }

    async fn albums(
        &self,
        plan: Plan,
        prepared: Vec<Prepared>,
        op: &Operation,
        event: &mut Event,
    ) -> Result<Response> {
        let mut fields = plan.fields;
        let first = take(
            &mut fields,
            &[
                "caption",
                "caption_entities",
                "parse_mode",
                "show_caption_above_media",
            ],
        );
        let all = take(&mut fields, &["has_spoiler"]);
        let video = take(&mut fields, &["start_timestamp", "supports_streaming"]);
        let detection = fields
            .remove("disable_content_type_detection")
            .unwrap_or(Value::Bool(true));
        let mut items = VecDeque::from(prepared);
        let mut calls = Vec::with_capacity(event.batches);
        while !items.is_empty() {
            let batch = calls.len();
            let n = batch_size(items.len());
            let mut uploads = Vec::with_capacity(n * 2);
            let mut payload = Vec::with_capacity(n);
            if batch != 0 {
                fields.remove("reply_parameters");
            }
            for (i, item) in items.drain(..n).enumerate() {
                let field = format!("media_{batch}_{i}");
                let kind = if plan.document {
                    "document"
                } else if item.kind == Kind::Image {
                    "photo"
                } else {
                    item.kind.name()
                };
                let mut value = Fields::new();
                value.insert("type".into(), json!(kind));
                value.insert("media".into(), json!(format!("attach://{field}")));
                if plan.instagram && batch == 0 && i == 0 {
                    value.extend(first.clone());
                }
                if plan.document {
                    value.insert("disable_content_type_detection".into(), detection.clone());
                } else if plan.instagram {
                    value.extend(all.clone());
                    if item.kind == Kind::Video {
                        value.insert("supports_streaming".into(), Value::Bool(true));
                        value.extend(video.clone());
                    }
                }
                uploads.push(Upload {
                    field,
                    file: item.file,
                });
                if !plan.document
                    && let Some(file) = item.thumbnail
                {
                    let name = format!("thumbnail_{batch}_{i}");
                    let reference = json!(format!("attach://{name}"));
                    value.insert("thumbnail".into(), reference.clone());
                    value.insert("cover".into(), reference);
                    uploads.push(Upload { field: name, file });
                }
                payload.push(Value::Object(value));
            }
            let mut parameters = fields.clone();
            parameters.insert("media".into(), Value::Array(payload));
            event.attempts += 1;
            let call = self
                .client
                .call(op, "sendMediaGroup", parameters, uploads, None)
                .await?;
            event.record(&call);
            let ok = call.ok;
            calls.push(call);
            if !ok {
                break;
            }
        }
        Response::collect(calls)
    }
}
fn take(fields: &mut Fields, keys: &[&str]) -> Fields {
    keys.iter()
        .filter_map(|&key| fields.remove(key).map(|v| (key.into(), v)))
        .collect()
}
fn batch_size(n: usize) -> usize {
    if n == 11 { 9 } else { n.min(10) }
}
#[cfg(test)]
mod tests;
