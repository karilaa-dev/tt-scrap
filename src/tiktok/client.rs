use crate::{
    Error, Result,
    cookies::{Jar, Record},
    net::{self, METADATA_LIMIT, MediaResponse},
    platform::{array, integer, text},
};
use bytes::Bytes;
use chrono::Utc;
use parking_lot::Mutex;
use reqwest::{
    Method, Response, Url,
    header::{self, HeaderMap},
};
use serde_json::Value;
use std::time::Duration;
use tokio::time::timeout;

use super::{
    codec::invalid,
    detail::Aweme,
    failure::{classify, detail_response, json_response, restricted},
    protocol,
    session::{Session, app_host, server_id},
};

const ACCOUNT_NAMES: [&str; 3] = ["sid_tt", "sessionid", "sessionid_ss"];
const DEFAULT_WAIT: Duration = Duration::from_secs(60);

/// Only an account-assisted call gets a private copy. Its server updates,
/// including deletions, live for the redirect chain and never enter the DB.
struct AccountJar<'a> {
    token: &'a str,
    jar: Jar,
    scopes: Vec<Record>,
}

fn cookies(jar: &Jar, account: Option<&AccountJar<'_>>, url: &Url) -> String {
    let selected = jar.matching(url);
    let mut out = String::with_capacity(selected.len() * 32 + 96);
    let push = |out: &mut String, k: &str, v: &str| {
        if !out.is_empty() {
            out.push_str("; ");
        }
        out.push_str(k);
        out.push('=');
        out.push_str(v);
    };
    for r in &selected {
        if !ACCOUNT_NAMES.contains(&r.key.as_str()) {
            push(&mut out, &r.key, &r.value);
        }
    }
    if let Some(account) = account
        && app_host(url)
        && url.path().starts_with("/aweme/")
    {
        for name in ACCOUNT_NAMES {
            if !account
                .scopes
                .iter()
                .any(|c| c.key == name && c.scope_matches(url))
            {
                push(&mut out, name, account.token);
            } else if let Some(r) = selected.iter().find(|r| r.key == name) {
                push(&mut out, name, &r.value);
            }
        }
    }
    out
}

fn accept(jar: &mut Jar, mut scopes: Option<&mut Vec<Record>>, url: &Url, headers: &HeaderMap) {
    jar.prune();
    for value in headers.get_all(header::SET_COOKIE) {
        let Some(cookie) = value
            .to_str()
            .ok()
            .and_then(|s| Record::from_header(url, s))
        else {
            continue;
        };
        if ACCOUNT_NAMES.contains(&cookie.key.as_str()) {
            let Some(scopes) = scopes.as_mut() else {
                continue;
            };
            scopes.push(cookie.clone());
        }
        jar.set(cookie, 512);
    }
}

fn next_url(current: &Url, location: &str, has_body: bool) -> Result<Url> {
    let next = current.join(location).map_err(|_| Error::network())?;
    if location.is_empty() || !net::valid_media_url(&next, true) {
        return Err(Error::network());
    }
    let bootstrap = |u: &Url| {
        u.host_str().is_some_and(|h| {
            [".tiktokv.com", ".tiktokv.us", ".tiktokv.eu"]
                .iter()
                .any(|suffix| h.ends_with(suffix))
        })
    };
    let related = matches!(
        current.path(),
        "/service/2/device_register/" | "/ms/get_seed"
    ) && current.path() == next.path()
        && bootstrap(current)
        && bootstrap(&next);
    if has_body && next.origin() != current.origin() && !related {
        return Err(Error::network());
    }
    Ok(next)
}

pub struct App {
    pub session: Mutex<Session>,
    http: net::Transport,
    direct: Option<net::Transport>,
    bootstrap: tokio::sync::Mutex<()>,
    origins: [Url; 3],
}

pub(crate) async fn classify_media_response(
    mut res: MediaResponse,
    idle: Duration,
) -> Result<MediaResponse> {
    let status = res.response.status().as_u16();
    let mime = net::header(res.response.headers(), "content-type")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let bad = status >= 400
        || !net::header(res.response.headers(), "tt_block").is_empty()
        || mime == "application/json"
        || mime.ends_with("+json");
    if bad
        || status == 200
            && res
                .peek(512, idle)
                .await?
                .trim_ascii_start()
                .starts_with(b"{")
    {
        json_response(res, 256 << 10, idle).await?;
        return Err(invalid());
    }
    Ok(res)
}

