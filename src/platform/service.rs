//! Shared metadata work. A cache entry contains only the immutable post.
// Source and resolved URLs always belong to the caller that supplied the link.
use super::{
    normalize,
    resolve::{self, InstagramLink, Platform, Resolver},
};
use crate::{
    Config, Error, Result,
    cache::{Cache, Gate, Memo, UuidBuildHasher, response_capacity},
    config::InstagramMethod,
    identity, instagram,
    model::{Assets, Extraction, MusicResponse, Post, Route},
    net,
    operation::Operation,
    pinterest,
    tiktok::detail::Aweme,
    x,
};
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use tokio::time::{Instant, sleep, timeout};
use uuid::Uuid;

pub struct Service {
    pub cfg: Arc<Config>,
    pub assets: Assets,
    pub tt: Arc<identity::Pool>,
    pub(crate) direct_media: net::Transport,
    pub ig: Arc<instagram::Pool>,
    pub resolver: Resolver,
    tt_posts: Memo<Post>,
    ig_posts: Memo<Post>,
    x_client: x::Client,
    x_posts: Memo<Post>,
    pinterest_client: pinterest::Client,
    pinterest_codes: Memo<String>,
    pinterest_posts: Memo<Post>,
    pinterest_extractions: Cache<Post, Uuid, UuidBuildHasher>,
    music: Memo<MusicResponse>,
    tt_extractions: Cache<Post, Uuid, UuidBuildHasher>,
    ig_extractions: Cache<Post, Uuid, UuidBuildHasher>,
    x_extractions: Cache<Post, Uuid, UuidBuildHasher>,
    gate: Gate,
    legacy_gate: Gate,
    legacy: net::Transport,
}

