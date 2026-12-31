//! Cover prefetch and streamed delivery share a single producer. Album
//! preparation can still use its own pinned lease if prefetch misses.
use super::{Telegram, plan::Item};
use crate::{
    cache::{Cache, UuidBuildHasher},
    download::Batch,
    media::{Mode, PreparedImage},
    model::{Asset, Details, Kind, Post},
    operation::Operation,
};
use parking_lot::Mutex;
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    sync::{Semaphore, watch},
    time::{Instant, timeout},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const COVER_PREFETCH_LIMIT: usize = 10 << 20;

enum Progress {
    Loading,
    Ready(Arc<PreparedImage>),
    Missing,
}

enum Claim {
    Cached(Arc<PreparedImage>),
    Wait(watch::Receiver<Progress>),
    Fetch(Publisher),
}

pub(super) struct Thumbnails {
    cache: Cache<PreparedImage, Uuid, UuidBuildHasher>,
    pending: Mutex<HashMap<Uuid, watch::Receiver<Progress>, UuidBuildHasher>>,
    slots: Arc<Semaphore>,
}

impl Thumbnails {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            cache: Cache::with_hasher(256, UuidBuildHasher),
            pending: Mutex::new(HashMap::with_hasher(UuidBuildHasher)),
            slots: Arc::new(Semaphore::new(8)),
        })
    }

    fn claim(self: &Arc<Self>, id: Uuid) -> Claim {
        if let Some(hit) = self.cache.get(&id) {
            return Claim::Cached(hit);
        }
        let mut pending = self.pending.lock();
        if let Some(rx) = pending.get(&id) {
            return Claim::Wait(rx.clone());
        }
        // The previous producer may have completed between the two locks.
        if let Some(hit) = self.cache.get(&id) {
            return Claim::Cached(hit);
        }
        let (tx, rx) = watch::channel(Progress::Loading);
        pending.insert(id, rx);
        Claim::Fetch(Publisher {
            owner: self.clone(),
            id,
            tx,
            result: Progress::Missing,
        })
    }

    fn cache(&self, cover: &Asset, file: Arc<PreparedImage>, ttl: Duration) {
        if let Ok(remaining) = (cover.expires_at - chrono::Utc::now()).to_std() {
            self.cache
                .insert_key(cover.asset_id, file, Instant::now() + remaining.min(ttl));
        }
    }
}

// Constructed before spawning so cancellation before the first poll also
// wakes waiters and frees the key. Only a successfully prepared file is cached.
struct Publisher {
    owner: Arc<Thumbnails>,
    id: Uuid,
    tx: watch::Sender<Progress>,
    result: Progress,
}

impl Publisher {
    fn publish(mut self, cover: &Asset, file: PreparedImage, ttl: Duration) -> Arc<PreparedImage> {
        let file = Arc::new(file);
        self.owner.cache(cover, file.clone(), ttl);
        self.result = Progress::Ready(file.clone());
        file
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.owner.pending.lock().remove(&self.id);
        let _ = self
            .tx
            .send(std::mem::replace(&mut self.result, Progress::Missing));
    }
}

async fn wait_for_cover(mut rx: watch::Receiver<Progress>) -> Option<Arc<PreparedImage>> {
    let result = rx
        .wait_for(|state| !matches!(state, Progress::Loading))
        .await
        .ok()?;
    match &*result {
        Progress::Ready(file) => Some(file.clone()),
        _ => None,
    }
}

fn prefetch_cover_asset(post: &Post) -> Option<&Arc<Asset>> {
    match &post.details {
        Details::TikTok { .. } => post.cover.as_ref(),
        Details::Instagram { media, .. }
        | Details::X { media, .. }
        | Details::Pinterest { media, .. } => media
            .first()
            .and_then(|m| m.thumbnail.as_ref())
            .or(post.cover.as_ref()),
    }
}

