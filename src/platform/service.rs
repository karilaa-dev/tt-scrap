//! Shared metadata work. A cache entry contains only the immutable post.
// Source and resolved URLs always belong to the caller that supplied the link.
use super::{
    normalize,
    resolve::{self, InstagramLink, Platform, Resolver},
};
use crate::{
    Config, Error, Result,
    cache::{Cache, Gate, Memo, UuidBuildHasher},
    config::InstagramMethod,
    identity, instagram,
    model::{Assets, Extraction, MusicResponse, Post, Route},
    net,
    operation::Operation,
    tiktok::detail::Aweme,
};
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use tokio::time::{Instant, sleep, timeout};
use uuid::Uuid;

pub struct Service {
    pub cfg: Arc<Config>,
    pub assets: Assets,
    pub tt: Arc<identity::Pool>,
    pub ig: Arc<instagram::Pool>,
    pub resolver: Resolver,
    tt_posts: Memo<Post>,
    ig_posts: Memo<Post>,
    music: Memo<MusicResponse>,
    tt_extractions: Cache<Post, Uuid, UuidBuildHasher>,
    ig_extractions: Cache<Post, Uuid, UuidBuildHasher>,
    gate: Gate,
    legacy_gate: Gate,
    legacy: net::Transport,
}

impl Service {
    pub fn new(
        cfg: Arc<Config>,
        tt: Arc<identity::Pool>,
        ig: Arc<instagram::Pool>,
    ) -> Result<Arc<Self>> {
        let cap = cfg.cache_max;
        Ok(Arc::new(Self {
            resolver: Resolver::new(&cfg, tt.clients()),
            assets: Assets::new(&cfg),
            tt,
            ig,
            tt_posts: Memo::new(cap, cfg.metadata_ttl),
            ig_posts: Memo::new(cap, cfg.cache_ttl),
            tt_extractions: Cache::with_hasher(cap / 12, UuidBuildHasher),
            ig_extractions: Cache::with_hasher(cap / 12, UuidBuildHasher),
            music: Memo::new(cap, cfg.metadata_ttl),
            gate: Gate::new(cfg.extraction_concurrency, cfg.max_queue),
            legacy_gate: Gate::new(
                cfg.legacy_concurrency.min(cfg.extraction_concurrency),
                cfg.max_queue,
            ),
            legacy: net::Transport::new(
                net::client_builder("", cfg.connections)?
                    .timeout(cfg.legacy_timeout)
                    .build()?,
                cfg.connections,
            ),
            cfg,
        }))
    }
    pub fn instagram_ready(&self) -> bool {
        let legacy = !self.cfg.rapid_key.trim().is_empty();
        match self.cfg.ig_method {
            InstagramMethod::Legacy => legacy,
            InstagramMethod::App => self.ig.ready() || self.cfg.legacy_fallback && legacy,
        }
    }
    pub fn get(&self, id: &str, instagram: bool) -> Result<Arc<Post>> {
        let id = Uuid::parse_str(id).map_err(|_| Error::missing_extraction())?;
        let cache = if instagram {
            &self.ig_extractions
        } else {
            &self.tt_extractions
        };
        cache.get(&id).ok_or_else(Error::missing_extraction)
    }
    /// Identify which platform owns a cached extraction ID.
    pub fn find_platform(&self, id: &str) -> Result<Platform> {
        let id = Uuid::parse_str(id).map_err(|_| Error::missing_extraction())?;
        if self.tt_extractions.get(&id).is_some() {
            Ok(Platform::TikTok)
        } else if self.ig_extractions.get(&id).is_some() {
            Ok(Platform::Instagram)
        } else {
            Err(Error::missing_extraction())
        }
    }
    async fn tiktok_detail<T>(
        &self,
        id: &str,
        referer: &str,
        op: &Operation,
        build: impl FnOnce(Route, Aweme) -> Result<T>,
    ) -> Result<T> {
        let _permit = self.gate.acquire().await?;
        timeout(self.cfg.app_timeout, async {
            let mut error = Error::upstream("TikTok app did not return the requested post");
            for i in 0..self.cfg.info_attempts {
                if i > 0 && !op.retry("extraction") {
                    break;
                }
                match self.tt.detail(id, op).await {
                    Ok((aweme, identity, user_agent)) => {
                        return build(
                            Route::TikTok {
                                identity,
                                user_agent,
                                referer: referer.into(),
                            },
                            aweme,
                        );
                    }
                    Err(e) => error = e,
                }
                if !error.retryable() || !op.may_retry() {
                    break;
                }
                if i + 1 < self.cfg.info_attempts {
                    sleep(self.cfg.retry_delay).await;
                }
            }
            Err(error)
        })
        .await?
    }
    fn post_assets_live(&self, post: &Post) -> bool {
        if let Some(cover) = &post.cover
            && self.assets.get_id(cover.asset_id).is_err()
        {
            return false;
        }
        if let Some(music) = &post.music {
            if let Some(audio) = &music.audio
                && self.assets.get_id(audio.asset_id).is_err()
            {
                return false;
            }
            if let Some(cover) = &music.cover
                && self.assets.get_id(cover.asset_id).is_err()
            {
                return false;
            }
        }
        match &post.details {
            crate::model::Details::TikTok { media } => {
                media.iter().all(|a| self.assets.get_id(a.asset_id).is_ok())
            }
            crate::model::Details::Instagram { media, .. } => media.iter().all(|m| {
                self.assets.get_id(m.asset.asset_id).is_ok()
                    && m.thumbnail
                        .as_ref()
                        .is_none_or(|t| self.assets.get_id(t.asset_id).is_ok())
            }),
        }
    }

