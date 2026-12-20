use super::{
    Telegram,
    plan::{Item, Plan},
};
use crate::{
    Error, Result,
    download::Batch,
    media::{MediaFile, Mode},
    model::{Kind, Route},
    operation::Operation,
};
use futures_util::{StreamExt, TryStreamExt, stream};
use std::{sync::Arc, time::Duration};
use tokio::{sync::mpsc, time::timeout};

#[derive(Clone)]
pub(super) struct Prepared {
    pub kind: Kind,
    pub file: MediaFile,
    pub thumbnail: Option<MediaFile>,
    pub width: u32,
    pub height: u32,
}

fn jpeg_document(kind: Kind, document: bool, file: &MediaFile) -> bool {
    document && kind == Kind::Image && file.mime == "image/webp"
}

impl Telegram {
    async fn thumbnail(
        &self,
        batch: &Batch<'_>,
        item: &Item,
        document: bool,
        op: &Operation,
    ) -> Option<MediaFile> {
        let cfg = &self.dl.service.cfg;
        let cover = item.cover.as_ref()?;
        if document || item.source.asset.kind == Kind::Image || cfg.thumbnail_wait.is_zero() {
            return None;
        }
        let src = self
            .dl
            .service
            .assets
            .get(&cover.asset_id.to_string())
            .ok()?;
        timeout(cfg.thumbnail_wait, async {
            let op = op.optional();
            let mut file = batch.transfer(&src, &op, 0, false, None).await.ok()?.file;
            file.filename = format!("{}_thumbnail.jpg", item.source.asset.asset_id);
            self.images.prepare(file, Mode::Thumbnail).await.ok()
        })
        .await
        .ok()
        .flatten()
    }

    pub(super) async fn prepare(
        &self,
        batch: &Batch<'_>,
        item: &Item,
        document: bool,
        op: &Operation,
        stream: Option<&mpsc::UnboundedSender<Prepared>>,
    ) -> Result<Prepared> {
        let kind = item.source.asset.kind;
        let max = if kind == Kind::Image {
            0
        } else {
            self.dl.service.cfg.upload_max
        };
        let (tx, mut rx) = mpsc::unbounded_channel::<MediaFile>();
        let download = async {
            let result = batch
                .transfer(&item.source, op, max, false, stream.map(|_| &tx))
                .await;
            drop(tx);
            result
        };
        let announcements = async {
            let thumbnail = self.thumbnail(batch, item, document, op);
            tokio::pin!(thumbnail);
            // The cover gets a head start, then at most 50 ms of grace. Keep
            // polling the main transfer while the cover finishes.
            let (first, thumb) = tokio::select! {
                thumb = &mut thumbnail => (rx.recv().await, thumb),
                file = rx.recv() => {
                    let grace = timeout(Duration::from_millis(50), &mut thumbnail).await;
                    (file, grace.ok().flatten())
                }
            };
            if let Some(stream) = stream {
                let mut next = first;
                while let Some(file) = next {
                    if !jpeg_document(kind, document, &file) && !file.data.failed() {
                        let _ = stream.send(Prepared {
                            kind,
                            file,
                            thumbnail: thumb.clone(),
                            width: 0,
                            height: 0,
                        });
                    }
                    next = rx.recv().await;
                }
            }
            Ok::<_, Error>(thumb)
        };
        let (downloaded, thumbnail) = tokio::try_join!(download, announcements)?;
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
        Ok(Prepared {
            file,
            kind,
            thumbnail,
            width: downloaded.width,
            height: downloaded.height,
        })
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
            let mut batch = self.dl.batch(route).await?;
            let group = loop {
                let lease = &batch;
                let result = stream::iter(indices.iter().copied())
                    .map(|i| async move {
                        self.prepare(lease, &plan.items[i], plan.document, op, None)
                            .await
                            .map(|v| (i, v))
                    })
                    .buffer_unordered(self.dl.service.cfg.preparation)
                    .try_collect::<Vec<_>>()
                    .await;
                if let Some(done) = batch.complete(result, op) {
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
