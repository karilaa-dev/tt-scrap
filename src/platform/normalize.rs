use chrono::DateTime;
use serde_json::{Map, Value};
use std::sync::Arc;
use url::Url;

pub(crate) mod pinterest;
mod x;
pub use x::x;
pub(crate) use x::x_tweet;

use super::{array, first, integer, text};
use crate::{
    Error, Result,
    model::*,
    net,
    tiktok::detail::{Aweme, LivePhoto, PlayAddr, RawMusic, RawVideo, UrlList},
};

#[inline]
fn positive(n: i64) -> Option<i64> {
    (n > 0).then_some(n)
}
#[inline]
fn counter(v: &Value) -> Option<i64> {
    (!v.is_null()).then(|| integer(v))
}
#[inline]
fn nonempty(s: String) -> Option<String> {
    (!s.is_empty()).then_some(s)
}
#[inline]
fn decimal(v: &Value) -> f64 {
    v.as_f64().unwrap_or_else(|| integer(v) as f64)
}
#[inline]
fn populated(v: &Value) -> bool {
    v.as_object().is_some_and(|o| !o.is_empty())
}
#[inline]
fn get<'a>(obj: &'a Map<String, Value>, key: &str) -> &'a Value {
    obj.get(key).unwrap_or(&Value::Null)
}

#[inline]
fn push_u64(out: &mut String, mut n: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.push_str(std::str::from_utf8(&buf[i..]).expect("ascii digits"));
}

#[inline]
fn suffix_name(stem: &str, suffix: &str) -> String {
    let mut s = String::with_capacity(stem.len() + suffix.len());
    s.push_str(stem);
    s.push_str(suffix);
    s
}

#[inline]
fn indexed_name(id: &str, index: usize, suffix: &str) -> String {
    let mut s = String::with_capacity(id.len() + suffix.len() + 8);
    s.push_str(id);
    s.push('_');
    push_u64(&mut s, index as u64);
    s.push_str(suffix);
    s
}

#[inline]
fn quality_string(w: i64, h: i64) -> String {
    let mut s = String::with_capacity(11);
    push_u64(&mut s, w as u64);
    s.push('x');
    push_u64(&mut s, h as u64);
    s
}

fn urls(value: &Value) -> Vec<String> {
    let v = match value {
        Value::Object(m) => get(m, "url_list"),
        other => other,
    };
    if let Some(s) = v.as_str() {
        return if s.is_empty() {
            Vec::new()
        } else {
            vec![s.to_owned()]
        };
    }
    let slice = array(v);
    if slice.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(slice.len());
    for item in slice {
        if let Some(s) = item.as_str()
            && !s.is_empty()
        {
            out.push(s.to_owned());
        }
    }
    out
}
fn first_urls<const N: usize>(values: [&Value; N]) -> Vec<String> {
    for v in values {
        let list = urls(v);
        if !list.is_empty() {
            return list;
        }
    }
    Vec::new()
}

pub fn tiktok_detail<'a>(data: &'a Value, id: &str) -> Option<&'a Value> {
    std::iter::once(&data["aweme_detail"])
        .chain(array(&data["aweme_details"]))
        .chain([data])
        .find(|item| {
            let v = &item["aweme_id"];
            match v {
                Value::String(s) => s == id,
                Value::Number(n) => n.as_str() == id,
                _ => false,
            }
        })
}

struct Video {
    width: i64,
    height: i64,
    urls: Vec<String>,
}

