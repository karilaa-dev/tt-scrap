//! Input coercions shared by the HTTP handlers and the Telegram adapter.
use crate::{Error, Result, platform::resolve::Platform};
use serde_json::{Map, Number, Value};
use url::Url;

pub type Fields = Map<String, Value>;

pub fn object(raw: &[u8], mime: &str, empty: bool) -> Result<Fields> {
    if !mime.is_empty()
        && !mime.eq_ignore_ascii_case("application/json")
        && !mime.eq_ignore_ascii_case("application/json; charset=utf-8")
    {
        let mime = mime.parse::<mime::Mime>().map_err(|_| Error::invalid())?;
        if mime.type_() != mime::APPLICATION
            || mime.subtype() != mime::JSON && mime.suffix() != Some(mime::JSON)
        {
            return Err(Error::invalid());
        }
    }
    if empty && raw.trim_ascii().is_empty() {
        return Ok(Fields::new());
    }
    serde_json::from_slice(raw).map_err(|_| Error::invalid())
}
fn valid_escapes(input: &str) -> bool {
    input.split('%').skip(1).all(|part| {
        part.as_bytes()
            .get(..2)
            .is_some_and(|v| v.iter().all(u8::is_ascii_hexdigit))
    })
}

/// Preserve the supplied path and raw query in metadata. The URL crate
/// follows browser semantics and would remove dot segments and escape the
/// query. Network requests still use a parsed and validated URL.
pub fn http_url(v: &Value) -> Result<String> {
    let text = v
        .as_str()
        .filter(|s| s.len() <= 2083)
        .ok_or_else(Error::invalid)?
        .trim();
    let (_, authority) = text.split_once("://").ok_or_else(Error::invalid)?;
    if authority.starts_with(['/', '?', '#'])
        || text.contains('\\')
        || text.chars().any(char::is_control)
    {
        return Err(Error::invalid());
    }
    let url = Url::parse(text).map_err(|_| Error::invalid())?;
    if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
        return Err(Error::invalid());
    }
    let (base, fragment) = authority.split_once('#').unwrap_or((authority, ""));
    let (base, query) = base
        .split_once('?')
        .map_or((base, None), |(b, q)| (b, Some(q)));
    let path = base.find('/').map_or("/", |i| &base[i..]);
    if !valid_escapes(path) || !valid_escapes(fragment) {
        return Err(Error::invalid());
    }
    if url.path() == path && url.query() == query && url.fragment() != Some("") {
        return Ok(url.into());
    }
    use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
    const ESCAPE: &AsciiSet = &CONTROLS
        .add(b' ')
        .add(b'"')
        .add(b'<')
        .add(b'>')
        .add(b'^')
        .add(96)
        .add(b'{')
        .add(b'}')
        .add(b'|');
    let mut out = String::with_capacity(text.len() + 1);
    out.push_str(&url[..url::Position::BeforePath]);
    out.extend(utf8_percent_encode(path, ESCAPE));
    if let Some(q) = query {
        out.push('?');
        out.push_str(q);
    }
    if let Some(f) = url.fragment().filter(|f| !f.is_empty()) {
        out.push('#');
        out.push_str(f);
    }
    Ok(out)
}

pub fn boolean(v: &Value) -> Result<bool> {
    match v {
        Value::Bool(b) => Ok(*b),
        Value::Number(n) => match n.as_u64() {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(Error::invalid()),
        },
        Value::String(s) => match s.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" | "t" | "y" => Ok(true),
            "false" | "0" | "no" | "off" | "f" | "n" => Ok(false),
            _ => Err(Error::invalid()),
        },
        _ => Err(Error::invalid()),
    }
}
pub fn refresh(body: &Fields) -> Result<bool> {
    body.get("refresh").map_or(Ok(false), boolean)
}
pub fn media_index(body: &Fields) -> Result<usize> {
    let Some(v) = body.get("index").filter(|v| !v.is_null()) else {
        return Ok(0);
    };
    let s = integer(v, false)?;
    if s.starts_with('-') {
        return Err(Error::invalid());
    }
    s.parse::<usize>().map_err(|_| Error::invalid())
}

