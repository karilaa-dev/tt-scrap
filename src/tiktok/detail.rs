//! Streaming zero-DOM parser for TikTok `/aweme/v1/aweme/detail/` responses.
//!
//! Real TikTok detail responses are 100-250 KiB JSON documents containing
//! hundreds of unused fields (comments, stickers, badges, share templates,
//! telemetry). Parsing them into `serde_json::Value` with `arbitrary_precision`
//! allocates thousands of `BTreeMap` nodes and heap `String` numbers.
//!
//! This module streams directly over the raw JSON bytes, borrowing keys
//! zero-copy when unescaped, skipping every unused field with `IgnoredAny`,
//! and preserving exact type-coercion parity with `platform::normalize::tiktok`.
use crate::platform::fast_i64_str;
use serde::{
    Deserialize, Deserializer,
    de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor},
};
use serde_json::value::RawValue;
use std::{borrow::Cow, fmt};

const NUMBER_TOKEN: &str = "$serde_json::private::Number";
const MAX_DIRECT_URLS: usize = 32;
const MAX_PLAY_ADDRS: usize = 32;
const MAX_BIT_RATES: usize = 64;
const MAX_SLIDES: usize = 128;
const MAX_AWEME_DETAILS: usize = 64;

/// Zero-copy JSON object key when unescaped, falling back to an owned `String`
/// only for keys containing escape sequences.
struct Key<'de>(Cow<'de, str>);

impl<'de> Deserialize<'de> for Key<'de> {
    #[inline]
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;
        impl<'de> Visitor<'de> for KeyVisitor {
            type Value = Key<'de>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON key")
            }
            #[inline]
            fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(Key(Cow::Borrowed(v)))
            }
            #[inline]
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(Key(Cow::Owned(v.to_owned())))
            }
            #[inline]
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(Key(Cow::Owned(v)))
            }
        }
        deserializer.deserialize_str(KeyVisitor)
    }
}

#[inline]
fn decode_raw_string_or_number(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let &first = bytes.first()?;
    if first == b'"' {
        let inner = &raw[1..raw.len().saturating_sub(1)];
        if !inner.as_bytes().contains(&b'\\') {
            return Some(inner.to_owned());
        }
        return serde_json::from_str::<String>(raw).ok();
    }
    if first.is_ascii_digit() || first == b'-' {
        return Some(raw.to_owned());
    }
    None
}

#[inline]
fn decode_raw_string_only(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let inner = &raw[1..raw.len().saturating_sub(1)];
    if !inner.as_bytes().contains(&b'\\') {
        return Some(inner.to_owned());
    }
    serde_json::from_str::<String>(raw).ok()
}

/// Exact arbitrary-precision string-or-number identifier (matches `aweme_id`).
#[derive(Default, Debug, Clone)]
struct OptId(Option<String>);

impl<'de> Deserialize<'de> for OptId {
    #[inline]
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw: &'de RawValue = Deserialize::deserialize(deserializer)?;
        Ok(Self(decode_raw_string_or_number(raw.get())))
    }
}

/// Exact `platform::text()` parity: JSON string or arbitrary-precision number
/// text; everything else becomes `""`.
#[derive(Default, Debug, Clone)]
struct FlexText(String);

impl<'de> Deserialize<'de> for FlexText {
    #[inline]
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw: &'de RawValue = Deserialize::deserialize(deserializer)?;
        Ok(Self(
            decode_raw_string_or_number(raw.get()).unwrap_or_default(),
        ))
    }
}

/// Exact `Value::as_str()` parity: JSON string only; everything else ignored.
#[derive(Default, Debug, Clone)]
struct OptString(Option<String>);

impl<'de> Deserialize<'de> for OptString {
    #[inline]
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw: &'de RawValue = Deserialize::deserialize(deserializer)?;
        Ok(Self(decode_raw_string_only(raw.get())))
    }
}

#[inline]
fn f64_to_i64(v: f64) -> i64 {
    if v < i64::MAX as f64 && v >= i64::MIN as f64 {
        v as i64
    } else {
        0
    }
}

