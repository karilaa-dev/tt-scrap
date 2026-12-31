use std::{
    sync::{
        Arc, LazyLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use regex::Regex;
use reqwest::{
    Url,
    cookie::{CookieStore, Jar},
    header,
};
use tokio::time::{Instant, timeout};

use crate::{
    Config, Error, Result,
    cache::{Gate, Memo},
    model::Resolution,
    net,
};

static TIKTOK_POST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/(?:video|photo)/([0-9]+)|^/v/([0-9]+)\.html$").unwrap());
static SHARE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/t/[A-Za-z0-9_-]+/?$").unwrap());
static INSTAGRAM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u)^/(?:(?:p|reels?|tv)/[A-Za-z0-9_-]+|stories/[A-Za-z0-9_.-]+(?:/[0-9]+)?)/?$")
        .unwrap()
});

fn host(url: &Url) -> &str {
    url.host_str().unwrap_or("").trim_end_matches('.')
}

fn valid(url: &Url) -> bool {
    let domain = host(url);
    net::https(url)
        && (domain == "tiktok.com"
            || domain.ends_with(".tiktok.com")
            || matches!(domain, "tt.site" | "www.tt.site") && SHARE.is_match(url.path()))
}

fn video_id(path: &str) -> Option<String> {
    let path = percent_encoding::percent_decode_str(path).decode_utf8_lossy();
    let cap = TIKTOK_POST.captures(&path)?;
    cap.get(1)
        .or_else(|| cap.get(2))
        .map(|v| v.as_str().to_owned())
}

pub(crate) fn input_path(raw: &str) -> &str {
    let url = raw.split(['?', '#']).next().unwrap_or_default();
    let authority = url.split_once("://").map_or("", |(_, s)| s);
    authority.find('/').map_or("/", |i| &authority[i..])
}

fn redirect(current: &Url, location: &str) -> Result<Url> {
    let next = current.join(location).map_err(|_| Error::network())?;
    if !valid(&next) {
        return Err(Error::new(
            "upstream_network_error",
            "TikTok redirected outside its domain",
            502,
        ));
    }
    let path = next.path().trim_end_matches('/');
    if video_id(next.path()).is_none()
        && (matches!(path, "" | "/login" | "/foryou" | "/explore") || path.starts_with("/@"))
    {
        return Err(Error::link("TikTok link does not identify a post"));
    }
    Ok(next)
}

#[derive(serde::Serialize)]
pub(crate) struct ResolvedShare {
    #[serde(flatten)]
    post: Arc<Resolution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    comment_text: Option<String>,
}

fn shared_comment_id(url: &Url) -> Option<String> {
    let (_, id) = url
        .query_pairs()
        .find(|(key, _)| key == "share_comment_id")?;
    ((1..=20).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit()))
        .then(|| id.into_owned())
}

