use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use data_encoding::BASE32_NOPAD;
use hmac::{Hmac, Mac};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha1::Sha1;
use std::collections::{HashMap, HashSet};
use url::Url;
use zeroize::Zeroizing;

use super::device;
use crate::{
    Error, Result,
    cookies::{domain_match, path_match, valid_pair},
};

const MAX: usize = 100;

#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Credentials {
    pub username: String,
    pub password: String,
    pub totp_secret: String,
    pub device_profile: String,
    pub cookies: Option<Value>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct Backup {
    pub username: String,
    pub password: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub totp_secret: String,
    pub user_id: String,
}

impl Credentials {
    pub fn backup(&self, user_id: &str) -> Option<Backup> {
        (!self.password.is_empty()).then(|| Backup {
            username: self.username.clone(),
            password: self.password.clone(),
            totp_secret: self.totp_secret.clone(),
            user_id: user_id.into(),
        })
    }
}

pub fn invalid() -> Error {
    Error::new(
        "invalid_account_import",
        "Supply up to 100 accounts with browser cookies and/or username, password and a valid TOTP secret",
        422,
    )
}

pub fn totp_key(input: &str) -> Result<Zeroizing<Vec<u8>>> {
    let value = input.trim();
    let mut secret = value.to_owned();
    if value
        .get(..10)
        .is_some_and(|s| s.eq_ignore_ascii_case("otpauth://"))
    {
        let u = Url::parse(value).map_err(|_| invalid())?;
        if u.host_str() != Some("totp") || !u.username().is_empty() || u.password().is_some() {
            return Err(invalid());
        }
        let values = u.query_pairs().collect::<HashMap<_, _>>();
        for (key, expected) in [("algorithm", "SHA1"), ("digits", "6"), ("period", "30")] {
            if values
                .get(key)
                .is_some_and(|v| !v.is_empty() && !v.eq_ignore_ascii_case(expected))
            {
                return Err(invalid());
            }
        }
        secret = values.get("secret").ok_or_else(invalid)?.to_string();
    }
    secret.retain(|c| !c.is_whitespace());
    secret.make_ascii_uppercase();
    let bytes = Zeroizing::new(
        BASE32_NOPAD
            .decode(secret.trim_end_matches('=').as_bytes())
            .map_err(|_| invalid())?,
    );
    if bytes.len() < 10 {
        return Err(invalid());
    }
    Ok(bytes)
}
pub fn totp(key: &[u8], seconds: i64) -> String {
    let mut mac = Hmac::<Sha1>::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(&(seconds / 30).to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let n = (digest[19] & 15) as usize;
    let code = u32::from_be_bytes(digest[n..n + 4].try_into().unwrap()) & 0x7fffffff;
    format!("{:06}", code % 1_000_000)
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct BrowserCookie {
    name: String,
    value: String,
    domain: String,
    path: String,
    host_only: bool,
    session: bool,
    expiration_date: f64,
}

pub fn cookie_session(raw: &Value, allow_expired: bool) -> Result<(String, String)> {
    let mut jar = HashMap::new();
    for item in raw.as_array().ok_or_else(invalid)? {
        let c = BrowserCookie::deserialize(item).map_err(|_| invalid())?;
        let domain = c.domain.strip_prefix('.').unwrap_or(&c.domain);
        if !matches!(
            domain,
            "instagram.com" | "www.instagram.com" | "i.instagram.com"
        ) || !valid_pair(&c.name, &c.value)
            || !c.path.starts_with('/')
            || c.path.contains([';', '\r', '\n'])
        {
            return Err(invalid());
        }
        if !matches!(c.name.as_str(), "sessionid" | "ds_user_id")
            || !domain_match("i.instagram.com", domain)
            || c.host_only && domain != "i.instagram.com"
            || !path_match("/api/v1/accounts/current_user/", &c.path)
        {
            continue;
        }
        let scope = (domain.to_owned(), c.path, c.name);
        if !allow_expired
            && !c.session
            && c.expiration_date != 0.
            && c.expiration_date <= chrono::Utc::now().timestamp() as f64
        {
            jar.remove(&scope);
        } else {
            jar.insert(scope, c.value);
        }
    }
    let mut values = HashMap::new();
    for ((_, _, name), v) in jar {
        if values.insert(name, v).is_some() {
            return Err(invalid());
        }
    }
    let id = values.remove("ds_user_id").ok_or_else(invalid)?;
    let raw = values.remove("sessionid").ok_or_else(invalid)?;
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) || raw.is_empty() {
        return Err(invalid());
    }
    for (i, b) in raw.bytes().enumerate() {
        if b == b'%'
            && !raw
                .as_bytes()
                .get(i + 1..i + 3)
                .is_some_and(|s| s.iter().all(u8::is_ascii_hexdigit))
        {
            return Err(invalid());
        }
    }
    let session = percent_decode_str(&raw)
        .decode_utf8()
        .map_err(|_| invalid())?;
    let token = STANDARD.encode(json!({"ds_user_id":id,"sessionid":session}).to_string());
    Ok((format!("Bearer IGT:2:{token}"), id))
}

fn parse_csv(raw: &[u8]) -> Result<Vec<Credentials>> {
    let mut reader = csv::Reader::from_reader(raw);
    let header = reader.headers().map_err(|_| invalid())?.clone();
    let columns = header
        .iter()
        .enumerate()
        .map(|(i, k)| (k.trim().trim_start_matches('\u{feff}'), i))
        .collect::<HashMap<_, _>>();
    if columns.len() != header.len()
        || ![
            "User ID / Email Address",
            "Password",
            "First Secret Question",
        ]
        .iter()
        .all(|s| columns.contains_key(s))
    {
        return Err(invalid());
    }
    let mut rows = Vec::new();
    for record in reader.records() {
        let record = record.map_err(|_| invalid())?;
        if rows.len() >= MAX {
            return Err(invalid());
        }
        let col = |s: &str| columns.get(s).and_then(|i| record.get(*i)).unwrap_or("");
        let cookies = match col("Cookies").trim() {
            "" => None,
            s => Some(serde_json::from_str(s).map_err(|_| invalid())?),
        };
        rows.push(Credentials {
            username: col("User ID / Email Address").into(),
            password: col("Password").into(),
            totp_secret: col("First Secret Question").into(),
            device_profile: col("Device Profile").into(),
            cookies,
        });
    }
    Ok(rows)
}

fn cookie_export(raw: &[u8]) -> Result<Vec<Credentials>> {
    let mut rows = Vec::new();
    for v in serde_json::Deserializer::from_slice(raw).into_iter::<Value>() {
        if rows.len() >= MAX {
            return Err(invalid());
        }
        rows.push(Credentials {
            cookies: Some(v.map_err(|_| invalid())?),
            ..Default::default()
        });
    }
    Ok(rows)
}

fn validate(mut rows: Vec<Credentials>) -> Result<Vec<Credentials>> {
    if !(1..=MAX).contains(&rows.len()) {
        return Err(invalid());
    }
    let mut names = HashSet::new();
    let mut ids = HashSet::new();
    for row in &mut rows {
        let username = row.username.trim();
        row.username = username
            .strip_prefix('\'')
            .unwrap_or(username)
            .trim()
            .into();
        row.device_profile = row.device_profile.trim().into();
        device::check(&row.device_profile)?;
        if let Some(cookies) = &row.cookies {
            let (_, id) = cookie_session(cookies, !row.password.is_empty())?;
            if !ids.insert(id) {
                return Err(invalid());
            }
            if row.username.is_empty() && row.password.is_empty() && row.totp_secret.is_empty() {
                continue;
            }
        }
        if !(1..=254).contains(&row.username.len())
            || !(1..=1024).contains(&row.password.len())
            || row.totp_secret.len() > 2048
            || !names.insert(row.username.to_lowercase())
            || row.username.contains(['\r', '\n', '\0'])
        {
            return Err(invalid());
        }
        if !row.totp_secret.is_empty() {
            totp_key(&row.totp_secret)?;
        }
    }
    Ok(rows)
}

pub async fn parse(content_type: &str, raw: Bytes) -> Result<Vec<Credentials>> {
    let mime = content_type
        .parse::<mime::Mime>()
        .map_err(|_| Error::invalid())?;
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Upload {
        #[serde(default)]
        accounts: Option<Vec<Credentials>>,
    }
    let without_bom = |bytes: Bytes| {
        if bytes.starts_with(b"\xef\xbb\xbf") {
            bytes.slice(3..)
        } else {
            bytes
        }
    };
    let rows = match mime.essence_str() {
        "text/plain" => cookie_export(&without_bom(raw))?,
        "text/csv" => parse_csv(&raw)?,
        "multipart/form-data" => {
            let boundary = multer::parse_boundary(content_type).map_err(|_| Error::invalid())?;
            let mut data = multer::Multipart::new(
                futures_util::stream::once(async move { Ok::<_, std::io::Error>(raw) }),
                boundary,
            );
            let file = data
                .next_field()
                .await
                .map_err(|_| Error::invalid())?
                .ok_or_else(Error::invalid)?;
            if file.name() != Some("file") || file.file_name().is_none_or(str::is_empty) {
                return Err(Error::invalid());
            }
            let bytes = without_bom(file.bytes().await.map_err(|_| Error::invalid())?);
            if data
                .next_field()
                .await
                .map_err(|_| Error::invalid())?
                .is_some()
            {
                return Err(Error::invalid());
            }
            if bytes.trim_ascii_start().starts_with(b"[") {
                cookie_export(&bytes)?
            } else {
                parse_csv(&bytes)?
            }
        }
        "application/json" if raw.trim_ascii_start().starts_with(b"[") => {
            let cookies = serde_json::from_slice::<Value>(&raw).map_err(|_| Error::invalid())?;
            vec![Credentials {
                cookies: Some(cookies),
                ..Default::default()
            }]
        }
        "application/json" => serde_json::from_slice::<Option<Upload>>(&raw)
            .map_err(|_| Error::invalid())?
            .and_then(|u| u.accounts)
            .unwrap_or_default(),
        _ => {
            return Err(Error::new(
                "unsupported_media_type",
                "Use text/plain cookie exports, text/csv, multipart/form-data with file, or application/json",
                415,
            ));
        }
    };
    validate(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn authenticator_vectors_and_uri() {
        let key =
            totp_key("otpauth://totp/example?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&digits=6")
                .unwrap();
        for (t, expected) in [
            (59, "287082"),
            (1111111109, "081804"),
            (1111111111, "050471"),
            (1234567890, "005924"),
            (2000000000, "279037"),
            (20000000000, "353130"),
        ] {
            assert_eq!(totp(&key, t), expected);
        }
        assert!(totp_key("otpauth://totp/example?secret=GEZDGNBVGY3TQOJQ&digits=8").is_err());
    }
    #[tokio::test]
    async fn csv_and_json_preserve_passwords() {
        let csv = "\u{feff}User ID / Email Address,Password,First Secret Question\r\n'Account.Name,\" 'p,ass' \",\r\n";
        let rows = parse("text/csv", csv.into()).await.unwrap();
        assert_eq!(rows[0].username, "Account.Name");
        assert_eq!(rows[0].password, " 'p,ass' ");
        let payload = format!("{csv}account.name,pw,\n");
        assert!(parse("text/csv", payload.into()).await.is_err());
        let json = r#"{"accounts":[{"username":"a","password":"x","extra":"secret"}]}"#;
        assert_eq!(
            parse("application/json", json.into())
                .await
                .err()
                .unwrap()
                .code,
            "validation_error"
        );
        let form = format!(
            "--part\r\nContent-Disposition: form-data; name=\"file\"; filename=\"x.csv\"\r\n\r\n{csv}\r\n--part--\r\n"
        );
        assert_eq!(
            parse("multipart/form-data; boundary=part", form.into())
                .await
                .unwrap()
                .len(),
            1
        );
    }
    #[test]
    fn cookie_identity_respects_hosts_paths_and_expiry() {
        let mut cookies = json!([
            {"name":"sessionid","value":"x%3A123","path":"/","domain":".instagram.com"},
            {"name":"ds_user_id","value":"123","path":"/","domain":"i.instagram.com","hostOnly":true}
        ]);
        assert_eq!(cookie_session(&cookies, false).unwrap().1, "123");
        cookies[0]["expirationDate"] = json!(100);
        assert!(cookie_session(&cookies, false).is_err());
        assert!(cookie_session(&cookies, true).is_ok());
        cookies[1]["domain"] = json!("www.instagram.com");
        assert!(cookie_session(&cookies, true).is_err());
    }
}
