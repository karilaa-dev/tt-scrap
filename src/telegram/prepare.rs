use super::{
    Telegram,
    plan::{Item, Mode as DeliveryMode, Plan},
};
use crate::{
    Error, Result,
    download::{Batch, Downloaded, SharedHold},
    media::{MediaFile, Mode, PreparedImage},
    model::{Kind, Route},
    operation::Operation,
};
use futures_util::{StreamExt, TryStreamExt, stream};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::mpsc,
    time::{Instant, timeout, timeout_at},
};

const STILL_UPLOAD_RESERVE: Duration = Duration::from_secs(1);

fn motion_deadline(op: &Operation) -> Option<Instant> {
    let now = Instant::now();
    let limit = now + op.stall_limit(Duration::from_secs(10));
    let Some(deadline) = op.deadline else {
        return Some(limit);
    };
    let cutoff = deadline.checked_sub(STILL_UPLOAD_RESERVE)?;
    (cutoff > now).then_some(cutoff.min(limit))
}

#[derive(Clone)]
pub(super) struct Prepared {
    pub kind: Kind,
    pub file: MediaFile,
    pub motion: Option<MediaFile>,
    pub thumbnail: Option<MediaFile>,
    pub dimensions: Option<(u32, u32)>,
}

impl Prepared {
    fn new(
        kind: Kind,
        file: MediaFile,
        thumbnail: Option<PreparedImage>,
        dimensions: Option<(u32, u32)>,
    ) -> Self {
        // A platform cover can be a square crop of a portrait video. Compare
        // the actual JPEG after resizing, tolerating a single rounding pixel.
        let thumbnail = thumbnail
            .filter(|image| {
                kind != Kind::Video
                    || dimensions.is_some_and(|(w, h)| {
                        let (tw, th) = image.dimensions;
                        (u64::from(w) * u64::from(th)).abs_diff(u64::from(h) * u64::from(tw))
                            <= u64::from(w.max(h))
                    })
            })
            .map(|image| image.file);
        Self {
            kind,
            file,
            motion: None,
            thumbnail,
            dimensions,
        }
    }
}

fn jpeg_document(kind: Kind, document: bool, file: &MediaFile) -> bool {
    document && kind == Kind::Image && file.mime == "image/webp"
}

impl Telegram {
    pub(super) async fn prepare_streamed(
        &self,
        item: &Item,
        document: bool,
        op: &Operation,
        stream: &mpsc::UnboundedSender<Prepared>,
    ) -> Result<(Prepared, SharedHold)> {
        let kind = item.source.asset.kind;
        let max = self.item_limit(kind);
        let (tx, mut rx) = mpsc::unbounded_channel::<MediaFile>();
        let download = async {
            let result = self
                .dl
                .stream_shared(item.source.clone(), max, op, &tx)
                .await;
            drop(tx);
            result
        };
        let measure_video = kind == Kind::Video
            && !document
            && matches!(*item.source.route, Route::X(_) | Route::Pinterest(_));
        let announcements = async {
            let (first, thumb) = {
                let thumbnail = self.thumbnail(item, document, None);
                tokio::pin!(thumbnail);
                tokio::select! {
                    thumb = &mut thumbnail => (rx.recv().await, thumb),
                    file = rx.recv() => {
                        // The cover may be a full-resolution JPEG. Fetching and
                        // resizing it can take longer than the first MP4 bytes.
                        let wait = if measure_video {
                            op.stall_limit(self.dl.service.cfg.thumbnail_wait)
                        } else {
                            Duration::from_millis(50)
                        };
                        let grace = timeout(wait, &mut thumbnail).await;
                        (file, grace.ok().flatten())
                    }
                }
            };
            let mut next = first;
            while let Some(file) = next {
                if !jpeg_document(kind, document, &file) && !file.data.failed() {
                    // Inspect this attempt's own buffer. A retry may serve a
                    // different rendition.
                    let dimensions = if kind == Kind::Video && !document {
                        timeout(Duration::from_millis(150), file.data.preview_dimensions())
                            .await
                            .ok()
                            .flatten()
                    } else {
                        None
                    };
                    // A trailing MP4 transform can rotate the encoded rendition.
                    // Leave this attempt to finish_item if we cannot measure it yet.
                    if !measure_video || dimensions.is_some() {
                        let _ = stream.send(Prepared::new(kind, file, thumb.clone(), dimensions));
                    }
                }
                next = rx.recv().await;
            }
            Ok::<_, Error>(thumb)
        };
        let ((downloaded, hold), thumbnail) = tokio::try_join!(download, announcements)?;
        let prepared = self
            .finish_item(downloaded, thumbnail, kind, document)
            .await?;
        Ok((prepared, hold))
    }