fn comment_text(data: &[u8], post_id: &str, comment_id: &str) -> Option<String> {
    let page: serde_json::Value = serde_json::from_slice(data).ok()?;
    if page["status_code"] != 0 {
        return None;
    }
    // TikTok can return ordinary ranked comments even when insert_ids is set.
    let comments = page["comments"].as_array()?;
    comments
        .iter()
        .flat_map(|c| std::iter::once(c).chain(super::array(&c["reply_comment"])))
        .find(|c| c["cid"] == comment_id && c["aweme_id"] == post_id)?
        .get("text")?
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

pub struct Resolver {
    clients: Vec<net::Transport>,
    next: AtomicUsize,
    gate: Gate,
    comment_gate: Gate,
    cache: Memo<Resolution>,
    ttl: Duration,
    attempts: usize,
    timeout: Duration,
}

impl Resolver {
    pub fn new(cfg: &Config, clients: Vec<net::Transport>) -> Self {
        Self {
            clients,
            next: AtomicUsize::new(0),
            gate: Gate::new(cfg.connections, cfg.max_queue),
            // Comments share the per-origin transport limit with www.tiktok.com
            // redirects. Reserve at least half for required traffic and never queue.
            comment_gate: Gate::new(cfg.connections / 2, 0),
            cache: Memo::new(cfg.cache_max, cfg.resolution_ttl),
            ttl: cfg.resolution_ttl,
            attempts: cfg.resolve_attempts,
            timeout: cfg.resolve_timeout,
        }
    }
    // Only the public resolution endpoint needs a quote. Keep transient
    // comment failures and user text out of the post and redirect caches.
    pub(crate) async fn resolve_share(
        &self,
        raw: &str,
        op: &crate::operation::Operation,
    ) -> Result<ResolvedShare> {
        let started = Instant::now();
        let post = self.resolve(raw, false, op).await?;
        let id = Url::parse(&post.resolved_url)
            .ok()
            .and_then(|url| shared_comment_id(&url));
        let comment_text = if let Some(id) = id {
            // Leave time for the response even when the caller has a shorter deadline.
            let deadline = started + self.timeout;
            let remaining = op
                .deadline
                .unwrap_or(deadline)
                .min(deadline)
                .saturating_duration_since(Instant::now());
            let budget = remaining
                .saturating_sub(Duration::from_millis(100))
                .min(Duration::from_secs(2));
            if budget.is_zero() {
                None
            } else {
                timeout(budget, self.fetch_comment(&post.source_id, &id))
                    .await
                    .ok()
                    .flatten()
            }
        } else {
            None
        };
        Ok(ResolvedShare { post, comment_text })
    }

    async fn fetch_comment(&self, post_id: &str, comment_id: &str) -> Option<String> {
        let _permit = self.comment_gate.try_acquire()?;
        let client = self.next_client()?;
        let response = client
            .send(|c| {
                c.get("https://www.tiktok.com/api/comment/list/")
                    .header(header::USER_AGENT, net::BROWSER)
                    .header(header::REFERER, "https://www.tiktok.com/")
                    .query(&[
                        ("aweme_id", post_id),
                        ("count", "1"),
                        ("cursor", "0"),
                        ("aid", "1988"),
                        ("insert_ids", comment_id),
                    ])
            })
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        let body = net::read_limited(response, 256 << 10).await.ok()?;
        comment_text(&body, post_id, comment_id)
    }

    fn next_client(&self) -> Option<&net::Transport> {
        let index = self.next.fetch_add(1, Ordering::Relaxed) % self.clients.len().max(1);
        self.clients.get(index)
    }

    pub async fn resolve(
        &self,
        raw: &str,
        refresh: bool,
        op: &crate::operation::Operation,
    ) -> Result<Arc<Resolution>> {
        // Any cached entry already passed URL validation when stored.
        if !refresh && let Some(hit) = self.cache.cache.get(raw) {
            return Ok(hit);
        }
        let url = Url::parse(raw)
            .ok()
            .filter(valid)
            .ok_or_else(|| Error::link("Only HTTPS TikTok URLs are accepted"))?;
        timeout(
            self.timeout,
            self.cache.lookup(raw, refresh, || async {
                let (source_id, resolved_url) = if let Some(id) = video_id(input_path(raw)) {
                    (id, raw.to_owned())
                } else {
                    let _permit = self.gate.acquire().await?;
                    let mut tries = 1;
                    let resolved = loop {
                        match self.follow(url.clone()).await {
                            Ok(dest) => break dest,
                            Err(e)
                                if e.code != "invalid_link"
                                    && tries < self.attempts
                                    && op.retry("resolution") =>
                            {
                                tries += 1
                            }
                            Err(e) => return Err(e),
                        }
                    };
                    let id = video_id(resolved.path())
                        .ok_or_else(|| Error::link("TikTok link does not identify a post"))?;
                    (id, resolved.into())
                };
                Ok((
                    Arc::new(Resolution {
                        platform: "tiktok",
                        source_id,
                        source_url: raw.into(),
                        resolved_url,
                    }),
                    Instant::now() + self.ttl,
                ))
            }),
        )
        .await?
    }
    async fn follow(&self, mut url: Url) -> Result<Url> {
        if host(&url) == "tt.site" {
            url.set_host(Some("www.tt.site"))
                .map_err(|_| Error::network())?;
        }
        let client = self
            .next_client()
            .ok_or_else(|| Error::unavailable("TikTok identities are not ready"))?;
        let jar = Jar::default();
        for _ in 0..10 {
            let res = client
                .send(|c| {
                    let mut req = c.get(url.clone()).header(header::USER_AGENT, net::BROWSER);
                    if let Some(cookie) = jar.cookies(&url) {
                        req = req.header(header::COOKIE, cookie);
                    }
                    req
                })
                .await?;
            match res.status().as_u16() {
                301 | 302 | 303 | 307 | 308 => {}
                400 | 404 | 410 => return Err(Error::link("Invalid or expired TikTok link")),
                n if n >= 400 => return Err(Error::status(n, "TikTok link resolution")),
                _ => return Err(Error::link("TikTok link does not identify a post")),
            }
            jar.set_cookies(&mut res.headers().get_all(header::SET_COOKIE).iter(), &url);
            let location = res
                .headers()
                .get(header::LOCATION)
                .and_then(|h| h.to_str().ok())
                .ok_or_else(|| {
                    Error::new(
                        "upstream_network_error",
                        "TikTok redirect lacks a location",
                        502,
                    )
                })?
                .to_owned();
            // Drain small redirect bodies so reqwest returns the proxy TLS
            // connection to the keep-alive pool for subsequent short links.
            if res.content_length().is_none_or(|n| n <= 4096) {
                let _ = timeout(Duration::from_millis(50), net::read_limited(res, 4096)).await;
            }
            url = redirect(&url, &location)?;
            if video_id(url.path()).is_some() {
                return Ok(url);
            }
        }
        Err(Error::new(
            "upstream_network_error",
            "TikTok redirect limit exceeded",
            502,
        ))
    }
}

pub struct InstagramLink {
    pub normalized: String,
    pub id: String,
    pub story: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    TikTok,
    Instagram,
    X,
    Pinterest,
}

impl Platform {
    pub fn name(self) -> &'static str {
        match self {
            Self::TikTok => "tiktok",
            Self::Instagram => "instagram",
            Self::X => "x",
            Self::Pinterest => "pinterest",
        }
    }
}