/// Normalize integers using decimal digits only. API identifiers may be much
/// larger than both JavaScript's safe-integer range and a Rust u64.
pub fn integer(v: &Value, positive: bool) -> Result<String> {
    let text = match v {
        Value::String(s) => s.trim().to_owned(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => u8::from(*b).to_string(),
        _ => return Err(Error::invalid()),
    };
    if text.len() > 1024 {
        return Err(Error::invalid());
    }
    let negative = text.starts_with('-');
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(&text);
    let (base, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((_, _)) if v.is_string() => return Err(Error::invalid()),
        Some((base, exp)) => (
            base,
            exp.parse::<i32>()
                .ok()
                .filter(|e| (-1024..=1024).contains(e))
                .ok_or_else(Error::invalid)?,
        ),
        None => (unsigned, 0),
    };
    let (int, frac) = match base.split_once('.') {
        Some((_, "")) => return Err(Error::invalid()),
        Some(pair) => pair,
        None => (base, ""),
    };
    if int.is_empty() || !int.bytes().chain(frac.bytes()).all(|b| b.is_ascii_digit()) {
        return Err(Error::invalid());
    }
    let mut digits = format!("{int}{frac}");
    let shift = exponent - frac.len() as i32;
    if shift < 0 {
        let n = digits.len().saturating_sub((-shift) as usize);
        if !digits[n..].bytes().all(|b| b == b'0') {
            return Err(Error::invalid());
        }
        digits.truncate(n);
    } else {
        digits.extend(std::iter::repeat_n('0', shift as usize));
    }
    let digits = digits.trim_start_matches('0');
    if positive && (negative || digits.is_empty()) {
        return Err(Error::invalid());
    }
    if digits.is_empty() {
        return Ok("0".into());
    }
    Ok(if negative {
        format!("-{digits}")
    } else {
        digits.into()
    })
}

#[inline]
fn is_string_field(key: &str) -> bool {
    matches!(
        key,
        "business_connection_id"
            | "callback_query_id"
            | "caption"
            | "parse_mode"
            | "performer"
            | "title"
            | "message_effect_id"
    )
}
#[inline]
fn is_int_field(key: &str) -> bool {
    matches!(
        key,
        "message_thread_id"
            | "direct_messages_topic_id"
            | "receiver_user_id"
            | "duration"
            | "width"
            | "height"
            | "start_timestamp"
    )
}
#[inline]
fn is_bool_field(key: &str) -> bool {
    matches!(
        key,
        "show_caption_above_media"
            | "has_spoiler"
            | "supports_streaming"
            | "disable_content_type_detection"
            | "disable_notification"
            | "protect_content"
            | "allow_paid_broadcast"
    )
}
#[inline]
fn is_object_field(key: &str) -> bool {
    matches!(
        key,
        "suggested_post_parameters" | "reply_parameters" | "reply_markup"
    )
}
#[inline]
fn is_reserved_field(key: &str) -> bool {
    matches!(
        key,
        "animation"
            | "audio"
            | "cover"
            | "document"
            | "media"
            | "live_photo"
            | "photo"
            | "thumbnail"
            | "video"
    )
}

pub fn known(field: &str) -> bool {
    matches!(field, "chat_id" | "caption_entities")
        || is_string_field(field)
        || is_int_field(field)
        || is_bool_field(field)
        || is_object_field(field)
}

pub enum Selector {
    Url(String),
    Extraction(String),
    Video(String),
}
impl Selector {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Url(_) => "url",
            Self::Extraction(_) => "extraction_id",
            Self::Video(_) => "video_id",
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Media,
    Document,
    Audio,
}
impl Delivery {
    pub fn name(self) -> &'static str {
        match self {
            Self::Media => "media",
            Self::Document => "document",
            Self::Audio => "audio",
        }
    }
}
pub struct TelegramRequest {
    pub source: Selector,
    pub delivery: Delivery,
    pub refresh: bool,
    pub parameters: Fields,
}

fn number(v: &Value) -> Result<Value> {
    Ok(Value::Number(
        integer(v, false)?
            .parse::<Number>()
            .map_err(|_| Error::invalid())?,
    ))
}

