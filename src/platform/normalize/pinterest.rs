//! Select complete renditions before creating any downloadable assets.
//! PinResource names are snake_case. Relay uses camelCase and splits the
//! same video's formats across multiple videoList* fields.
use super::{Item, register_item};
use crate::{
    Error, Result,
    media::mp4::VideoInfo,
    model::{Batch, Details, Kind, MAX_POST_MEDIA, Post},
    pinterest::{Pin, media_host, media_url},
    platform::{array, integer},
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::borrow::Cow;
use url::Url;

pub(crate) struct Prepared {
    items: Vec<Item>,
    creator: Option<String>,
    caption: Option<String>,
    created_at: Option<DateTime<Utc>>,
    likes: Option<i64>,
    views: Option<i64>,
    comments: Option<i64>,
}

impl Prepared {
    pub(crate) fn needs_page(&self) -> bool {
        self.items.iter().any(|m| {
            m.kind == Kind::Video && (self.views.is_none() || m.duration == 0 || m.cover.is_none())
        })
    }

    pub(crate) fn video_to_measure(&self) -> Option<&str> {
        let [item] = self.items.as_slice() else {
            return None;
        };
        if item.kind != Kind::Video {
            return None;
        }
        let url = item.urls.first()?;
        if item.width == 0 || item.height == 0 || item.duration == 0 {
            return Some(url.as_str());
        }
        let stem = url.split(['?', '#']).next()?.strip_suffix(".mp4")?;
        (tier(stem).is_some() || (item.width.min(item.height) > 720 && stem.contains("/720p/")))
            .then_some(url.as_str())
    }

    pub(crate) fn apply_video_info(&mut self, info: VideoInfo, max: i64) -> Result<()> {
        if let [item] = self.items.as_mut_slice()
            && item.kind == Kind::Video
        {
            let (width, height) = info.dimensions;
            if width > 0 && height > 0 {
                item.width = i64::from(width);
                item.height = i64::from(height);
            }
            if item.duration == 0
                && let Some(seconds) = info.duration_seconds
            {
                item.duration = i64::from(seconds);
                check_duration(item.duration, max)?;
            }
        }
        Ok(())
    }

    pub(crate) fn register(self, batch: &Batch<'_>, id: &str) -> Post {
        let mut cover = None;
        let album = self.items.len() > 1;
        let media: Vec<_> = self
            .items
            .into_iter()
            .enumerate()
            .map(|(i, item)| register_item(batch, id, album, i, item, &mut cover))
            .collect();
        let (content_type, width, height, duration_seconds) = if album {
            ("carousel", None, None, None)
        } else {
            let m = &media[0];
            (m.media_type.name(), m.width, m.height, m.duration_seconds)
        };
        Post {
            extraction_id: batch.id,
            source_id: id.into(),
            creator_username: self.creator,
            content_type,
            cover,
            width,
            height,
            duration_seconds,
            likes: self.likes,
            views: self.views,
            music: None,
            expires_at: batch.expires_at,
            expiry: batch.expiry,
            details: Details::Pinterest {
                comments: self.comments,
                caption: self.caption,
                created_at: self.created_at,
                media,
            },
        }
    }
}

fn count(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_str()?.parse().ok())
        .filter(|n| *n >= 0)
}

fn string<'a>(values: impl IntoIterator<Item = &'a Value>) -> Option<String> {
    values
        .into_iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|v| !v.is_empty())
        .map(str::to_owned)
}

// Most renditions are simple ASCII CDN paths. Borrow them while ranking
// large albums. Parse noncanonical paths, signed URLs and escaped characters
// with the same URL policy used by the downloader.
enum Candidate<'a> {
    Plain { raw: &'a str, path: &'a str },
    Parsed(Url),
}

