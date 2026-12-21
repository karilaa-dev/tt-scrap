use super::{
    Telegram,
    plan::{Item, Plan},
};
use crate::{
    Error, Result,
    download::{Batch, SharedHold},
    media::{MediaFile, Mode},
    model::{Asset, Details, Kind, Post, Route},
    operation::Operation,
};
use futures_util::{StreamExt, TryStreamExt, stream};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const COVER_PREFETCH_LIMIT: usize = 10 << 20;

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

fn prefetch_cover_asset(post: &Post) -> Option<&Arc<Asset>> {
    match &post.details {
        Details::TikTok { .. } => post.cover.as_ref(),
        Details::Instagram { media, .. } => media
            .first()
            .and_then(|m| m.thumbnail.as_ref())
            .or(post.cover.as_ref()),
    }
}

impl Telegram {
    pub(super) fn spawn_cover_prefetch(
        self: &Arc<Self>,
        post: &Post,
        shutdown: &CancellationToken,
    ) {
        let cfg = &self.dl.service.cfg;
        if post.content_type != "video" || cfg.bot_token.is_empty() || cfg.thumbnail_wait.is_zero()
        {
            return;
        }
        let Some(cover) = prefetch_cover_asset(post) else {
            return;
        };
        let cover_id = cover.asset_id;
        if self.thumbnails.get(&cover_id).is_some() {
            return;
        }
        let Ok(src) = self.dl.service.assets.get_id(cover_id) else {
            return;
        };
        let Ok(permit) = self.prefetch_slots.clone().try_acquire_owned() else {
            return;
        };
        let tx = {
            let mut in_flight = self.in_flight_thumbs.lock();
            if in_flight.contains_key(&cover_id) {
                return;
            }
            let (tx, rx) = watch::channel(None);
            in_flight.insert(cover_id, rx);
            tx
        };
        let tg = self.clone();
        let expires_at = cover.expires_at;
        let stop = shutdown.clone();
        tokio::spawn(async move {
            struct Guard {
                tg: Arc<Telegram>,
                id: Uuid,
                tx: watch::Sender<Option<Option<MediaFile>>>,
                result: Option<MediaFile>,
                _permit: tokio::sync::OwnedSemaphorePermit,
            }
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.tg.in_flight_thumbs.lock().remove(&self.id);
                    let _ = self.tx.send(Some(self.result.take()));
                }
            }
            let mut guard = Guard {
                tg: tg.clone(),
                id: cover_id,
                tx,
                result: None,
                _permit: permit,
            };
            let wait = tg.dl.service.cfg.thumbnail_wait;
            let prepared = tokio::select! {
                _ = stop.cancelled() => None,
                res = async {
                    let file = tg.dl.fetch_cover(&src, COVER_PREFETCH_LIMIT, wait).await?;
                    tg.images.prepare(file, Mode::Thumbnail).await.ok()
                } => res,
            };
            if let Some(prepared) = prepared {
                if let Ok(ttl) = (expires_at - chrono::Utc::now()).to_std() {
                    let until = tokio::time::Instant::now() + ttl.min(tg.dl.service.cfg.cache_ttl);
                    tg.thumbnails
                        .insert_key(cover_id, Arc::new(prepared.clone()), until);
                }
                guard.result = Some(prepared);
            }
        });
    }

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
        let target_name = || {
            let mut s = String::with_capacity(50);
            let mut buf = [0u8; 36];
            s.push_str(
                item.source
                    .asset
                    .asset_id
                    .hyphenated()
                    .encode_lower(&mut buf),
            );
            s.push_str("_thumbnail.jpg");
            s
        };
        if let Some(cached) = self.thumbnails.get(&cover.asset_id) {
            let mut file = (*cached).clone();
            file.filename = target_name();
            return Some(file);
        }
        let in_flight = self.in_flight_thumbs.lock().get(&cover.asset_id).cloned();
        if let Some(mut rx) = in_flight
            && let Ok(Ok(done)) = timeout(cfg.thumbnail_wait, rx.wait_for(|v| v.is_some())).await
            && let Some(mut file) = done.as_ref().and_then(|v| v.clone())
        {
            file.filename = target_name();
            return Some(file);
        }
        let src = self.dl.service.assets.get_id(cover.asset_id).ok()?;
        let prepared = timeout(cfg.thumbnail_wait, async {
            let op = op.optional();
            let mut file = batch.transfer(&src, &op, 0, false, None).await.ok()?.file;
            file.filename = target_name();
            self.images.prepare(file, Mode::Thumbnail).await.ok()
        })
        .await
        .ok()
        .flatten()?;
        if let Ok(ttl) = (cover.expires_at - chrono::Utc::now()).to_std() {
            let until = tokio::time::Instant::now() + ttl.min(cfg.cache_ttl);
            self.thumbnails
                .insert_key(cover.asset_id, Arc::new(prepared.clone()), until);
        }
        Some(prepared)
    }

    async fn thumbnail_standalone(&self, item: &Item, document: bool) -> Option<MediaFile> {
        let cfg = &self.dl.service.cfg;
        let cover = item.cover.as_ref()?;
        if document || item.source.asset.kind == Kind::Image || cfg.thumbnail_wait.is_zero() {
            return None;
        }
        let target_name = || {
            let mut s = String::with_capacity(50);
            let mut buf = [0u8; 36];
            s.push_str(
                item.source
                    .asset
                    .asset_id
                    .hyphenated()
                    .encode_lower(&mut buf),
            );
            s.push_str("_thumbnail.jpg");
            s
        };
        if let Some(cached) = self.thumbnails.get(&cover.asset_id) {
            let mut file = (*cached).clone();
            file.filename = target_name();
            return Some(file);
        }
        enum ThumbRole {
            Wait(watch::Receiver<Option<Option<MediaFile>>>),
            Fetch(watch::Sender<Option<Option<MediaFile>>>),
        }
        let role = {
            let mut in_flight = self.in_flight_thumbs.lock();
            if let Some(rx) = in_flight.get(&cover.asset_id) {
                ThumbRole::Wait(rx.clone())
            } else {
                let (tx, rx) = watch::channel(None);
                in_flight.insert(cover.asset_id, rx);
                ThumbRole::Fetch(tx)
            }
        };
        match role {
            ThumbRole::Wait(mut rx) => {
                let done = timeout(cfg.thumbnail_wait, rx.wait_for(|v| v.is_some()))
                    .await
                    .ok()?
                    .ok()?;
                let mut file = done.as_ref().and_then(|v| v.clone())?;
                file.filename = target_name();
                Some(file)
            }
            ThumbRole::Fetch(tx) => {
                struct StandaloneGuard<'a> {
                    tg: &'a Telegram,
                    id: Uuid,
                    tx: watch::Sender<Option<Option<MediaFile>>>,
                    result: Option<MediaFile>,
                }
                impl Drop for StandaloneGuard<'_> {
                    fn drop(&mut self) {
                        self.tg.in_flight_thumbs.lock().remove(&self.id);
                        let _ = self.tx.send(Some(self.result.take()));
                    }
                }
                let mut guard = StandaloneGuard {
                    tg: self,
                    id: cover.asset_id,
                    tx,
                    result: None,
                };
                let src = self.dl.service.assets.get_id(cover.asset_id).ok()?;
                let deadline = tokio::time::Instant::now() + cfg.thumbnail_wait;
                let _permit =
                    tokio::time::timeout_at(deadline, self.prefetch_slots.clone().acquire_owned())
                        .await
                        .ok()?
                        .ok()?;
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return None;
                }
                let prepared = timeout(remaining, async {
                    let mut file = self
                        .dl
                        .fetch_cover(&src, COVER_PREFETCH_LIMIT, remaining)
                        .await?;
                    file.filename = target_name();
                    self.images.prepare(file, Mode::Thumbnail).await.ok()
                })
                .await
                .ok()
                .flatten()?;
                if let Ok(ttl) = (cover.expires_at - chrono::Utc::now()).to_std() {
                    let until = tokio::time::Instant::now() + ttl.min(cfg.cache_ttl);
                    self.thumbnails
                        .insert_key(cover.asset_id, Arc::new(prepared.clone()), until);
                }
                guard.result = Some(prepared.clone());
                Some(prepared)
            }
        }
    }

    pub(super) async fn prepare_streamed(
        &self,
        item: &Item,
        document: bool,
        op: &Operation,
        stream: &mpsc::UnboundedSender<Prepared>,
    ) -> Result<(Prepared, SharedHold)> {
        let kind = item.source.asset.kind;
        let max = if kind == Kind::Image {
            0
        } else {
            self.dl.service.cfg.upload_max
        };
        let (tx, mut rx) = mpsc::unbounded_channel::<MediaFile>();
        let download = async {
            let result = self
                .dl
                .stream_shared(item.source.clone(), max, op, &tx)
                .await;
            drop(tx);
            result
        };
        let announcements = async {
            let (first, thumb) = {
                let thumbnail = self.thumbnail_standalone(item, document);
                tokio::pin!(thumbnail);
                tokio::select! {
                    thumb = &mut thumbnail => (rx.recv().await, thumb),
                    file = rx.recv() => {
                        let grace = timeout(Duration::from_millis(50), &mut thumbnail).await;
                        (file, grace.ok().flatten())
                    }
                }
            };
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
            Ok::<_, Error>(thumb)
        };
        let ((downloaded, hold), thumbnail) = tokio::try_join!(download, announcements)?;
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
        Ok((
            Prepared {
                file,
                kind,
                thumbnail,
                width: downloaded.width,
                height: downloaded.height,
            },
            hold,
        ))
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
        let (downloaded, thumbnail) = if let Some(stream) = stream {
            let (tx, mut rx) = mpsc::unbounded_channel::<MediaFile>();
            let download = async {
                let result = batch
                    .transfer(&item.source, op, max, false, Some(&tx))
                    .await;
                drop(tx);
                result
            };
            let announcements = async {
                // Drop the thumbnail future as soon as the 50 ms grace period
                // expires so any in-flight cover download or image worker
                // immediately releases its connection, gate permit, and RAM.
                let (first, thumb) = {
                    let thumbnail = self.thumbnail(batch, item, document, op);
                    tokio::pin!(thumbnail);
                    tokio::select! {
                        thumb = &mut thumbnail => (rx.recv().await, thumb),
                        file = rx.recv() => {
                            let grace = timeout(Duration::from_millis(50), &mut thumbnail).await;
                            (file, grace.ok().flatten())
                        }
                    }
                };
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
                Ok::<_, Error>(thumb)
            };
            tokio::try_join!(download, announcements)?
        } else {
            let download = batch.transfer(&item.source, op, max, false, None);
            let thumb = async { Ok::<_, Error>(self.thumbnail(batch, item, document, op).await) };
            tokio::try_join!(download, thumb)?
        };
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
            let sources: Vec<&crate::model::Source> =
                indices.iter().map(|&i| &*plan.items[i].source).collect();
            let mut batch = self.dl.batch_for_sources(route, &sources).await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::InstagramMedia;
    use chrono::Utc;
    use tokio::time::Instant;

    fn dummy_asset(kind: Kind) -> Arc<Asset> {
        let id = Uuid::new_v4();
        Arc::new(Asset {
            asset_id: id,
            kind,
            position: 0,
            download_url: format!("/v1/assets/{id}"),
            filename: "f.jpg".into(),
            content_type: None,
            expires_at: Utc::now(),
        })
    }

    #[test]
    fn instagram_prefetch_uses_media_thumbnail_id_matching_delivery_plan() {
        let cover = dummy_asset(Kind::Cover);
        let thumb = dummy_asset(Kind::Thumbnail);
        let video = dummy_asset(Kind::Video);
        let post = Post {
            extraction_id: Uuid::new_v4(),
            source_id: "shortcode".into(),
            creator_username: None,
            content_type: "video",
            cover: Some(cover.clone()),
            width: Some(720),
            height: Some(1280),
            duration_seconds: Some(10),
            likes: None,
            views: None,
            music: None,
            expires_at: Utc::now(),
            expiry: Instant::now(),
            details: Details::Instagram {
                method: "app",
                caption: None,
                comments: None,
                created_at: None,
                third_party_download_eligible: None,
                media: vec![InstagramMedia {
                    position: 0,
                    media_type: Kind::Video,
                    quality: None,
                    width: Some(720),
                    height: Some(1280),
                    duration_seconds: Some(10),
                    asset: video,
                    thumbnail: Some(thumb.clone()),
                }],
            },
        };
        let selected = prefetch_cover_asset(&post).unwrap();
        assert_eq!(selected.asset_id, thumb.asset_id);
        assert_ne!(selected.asset_id, cover.asset_id);
    }
}