#[inline]
fn parse_raw_int(raw: &str) -> i64 {
    let bytes = raw.as_bytes();
    let Some(&first) = bytes.first() else {
        return 0;
    };
    if first == b'"' {
        let inner = &raw[1..raw.len().saturating_sub(1)];
        if !inner.as_bytes().contains(&b'\\') {
            return fast_i64_str(inner).unwrap_or(0);
        }
        return serde_json::from_str::<String>(raw)
            .ok()
            .and_then(|s| fast_i64_str(&s))
            .unwrap_or(0);
    }
    if first.is_ascii_digit() || first == b'-' {
        if let Some(v) = fast_i64_str(raw) {
            return v;
        }
        return raw.parse::<f64>().map_or(0, f64_to_i64);
    }
    0
}

/// Exact `platform::integer()` parity without allocating `serde_json::Number`.
#[derive(Default, Debug, Clone, Copy)]
struct FlexInt(i64);

impl<'de> Deserialize<'de> for FlexInt {
    #[inline]
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw: &'de RawValue = Deserialize::deserialize(deserializer)?;
        Ok(Self(parse_raw_int(raw.get())))
    }
}

/// Exact `normalize::counter()` parity: `None` on missing/`null`, `Some(int)`
/// otherwise.
#[derive(Default, Debug, Clone, Copy)]
struct OptCounter(Option<i64>);

impl<'de> Deserialize<'de> for OptCounter {
    #[inline]
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw: &'de RawValue = Deserialize::deserialize(deserializer)?;
        let s = raw.get();
        if s == "null" {
            return Ok(Self(None));
        }
        Ok(Self(Some(parse_raw_int(s))))
    }
}

/// Exact `first([parent.fps, addr.fps])` + `decimal()` parity:
/// `null` and `""` yield `None` (so fallback applies); numbers yield `Some(f64)`;
/// non-empty strings parse integer via `fast_i64_str` as `f64`; other non-null
/// values yield `Some(0.0)`.
#[derive(Default, Debug, Clone, Copy)]
struct OptDecimal(Option<f64>);

impl<'de> Deserialize<'de> for OptDecimal {
    #[inline]
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw: &'de RawValue = Deserialize::deserialize(deserializer)?;
        let s = raw.get();
        if s == "null" || s == "\"\"" {
            return Ok(Self(None));
        }
        let first = s.as_bytes()[0];
        if first.is_ascii_digit() || first == b'-' {
            if let Some(v) = fast_i64_str(s) {
                return Ok(Self(Some(v as f64)));
            }
            if let Ok(v) = s.parse::<f64>()
                && v.is_finite()
            {
                return Ok(Self(Some(v)));
            }
            return Ok(Self(Some(0.0)));
        }
        if first == b'"' {
            let unescaped = decode_raw_string_only(s);
            if unescaped.as_deref() == Some("") {
                return Ok(Self(None));
            }
            let n = unescaped.as_deref().and_then(fast_i64_str).unwrap_or(0);
            return Ok(Self(Some(n as f64)));
        }
        Ok(Self(Some(0.0)))
    }
}

/// Parses a `url_list` field (single non-empty string or array of strings).
#[derive(Default, Debug, Clone)]
struct DirectUrls(Vec<String>);

impl<'de> Deserialize<'de> for DirectUrls {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = DirectUrls;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a URL string or array")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(DirectUrls(if v.is_empty() {
                    Vec::new()
                } else {
                    vec![v.to_owned()]
                }))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(DirectUrls(if v.is_empty() { Vec::new() } else { vec![v] }))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(8));
                while let Some(item) = seq.next_element::<OptString>()? {
                    if let Some(s) = item.0
                        && !s.is_empty()
                    {
                        out.push(s);
                        if out.len() >= MAX_DIRECT_URLS {
                            while seq.next_element::<IgnoredAny>()?.is_some() {}
                            break;
                        }
                    }
                }
                Ok(DirectUrls(out))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(DirectUrls(Vec::new()))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(DirectUrls(Vec::new()))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(DirectUrls(Vec::new()))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(DirectUrls(Vec::new()))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(DirectUrls(Vec::new()))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(DirectUrls(Vec::new()))
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(DirectUrls(Vec::new()))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// Exact `normalize::urls()` parity: object with `url_list`, bare string, or
/// array of strings.
#[derive(Default, Debug, Clone)]
pub struct UrlList(pub Vec<String>);