fn select_video(video: &Value) -> Option<Video> {
    let mut best = None;
    let mut rank = None;
    for parent in std::iter::once(video).chain(array(&video["bit_rate"])) {
        // serde_json's ordered map makes ties deterministic. The generic
        // address can be ByteVC2 even when a sibling is perfectly playable.
        let Some(fields) = parent.as_object() else {
            continue;
        };
        let mut parent_is_bytevc2 = None;
        let mut parent_rate = None;
        let mut parent_fps = None;
        for (key, addr) in fields {
            if !(key == "play_addr" || key.starts_with("play_addr_")) || key == "play_addr_bytevc2"
            {
                continue;
            }
            if key == "play_addr" {
                let is_bvc2 = *parent_is_bytevc2
                    .get_or_insert_with(|| integer(get(fields, "is_bytevc1")) == 2);
                if is_bvc2 {
                    continue;
                }
            }
            let Some(addr_obj) = addr.as_object() else {
                continue;
            };
            if get(addr_obj, "url_key")
                .as_str()
                .is_some_and(|s| s.contains("_bytevc2_"))
            {
                continue;
            }
            let width = integer(get(addr_obj, "width"));
            let height = integer(get(addr_obj, "height"));
            let p_rate =
                *parent_rate.get_or_insert_with(|| positive(integer(get(fields, "bit_rate"))));
            let rate = p_rate.unwrap_or_else(|| integer(get(addr_obj, "bit_rate")));
            let p_fps = *parent_fps.get_or_insert_with(|| get(fields, "fps"));
            let fps = decimal(first([p_fps, get(addr_obj, "fps")]));
            let next = (i128::from(width) * i128::from(height), fps, rate);
            if rank.is_some_and(|r| r >= next) {
                continue;
            }
            let urls = urls(addr);
            if urls.is_empty() {
                continue;
            }
            rank = Some(next);
            best = Some(Video {
                width,
                height,
                urls,
            });
        }
    }
    best
}

pub fn tiktok_music(batch: &Batch<'_>, id: &str, value: &Value) -> Option<Arc<Music>> {
    let obj = value.as_object().filter(|o| !o.is_empty())?;
    Some(Arc::new(Music {
        title: text(get(obj, "title")),
        author: text(get(obj, "author")),
        duration_seconds: integer(get(obj, "duration")),
        audio: batch.optional(
            urls(get(obj, "play_url")),
            Kind::Audio,
            suffix_name(id, ".mp3"),
        ),
        cover: batch.optional(
            first_urls([
                get(obj, "cover_large"),
                get(obj, "cover_medium"),
                get(obj, "cover_thumb"),
            ]),
            Kind::Cover,
            suffix_name(id, "_music_cover.jpg"),
        ),
    }))
}

fn slide(
    batch: &Batch<'_>,
    id: &str,
    i: usize,
    still: Vec<String>,
    clip: Option<LivePhoto>,
    max_duration: i64,
) -> TikTokMedia {
    let asset = batch.register(still, Kind::Image, indexed_name(id, i + 1, ".jpg"), i, 0);
    let live_photo = clip.and_then(|clip| {
        // Check milliseconds before rounding so 10.001 seconds never reaches Telegram.
        if !(1..=10_000).contains(&clip.duration)
            || (max_duration > 0 && clip.duration > max_duration.saturating_mul(1000))
        {
            return None;
        }
        let urls = if clip.play_addr_h264.0.is_empty() {
            clip.play_addr.0
        } else {
            clip.play_addr_h264.0
        };
        (!urls.is_empty()).then(|| {
            batch.register(
                urls,
                Kind::Video,
                indexed_name(id, i + 1, ".mp4"),
                i,
                (clip.duration + 999) / 1000,
            )
        })
    });
    TikTokMedia { asset, live_photo }
}