impl App {
    pub fn new(session: Session, http: net::Transport, direct: Option<net::Transport>) -> Self {
        Self {
            session: Mutex::new(session),
            http,
            direct,
            bootstrap: tokio::sync::Mutex::new(()),
            origins: [
                "https://log-va.tiktokv.com",
                "https://mssdk-va.tiktokv.com",
                "https://api19-va.tiktokv.com",
            ]
            .map(|s| Url::parse(s).unwrap()),
        }
    }
    #[cfg(test)]
    pub fn set_origins(&mut self, origin: &str) {
        self.origins = std::array::from_fn(|_| Url::parse(origin).unwrap());
    }

    async fn request(
        &self,
        original: Url,
        body: Option<Vec<u8>>,
        mut headers: HeaderMap,
        account: &str,
        media_wait: Option<Duration>,
    ) -> Result<Response> {
        let mut url = self.session.lock().route(original.clone());
        let mut account = (!account.is_empty()).then(|| AccountJar {
            token: account,
            jar: self.session.lock().cookies.clone(),
            scopes: vec![],
        });
        let mut body = body.map(Bytes::from);
        for key in [
            "cookie",
            "authorization",
            "x-argus",
            "x-ladon",
            "x-khronos",
            "x-ss-req-ticket",
            "x-tt-store-region",
            "x-tt-store-region-src",
        ] {
            headers.remove(key);
        }
        for _ in 0..6 {
            if !matches!(url.scheme(), "https" | "http")
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err(Error::network());
            }
            let app = app_host(&url);
            let mut out = headers.clone();
            {
                let mut session = self.session.lock();
                out.insert(
                    header::USER_AGENT,
                    session
                        .profile
                        .user_agent()
                        .parse()
                        .map_err(|_| invalid())?,
                );
                let jar = account.as_ref().map_or(&session.cookies, |a| &a.jar);
                let cookie = cookies(jar, account.as_ref(), &url);
                if !cookie.is_empty() {
                    out.insert(header::COOKIE, cookie.parse().map_err(|_| invalid())?);
                }
                if app && !session.store_region.is_empty() {
                    out.insert(
                        "x-tt-store-region",
                        session.store_region.parse().map_err(|_| invalid())?,
                    );
                    out.insert(
                        "x-tt-store-region-src",
                        header::HeaderValue::from_static("did"),
                    );
                }
                if app
                    && original.path().starts_with("/aweme/")
                    && url.path().starts_with("/aweme/")
                {
                    protocol::sign(
                        &url,
                        body.as_deref().unwrap_or_default(),
                        &mut session,
                        &mut out,
                    )?;
                }
            }
            let http = if media_wait.is_some() && !app {
                self.direct.as_ref().unwrap_or(&self.http)
            } else {
                &self.http
            };
            let method = if body.is_some() {
                Method::POST
            } else {
                Method::GET
            };
            let send = http.send(|c| {
                let mut request = c.request(method, url.clone()).headers(out);
                if let Some(body) = &body {
                    request = request.body(body.clone());
                }
                request
            });
            let res = timeout(media_wait.unwrap_or(DEFAULT_WAIT), send).await??;
            if let Some(a) = account.as_mut() {
                accept(&mut a.jar, Some(&mut a.scopes), &url, res.headers());
            } else if res.headers().contains_key(header::SET_COOKIE) {
                accept(&mut self.session.lock().cookies, None, &url, res.headers());
            }
            let status = res.status().as_u16();
            if !matches!(status, 301 | 302 | 303 | 307 | 308) {
                return Ok(res);
            }
            url = next_url(&url, net::header(res.headers(), "location"), body.is_some())?;
            if media_wait.is_some() && !net::check_media_url(&url, true).await {
                return Err(Error::network());
            }
            if matches!(status, 301..=303) {
                body = None;
                headers.remove(header::CONTENT_TYPE);
            }
        }
        Err(Error::network())
    }

    async fn register_locked(&self) -> Result<()> {
        let (url, body) = {
            let s = self.session.lock();
            if s.registered() {
                return Ok(());
            }
            protocol::register(self.origins[0].clone(), &s)?
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/octet-stream;tt-data=a"),
        );
        headers.insert(
            "x-tt-request-tag",
            header::HeaderValue::from_static("t=0;n=1"),
        );
        let res = self.request(url, Some(body), headers, "", None).await?;
        let region = net::header(res.headers(), "x-tt-store-region").to_owned();
        let data = json_response(res.into(), METADATA_LIMIT, DEFAULT_WAIT).await?;
        let (device, install) = (text(&data["device_id_str"]), text(&data["install_id_str"]));
        if !server_id(&device) || !server_id(&install) {
            return Err(invalid());
        }
        let mut rules = array(&data["tnc_data"]["ttnet_dispatch_actions"])
            .iter()
            .filter(|v| {
                v["action"] == "tc"
                    || v["action"] == "dispatch" && v["param"]["dispatch_strategy"] == 1
            })
            .cloned()
            .collect::<Vec<_>>();
        rules.sort_by_key(|v| integer(&v["act_priority"]));
        let mut session = self.session.lock();
        session.identity.kind = "registered".into();
        session.identity.device_id = device;
        session.identity.install_id = install;
        session.identity.device_token = text(&data["device_token"]);
        session.identity.registered_at = Some(Utc::now());
        session.routing_rules = Some(rules);
        session.store_region = region;
        Ok(())
    }

    pub async fn register(&self) -> Result<()> {
        let _lock = self.bootstrap.lock().await;
        self.register_locked().await
    }

    async fn bootstrap(&self) -> Result<()> {
        // Fast path: avoid acquiring the async bootstrap mutex when already
        // registered with a fresh SDK seed (99.9%+ of TikTok API calls).
        {
            let s = self.session.lock();
            if s.registered()
                && s.sdk.as_ref().is_some_and(|sdk| {
                    let now = Utc::now();
                    (0..3600).contains(&(now - sdk.fetched_at).num_seconds())
                        && sdk.fetched_at <= now
                })
            {
                return Ok(());
            }
        }
        let _lock = self.bootstrap.lock().await;
        self.register_locked().await?;
        let (url, body) = {
            let s = self.session.lock();
            if s.sdk.as_ref().is_some_and(|sdk| {
                let now = Utc::now();
                (0..3600).contains(&(now - sdk.fetched_at).num_seconds()) && sdk.fetched_at <= now
            }) {
                return Ok(());
            }
            protocol::seed(self.origins[1].clone(), &s.identity)?
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/octet-stream"),
        );
        let res = self.request(url, Some(body), headers, "", None).await?;
        if !res.status().is_success() || !net::header(res.headers(), "tt_block").is_empty() {
            json_response(res.into(), METADATA_LIMIT, DEFAULT_WAIT).await?;
            return Err(invalid());
        }
        let bytes = net::read_limited(res, METADATA_LIMIT).await?;
        self.session.lock().sdk = Some(protocol::decode_seed(&bytes)?);
        Ok(())
    }

    /// Fetch an app feed page for the existing identity diagnostic. This
    /// operation is deliberately separate from the public HTTP routes.
    pub async fn feed_page(&self, cursor: &str, page: u32) -> Result<Value> {
        self.bootstrap().await?;
        let mut url = self.origins[2].clone();
        url.set_path("/aweme/v1/feed/");
        let first = page == 0;
        let feed_count = (u64::from(page) * 12).to_string();
        protocol::common(
            &mut url,
            &self.session.lock(),
            &[
                ("type", "0"),
                ("count", "12"),
                ("max_cursor", cursor),
                ("min_cursor", "-1"),
                ("pull_type", if first { "0" } else { "2" }),
                ("is_cold_start", if first { "1" } else { "0" }),
                ("req_from", "enter_auto"),
                ("feed_count", &feed_count),
                ("volume", "0"),
            ],
            Utc::now(),
        );
        let response = self.request(url, None, HeaderMap::new(), "", None).await?;
        json_response(response.into(), METADATA_LIMIT, DEFAULT_WAIT).await
    }

    async fn detail_once(&self, id: &str, account: &str) -> Result<Aweme> {
        if !(10..=25).contains(&id.len()) || !server_id(id) {
            return Err(Error::upstream("The TikTok app request failed."));
        }
        self.bootstrap().await?;
        let mut url = self.origins[2].clone();
        url.set_path("/aweme/v1/aweme/detail/");
        protocol::common(
            &mut url,
            &self.session.lock(),
            &[
                ("aweme_id", id),
                ("origin_type", "others"),
                ("request_source", "0"),
                ("share_scene", "1"),
            ],
            Utc::now(),
        );
        let res = self
            .request(url, None, HeaderMap::new(), account, None)
            .await?;
        let env = detail_response(res.into(), METADATA_LIMIT, DEFAULT_WAIT, id).await?;
        let status_code = env.status_code;
        let msg = env.message().to_owned();
        env.into_aweme(id).ok_or_else(|| {
            let e = classify(200, status_code, &msg, false);
            if restricted(&e) {
                e
            } else {
                classify(404, 0, "", false)
            }
        })
    }

    pub async fn detail(&self, id: &str, token: &str) -> Result<Aweme> {
        match self.detail_once(id, "").await {
            Err(e) if restricted(&e) && !token.is_empty() => {
                fallback(e, self.detail_once(id, token).await)
            }
            result => result,
        }
    }

    async fn media_once(
        &self,
        mut url: Url,
        mut headers: HeaderMap,
        token: &str,
        wait: Duration,
        idle: Duration,
    ) -> Result<MediaResponse> {
        if app_host(&url) && url.path().starts_with("/aweme/") {
            self.bootstrap().await?;
            if url.path().contains("/aweme/v1/play") {
                protocol::common(&mut url, &self.session.lock(), &[], Utc::now());
            }
        }
        headers.insert(
            header::ACCEPT_ENCODING,
            header::HeaderValue::from_static("identity"),
        );
        let res = MediaResponse::from(self.request(url, None, headers, token, Some(wait)).await?);
        classify_media_response(res, idle).await
    }

    pub async fn media(
        &self,
        url: Url,
        headers: HeaderMap,
        token: &str,
        wait: Duration,
        idle: Duration,
    ) -> Result<MediaResponse> {
        if !net::check_media_url(&url, false).await {
            return Err(Error::network());
        }
        match self
            .media_once(url.clone(), headers.clone(), "", wait, idle)
            .await
        {
            Err(e) if restricted(&e) && !token.is_empty() && app_host(&url) => {
                fallback(e, self.media_once(url, headers, token, wait, idle).await)
            }
            result => result,
        }
    }
}