    fn music_assets_live(&self, resp: &MusicResponse) -> bool {
        if let Some(audio) = &resp.music.audio
            && self.assets.get_id(audio.asset_id).is_err()
        {
            return false;
        }
        if let Some(cover) = &resp.music.cover
            && self.assets.get_id(cover.asset_id).is_err()
        {
            return false;
        }
        true
    }

    pub async fn tiktok(&self, raw: &str, refresh: bool, op: &Operation) -> Result<Extraction> {
        let r = self.resolver.resolve(raw, refresh, op).await?;
        let id = &r.source_id;
        let fetch = |force: bool| {
            self.tt_posts.lookup(id, force, || async {
                let post = self
                    .tiktok_detail(id, &r.resolved_url, op, |route, data| {
                        normalize::tiktok_aweme(
                            &self.assets.batch(route),
                            id,
                            data,
                            self.cfg.max_duration,
                        )
                    })
                    .await?;
                let until = post.expiry.min(Instant::now() + self.cfg.metadata_ttl);
                let post = Arc::new(post);
                self.tt_extractions
                    .insert_key(post.extraction_id, post.clone(), until);
                Ok((post, until))
            })
        };
        let mut post = fetch(refresh).await?;
        if !refresh && !self.post_assets_live(&post) {
            post = fetch(true).await?;
        }
        if !self.post_assets_live(&post) {
            return Err(Error::missing_asset());
        }
        let until = post.expiry.min(Instant::now() + self.cfg.metadata_ttl);
        self.tt_extractions
            .insert_key(post.extraction_id, post.clone(), until);
        Ok(Extraction {
            source_url: r.source_url.clone(),
            resolved_url: r.resolved_url.clone(),
            post,
        })
    }
    pub async fn music(
        &self,
        id: &str,
        refresh: bool,
        op: &Operation,
    ) -> Result<Arc<MusicResponse>> {
        if id.is_empty() || !id.bytes().all(|c| c.is_ascii_digit()) {
            return Err(Error::link("A numeric TikTok video ID is required"));
        }
        let fetch = |force: bool| {
            self.music.lookup(id, force, move || async move {
                if !force
                    && let Some(post) = self.tt_posts.cache.get(id)
                    && let Some(music) = &post.music
                    && music.audio.is_some()
                    && self.post_assets_live(&post)
                {
                    return Ok((
                        Arc::new(MusicResponse {
                            extraction_id: post.extraction_id,
                            platform: "tiktok",
                            source_id: id.into(),
                            music: music.clone(),
                            expires_at: post.expires_at,
                        }),
                        post.expiry,
                    ));
                }
                self.tiktok_detail(
                    id,
                    &format!("https://www.tiktok.com/@_/video/{id}"),
                    op,
                    |route, data| {
                        let batch = self.assets.batch(route);
                        let music = normalize::tiktok_music_parsed(&batch, id, data.music)
                            .filter(|m| m.audio.is_some())
                            .ok_or_else(|| Error::upstream("TikTok post has no music audio"))?;
                        Ok((
                            Arc::new(MusicResponse {
                                extraction_id: batch.id,
                                platform: "tiktok",
                                source_id: id.into(),
                                music,
                                expires_at: batch.expires_at,
                            }),
                            batch.expiry,
                        ))
                    },
                )
                .await
            })
        };
        let mut resp = fetch(refresh).await?;
        if !refresh && !self.music_assets_live(&resp) {
            resp = fetch(true).await?;
        }
        if !self.music_assets_live(&resp) {
            return Err(Error::missing_asset());
        }
        Ok(resp)
    }
    pub async fn instagram(&self, raw: &str, refresh: bool) -> Result<Extraction> {
        let link = resolve::instagram(raw)?;
        let legacy = self.cfg.ig_method == InstagramMethod::Legacy;
        let key = if !legacy && !link.story {
            format!("post:{}", link.id)
        } else {
            link.normalized.clone()
        };
        let fetch = |force: bool| {
            self.ig_posts.lookup(&key, force, || async {
                let mut result = self.attempt(&link, legacy).await;
                if !legacy
                    && self.cfg.legacy_fallback
                    && let Err(e) = &result
                    && !matches!(
                        e.code,
                        "content_too_long" | "instagram_database_unavailable"
                    )
                {
                    result = self.attempt(&link, true).await;
                }
                let post = Arc::new(result?);
                let until = post.expiry;
                self.ig_extractions
                    .insert_key(post.extraction_id, post.clone(), until);
                Ok((post, until))
            })
        };
        let mut post = fetch(refresh).await?;
        if !refresh && !self.post_assets_live(&post) {
            post = fetch(true).await?;
        }
        if !self.post_assets_live(&post) {
            return Err(Error::missing_asset());
        }
        self.ig_extractions
            .insert_key(post.extraction_id, post.clone(), post.expiry);
        Ok(Extraction {
            source_url: raw.into(),
            resolved_url: link.normalized,
            post,
        })
    }
    async fn attempt(&self, link: &InstagramLink, legacy: bool) -> Result<Post> {
        let id = &link.id;
        self.ig
            .store
            .attempt(id, legacy, async {
                if legacy {
                    let data = self.fetch_legacy(&link.normalized).await?;
                    return normalize::legacy(&self.assets.batch(Route::Legacy), id, &data);
                }
                if link.story {
                    return Err(Error::link(
                        "Instagram app extraction requires a canonical post or Reel URL",
                    ));
                }
                let number = normalize::instagram_id(id)?;
                let (data, account) = self.ig.detail(&number).await?;
                let detail = normalize::instagram_detail(&data, &number, id)?;
                normalize::instagram(
                    &self.assets.batch(Route::Instagram(account)),
                    id,
                    detail,
                    self.cfg.max_duration,
                )
            })
            .await
    }
    async fn fetch_legacy(&self, url: &str) -> Result<Value> {
        if self.cfg.rapid_key.is_empty() {
            return Err(Error::upstream("RAPIDAPI_KEY is not configured"));
        }
        let endpoint = format!("{}/convert", self.cfg.rapid_url.trim_end_matches('/'));
        let mut last = Error::network();
        for i in 0..self.cfg.ig_attempts {
            let mut delay = self.cfg.ig_retry_delay * (1 << i);
            {
                let _permit = self.legacy_gate.acquire().await?;
                let res = self
                    .legacy
                    .send(|c| {
                        c.get(&endpoint)
                            .query(&[("url", url)])
                            .header("x-rapidapi-key", &self.cfg.rapid_key)
                            .header("x-rapidapi-host", &self.cfg.rapid_host)
                            .header("user-agent", "Mozilla/5.0")
                    })
                    .await;
                last = match res {
                    Err(e) => e.into(),
                    Ok(res) => {
                        let status = res.status().as_u16();
                        if status == 429 {
                            delay = delay
                                .max(Duration::from_secs(1))
                                .max(net::retry_after(net::header(res.headers(), "retry-after")));
                        }
                        match net::read_limited(res, net::METADATA_LIMIT).await {
                            Ok(bytes) if status == 200 => {
                                return serde_json::from_slice::<Value>(&bytes)
                                    .ok()
                                    .filter(Value::is_object)
                                    .ok_or_else(|| {
                                        Error::upstream("Instagram API returned an invalid payload")
                                    });
                            }
                            Ok(_) => Error::status(status, "Instagram API"),
                            Err(e) => e,
                        }
                    }
                };
            }
            if !last.retryable() {
                break;
            }
            if i + 1 < self.cfg.ig_attempts {
                sleep(delay.min(Duration::from_secs(5))).await;
            }
        }
        Err(last)
    }
}