pub fn tiktok(batch: &Batch<'_>, id: &str, data: &Value, max_duration: i64) -> Result<Post> {
    let images = &data["image_post_info"];
    let (content_type, media, width, height, duration_seconds, cover) = if populated(images) {
        let slides = array(&images["images"])
            .iter()
            .take(MAX_POST_MEDIA)
            .enumerate()
            .filter_map(|(i, item)| {
                let candidates = urls(first([
                    &item["display_image"],
                    &item["owner_watermark_image"],
                    &item["user_watermark_image"],
                ]));
                (!candidates.is_empty()).then(|| {
                    slide(
                        batch,
                        id,
                        i,
                        candidates,
                        (item["live_photo_info"]["is_live_photo"] == true).then(|| {
                            let clip = &item["live_photo_info"]["live_photo"];
                            LivePhoto {
                                duration: clip["duration"].as_i64().unwrap_or_default(),
                                play_addr_h264: UrlList(urls(&clip["play_addr_h264"])),
                                play_addr: UrlList(urls(&clip["play_addr"])),
                            }
                        }),
                        max_duration,
                    )
                })
            })
            .collect::<Vec<_>>();
        if slides.is_empty() {
            return Err(Error::upstream("TikTok slideshow has no image assets"));
        }
        ("slideshow", slides, None, None, None, None)
    } else {
        let video = &data["video"];
        let seconds = integer(&video["duration"]) / 1000;
        if max_duration > 0 && seconds > max_duration {
            return Err(Error::new(
                "content_too_long",
                "TikTok video exceeds MAX_VIDEO_DURATION",
                413,
            ));
        }
        let best = select_video(video)
            .ok_or_else(|| Error::upstream("TikTok response has no video asset"))?;
        let asset = batch.register(best.urls, Kind::Video, suffix_name(id, ".mp4"), 0, seconds);
        let cover = batch.optional(
            first_urls([&video["cover"], &video["origin_cover"]]),
            Kind::Cover,
            suffix_name(id, "_cover.jpg"),
        );
        (
            "video",
            vec![TikTokMedia {
                asset,
                live_photo: None,
            }],
            positive(best.width),
            positive(best.height),
            positive(seconds),
            cover,
        )
    };
    let stats = &data["statistics"];
    Ok(Post {
        extraction_id: batch.id,
        source_id: id.into(),
        content_type,
        cover,
        width,
        height,
        duration_seconds,
        creator_username: data["author"]["unique_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| nonempty(text(&data["author"]["unique_id"]).trim().to_owned())),
        likes: counter(&stats["digg_count"]),
        views: counter(&stats["play_count"]),
        music: tiktok_music(batch, id, &data["music"]),
        expires_at: batch.expires_at,
        expiry: batch.expiry,
        details: Details::TikTok { media },
    })
}

fn select_video_parsed(video: &mut RawVideo) -> Option<Video> {
    let mut best: Option<Video> = None;
    let mut rank: Option<(i128, f64, i64)> = None;
    let mut inspect = |is_bytevc1: i64,
                       parent_bit_rate: i64,
                       parent_fps: Option<f64>,
                       addrs: &mut [(String, Option<PlayAddr>)]| {
        let parent_is_bytevc2 = is_bytevc1 == 2;
        let p_rate = positive(parent_bit_rate);
        for (key, addr) in addrs.iter_mut() {
            if key == "play_addr" && parent_is_bytevc2 {
                continue;
            }
            let Some(addr) = addr.as_mut() else {
                continue;
            };
            if addr
                .url_key
                .as_deref()
                .is_some_and(|s| s.contains("_bytevc2_"))
            {
                continue;
            }
            let width = addr.width;
            let height = addr.height;
            let rate = p_rate.unwrap_or(addr.bit_rate);
            let fps = parent_fps.or(addr.fps).unwrap_or(0.0);
            let next = (i128::from(width) * i128::from(height), fps, rate);
            if rank.is_some_and(|r| r >= next) {
                continue;
            }
            if addr.url_list.is_empty() {
                continue;
            }
            rank = Some(next);
            best = Some(Video {
                width,
                height,
                urls: std::mem::take(&mut addr.url_list),
            });
        }
    };
    inspect(
        video.is_bytevc1,
        video.bit_rate_val,
        video.fps,
        &mut video.play_addrs,
    );
    for entry in &mut video.bit_rate {
        inspect(
            entry.is_bytevc1,
            entry.bit_rate,
            entry.fps,
            &mut entry.play_addrs,
        );
    }
    best
}

pub fn tiktok_music_parsed(
    batch: &Batch<'_>,
    id: &str,
    music: Option<RawMusic>,
) -> Option<Arc<Music>> {
    let m = music?;
    let cover = if !m.cover_large.is_empty() {
        m.cover_large
    } else if !m.cover_medium.is_empty() {
        m.cover_medium
    } else {
        m.cover_thumb
    };
    Some(Arc::new(Music {
        title: m.title,
        author: m.author,
        duration_seconds: m.duration,
        audio: batch.optional(m.play_url, Kind::Audio, suffix_name(id, ".mp3")),
        cover: batch.optional(cover, Kind::Cover, suffix_name(id, "_music_cover.jpg")),
    }))
}

pub fn tiktok_aweme(
    batch: &Batch<'_>,
    id: &str,
    mut data: Aweme,
    max_duration: i64,
) -> Result<Post> {
    let (content_type, media, width, height, duration_seconds, cover) =
        if let Some(images) = data.image_post_info {
            let slides = images
                .images
                .into_iter()
                .enumerate()
                .filter_map(|(i, item)| {
                    let candidates = item
                        .display_image
                        .or(item.owner_watermark_image)
                        .or(item.user_watermark_image)
                        .unwrap_or_default();
                    (!candidates.is_empty()).then(|| {
                        slide(
                            batch,
                            id,
                            i,
                            candidates,
                            item.live_photo_info
                                .filter(|info| info.is_live_photo)
                                .map(|info| info.live_photo),
                            max_duration,
                        )
                    })
                })
                .collect::<Vec<_>>();
            if slides.is_empty() {
                return Err(Error::upstream("TikTok slideshow has no image assets"));
            }
            ("slideshow", slides, None, None, None, None)
        } else {
            let seconds = data.video.duration / 1000;
            if max_duration > 0 && seconds > max_duration {
                return Err(Error::new(
                    "content_too_long",
                    "TikTok video exceeds MAX_VIDEO_DURATION",
                    413,
                ));
            }
            let best = select_video_parsed(&mut data.video)
                .ok_or_else(|| Error::upstream("TikTok response has no video asset"))?;
            let asset = batch.register(best.urls, Kind::Video, suffix_name(id, ".mp4"), 0, seconds);
            let cover_urls = if !data.video.cover.is_empty() {
                data.video.cover
            } else {
                data.video.origin_cover
            };
            let cover = batch.optional(cover_urls, Kind::Cover, suffix_name(id, "_cover.jpg"));
            (
                "video",
                vec![TikTokMedia {
                    asset,
                    live_photo: None,
                }],
                positive(best.width),
                positive(best.height),
                positive(seconds),
                cover,
            )
        };
    let creator_username = {
        let trimmed = data.author_unique_id.trim();
        if trimmed.is_empty() {
            None
        } else if trimmed.len() == data.author_unique_id.len() {
            Some(data.author_unique_id)
        } else {
            Some(trimmed.to_owned())
        }
    };
    Ok(Post {
        extraction_id: batch.id,
        source_id: id.into(),
        content_type,
        cover,
        width,
        height,
        duration_seconds,
        creator_username,
        likes: data.statistics.digg_count,
        views: data.statistics.play_count,
        music: tiktok_music_parsed(batch, id, data.music),
        expires_at: batch.expires_at,
        expiry: batch.expiry,
        details: Details::TikTok { media },
    })
}

pub fn instagram_id(code: &str) -> Result<String> {
    // A shortcode contains up to 20 base64 digits (120 bits). Never round
    // through f64 or use the approximate pk field from a response.
    let invalid = || Error::link("Invalid Instagram shortcode");
    if code.len() > 20 {
        return Err(invalid());
    }
    let mut id = 0u128;
    for b in code.bytes() {
        let digit = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return Err(invalid()),
        };
        id = (id << 6) | u128::from(digit);
    }
    if id == 0 {
        return Err(invalid());
    }
    Ok(id.to_string())
}

