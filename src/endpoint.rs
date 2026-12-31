//! Route classification shared by admission, dispatch, operation headers and
//! request logging. Only static labels can reach logs, even for bad tokens.
use crate::{
    Result,
    platform::resolve::{self, Platform},
};
use axum::http::Method;

#[derive(Clone, Copy)]
pub(crate) enum Target {
    Auto,
    Fixed(Platform),
}

impl Target {
    pub(crate) fn platform(self, url: &str) -> Result<Platform> {
        match self {
            Self::Auto => resolve::detect(url),
            Self::Fixed(platform) => Ok(platform),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Action {
    Resolve,
    Extract(Target),
    Download(Target),
    Deliver(Target),
}

#[derive(Clone, Copy)]
pub(crate) enum Route<'a> {
    Missing,
    Docs,
    Redoc,
    Oauth,
    OpenApi,
    Live,
    Ready,
    Asset(&'a str),
    Post(Action),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Methods {
    Get,
    GetHead,
    Post,
}

impl Methods {
    pub(crate) fn accepts(self, method: &Method) -> bool {
        match self {
            Self::Get => *method == Method::GET,
            Self::GetHead => matches!(*method, Method::GET | Method::HEAD),
            Self::Post => *method == Method::POST,
        }
    }

    pub(crate) fn allow(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::GetHead => "GET, HEAD",
            Self::Post => "POST",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Endpoint<'a> {
    label: &'static str,
    pub(crate) route: Route<'a>,
}

const ASSET: &str = "/v1/assets/{token}";
const ROUTES: &[(&str, Route<'static>)] = {
    use Action::*;
    use Platform::*;
    use Route::*;
    use Target::*;
    &[
        ("/docs", Docs),
        ("/redoc", Redoc),
        ("/docs/oauth2-redirect", Oauth),
        ("/openapi.json", OpenApi),
        ("/health/live", Live),
        ("/health/ready", Ready),
        ("/v1/tiktok/resolutions", Post(Resolve)),
        ("/v1/extractions", Post(Extract(Auto))),
        ("/v1/tiktok/extractions", Post(Extract(Fixed(TikTok)))),
        ("/v1/instagram/extractions", Post(Extract(Fixed(Instagram)))),
        ("/v1/x/extractions", Post(Extract(Fixed(X)))),
        ("/v1/pinterest/extractions", Post(Extract(Fixed(Pinterest)))),
        ("/v1/downloads", Post(Download(Auto))),
        ("/v1/tiktok/downloads", Post(Download(Fixed(TikTok)))),
        ("/v1/instagram/downloads", Post(Download(Fixed(Instagram)))),
        ("/v1/x/downloads", Post(Download(Fixed(X)))),
        ("/v1/pinterest/downloads", Post(Download(Fixed(Pinterest)))),
        ("/v1/telegram-deliveries", Post(Deliver(Auto))),
        (
            "/v1/tiktok/telegram-deliveries",
            Post(Deliver(Fixed(TikTok))),
        ),
        (
            "/v1/instagram/telegram-deliveries",
            Post(Deliver(Fixed(Instagram))),
        ),
        ("/v1/x/telegram-deliveries", Post(Deliver(Fixed(X)))),
        (
            "/v1/pinterest/telegram-deliveries",
            Post(Deliver(Fixed(Pinterest))),
        ),
    ]
};

impl<'a> Endpoint<'a> {
    pub(crate) fn lookup(path: &'a str) -> Self {
        if let Some(token) = path.strip_prefix("/v1/assets/") {
            let route = if token.is_empty() || token.contains('/') {
                Route::Missing
            } else {
                Route::Asset(token)
            };
            return Self {
                label: ASSET,
                route,
            };
        }
        let &(label, route) = ROUTES
            .iter()
            .find(|(label, _)| *label == path)
            .unwrap_or(&("/unknown", Route::Missing));
        Self { label, route }
    }

    pub(crate) fn label(self) -> &'static str {
        self.label
    }

    pub(crate) fn methods(self) -> Option<Methods> {
        Some(match self.route {
            Route::Missing => return None,
            Route::Docs | Route::Redoc | Route::Oauth | Route::OpenApi => Methods::GetHead,
            Route::Live | Route::Ready | Route::Asset(_) => Methods::Get,
            Route::Post(_) => Methods::Post,
        })
    }

    pub(crate) fn supports_operation(self) -> bool {
        match self.route {
            Route::Post(Action::Resolve) => true,
            Route::Post(Action::Extract(target) | Action::Deliver(target)) => {
                matches!(target, Target::Auto | Target::Fixed(Platform::TikTok))
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn methods_and_stream_capabilities_match_the_openapi_contract() {
        let spec: serde_json::Value =
            serde_json::from_str(include_str!("../openapi.json")).unwrap();
        let paths = spec["paths"].as_object().unwrap();
        let mut registered = BTreeSet::new();
        for (path, _) in ROUTES {
            let endpoint = Endpoint::lookup(path);
            if endpoint.methods() != Some(Methods::GetHead) {
                assert!(registered.insert(*path));
            }
        }
        registered.insert(ASSET);
        assert_eq!(registered, paths.keys().map(String::as_str).collect());
        let reference = &paths["/v1/tiktok/extractions"]["post"];
        for (path, operation) in paths {
            let endpoint = Endpoint::lookup(path);
            let method = endpoint.methods().unwrap().allow().to_ascii_lowercase();
            assert!(operation[&method].is_object(), "{path}");
            let response = &operation[&method]["responses"]["200"];
            let content = &response["content"];
            if endpoint.supports_operation() {
                assert_eq!(
                    operation[&method]["parameters"], reference["parameters"],
                    "{path}"
                );
                assert_eq!(
                    response["headers"], reference["responses"]["200"]["headers"],
                    "{path}"
                );
                assert_eq!(
                    response["headers"]["X-TT-Operation-Attempt"]["schema"]["maximum"],
                    crate::operation::MAX_ATTEMPTS,
                    "{path}",
                );
            }
            assert_eq!(
                endpoint.supports_operation(),
                content[crate::operation::NDJSON].is_object(),
                "{path}"
            );
        }
    }

    #[test]
    fn static_labels_never_expose_unknown_paths_or_asset_tokens() {
        for path in [
            "/v1/assets/secret",
            "/v1/assets/secret/invalid",
            "/v1/assets/",
        ] {
            assert_eq!(Endpoint::lookup(path).label, ASSET);
        }
        assert_eq!(Endpoint::lookup("/missing/secret").label, "/unknown");
        assert!(Endpoint::lookup("/v1/assets/bad/token").methods().is_none());
    }
}