impl<'a> Candidate<'a> {
    fn parse(value: &'a Value, kind: Kind) -> Option<Self> {
        let raw = value.as_str()?;
        let image = kind == Kind::Image;
        if let Some(rest) = raw.strip_prefix("https://")
            && let Some(slash) = rest.find('/')
        {
            let (host, path) = rest.split_at(slash);
            if media_host(host)
                && (host == "i.pinimg.com") == image
                && path.len() > 1
                && !path.contains("/.")
                && path
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'/' | b'-' | b'_' | b'.'))
            {
                return Some(Self::Plain { raw, path });
            }
        }
        let url = Url::parse(raw).ok()?;
        (media_url(&url) && (url.host_str() == Some("i.pinimg.com")) == image && url.path() != "/")
            .then_some(Self::Parsed(url))
    }

    fn path(&self) -> &str {
        match self {
            Self::Plain { path, .. } => path,
            Self::Parsed(url) => url.path(),
        }
    }

    fn into_url(self) -> Cow<'a, str> {
        match self {
            Self::Plain { raw, .. } => Cow::Borrowed(raw),
            Self::Parsed(url) => Cow::Owned(url.into()),
        }
    }

    fn large_image(&self) -> Option<Cow<'static, str>> {
        if let Self::Parsed(url) = self
            && url.query().is_some()
        {
            return None;
        }
        let tail = self.path().strip_prefix("/originals/")?;
        Some(Cow::Owned(format!("https://i.pinimg.com/1200x/{tail}")))
    }
}

fn image_url(value: &Value) -> Option<Cow<'_, str>> {
    Candidate::parse(value, Kind::Image).map(Candidate::into_url)
}

fn photo(data: &Value, relay: &Value) -> Result<Item> {
    let variants = data["images"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, v)| (key.as_str(), v))
        .chain(
            relay
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(key, v)| Some((key.strip_prefix("images_")?, v))),
        );
    let mut images = Vec::new();
    for (key, v) in variants {
        // Square preview tiles and link cards can crop much of the photo.
        if matches!(key, "60x60" | "136x136" | "600x315") {
            continue;
        }
        let Some(url) = Candidate::parse(&v["url"], Kind::Image) else {
            continue;
        };
        let (w, h) = (dimension(&v["width"]), dimension(&v["height"]));
        let original = matches!(key, "orig" | "originals") || url.path().starts_with("/originals/");
        images.push(((original, w * h), url, w, h));
    }
    images.sort_by_key(|v| std::cmp::Reverse(v.0));
    let Some((_, best, width, height)) = images.first() else {
        return Err(Error::new(
            "no_media",
            "Pinterest Pin has no downloadable image",
            422,
        ));
    };
    let extension = match best.path().rsplit('.').next() {
        Some("png") => ".png",
        Some("webp") => ".webp",
        Some("gif") => ".gif",
        _ => ".jpg",
    };
    let (width, height) = (*width, *height);
    let preview = images
        .iter()
        .rposition(|(_, _, w, _)| *w >= 320)
        .unwrap_or_default();
    // Some Story Pins advertise an original that the CDN refuses. Retry
    // at 1200px before dropping to a smaller listed rendition.
    let large = (width > 736).then(|| best.large_image()).flatten();
    let mut images: Vec<_> = images
        .into_iter()
        .map(|(_, url, _, _)| url.into_url())
        .collect();
    let preview = images[preview].to_string();
    if let Some(large) = large {
        images.insert(1, large);
    }
    let urls = distinct(images.into_iter(), 3);
    Ok(Item {
        kind: Kind::Image,
        duration: 0,
        width,
        height,
        urls,
        cover: Some(vec![preview]),
        extension,
    })
}

fn dimension(value: &Value) -> i64 {
    count(value).filter(|v| *v <= 65535).unwrap_or_default()
}

fn distinct<'a>(urls: impl Iterator<Item = Cow<'a, str>>, limit: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(limit.min(urls.size_hint().0));
    for url in urls {
        if !out.iter().any(|s: &String| s == url.as_ref()) {
            out.push(url.into_owned());
        }
        if out.len() == limit {
            break;
        }
    }
    out
}

// expMp4 files ending in _t1, _t2 or _720w are complete quality tiers.
// Unnumbered files often retain a higher bitrate at the same resolution.
fn tier(stem: &str) -> Option<u16> {
    let suffix = stem.rsplit_once('_')?.1;
    suffix
        .strip_prefix('t')
        .or_else(|| suffix.strip_suffix('w'))?
        .parse()
        .ok()
}

fn check_duration(seconds: i64, max: i64) -> Result<()> {
    if max > 0 && seconds > max {
        return Err(Error::new(
            "content_too_long",
            "Pinterest video exceeds MAX_VIDEO_DURATION",
            413,
        ));
    }
    Ok(())
}

