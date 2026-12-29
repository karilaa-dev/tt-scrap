use crate::{Config, Error, Result};
use bytes::{Bytes, BytesMut};
use parking_lot::Mutex;
use reqwest::{Client, ClientBuilder, Proxy, Response, Url, redirect::Policy};
use std::{
    borrow::Borrow,
    collections::{HashMap, HashSet},
    hash::{Hash, Hasher},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Semaphore;

pub const METADATA_LIMIT: usize = 16 << 20;
const MEDIA_SHARDS: usize = 4;
pub const BROWSER: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

static CRYPTO: LazyLock<Arc<rustls::crypto::CryptoProvider>> = LazyLock::new(|| {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let _ = rustls::crypto::CryptoProvider::install_default((*provider).clone());
    provider
});

static ROOTS: LazyLock<Arc<rustls::RootCertStore>> = LazyLock::new(|| {
    Arc::new(rustls::RootCertStore::from_iter(
        webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
    ))
});

pub(crate) fn root_certs() -> Arc<rustls::RootCertStore> {
    ROOTS.clone()
}

pub(crate) fn client_builder_raw(proxy: &str, connections: usize) -> Result<ClientBuilder> {
    let _ = &*CRYPTO;
    // Follow redirects explicitly at the appropriate trust boundary. Disable
    // transparent request replay (especially important for Telegram uploads).
    // Configure generous HTTP/2 flow-control windows and 64 KiB frames so
    // high-RTT CDN downloads and Telegram uploads do not stall at the 64 KiB
    // HTTP/2 default window.
    let mut builder = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .tcp_nodelay(true)
        .connect_timeout(Duration::from_secs(15))
        .tcp_keepalive(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(300))
        .pool_max_idle_per_host(connections)
        .http2_initial_stream_window_size(Some(4 << 20))
        .http2_initial_connection_window_size(Some(16 << 20))
        .http2_max_frame_size(Some(64 << 10))
        .http2_keep_alive_interval(Some(Duration::from_secs(30)))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .http2_keep_alive_while_idle(true);
    if !proxy.is_empty() {
        builder = builder
            .proxy(Proxy::all(proxy).map_err(|_| Error::unavailable("Invalid proxy address"))?);
    }
    Ok(builder)
}

pub fn client_builder(proxy: &str, connections: usize) -> Result<ClientBuilder> {
    // Share the read-only WebPKI root store across all clients while keeping
    // each client's TLS session cache isolated per proxy/route.
    let mut tls = rustls::ClientConfig::builder_with_provider(CRYPTO.clone())
        .with_safe_default_protocol_versions()
        .map_err(|_| Error::internal())?
        .with_root_certificates(root_certs())
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(client_builder_raw(proxy, connections)?.use_preconfigured_tls(tls))
}

fn client_builder_raw_reqwest(proxy: &str, connections: usize) -> reqwest::Result<ClientBuilder> {
    let _ = &*CRYPTO;
    let mut tls = rustls::ClientConfig::builder_with_provider(CRYPTO.clone())
        .with_safe_default_protocol_versions()
        .expect("default TLS protocol versions")
        .with_root_certificates(root_certs())
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let mut builder = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .tcp_nodelay(true)
        .connect_timeout(Duration::from_secs(15))
        .tcp_keepalive(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(300))
        .pool_max_idle_per_host(connections)
        .http2_initial_stream_window_size(Some(4 << 20))
        .http2_initial_connection_window_size(Some(16 << 20))
        .http2_max_frame_size(Some(64 << 10))
        .http2_keep_alive_interval(Some(Duration::from_secs(30)))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .http2_keep_alive_while_idle(true)
        .use_preconfigured_tls(tls);
    if !proxy.is_empty() {
        builder = builder.proxy(Proxy::all(proxy)?);
    }
    Ok(builder)
}

pub fn client(proxy: &str, connections: usize) -> Result<Client> {
    Ok(client_builder(proxy, connections)?.build()?)
}

trait OriginKey {
    fn parts(&self) -> (&str, &str, u16);
}
impl PartialEq for dyn OriginKey + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.parts() == other.parts()
    }
}
impl Eq for dyn OriginKey + '_ {}
impl Hash for dyn OriginKey + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.parts().hash(state);
    }
}