impl<'de> Deserialize<'de> for UrlList {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = UrlList;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a URL container")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(UrlList(if v.is_empty() {
                    Vec::new()
                } else {
                    vec![v.to_owned()]
                }))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(UrlList(if v.is_empty() { Vec::new() } else { vec![v] }))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(8));
                while let Some(item) = seq.next_element::<OptString>()? {
                    if let Some(s) = item.0
                        && !s.is_empty()
                    {
                        out.push(s);
                        if out.len() >= MAX_DIRECT_URLS {
                            while seq.next_element::<IgnoredAny>()?.is_some() {}
                            break;
                        }
                    }
                }
                Ok(UrlList(out))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(key) = map.next_key::<Key<'de>>()? {
                    if key.0.as_ref() == "url_list" {
                        out = map.next_value::<DirectUrls>()?.0;
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(UrlList(out))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(UrlList(Vec::new()))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(UrlList(Vec::new()))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(UrlList(Vec::new()))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(UrlList(Vec::new()))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(UrlList(Vec::new()))
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(UrlList(Vec::new()))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// Optional URL container preserving `platform::first()` short-circuiting:
/// `None` only when the JSON value is `null` or `""`; `Some(UrlList)` for any
/// other value (including `{}` with an empty `url_list`).
#[derive(Default, Debug, Clone)]
struct FirstUrlList(Option<UrlList>);

impl<'de> Deserialize<'de> for FirstUrlList {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = FirstUrlList;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a nullable URL container")
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(FirstUrlList(None))
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(FirstUrlList(None))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(FirstUrlList(
                    (!v.is_empty()).then(|| UrlList(vec![v.to_owned()])),
                ))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(FirstUrlList((!v.is_empty()).then(|| UrlList(vec![v]))))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(8));
                while let Some(item) = seq.next_element::<OptString>()? {
                    if let Some(s) = item.0
                        && !s.is_empty()
                    {
                        out.push(s);
                        if out.len() >= MAX_DIRECT_URLS {
                            while seq.next_element::<IgnoredAny>()?.is_some() {}
                            break;
                        }
                    }
                }
                Ok(FirstUrlList(Some(UrlList(out))))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(key) = map.next_key::<Key<'de>>()? {
                    if key.0.as_ref() == "url_list" {
                        out = map.next_value::<DirectUrls>()?.0;
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(FirstUrlList(Some(UrlList(out))))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(FirstUrlList(Some(UrlList(Vec::new()))))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(FirstUrlList(Some(UrlList(Vec::new()))))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(FirstUrlList(Some(UrlList(Vec::new()))))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(FirstUrlList(Some(UrlList(Vec::new()))))
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default, Debug, Clone)]
pub struct PlayAddr {
    pub url_key: Option<String>,
    pub width: i64,
    pub height: i64,
    pub bit_rate: i64,
    pub fps: Option<f64>,
    pub url_list: Vec<String>,
}

struct OptPlayAddr(Option<PlayAddr>);

