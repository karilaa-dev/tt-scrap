//! Serialization at the Android protocol boundary. Byte fields borrow slices
//! when decoding, including the nested SDK response.
use super::{
    codec::{self, invalid, random},
    session::*,
};
use crate::{Result, cache::fast_uuid};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use md5::Md5;
use reqwest::{
    Url,
    header::{HeaderMap, HeaderValue},
};
use serde_json::json;
use sha2::Digest;
use sm3::Sm3;
use std::{borrow::Cow, io::Write};

struct Message(Vec<u8>);

impl Message {
    fn with_capacity(cap: usize) -> Self {
        Self(Vec::with_capacity(cap))
    }
    fn new() -> Self {
        Self::with_capacity(64)
    }
    #[inline]
    fn varint(&mut self, mut value: u64) {
        while value >= 128 {
            self.0.push((value as u8) | 0x80);
            value >>= 7;
        }
        self.0.push(value as u8);
    }
    #[inline]
    fn int(mut self, n: u64, v: u64) -> Self {
        self.varint(n << 3);
        self.varint(v);
        self
    }
    #[inline]
    fn bytes(mut self, n: u64, v: impl AsRef<[u8]>) -> Self {
        let bytes = v.as_ref();
        self.varint((n << 3) | 2);
        self.varint(bytes.len() as u64);
        self.0.extend_from_slice(bytes);
        self
    }
}

fn varint(buf: &mut &[u8]) -> Result<u64> {
    let mut result = 0;
    for shift in (0..64).step_by(7) {
        let (&b, rest) = buf.split_first().ok_or_else(invalid)?;
        *buf = rest;
        if shift == 63 && b > 1 {
            return Err(invalid());
        }
        result |= u64::from(b & 0x7f) << shift;
        if b < 128 {
            return Ok(result);
        }
    }
    Err(invalid())
}

fn field(mut data: &[u8], number: u64) -> Result<&[u8]> {
    let mut found = None;
    while !data.is_empty() {
        let tag = varint(&mut data)?;
        if !(1..1 << 29).contains(&(tag >> 3)) {
            return Err(invalid());
        }
        let value = varint(&mut data)?;
        match tag & 7 {
            0 => {}
            2 => {
                let (bytes, tail) = data
                    .split_at_checked(usize::try_from(value).map_err(|_| invalid())?)
                    .ok_or_else(invalid)?;
                if tag >> 3 == number && found.is_none() {
                    found = Some(bytes);
                }
                data = tail;
            }
            _ => return Err(invalid()),
        }
    }
    found.ok_or_else(invalid)
}

pub fn decode_seed(data: &[u8]) -> Result<Sdk> {
    let plain = codec::decode_sdk(field(data, 6)?)?;
    let seed = std::str::from_utf8(field(&plain, 1)?).map_err(|_| invalid())?;
    if STANDARD.decode(seed).map_err(|_| invalid())?.len() != 98 {
        return Err(invalid());
    }
    let mut values = field(field(&plain, 2)?, 1)?;
    let mut algorithm = 0;
    while !values.is_empty() {
        let n = varint(&mut values)?;
        if algorithm == 0 && n % 2 == 0 && (1..=8).contains(&(n / 2)) {
            algorithm = (n / 2) as u8;
        }
    }
    if algorithm == 0 {
        return Err(invalid());
    }
    Ok(Sdk {
        seed: seed.into(),
        algorithm,
        fetched_at: Utc::now(),
        request_count: 0,
    })
}

/// Match Go's `url.QueryEscape` exactly (`*` escaped as `%2A`, `~` unescaped)
/// in a single pass with zero intermediate string replacements.
fn push_query_escaped(out: &mut String, s: &str) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
        }
    }
}

fn write_query(url: &mut Url, mut pairs: Vec<(Cow<'_, str>, Cow<'_, str>)>) {
    // Stable sort by key and retain the last value for duplicate keys,
    // matching BTreeMap::insert override order identically.
    pairs.sort_by(|(a, _), (b, _)| a.cmp(b));
    let mut encoded = String::with_capacity(640);
    let len = pairs.len();
    for i in 0..len {
        if i + 1 < len && pairs[i].0 == pairs[i + 1].0 {
            continue;
        }
        if !encoded.is_empty() {
            encoded.push('&');
        }
        push_query_escaped(&mut encoded, &pairs[i].0);
        encoded.push('=');
        push_query_escaped(&mut encoded, &pairs[i].1);
    }
    url.set_query(Some(&encoded));
}

#[inline]
fn fmt_i64_buf(n: i64, buf: &mut [u8; 24]) -> &str {
    let mut cur = std::io::Cursor::new(&mut buf[..]);
    let _ = write!(cur, "{n}");
    let len = cur.position() as usize;
    std::str::from_utf8(&buf[..len]).expect("ascii int")
}

