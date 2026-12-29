//! X's TweetResultByRestId response. As in FxEmbed, the requested post owns
//! both the engagement counters and the ordered list of attached media.
use super::{Item, register_item};
use crate::{
    Error, Result,
    model::{Batch, Details, Kind, Post},
    x::{
        self, IMAGES, VIDEOS,
        detail::{
            MediaList, MediaType, Tweet, TweetResult, TweetType, UnavailableReason, ViewCount,
            XMedia,
        },
    },
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;
use std::borrow::Cow;
use url::Url;

fn creator<T>(post: &Tweet<T>) -> Option<String> {
    post.handles()
        .find(|s| {
            (1..=15).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        })
        .map(str::to_owned)
}

fn unescape_caption(text: &str) -> String {
    if !text.as_bytes().contains(&b'&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];
        if let Some(after) = rest.strip_prefix("&lt;") {
            out.push('<');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("&gt;") {
            out.push('>');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("&amp;") {
            out.push('&');
            rest = after;
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

fn caption<T>(post: &Tweet<T>, full_text: Option<&str>, media: &[XMedia]) -> Option<String> {
    let mut text = post
        .note_text()
        .filter(|s| !s.is_empty())
        .or(full_text)?
        .trim();
    // Drop only the short link supplied for the attachment itself.
    for item in media {
        if let Some(link) = item
            .url
            .as_deref()
            .filter(|s| s.starts_with("https://t.co/"))
            && let Some(rest) = text.strip_suffix(link)
        {
            text = rest.trim_end();
        }
    }
    (!text.is_empty()).then(|| unescape_caption(text))
}

fn parse_media_url(raw: &str, host: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    (x::media_url(&url) && url.host_str() == Some(host) && url.path() != "/").then_some(url)
}

fn photo(media: &XMedia) -> Result<Item> {
    let url = media
        .media_url_https
        .as_deref()
        .and_then(|raw| parse_media_url(raw, IMAGES))
        .ok_or_else(|| Error::upstream("X photo has no valid image URL"))?;
    // Some older URLs include an inline size suffix such as ".jpg:large".
    let raw_path = url.path().split(':').next().unwrap_or_default();
    let (base_path, ext) = match raw_path.rsplit_once('.') {
        Some((base, ext)) => (base, Some(Cow::Borrowed(ext))),
        None => (
            raw_path,
            url.query_pairs()
                .find(|(key, _)| key == "format")
                .map(|(_, v)| v),
        ),
    };
    let (format, extension) = match ext.as_deref() {
        Some("jpg" | "jpeg") => ("jpg", ".jpg"),
        Some("png") => ("png", ".png"),
        Some("webp") => ("webp", ".webp"),
        _ => return Err(Error::upstream("Unsupported X photo format")),
    };
    let base_len =
        "https://".len() + IMAGES.len() + base_path.len() + "?format=".len() + format.len();
    let mut original = String::with_capacity(base_len + "&name=orig".len());
    original.push_str("https://");
    original.push_str(IMAGES);
    original.push_str(base_path);
    original.push_str("?format=");
    original.push_str(format);
    let mut preview = String::with_capacity(original.len() + "&name=small".len());
    preview.push_str(&original);
    preview.push_str("&name=small");
    original.push_str("&name=orig");
    Ok(Item {
        kind: Kind::Image,
        duration: 0,
        width: media.original_info.width.unwrap_or(0),
        height: media.original_info.height.unwrap_or(0),
        urls: vec![original],
        cover: Some(vec![preview]),
        extension,
    })
}

// original_info describes the upload, which can be larger than every
// progressive MP4. Read the selected rendition's dimensions when present.
fn dimensions(url: &Url) -> Option<(i64, i64)> {
    url.path_segments()?.find_map(|part| {
        let (w, h) = part.split_once('x')?;
        let w = w.parse::<u16>().ok()?;
        let h = h.parse::<u16>().ok()?;
        (w > 0 && h > 0).then_some((i64::from(w), i64::from(h)))
    })
}

fn video(media: &XMedia, max: i64) -> Result<Item> {
    let millis = media.video_info.duration_millis.unwrap_or(0);
    let duration = millis / 1000 + i64::from(millis % 1000 != 0);
    if max > 0 && duration > max {
        return Err(Error::new(
            "content_too_long",
            "X video exceeds MAX_VIDEO_DURATION",
            413,
        ));
    }
    let (_, best) = media
        .video_info
        .mp4_variants
        .iter()
        .filter_map(|v| {
            let link = parse_media_url(&v.url, VIDEOS)?;
            if !link.path().ends_with(".mp4") {
                return None;
            }
            Some((v.bitrate, link))
        })
        .max_by_key(|(bitrate, link)| (!link.path().contains("/hevc/"), *bitrate))
        .ok_or_else(|| Error::upstream("X video has no progressive MP4 rendition"))?;
    let (width, height) = dimensions(&best).unwrap_or_else(|| {
        if media.kind == MediaType::AnimatedGif {
            (
                media.original_info.width.unwrap_or(0),
                media.original_info.height.unwrap_or(0),
            )
        } else {
            (0, 0)
        }
    });
    Ok(Item {
        kind: Kind::Video,
        duration,
        width,
        height,
        urls: vec![best.into()],
        cover: media
            .media_url_https
            .as_deref()
            .and_then(|raw| parse_media_url(raw, IMAGES))
            .map(|thumb| vec![thumb.into()]),
        extension: ".mp4",
    })
}

pub(crate) fn x_tweet(batch: &Batch<'_>, id: &str, data: TweetResult, max: i64) -> Result<Post> {
    if data.typename == TweetType::VisibilityResults {
        let post = data
            .tweet
            .as_deref()
            .ok_or_else(|| Error::upstream("Missing X post inside visibility wrapper"))?;
        normalize_tweet(batch, id, post, [data.views, data.view_count_info], max)
    } else {
        normalize_tweet(batch, id, &data, [None, None], max)
    }
}

fn normalize_tweet<T>(
    batch: &Batch<'_>,
    id: &str,
    post: &Tweet<T>,
    outer_views: [Option<ViewCount>; 2],
    max: i64,
) -> Result<Post> {
    match post.typename {
        TweetType::Unavailable => {
            return Err(match post.reason {
                UnavailableReason::Protected => {
                    Error::new("content_private", "X post is private", 403)
                }
                UnavailableReason::Restricted => {
                    Error::new("content_restricted", "X post requires authentication", 403)
                }
                UnavailableReason::Other => x::unavailable(),
            });
        }
        TweetType::Tombstone => return Err(x::unavailable()),
        TweetType::Tweet | TweetType::None => {}
        TweetType::Other | TweetType::VisibilityResults => {
            return Err(Error::upstream("Unsupported X post response"));
        }
    }
    let Some(legacy) = post.legacy.as_ref() else {
        return Err(Error::upstream("X did not return the requested post"));
    };
    let actual = post.rest_id.as_deref().or(legacy.id_str.as_deref());
    if actual != Some(id) || legacy.id_str.as_deref().is_some_and(|other| other != id) {
        return Err(Error::upstream("X did not return the requested post"));
    }
    let media = match (&legacy.extended_entities.media, &legacy.entities.media) {
        (MediaList::Invalid, _) | (MediaList::Absent, MediaList::Invalid) => {
            return Err(Error::upstream("Invalid X media list"));
        }
        (MediaList::TooMany, _) | (MediaList::Absent, MediaList::TooMany) => {
            return Err(Error::upstream("X post contains too many attachments"));
        }
        (MediaList::Items(list), _) | (MediaList::Absent, MediaList::Items(list)) => {
            list.as_slice()
        }
        (MediaList::Absent, MediaList::Absent) => &[],
    };
    if media.is_empty() {
        return Err(Error::new(
            "no_media",
            "X post has no attached photos or videos",
            422,
        ));
    }
    let mut items = Vec::with_capacity(media.len());
    for m in media {
        if m.unavailable() {
            return Err(Error::new(
                "content_restricted",
                "X attachment is unavailable",
                403,
            ));
        }
        items.push(match m.kind {
            MediaType::Photo => photo(m)?,
            MediaType::Video | MediaType::AnimatedGif => video(m, max)?,
            MediaType::Other => return Err(Error::upstream("Unsupported X attachment type")),
        });
    }
    let carousel = items.len() > 1;
    let mut cover = None;
    let entries = items
        .into_iter()
        .enumerate()
        .map(|(i, item)| {
            let mut entry = register_item(batch, id, carousel, i, item, &mut cover);
            entry.is_animated_gif = media[i].kind == MediaType::AnimatedGif;
            entry
        })
        .collect::<Vec<_>>();
    let (content_type, width, height, duration_seconds) = if carousel {
        ("carousel", None, None, None)
    } else {
        let first = &entries[0];
        (
            first.media_type.name(),
            first.width,
            first.height,
            first.duration_seconds,
        )
    };
    // The visibility wrapper can carry the counters independently of the
    // inner post. Never substitute media play counts or a quote's views.
    let views = [post.views, post.view_count_info]
        .into_iter()
        .chain(outer_views)
        .flatten()
        .next()
        .and_then(ViewCount::visible);
    Ok(Post {
        extraction_id: batch.id,
        source_id: id.to_owned(),
        creator_username: creator(post),
        content_type,
        cover,
        width,
        height,
        duration_seconds,
        likes: legacy.favorite_count,
        views,
        music: None,
        expires_at: batch.expires_at,
        expiry: batch.expiry,
        details: Details::X {
            comments: legacy.reply_count,
            caption: caption(post, legacy.full_text.as_deref(), media),
            created_at: legacy
                .created_at
                .as_deref()
                .and_then(|s| DateTime::parse_from_str(s, "%a %b %d %H:%M:%S %z %Y").ok())
                .map(|t| t.with_timezone(&Utc)),
            media: entries,
        },
    })
}

pub fn x(batch: &Batch<'_>, id: &str, data: &Value, max: i64) -> Result<Post> {
    let tweet =
        TweetResult::deserialize(data).map_err(|_| Error::upstream("Invalid X post response"))?;
    x_tweet(batch, id, tweet, max)
}