#[derive(PartialEq, Eq)]
struct OwnedOrigin {
    scheme: String,
    host: String,
    port: u16,
}
impl OriginKey for OwnedOrigin {
    fn parts(&self) -> (&str, &str, u16) {
        (&self.scheme, &self.host, self.port)
    }
}
impl Hash for OwnedOrigin {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.parts().hash(state);
    }
}
impl<'a> Borrow<dyn OriginKey + 'a> for OwnedOrigin {
    fn borrow(&self) -> &(dyn OriginKey + 'a) {
        self
    }
}
struct BorrowedOrigin<'a>(&'a str, &'a str, u16);
impl OriginKey for BorrowedOrigin<'_> {
    fn parts(&self) -> (&str, &str, u16) {
        (self.0, self.1, self.2)
    }
}

struct ClientSpec {
    proxy: String,
    connections: usize,
}

impl ClientSpec {
    fn build(&self) -> reqwest::Result<Client> {
        #[cfg_attr(test, allow(unused_mut))]
        let mut builder = client_builder_raw_reqwest(&self.proxy, self.connections)?;
        #[cfg(not(test))]
        {
            let proxy_host = Url::parse(&self.proxy).ok().and_then(|u| {
                u.host_str()
                    .map(|h| h.trim_matches(['[', ']']).to_ascii_lowercase())
            });
            let scheme = Url::parse(&self.proxy).ok().map(|u| u.scheme().to_owned());
            if self.proxy.is_empty() || matches!(scheme.as_deref(), Some("socks5")) {
                builder = builder.dns_resolver(Arc::new(PublicDns {
                    exempt_host: proxy_host,
                }));
            }
        }
        builder.build()
    }
}

struct TransportShard {
    client: Mutex<Option<Client>>,
    in_flight: AtomicUsize,
}

struct TransportShardGuard {
    shards: Arc<[TransportShard]>,
    index: usize,
}

impl Drop for TransportShardGuard {
    fn drop(&mut self) {
        self.shards[self.index]
            .in_flight
            .fetch_sub(1, Ordering::AcqRel);
    }
}

/// The idle connection limit in reqwest does not limit in-flight downloads.
/// Share per-origin permits across a route's clients and hold them until the
/// response is consumed or dropped, including through redirects and retries.
/// Media transports additionally spread concurrent streams across `MEDIA_SHARDS`
/// lazily-initialized clients (preferring Shard 0 when idle) so multi-MB video
/// bursts to the same CDN host do not bottleneck on one HTTP/2 TCP tunnel while
/// idle/reserve accounts and proxies pay zero unused client memory.
#[derive(Clone)]
pub struct Transport {
    shards: Arc<[TransportShard]>,
    spec: Option<Arc<ClientSpec>>,
    #[cfg(test)]
    mock_proxy: bool,
    limit: usize,
    origins: Arc<Mutex<HashMap<OwnedOrigin, Arc<Semaphore>>>>,
}

impl Transport {
    pub fn new(client: Client, limit: usize) -> Self {
        Self {
            shards: Arc::from([TransportShard {
                client: Mutex::new(Some(client)),
                in_flight: AtomicUsize::new(0),
            }]),
            spec: None,
            #[cfg(test)]
            mock_proxy: false,
            limit,
            origins: Arc::default(),
        }
    }

    pub fn open(proxy: &str, limit: usize) -> Result<Self> {
        Ok(Self::new(client(proxy, limit)?, limit))
    }