pub fn common(url: &mut Url, s: &Session, extras: &[(&str, &str)], now: DateTime<Utc>) {
    let (p, i) = (&s.profile, &s.identity);
    let mut rticket_buf = [0u8; 24];
    let mut ts_buf = [0u8; 24];
    let mut dpi_buf = [0u8; 24];
    let mut api_buf = [0u8; 24];
    let mut tz_buf = [0u8; 24];
    let mut code_buf = [0u8; 24];
    let mut manifest_buf = [0u8; 24];
    let rticket = fmt_i64_buf(now.timestamp_millis(), &mut rticket_buf);
    let ts = fmt_i64_buf(now.timestamp(), &mut ts_buf);
    let dpi = fmt_i64_buf(i64::from(p.dpi), &mut dpi_buf);
    let os_api = fmt_i64_buf(i64::from(p.os_api), &mut api_buf);
    let tz_off = fmt_i64_buf(i64::from(p.timezone_offset), &mut tz_buf);
    let code = fmt_i64_buf(CODE, &mut code_buf);
    let manifest = fmt_i64_buf(MANIFEST, &mut manifest_buf);
    let mut locale = String::with_capacity(p.language.len() + 1 + p.region.len());
    locale.push_str(&p.language);
    locale.push('-');
    locale.push_str(&p.region);

    let existing: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let mut pairs: Vec<(Cow<'_, str>, Cow<'_, str>)> =
        Vec::with_capacity(32 + extras.len() + existing.len());
    pairs.extend([
        (Cow::Borrowed("device_platform"), Cow::Borrowed("android")),
        (Cow::Borrowed("os"), Cow::Borrowed("android")),
        (Cow::Borrowed("ssmix"), Cow::Borrowed("a")),
        (Cow::Borrowed("_rticket"), Cow::Borrowed(rticket)),
        (Cow::Borrowed("channel"), Cow::Borrowed(p.channel.as_str())),
        (Cow::Borrowed("aid"), Cow::Borrowed("1233")),
        (Cow::Borrowed("app_name"), Cow::Borrowed("musical_ly")),
        (Cow::Borrowed("version_code"), Cow::Borrowed(code)),
        (Cow::Borrowed("version_name"), Cow::Borrowed(VERSION)),
        (
            Cow::Borrowed("manifest_version_code"),
            Cow::Borrowed(manifest),
        ),
        (
            Cow::Borrowed("update_version_code"),
            Cow::Borrowed(manifest),
        ),
        (Cow::Borrowed("ab_version"), Cow::Borrowed(VERSION)),
        (
            Cow::Borrowed("resolution"),
            Cow::Borrowed(p.resolution.as_str()),
        ),
        (Cow::Borrowed("dpi"), Cow::Borrowed(dpi)),
        (
            Cow::Borrowed("device_type"),
            Cow::Borrowed(p.model.as_str()),
        ),
        (
            Cow::Borrowed("device_brand"),
            Cow::Borrowed(p.brand.as_str()),
        ),
        (
            Cow::Borrowed("language"),
            Cow::Borrowed(p.language.as_str()),
        ),
        (Cow::Borrowed("os_api"), Cow::Borrowed(os_api)),
        (
            Cow::Borrowed("os_version"),
            Cow::Borrowed(p.os_version.as_str()),
        ),
        (Cow::Borrowed("ac"), Cow::Borrowed("wifi")),
        (Cow::Borrowed("app_type"), Cow::Borrowed("normal")),
        (
            Cow::Borrowed("app_language"),
            Cow::Borrowed(p.language.as_str()),
        ),
        (Cow::Borrowed("region"), Cow::Borrowed(p.region.as_str())),
        (
            Cow::Borrowed("sys_region"),
            Cow::Borrowed(p.region.as_str()),
        ),
        (
            Cow::Borrowed("timezone_name"),
            Cow::Borrowed(p.timezone.as_str()),
        ),
        (Cow::Borrowed("timezone_offset"), Cow::Borrowed(tz_off)),
        (Cow::Borrowed("host_abi"), Cow::Borrowed("arm64-v8a")),
        (Cow::Borrowed("locale"), Cow::Borrowed(locale.as_str())),
        (Cow::Borrowed("ts"), Cow::Borrowed(ts)),
        (
            Cow::Borrowed("openudid"),
            Cow::Borrowed(i.openudid.as_str()),
        ),
    ]);
    if s.registered() {
        pairs.push((
            Cow::Borrowed("device_id"),
            Cow::Borrowed(i.device_id.as_str()),
        ));
        pairs.push((Cow::Borrowed("iid"), Cow::Borrowed(i.install_id.as_str())));
    }
    for &(k, v) in extras {
        pairs.push((Cow::Borrowed(k), Cow::Borrowed(v)));
    }
    for (k, v) in &existing {
        pairs.push((Cow::Borrowed(k.as_str()), Cow::Borrowed(v.as_str())));
    }
    write_query(url, pairs);
}