impl Telegram {
    pub fn prefetch_cover(self: &Arc<Self>, post: &Post, shutdown: &CancellationToken) {
        let cfg = &self.dl.service.cfg;
        if post.content_type != "video" || cfg.bot_token.is_empty() || cfg.thumbnail_wait.is_zero()
        {
            return;
        }
        let Some(cover) = prefetch_cover_asset(post) else {
            return;
        };
        let Ok(permit) = self.thumbnails.slots.clone().try_acquire_owned() else {
            return;
        };
        let Claim::Fetch(publisher) = self.thumbnails.claim(cover.asset_id) else {
            return;
        };
        let tg = self.clone();
        let cover = cover.clone();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            let _permit = permit;
            tokio::select! {
                _ = stop.cancelled() => {},
                _ = tg.fetch_thumbnail(&cover, publisher) => {},
            }
        });
    }

    async fn fetch_thumbnail(
        &self,
        cover: &Asset,
        publisher: Publisher,
    ) -> Option<Arc<PreparedImage>> {
        let cfg = &self.dl.service.cfg;
        let src = self.dl.service.assets.get_id(cover.asset_id).ok()?;
        let file = self
            .dl
            .fetch_cover(&src, COVER_PREFETCH_LIMIT, cfg.thumbnail_wait)
            .await?;
        let prepared = self
            .images
            .prepare_image(file, Mode::Thumbnail)
            .await
            .ok()?;
        Some(publisher.publish(cover, prepared, cfg.cache_ttl))
    }

    pub(super) async fn thumbnail(
        &self,
        item: &Item,
        document: bool,
        batch: Option<(&Batch<'_>, &Operation)>,
    ) -> Option<PreparedImage> {
        let cfg = &self.dl.service.cfg;
        let cover = item.cover.as_ref()?;
        if document || item.source.asset.kind == Kind::Image || cfg.thumbnail_wait.is_zero() {
            return None;
        }
        let prepared = match self.thumbnails.claim(cover.asset_id) {
            Claim::Cached(file) => Some(file),
            Claim::Wait(rx) => timeout(cfg.thumbnail_wait, wait_for_cover(rx))
                .await
                .ok()
                .flatten(),
            Claim::Fetch(publisher) => {
                return timeout(cfg.thumbnail_wait, async {
                    let file = if let Some((batch, op)) = batch {
                        let file = self.pinned_thumbnail(cover, batch, op).await?;
                        publisher.publish(cover, file, cfg.cache_ttl)
                    } else {
                        let _permit = self.thumbnails.slots.acquire().await.ok()?;
                        self.fetch_thumbnail(cover, publisher).await?
                    };
                    Some(named(&file, item))
                })
                .await
                .ok()
                .flatten();
            }
        };
        if let Some(file) = prepared {
            return Some(named(&file, item));
        }
        // A lease-free prefetch may be ineligible for a signed app URL.
        let (batch, op) = batch?;
        let file = timeout(cfg.thumbnail_wait, self.pinned_thumbnail(cover, batch, op))
            .await
            .ok()??;
        self.thumbnails
            .cache(cover, Arc::new(file.clone()), cfg.cache_ttl);
        Some(named(&file, item))
    }

    async fn pinned_thumbnail(
        &self,
        cover: &Asset,
        batch: &Batch<'_>,
        op: &Operation,
    ) -> Option<PreparedImage> {
        let src = self.dl.service.assets.get_id(cover.asset_id).ok()?;
        let file = batch
            .transfer(&src, &op.optional(), 0, false, None)
            .await
            .ok()?
            .file;
        self.images.prepare_image(file, Mode::Thumbnail).await.ok()
    }
}

fn named(image: &PreparedImage, item: &Item) -> PreparedImage {
    let mut image = image.clone();
    image.file.filename = format!("{}_thumbnail.jpg", item.source.asset.asset_id);
    image
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::InstagramMedia;
    use chrono::Utc;
    #[tokio::test]
    async fn cancellation_before_first_poll_releases_followers_and_key() {
        let thumbnails = Thumbnails::new();
        let id = Uuid::new_v4();
        let Claim::Fetch(owner) = thumbnails.claim(id) else {
            panic!()
        };
        let Claim::Wait(rx) = thumbnails.claim(id) else {
            panic!()
        };
        drop(owner);
        assert!(wait_for_cover(rx).await.is_none());
        assert!(matches!(thumbnails.claim(id), Claim::Fetch(_)));
        assert!(thumbnails.pending.lock().is_empty());
    }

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
                    is_animated_gif: false,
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
