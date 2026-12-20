use crate::{Config, Error, Result};
use bytes::{Bytes, BytesMut};
use parking_lot::Mutex;
use reqwest::{Client, ClientBuilder, Proxy, Response, Url, redirect::Policy};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Semaphore;

pub const METADATA_LIMIT: usize = 16 << 20;
pub const BROWSER: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

pub fn client_builder(proxy: &str, connections: usize) -> Result<ClientBuilder> {
    static TLS: std::sync::Once = std::sync::Once::new();
    TLS.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
    // Follow redirects explicitly at the appropriate trust boundary. Disable
    // transparent request replay (especially important for Telegram uploads).
    let mut builder = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(15))
        .tcp_keepalive(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(connections);
    if !proxy.is_empty() {
        builder = builder
            .proxy(Proxy::all(proxy).map_err(|_| Error::unavailable("Invalid proxy address"))?);
    }
    Ok(builder)
}

pub fn client(proxy: &str, connections: usize) -> Result<Client> {
    Ok(client_builder(proxy, connections)?.build()?)
}

/// The idle connection limit in reqwest does not limit in-flight downloads.
/// Share per-origin permits across a route's clients and hold them until the
/// response is consumed or dropped, including through redirects and retries.
#[derive(Clone)]
pub struct Transport {
    client: Client,
    limit: usize,
    origins: Arc<Mutex<HashMap<url::Origin, Arc<Semaphore>>>>,
}

impl Transport {
    pub fn new(client: Client, limit: usize) -> Self {
        Self {
            client,
            limit,
            origins: Arc::default(),
        }
    }

    pub fn open(proxy: &str, limit: usize) -> Result<Self> {
        Ok(Self::new(client(proxy, limit)?, limit))
    }

    fn slots(&self, origin: url::Origin) -> Arc<Semaphore> {
        let mut origins = self.origins.lock();
        if let Some(slots) = origins.get(&origin) {
            return slots.clone();
        }
        // Keep frequently used origins inexpensive. Never retain an unbounded
        // list of hosts from old, signed CDN URLs.
        if origins.len() >= 64 {
            origins.retain(|_, slots| Arc::strong_count(slots) > 1);
        }
        let slots = Arc::new(Semaphore::new(self.limit));
        origins.insert(origin, slots.clone());
        slots
    }

    pub async fn send(
        &self,
        build: impl FnOnce(&Client) -> reqwest::RequestBuilder,
    ) -> reqwest::Result<Response> {
        let request = build(&self.client).build()?;
        let permit = self
            .slots(request.url().origin())
            .acquire_owned()
            .await
            .expect("transport slots stay open");
        let mut response = self.client.execute(request).await?;
        response.extensions_mut().insert(Arc::new(permit));
        Ok(response)
    }
}

pub async fn read_limited(mut response: Response, max: usize) -> Result<Bytes> {
    if response.content_length().is_some_and(|n| n > max as u64) {
        return Err(Error::network());
    }
    let mut body =
        BytesMut::with_capacity(response.content_length().unwrap_or(0).min(65536) as usize);
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > max {
            return Err(Error::network());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body.freeze())
}

pub fn endpoint(raw: &str) -> std::result::Result<(String, String), &'static str> {
    if raw.is_empty() {
        return Ok(("direct".into(), String::new()));
    }
    let invalid = "invalid proxy address";
    let url = if raw.contains("://") {
        Url::parse(raw).map_err(|_| invalid)?
    } else {
        let mut parts = raw.split(':');
        let (Some(host), Some(port)) = (parts.next(), parts.next()) else {
            return Err(invalid);
        };
        let mut u = Url::parse(&format!("http://{host}:{port}")).map_err(|_| invalid)?;
        match (parts.next(), parts.next(), parts.next()) {
            (Some(user), Some(password), None) => {
                u.set_username(user).map_err(|_| invalid)?;
                u.set_password(Some(password)).map_err(|_| invalid)?;
            }
            (None, None, None) => {}
            _ => return Err(invalid),
        }
        u
    };
    if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
        return Err(invalid);
    }
    let host = url
        .host_str()
        .ok_or(invalid)?
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
    let default = match url.scheme() {
        "http" => 80,
        "https" => 443,
        "socks5" | "socks5h" => 1080,
        _ => return Err("unsupported proxy scheme"),
    };
    Ok((
        format!("{host}:{}", url.port().unwrap_or(default)),
        url.as_str().trim_end_matches('/').to_owned(),
    ))
}

