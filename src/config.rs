use std::{collections::HashMap, path::Path, time::Duration};

use url::Url;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InstagramMethod {
    App,
    Legacy,
}

// Deliberately no Debug implementation. Several fields contain credentials.
#[derive(Clone)]
pub struct Config {
    pub api_key: String,
    pub host: String,
    pub port: u16,
    pub db_url: String,
    pub schema: String,
    pub proxy_file: String,
    pub include_host: bool,
    pub data_only: bool,
    pub session_id: String,
    pub temp_dir: String,
    pub cache_ttl: Duration,
    pub metadata_ttl: Duration,
    pub resolution_ttl: Duration,
    pub cache_max: usize,
    pub extraction_concurrency: usize,
    pub download_concurrency: usize,
    pub connections: usize,
    pub max_queue: usize,
    pub max_duration: i64,
    pub max_bytes: u64,
    pub memory_file: u64,
    pub memory_total: u64,
    pub parts: usize,
    pub app_timeout: Duration,
    pub x_timeout: Duration,
    pub pinterest_timeout: Duration,
    pub resolve_timeout: Duration,
    pub download_timeout: Duration,
    pub header_timeout: Duration,
    pub idle_timeout: Duration,
    pub info_attempts: usize,
    pub resolve_attempts: usize,
    pub download_attempts: usize,
    pub retry_delay: Duration,
    pub rapid_key: String,
    pub rapid_host: String,
    pub rapid_url: String,
    pub ig_method: InstagramMethod,
    pub accounts_file: String,
    pub accounts_dir: String,
    pub legacy_fallback: bool,
    pub active_accounts: usize,
    pub account_concurrency: usize,
    pub account_downloads: usize,
    pub ig_timeout: Duration,
    pub legacy_concurrency: usize,
    pub ig_attempts: usize,
    pub legacy_timeout: Duration,
    pub ig_retry_delay: Duration,
    pub bot_token: String,
    pub telegram_url: String,
    pub pipelines: usize,
    pub uploads: usize,
    pub preparation: usize,
    pub upload_timeout: Duration,
    pub thumbnail_wait: Duration,
    pub upload_max: u64,
    pub image_workers: usize,
    pub image_memory: u64,
    pub log_level: String,
}

fn invalid(name: &str) -> String {
    format!("invalid configuration: {name}")
}

impl Config {
    pub fn load() -> Result<Self, String> {
        let mut file = HashMap::new();
        if Path::new(".env").exists() {
            // Avoid modifying process-wide environment in a multithreaded runtime.
            for row in dotenvy::from_path_iter(".env").map_err(|_| "cannot open .env")? {
                let (k, v) = row.map_err(|_| "cannot parse .env")?;
                file.insert(k.to_ascii_uppercase(), v);
            }
        }
        let vars = std::env::vars_os()
            .filter_map(|(k, v)| {
                Some((
                    k.into_string().ok()?.to_ascii_uppercase(),
                    v.into_string().ok()?,
                ))
            })
            .collect();
        Self::parse_with_defaults(&vars, &file)
    }

    pub fn parse(vars: &HashMap<String, String>) -> Result<Self, String> {
        Self::parse_with_defaults(vars, &HashMap::new())
    }

