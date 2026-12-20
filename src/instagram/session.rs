use crate::{
    cookies::{Record, domain_match, path_match, valid_pair, valid_value},
    net::https,
};
use chrono::{DateTime, Utc};
use reqwest::{
    Url,
    header::{HeaderMap, SET_COOKIE},
};
use serde::{Deserialize, Serialize};

pub const API: &str = "https://i.instagram.com";
pub const BOOTSTRAP: &str = "https://b.i.instagram.com";
const ZERO: &str = "0001-01-01T00:00:00Z";

fn allowed(url: &Url) -> bool {
    #[cfg(test)]
    if url.scheme() == "http" && url.host_str() == Some("127.0.0.1") {
        return true;
    }
    https(url)
        && url.port().is_none()
        && matches!(
            url.host_str(),
            Some("i.instagram.com" | "b.i.instagram.com")
        )
}

#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct State {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub mid: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    www_claim: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    rur: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cookies: Vec<CookieScope>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
struct CookieScope {
    origin: String,
    cookie: SavedCookie,
}

// Historical session_state rows contain the PascalCase net/http cookie keys.
#[derive(Default, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, rename_all = "PascalCase")]
struct SavedCookie {
    name: String,
    value: String,
    path: String,
    domain: String,
    #[serde(default = "no_expiry")]
    expires: String,
    max_age: i64,
    secure: bool,
    #[serde(rename = "HttpOnly")]
    http_only: bool,
    partitioned: bool,
    same_site: i32,
    quoted: bool,
}
fn no_expiry() -> String {
    ZERO.into()
}

impl CookieScope {
    fn domain(&self) -> &str {
        if self.cookie.domain.is_empty() {
            self.origin
                .split_once("://")
                .map(|(_, h)| h.split(':').next().unwrap_or(""))
                .unwrap_or("")
        } else {
            &self.cookie.domain
        }
    }
    fn live(&self, now: DateTime<Utc>) -> bool {
        self.cookie.expires == ZERO
            || DateTime::parse_from_rfc3339(&self.cookie.expires).is_ok_and(|v| v > now)
    }
    fn same(&self, other: &Self) -> bool {
        self.domain() == other.domain()
            && self.cookie.name == other.cookie.name
            && self.cookie.path == other.cookie.path
    }
}

impl State {
    pub fn validate(&mut self) -> bool {
        if self.cookies.len() > 128
            || ![&self.mid, &self.www_claim, &self.rur]
                .iter()
                .all(|s| valid_value(s))
        {
            return false;
        }
        for saved in &mut self.cookies {
            let Ok(url) = Url::parse(&saved.origin) else {
                return false;
            };
            if !allowed(&url) {
                return false;
            }
            saved.origin = url.origin().ascii_serialization();
            let c = &mut saved.cookie;
            if c.partitioned
                || c.max_age != 0
                || !valid_pair(&c.name, &c.value)
                || c.name.len() + c.value.len() + c.domain.len() + c.path.len() > 8192
                || !valid_value(&c.path)
                || c.path.contains(';')
                || DateTime::parse_from_rfc3339(&c.expires).is_err()
            {
                return false;
            }
            if !c.path.starts_with('/') {
                c.path = "/".into();
            }
            if !c.domain.is_empty() {
                c.domain = c
                    .domain
                    .strip_prefix('.')
                    .unwrap_or(&c.domain)
                    .to_ascii_lowercase();
                if c.domain.starts_with('.')
                    || c.domain.ends_with('.')
                    || !domain_match(url.host_str().unwrap_or(""), &c.domain)
                    || psl::suffix_str(&c.domain) == Some(&c.domain)
                {
                    return false;
                }
            }
        }
        self.prune();
        true
    }
    fn prune(&mut self) {
        let now = Utc::now();
        self.cookies.retain(|c| c.live(now));
    }
    pub fn apply(&self, url: &Url, h: &mut HeaderMap) {
        if !allowed(url) {
            return;
        }
        for (name, value) in [
            ("x-mid", &self.mid),
            ("x-ig-www-claim", &self.www_claim),
            ("ig-u-rur", &self.rur),
        ] {
            if !value.is_empty()
                && let Ok(v) = value.parse()
            {
                h.insert(name, v);
            }
        }
        let now = Utc::now();
        let mut matches = self
            .cookies
            .iter()
            .filter(|c| {
                let host = url.host_str().unwrap_or("");
                (host == c.domain()
                    || !c.cookie.domain.is_empty() && domain_match(host, c.domain()))
                    && path_match(url.path(), &c.cookie.path)
                    && (!c.cookie.secure || url.scheme() == "https")
                    && c.live(now)
            })
            .collect::<Vec<_>>();
        matches.sort_by_key(|c| std::cmp::Reverse(c.cookie.path.len()));
        if !matches.is_empty() {
            let mut value = String::with_capacity(matches.len() * 32);
            for (i, c) in matches.iter().enumerate() {
                if i > 0 {
                    value.push_str("; ");
                }
                let SavedCookie {
                    name,
                    value: val,
                    quoted,
                    ..
                } = &c.cookie;
                value.push_str(name);
                value.push('=');
                if *quoted && !val.starts_with('"') {
                    value.push('"');
                    value.push_str(val);
                    value.push('"');
                } else {
                    value.push_str(val);
                }
            }
            if let Ok(v) = value.parse() {
                h.insert("cookie", v);
            }
        }
    }

