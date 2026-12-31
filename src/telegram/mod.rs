mod client;
mod plan;
mod prepare;
mod thumbnail;

use crate::{
    Error, Result,
    cache::Gate,
    download::Downloader,
    media::Processor,
    model::Kind,
    operation::Operation,
    platform::resolve::Platform,
    spool::Buffer,
    validation::{Fields, TelegramRequest},
};
pub use client::Response;
use client::{Call, Client, PendingReply, Upload};
use plan::{Mode, Plan};
use prepare::Prepared;
use serde_json::{Value, json};
use std::sync::Arc;
use thumbnail::Thumbnails;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub struct Telegram {
    dl: Arc<Downloader>,
    images: Processor,
    thumbnails: Arc<Thumbnails>,
    pipelines: Gate,
    client: Client,
}

#[derive(Clone, Copy, Default)]
enum Stage {
    #[default]
    Admission,
    Extraction,
    Preparation,
    Upload,
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::Admission => "admission",
            Self::Extraction => "extraction",
            Self::Preparation => "preparation",
            Self::Upload => "upload",
        }
    }
}

#[derive(Default)]
struct Event {
    stage: Stage,
    batches: usize,
    attempts: usize,
    succeeded: usize,
    telegram_status: u16,
    telegram_error: i64,
}
impl Event {
    fn record(&mut self, c: &Call) {
        if c.confirmed() {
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
                self.stage.name()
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

/// The upload future owns its gate permit. The matching buffer and tail
/// release must be replaced or dropped together on each download retry.
struct StreamingUpload<F> {
    buffer: Buffer,
    release: oneshot::Sender<()>,
    request: std::pin::Pin<Box<F>>,
}

async fn upload_response<'op, F: Future<Output = Result<PendingReply<'op>>>>(
    upload: &mut Option<StreamingUpload<F>>,
) -> Result<PendingReply<'op>> {
    match upload {
        Some(active) => active.request.as_mut().await,
        None => std::future::pending().await,
    }
}

impl Telegram {
    pub fn new(dl: Arc<Downloader>) -> Result<Self> {
        let cfg = &dl.service.cfg;
        Ok(Self {
            images: Processor::new(cfg),
            thumbnails: Thumbnails::new(),
            pipelines: Gate::new(cfg.pipelines, cfg.max_queue),
            client: Client::new(cfg.clone())?,
            dl,
        })
    }
    pub fn spawn_warmer(&self, shutdown: CancellationToken) {
        self.client.spawn_warmer(shutdown);
    }
    pub async fn deliver(
        &self,
        request: TelegramRequest,
        platform: Platform,
        op: &Operation,
    ) -> Result<Response> {
        let mut event = Event::default();
        let result = async {
            if self.dl.service.cfg.bot_token.is_empty() {
                return Err(Error::unavailable("Telegram delivery is not configured"));
            }
            let _permit = self.pipelines.acquire().await?;
            event.stage = Stage::Extraction;
            let plan = Plan::resolve(&self.dl.service, request, platform, op).await?;
            self.send(plan, op, &mut event).await
        }
        .await;
        event.log(&result);
        result
    }
    async fn send(&self, plan: Plan, op: &Operation, event: &mut Event) -> Result<Response> {
        event.stage = Stage::Preparation;
        event.batches = plan.items.len().div_ceil(10);
        if plan.items.len() == 1
            && (plan.mode == Mode::Document || plan.items[0].source.asset.kind != Kind::Image)
        {
            return self.streamed(plan, op, event).await;
        }
        let mut prepared = self.prepare_all(&plan, op).await?;
        let max = self.dl.service.cfg.upload_max;
        if max != 0 && prepared.iter().any(|v| v.file.size > max) {
            return Err(client::too_large());
        }
        event.stage = Stage::Upload;
        if prepared.len() == 1 {
            event.attempts += 1;
            let call = self
                .single(op, prepared.pop().unwrap(), plan.fields, plan.mode, None)
                .await?
                .accept();
            event.record(&call);
            return Response::collect(vec![call]);
        }
        self.albums(plan, prepared, op, event).await
    }

    async fn single<'op>(
        &self,
        op: &'op Operation,
        item: Prepared,
        mut fields: Fields,
        mode: Mode,
        hold: Option<oneshot::Receiver<()>>,
    ) -> Result<PendingReply<'op>> {
        let (field, method) = match (mode, item.kind) {
            (Mode::Document, _) => ("document", "sendDocument"),
            (Mode::Animation, _) => ("animation", "sendAnimation"),
            (Mode::Media, Kind::Video) => ("video", "sendVideo"),
            (Mode::Media, Kind::Audio) => ("audio", "sendAudio"),
            (Mode::Media, Kind::Image) if item.motion.is_some() => ("photo", "sendLivePhoto"),
            _ => ("photo", "sendPhoto"),
        };
        let name = format!("{field}_file");
        fields.insert(field.into(), json!(format!("attach://{name}")));
        let mut files = vec![Upload {
            field: name,
            file: item.file,
        }];
        if let Some(file) = item.motion {
            fields.insert("live_photo".into(), json!("attach://motion_file"));
            files.push(Upload {
                field: "motion_file".into(),
                file,
            });
        }
        if matches!(field, "video" | "animation")
            && let Some((width, height)) = item.dimensions
            && !fields.contains_key("width")
            && !fields.contains_key("height")
        {
            fields.insert("width".into(), json!(width));
            fields.insert("height".into(), json!(height));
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
        let download = self.prepare_streamed(item, plan.mode == Mode::Document, op, &tx);
        tokio::pin!(download);
        let mut upload = None;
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
                    let (release, hold) = oneshot::channel();
                    upload = Some(StreamingUpload {
                        buffer: start.file.data.clone(),
                        release,
                        request: Box::pin(self.single(
                            op, start, plan.fields.clone(), plan.mode, Some(hold),
                        )),
                    });
                }
                result = upload_response(&mut upload) => {
                    if upload.take().is_some_and(|active| active.buffer.failed()) {
                        continue;
                    }
                    event.stage = Stage::Upload;
                    event.attempts += 1;
                    // A confirmed reply requires the tail release below.
                    let call = result?.accept();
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
        event.stage = Stage::Upload;
        event.attempts += 1;
        // Filtering drops a superseded future (and its permit) before the
        // fallback request can queue behind it when concurrency is one.
        let call = match upload.filter(|u| u.buffer.same(&prepared.file.data)) {
            Some(active) => {
                let _ = active.release.send(());
                active.request.await?
            }
            None => {
                self.single(op, prepared, plan.fields, plan.mode, None)
                    .await?
            }
        }
        .accept();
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
        let mut items = prepared.into_iter().zip(plan.items);
        let mut calls = Vec::with_capacity(event.batches);
        while items.len() > 0 {
            let batch = calls.len();
            let n = batch_size(items.len());
            let mut uploads = Vec::with_capacity(n * 2);
            let mut payload = Vec::with_capacity(n);
            if batch != 0 {
                fields.remove("reply_parameters");
            }
            for (i, (item, planned)) in items.by_ref().take(n).enumerate() {
                let field = format!("media_{batch}_{i}");
                let kind = if plan.mode == Mode::Document {
                    "document"
                } else if item.motion.is_some() {
                    "live_photo"
                } else if item.kind == Kind::Image {
                    "photo"
                } else {
                    item.kind.name()
                };
                let mut value = Fields::new();
                value.insert("type".into(), json!(kind));
                if let Some(file) = item.motion {
                    let motion = format!("motion_{batch}_{i}");
                    value.insert("media".into(), json!(format!("attach://{motion}")));
                    value.insert("photo".into(), json!(format!("attach://{field}")));
                    uploads.push(Upload {
                        field: motion,
                        file,
                    });
                } else {
                    value.insert("media".into(), json!(format!("attach://{field}")));
                }
                if plan.mixed_media && batch == 0 && i == 0 {
                    value.extend(first.clone());
                }
                if plan.mode == Mode::Document {
                    value.insert("disable_content_type_detection".into(), detection.clone());
                } else if plan.mixed_media {
                    value.extend(all.clone());
                    if item.kind == Kind::Video {
                        value.insert("supports_streaming".into(), Value::Bool(true));
                        value.extend(video.clone());
                        if let Some(duration) = planned.duration {
                            value.insert("duration".into(), json!(duration));
                        }
                        if let Some((width, height)) = item.dimensions {
                            value.insert("width".into(), json!(width));
                            value.insert("height".into(), json!(height));
                        }
                    }
                }
                uploads.push(Upload {
                    field,
                    file: item.file,
                });
                if plan.mode != Mode::Document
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
                .await?
                .accept();
            event.record(&call);
            let ok = call.confirmed();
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