fn video(sources: &[&Value], poster: &Value, max: i64, views: &mut Option<i64>) -> Result<Item> {
    let mut variants = Vec::new();
    let mut fallback_thumb: Option<Cow<'_, str>> = None;
    let mut duration = 0;
    for source in sources {
        *views = views
            .or_else(|| count(&source["seo_view_count"]))
            .or_else(|| count(&source["seoViewCount"]));
        duration = duration.max(integer(&source["duration"]));
        for (key, list) in source.as_object().into_iter().flatten() {
            if key != "video_list" && !key.starts_with("videoList") {
                continue;
            }
            for v in list.as_object().into_iter().flat_map(|map| map.values()) {
                duration = duration.max(integer(&v["duration"]));
                let thumb = image_url(&v["thumbnail"]);
                if fallback_thumb.is_none() && thumb.is_some() {
                    fallback_thumb = thumb.clone();
                }
                let Some(candidate) = Candidate::parse(&v["url"], Kind::Video) else {
                    continue;
                };
                let Some(stem) = candidate.path().strip_suffix(".mp4") else {
                    continue;
                };
                let (w, h) = (dimension(&v["width"]), dimension(&v["height"]));
                let h264 = !stem.contains("hevc") && !stem.contains("h265");
                let score = (
                    w * h,
                    integer(&v["bitrate"]),
                    tier(stem).unwrap_or(u16::MAX),
                    h264,
                );
                let url = candidate.into_url();
                variants.push((score, url, w, h, thumb));
            }
        }
    }
    let seconds = duration / 1000 + i64::from(duration % 1000 != 0);
    check_duration(seconds, max)?;
    variants.sort_by_key(|v| std::cmp::Reverse(v.0));
    let Some((_, _, width, height, thumb)) = variants.first() else {
        return Err(Error::upstream(
            "Pinterest video has no complete MP4 rendition",
        ));
    };
    let (width, height) = (*width, *height);
    let cover = distinct(
        thumb
            .clone()
            .or(fallback_thumb)
            .into_iter()
            .chain(image_url(poster)),
        2,
    );
    Ok(Item {
        kind: Kind::Video,
        duration: seconds,
        width,
        height,
        // A normal Pin can offer the original plus four or five smaller
        // MP4s. Keep the low tiers for byte limits. Transfers still respect
        // the caller's attempt and time budgets.
        urls: distinct(variants.into_iter().map(|(_, url, _, _, _)| url), 6),
        cover: (!cover.is_empty()).then_some(cover),
        extension: ".mp4",
    })
}

fn poster_url(images: &Value, prefer_originals: bool) -> &Value {
    let (first, second) = if prefer_originals {
        (&images["originals"]["url"], &images["orig"]["url"])
    } else {
        (&images["orig"]["url"], &images["originals"]["url"])
    };
    if first.is_string() { first } else { second }
}

