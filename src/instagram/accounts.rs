use super::{device::Device, session::State};
use crate::{Config, net};
use serde::{Deserialize, de::DeserializeOwned};
use std::{collections::HashSet, fs::File, io::Read, path::Path};

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Seed {
    pub id: String,
    pub authorization: String,
    session_file: String,
    pub proxy_url: Option<String>,
    pub device: Option<Device>,
    pub session_state: Option<State>,
}

pub fn valid_id(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

pub fn valid_authorization(auth: &str) -> bool {
    auth.strip_prefix("Bearer IGT:2:")
        .is_some_and(|token| !token.is_empty() && token.bytes().all(|c| c.is_ascii_graphic()))
}

type Startup<T> = Result<T, &'static str>;
fn read<T: DeserializeOwned>(path: &Path) -> Startup<T> {
    const LIMIT: u64 = 4 << 20;
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|f| f.take(LIMIT + 1).read_to_end(&mut bytes))
        .map_err(|_| "cannot read Instagram account configuration")?;
    if bytes.len() as u64 > LIMIT {
        return Err("Instagram account configuration exceeds 4 MiB");
    }
    serde_json::from_slice(&bytes).map_err(|_| "invalid Instagram account configuration JSON")
}

pub fn load(cfg: &Config) -> Startup<Vec<Seed>> {
    let mut rows = Vec::new();
    if !cfg.accounts_file.is_empty() {
        #[derive(Deserialize)]
        struct Manifest {
            #[serde(default)]
            accounts: Vec<Seed>,
        }
        let path = Path::new(&cfg.accounts_file);
        for mut row in read::<Manifest>(path)?.accounts {
            if !row.session_file.is_empty() {
                if !row.authorization.is_empty() {
                    return Err("account must use authorization or session_file exclusively");
                }
                let other: Seed = read(&path.with_file_name(&row.session_file))?;
                row.authorization = other.authorization;
                row.device = row.device.or(other.device);
                row.session_state = row.session_state.or(other.session_state);
                row.proxy_url = row.proxy_url.or(other.proxy_url);
            }
            rows.push(row);
        }
    }
    if !cfg.accounts_dir.is_empty() {
        let err = "cannot read Instagram accounts directory";
        let mut paths = std::fs::read_dir(&cfg.accounts_dir)
            .map_err(|_| err)?
            .map(|v| v.map(|e| e.path()))
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(|_| err)?;
        paths.sort_unstable();
        for path in paths {
            if path.extension().is_none_or(|s| s != "json") || path.is_dir() {
                continue;
            }
            let mut row: Seed = read(&path)?;
            if !row.session_file.is_empty() {
                return Err("account directory profiles require authorization");
            }
            if row.id.is_empty() {
                row.id = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .into();
            }
            rows.push(row);
        }
    }
    let mut ids = HashSet::new();
    let mut auth = HashSet::new();
    for row in &mut rows {
        if !valid_id(&row.id) || !ids.insert(&row.id) {
            return Err("invalid or duplicate Instagram account ID");
        }
        row.authorization = row.authorization.trim().into();
        if row.authorization.starts_with("IGT:2:") {
            row.authorization.insert_str(0, "Bearer ");
        }
        if !valid_authorization(&row.authorization) || !auth.insert(&row.authorization) {
            return Err("invalid or duplicate Instagram Android authorization");
        }
        if row.device.as_ref().is_some_and(|d| !d.valid())
            || row.session_state.as_mut().is_some_and(|s| !s.validate())
        {
            return Err("invalid Instagram session configuration");
        }
        if let Some(proxy) = &row.proxy_url {
            net::endpoint(proxy)?;
        }
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn relative_session_file_and_duplicate_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let save = |name: &str, data: &str| std::fs::write(dir.path().join(name), data).unwrap();
        save(
            "session.json",
            r#"{"authorization":"IGT:2:fixture","session_state":{"mid":"test"}}"#,
        );
        save(
            "manifest",
            r#"{"accounts":[{"id":"A","session_file":"session.json"}]}"#,
        );
        let mut cfg = Config::fixture();
        cfg.accounts_file = dir.path().join("manifest").display().to_string();
        let rows = load(&cfg).unwrap();
        assert_eq!(rows[0].authorization, "Bearer IGT:2:fixture");
        assert_eq!(rows[0].session_state.as_ref().unwrap().mid, "test");
        cfg.accounts_dir = dir.path().display().to_string();
        assert!(load(&cfg).is_err());
        assert!(!valid_authorization("Bearer IGT:2:abc\n"));
    }
}