    fn open_lazy(proxy: &str, limit: usize, count: usize) -> Result<Self> {
        // Validate proxy syntax eagerly at startup so invalid configuration
        // always fails closed before serving traffic.
        if !proxy.is_empty() {
            let _ = Proxy::all(proxy).map_err(|_| Error::unavailable("Invalid proxy address"))?;
        }
        let count = count.max(1);
        let per_shard = (limit / count).max(8);
        let mut shards = Vec::with_capacity(count);
        for _ in 0..count {
            shards.push(TransportShard {
                client: Mutex::new(None),
                in_flight: AtomicUsize::new(0),
            });
        }
        Ok(Self {
            shards: shards.into(),
            spec: Some(Arc::new(ClientSpec {
                proxy: proxy.to_owned(),
                connections: per_shard,
            })),
            #[cfg(test)]
            mock_proxy: false,
            limit,
            origins: Arc::default(),
        })
    }

    /// Open a single-client transport with public-IP DNS enforcement for API
    /// routes that must keep one warm connection per proxy.
    pub fn open_media_single(proxy: &str, limit: usize) -> Result<Self> {
        Self::open_lazy(proxy, limit, 1)
    }

    /// Open a lazily-sharded transport for upstream media fetches. Direct
    /// (non-proxied) transports enforce public-IP DNS resolution in non-test
    /// builds so untrusted media URLs or redirects cannot reach internal
    /// addresses.
    pub fn open_media(proxy: &str, limit: usize) -> Result<Self> {
        Self::open_lazy(proxy, limit, limit.clamp(1, MEDIA_SHARDS))
    }

    fn client_for(&self, index: usize) -> reqwest::Result<Client> {
        let mut slot = self.shards[index].client.lock();
        if let Some(client) = slot.as_ref() {
            return Ok(client.clone());
        }
        let spec = self
            .spec
            .as_ref()
            .expect("uninitialized shard requires a client spec");
        let built = spec.build()?;
        *slot = Some(built.clone());
        Ok(built)
    }

    fn pick_shard(&self) -> TransportShardGuard {
        for (i, shard) in self.shards.iter().enumerate() {
            if shard
                .in_flight
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return TransportShardGuard {
                    shards: self.shards.clone(),
                    index: i,
                };
            }
        }
        let mut best_idx = 0usize;
        let mut best_load = usize::MAX;
        for (i, shard) in self.shards.iter().enumerate() {
            let load = shard.in_flight.load(Ordering::Acquire);
            if load < best_load {
                best_load = load;
                best_idx = i;
            }
        }
        self.shards[best_idx]
            .in_flight
            .fetch_add(1, Ordering::AcqRel);
        TransportShardGuard {
            shards: self.shards.clone(),
            index: best_idx,
        }
    }

    fn slots(&self, url: &Url) -> Arc<Semaphore> {
        let key = BorrowedOrigin(
            url.scheme(),
            url.host_str().unwrap_or(""),
            url.port_or_known_default().unwrap_or(0),
        );
        let mut origins = self.origins.lock();
        if let Some(slots) = origins.get(&key as &dyn OriginKey) {
            return slots.clone();
        }
        // Keep frequently used origins inexpensive. Never retain an unbounded
        // list of hosts from old, signed CDN URLs.
        if origins.len() >= 64 {
            origins.retain(|_, slots| Arc::strong_count(slots) > 1);
        }
        let slots = Arc::new(Semaphore::new(self.limit));
        origins.insert(
            OwnedOrigin {
                scheme: key.0.to_owned(),
                host: key.1.to_owned(),
                port: key.2,
            },
            slots.clone(),
        );
        slots
    }

    // A loopback HTTP proxy can inspect the absolute request URI in unit
    // tests without a TLS test CA. The normal URL and redirect checks run
    // before this transport-only substitution.
    #[cfg(test)]
    pub(crate) fn mock_loopback_proxy(&mut self) {
        let address = Url::parse(&self.spec.as_ref().unwrap().proxy).unwrap();
        assert_eq!(address.host_str(), Some("127.0.0.1"));
        assert_eq!(address.scheme(), "http");
        self.mock_proxy = true;
    }

    pub async fn send(
        &self,
        build: impl FnOnce(&Client) -> reqwest::RequestBuilder,
    ) -> reqwest::Result<Response> {
        let shard = self.pick_shard();
        let client = self.client_for(shard.index)?;
        let request = build(&client).build()?;
        let permit = self
            .slots(request.url())
            .acquire_owned()
            .await
            .expect("transport slots stay open");
        #[cfg(test)]
        let request = if self.mock_proxy {
            let mut request = request;
            request.url_mut().set_scheme("http").unwrap();
            request
        } else {
            request
        };
        let mut response = client.execute(request).await?;
        response.extensions_mut().insert(Arc::new((permit, shard)));
        Ok(response)
    }
}