fn pages(data: &Value, relay: &Value, max: i64, views: &mut Option<i64>) -> Result<Vec<Item>> {
    let pages = array(&data["story_pin_data"]["pages"]);
    let more = array(&relay["storyPinData"]["pages"]);
    let mut items = Vec::new();
    let slots = array(&data["carousel_data"]["carousel_slots"]);
    let relay_slots = array(&relay["carouselData"]["carouselSlots"]);
    if !slots.is_empty() || !relay_slots.is_empty() {
        for i in 0..slots.len().max(relay_slots.len()).min(MAX_POST_MEDIA) {
            let slot = slots.get(i).unwrap_or(&Value::Null);
            let extra = relay_slots.get(i).unwrap_or(&Value::Null);
            items.push(attachment(slot, extra, max, views)?);
        }
        return Ok(items);
    }
    // A story with no returned pages can still have a top-level cover.
    // Check the declared count before treating that cover as a standalone Pin.
    let len = pages.len().max(more.len());
    let declared = count(&data["story_pin_data"]["page_count"])
        .max(count(&relay["storyPinData"]["pageCount"]));
    if declared.is_some_and(|n| n != len as i64) {
        return Err(Error::upstream("Incomplete Pinterest story"));
    }
    if len > 0 {
        for i in 0..len {
            let page = pages.get(i).unwrap_or(&Value::Null);
            let other = more.get(i).unwrap_or(&Value::Null);
            let blocks = array(&page["blocks"]);
            let extra = array(&other["blocks"]);
            let before = items.len();
            for j in 0..blocks.len().max(extra.len()) {
                let b = blocks.get(j).unwrap_or(&Value::Null);
                let r = extra.get(j).unwrap_or(&Value::Null);
                if b["video"].is_object() || r["videoDataV2"].is_object() {
                    let poster = if len == 1 {
                        poster_url(&data["images"], false)
                    } else {
                        poster_url(&page["image"]["images"], true)
                    };
                    items.push(video(
                        &[&b["video"], &r["videoDataV2"]],
                        poster,
                        max,
                        views,
                    )?);
                } else if b["image"]["images"].is_object()
                    || r["__typename"] == "StoryPinImageBlock"
                {
                    let source = photo(&b["image"], r);
                    // One-block stories can carry a higher resolution rendering
                    // of that photo at page level. A page with several blocks
                    // may be a composite and must not replace individual items.
                    let selected = if blocks.len().max(extra.len()) == 1
                        && page["image"]["images"].is_object()
                    {
                        match (source, photo(&page["image"], other)) {
                            (Ok(a), Ok(b)) if b.width * b.height > a.width * a.height => b,
                            (Ok(a), _) | (_, Ok(a)) => a,
                            (Err(e), _) => return Err(e),
                        }
                    } else {
                        source?
                    };
                    items.push(selected);
                }
                if items.len() == MAX_POST_MEDIA {
                    return Ok(items);
                }
            }
            if before == items.len() {
                if page["video"].is_object() || other["video"].is_object() {
                    items.push(video(
                        &[&page["video"], &other["video"]],
                        poster_url(&page["image"]["images"], true),
                        max,
                        views,
                    )?);
                } else {
                    items.push(photo(&page["image"], other)?);
                }
                if items.len() == MAX_POST_MEDIA {
                    break;
                }
            }
        }
    } else {
        items.push(attachment(data, relay, max, views)?);
    }
    Ok(items)
}

fn attachment(data: &Value, relay: &Value, max: i64, views: &mut Option<i64>) -> Result<Item> {
    let videos = [
        &data["videos"],
        &data["video"],
        &relay["videos"],
        &relay["videoDataV2"],
    ];
    if videos.iter().any(|v| v.is_object()) || data["is_video"] == true || relay["isVideo"] == true
    {
        return video(&videos, poster_url(&data["images"], false), max, views);
    }
    photo(data, relay)
}

pub(crate) fn prepare(pin: &Pin, max: i64) -> Result<Prepared> {
    let Pin { data, relay } = pin;
    let mut views = count(&data["view_count"]).or_else(|| count(&relay["viewCount"]));
    let items = pages(data, relay, max, &mut views)?;
    let likes = count(&data["reaction_counts"]["1"])
        .or_else(|| {
            array(&relay["reactionCountsData"])
                .iter()
                .find(|r| r["reactionType"] == 1)
                .and_then(|r| count(&r["reactionCount"]))
        })
        .or_else(|| count(&data["like_count"]));
    let comments = [
        &data["aggregated_pin_data"]["comment_count"],
        &relay["aggregatedPinData"]["commentCount"],
        &data["comment_count"],
    ]
    .into_iter()
    .find_map(count);
    let creator = string([
        &data["native_creator"]["username"],
        &relay["nativeCreator"]["username"],
        &data["closeup_attribution"]["username"],
        &relay["closeupAttribution"]["username"],
        &data["pinner"]["username"],
        &relay["pinner"]["username"],
    ]);
    let caption = string([
        &data["description"],
        &relay["description"],
        &data["title"],
        &relay["title"],
        &data["grid_title"],
        &relay["gridTitle"],
    ]);
    let created_at = string([&data["created_at"], &relay["createdAt"]])
        .and_then(|s| DateTime::parse_from_rfc2822(&s).ok())
        .map(|t| t.with_timezone(&Utc));
    Ok(Prepared {
        items,
        creator,
        caption,
        created_at,
        likes,
        views,
        comments,
    })
}