pub fn instagram_detail<'a>(data: &'a Value, id: &str, code: &str) -> Result<&'a Value> {
    let clips = array(&data["clips_items"]).iter().map(|clip| {
        if populated(&clip["media"]) {
            &clip["media"]
        } else {
            clip
        }
    });
    array(&data["items"])
        .iter()
        .chain(clips)
        .filter(|v| {
            first([&v["id"], &v["strong_id__"]])
                .as_str()
                .is_some_and(|s| s.split('_').next() == Some(id))
                && v["code"].as_str().is_none_or(|s| s.is_empty() || s == code)
        })
        .max_by_key(|v| !array(&v["video_versions"]).is_empty())
        .ok_or_else(|| Error::upstream("Instagram app did not return the requested post"))
}

/// Zero-allocation fast path for canonical lowercase ASCII HTTPS URLs without
/// userinfo, ports, percent-escapes, or IDNA punycode; delegates every other
/// string to `url::Url::parse` so edge-case validation remains identical.
#[inline]
fn is_fast_https(s: &str) -> bool {
    let Some(rest) = s.as_bytes().strip_prefix(b"https://") else {
        return false;
    };
    let mut host_end = rest.len();
    let mut label_has_alpha = false;
    let mut label_len = 0usize;
    let mut prev = b'.';
    for (i, &b) in rest.iter().enumerate() {
        if matches!(b, b'/' | b'?' | b'#') {
            host_end = i;
            break;
        }
        if b == b'.' {
            if prev == b'.' || prev == b'-' || label_len == 0 || label_len > 63 {
                return false;
            }
            label_len = 0;
            label_has_alpha = false;
            prev = b'.';
            continue;
        }
        if b.is_ascii_lowercase() {
            label_has_alpha = true;
            if label_len == 0 && rest[i..].starts_with(b"xn--") {
                return false;
            }
            label_len += 1;
            prev = b;
        } else if b.is_ascii_digit() || (b == b'-' && label_len > 0) {
            label_len += 1;
            prev = b;
        } else {
            return false;
        }
    }
    if host_end == 0
        || host_end > 253
        || !label_has_alpha
        || label_len == 0
        || label_len > 63
        || prev == b'-'
    {
        return false;
    }
    rest[host_end..].iter().all(|&b| {
        (0x21..=0x7e).contains(&b)
            && !matches!(b, b'\\' | b'<' | b'>' | b'"' | b'`' | b'{' | b'}' | b'^')
    })
}