pub async fn read_limited(mut response: Response, max: usize) -> Result<Bytes> {
    if response.content_length().is_some_and(|n| n > max as u64) {
        return Err(Error::network());
    }
    let Some(first) = response.chunk().await? else {
        return Ok(Bytes::new());
    };
    if first.len() > max {
        return Err(Error::network());
    }
    let Some(second) = response.chunk().await? else {
        return Ok(first);
    };
    if first.len() + second.len() > max {
        return Err(Error::network());
    }
    let cap = response
        .content_length()
        .unwrap_or((first.len() + second.len()) as u64)
        .min(max as u64)
        .min(256 << 10) as usize;
    let mut body = BytesMut::with_capacity(cap.max(first.len() + second.len()));
    body.extend_from_slice(&first);
    body.extend_from_slice(&second);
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

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64)
        || (o[0] == 198 && (o[1] & 0xfe) == 18)
        || o[0] >= 240)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let s = ip.segments();
    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (s[0] & 0xfe00) == 0xfc00
        || (s[0] & 0xffc0) == 0xfe80
        || (s[0] == 0x2001 && s[1] == 0x0db8))
}

pub fn is_safe_media_host(host: &str) -> bool {
    let trimmed = host.trim_matches(['[', ']']).trim_end_matches('.');
    if trimmed.is_empty() {
        return false;
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return is_public_ip(ip);
    }
    let lower = trimmed.to_ascii_lowercase();
    !(lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal"))
}

pub fn valid_media_url_strict(url: &Url, https_only: bool) -> bool {
    let scheme_ok = if https_only {
        url.scheme() == "https"
    } else {
        matches!(url.scheme(), "http" | "https")
    };
    if !scheme_ok || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    is_safe_media_host(host)
}

pub fn valid_media_url(url: &Url, https_only: bool) -> bool {
    #[cfg(not(test))]
    {
        valid_media_url_strict(url, https_only)
    }
    #[cfg(test)]
    {
        let scheme_ok = if https_only {
            url.scheme() == "https"
        } else {
            matches!(url.scheme(), "http" | "https")
        };
        scheme_ok
            && url.username().is_empty()
            && url.password().is_none()
            && url.host_str().is_some()
    }
}

/// Core public-IP media URL validation shared between production lookups and
/// deterministic unit tests. Never caches positive authorization verdicts so
/// independently resolved destinations re-check DNS on every request and hop.
pub async fn check_media_url_with<F, Fut>(url: &Url, https_only: bool, resolve: F) -> bool
where
    F: FnOnce(String, u16) -> Fut,
    Fut: std::future::Future<Output = std::io::Result<Vec<std::net::SocketAddr>>>,
{
    if !valid_media_url_strict(url, https_only) {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let trimmed = host.trim_matches(['[', ']']);
    if trimmed.parse::<IpAddr>().is_ok() {
        return true;
    }
    let port = url.port_or_known_default().unwrap_or(443);
    let Ok(Ok(addrs)) =
        tokio::time::timeout(Duration::from_secs(5), resolve(trimmed.to_owned(), port)).await
    else {
        return false;
    };
    !addrs.is_empty() && addrs.iter().all(|addr| is_public_ip(addr.ip()))
}

/// Validate a media URL and, in non-test builds, verify with a fresh uncached
/// DNS lookup that resolution yields only public IP addresses.
#[cfg(test)]
pub async fn check_media_url(url: &Url, https_only: bool) -> bool {
    valid_media_url(url, https_only)
}

#[cfg(not(test))]
pub async fn check_media_url(url: &Url, https_only: bool) -> bool {
    check_media_url_with(url, https_only, |host, port| async move {
        let addrs = tokio::net::lookup_host((host.as_str(), port)).await?;
        Ok(addrs.collect())
    })
    .await
}

#[cfg(any(not(test), test))]
fn validate_resolved_addrs(
    host: &str,
    exempt_host: Option<&str>,
    addrs: Vec<std::net::SocketAddr>,
) -> std::io::Result<Vec<std::net::SocketAddr>> {
    if exempt_host.is_some_and(|e| e.eq_ignore_ascii_case(host.trim_matches(['[', ']']))) {
        return Ok(addrs);
    }
    if !is_safe_media_host(host) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "blocked non-public media host",
        ));
    }
    if addrs.is_empty() || addrs.iter().any(|a| !is_public_ip(a.ip())) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "blocked non-public media IP",
        ));
    }
    Ok(addrs)
}

