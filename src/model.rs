use chrono::{DateTime, Utc};
use serde::Serialize;
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;
use uuid::Uuid;

use crate::{
    Config, Error, Result,
    cache::{Cache, UuidBuildHasher, fast_uuid},
};

/// Keep the same ordered prefix for extraction, downloads and Telegram delivery.
pub(crate) const MAX_POST_MEDIA: usize = 50;

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Video,
    Image,
    Cover,
    Thumbnail,
    Audio,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Image => "image",
            Self::Cover => "cover",
            Self::Thumbnail => "thumbnail",
            Self::Audio => "audio",
        }
    }
    pub fn mime(self) -> Option<&'static str> {
        match self {
            Self::Video => Some("video/mp4"),
            Self::Audio => Some("audio/mpeg"),
            _ => None,
        }
    }
}

/// The only representation of an asset allowed on the public API.
#[derive(Serialize, Debug)]
pub struct Asset {
    pub asset_id: Uuid,
    pub kind: Kind,
    pub position: usize,
    pub download_url: String,
    pub filename: String,
    pub content_type: Option<&'static str>,
    pub expires_at: DateTime<Utc>,
}

pub enum Route {
    TikTok {
        identity: String,
        user_agent: String,
        referer: String,
    },
    Instagram(String),
    X(usize),
    Pinterest(usize),
    Legacy,
}

pub struct Source {
    pub asset: Arc<Asset>,
    pub route: Arc<Route>,
    pub urls: Vec<String>,
    pub duration: i64,
    pub extraction_id: Uuid,
}

pub struct Assets {
    items: Cache<Source, Uuid, UuidBuildHasher>,
    ttl: Duration,
}

impl Assets {
    pub fn new(cfg: &Config) -> Self {
        Self {
            items: Cache::with_hasher(crate::cache::asset_capacity(cfg.cache_max), UuidBuildHasher),
            ttl: cfg.cache_ttl,
        }
    }
    pub fn get(&self, id: &str) -> Result<Arc<Source>> {
        let id = Uuid::parse_str(id).map_err(|_| Error::missing_asset())?;
        self.get_id(id)
    }
    pub fn get_id(&self, id: Uuid) -> Result<Arc<Source>> {
        self.items.get(&id).ok_or_else(Error::missing_asset)
    }
    fn live<'a>(&self, assets: impl Iterator<Item = &'a Arc<Asset>>) -> bool {
        self.items.contains_all(assets.map(|asset| &asset.asset_id))
    }

    pub(crate) fn music_live(&self, music: &Music) -> bool {
        self.live(music.assets())
    }

    pub(crate) fn post_live(&self, post: &Post) -> bool {
        let common = post
            .cover
            .iter()
            .chain(post.music.iter().flat_map(|music| music.assets()));
        match &post.details {
            Details::TikTok { media } => self.live(
                common.chain(
                    media
                        .iter()
                        .flat_map(|m| std::iter::once(&m.asset).chain(&m.live_photo)),
                ),
            ),
            Details::Instagram { media, .. }
            | Details::X { media, .. }
            | Details::Pinterest { media, .. } => self.live(
                common.chain(
                    media
                        .iter()
                        .flat_map(|item| std::iter::once(&item.asset).chain(&item.thumbnail)),
                ),
            ),
        }
    }

    pub fn batch(&self, route: Route) -> Batch<'_> {
        let now = Instant::now();
        Batch {
            assets: self,
            route: Arc::new(route),
            id: fast_uuid(),
            expires_at: Utc::now() + self.ttl,
            now,
            expiry: now + self.ttl,
        }
    }
}

pub struct Batch<'a> {
    assets: &'a Assets,
    route: Arc<Route>,
    pub id: Uuid,
    pub expires_at: DateTime<Utc>,
    now: Instant,
    pub expiry: Instant,
}

#[inline]
fn download_url(id: Uuid) -> String {
    let mut s = String::with_capacity(47);
    s.push_str("/v1/assets/");
    let mut buf = [0u8; 36];
    s.push_str(id.hyphenated().encode_lower(&mut buf));
    s
}

