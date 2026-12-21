use super::codec::random;
use crate::{cache::fast_uuid, cookies::Jar, platform::array};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use lru::LruCache;
use parking_lot::Mutex;
use rand::seq::SliceRandom;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{num::NonZeroUsize, sync::LazyLock};
use url::Url;
use uuid::Uuid;

pub const VERSION: &str = "47.1.4";
pub const PACKAGE: &str = "com.zhiliaoapp.musically";
pub const MANIFEST: i64 = 2024701040;
pub const CODE: i64 = 470104;

#[derive(Deserialize)]
struct Device {
    model: String,
    brand: String,
    manufacturer: String,
    resolution: String,
    dpi: i32,
    releases: Vec<Release>,
}
#[derive(Deserialize)]
struct Release {
    android: u8,
    build: String,
}
static DEVICES: LazyLock<Vec<Device>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../data/tiktok-devices.json"))
        .expect("embedded device catalog")
});

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub model: String,
    pub brand: String,
    pub manufacturer: String,
    pub os_version: String,
    pub os_api: i32,
    pub build: String,
    pub resolution: String,
    pub dpi: i32,
    pub language: String,
    pub region: String,
    pub timezone: String,
    pub timezone_offset: i32,
    pub channel: String,
}
impl Profile {
    pub fn pick() -> Self {
        let mut rng = rand::thread_rng();
        let device = DEVICES.choose(&mut rng).expect("embedded devices");
        let release = device
            .releases
            .choose(&mut rng)
            .expect("embedded Android releases");
        Self {
            model: device.model.clone(),
            brand: device.brand.clone(),
            manufacturer: device.manufacturer.clone(),
            os_version: release.android.to_string(),
            os_api: if release.android == 12 {
                31
            } else {
                i32::from(release.android) + 20
            },
            build: release.build.clone(),
            resolution: device.resolution.clone(),
            dpi: device.dpi,
            language: "en".into(),
            region: "US".into(),
            timezone: "Etc/UTC".into(),
            timezone_offset: 0,
            channel: "googleplay".into(),
        }
    }
    pub fn user_agent(&self) -> String {
        format!(
            "{PACKAGE}/{MANIFEST} (Linux; U; Android {}; {}_{}; {}; Build/{})",
            self.os_version, self.language, self.region, self.model, self.build
        )
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    pub kind: String,
    pub clientudid: String,
    pub openudid: String,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub device_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub install_id: String,
    #[serde(default)]
    pub device_token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registered_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Sdk {
    pub seed: String,
    pub algorithm: u8,
    pub fetched_at: DateTime<Utc>,
    #[serde(default)]
    pub request_count: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub version: u8,
    pub identity: Identity,
    pub profile: Profile,
    #[serde(with = "crate::cookies::snapshot")]
    pub cookies: Jar,
    #[serde(default)]
    pub routing_rules: Option<Vec<Value>>,
    #[serde(default)]
    pub store_region: String,
    pub sdk: Option<Sdk>,
}

pub fn server_id(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('0') && s.bytes().all(|v| v.is_ascii_digit())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Bootstrap {
    Register,
    FetchSeed,
    Ready,
}

impl Session {
    pub fn fresh() -> Self {
        Self {
            version: 1,
            identity: Identity {
                kind: "local".into(),
                clientudid: fast_uuid().to_string(),
                openudid: hex::encode(random::<10>()),
                created_at: Utc::now(),
                device_id: String::new(),
                install_id: String::new(),
                device_token: String::new(),
                registered_at: None,
            },
            profile: Profile::pick(),
            cookies: Jar::default(),
            routing_rules: Some(Vec::new()),
            store_region: String::new(),
            sdk: None,
        }
    }

    pub fn registered(&self) -> bool {
        self.identity.kind == "registered"
    }

    pub(super) fn bootstrap(&self, now: DateTime<Utc>) -> Bootstrap {
        if !self.registered() {
            Bootstrap::Register
        } else if self.sdk.as_ref().is_some_and(|sdk| {
            sdk.fetched_at <= now && now - sdk.fetched_at < chrono::Duration::hours(1)
        }) {
            Bootstrap::Ready
        } else {
            Bootstrap::FetchSeed
        }
    }

    pub fn valid(&self) -> bool {
        let i = &self.identity;
        let p = &self.profile;
        self.version == 1
            && i.clientudid.len() == 36
            && Uuid::parse_str(&i.clientudid).is_ok()
            && (13..=20).contains(&i.openudid.len())
            && i.openudid.bytes().all(|b| b.is_ascii_hexdigit())
            && (i.kind == "local"
                || self.registered()
                    && server_id(&i.device_id)
                    && server_id(&i.install_id)
                    && i.registered_at.is_some())
            && !p.model.is_empty()
            && !p.brand.is_empty()
            && !p.manufacturer.is_empty()
            && !p.build.is_empty()
            && p.os_version
                .split('.')
                .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            && p.os_api > 0
            && p.resolution
                .split_once('*')
                .is_some_and(|(a, b)| server_id(a) && server_id(b))
            && p.dpi > 0
            && p.language.len() >= 2
            && p.region.len() == 2
            && !p.timezone.is_empty()
            && !p.channel.is_empty()
            && self.sdk.as_ref().is_none_or(|s| {
                (1..=8).contains(&s.algorithm)
                    && STANDARD.decode(&s.seed).is_ok_and(|v| v.len() == 98)
            })
    }

    pub fn route(&self, mut url: Url) -> Url {
        let Some(rules) = self.routing_rules.as_deref().filter(|r| !r.is_empty()) else {
            return url;
        };
        for rule in rules {
            let p = &rule["param"];
            let host = url.host_str().unwrap_or("");
            let path = url.path();
            let hosts = array(&p["host_group"]).iter().filter_map(Value::as_str);
            if !hosts
                .into_iter()
                .any(|s| s == "*" || s == host || s.starts_with("*.") && host.ends_with(&s[1..]))
            {
                continue;
            }
            let group = |key: &str| array(&p[key]).iter().filter_map(Value::as_str);
            if !(group("contain_group").any(|s| path.contains(s))
                || group("equal_group").any(|s| s == path)
                || group("prefixes_group").any(|s| path.starts_with(s))
                || group("pattern_group").any(|s| pattern(s, path)))
            {
                continue;
            }
            let target = match rule["action"].as_str() {
                Some("tc") => p["host_replace"].as_str(),
                Some("dispatch") if p["dispatch_strategy"] == 1 => {
                    p["strategy_info"][host].as_str()
                }
                _ => None,
            };
            if let Some(target) = target.filter(|s| ROUTE_HOST.is_match(s)) {
                let _ = url.set_host(Some(target));
                let _ = url.set_port(None);
            }
        }
        url
    }
}

static APP_HOST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|\.)tiktok[vw]?\.(com|us|eu)$").unwrap());
static ROUTE_HOST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9.-]+\.tiktok[vw]?\.(com|us|eu)$").unwrap());
static PATTERNS: LazyLock<Mutex<LruCache<String, Option<Regex>>>> =
    LazyLock::new(|| Mutex::new(LruCache::new(NonZeroUsize::new(1024).unwrap())));

pub fn is_app_host_name(url: &Url) -> bool {
    url.host_str()
        .is_some_and(|h| APP_HOST.is_match(h.trim_end_matches('.')))
}

pub fn app_host(url: &Url) -> bool {
    crate::net::https(url) && is_app_host_name(url)
}

fn pattern(s: &str, path: &str) -> bool {
    if s.len() > 4096 {
        return false;
    }
    let cached = PATTERNS.lock().get(s).cloned();
    let regex = cached.unwrap_or_else(|| {
        let re = regex::RegexBuilder::new(s)
            .size_limit(256 * 1024)
            .build()
            .ok();
        PATTERNS.lock().put(s.to_owned(), re.clone());
        re
    });
    regex.is_some_and(|re| re.is_match(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn bootstrap_requires_registration_and_a_seed_less_than_an_hour_old() {
        let mut s = Session::fresh();
        let now = Utc::now();
        assert_eq!(s.bootstrap(now), Bootstrap::Register);
        s.identity.kind = "registered".into();
        assert_eq!(s.bootstrap(now), Bootstrap::FetchSeed);
        s.sdk = Some(Sdk {
            seed: String::new(),
            algorithm: 1,
            fetched_at: now,
            request_count: 0,
        });
        assert_eq!(
            s.bootstrap(now - chrono::Duration::nanoseconds(1)),
            Bootstrap::FetchSeed
        );
        assert_eq!(s.bootstrap(now), Bootstrap::Ready);
        assert_eq!(
            s.bootstrap(now + chrono::Duration::seconds(3599)),
            Bootstrap::Ready
        );
        assert_eq!(
            s.bootstrap(now + chrono::Duration::hours(1)),
            Bootstrap::FetchSeed
        );
        s.identity.kind = "local".into();
        assert_eq!(s.bootstrap(now), Bootstrap::Register);
    }

    #[test]
    fn catalog_and_session_roundtrip() {
        assert!(!DEVICES.is_empty());
        for d in DEVICES.iter() {
            assert!(!d.releases.is_empty());
            assert!(
                d.releases
                    .iter()
                    .all(|r| (12..=17).contains(&r.android) && !r.build.is_empty())
            );
        }
        let s = Session::fresh();
        assert!(s.valid());
        let raw = serde_json::to_value(s).unwrap();
        assert!(raw["cookies"].is_string());
        assert!(raw["profile"]["osApi"].is_number());
        assert!(raw["identity"].get("deviceId").is_none());
        let mut restored: Session = serde_json::from_value(raw).unwrap();
        assert!(restored.valid());
        restored.identity.kind = "registered".into();
        assert!(!restored.valid());
    }
    #[test]
    fn trusted_ordered_routes() {
        let mut s = Session::fresh();
        s.routing_rules = Some(vec![
            json!({"action":"tc","param":{"host_group":["*.tiktokv.com"],"pattern_group":["(","^/aweme/"],"host_replace":"a.tiktokv.com"}}),
            json!({"action":"dispatch","param":{"host_group":["*"],"dispatch_strategy":1,"strategy_info":{"a.tiktokv.com":"b.tiktokv.us"},"contain_group":["/feed/"]}}),
            json!({"action":"tc","param":{"host_group":["*"],"prefixes_group":["/"],"host_replace":"outside.example"}}),
        ]);
        let routed = s.route(Url::parse("https://test.tiktokv.com/aweme/v1/feed/?x=1").unwrap());
        assert_eq!(routed.as_str(), "https://b.tiktokv.us/aweme/v1/feed/?x=1");
        assert!(app_host(&routed));
    }
}