pub fn proxies(cfg: &Config) -> std::result::Result<Vec<(String, String)>, &'static str> {
    let mut routes = Vec::new();
    if !cfg.proxy_file.is_empty() {
        let data =
            std::fs::read_to_string(&cfg.proxy_file).map_err(|_| "cannot open PROXY_FILE")?;
        let mut keys = HashSet::new();
        for line in data
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
        {
            let entry = endpoint(line)?;
            if keys.insert(entry.0.clone()) {
                routes.push(entry);
            }
        }
    }
    if cfg.include_host {
        routes.push(endpoint("")?);
    }
    Ok(routes)
}

pub fn https(url: &Url) -> bool {
    url.scheme() == "https"
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
}

pub struct MediaResponse {
    pub response: Response,
    pub prefix: Bytes,
    // reqwest reports the remaining length. Capture the original before
    // platform-specific response inspection consumes a prefix.
    pub length: Option<u64>,
}

impl From<Response> for MediaResponse {
    fn from(response: Response) -> Self {
        Self {
            length: response.content_length(),
            response,
            prefix: Bytes::new(),
        }
    }
}

impl MediaResponse {
    pub async fn peek(&mut self, len: usize, idle: Duration) -> Result<&[u8]> {
        if self.prefix.len() >= len {
            return Ok(&self.prefix[..len]);
        }
        let mut buf = std::mem::take(&mut self.prefix)
            .try_into_mut()
            .unwrap_or_else(|b| BytesMut::from(b.as_ref()));
        while buf.len() < len {
            let Some(chunk) = tokio::time::timeout(idle, self.response.chunk()).await?? else {
                break;
            };
            if buf.is_empty() && chunk.len() >= len {
                self.prefix = chunk;
                return Ok(&self.prefix[..len]);
            }
            buf.extend_from_slice(&chunk);
        }
        self.prefix = buf.freeze();
        Ok(&self.prefix[..self.prefix.len().min(len)])
    }
    pub async fn read(mut self, max: usize, idle: Duration) -> Result<Bytes> {
        let mut buf = BytesMut::new();
        if self.prefix.len() > max {
            return Err(Error::network());
        }
        buf.extend_from_slice(&self.prefix);
        while let Some(bytes) = tokio::time::timeout(idle, self.response.chunk()).await?? {
            if bytes.len() > max - buf.len() {
                return Err(Error::network());
            }
            buf.extend_from_slice(&bytes);
        }
        Ok(buf.freeze())
    }
}

pub fn header<'a>(headers: &'a reqwest::header::HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
}

pub fn retry_after(value: &str) -> Duration {
    if let Ok(n) = value.parse::<f64>()
        && n.is_finite()
    {
        return Duration::from_secs_f64(n.clamp(0., 86400.));
    }
    httpdate::parse_http_date(value)
        .ok()
        .and_then(|date| date.duration_since(std::time::SystemTime::now()).ok())
        .unwrap_or_default()
        .min(Duration::from_secs(86400))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn transport_holds_capacity_through_body_and_isolates_origins() {
        use crate::test_support::Server;
        use axum::Router;
        let server = || Server::new(Router::new().fallback(|| async { "fixture" }));
        let (a, b) = tokio::join!(server(), server());
        let transport = Transport::open("", 1).unwrap();
        let first = transport.send(|c| c.get(&a.url)).await.unwrap();
        let clone = transport.clone();
        let second = clone.send(|c| c.get(&a.url));
        tokio::pin!(second);
        assert!(futures_util::poll!(&mut second).is_pending());
        let other = transport.send(|c| c.get(&b.url)).await.unwrap();
        assert_eq!(other.text().await.unwrap(), "fixture");
        assert!(futures_util::poll!(&mut second).is_pending());
        drop(first);
        let result = tokio::time::timeout(Duration::from_secs(2), second)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.text().await.unwrap(), "fixture");
    }

    #[test]
    fn stable_proxy_keys_hide_credentials() {
        assert_eq!(
            endpoint("HOST:8080:alice:abc@def").unwrap(),
            (
                "host:8080".into(),
                "http://alice:abc%40def@host:8080".into()
            )
        );
        assert_eq!(endpoint("socks5h://host").unwrap().0, "host:1080");
        assert_eq!(
            endpoint("https://u:pwd@example.org/").unwrap().0,
            "example.org:443"
        );
        for invalid in [
            "host",
            "host:no",
            "ftp://host",
            "https://host/path",
            "http://host?x",
        ] {
            assert!(endpoint(invalid).is_err());
        }
    }
}