#[inline]
fn instagram_url(value: &Value) -> Option<&str> {
    let s = value.as_str()?;
    if is_fast_https(s) || Url::parse(s).is_ok_and(|url| net::https(&url)) {
        Some(s)
    } else {
        None
    }
}

#[derive(Clone, Copy)]
struct Rendition<'a> {
    url: &'a str,
    fallback: Option<&'a str>,
    width: i64,
    height: i64,
}

impl Rendition<'_> {
    fn urls(self) -> Vec<String> {
        if let Some(fb) = self.fallback.filter(|s| *s != self.url) {
            vec![self.url.to_owned(), fb.to_owned()]
        } else {
            vec![self.url.to_owned()]
        }
    }
}

fn rendition(values: &Value, video: bool) -> Option<Rendition<'_>> {
    let mut best: Option<(&str, Option<&Value>, i64, i64)> = None;
    let mut rank: Option<(i128, i64, i64)> = None;
    for v in array(values) {
        let Some(obj) = v.as_object() else {
            continue;
        };
        let mut width = 0i64;
        let mut height = 0i64;
        let mut bandwidth = 0i64;
        let mut kind_type = 0i64;
        let mut raw_url: Option<&Value> = None;
        let mut raw_fallback: Option<&Value> = None;
        if obj.len() <= 8 {
            for (k, val) in obj {
                match k.as_str() {
                    "width" => width = integer(val).max(0),
                    "height" => height = integer(val).max(0),
                    "url" => raw_url = Some(val),
                    "fallback" => raw_fallback = Some(val),
                    "bandwidth" if video => bandwidth = integer(val),
                    "type" if video => kind_type = integer(val),
                    _ => {}
                }
            }
        } else {
            width = integer(get(obj, "width")).max(0);
            height = integer(get(obj, "height")).max(0);
            if video {
                bandwidth = integer(get(obj, "bandwidth"));
                kind_type = integer(get(obj, "type"));
            }
            raw_url = obj.get("url");
            raw_fallback = obj.get("fallback");
        }
        let score = (i128::from(width) * i128::from(height), bandwidth, kind_type);
        if rank.is_some_and(|r| r >= score) {
            continue;
        }
        let Some(url) = raw_url.and_then(instagram_url) else {
            continue;
        };
        best = Some((url, raw_fallback, width, height));
        rank = Some(score);
    }
    best.map(|(url, fallback, width, height)| Rendition {
        url,
        fallback: fallback.and_then(instagram_url),
        width,
        height,
    })
}

// Validate every carousel entry before registering any public asset.
struct Item {
    kind: Kind,
    duration: i64,
    width: i64,
    height: i64,
    urls: Vec<String>,
    cover: Option<Vec<String>>,
    extension: &'static str,
}
fn prepare(media: &Value, max: i64) -> Result<Item> {
    let cover = media
        .as_object()
        .and_then(|m| m.get("image_versions2"))
        .and_then(Value::as_object)
        .and_then(|v| v.get("candidates"))
        .and_then(|c| rendition(c, false));
    let (kind, mut main, duration) = match integer(&media["media_type"]) {
        1 => (
            Kind::Image,
            cover.ok_or_else(|| Error::upstream("Instagram photo has no image candidates"))?,
            0,
        ),
        2 => {
            let video = rendition(&media["video_versions"], true).ok_or_else(|| {
                Error::upstream("Instagram video has no progressive MP4 rendition")
            })?;
            let seconds = decimal(&media["video_duration"]);
            if max > 0 && seconds > max as f64 {
                return Err(Error::new(
                    "content_too_long",
                    "Instagram video exceeds MAX_VIDEO_DURATION",
                    413,
                ));
            }
            let duration = if seconds > 0.0 && seconds < i32::MAX as f64 {
                seconds.ceil() as i64
            } else {
                0
            };
            (Kind::Video, video, duration)
        }
        _ => {
            return Err(Error::upstream(
                "Instagram response contains an unsupported media type",
            ));
        }
    };
    if main.width == 0 {
        main.width = integer(&media["original_width"]).max(0);
    }
    if main.height == 0 {
        main.height = integer(&media["original_height"]).max(0);
    }
    Ok(Item {
        kind,
        width: main.width,
        height: main.height,
        urls: main.urls(),
        duration,
        cover: cover.map(Rendition::urls),
        extension: if kind == Kind::Video { ".mp4" } else { ".jpg" },
    })
}