fn x_host(url: &Url) -> bool {
    url.port().is_none()
        && matches!(
            host(url),
            "x.com"
                | "www.x.com"
                | "mobile.x.com"
                | "twitter.com"
                | "www.twitter.com"
                | "mobile.twitter.com"
                | "m.twitter.com"
        )
}

pub struct XLink<'a> {
    pub id: &'a str,
    pub index: Option<usize>,
}

fn parse_x_path(path: &str) -> Option<(&str, Option<usize>)> {
    let trimmed = path.strip_prefix('/')?;
    let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
    let mut parts = trimmed.split('/');
    let first = parts.next()?;
    let second = parts.next()?;
    let status = if first == "i" && second == "web" {
        parts.next()?
    } else if (1..=15).contains(&first.len())
        && first
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        second
    } else {
        return None;
    };
    if !matches!(status, "status" | "statuses") {
        return None;
    }
    let id = parts.next()?;
    if !(1..=20).contains(&id.len())
        || !matches!(id.as_bytes()[0], b'1'..=b'9')
        || !id.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let index = match (parts.next(), parts.next(), parts.next()) {
        (None, None, None) => None,
        (Some("photo" | "video"), Some(num), None)
            if (1..=2).contains(&num.len())
                && matches!(num.as_bytes()[0], b'1'..=b'9')
                && num.bytes().all(|b| b.is_ascii_digit()) =>
        {
            Some(num.parse::<usize>().ok()? - 1)
        }
        _ => return None,
    };
    Some((id, index))
}

/// X share URLs number attachments from one across the whole mixed album.
/// The handle is only a hint. The returned post supplies the canonical author.
pub fn x(raw: &str) -> Result<XLink<'_>> {
    let raw = raw.trim();
    let url = Url::parse(raw)
        .ok()
        .filter(|u| net::https(u) && x_host(u))
        .ok_or_else(|| Error::link("Only HTTPS X or Twitter URLs are accepted"))?;
    let path = input_path(raw);
    let (id, index) = (path == url.path())
        .then(|| parse_x_path(path))
        .flatten()
        .ok_or_else(|| Error::link("Unsupported X post URL"))?;
    if id.parse::<u64>().is_err() {
        return Err(Error::link("Invalid X post ID"));
    }
    Ok(XLink { id, index })
}

/// Detect an HTTPS platform using the host rules enforced by each resolver.
pub fn detect(raw: &str) -> Result<Platform> {
    let u = Url::parse(raw.trim()).map_err(|_| Error::link("Unsupported URL"))?;
    if !net::https(&u) {
        return Err(Error::link(
            "Only HTTPS TikTok, Instagram, X or Pinterest URLs are accepted",
        ));
    }
    let domain = host(&u);
    if domain == "tiktok.com"
        || domain.ends_with(".tiktok.com")
        || matches!(domain, "tt.site" | "www.tt.site") && SHARE.is_match(u.path())
    {
        Ok(Platform::TikTok)
    } else if matches!(domain, "instagram.com" | "www.instagram.com") {
        Ok(Platform::Instagram)
    } else if x_host(&u) {
        Ok(Platform::X)
    } else if crate::pinterest::link(raw.trim(), &u).is_some() {
        Ok(Platform::Pinterest)
    } else {
        Err(Error::link(
            "Only HTTPS TikTok, Instagram, X or Pinterest URLs are accepted",
        ))
    }
}