#[cfg(not(test))]
struct PublicDns {
    exempt_host: Option<String>,
}

#[cfg(not(test))]
impl reqwest::dns::Resolve for PublicDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        let exempt_host = self.exempt_host.clone();
        Box::pin(async move {
            let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();
            let valid = validate_resolved_addrs(&host, exempt_host.as_deref(), addrs)
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            Ok(Box::new(valid.into_iter()) as reqwest::dns::Addrs)
        })
    }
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
        if self.prefix.len() > max {
            return Err(Error::network());
        }
        let first = tokio::time::timeout(idle, self.response.chunk()).await??;
        let Some(bytes) = first else {
            return Ok(self.prefix);
        };
        if bytes.len() > max - self.prefix.len() {
            return Err(Error::network());
        }
        if self.prefix.is_empty() {
            let second = tokio::time::timeout(idle, self.response.chunk()).await??;
            let Some(next) = second else {
                return Ok(bytes);
            };
            if next.len() > max - bytes.len() {
                return Err(Error::network());
            }
            let cap = self
                .length
                .unwrap_or((bytes.len() + next.len()) as u64)
                .min(max as u64)
                .min(256 << 10) as usize;
            let mut buf = BytesMut::with_capacity(cap.max(bytes.len() + next.len()));
            buf.extend_from_slice(&bytes);
            buf.extend_from_slice(&next);
            while let Some(chunk) = tokio::time::timeout(idle, self.response.chunk()).await?? {
                if chunk.len() > max - buf.len() {
                    return Err(Error::network());
                }
                buf.extend_from_slice(&chunk);
            }
            return Ok(buf.freeze());
        }
        let cap = self
            .length
            .unwrap_or((self.prefix.len() + bytes.len()) as u64)
            .min(max as u64)
            .min(256 << 10) as usize;
        let mut buf = BytesMut::with_capacity(cap.max(self.prefix.len() + bytes.len()));
        buf.extend_from_slice(&self.prefix);
        buf.extend_from_slice(&bytes);
        while let Some(chunk) = tokio::time::timeout(idle, self.response.chunk()).await?? {
            if chunk.len() > max - buf.len() {
                return Err(Error::network());
            }
            buf.extend_from_slice(&chunk);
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

    #[test]
    fn media_host_and_ip_policy_blocks_private_addresses() {
        for blocked in [
            "localhost",
            "api.localhost",
            "service.internal",
            "printer.local",
            "127.0.0.1",
            "10.0.0.5",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "[::1]",
            "[fc00::1]",
            "[fe80::1]",
            "[::ffff:127.0.0.1]",
            "[::ffff:169.254.169.254]",
        ] {
            assert!(!is_safe_media_host(blocked), "{blocked} must be blocked");
        }
        for allowed in [
            "scontent.cdninstagram.com",
            "v16-webapp.tiktok.com",
            "1.1.1.1",
        ] {
            assert!(is_safe_media_host(allowed), "{allowed} must be allowed");
        }
        assert!(!valid_media_url(
            &Url::parse("http://scontent.cdninstagram.com/a.jpg").unwrap(),
            true
        ));
        assert!(valid_media_url(
            &Url::parse("https://scontent.cdninstagram.com/a.jpg").unwrap(),
            true
        ));
    }

    #[test]
    fn media_transport_fans_concurrent_streams_across_shards_and_reuses_shard_zero() {
        let transport = Transport::open_media("", 16).unwrap();
        assert_eq!(transport.shards.len(), MEDIA_SHARDS);
        let g0 = transport.pick_shard();
        assert_eq!(g0.index, 0);
        drop(g0);
        // Idle reuse stays pinned to Shard 0.
        let g0 = transport.pick_shard();
        let g1 = transport.pick_shard();
        let g2 = transport.pick_shard();
        let g3 = transport.pick_shard();
        assert_eq!([g0.index, g1.index, g2.index, g3.index], [0, 1, 2, 3]);
        drop((g0, g1, g2, g3));
        assert!(
            transport
                .shards
                .iter()
                .all(|s| s.in_flight.load(Ordering::Acquire) == 0)
        );
    }

    #[tokio::test]
    async fn production_dns_policy_blocks_rebinding_mixed_private_and_insecure_schemes() {
        use std::net::SocketAddr;
        let url = Url::parse("https://cdn.example.com/video.mp4").unwrap();
        let pub_addr: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let priv_addr: SocketAddr = "127.0.0.1:443".parse().unwrap();
        let cgnat_addr: SocketAddr = "100.64.0.1:443".parse().unwrap();

        // Public-only answers pass; a subsequent rebind to private fails immediately (no stale cache).
        assert!(check_media_url_with(&url, true, |_, _| async move { Ok(vec![pub_addr]) }).await);
        assert!(!check_media_url_with(&url, true, |_, _| async move { Ok(vec![priv_addr]) }).await);
        // Mixed public + private answers must fail closed.
        assert!(
            !check_media_url_with(
                &url,
                true,
                |_, _| async move { Ok(vec![pub_addr, cgnat_addr]) }
            )
            .await
        );
        // Empty answers and resolver errors fail closed.
        assert!(!check_media_url_with(&url, true, |_, _| async move { Ok(vec![]) }).await);
        assert!(
            !check_media_url_with(&url, true, |_, _| async move {
                Err(std::io::Error::other("dns failed"))
            })
            .await
        );
        // HTTP fails when https_only is enforced, and credentials fail always.
        let http_url = Url::parse("http://cdn.example.com/video.mp4").unwrap();
        assert!(
            !check_media_url_with(&http_url, true, |_, _| async move { Ok(vec![pub_addr]) }).await
        );
        let cred_url = Url::parse("https://user:pass@cdn.example.com/video.mp4").unwrap();
        assert!(
            !check_media_url_with(&cred_url, true, |_, _| async move { Ok(vec![pub_addr]) }).await
        );

        // Connect-time resolver validation exempts only the configured proxy host.
        assert!(
            validate_resolved_addrs("proxy.internal", Some("proxy.internal"), vec![priv_addr])
                .is_ok()
        );
        assert!(
            validate_resolved_addrs(
                "target.example.com",
                Some("proxy.internal"),
                vec![priv_addr]
            )
            .is_err()
        );
        assert!(
            validate_resolved_addrs("target.example.com", Some("proxy.internal"), vec![pub_addr])
                .is_ok()
        );
    }

    #[tokio::test]
    async fn media_transport_cas_shard_selection_spreads_simultaneous_workers() {
        let transport = Transport::open_media("", 16).unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(MEDIA_SHARDS));
        let hold = Arc::new(tokio::sync::Barrier::new(MEDIA_SHARDS));
        let mut tasks = Vec::new();
        for _ in 0..MEDIA_SHARDS {
            let t = transport.clone();
            let b = barrier.clone();
            let h = hold.clone();
            tasks.push(tokio::spawn(async move {
                b.wait().await;
                let guard = t.pick_shard();
                let idx = guard.index;
                h.wait().await;
                drop(guard);
                idx
            }));
        }
        let mut picked = Vec::new();
        for t in tasks {
            picked.push(t.await.unwrap());
        }
        picked.sort_unstable();
        assert_eq!(picked, (0..MEDIA_SHARDS).collect::<Vec<_>>());
    }
}