fn creator(data: &Value) -> Option<String> {
    let obj = data.as_object()?;
    for item in [
        Some(obj),
        obj.get("owner").and_then(Value::as_object),
        obj.get("author").and_then(Value::as_object),
        obj.get("user").and_then(Value::as_object),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(s) = item
            .get("username")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_owned());
        }
    }
    None
}

fn instagram_music(batch: &Batch<'_>, id: &str, clips: &Value) -> Option<Arc<Music>> {
    let clips_obj = clips.as_object()?;
    let mut music = clips_obj
        .get("music_info")
        .and_then(Value::as_object)
        .and_then(|m| m.get("music_asset_info"))
        .unwrap_or(&Value::Null);
    let (title, author) = if !populated(music) {
        music = clips_obj.get("original_sound_info").unwrap_or(&Value::Null);
        if !populated(music) {
            return None;
        }
        (
            text(&music["original_audio_title"]),
            text(&music["ig_artist"]["username"]),
        )
    } else {
        (text(&music["title"]), text(&music["display_artist"]))
    };
    let cover = instagram_url(first([
        &music["cover_artwork_uri"],
        &music["cover_artwork_thumbnail_uri"],
    ]))
    .map(|url| {
        batch.register(
            vec![url.into()],
            Kind::Cover,
            suffix_name(id, "_music_cover.jpg"),
            0,
            0,
        )
    });
    Some(Arc::new(Music {
        title,
        author,
        duration_seconds: (integer(&music["duration_in_ms"]) / 1000).max(0),
        cover,
        audio: None,
    }))
}

fn register_item(
    batch: &Batch<'_>,
    id: &str,
    carousel: bool,
    position: usize,
    item: Item,
    cover: &mut Option<Arc<Asset>>,
) -> MediaItem {
    let ext = item.extension;
    let width = positive(item.width);
    let height = positive(item.height);
    let filename = if carousel {
        indexed_name(id, position + 1, ext)
    } else {
        suffix_name(id, ext)
    };
    let asset = batch.register(item.urls, item.kind, filename, position, item.duration);
    let thumbnail = item.cover.map(|urls| {
        if position == 0 {
            *cover = Some(batch.register(
                urls.clone(),
                Kind::Cover,
                suffix_name(id, "_cover.jpg"),
                0,
                0,
            ));
        }
        let thumb_name = if carousel {
            indexed_name(id, position + 1, "_thumbnail.jpg")
        } else {
            suffix_name(id, "_thumbnail.jpg")
        };
        batch.register(urls, Kind::Thumbnail, thumb_name, position, 0)
    });
    MediaItem {
        position,
        media_type: item.kind,
        is_animated_gif: false,
        quality: width.zip(height).map(|(w, h)| quality_string(w, h)),
        width,
        height,
        duration_seconds: positive(item.duration),
        asset,
        thumbnail,
    }
}

