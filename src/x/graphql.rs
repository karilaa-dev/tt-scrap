//! X's web-client post query. Keep the operation ID, flags and field toggles
//! together when updating the protocol. See FxEmbed in THIRD_PARTY_NOTICES.md.
use super::detail::{ActivatePayload, PostEnvelope, TweetResult, TweetResultField};
use crate::{
    Error, Result,
    net::{self, Transport},
};
use reqwest::{
    RequestBuilder, Response,
    header::{self, HeaderMap, HeaderValue},
};
use serde::de::DeserializeOwned;
use serde_json::json;
use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::time::timeout;

// Public X web application identifier, shared by anonymous browser sessions.
// No operator credentials or logged-in account are involved.
const WEB_CLIENT: &str = "Bearer AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs%3D1Zv7ttfk8LF81IUq16cHjhLTvJu4FA33AGWWjCpTnA";
const ACTIVATE: &str = "https://api.x.com/1.1/guest/activate.json";
const TWEET: &str = "https://api.x.com/graphql/U8lc5aomF5krJzZ9vJ9wxg/TweetResultByRestId";
const TOGGLES: &str = r#"{"withArticleRichContentState":true,"withArticlePlainText":false,"withGrokAnalyze":false,"withDisallowedReplyControls":false}"#;
const ERROR_DRAIN_LIMIT: usize = 4096;
const ERROR_DRAIN_TIMEOUT: Duration = Duration::from_millis(50);

static FEATURES: LazyLock<String> = LazyLock::new(|| {
    json!({
        "rweb_video_screen_enabled": false,
        "profile_label_improvements_pcf_label_in_post_enabled": true,
        "responsive_web_profile_redirect_enabled": false,
        "rweb_tipjar_consumption_enabled": false,
        "verified_phone_label_enabled": false,
        "creator_subscriptions_tweet_preview_api_enabled": true,
        "responsive_web_graphql_timeline_navigation_enabled": true,
        "premium_content_api_read_enabled": false,
        "communities_web_enable_tweet_community_results_fetch": true,
        "c9s_tweet_anatomy_moderator_badge_enabled": true,
        "responsive_web_grok_analyze_button_fetch_trends_enabled": false,
        "responsive_web_grok_analyze_post_followups_enabled": true,
        "responsive_web_jetfuel_frame": true,
        "responsive_web_grok_share_attachment_enabled": true,
        "responsive_web_grok_annotations_enabled": true,
        "articles_preview_enabled": true,
        "responsive_web_edit_tweet_api_enabled": true,
        "graphql_is_translatable_rweb_tweet_is_translatable_enabled": true,
        "view_counts_everywhere_api_enabled": true,
        "longform_notetweets_consumption_enabled": true,
        "responsive_web_twitter_article_tweet_consumption_enabled": true,
        "content_disclosure_indicator_enabled": true,
        "content_disclosure_ai_generated_indicator_enabled": true,
        "responsive_web_grok_show_grok_translated_post": true,
        "responsive_web_grok_analysis_button_from_backend": true,
        "post_ctas_fetch_enabled": true,
        "freedom_of_speech_not_reach_fetch_enabled": true,
        "standardized_nudges_misinfo": true,
        "tweet_with_visibility_results_prefer_gql_limited_actions_policy_enabled": true,
        "longform_notetweets_rich_text_read_enabled": true,
        "longform_notetweets_inline_media_enabled": true,
        "responsive_web_grok_image_annotation_enabled": true,
        "responsive_web_grok_imagine_annotation_enabled": true,
        "responsive_web_grok_community_note_auto_translation_is_enabled": true,
        "responsive_web_enhance_cards_enabled": false,
        "rweb_cashtags_enabled": false,
        "rweb_cashtags_composer_attachment_enabled": false,
        "rweb_sports_post_context_enabled": false,
        "x_elections_post_context_enabled": false,
        "rweb_conversational_replies_downvote_enabled": false,
        "responsive_web_nested_quote_preview_enabled": false,
        "responsive_web_made_on_x_label_enabled": false
    })
    .to_string()
});

// Precompute the percent-encoded static query string once so post lookups
// avoid allocating a JSON DOM and re-encoding ~2.4 KiB of feature flags.
static TWEET_URL_PARTS: LazyLock<(String, String)> = LazyLock::new(|| {
    const PLACEHOLDER: &str = "__TWEET_ID__";
    let variables = format!(
        r#"{{"tweetId":"{PLACEHOLDER}","withCommunity":false,"includePromotedContent":false,"withVoice":false}}"#
    );
    let mut url = reqwest::Url::parse(TWEET).expect("valid X GraphQL URL");
    url.query_pairs_mut()
        .append_pair("variables", &variables)
        .append_pair("features", &FEATURES)
        .append_pair("fieldToggles", TOGGLES);
    let full: String = url.into();
    let (prefix, suffix) = full
        .split_once(PLACEHOLDER)
        .expect("placeholder present in precomputed X query");
    (prefix.to_owned(), suffix.to_owned())
});

