//! Only for unsigned media requests. Private API cookies, authentication and
//! request signing belong to the platform clients and never enter this path.
use crate::{
    Error, Result,
    net::{self, MediaResponse, Transport},
    tiktok::session::is_app_host_name,
};
use reqwest::{Url, header::HeaderMap};
use std::time::Duration;
use tokio::time::timeout;

#[derive(Clone, Copy)]
pub(crate) enum Policy {
    Legacy,
    TikTokCdn,
    Instagram,
    X,
    Pinterest,
}

impl Policy {
    fn invalid_url(self) -> Error {
        match self {
            Self::Legacy => Error::new("upstream_network_error", "Media URL is invalid", 502),
            Self::TikTokCdn => Error::new("invalid_media_url", "Media URL is invalid", 502),
            Self::Instagram => Error::upstream("Invalid Instagram media URL"),
            Self::Pinterest => Error::upstream("Invalid Pinterest media URL"),
            Self::X => Error::upstream("Invalid X media URL"),
        }
    }

    fn require_https_after(self, url: &Url) -> bool {
        match self {
            Self::Legacy => url.scheme() == "https",
            Self::TikTokCdn | Self::Instagram | Self::X | Self::Pinterest => true,
        }
    }

    pub(crate) async fn fetch(
        self,
        transport: &Transport,
        mut url: Url,
        headers: &HeaderMap,
        wait: Duration,
        requests: usize,
    ) -> Result<MediaResponse> {
        let mut https_only = matches!(self, Self::Instagram | Self::X | Self::Pinterest);
        for _ in 0..requests {
            if matches!(self, Self::TikTokCdn) && is_app_host_name(&url)
                || matches!(self, Self::X) && !crate::x::media_url(&url)
                || matches!(self, Self::Pinterest) && !crate::pinterest::media_url(&url)
                || !net::check_media_url(&url, https_only).await
            {
                return Err(self.invalid_url());
            }
            let response = timeout(
                wait,
                transport.send(|c| c.get(url.clone()).headers(headers.clone())),
            )
            .await??;
            if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                return Ok(response.into());
            }
            let location = net::header(response.headers(), "location");
            if location.is_empty() {
                return Err(Error::network());
            }
            https_only |= self.require_https_after(&url);
            url = url.join(location).map_err(|_| Error::network())?;
        }
        Err(Error::network())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Server;
    use axum::{Router, http::StatusCode, response::Redirect};

    #[tokio::test]
    async fn x_validates_the_cdn_on_every_hop() {
        let server = Server::new(Router::new().fallback(|uri: axum::http::Uri| async move {
            match uri.path() {
                "/offsite" => Redirect::temporary("https://example.org/a.jpg"),
                "/downgrade" => Redirect::temporary("http://pbs.twimg.com/a.jpg"),
                _ => panic!("redirect should be rejected before sending"),
            }
        }))
        .await;
        let mut proxy = Transport::open_media(&server.url, 1).unwrap();
        proxy.mock_loopback_proxy();
        for path in ["offsite", "downgrade"] {
            let url = Url::parse(&format!("https://pbs.twimg.com/{path}")).unwrap();
            let error = Policy::X
                .fetch(&proxy, url, &HeaderMap::new(), Duration::from_secs(1), 3)
                .await
                .err()
                .unwrap();
            assert_eq!(error.message, "Invalid X media URL");
        }
    }

    #[tokio::test]
    async fn each_hop_preserves_the_platform_policy_and_request_cap() {
        let server = Server::new(
            Router::new()
                .route(
                    "/start",
                    axum::routing::get(|| async { Redirect::temporary("/end") }),
                )
                .route("/end", axum::routing::get(|| async { StatusCode::OK })),
        )
        .await;
        let transport = Transport::open_media("", 1).unwrap();
        let headers = HeaderMap::new();
        let url = Url::parse(&format!("{}/start", server.url)).unwrap();
        let fetch = |policy: Policy, requests| {
            policy.fetch(
                &transport,
                url.clone(),
                &headers,
                Duration::from_secs(2),
                requests,
            )
        };
        assert!(fetch(Policy::Legacy, 1).await.is_err());
        assert_eq!(
            fetch(Policy::Legacy, 2).await.unwrap().response.status(),
            200
        );
        assert_eq!(
            fetch(Policy::TikTokCdn, 2).await.err().unwrap().code,
            "invalid_media_url"
        );
        assert!(fetch(Policy::Instagram, 2).await.is_err());
        assert!(Policy::Legacy.require_https_after(&Url::parse("https://example.org/").unwrap()));
    }
}
