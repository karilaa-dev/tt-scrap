//! Serialization at the Android protocol boundary. Byte fields borrow slices
//! when decoding, including the nested SDK response.
use super::{
    codec::{self, invalid, random},
    session::*,
};
use crate::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use md5::Md5;
use reqwest::{Url, header::HeaderMap};
use serde_json::{Value, json};
use sha2::Digest;
use sm3::Sm3;
use std::collections::BTreeMap;
use uuid::Uuid;

struct Message(Vec<u8>);

impl Message {
    fn new() -> Self {
        Self(Vec::with_capacity(64))
    }
    fn varint(&mut self, mut value: u64) {
        while value >= 128 {
            self.0.push((value as u8) | 0x80);
            value >>= 7;
        }
        self.0.push(value as u8);
    }
    fn int(mut self, n: u64, v: u64) -> Self {
        self.varint(n << 3);
        self.varint(v);
        self
    }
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

fn params(data: Value) -> BTreeMap<String, String> {
    data.as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), crate::platform::text(v)))
        .collect()
}

fn query(url: &mut Url, values: BTreeMap<String, String>) {
    // Go's QueryEscape escapes '*' and leaves '~' intact. This exact query
    // string is subsequently covered by the request signature.
    let encoded = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(values)
        .finish()
        .replace('*', "%2A")
        .replace("%7E", "~");
    url.set_query(Some(&encoded));
}

pub fn common(url: &mut Url, s: &Session, extras: Value, now: DateTime<Utc>) {
    let (p, i) = (&s.profile, &s.identity);
    let mut q = params(json!({
        "device_platform":"android","os":"android","ssmix":"a","_rticket":now.timestamp_millis(),
        "channel":p.channel,"aid":"1233","app_name":"musical_ly","version_code":CODE,
        "version_name":VERSION,"manifest_version_code":MANIFEST,"update_version_code":MANIFEST,
        "ab_version":VERSION,"resolution":p.resolution,"dpi":p.dpi,"device_type":p.model,
        "device_brand":p.brand,"language":p.language,"os_api":p.os_api,"os_version":p.os_version,
        "ac":"wifi","app_type":"normal","app_language":p.language,"region":p.region,"sys_region":p.region,
        "timezone_name":p.timezone,"timezone_offset":p.timezone_offset,"host_abi":"arm64-v8a",
        "locale":format!("{}-{}",p.language,p.region),"ts":now.timestamp(),"openudid":i.openudid
    }));
    if s.registered() {
        q.insert("device_id".into(), i.device_id.clone());
        q.insert("iid".into(), i.install_id.clone());
    }
    q.extend(params(extras));
    q.extend(
        url.query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned())),
    );
    query(url, q);
}

pub fn register(mut url: Url, s: &Session) -> Result<(Url, Vec<u8>)> {
    let now = Utc::now();
    let req_id = Uuid::new_v4().to_string();
    let (p, i) = (&s.profile, &s.identity);
    url.set_path("/service/2/device_register/");
    common(&mut url, s, json!({"req_id":req_id,"tt_data":"a"}), now);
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
    query(
        &mut url,
        params(json!({
            "lc_id":"2142840551","platform":"android","device_platform":"android","sdk_ver":"v05.03.01-alpha.2-ov-android",
            "sdk_ver_code":"84082976","app_ver":VERSION,"version_code":MANIFEST,"aid":"1233","iid":i.install_id,
            "did":i.device_id,"client_type":"inhouse","region_type":"ov","mode":"2"
        })),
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
    let udid = i.clientudid.replace('-', "");
    let count = sdk.request_count.checked_add(1).ok_or_else(invalid)?;
    let counters = Message::new()
        .int(1, count.wrapping_mul(2))
        .int(2, 2)
        .int(5, 2)
        .int(6, 2)
        .int(7, start.wrapping_mul(2))
        .int(8, 2);
    let profile = Message::new()
        .bytes(1, &p.model)
        .int(2, u64::from(os) * 2)
        .bytes(3, &p.channel)
        .int(4, 539064320)
        .int(5, 35651584);
    let algorithm = Message::new()
        .int(1, u64::from(sdk.algorithm) * 2)
        .bytes(2, proof);
    let payload = Message::new()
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
        .bytes(16, &udid.as_bytes()[..udid.len().min(25)])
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
    for (name, value) in [
        ("x-khronos", timestamp.to_string()),
        ("x-ss-req-ticket", (timestamp * 1000).to_string()),
        ("x-ladon", codec::ladon(timestamp, random())),
        ("x-argus", codec::argus(&payload.0, random(), prefix, None)?),
    ] {
        headers.insert(name, value.parse().map_err(|_| invalid())?);
    }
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
        common(&mut u, &s, json!({}), Utc::now());
        assert!(u.query().unwrap().contains("%2A"));
        assert!(u.query().unwrap().contains("extra=1"));
        let mut h = HeaderMap::new();
        sign(&u, &[], &mut s, &mut h).unwrap();
        assert_eq!(h.len(), 4);
        assert_eq!(s.sdk.unwrap().request_count, 1);
    }
}