pub fn register(mut url: Url, s: &Session) -> Result<(Url, Vec<u8>)> {
    let now = Utc::now();
    let req_id = fast_uuid().to_string();
    let (p, i) = (&s.profile, &s.identity);
    url.set_path("/service/2/device_register/");
    common(&mut url, s, &[("req_id", &req_id), ("tt_data", "a")], now);
    let resolution = p
        .resolution
        .split_once('*')
        .map(|(w, h)| format!("{h}x{w}"))
        .unwrap_or_else(|| p.resolution.clone());
    let header = json!({
        "aid":1233,"app_name":"musical_ly","display_name":"TikTok","package":PACKAGE,
        "app_version":VERSION,"version_code":CODE,"manifest_version_code":MANIFEST,"update_version_code":MANIFEST,
        "app_version_minor":"","channel":p.channel,"device_platform":"android","os":"Android",
        "os_version":p.os_version,"os_api":p.os_api,"device_model":p.model,"device_brand":p.brand,
        "device_manufacturer":p.manufacturer,"cpu_abi":"arm64-v8a","density_dpi":p.dpi,"resolution":resolution,
        "language":p.language,"app_language":p.language,"region":p.region,"app_region":p.region,
        "timezone":f64::from(p.timezone_offset)/3600.,"tz_name":p.timezone,"tz_offset":p.timezone_offset,
        "access":"wifi","not_request_sender":1,"openudid":i.openudid,"clientudid":i.clientudid,
        "sdk_version":"2.5.14.6","sdk_target_version":30,"sdk_flavor":"i18nInner","git_hash":"43cd1bf",
        "req_id":req_id,"apk_first_install_time":i.created_at.timestamp_millis(),"is_system_app":0,"user_agent":p.user_agent()
    });
    let body = codec::registration(
        &json!({"magic_tag":"ss_app_log","header":header,"_gen_time":now.timestamp_millis()}),
    )?;
    Ok((url, body))
}

pub fn seed(mut url: Url, i: &Identity) -> Result<(Url, Vec<u8>)> {
    url.set_path("/ms/get_seed");
    let mut manifest_buf = [0u8; 24];
    let manifest = fmt_i64_buf(MANIFEST, &mut manifest_buf);
    write_query(
        &mut url,
        vec![
            (Cow::Borrowed("lc_id"), Cow::Borrowed("2142840551")),
            (Cow::Borrowed("platform"), Cow::Borrowed("android")),
            (Cow::Borrowed("device_platform"), Cow::Borrowed("android")),
            (
                Cow::Borrowed("sdk_ver"),
                Cow::Borrowed("v05.03.01-alpha.2-ov-android"),
            ),
            (Cow::Borrowed("sdk_ver_code"), Cow::Borrowed("84082976")),
            (Cow::Borrowed("app_ver"), Cow::Borrowed(VERSION)),
            (Cow::Borrowed("version_code"), Cow::Borrowed(manifest)),
            (Cow::Borrowed("aid"), Cow::Borrowed("1233")),
            (Cow::Borrowed("iid"), Cow::Borrowed(i.install_id.as_str())),
            (Cow::Borrowed("did"), Cow::Borrowed(i.device_id.as_str())),
            (Cow::Borrowed("client_type"), Cow::Borrowed("inhouse")),
            (Cow::Borrowed("region_type"), Cow::Borrowed("ov")),
            (Cow::Borrowed("mode"), Cow::Borrowed("2")),
        ],
    );
    let payload = Message::new()
        .bytes(1, hex::encode(random::<16>()))
        .bytes(2, &i.device_id)
        .bytes(3, "android")
        .bytes(4, "v05.03.01");
    let body = Message::new()
        .int(1, 1077938244)
        .int(2, 2)
        .int(3, 4)
        .bytes(4, codec::encode_sdk(&payload.0, random())?)
        .int(5, Utc::now().timestamp_millis() as u64 * 2);
    Ok((url, body.0))
}