fn fallback<T>(original: Error, result: Result<T>) -> Result<T> {
    match result {
        Err(e) if restricted(&e) || e.code == "upstream_blocked" => Err(original),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[tokio::test]
    async fn concurrent_pages_share_registration_and_seed() {
        use crate::test_support::Server;
        use axum::{Router, http::Uri, response::IntoResponse};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::SeqCst},
        };
        let registrations = Arc::new(AtomicUsize::new(0));
        let seeds = Arc::new(AtomicUsize::new(0));
        let (registered, seeded) = (registrations.clone(), seeds.clone());
        let server=Server::new(Router::new().fallback(move |uri:Uri|{
            let (r,s)=(registered.clone(),seeded.clone());
            async move {
                match uri.path(){
                    "/service/2/device_register/"=>{
                        r.fetch_add(1,SeqCst);
                        r#"{"device_id_str":"1234567890123456","install_id_str":"2345678901234567"}"#.into_response()
                    }
                    "/ms/get_seed"=>{
                        s.fetch_add(1,SeqCst);
                        include_bytes!("../../tests/fixtures/sdk-seed.bin").as_slice().into_response()
                    }
                    "/aweme/v1/feed/"=>{
                        let query=url::form_urlencoded::parse(uri.query().unwrap().as_bytes()).collect::<std::collections::HashMap<_,_>>();
                        let first=query["max_cursor"]=="0";
                        assert_eq!(query["feed_count"],if first{"0"}else{"12"});
                        assert_eq!(query["is_cold_start"],if first{"1"}else{"0"});
                        axum::Json(json!({"aweme_list":[{"aweme_id":query["max_cursor"]}]})).into_response()
                    }
                    _=>panic!("unexpected mock path"),
                }
            }
        })).await;
        let mut client = App::new(Session::fresh(), net::Transport::open("", 3).unwrap(), None);
        client.set_origins(&server.url);
        let (a, b) = tokio::join!(client.feed_page("0", 0), client.feed_page("123", 1));
        assert_eq!(a.unwrap()["aweme_list"][0]["aweme_id"], "0");
        assert_eq!(b.unwrap()["aweme_list"][0]["aweme_id"], "123");
        assert_eq!(registrations.load(SeqCst), 1);
        assert_eq!(seeds.load(SeqCst), 1);
        assert!(client.session.lock().valid());
    }

    #[test]
    fn account_changes_never_restore_deleted_tokens_or_cross_origins() {
        let u = Url::parse("https://api19-va.tiktokv.com/aweme/v1/aweme/detail/").unwrap();
        let mut jar = AccountJar {
            token: "private",
            jar: Jar::default(),
            scopes: vec![],
        };
        assert!(cookies(&jar.jar, Some(&jar), &u).contains("sessionid=private"));
        let mut h = HeaderMap::new();
        h.append(
            header::SET_COOKIE,
            "sessionid=; Path=/; Max-Age=0".parse().unwrap(),
        );
        h.append(
            header::SET_COOKIE,
            "sid_tt=updated; Path=/; Secure".parse().unwrap(),
        );
        accept(&mut jar.jar, Some(&mut jar.scopes), &u, &h);
        let sent = cookies(&jar.jar, Some(&jar), &u);
        assert!(sent.contains("sid_tt=updated") && !sent.contains("sessionid="));
        for other in [
            "https://cdn.example/video",
            "https://api19-va.tiktokv.com/unrelated",
            "https://tiktokv.com.example.org/aweme/detail",
        ] {
            assert!(cookies(&jar.jar, Some(&jar), &Url::parse(other).unwrap()).is_empty());
        }
        assert!(cookies(&jar.jar, None, &u).is_empty());
        assert!(next_url(&u, "http://other.example", false).is_err());
        assert!(next_url(&u, "https://other.example", true).is_err());
    }
}