pub fn telegram(mut body: Fields, platform: Platform) -> Result<TelegramRequest> {
    let refresh = refresh(&body)?;
    let delivery = match body.get("delivery").map(Value::as_str) {
        None | Some(Some("media")) => Delivery::Media,
        Some(Some("document")) => Delivery::Document,
        Some(Some("audio")) if platform == Platform::TikTok => Delivery::Audio,
        _ => return Err(Error::invalid()),
    };
    let source = body
        .get("source")
        .filter(|v| v.is_object())
        .ok_or_else(Error::invalid)?;
    let selected = match (
        !source["url"].is_null(),
        !source["extraction_id"].is_null(),
        !source["video_id"].is_null(),
    ) {
        (true, false, false) => Selector::Url(http_url(&source["url"])?),
        (false, true, false) if !refresh => Selector::Extraction(
            source["extraction_id"]
                .as_str()
                .ok_or_else(Error::invalid)?
                .trim()
                .into(),
        ),
        (false, false, true) if delivery == Delivery::Audio => {
            Selector::Video(integer(&source["video_id"], true)?)
        }
        _ => return Err(Error::invalid()),
    };
    let Some(Value::Object(mut fields)) = body.remove("telegram") else {
        return Err(Error::invalid());
    };
    if fields.get("chat_id").is_none_or(Value::is_null)
        || fields.keys().any(|k| is_reserved_field(k))
    {
        return Err(Error::invalid());
    }
    for (key, v) in &mut fields {
        if v.is_null() {
            continue;
        }
        let key = key.as_str();
        if is_string_field(key) && !v.is_string()
            || is_object_field(key) && !v.is_object()
            || key == "caption_entities"
                && !v
                    .as_array()
                    .is_some_and(|list| list.iter().all(Value::is_object))
        {
            return Err(Error::invalid());
        }
        if is_int_field(key) || key == "chat_id" && !v.is_string() {
            *v = number(v)?;
        } else if is_bool_field(key) {
            *v = Value::Bool(boolean(v)?);
        }
    }
    Ok(TelegramRequest {
        source: selected,
        delivery,
        refresh,
        parameters: fields,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn preserve_query_and_path_while_rejecting_malformed_urls() {
        for invalid in [
            "https:///example.org",
            "https://host/a%z0",
            "https://host#%",
        ] {
            assert!(http_url(&json!(invalid)).is_err());
        }
        let text = "https://www.tiktok.com/@a/video/123/../456?name=a b&emoji=💛";
        assert_eq!(http_url(&json!(text)).unwrap(), text);
        assert_eq!(
            http_url(&json!("https://HOST/a b/?q=%")).unwrap(),
            "https://host/a%20b/?q=%"
        );
    }
    #[test]
    fn preserve_large_and_exponential_identifiers() {
        for (raw, want) in [
            ("120e-1", "12"),
            ("-13.00", "-13"),
            ("1.34E+4", "13400"),
            ("true", "1"),
            ("\"+000123.00\"", "123"),
            ("9007199254740993123456789", "9007199254740993123456789"),
            ("0e-20", "0"),
            ("-0.0", "0"),
        ] {
            assert_eq!(
                integer(&serde_json::from_str(raw).unwrap(), false).unwrap(),
                want
            );
        }
        for raw in [
            "\"1e2\"", "\"++1\"", "\"1.\"", "1e-1025", "1e1025", "null", "0.2", "-1", "\".0\"",
        ] {
            assert!(
                integer(&serde_json::from_str(raw).unwrap(), true).is_err(),
                "{raw}"
            );
        }
    }
    #[test]
    fn source_validation_and_field_coercion() {
        let request = json!({"source":{"video_id":"12345678901234567890"},"delivery":"audio",
            "telegram":{"chat_id":"@test","duration":"5.00","protect_content":"YES","custom":{"value":1}}});
        let parse = |v: &Value, platform| telegram(v.as_object().unwrap().clone(), platform);
        let parsed = parse(&request, Platform::TikTok).unwrap();
        assert_eq!(parsed.parameters["duration"], 5);
        assert_eq!(parsed.parameters["protect_content"], true);
        assert!(parse(&request, Platform::Instagram).is_err());
        assert!(parse(&request, Platform::X).is_err());
        for (key, v) in [
            ("photo", Value::Null),
            ("live_photo", json!("external")),
            ("caption", json!(2)),
            ("caption_entities", json!([1])),
            ("width", json!(1.5)),
            ("reply_markup", json!("{}")),
        ] {
            let mut bad = request.clone();
            bad["telegram"][key] = v;
            assert!(parse(&bad, Platform::TikTok).is_err());
        }
        assert_eq!(
            http_url(&json!(" HTTPS://WWW.TIKTOK.COM:443 ")).unwrap(),
            "https://www.tiktok.com/"
        );
        assert!(object(b"{}{}", "application/json", false).is_err());
        assert!(object(b"{}", "application/problem+json", false).is_ok());
        assert!(object(b"{}", "text/json", false).is_err());
    }
}