impl Batch<'_> {
    pub fn register(
        &self,
        urls: Vec<String>,
        kind: Kind,
        filename: String,
        position: usize,
        duration: i64,
    ) -> Arc<Asset> {
        debug_assert!(!urls.is_empty());
        let id = fast_uuid();
        let asset = Arc::new(Asset {
            asset_id: id,
            kind,
            position,
            filename,
            content_type: kind.mime(),
            download_url: download_url(id),
            expires_at: self.expires_at,
        });
        self.assets.items.insert_key_at(
            id,
            Arc::new(Source {
                asset: asset.clone(),
                route: self.route.clone(),
                urls,
                duration,
                extraction_id: self.id,
            }),
            self.expiry,
            self.now,
        );
        asset
    }
    pub fn optional(&self, urls: Vec<String>, kind: Kind, filename: String) -> Option<Arc<Asset>> {
        (!urls.is_empty()).then(|| self.register(urls, kind, filename, 0, 0))
    }
}

#[derive(Serialize, Debug)]
pub struct Music {
    pub title: String,
    pub author: String,
    pub duration_seconds: i64,
    pub cover: Option<Arc<Asset>>,
    pub audio: Option<Arc<Asset>>,
}

impl Music {
    fn assets(&self) -> impl Iterator<Item = &Arc<Asset>> {
        self.audio.iter().chain(&self.cover)
    }
}

#[derive(Serialize, Debug)]
pub struct MusicResponse {
    pub extraction_id: Uuid,
    pub platform: &'static str,
    pub source_id: String,
    #[serde(flatten)]
    pub music: Arc<Music>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Serialize, Debug)]
pub struct Resolution {
    pub platform: &'static str,
    pub source_id: String,
    pub source_url: String,
    pub resolved_url: String,
}

/// URL aliases share the same immutable post, while each response preserves
/// the caller's source URL, including tracking parameters.
#[derive(Serialize, Debug)]
pub struct Extraction {
    pub source_url: String,
    pub resolved_url: String,
    #[serde(flatten)]
    pub post: Arc<Post>,
}

#[derive(Serialize, Debug)]
pub struct Post {
    pub extraction_id: Uuid,
    pub source_id: String,
    pub creator_username: Option<String>,
    pub content_type: &'static str,
    pub cover: Option<Arc<Asset>>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub duration_seconds: Option<i64>,
    pub likes: Option<i64>,
    pub views: Option<i64>,
    pub music: Option<Arc<Music>>,
    pub expires_at: DateTime<Utc>,
    #[serde(skip)]
    pub expiry: Instant,
    #[serde(flatten)]
    pub details: Details,
}

#[derive(Serialize, Debug)]
pub struct TikTokMedia {
    #[serde(flatten)]
    pub asset: Arc<Asset>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_photo: Option<Arc<Asset>>,
}

#[derive(Serialize, Debug)]
#[serde(tag = "platform", rename_all = "lowercase")]
pub enum Details {
    TikTok {
        media: Vec<TikTokMedia>,
    },
    Instagram {
        method: &'static str,
        comments: Option<i64>,
        caption: Option<String>,
        created_at: Option<DateTime<Utc>>,
        third_party_download_eligible: Option<bool>,
        media: Vec<MediaItem>,
    },
    Pinterest {
        comments: Option<i64>,
        caption: Option<String>,
        created_at: Option<DateTime<Utc>>,
        media: Vec<MediaItem>,
    },
    X {
        comments: Option<i64>,
        caption: Option<String>,
        created_at: Option<DateTime<Utc>>,
        media: Vec<MediaItem>,
    },
}

pub type InstagramMedia = MediaItem;

#[derive(Serialize, Debug)]
pub struct MediaItem {
    pub position: usize,
    pub media_type: Kind,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub is_animated_gif: bool,
    pub quality: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub duration_seconds: Option<i64>,
    pub asset: Arc<Asset>,
    pub thumbnail: Option<Arc<Asset>>,
}