fn headers(request: RequestBuilder) -> RequestBuilder {
    request
        .header(header::AUTHORIZATION, HeaderValue::from_static(WEB_CLIENT))
        .header(header::USER_AGENT, HeaderValue::from_static(net::BROWSER))
        .header(header::ACCEPT, HeaderValue::from_static("application/json"))
        .header("x-twitter-active-user", HeaderValue::from_static("yes"))
        .header("x-twitter-client-language", HeaderValue::from_static("en"))
}

fn rejected() -> Error {
    Error::new(
        "upstream_authentication_error",
        "X rejected the guest session",
        502,
    )
}

pub(crate) fn unavailable() -> Error {
    Error::new("content_deleted", "X post is unavailable", 404)
}

fn rate_limited(
    retry_after_header: Option<&HeaderValue>,
    reset_header: Option<&HeaderValue>,
) -> Error {
    let retry_after = retry_after_header
        .and_then(|v| v.to_str().ok())
        .map(net::retry_after)
        .unwrap_or_default();
    let reset = reset_header
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<i64>().ok());
    // X usually supplies an absolute reset time. Bound both hints to
    // the same maximum used by the other clients.
    let seconds = reset
        .unwrap_or(0)
        .saturating_sub(chrono::Utc::now().timestamp())
        .clamp(0, 86400);
    let delay = retry_after.max(Duration::from_secs(seconds as u64));
    if delay.is_zero() {
        super::limited()
    } else {
        super::limited().limited(delay)
    }
}

fn rate_limited_from_headers(headers: &HeaderMap) -> Error {
    rate_limited(
        headers.get("retry-after"),
        headers.get("x-rate-limit-reset"),
    )
}

fn api_error(
    code: Option<i64>,
    retry_after: Option<&HeaderValue>,
    reset: Option<&HeaderValue>,
) -> Error {
    match code {
        Some(32 | 89 | 239) => rejected(),
        Some(88) => rate_limited(retry_after, reset),
        Some(63 | 144) => unavailable(),
        Some(179) => Error::new("content_private", "X post is private", 403),
        _ => Error::upstream("X API returned an error"),
    }
}

// Drain small error bodies so reqwest can return the proxy TLS tunnel to the
// keep-alive pool (especially on 401/403 right before guest re-activation).
async fn drain_small(response: Response) {
    if response
        .content_length()
        .is_none_or(|n| n <= ERROR_DRAIN_LIMIT as u64)
    {
        let _ = timeout(
            ERROR_DRAIN_TIMEOUT,
            net::read_limited(response, ERROR_DRAIN_LIMIT),
        )
        .await;
    }
}

async fn read_json<T: DeserializeOwned>(
    response: Response,
    limit: usize,
) -> Result<(T, Option<HeaderValue>, Option<HeaderValue>)> {
    let status = response.status().as_u16();
    match status {
        200 => {}
        401 | 403 => {
            drain_small(response).await;
            return Err(rejected());
        }
        429 => {
            let err = rate_limited_from_headers(response.headers());
            drain_small(response).await;
            return Err(err);
        }
        _ => {
            drain_small(response).await;
            return Err(Error::upstream("X API request failed"));
        }
    }
    let retry_after = response.headers().get("retry-after").cloned();
    let reset = response.headers().get("x-rate-limit-reset").cloned();
    let body = net::read_limited(response, limit).await?;
    let data =
        serde_json::from_slice(&body).map_err(|_| Error::upstream("Invalid X API response"))?;
    Ok((data, retry_after, reset))
}

pub(super) async fn activate(http: &Transport) -> Result<Arc<str>> {
    let response = http
        .send(|client| headers(client.post(ACTIVATE)).body(""))
        .await?;
    let (data, retry_after, reset): (ActivatePayload, _, _) = read_json(response, 64 << 10).await?;
    if let Some(code) = data.first_error {
        return Err(api_error(code, retry_after.as_ref(), reset.as_ref()));
    }
    data.guest_token
        .filter(|s| !s.is_empty() && s.len() <= 128 && s.bytes().all(|c| c.is_ascii_digit()))
        .map(Arc::from)
        .ok_or_else(|| Error::upstream("X did not return a guest session"))
}

pub(super) async fn post(http: &Transport, token: &str, id: &str) -> Result<Box<TweetResult>> {
    // Only the decimal post ID is substituted into the encoded query.
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::link("Invalid X post ID"));
    }
    let (prefix, suffix) = &*TWEET_URL_PARTS;
    let mut url = String::with_capacity(prefix.len() + id.len() + suffix.len());
    url.push_str(prefix);
    url.push_str(id);
    url.push_str(suffix);
    let response = http
        .send(|client| headers(client.get(&url)).header("x-guest-token", token))
        .await?;
    let (envelope, retry_after, reset): (PostEnvelope, _, _) =
        read_json(response, net::METADATA_LIMIT).await?;
    if let Some(code) = envelope.first_error {
        return Err(api_error(code, retry_after.as_ref(), reset.as_ref()));
    }
    match envelope.tweet_result {
        TweetResultField::Present(tweet) => Ok(tweet),
        TweetResultField::Unavailable => Err(unavailable()),
        TweetResultField::Invalid => Err(Error::upstream("Invalid X post response")),
    }
}
