use std::{borrow::Cow, fmt, time::Duration};

pub type Result<T> = std::result::Result<T, Error>;

/// Public errors carry only service-owned messages. In particular, reqwest
/// errors often contain full signed URLs and must never cross this boundary.
#[derive(Debug, Clone)]
pub struct Error {
    pub code: &'static str,
    pub message: Cow<'static, str>,
    pub status: u16,
    pub cooldown: Option<Duration>,
}

impl Error {
    pub fn new(code: &'static str, message: impl Into<Cow<'static, str>>, status: u16) -> Self {
        Self {
            code,
            message: message.into(),
            status,
            cooldown: None,
        }
    }
    pub fn limited(mut self, cooldown: Duration) -> Self {
        self.cooldown = Some(cooldown);
        self
    }
    pub fn invalid() -> Self {
        Self::new("validation_error", "Request validation failed", 422)
    }
    pub fn link(message: &'static str) -> Self {
        Self::new("invalid_link", message, 400)
    }
    pub fn upstream(message: &'static str) -> Self {
        Self::new("upstream_extraction_error", message, 502)
    }
    pub fn network() -> Self {
        Self::new(
            "upstream_network_error",
            "Upstream network request failed",
            502,
        )
    }
    pub fn timeout() -> Self {
        Self::new("upstream_timeout", "Upstream request timed out", 504)
    }
    pub fn busy() -> Self {
        Self::new("service_busy", "The request queue is full", 503)
    }
    pub fn unavailable(message: &'static str) -> Self {
        Self::new("service_not_configured", message, 503)
    }
    pub fn missing_asset() -> Self {
        Self::new(
            "asset_not_found_or_expired",
            "Asset has expired or is unavailable",
            404,
        )
    }
    pub fn missing_extraction() -> Self {
        Self::new(
            "extraction_not_found_or_expired",
            "Extraction has expired or is unavailable",
            404,
        )
    }
    pub fn internal() -> Self {
        Self::new("internal_error", "Internal server error", 500)
    }
    pub fn status(status: u16, operation: &str) -> Self {
        match status {
            404 | 410 => Self::new("content_deleted", format!("{operation} was not found"), 404),
            429 => Self::new(
                "upstream_rate_limited",
                format!("{operation} rate limit exceeded"),
                429,
            ),
            401 | 403 => Self::new(
                "upstream_network_error",
                format!("{operation} was rejected"),
                502,
            ),
            _ => Self::new("upstream_network_error", format!("{operation} failed"), 502),
        }
    }
    pub fn retryable(&self) -> bool {
        (self.status >= 500 || self.status == 429)
            && !matches!(self.code, "service_not_configured" | "service_busy")
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for Error {}
impl From<reqwest::Error> for Error {
    fn from(err: reqwest::Error) -> Self {
        if err.is_timeout() {
            Self::timeout()
        } else {
            Self::network()
        }
    }
}
impl From<tokio::time::error::Elapsed> for Error {
    fn from(_: tokio::time::error::Elapsed) -> Self {
        Self::timeout()
    }
}