    fn parse_with_defaults(
        vars: &HashMap<String, String>,
        file: &HashMap<String, String>,
    ) -> Result<Self, String> {
        // An explicit process override (including an empty token) beats either spelling in .env.
        let lookup = |name: &str| {
            let legacy = match name {
                "BOT_TOKEN" => Some("TELEGRAM_BOT_TOKEN"),
                "SCRAP_DB_SCHEMA" => Some("DB_SCHEMA"),
                _ => None,
            };
            [vars, file].into_iter().find_map(|source| {
                source
                    .get(name)
                    .or_else(|| legacy.and_then(|key| source.get(key)))
            })
        };
        let get =
            |name: &str, default: &str| lookup(name).cloned().unwrap_or_else(|| default.to_owned());
        let flag = |name: &str| match get(name, "").to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(true),
            "false" | "0" | "no" | "off" | "" => Ok(false),
            _ => Err(invalid(name)),
        };
        let count = |name: &str, default: usize, min: usize, max: usize| {
            let Some(v) = lookup(name) else {
                return Ok(default);
            };
            v.parse::<usize>()
                .ok()
                .filter(|n| (min..=max).contains(n))
                .ok_or_else(|| invalid(name))
        };
        let seconds = |name: &str, default: f64, min: f64, max: f64| {
            let n = lookup(name)
                .map(|v| v.parse::<f64>())
                .transpose()
                .map_err(|_| invalid(name))?
                .unwrap_or(default);
            if !(min..=max).contains(&n) {
                return Err(invalid(name));
            }
            Ok(Duration::from_secs_f64(n))
        };
        let mb = |name, default| count(name, default, 0, 1 << 40).map(|n| (n as u64) << 20);
        let api_key = get("TT_SCRAP_API_KEY", "");
        if api_key.len() < 16 {
            return Err(invalid("TT_SCRAP_API_KEY"));
        }
        let db_url = get("DB_URL", "");
        if db_url.trim().is_empty() {
            return Err(invalid("DB_URL"));
        }
        let schema = get("SCRAP_DB_SCHEMA", "public");
        if !(1..=63).contains(&schema.len())
            || !schema
                .bytes()
                .enumerate()
                .all(|(i, b)| b == b'_' || b.is_ascii_lowercase() || i > 0 && b.is_ascii_digit())
        {
            return Err(invalid("SCRAP_DB_SCHEMA"));
        }
        let session_id = get("TIKTOK_SESSION_ID", "");
        if !session_id
            .bytes()
            .all(|b| (0x20..0x7f).contains(&b) && !matches!(b, b';' | b'"' | b'\\'))
        {
            return Err(invalid("TIKTOK_SESSION_ID"));
        }
        let log_level = get("LOG_LEVEL", "INFO").trim().to_ascii_uppercase();
        if !matches!(
            log_level.as_str(),
            "DEBUG" | "INFO" | "WARN" | "WARNING" | "ERROR" | "CRITICAL"
        ) {
            return Err(invalid("LOG_LEVEL"));
        }
        let telegram_url = get("TELEGRAM_API_BASE_URL", "https://api.telegram.org")
            .trim()
            .trim_end_matches('/')
            .to_owned();
        if !Url::parse(&telegram_url).is_ok_and(|u| {
            matches!(u.scheme(), "http" | "https")
                && u.has_host()
                && u.query().is_none()
                && u.fragment().is_none()
        }) {
            return Err(invalid("TELEGRAM_API_BASE_URL"));
        }
        let ig_method = match get("INSTAGRAM_METHOD", "app")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "app" => InstagramMethod::App,
            "legacy" => InstagramMethod::Legacy,
            _ => return Err(invalid("INSTAGRAM_METHOD")),
        };
        let rapid = "instagram-downloader-download-instagram-stories-videos4.p.rapidapi.com";
        let mut rapid_host = get("RAPIDAPI_HOST", rapid);
        if rapid_host.is_empty() {
            rapid_host = rapid.to_owned();
        }
        // Preserve the independent routing header and API origin defaults.
        let mut rapid_url = get("RAPIDAPI_BASE_URL", &format!("https://{rapid}"));
        if rapid_url.is_empty() {
            rapid_url = format!("https://{rapid_host}");
        }
        Ok(Self {
            api_key,
            db_url,
            schema,
            session_id,
            log_level,
            telegram_url,
            ig_method,
            host: get("HOST", "0.0.0.0"),
            port: count("PORT", 8000, 1, 65535)? as u16,
            proxy_file: get("PROXY_FILE", ""),
            include_host: flag("PROXY_INCLUDE_HOST")?,
            data_only: flag("PROXY_DATA_ONLY")?,
            temp_dir: get("TEMP_DIR", ""),
            cache_ttl: seconds("CACHE_TTL_SECONDS", 600., 30., 86400.)?,
            metadata_ttl: seconds("TIKTOK_INFO_CACHE_TTL_SECONDS", 60., 1., 3600.)?,
            resolution_ttl: seconds("TIKTOK_RESOLUTION_CACHE_TTL_SECONDS", 600., 1., 86400.)?,
            cache_max: count("CACHE_MAX_ENTRIES", 10000, 100, 1000000)?,
            extraction_concurrency: count("EXTRACTION_CONCURRENCY", 32, 1, 512)?,
            download_concurrency: count("DOWNLOAD_CONCURRENCY", 64, 1, 1024)?,
            connections: count("HTTP_MAX_CONNECTIONS", 128, 1, 2048)?,
            max_queue: count("MAX_QUEUED_REQUESTS", 1024, 1, 100000)?,
            max_duration: count("MAX_VIDEO_DURATION", 0, 0, 86400)? as i64,
            max_bytes: count("MAX_ASSET_BYTES", 0, 0, 1 << 40)? as u64,
            memory_file: mb("MEDIA_MEMORY_MAX_MB", 250)?,
            memory_total: mb("MEDIA_MEMORY_BUDGET_MB", 1024)?,
            parts: count("DOWNLOAD_PARALLEL_PARTS", 4, 1, 16)?,
            app_timeout: seconds("TIKTOK_APP_TIMEOUT_SECONDS", 180., 0.001, 600.)?,
            pinterest_timeout: seconds("PINTEREST_REQUEST_TIMEOUT_SECONDS", 15., 0.001, 600.)?,
            x_timeout: seconds("X_REQUEST_TIMEOUT_SECONDS", 15., 0.001, 600.)?,
            resolve_timeout: seconds("URL_RESOLVE_TIMEOUT_SECONDS", 12., 0.001, 120.)?,
            download_timeout: seconds("UPSTREAM_DOWNLOAD_TIMEOUT_SECONDS", 60., 0.001, 600.)?,
            header_timeout: seconds("DOWNLOAD_HEADER_TIMEOUT_SECONDS", 10., 0.001, 600.)?,
            idle_timeout: seconds("DOWNLOAD_IDLE_TIMEOUT_SECONDS", 10., 0.001, 600.)?,
            info_attempts: count("VIDEO_INFO_MAX_RETRIES", 3, 1, 10)?,
            resolve_attempts: count("URL_RESOLVE_MAX_RETRIES", 3, 1, 10)?,
            download_attempts: count("DOWNLOAD_MAX_RETRIES", 3, 1, 10)?,
            retry_delay: seconds("DOWNLOAD_RETRY_BASE_DELAY", 1., 0., 30.)?,
            rapid_key: get("RAPIDAPI_KEY", ""),
            rapid_url,
            rapid_host,
            accounts_file: get("INSTAGRAM_ACCOUNTS_FILE", ""),
            accounts_dir: get("INSTAGRAM_ACCOUNTS_DIR", ""),
            legacy_fallback: flag("INSTAGRAM_LEGACY_FALLBACK")?,
            active_accounts: count("INSTAGRAM_ACTIVE_ACCOUNTS", 10, 1, 10000)?,
            account_concurrency: count("INSTAGRAM_ACCOUNT_CONCURRENCY", 1, 1, 64)?,
            account_downloads: count("INSTAGRAM_ACCOUNT_DOWNLOAD_CONCURRENCY", 2, 1, 64)?,
            ig_timeout: seconds("INSTAGRAM_APP_TIMEOUT_SECONDS", 15., 0.001, 600.)?,
            legacy_concurrency: count("INSTAGRAM_CONCURRENCY", 4, 1, 64)?,
            ig_attempts: count("INSTAGRAM_MAX_ATTEMPTS", 3, 1, 10)?,
            legacy_timeout: seconds("INSTAGRAM_REQUEST_TIMEOUT_SECONDS", 3., 0.001, 60.)?,
            ig_retry_delay: seconds("INSTAGRAM_RETRY_DELAY_SECONDS", 0.1, 0., 30.)?,
            bot_token: get("BOT_TOKEN", "").trim().to_owned(),
            pipelines: count("TELEGRAM_PIPELINE_CONCURRENCY", 32, 1, 1024)?,
            uploads: count("TELEGRAM_UPLOAD_CONCURRENCY", 32, 1, 256)?,
            preparation: count("TELEGRAM_PREPARATION_CONCURRENCY", 32, 1, 64)?,
            upload_timeout: seconds("TELEGRAM_UPLOAD_TIMEOUT_SECONDS", 600., 0.001, 3600.)?,
            thumbnail_wait: seconds("TELEGRAM_THUMBNAIL_WAIT_SECONDS", 1.5, 0., 30.)?,
            upload_max: mb("TELEGRAM_UPLOAD_MAX_MB", 50)?,
            image_workers: match count("IMAGE_CONVERSION_WORKERS", 32, 0, 64)? {
                0 => 32,
                n => n,
            },
            image_memory: match mb("IMAGE_MEMORY_BUDGET_MB", 1024)? {
                0 => 1 << 30,
                n => n,
            },
        })
    }

    #[cfg(test)]
    pub fn fixture() -> Self {
        Self::parse(&HashMap::from([
            ("DB_URL".into(), "postgresql://localhost/test".into()),
            ("TT_SCRAP_API_KEY".into(), "fixture-api-key-only".into()),
        ]))
        .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_names_and_legacy_overrides_respect_source_precedence() {
        let file = HashMap::from([
            ("DB_URL".into(), "postgresql://localhost/test".into()),
            ("TT_SCRAP_API_KEY".into(), "fixture-api-key-only".into()),
            ("BOT_TOKEN".into(), "123:file".into()),
            ("SCRAP_DB_SCHEMA".into(), "file_schema".into()),
            ("PORT".into(), "9000".into()),
            ("DOWNLOAD_IDLE_TIMEOUT_SECONDS".into(), "5".into()),
        ]);
        let mut vars = HashMap::from([
            ("TELEGRAM_BOT_TOKEN".into(), "123:legacy".into()),
            ("DB_SCHEMA".into(), "legacy_schema".into()),
        ]);
        let cfg = Config::parse_with_defaults(&vars, &file).unwrap();
        assert_eq!(cfg.bot_token, "123:legacy");
        assert_eq!(cfg.schema, "legacy_schema");
        assert_eq!(cfg.port, 9000);
        assert_eq!(cfg.idle_timeout, Duration::from_secs(5));

        vars.insert("BOT_TOKEN".into(), " 123:shared ".into());
        vars.insert("SCRAP_DB_SCHEMA".into(), "shared".into());
        let cfg = Config::parse_with_defaults(&vars, &file).unwrap();
        assert_eq!(cfg.bot_token, "123:shared");
        assert_eq!(cfg.schema, "shared");
        vars.insert("BOT_TOKEN".into(), "".into());
        assert!(
            Config::parse_with_defaults(&vars, &file)
                .unwrap()
                .bot_token
                .is_empty()
        );
        vars.insert("SCRAP_DB_SCHEMA".into(), "bad-name".into());
        assert_eq!(
            Config::parse_with_defaults(&vars, &file).err(),
            Some(invalid("SCRAP_DB_SCHEMA"))
        );
    }

    #[test]
    fn ranges_and_secrets() {
        let mut vars = HashMap::from([
            ("DB_URL".into(), "postgresql://localhost/test".into()),
            ("TT_SCRAP_API_KEY".into(), "fixture-api-key-only".into()),
        ]);
        for (name, bad) in [
            ("TIKTOK_SESSION_ID", "secret; sid_tt=value"),
            ("TIKTOK_SESSION_ID", "x\r\ny"),
            ("SCRAP_DB_SCHEMA", "bad-name"),
            ("DOWNLOAD_IDLE_TIMEOUT_SECONDS", "NaN"),
            ("DOWNLOAD_HEADER_TIMEOUT_SECONDS", "0"),
            ("X_REQUEST_TIMEOUT_SECONDS", "0"),
            ("TELEGRAM_API_BASE_URL", "https://x/?val=secret"),
            ("INSTAGRAM_METHOD", "rapidapi"),
            ("LOG_LEVEL", "fatal"),
            ("DOWNLOAD_PARALLEL_PARTS", "17"),
            ("MEDIA_MEMORY_BUDGET_MB", "-1"),
            ("PROXY_DATA_ONLY", "maybe"),
        ] {
            vars.insert(name.into(), bad.into());
            assert_eq!(Config::parse(&vars).err(), Some(invalid(name)));
            vars.remove(name);
        }
        vars.insert(
            "TELEGRAM_API_BASE_URL".into(),
            " http://[::1]:8081/tg/// ".into(),
        );
        vars.insert("DOWNLOAD_IDLE_TIMEOUT_SECONDS".into(), "0.05".into());
        vars.insert("IMAGE_MEMORY_BUDGET_MB".into(), "0".into());
        let cfg = Config::parse(&vars).unwrap();
        assert_eq!(cfg.telegram_url, "http://[::1]:8081/tg");
        assert_eq!(cfg.idle_timeout, Duration::from_millis(50));
        assert_eq!(cfg.image_memory, 1 << 30);
        assert_eq!(cfg.memory_file, 250 << 20);
        assert_eq!(cfg.active_accounts, 10);
        assert_eq!(cfg.parts, 4);
        vars.insert("RAPIDAPI_HOST".into(), "custom.example".into());
        let custom = Config::parse(&vars).unwrap();
        assert_eq!(custom.rapid_host, "custom.example");
        assert_eq!(custom.rapid_url, cfg.rapid_url);
        vars.insert("RAPIDAPI_BASE_URL".into(), "".into());
        assert_eq!(
            Config::parse(&vars).unwrap().rapid_url,
            "https://custom.example"
        );
    }
}
