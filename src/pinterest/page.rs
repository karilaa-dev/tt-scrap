//! Pinterest pages can include unrelated recommendations. Decode only state
//! for the requested Pin, and skip the large application bundles as bytes.
use super::{Pin, check_visibility};
use crate::{Error, Result};
use memchr::{memchr, memmem};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Initial<'a> {
    #[serde(borrow, rename = "initialReduxState")]
    state: Redux<'a>,
}

#[derive(Deserialize)]
struct Redux<'a> {
    #[serde(borrow)]
    pins: BTreeMap<String, &'a RawValue>,
}

#[derive(Deserialize)]
struct Relay<'a> {
    #[serde(borrow)]
    data: BTreeMap<String, &'a RawValue>,
}

fn initial_pin(body: &[u8], id: &str) -> Option<Value> {
    let initial: Initial<'_> = serde_json::from_slice(body).ok()?;
    let data: Value = serde_json::from_str(initial.state.pins.get(id)?.get()).ok()?;
    (data["id"].as_str() == Some(id)).then_some(data)
}

const RELAY: &[u8] = b"window.__PWS_RELAY_REGISTER_COMPLETED_REQUEST__(";

fn relay(body: &[u8]) -> Option<Relay<'_>> {
    let call = body.strip_prefix(RELAY)?.trim_ascii_end();
    let args = call.strip_suffix(b";").unwrap_or(call).strip_suffix(b")")?;
    let payload = &args[memchr(b',', args)? + 1..];
    memmem::find(payload, b"v3GetPinQuery")?;
    serde_json::from_slice(payload).ok()
}

pub(super) fn parse(bytes: &[u8], id: &str, want_data: bool) -> Result<Pin> {
    let mut pin = Pin {
        data: Value::Null,
        relay: Value::Null,
    };
    let mut score = None;
    let mut reactions = Value::Null;
    let mut rest = bytes;
    let scripts = memmem::Finder::new(b"<script");
    while let Some(offset) = scripts.find(rest) {
        let tag = &rest[offset + b"<script".len()..];
        let Some(end) = memchr(b'>', tag) else { break };
        rest = tag[end + 1..].trim_ascii_start();
        let initial =
            want_data && memmem::find(&tag[..end], br#"id="__PWS_INITIAL_PROPS__""#).is_some();
        if !initial && !rest.starts_with(RELAY) {
            continue;
        }
        let Some(close) = memmem::find(rest, b"</script>") else {
            break;
        };
        let body = &rest[..close];
        rest = &rest[close + b"</script>".len()..];
        if memmem::find(body, id.as_bytes()).is_none() {
            continue;
        }
        if initial {
            if let Some(data) = initial_pin(body, id) {
                check_visibility(&data)?;
                pin.data = data;
            }
            continue;
        }
        let Some(fields) = relay(body) else {
            continue;
        };
        for (key, raw) in fields.data {
            if !key.starts_with("v3GetPinQuery") {
                continue;
            }
            let Ok(mut field) = serde_json::from_str::<Value>(raw.get()) else {
                continue;
            };
            if field["data"]["entityId"].as_str() != Some(id) {
                continue;
            }
            let data = &mut field["data"];
            check_visibility(data)?;
            // A preload can carry the reactions while the detail query
            // supplies the actual video. Both must belong to this Pin.
            let rank = (
                raw.get().contains(".mp4"),
                raw.get().contains("seoViewCount"),
                data["reactionCountsData"].is_array(),
                raw.get().len(),
            );
            if score.is_none_or(|old| rank > old) {
                score = Some(rank);
                std::mem::swap(&mut pin.relay, data);
            }
            if data["reactionCountsData"].is_array() {
                reactions = data["reactionCountsData"].take();
            }
        }
    }
    if pin.data.is_null() && pin.relay.is_null() {
        return Err(Error::upstream(
            "Pinterest page did not contain the requested Pin",
        ));
    }
    if pin.relay["reactionCountsData"].is_null() && !reactions.is_null() {
        pin.relay["reactionCountsData"] = reactions;
    }
    Ok(pin)
}
