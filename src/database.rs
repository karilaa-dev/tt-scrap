use crate::Config;
use sqlx::postgres::PgConnectOptions;
use std::str::FromStr;

pub fn options(cfg: &Config, statement_ms: u32) -> Result<PgConnectOptions, &'static str> {
    // The schema is validated once in Config. Never fall through to public
    // when a configured schema is absent or temporarily inaccessible.
    let opts = PgConnectOptions::from_str(&cfg.db_url).map_err(|_| "invalid DB_URL")?;
    Ok(opts.application_name("tt-scrap").options([
        ("search_path", format!("\"{}\"", cfg.schema)),
        ("statement_timeout", statement_ms.to_string()),
    ]))
}