    async fn prepare(
        &self,
        batch: &Batch<'_>,
        item: &Item,
        document: bool,
        op: &Operation,
    ) -> Result<Prepared> {
        let kind = item.source.asset.kind;
        let max = self.item_limit(kind);
        let download = batch.transfer(&item.source, op, max, false, None);
        let thumb =
            async { Ok::<_, Error>(self.thumbnail(item, document, Some((batch, op))).await) };
        let motion = async {
            let source = item.motion.as_ref()?;
            let max = match self.item_limit(Kind::Video) {
                0 => 10 << 20,
                limit => limit.min(10 << 20),
            };
            // An unavailable clip must not trigger whole-album recovery or
            // prevent a usable still from reaching Telegram.
            let optional = op.optional();
            let clip = timeout_at(
                motion_deadline(op)?,
                Box::pin(batch.transfer(source, &optional, max, false, None)),
            )
            .await
            .ok()?
            .ok()?;
            Some(clip.file)
        };
        let (downloaded, thumbnail, motion) =
            tokio::try_join!(download, thumb, async { Ok::<_, Error>(motion.await) })?;
        let mut prepared = self
            .finish_item(downloaded, thumbnail, kind, document)
            .await?;
        prepared.motion = motion;
        Ok(prepared)
    }

    fn item_limit(&self, kind: Kind) -> u64 {
        if kind == Kind::Image {
            0
        } else {
            self.dl.service.cfg.upload_max
        }
    }

    async fn finish_item(
        &self,
        downloaded: Downloaded,
        thumbnail: Option<PreparedImage>,
        kind: Kind,
        document: bool,
    ) -> Result<Prepared> {
        let mut file = downloaded.file;
        if kind == Kind::Image && !document {
            file = self.images.prepare(file, Mode::Photo).await?;
        } else if jpeg_document(kind, document, &file) {
            file = self
                .images
                .prepare(file, Mode::Document)
                .await
                .map_err(|_| {
                    Error::new(
                        "image_conversion_failed",
                        "Unsupported or corrupt Telegram document image",
                        502,
                    )
                })?;
        }
        let dimensions =
            (kind == Kind::Video && !document && downloaded.width > 0 && downloaded.height > 0)
                .then_some((downloaded.width, downloaded.height));
        Ok(Prepared::new(kind, file, thumbnail, dimensions))
    }

    pub(super) async fn prepare_all(&self, plan: &Plan, op: &Operation) -> Result<Vec<Prepared>> {
        let mut out = vec![None; plan.items.len()];
        let mut groups: Vec<(Arc<Route>, Vec<usize>)> = Vec::new();
        for (i, item) in plan.items.iter().enumerate() {
            let route = &item.source.route;
            if let Some((_, indices)) = groups.iter_mut().find(|(r, _)| Arc::ptr_eq(r, route)) {
                indices.push(i);
            } else {
                groups.push((route.clone(), vec![i]));
            }
        }
        for (route, indices) in groups {
            // Never hold more than one identity at once. Unordered completion
            // avoids head-of-line stalls, the index restores album order.
            let sources: Vec<&crate::model::Source> = indices
                .iter()
                .flat_map(|&i| {
                    let item = &plan.items[i];
                    std::iter::once(item.source.as_ref()).chain(item.motion.as_deref())
                })
                .collect();
            let mut batch = self.dl.batch_for_sources(route, &sources).await?;
            let group = loop {
                let lease = &batch;
                let result = stream::iter(indices.iter().copied())
                    .map(|i| async move {
                        self.prepare(
                            lease,
                            &plan.items[i],
                            plan.mode == DeliveryMode::Document,
                            op,
                        )
                        .await
                        .map(|v| (i, v))
                    })
                    .buffer_unordered(self.dl.service.cfg.preparation)
                    .try_collect::<Vec<_>>()
                    .await;
                if let std::ops::ControlFlow::Break(done) = batch.complete(result, op) {
                    break done?;
                }
            };
            for (i, item) in group {
                out[i] = Some(item);
            }
        }
        out.into_iter()
            .map(|v| v.ok_or_else(Error::internal))
            .collect()
    }
}