pub fn instagram(batch: &Batch<'_>, id: &str, data: &Value, max: i64) -> Result<Post> {
    let obj = data.as_object();
    let get_field = |k: &str| obj.and_then(|m| m.get(k)).unwrap_or(&Value::Null);
    let carousel_val = get_field("carousel_media");
    let carousel = integer(get_field("media_type")) == 8 || !carousel_val.is_null();
    let mut cover = None;
    let media = if carousel {
        let children = array(carousel_val);
        let count_val = get_field("carousel_media_count");
        if children.is_empty()
            || !count_val.is_null() && integer(count_val) != children.len() as i64
        {
            return Err(Error::upstream("Instagram carousel response is incomplete"));
        }
        // Check the upstream count before selecting the items we will deliver.
        let children = &children[..children.len().min(MAX_POST_MEDIA)];
        let mut items = Vec::with_capacity(children.len());
        for v in children {
            items.push(prepare(v, max)?);
        }
        let mut media = Vec::with_capacity(items.len());
        for (position, item) in items.into_iter().enumerate() {
            media.push(register_item(batch, id, true, position, item, &mut cover));
        }
        media
    } else {
        let item = prepare(data, max)?;
        vec![register_item(batch, id, false, 0, item, &mut cover)]
    };
    let (content_type, width, height, duration_seconds) = if carousel {
        ("carousel", None, None, None)
    } else {
        let m = &media[0];
        (m.media_type.name(), m.width, m.height, m.duration_seconds)
    };
    let caption_val = get_field("caption");
    let caption = match caption_val {
        Value::Object(m) => {
            let t = get(m, "text");
            if !t.is_null() && t.as_str() != Some("") {
                nonempty(text(t))
            } else {
                None
            }
        }
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    Ok(Post {
        extraction_id: batch.id,
        source_id: id.into(),
        creator_username: creator(data),
        content_type,
        cover,
        width,
        height,
        duration_seconds,
        likes: counter(get_field("like_count")),
        views: counter(first([
            get_field("play_count"),
            get_field("ig_play_count"),
            get_field("view_count"),
        ])),
        music: instagram_music(batch, id, get_field("clips_metadata")),
        expires_at: batch.expires_at,
        expiry: batch.expiry,
        details: Details::Instagram {
            method: "app",
            comments: counter(get_field("comment_count")),
            caption,
            created_at: positive(integer(get_field("taken_at")))
                .filter(|t| *t <= 253402300799)
                .and_then(|ts| DateTime::from_timestamp(ts, 0)),
            third_party_download_eligible: get_field("is_third_party_downloads_eligible").as_bool(),
            media,
        },
    })
}

pub fn legacy(batch: &Batch<'_>, id: &str, data: &Value) -> Result<Post> {
    let usable = array(&data["media"])
        .iter()
        .filter(|v| v["url"].as_str().is_some_and(|s| !s.is_empty()))
        .take(MAX_POST_MEDIA)
        .collect::<Vec<_>>();
    if usable.is_empty() {
        return Err(Error::new(
            "content_deleted",
            "Instagram response contained no usable media",
            404,
        ));
    }
    let carousel = usable.len() > 1;
    let media = usable
        .into_iter()
        .enumerate()
        .map(|(position, item)| {
            let (kind, ext) = if item["type"] == "video" {
                (Kind::Video, ".mp4")
            } else {
                (Kind::Image, ".jpg")
            };
            let asset_name = if carousel {
                indexed_name(id, position + 1, ext)
            } else {
                suffix_name(id, ext)
            };
            let asset = batch.register(vec![text(&item["url"])], kind, asset_name, position, 0);
            let thumbnail = nonempty(text(&item["thumbnail"])).map(|url| {
                let thumb_name = if carousel {
                    indexed_name(id, position + 1, "_thumbnail.jpg")
                } else {
                    suffix_name(id, "_thumbnail.jpg")
                };
                batch.register(vec![url], Kind::Thumbnail, thumb_name, position, 0)
            });
            InstagramMedia {
                position,
                media_type: kind,
                is_animated_gif: false,
                quality: nonempty(text(&item["quality"])),
                width: None,
                height: None,
                duration_seconds: None,
                asset,
                thumbnail,
            }
        })
        .collect::<Vec<_>>();
    Ok(Post {
        extraction_id: batch.id,
        source_id: id.into(),
        creator_username: creator(data),
        content_type: if carousel {
            "carousel"
        } else {
            media[0].media_type.name()
        },
        cover: None,
        width: None,
        height: None,
        duration_seconds: None,
        likes: None,
        views: None,
        music: None,
        expires_at: batch.expires_at,
        expiry: batch.expiry,
        details: Details::Instagram {
            method: "legacy",
            comments: None,
            caption: None,
            created_at: None,
            third_party_download_eligible: None,
            media,
        },
    })
}

#[cfg(test)]
mod tests;