    pub fn observe(&mut self, url: &Url, h: &HeaderMap) {
        if !allowed(url) {
            return;
        }
        for (name, target) in [
            ("ig-set-x-mid", &mut self.mid),
            ("x-ig-set-www-claim", &mut self.www_claim),
            ("ig-set-ig-u-rur", &mut self.rur),
        ] {
            let mut values = h.get_all(name).iter();
            if let Some(value) = values.next().and_then(|v| v.to_str().ok())
                && values.next().is_none()
                && valid_value(value)
            {
                *target = value.to_owned();
            }
        }
        self.prune();
        for raw in h.get_all(SET_COOKIE) {
            let Some(c) = raw.to_str().ok().and_then(|s| Record::from_header(url, s)) else {
                continue;
            };
            let live = c.live(Utc::now());
            let quoted = c.value.len() >= 2 && c.value.starts_with('"') && c.value.ends_with('"');
            let saved = CookieScope {
                origin: url.origin().ascii_serialization(),
                cookie: SavedCookie {
                    name: c.key,
                    value: if quoted {
                        c.value[1..c.value.len() - 1].into()
                    } else {
                        c.value
                    },
                    path: c.path,
                    quoted,
                    domain: if c.host_only { String::new() } else { c.domain },
                    secure: c.secure,
                    http_only: c.http_only,
                    expires: if c.expires.is_empty() {
                        no_expiry()
                    } else {
                        c.expires
                    },
                    same_site: match c.same_site.as_str() {
                        "lax" => 2,
                        "strict" => 3,
                        "none" => 4,
                        _ => 0,
                    },
                    ..Default::default()
                },
            };
            if let Some(index) = self.cookies.iter().position(|old| old.same(&saved)) {
                if live {
                    self.cookies[index] = saved;
                } else {
                    self.cookies.remove(index);
                }
            } else if live && self.cookies.len() < 128 {
                self.cookies.push(saved);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restore_go_cookie_scopes_and_isolate_private_headers() {
        let api = Url::parse(&format!("{API}/api/v1/")).unwrap();
        let mut s:State=serde_json::from_str(r#"{"mid":"fixture","cookies":[{"origin":"https://i.instagram.com","cookie":{"Name":"one","Value":"host","Path":"/","MaxAge":0,"Expires":"0001-01-01T00:00:00Z","HttpOnly":true}}]}"#).unwrap();
        assert!(s.validate());
        let mut h = HeaderMap::new();
        h.append(
            SET_COOKIE,
            "two=shared; Secure; Domain=.instagram.com; Path=/"
                .parse()
                .unwrap(),
        );
        h.append(SET_COOKIE, "bad=value; Domain=com".parse().unwrap());
        h.insert("ig-set-ig-u-rur", "private".parse().unwrap());
        s.observe(&api, &h);
        assert_eq!(s.cookies.len(), 2);
        let mut restored: State =
            serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
        assert!(restored.validate());
        let mut out = HeaderMap::new();
        restored.apply(&api, &mut out);
        assert_eq!(out["cookie"], "one=host; two=shared");
        assert_eq!(out["ig-u-rur"], "private");
        out.clear();
        restored.apply(&Url::parse(BOOTSTRAP).unwrap(), &mut out);
        assert_eq!(out["cookie"], "two=shared");
        for dest in [
            "https://cdn.instagram.com",
            "https://i.instagram.com:444",
            "http://i.instagram.com",
            "https://user@i.instagram.com",
        ] {
            out.clear();
            restored.apply(&Url::parse(dest).unwrap(), &mut out);
            assert!(out.is_empty());
        }
        restored.cookies[0].cookie.max_age = 60;
        assert!(!restored.validate());
    }
}
