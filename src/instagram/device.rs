use crate::{Error, Result};
use rand::{Rng, seq::SliceRandom};
use reqwest::header::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const APP_ID: &str = "567067343352427";
pub const DEFAULT: &str = "pixel-7-android-17";

#[derive(Serialize)]
pub struct Profile {
    pub id: &'static str,
    model: &'static str,
    manufacturer: &'static str,
    brand: &'static str,
    device: &'static str,
    cpu: &'static str,
    android_version: u8,
    android_api: u8,
    dpi: u16,
    resolution: &'static str,
    tls_profile: &'static str,
}

const fn profile(
    id: &'static str,
    model: &'static str,
    device: &'static str,
    version: u8,
    samsung: bool,
) -> Profile {
    Profile {
        id,
        model,
        device,
        android_version: version,
        android_api: version + 20,
        dpi: 420,
        manufacturer: if samsung { "samsung" } else { "Google" },
        brand: if samsung { "samsung" } else { "google" },
        cpu: if samsung { "qcom" } else { device },
        resolution: if samsung { "1080x2340" } else { "1080x2400" },
        tls_profile: "instagram-android-mns-452",
    }
}

// Profile IDs are persisted. Introduce a new ID for a new device or release.
pub static PROFILES: [Profile; 5] = [
    profile(DEFAULT, "Pixel 7", "panther", 17, false),
    profile("pixel-7-android-15", "Pixel 7", "panther", 15, false),
    profile("pixel-8-android-15", "Pixel 8", "shiba", 15, false),
    profile("galaxy-s23-android-14", "SM-S911B", "dm1q", 14, true),
    profile("galaxy-s23-android-15", "SM-S911B", "dm1q", 15, true),
];

fn find(id: &str) -> Option<&'static Profile> {
    PROFILES.iter().find(|p| p.id == id)
}

pub fn check(id: &str) -> Result<()> {
    if matches!(id, "" | "random") || find(id).is_some() {
        return Ok(());
    }
    Err(Error::new(
        "invalid_device_profile",
        "Choose an Instagram device_profile from /v1/instagram/device-profiles or use random",
        422,
    ))
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Device {
    version: u8,
    pub profile_id: String,
    pub device_id: Uuid,
    pub family_device_id: Uuid,
    pub android_id: String,
}

impl Device {
    pub fn new(selection: &str) -> Result<Self> {
        check(selection)?;
        let mut rng = rand::thread_rng();
        let p = find(selection).unwrap_or_else(|| PROFILES.choose(&mut rng).unwrap());
        Ok(Self {
            version: 1,
            profile_id: p.id.into(),
            device_id: Uuid::new_v4(),
            family_device_id: Uuid::new_v4(),
            android_id: format!("android-{:016x}", rng.r#gen::<u64>()),
        })
    }
    pub fn valid(&self) -> bool {
        self.version == 1
            && find(&self.profile_id).is_some()
            && self.device_id != self.family_device_id
            && [self.device_id, self.family_device_id]
                .iter()
                .all(|v| v.get_version_num() == 4 && v.get_variant() == uuid::Variant::RFC4122)
            && self.android_id.strip_prefix("android-").is_some_and(|s| {
                s.len() == 16
                    && s.bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            })
    }
}

pub fn user_agent(device: Option<&Device>) -> String {
    let p = device
        .and_then(|d| find(&d.profile_id))
        .unwrap_or(&PROFILES[0]);
    let mut maker = p.manufacturer.to_owned();
    if p.brand != p.manufacturer {
        maker.push('/');
        maker.push_str(p.brand);
    }
    format!(
        "Instagram 452.1.0.53.64 Android ({}/{}; {}dpi; {}; {}; {}; {}; {}; en_US; 1096920925)",
        p.android_api, p.android_version, p.dpi, p.resolution, maker, p.model, p.device, p.cpu
    )
}
pub fn headers(device: Option<&Device>) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("user-agent", user_agent(device).parse().unwrap());
    h.insert("x-ig-app-id", HeaderValue::from_static(APP_ID));
    if let Some(d) = device {
        h.insert("x-ig-device-id", d.device_id.to_string().parse().unwrap());
        h.insert(
            "x-ig-family-device-id",
            d.family_device_id.to_string().parse().unwrap(),
        );
        h.insert("x-ig-android-id", d.android_id.parse().unwrap());
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_profiles_and_legacy_headers() {
        assert_eq!(
            user_agent(None),
            "Instagram 452.1.0.53.64 Android (37/17; 420dpi; 1080x2400; Google/google; Pixel 7; panther; panther; en_US; 1096920925)"
        );
        assert!(!headers(None).contains_key("x-ig-device-id"));
        for profile in &PROFILES {
            let d = Device::new(profile.id).unwrap();
            assert!(d.valid());
            assert!(user_agent(Some(&d)).contains(profile.model));
            assert_eq!(headers(Some(&d))["x-ig-android-id"], d.android_id);
        }
        assert!(Device::new("unknown").is_err());
    }
}