// A memoized response can outlive an independently evicted asset. Validate
// each candidate once. A caller that already requested fresh data never
// triggers a second upstream call on an undersized asset cache.
async fn live_metadata<T, F>(
    refresh: bool,
    fetch: impl Fn(bool) -> F,
    live: impl Fn(&T) -> bool,
) -> Result<Arc<T>>
where
    F: Future<Output = Result<Arc<T>>>,
{
    if !refresh {
        let cached = fetch(false).await?;
        if live(&cached) {
            return Ok(cached);
        }
    }
    let fresh = fetch(true).await?;
    live(&fresh)
        .then_some(fresh)
        .ok_or_else(Error::missing_asset)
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
            direct_media: net::Transport::open_media("", cfg.connections)?,
            x_client: x::Client::new(&tt),
            pinterest_client: pinterest::Client::new(&tt),
            pinterest_codes: Memo::new(cap, cfg.resolution_ttl),
            pinterest_posts: Memo::new(cap, cfg.cache_ttl),
            pinterest_extractions: Cache::with_hasher(response_capacity(cap), UuidBuildHasher),
            assets: Assets::new(&cfg),
            tt,
            ig,
            tt_posts: Memo::new(cap, cfg.metadata_ttl),
            ig_posts: Memo::new(cap, cfg.cache_ttl),
            x_posts: Memo::new(cap, cfg.cache_ttl),
            tt_extractions: Cache::with_hasher(response_capacity(cap), UuidBuildHasher),
            ig_extractions: Cache::with_hasher(response_capacity(cap), UuidBuildHasher),
            x_extractions: Cache::with_hasher(response_capacity(cap), UuidBuildHasher),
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
    pub fn get(&self, id: &str, platform: Platform) -> Result<Arc<Post>> {
        let id = Uuid::parse_str(id).map_err(|_| Error::missing_extraction())?;
        let cache = match platform {
            Platform::TikTok => &self.tt_extractions,
            Platform::Instagram => &self.ig_extractions,
            Platform::X => &self.x_extractions,
            Platform::Pinterest => &self.pinterest_extractions,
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
        } else if self.x_extractions.get(&id).is_some() {
            Ok(Platform::X)
        } else if self.pinterest_extractions.get(&id).is_some() {
            Ok(Platform::Pinterest)
        } else {
            Err(Error::missing_extraction())
        }
    }
    pub async fn extract(
        &self,
        platform: Platform,
        raw: &str,
        refresh: bool,
        op: &Operation,
    ) -> Result<Extraction> {
        match platform {
            Platform::TikTok => self.tiktok(raw, refresh, op).await,
            Platform::Instagram => self.instagram(raw, refresh).await,
            Platform::X => self.x(raw, refresh, op).await,
            Platform::Pinterest => self.pinterest(raw, refresh, op).await,
        }
    }

    pub async fn pinterest(&self, raw: &str, refresh: bool, op: &Operation) -> Result<Extraction> {
        let url = url::Url::parse(raw).map_err(|_| Error::link("Invalid Pinterest URL"))?;
        let resolved;
        let id = match pinterest::link(raw.trim(), &url)
            .ok_or_else(|| Error::link("Unsupported Pinterest Pin URL"))?
        {
            pinterest::Link::Id(id) => id,
            pinterest::Link::Short(code) => {
                resolved = self
                    .pinterest_codes
                    .lookup(code, refresh, || async {
                        let _permit = self.gate.acquire().await?;
                        let id = self
                            .pinterest_client
                            .resolve(&self.tt, &self.cfg, code, op)
                            .await?;
                        Ok((Arc::new(id), Instant::now() + self.cfg.resolution_ttl))
                    })
                    .await?;
                &resolved
            }
        };
        let fetch = |force| {
            self.pinterest_posts.lookup(id, force, || async {
                let _permit = self.gate.acquire().await?;
                let (proxy, mut data) = self
                    .pinterest_client
                    .detail(&self.tt, &self.cfg, id, op)
                    .await?;
                if let Some(url) = data.video_to_measure()
                    && let Ok(route) = self.tt.shared_media_route(proxy)
                    && let Some(info) =
                        pinterest::video_info(&route.transport(&self.direct_media), url, op).await
                {
                    data.apply_video_info(info, self.cfg.max_duration)?;
                }
                let post = data.register(&self.assets.batch(Route::Pinterest(proxy)), id);
                let until = post.expiry;
                Ok((Arc::new(post), until))
            })
        };
        let post = live_metadata(refresh, fetch, |p| self.assets.post_live(p)).await?;
        self.pinterest_extractions
            .insert_key(post.extraction_id, post.clone(), post.expiry);
        Ok(Extraction {
            source_url: raw.into(),
            resolved_url: format!("https://www.pinterest.com/pin/{id}/"),
            post,
        })
    }

    pub async fn x(&self, raw: &str, refresh: bool, op: &Operation) -> Result<Extraction> {
        let id = resolve::x(raw)?.id;
        let fetch = |force: bool| {
            self.x_posts.lookup(id, force, || async {
                let _permit = self.gate.acquire().await?;
                let (proxy, data) = self.x_client.detail(&self.tt, &self.cfg, id, op).await?;
                let post = normalize::x_tweet(
                    &self.assets.batch(Route::X(proxy)),
                    id,
                    *data,
                    self.cfg.max_duration,
                )?;
                let until = post.expiry;
                Ok((Arc::new(post), until))
            })
        };
        let post = live_metadata(refresh, fetch, |p| self.assets.post_live(p)).await?;
        self.x_extractions
            .insert_key(post.extraction_id, post.clone(), post.expiry);
        let handle = post.creator_username.as_deref().unwrap_or("i");
        Ok(Extraction {
            source_url: raw.into(),
            resolved_url: format!("https://x.com/{handle}/status/{id}"),
            post,
        })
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
                Ok((post, until))
            })
        };
        let post = live_metadata(refresh, fetch, |post| self.assets.post_live(post)).await?;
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
        live_metadata(refresh, fetch, |resp| self.assets.music_live(&resp.music)).await
    }
    pub async fn instagram(&self, raw: &str, refresh: bool) -> Result<Extraction> {
        let link = resolve::instagram(raw)?;
        let method = self.cfg.ig_method;
        let key = if method == InstagramMethod::App && !link.story {
            format!("post:{}", link.id)
        } else {
            link.normalized.clone()
        };
        let fetch = |force: bool| {
            self.ig_posts.lookup(&key, force, || async {
                let post = match self.attempt(&link, method).await {
                    Err(e)
                        if method == InstagramMethod::App
                            && self.cfg.legacy_fallback
                            && !matches!(
                                e.code,
                                "content_too_long" | "instagram_database_unavailable"
                            ) =>
                    {
                        self.attempt(&link, InstagramMethod::Legacy).await?
                    }
                    result => result?,
                };
                let post = Arc::new(post);
                let until = post.expiry;
                Ok((post, until))
            })
        };
        let post = live_metadata(refresh, fetch, |post| self.assets.post_live(post)).await?;
        self.ig_extractions
            .insert_key(post.extraction_id, post.clone(), post.expiry);
        Ok(Extraction {
            source_url: raw.into(),
            resolved_url: link.normalized,
            post,
        })
    }
    async fn attempt(&self, link: &InstagramLink, method: InstagramMethod) -> Result<Post> {
        let id = &link.id;
        self.ig
            .store
            .attempt(id, method == InstagramMethod::Legacy, async {
                if method == InstagramMethod::Legacy {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[tokio::test]
    async fn one_validation_per_candidate_with_at_most_one_refresh() {
        for (refresh, valid, expected) in [
            (false, true, vec![false]),
            (false, false, vec![false, true]),
            (true, true, vec![true]),
            (true, false, vec![true]),
        ] {
            let fetched = std::cell::RefCell::new(Vec::new());
            let validated = Cell::new(0);
            let result = live_metadata(
                refresh,
                |force| {
                    fetched.borrow_mut().push(force);
                    std::future::ready(Ok(Arc::new(())))
                },
                |_| {
                    validated.set(validated.get() + 1);
                    valid
                },
            )
            .await;
            assert_eq!(result.is_ok(), valid);
            assert_eq!(fetched.into_inner(), expected);
            assert_eq!(validated.get(), expected.len());
        }
    }
}