pub fn sign(url: &Url, body: &[u8], s: &mut Session, headers: &mut HeaderMap) -> Result<()> {
    let (i, p, sdk) = (&s.identity, &s.profile, s.sdk.as_mut().ok_or_else(invalid)?);
    let timestamp = Utc::now().timestamp();
    let start = sdk.fetched_at.timestamp() as u64;
    let nonce = u32::from_le_bytes(random()) & 0x7fffffff;
    let digest = if body.is_empty() {
        [0; 16]
    } else {
        Md5::digest(body).into()
    };
    let query = url.query().unwrap_or("");
    let proof = codec::proof(sdk.algorithm, nonce, query, &digest)?;
    let os = p
        .os_version
        .split('.')
        .next()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    let mut udid_buf = [0u8; 25];
    let mut udid_len = 0usize;
    for &b in i.clientudid.as_bytes() {
        if b != b'-' {
            udid_buf[udid_len] = b;
            udid_len += 1;
            if udid_len == 25 {
                break;
            }
        }
    }
    let count = sdk.request_count.checked_add(1).ok_or_else(invalid)?;
    let counters = Message::with_capacity(32)
        .int(1, count.wrapping_mul(2))
        .int(2, 2)
        .int(5, 2)
        .int(6, 2)
        .int(7, start.wrapping_mul(2))
        .int(8, 2);
    let profile = Message::with_capacity(64)
        .bytes(1, &p.model)
        .int(2, u64::from(os) * 2)
        .bytes(3, &p.channel)
        .int(4, 539064320)
        .int(5, 35651584);
    let algorithm = Message::with_capacity(24)
        .int(1, u64::from(sdk.algorithm) * 2)
        .bytes(2, proof);
    let payload = Message::with_capacity(320)
        .int(1, 1077940818)
        .int(2, 2)
        .int(3, u64::from(nonce) * 2)
        .bytes(4, "1233")
        .bytes(5, &i.device_id)
        .bytes(6, "2142840551")
        .bytes(7, VERSION)
        .bytes(8, "v05.03.01-ov-android")
        .int(9, 168165952)
        .bytes(10, codec::FLAGS)
        .int(12, timestamp as u64 * 2)
        .bytes(13, &Sm3::digest(digest)[..6])
        .bytes(14, &Sm3::digest(query)[..6])
        .bytes(15, counters.0)
        .bytes(16, &udid_buf[..udid_len])
        .int(17, timestamp as u64 * 2)
        .bytes(20, "none")
        .int(21, 624)
        .bytes(23, profile.0)
        .bytes(24, &sdk.seed)
        .int(25, 10)
        .bytes(26, algorithm.0)
        .int(27, start.wrapping_mul(2))
        .int(28, 1006)
        .int(29, 540176)
        .int(30, 6)
        .int(31, u64::from(u32::from_le_bytes(random())))
        .int(33, 4);
    let mut prefix = [0xec, 0, 0, 0, 0, 1, 0xd0, 5, 0x18];
    prefix[1..5].copy_from_slice(&random::<4>());
    let mut ts_buf = [0u8; 24];
    let ts_str = fmt_i64_buf(timestamp, &mut ts_buf);
    headers.insert(
        "x-khronos",
        HeaderValue::from_bytes(ts_str.as_bytes()).map_err(|_| invalid())?,
    );
    let mut ticket_buf = [0u8; 24];
    let ticket_str = fmt_i64_buf(timestamp * 1000, &mut ticket_buf);
    headers.insert(
        "x-ss-req-ticket",
        HeaderValue::from_bytes(ticket_str.as_bytes()).map_err(|_| invalid())?,
    );
    headers.insert(
        "x-ladon",
        HeaderValue::from_str(&codec::ladon(timestamp, random())).map_err(|_| invalid())?,
    );
    headers.insert(
        "x-argus",
        HeaderValue::from_str(&codec::argus(&payload.0, random(), prefix, None)?)
            .map_err(|_| invalid())?,
    );
    sdk.request_count = count;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_protobuf() {
        let encoded = Message::new()
            .int(1, 150)
            .bytes(2, "abc")
            .int(3, u64::MAX)
            .0;
        assert_eq!(
            hex::encode(&encoded),
            "089601120361626318ffffffffffffffffff01"
        );
        assert_eq!(field(&encoded, 2).unwrap(), b"abc");
        for bad in ["120561", "ffffffffffffffffffffff", "080180", "0000", "0b00"] {
            assert!(field(&hex::decode(bad).unwrap(), 2).is_err());
        }
    }
    #[test]
    fn original_seed_and_signature_state() {
        let mut s = Session::fresh();
        s.sdk = Some(decode_seed(include_bytes!("../../tests/fixtures/sdk-seed.bin")).unwrap());
        let mut u = Url::parse("https://api19-va.tiktokv.com/aweme/v1/play/?extra=1").unwrap();
        common(&mut u, &s, &[], Utc::now());
        assert!(u.query().unwrap().contains("%2A"));
        assert!(u.query().unwrap().contains("extra=1"));
        let mut h = HeaderMap::new();
        sign(&u, &[], &mut s, &mut h).unwrap();
        assert_eq!(h.len(), 4);
        assert_eq!(s.sdk.unwrap().request_count, 1);
    }
}
