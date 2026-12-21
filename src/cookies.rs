//! Scope-preserving cookie storage. Expiry is always absolute across a restart.
use chrono::{DateTime, TimeDelta, Utc};
use cookie::Cookie;
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Clone, Copy, Default)]
enum Expiry {
    #[default]
    Unparsed,
    Never,
    At(DateTime<Utc>),
    Invalid,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Record {
    pub key: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    pub host_only: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub expires: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub same_site: String,
    pub creation: String,
    pub last_accessed: String,
    #[serde(skip)]
    expiry: Expiry,
}

pub fn valid_value(value: &str) -> bool {
    value.len() <= 8192 && value.bytes().all(|b| (0x20..0x7f).contains(&b))
}
pub fn valid_pair(name: &str, value: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_|~".contains(&b) || b == 96)
        && valid_value(value)
        && !value.contains([';', '\r', '\n'])
}
pub fn domain_match(host: &str, domain: &str) -> bool {
    host == domain || host.strip_suffix(domain).is_some_and(|s| s.ends_with('.'))
}

pub fn path_match(path: &str, scope: &str) -> bool {
    path == scope
        || path
            .strip_prefix(scope)
            .is_some_and(|s| scope.ends_with('/') || s.starts_with('/'))
}

impl Record {
    pub fn from_header(url: &Url, raw: &str) -> Option<Self> {
        let c = Cookie::parse(raw).ok()?;
        if c.partitioned() == Some(true) || !valid_pair(c.name(), c.value()) {
            return None;
        }
        let host = url.host_str()?;
        let mut host_only = c.domain().is_none();
        let domain = c.domain().unwrap_or(host).to_ascii_lowercase();
        if domain.is_empty()
            || domain.starts_with('.')
            || domain.ends_with('.')
            || !domain_match(host, &domain)
        {
            return None;
        }
        if !host_only
            && (psl::suffix_str(&domain) == Some(&domain)
                || host.parse::<std::net::IpAddr>().is_ok())
        {
            if host != domain {
                return None;
            }
            host_only = true;
        }
        let path = c.path().filter(|s| s.starts_with('/')).unwrap_or_else(|| {
            url.path()
                .rsplit_once('/')
                .map(|(dir, _)| dir)
                .filter(|s| !s.is_empty())
                .unwrap_or("/")
        });
        if c.name().len() + c.value().len() + path.len() + domain.len() > 8192 {
            return None;
        }
        let now = Utc::now();
        let expires = if let Some(age) = c.max_age() {
            Some(now + TimeDelta::seconds(age.whole_seconds().clamp(-1, 9_223_372_036)))
        } else {
            c.expires_datetime()
                .and_then(|v| DateTime::<Utc>::from_timestamp(v.unix_timestamp(), 0))
        };
        let expiry = expires.map_or(Expiry::Never, Expiry::At);
        Some(Self {
            key: c.name().to_owned(),
            value: c.value().to_owned(),
            domain,
            path: path.into(),
            secure: c.secure().unwrap_or(false),
            http_only: c.http_only().unwrap_or(false),
            host_only,
            expires: expires.map(|d| d.to_rfc3339()).unwrap_or_default(),
            same_site: c
                .same_site()
                .map(|s| s.to_string().to_ascii_lowercase())
                .unwrap_or_default(),
            creation: now.to_rfc3339(),
            last_accessed: now.to_rfc3339(),
            expiry,
        })
    }
    fn parse_expiry(&mut self) {
        if matches!(self.expiry, Expiry::Unparsed) {
            self.expiry = if self.expires.is_empty() || self.expires == "Infinity" {
                Expiry::Never
            } else if let Ok(t) = DateTime::parse_from_rfc3339(&self.expires) {
                Expiry::At(t.with_timezone(&Utc))
            } else {
                Expiry::Invalid
            };
        }
    }
    pub fn live(&self, now: DateTime<Utc>) -> bool {
        match self.expiry {
            Expiry::Never => true,
            Expiry::At(t) => t > now,
            Expiry::Invalid => false,
            Expiry::Unparsed => {
                self.expires.is_empty()
                    || self.expires == "Infinity"
                    || DateTime::parse_from_rfc3339(&self.expires).is_ok_and(|t| t > now)
            }
        }
    }
    pub fn scope_matches(&self, url: &Url) -> bool {
        let host = url.host_str().unwrap_or("");
        let domain = self.domain.trim_start_matches('.');
        (!self.secure || url.scheme() == "https")
            && (host == domain || !self.host_only && domain_match(host, domain))
            && path_match(url.path(), &self.path)
    }
    pub fn same_scope(&self, other: &Self) -> bool {
        self.domain == other.domain && self.path == other.path && self.key == other.key
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Jar {
    pub cookies: Vec<Record>,
}

impl Jar {
    pub fn prune(&mut self) {
        let now = Utc::now();
        self.cookies.retain_mut(|c| {
            c.parse_expiry();
            c.live(now) && valid_pair(&c.key, &c.value) && !c.domain.is_empty()
        });
    }
    pub fn set(&mut self, mut cookie: Record, limit: usize) {
        cookie.parse_expiry();
        let live = cookie.live(Utc::now());
        if let Some(i) = self.cookies.iter().position(|c| c.same_scope(&cookie)) {
            if live {
                cookie.creation = self.cookies[i].creation.clone();
                self.cookies[i] = cookie;
            } else {
                self.cookies.remove(i);
            }
        } else if live && self.cookies.len() < limit {
            self.cookies.push(cookie);
        }
    }
    pub fn matching(&self, url: &Url) -> Vec<&Record> {
        let now = Utc::now();
        let mut cookies = self
            .cookies
            .iter()
            .filter(|c| c.scope_matches(url) && c.live(now))
            .collect::<Vec<_>>();
        cookies.sort_by_key(|c| std::cmp::Reverse(c.path.len()));
        cookies
    }
}

pub mod snapshot {
    use super::*;
    use serde::{Deserializer, Serializer};
    pub fn serialize<S: Serializer>(jar: &Jar, s: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Saved<'a> {
            version: &'static str,
            store_type: &'static str,
            reject_public_suffixes: bool,
            cookies: Vec<&'a Record>,
        }
        let now = Utc::now();
        let mut cookies = jar
            .cookies
            .iter()
            .filter(|c| c.live(now))
            .collect::<Vec<_>>();
        cookies.sort_by_key(|c| (&c.domain, &c.path, &c.key));
        let snapshot = Saved {
            version: "tough-cookie@6.0.2",
            store_type: "MemoryCookieStore",
            reject_public_suffixes: true,
            cookies,
        };
        s.serialize_str(&serde_json::to_string(&snapshot).map_err(serde::ser::Error::custom)?)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Jar, D::Error> {
        let mut jar: Jar =
            serde_json::from_str(&String::deserialize(d)?).map_err(serde::de::Error::custom)?;
        jar.prune();
        Ok(jar)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cookie_scope_expiry_deletion_and_suffixes() {
        let origin = Url::parse("https://api.example.com/api/info").unwrap();
        let mut jar = Jar::default();
        for cookie in [
            "name=1; Domain=.example.com; Secure; Path=/",
            "name=2; HttpOnly",
            "other=3; Max-Age=60",
        ] {
            jar.set(Record::from_header(&origin, cookie).unwrap(), 128);
        }
        assert_eq!(jar.matching(&origin)[0].value, "2");
        assert_eq!(
            jar.matching(&Url::parse("https://x.example.com/api").unwrap())
                .len(),
            1
        );
        assert_eq!(
            jar.matching(&Url::parse("https://api.example.com/apix").unwrap())
                .len(),
            1
        );
        assert!(
            jar.matching(&Url::parse("http://x.example.com/api").unwrap())
                .is_empty()
        );
        for bad in [
            "bad=abc; Domain=com",
            "bad=abc; Domain=example.net",
            "bad key=1",
        ] {
            assert!(Record::from_header(&origin, bad).is_none());
        }
        jar.set(
            Record::from_header(&origin, "name=; Max-Age=0").unwrap(),
            128,
        );
        assert_eq!(jar.matching(&origin).len(), 2);
    }
}