pub fn instagram(raw: &str) -> Result<InstagramLink> {
    let u = Url::parse(raw.trim()).map_err(|_| Error::link("Invalid Instagram URL"))?;
    if !net::https(&u) || !matches!(host(&u), "instagram.com" | "www.instagram.com") {
        return Err(Error::link("Only HTTPS Instagram URLs are accepted"));
    }
    if !INSTAGRAM.is_match(u.path()) {
        return Err(Error::link("Unsupported Instagram URL"));
    }
    let path = u.path().trim_end_matches('/');
    let story = path
        .split('/')
        .nth(1)
        .is_some_and(|v| v.eq_ignore_ascii_case("stories"));
    Ok(InstagramLink {
        normalized: format!("https://www.instagram.com{path}/"),
        id: path.rsplit('/').next().unwrap_or("").into(),
        story,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn stalled_comments_leave_room_for_same_origin_redirects() {
        use crate::{operation::Operation, test_support::Server};
        use axum::{Router, extract::Request, response::Redirect};

        let started = Arc::new(tokio::sync::Notify::new());
        let signal = started.clone();
        let proxy = Server::new(Router::new().fallback(move |r: Request| {
            let signal = signal.clone();
            async move {
                if r.uri().path() == "/api/comment/list/" {
                    signal.notify_one();
                    return std::future::pending().await;
                }
                Redirect::temporary("https://www.tiktok.com/@user/video/456")
            }
        }))
        .await;
        let mut cfg = Config::fixture();
        cfg.connections = 2;
        let mut client = net::Transport::open_media_single(&proxy.url, cfg.connections).unwrap();
        client.mock_loopback_proxy();
        let resolver = Resolver::new(&cfg, vec![client]);
        let op = Operation::default();
        let shared = "https://www.tiktok.com/@user/video/123?share_comment_id=789";
        let stalled = resolver.resolve_share(shared, &op);
        tokio::pin!(stalled);
        tokio::select! {
            _ = started.notified() => {}
            _ = &mut stalled => panic!("comment request never reached the proxy"),
        }
        // A second lookup skips the optional request and both redirect permits remain available.
        let second = timeout(Duration::from_secs(1), resolver.resolve_share(shared, &op))
            .await
            .unwrap()
            .unwrap();
        assert!(second.comment_text.is_none());
        let _other_redirect = resolver.gate.try_acquire().unwrap();
        let post = timeout(
            Duration::from_secs(1),
            resolver.resolve("https://www.tiktok.com/t/other", false, &op),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(post.source_id, "456");
    }

    #[tokio::test]
    async fn inline_ids_use_original_decoded_path() {
        let r = Resolver::new(&Config::fixture(), vec![]);
        for url in [
            "https://www.tiktok.com/@x/video/123/../456?q=one two",
            "https://www.tiktok.com/@x/%76ideo/%31%32%33",
        ] {
            let value = r
                .resolve(url, false, &crate::operation::Operation::default())
                .await
                .unwrap();
            assert_eq!(value.source_id, "123");
            assert_eq!(value.resolved_url, url);
        }
    }
    #[test]
    fn only_trust_ids_after_validating_each_hop() {
        let current = Url::parse("https://vm.tiktok.com/abc/").unwrap();
        for location in [
            "https://www.tiktok.com.example.com/@a/video/123",
            "http://www.tiktok.com/@a/video/123",
            "https://user@www.tiktok.com/@a/video/123",
            "https://tt.site/t/fake/photo/123",
            "https://www.tt.site/t/test%2Fvideo%2F123",
            "https://m.tt.site/t/abc",
            "/login",
            "/@author",
            "/explore",
            "/",
        ] {
            assert!(redirect(&current, location).is_err(), "{location}");
        }
        for path in ["/@user/photo/123?x", "/v/123.html", "/@creator/video/123"] {
            assert_eq!(
                video_id(redirect(&current, path).unwrap().path()).as_deref(),
                Some("123")
            );
        }
        assert!(valid(
            &Url::parse("https://tt.site/t/ZSboJ1v8D/?x").unwrap()
        ));
    }
    #[test]
    fn canonical_instagram_paths() {
        let link = instagram("https://instagram.com/reels/DYm5N7px50o/?igsh=abc").unwrap();
        assert_eq!(
            link.normalized,
            "https://www.instagram.com/reels/DYm5N7px50o/"
        );
        assert_eq!(link.id, "DYm5N7px50o");
        assert_eq!(
            instagram("https://www.instagram.com/stories/user/123/")
                .unwrap()
                .id,
            "123"
        );
        assert!(instagram("https://instagram.com.example.com/p/abc").is_err());
        assert!(instagram("https://instagram.com/p/abc/xyz").is_err());
    }
}