impl<'de> Deserialize<'de> for OptPlayAddr {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = OptPlayAddr;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a play_addr object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut addr = PlayAddr::default();
                let mut first = true;
                while let Some(key) = map.next_key::<Key<'de>>()? {
                    if first && key.0.as_ref() == NUMBER_TOKEN {
                        let _ = map.next_value::<IgnoredAny>()?;
                        return Ok(OptPlayAddr(None));
                    }
                    first = false;
                    match key.0.as_ref() {
                        "url_key" => addr.url_key = map.next_value::<OptString>()?.0,
                        "width" => addr.width = map.next_value::<FlexInt>()?.0,
                        "height" => addr.height = map.next_value::<FlexInt>()?.0,
                        "bit_rate" => addr.bit_rate = map.next_value::<FlexInt>()?.0,
                        "fps" => addr.fps = map.next_value::<OptDecimal>()?.0,
                        "url_list" => addr.url_list = map.next_value::<DirectUrls>()?.0,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(OptPlayAddr(Some(addr)))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OptPlayAddr(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptPlayAddr(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OptPlayAddr(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OptPlayAddr(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OptPlayAddr(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(OptPlayAddr(None))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptPlayAddr(None))
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptPlayAddr(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[inline]
fn record_play_addr(
    list: &mut Vec<(String, Option<PlayAddr>)>,
    key: Cow<'_, str>,
    val: Option<PlayAddr>,
) {
    if let Some((_, slot)) = list.iter_mut().find(|(k, _)| k == key.as_ref()) {
        *slot = val;
    } else if list.len() < MAX_PLAY_ADDRS {
        list.push((key.into_owned(), val));
    }
}

#[derive(Default, Debug, Clone)]
pub struct BitRateEntry {
    pub is_bytevc1: i64,
    pub bit_rate: i64,
    pub fps: Option<f64>,
    pub play_addrs: Vec<(String, Option<PlayAddr>)>,
}

struct OptBitRateEntry(Option<BitRateEntry>);

impl<'de> Deserialize<'de> for OptBitRateEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = OptBitRateEntry;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a bit_rate object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entry = BitRateEntry::default();
                let mut first = true;
                while let Some(key) = map.next_key::<Key<'de>>()? {
                    if first && key.0.as_ref() == NUMBER_TOKEN {
                        let _ = map.next_value::<IgnoredAny>()?;
                        return Ok(OptBitRateEntry(None));
                    }
                    first = false;
                    match key.0.as_ref() {
                        "is_bytevc1" => entry.is_bytevc1 = map.next_value::<FlexInt>()?.0,
                        "bit_rate" => entry.bit_rate = map.next_value::<FlexInt>()?.0,
                        "fps" => entry.fps = map.next_value::<OptDecimal>()?.0,
                        k if (k == "play_addr" || k.starts_with("play_addr_"))
                            && k != "play_addr_bytevc2" =>
                        {
                            let addr = map.next_value::<OptPlayAddr>()?.0;
                            record_play_addr(&mut entry.play_addrs, key.0, addr);
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                if entry.play_addrs.len() > 1 {
                    entry.play_addrs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                }
                Ok(OptBitRateEntry(Some(entry)))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OptBitRateEntry(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptBitRateEntry(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OptBitRateEntry(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OptBitRateEntry(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OptBitRateEntry(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(OptBitRateEntry(None))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptBitRateEntry(None))
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptBitRateEntry(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

enum BitRateField {
    List(Vec<BitRateEntry>),
    Rate(i64),
    Empty,
}

impl<'de> Deserialize<'de> for BitRateField {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = BitRateField;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a bit_rate array or integer")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(16));
                while let Some(item) = seq.next_element::<OptBitRateEntry>()? {
                    if let Some(entry) = item.0 {
                        out.push(entry);
                        if out.len() >= MAX_BIT_RATES {
                            while seq.next_element::<IgnoredAny>()?.is_some() {}
                            break;
                        }
                    }
                }
                Ok(BitRateField::List(out))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(BitRateField::Rate(v))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(BitRateField::Rate(
                    i64::try_from(v).unwrap_or_else(|_| f64_to_i64(v as f64)),
                ))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                Ok(BitRateField::Rate(f64_to_i64(v)))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(BitRateField::Rate(fast_i64_str(v).unwrap_or(0)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut first = true;
                while let Some(key) = map.next_key::<Key<'de>>()? {
                    if first && key.0.as_ref() == NUMBER_TOKEN {
                        let s = map.next_value::<Key<'de>>()?;
                        return Ok(BitRateField::Rate(parse_raw_int(s.0.as_ref())));
                    }
                    first = false;
                    let _ = map.next_value::<IgnoredAny>()?;
                }
                Ok(BitRateField::Empty)
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(BitRateField::Empty)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(BitRateField::Empty)
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(BitRateField::Empty)
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default, Debug, Clone)]
pub struct RawVideo {
    pub duration: i64,
    pub is_bytevc1: i64,
    pub bit_rate_val: i64,
    pub fps: Option<f64>,
    pub cover: Vec<String>,
    pub origin_cover: Vec<String>,
    pub play_addrs: Vec<(String, Option<PlayAddr>)>,
    pub bit_rate: Vec<BitRateEntry>,
}

impl<'de> Deserialize<'de> for RawVideo {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = RawVideo;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a video object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut v = RawVideo::default();
                while let Some(key) = map.next_key::<Key<'de>>()? {
                    match key.0.as_ref() {
                        "duration" => v.duration = map.next_value::<FlexInt>()?.0,
                        "is_bytevc1" => v.is_bytevc1 = map.next_value::<FlexInt>()?.0,
                        "fps" => v.fps = map.next_value::<OptDecimal>()?.0,
                        "cover" => v.cover = map.next_value::<UrlList>()?.0,
                        "origin_cover" => v.origin_cover = map.next_value::<UrlList>()?.0,
                        "bit_rate" => match map.next_value::<BitRateField>()? {
                            BitRateField::List(list) => {
                                v.bit_rate = list;
                                v.bit_rate_val = 0;
                            }
                            BitRateField::Rate(rate) => {
                                v.bit_rate.clear();
                                v.bit_rate_val = rate;
                            }
                            BitRateField::Empty => {
                                v.bit_rate.clear();
                                v.bit_rate_val = 0;
                            }
                        },
                        k if (k == "play_addr" || k.starts_with("play_addr_"))
                            && k != "play_addr_bytevc2" =>
                        {
                            let addr = map.next_value::<OptPlayAddr>()?.0;
                            record_play_addr(&mut v.play_addrs, key.0, addr);
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                if v.play_addrs.len() > 1 {
                    v.play_addrs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                }
                Ok(v)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RawVideo::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RawVideo::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RawVideo::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RawVideo::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RawVideo::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(RawVideo::default())
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawVideo::default())
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawVideo::default())
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default, Debug, Clone)]
pub struct SlideItem {
    pub display_image: Option<Vec<String>>,
    pub owner_watermark_image: Option<Vec<String>>,
    pub user_watermark_image: Option<Vec<String>>,
}

impl<'de> Deserialize<'de> for SlideItem {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = SlideItem;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a slide item")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut item = SlideItem::default();
                while let Some(key) = map.next_key::<Key<'de>>()? {
                    match key.0.as_ref() {
                        "display_image" => {
                            item.display_image = map.next_value::<FirstUrlList>()?.0.map(|u| u.0);
                        }
                        "owner_watermark_image" => {
                            item.owner_watermark_image =
                                map.next_value::<FirstUrlList>()?.0.map(|u| u.0);
                        }
                        "user_watermark_image" => {
                            item.user_watermark_image =
                                map.next_value::<FirstUrlList>()?.0.map(|u| u.0);
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(item)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(SlideItem::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(SlideItem::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(SlideItem::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(SlideItem::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(SlideItem::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(SlideItem::default())
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(SlideItem::default())
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(SlideItem::default())
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct SlideVec(Vec<SlideItem>);

impl<'de> Deserialize<'de> for SlideVec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = SlideVec;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a slide array")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(32));
                while let Some(item) = seq.next_element::<SlideItem>()? {
                    out.push(item);
                    if out.len() >= MAX_SLIDES {
                        while seq.next_element::<IgnoredAny>()?.is_some() {}
                        break;
                    }
                }
                Ok(SlideVec(out))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(SlideVec(Vec::new()))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(SlideVec(Vec::new()))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(SlideVec(Vec::new()))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(SlideVec(Vec::new()))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(SlideVec(Vec::new()))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(SlideVec(Vec::new()))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(SlideVec(Vec::new()))
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(SlideVec(Vec::new()))
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default, Debug, Clone)]
pub struct ImagePostInfo {
    pub images: Vec<SlideItem>,
}

struct OptImagePostInfo(Option<ImagePostInfo>);

impl<'de> Deserialize<'de> for OptImagePostInfo {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = OptImagePostInfo;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("image_post_info object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut populated = false;
                let mut images = Vec::new();
                while let Some(key) = map.next_key::<Key<'de>>()? {
                    if !populated && key.0.as_ref() == NUMBER_TOKEN {
                        let _ = map.next_value::<IgnoredAny>()?;
                        return Ok(OptImagePostInfo(None));
                    }
                    populated = true;
                    if key.0.as_ref() == "images" {
                        images = map.next_value::<SlideVec>()?.0;
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(OptImagePostInfo(
                    populated.then_some(ImagePostInfo { images }),
                ))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OptImagePostInfo(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptImagePostInfo(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OptImagePostInfo(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OptImagePostInfo(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OptImagePostInfo(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(OptImagePostInfo(None))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptImagePostInfo(None))
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptImagePostInfo(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default, Debug, Clone)]
pub struct RawMusic {
    pub title: String,
    pub author: String,
    pub duration: i64,
    pub play_url: Vec<String>,
    pub cover_large: Vec<String>,
    pub cover_medium: Vec<String>,
    pub cover_thumb: Vec<String>,
}

struct OptRawMusic(Option<RawMusic>);

impl<'de> Deserialize<'de> for OptRawMusic {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = OptRawMusic;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a music object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut populated = false;
                let mut m = RawMusic::default();
                while let Some(key) = map.next_key::<Key<'de>>()? {
                    if !populated && key.0.as_ref() == NUMBER_TOKEN {
                        let _ = map.next_value::<IgnoredAny>()?;
                        return Ok(OptRawMusic(None));
                    }
                    populated = true;
                    match key.0.as_ref() {
                        "title" => m.title = map.next_value::<FlexText>()?.0,
                        "author" => m.author = map.next_value::<FlexText>()?.0,
                        "duration" => m.duration = map.next_value::<FlexInt>()?.0,
                        "play_url" => m.play_url = map.next_value::<UrlList>()?.0,
                        "cover_large" => m.cover_large = map.next_value::<UrlList>()?.0,
                        "cover_medium" => m.cover_medium = map.next_value::<UrlList>()?.0,
                        "cover_thumb" => m.cover_thumb = map.next_value::<UrlList>()?.0,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(OptRawMusic(populated.then_some(m)))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OptRawMusic(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptRawMusic(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OptRawMusic(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OptRawMusic(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OptRawMusic(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(OptRawMusic(None))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptRawMusic(None))
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptRawMusic(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default, Debug, Clone)]
struct RawAuthor {
    unique_id: String,
}

impl<'de> Deserialize<'de> for RawAuthor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = RawAuthor;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an author object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut author = RawAuthor::default();
                while let Some(key) = map.next_key::<Key<'de>>()? {
                    if key.0.as_ref() == "unique_id" {
                        author.unique_id = map.next_value::<FlexText>()?.0;
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(author)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RawAuthor::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RawAuthor::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RawAuthor::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RawAuthor::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RawAuthor::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(RawAuthor::default())
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawAuthor::default())
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawAuthor::default())
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default, Debug, Clone)]
pub struct RawStats {
    pub digg_count: Option<i64>,
    pub play_count: Option<i64>,
}

impl<'de> Deserialize<'de> for RawStats {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = RawStats;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a statistics object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut s = RawStats::default();
                while let Some(key) = map.next_key::<Key<'de>>()? {
                    match key.0.as_ref() {
                        "digg_count" => s.digg_count = map.next_value::<OptCounter>()?.0,
                        "play_count" => s.play_count = map.next_value::<OptCounter>()?.0,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(s)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RawStats::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RawStats::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RawStats::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RawStats::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RawStats::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(RawStats::default())
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawStats::default())
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawStats::default())
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default, Debug, Clone)]
pub struct Aweme {
    pub aweme_id: Option<String>,
    pub author_unique_id: String,
    pub statistics: RawStats,
    pub image_post_info: Option<ImagePostInfo>,
    pub video: RawVideo,
    pub music: Option<RawMusic>,
}

impl Aweme {
    #[inline]
    fn assign_field<'de, A: MapAccess<'de>>(
        &mut self,
        key: &str,
        map: &mut A,
    ) -> Result<bool, A::Error> {
        match key {
            "aweme_id" => self.aweme_id = map.next_value::<OptId>()?.0,
            "author" => self.author_unique_id = map.next_value::<RawAuthor>()?.unique_id,
            "statistics" => self.statistics = map.next_value::<RawStats>()?,
            "image_post_info" => self.image_post_info = map.next_value::<OptImagePostInfo>()?.0,
            "video" => self.video = map.next_value::<RawVideo>()?,
            "music" => self.music = map.next_value::<OptRawMusic>()?.0,
            _ => return Ok(false),
        }
        Ok(true)
    }
}

struct OptAweme(Option<Aweme>);

impl<'de> Deserialize<'de> for OptAweme {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = OptAweme;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an aweme object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut aweme = Aweme::default();
                let mut first = true;
                while let Some(key) = map.next_key::<Key<'de>>()? {
                    if first && key.0.as_ref() == NUMBER_TOKEN {
                        let _ = map.next_value::<IgnoredAny>()?;
                        return Ok(OptAweme(None));
                    }
                    first = false;
                    if !aweme.assign_field(key.0.as_ref(), &mut map)? {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(OptAweme(Some(aweme)))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OptAweme(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptAweme(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OptAweme(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OptAweme(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OptAweme(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(OptAweme(None))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptAweme(None))
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptAweme(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct AwemeVecSeed<'a>(Option<&'a str>);

impl<'de> DeserializeSeed<'de> for AwemeVecSeed<'_> {
    type Value = Vec<Aweme>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a>(Option<&'a str>);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = Vec<Aweme>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an aweme array")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let cap = if self.0.is_some() {
                    1
                } else {
                    seq.size_hint().unwrap_or(0).min(8)
                };
                let mut out = Vec::with_capacity(cap);
                let mut seen = 0usize;
                while let Some(item) = seq.next_element::<OptAweme>()? {
                    seen += 1;
                    if let Some(aweme) = item.0 {
                        if let Some(target) = self.0 {
                            if aweme.aweme_id.as_deref() == Some(target) {
                                out.push(aweme);
                                while seq.next_element::<IgnoredAny>()?.is_some() {}
                                break;
                            }
                        } else {
                            out.push(aweme);
                            if out.len() >= MAX_AWEME_DETAILS {
                                while seq.next_element::<IgnoredAny>()?.is_some() {}
                                break;
                            }
                        }
                    }
                    if seen >= MAX_AWEME_DETAILS {
                        while seq.next_element::<IgnoredAny>()?.is_some() {}
                        break;
                    }
                }
                Ok(out)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Vec::new())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(Vec::new())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(Vec::new())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(Vec::new())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(Vec::new())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(Vec::new())
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(Vec::new())
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(Vec::new())
            }
        }
        deserializer.deserialize_any(V(self.0))
    }
}

#[derive(Default, Debug)]
pub struct DetailEnvelope {
    pub status_code: i64,
    pub status_msg: Option<String>,
    pub message: Option<String>,
    pub aweme_detail: Option<Aweme>,
    pub aweme_details: Vec<Aweme>,
    pub root: Aweme,
}

impl DetailEnvelope {
    pub fn message(&self) -> &str {
        self.status_msg
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(self.message.as_deref())
            .unwrap_or("")
    }

    pub fn into_aweme(self, id: &str) -> Option<Aweme> {
        if let Some(detail) = self.aweme_detail
            && detail.aweme_id.as_deref() == Some(id)
        {
            return Some(detail);
        }
        if let Some(detail) = self
            .aweme_details
            .into_iter()
            .find(|a| a.aweme_id.as_deref() == Some(id))
        {
            return Some(detail);
        }
        if self.root.aweme_id.as_deref() == Some(id) {
            return Some(self.root);
        }
        None
    }
}

struct EnvelopeSeed<'a>(Option<&'a str>);

impl<'de> DeserializeSeed<'de> for EnvelopeSeed<'_> {
    type Value = DetailEnvelope;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V<'a>(Option<&'a str>);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = DetailEnvelope;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut env = DetailEnvelope::default();
                while let Some(key) = map.next_key::<Key<'de>>()? {
                    match key.0.as_ref() {
                        "status_code" => env.status_code = map.next_value::<FlexInt>()?.0,
                        "status_msg" => env.status_msg = map.next_value::<OptString>()?.0,
                        "message" => env.message = map.next_value::<OptString>()?.0,
                        "aweme_detail" => env.aweme_detail = map.next_value::<OptAweme>()?.0,
                        "aweme_details" => {
                            env.aweme_details = map.next_value_seed(AwemeVecSeed(self.0))?;
                        }
                        other => {
                            if !env.root.assign_field(other, &mut map)? {
                                let _ = map.next_value::<IgnoredAny>()?;
                            }
                        }
                    }
                }
                Ok(env)
            }
        }
        // Only accept top-level JSON objects (matching `Value::is_object()`).
        deserializer.deserialize_map(V(self.0))
    }
}

/// Parses a raw TikTok `/aweme/v1/aweme/detail/` JSON body into a typed
/// `DetailEnvelope` without building an intermediate `serde_json::Value` DOM.
pub fn parse_envelope(bytes: &[u8]) -> Option<DetailEnvelope> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let env = EnvelopeSeed(None).deserialize(&mut de).ok()?;
    de.end().ok()?;
    Some(env)
}

/// Parses a raw TikTok `/aweme/v1/aweme/detail/` JSON body, retaining only
/// the matching `target_id` record from `aweme_details` to avoid materializing
/// unrelated records.
pub fn parse_envelope_for(bytes: &[u8], target_id: &str) -> Option<DetailEnvelope> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let env = EnvelopeSeed(Some(target_id)).deserialize(&mut de).ok()?;
    de.end().ok()?;
    Some(env)
}

/// Parses a single TikTok aweme JSON object directly from raw bytes.
pub fn parse_aweme(bytes: &[u8]) -> Option<Aweme> {
    serde_json::from_slice::<OptAweme>(bytes)
        .ok()
        .and_then(|a| a.0)
}
