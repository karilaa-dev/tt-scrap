use chrono::DateTime;
use serde_json::Value;
use std::sync::Arc;
use url::Url;

use super::{array, first, integer, text};
use crate::{Error, Result, model::*, net};

fn positive(n: i64) -> Option<i64> {
    (n > 0).then_some(n)
}
fn counter(v: &Value) -> Option<i64> {
    (!v.is_null()).then(|| integer(v))
}
fn nonempty(s: String) -> Option<String> {
    (!s.is_empty()).then_some(s)
}
fn decimal(v: &Value) -> f64 {
    v.as_f64().unwrap_or_else(|| integer(v) as f64)
}
fn populated(v: &Value) -> bool {
    v.as_object().is_some_and(|o| !o.is_empty())
}
fn urls(value: &Value) -> Vec<String> {
    let v = if value.is_object() {
        &value["url_list"]
    } else {
        value
    };
    if let Some(s) = v.as_str() {
        return nonempty(s.to_owned()).into_iter().collect();
    }
    array(v)
        .iter()
        .filter_map(Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .collect()
}
fn first_urls<const N: usize>(values: [&Value; N]) -> Vec<String> {
    values
        .into_iter()
        .map(urls)
        .find(|v| !v.is_empty())
        .unwrap_or_default()
}

pub fn tiktok_detail<'a>(data: &'a Value, id: &str) -> Option<&'a Value> {
    std::iter::once(&data["aweme_detail"])
        .chain(array(&data["aweme_details"]))
        .chain([data])
        .find(|item| text(&item["aweme_id"]) == id)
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
        for (key, addr) in fields {
            if !(key == "play_addr" || key.starts_with("play_addr_"))
                || key == "play_addr_bytevc2"
                || (key == "play_addr" && integer(&parent["is_bytevc1"]) == 2)
                || addr["url_key"]
                    .as_str()
                    .is_some_and(|s| s.contains("_bytevc2_"))
            {
                continue;
            }
            let (width, height) = (integer(&addr["width"]), integer(&addr["height"]));
            let rate = positive(integer(&parent["bit_rate"]))
                .unwrap_or_else(|| integer(&addr["bit_rate"]));
            let fps = decimal(first([&parent["fps"], &addr["fps"]]));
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
    populated(value).then(|| {
        Arc::new(Music {
            title: text(&value["title"]),
            author: text(&value["author"]),
            duration_seconds: integer(&value["duration"]),
            audio: batch.optional(urls(&value["play_url"]), Kind::Audio, format!("{id}.mp3")),
            cover: batch.optional(
                first_urls([
                    &value["cover_large"],
                    &value["cover_medium"],
                    &value["cover_thumb"],
                ]),
                Kind::Cover,
                format!("{id}_music_cover.jpg"),
            ),
        })
    })
}

pub fn tiktok(batch: &Batch<'_>, id: &str, data: &Value, max_duration: i64) -> Result<Post> {
    let images = &data["image_post_info"];
    let (content_type, media, width, height, duration_seconds, cover) = if populated(images) {
        let slides = array(&images["images"])
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                let candidates = urls(first([
                    &item["display_image"],
                    &item["owner_watermark_image"],
                    &item["user_watermark_image"],
                ]));
                (!candidates.is_empty()).then(|| {
                    batch.register(candidates, Kind::Image, format!("{id}_{}.jpg", i + 1), i, 0)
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
        let asset = batch.register(best.urls, Kind::Video, format!("{id}.mp4"), 0, seconds);
        let cover = batch.optional(
            first_urls([&video["cover"], &video["origin_cover"]]),
            Kind::Cover,
            format!("{id}_cover.jpg"),
        );
        (
            "video",
            vec![asset],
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
        creator_username: nonempty(text(&data["author"]["unique_id"]).trim().to_owned()),
        likes: counter(&stats["digg_count"]),
        views: counter(&stats["play_count"]),
        music: tiktok_music(batch, id, &data["music"]),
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

fn instagram_url(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|s| Url::parse(s).is_ok_and(|url| net::https(&url)))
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
        std::iter::once(self.url)
            .chain(self.fallback.filter(|s| *s != self.url))
            .map(str::to_owned)
            .collect()
    }
}

fn rendition(values: &Value, video: bool) -> Option<Rendition<'_>> {
    let mut best = None;
    let mut rank = None;
    for v in array(values) {
        let width = integer(&v["width"]).max(0);
        let height = integer(&v["height"]).max(0);
        let score = (
            i128::from(width) * i128::from(height),
            if video { integer(&v["bandwidth"]) } else { 0 },
            if video { integer(&v["type"]) } else { 0 },
        );
        if rank.is_some_and(|r| r >= score) {
            continue;
        }
        let Some(url) = instagram_url(&v["url"]) else {
            continue;
        };
        best = Some((url, &v["fallback"], width, height));
        rank = Some(score);
    }
    best.map(|(url, fallback, width, height)| Rendition {
        url,
        fallback: instagram_url(fallback),
        width,
        height,
    })
}

struct Item<'a> {
    kind: Kind,
    duration: i64,
    main: Rendition<'a>,
    cover: Option<Rendition<'a>>,
}
fn prepare(media: &Value, max: i64) -> Result<Item<'_>> {
    let cover = rendition(&media["image_versions2"]["candidates"], false);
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
        main,
        duration,
        cover,
    })
}

fn creator(data: &Value) -> Option<String> {
    [data, &data["owner"], &data["author"], &data["user"]]
        .into_iter()
        .find_map(|item| {
            item["username"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
}

fn instagram_music(batch: &Batch<'_>, id: &str, clips: &Value) -> Option<Arc<Music>> {
    let mut music = &clips["music_info"]["music_asset_info"];
    let (title, author) = if !populated(music) {
        music = &clips["original_sound_info"];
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
            format!("{id}_music_cover.jpg"),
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

pub fn instagram(batch: &Batch<'_>, id: &str, data: &Value, max: i64) -> Result<Post> {
    let carousel = integer(&data["media_type"]) == 8 || !data["carousel_media"].is_null();
    let children = if carousel {
        array(&data["carousel_media"])
    } else {
        std::slice::from_ref(data)
    };
    if children.is_empty()
        || carousel
            && !data["carousel_media_count"].is_null()
            && integer(&data["carousel_media_count"]) != children.len() as i64
    {
        return Err(Error::upstream("Instagram carousel response is incomplete"));
    }
    // Validate the whole carousel before publishing even one asset.
    let items = children
        .iter()
        .map(|v| prepare(v, max))
        .collect::<Result<Vec<_>>>()?;
    let mut cover = None;
    let mut media = Vec::with_capacity(items.len());
    for (position, item) in items.into_iter().enumerate() {
        let stem = if carousel {
            format!("{id}_{}", position + 1)
        } else {
            id.to_owned()
        };
        let ext = if item.kind == Kind::Video {
            "mp4"
        } else {
            "jpg"
        };
        let width = positive(item.main.width);
        let height = positive(item.main.height);
        let asset = batch.register(
            item.main.urls(),
            item.kind,
            format!("{stem}.{ext}"),
            position,
            item.duration,
        );
        let thumbnail = item.cover.map(|r| {
            if position == 0 {
                cover =
                    Some(batch.register(r.urls(), Kind::Cover, format!("{id}_cover.jpg"), 0, 0));
            }
            batch.register(
                r.urls(),
                Kind::Thumbnail,
                format!("{stem}_thumbnail.jpg"),
                position,
                0,
            )
        });
        media.push(InstagramMedia {
            position,
            media_type: item.kind,
            quality: width.zip(height).map(|(w, h)| format!("{w}x{h}")),
            width,
            height,
            duration_seconds: positive(item.duration),
            asset,
            thumbnail,
        });
    }
    let (content_type, width, height, duration_seconds) = if carousel {
        ("carousel", None, None, None)
    } else {
        let m = &media[0];
        (m.media_type.name(), m.width, m.height, m.duration_seconds)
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
        likes: counter(&data["like_count"]),
        views: counter(first([
            &data["play_count"],
            &data["ig_play_count"],
            &data["view_count"],
        ])),
        music: instagram_music(batch, id, &data["clips_metadata"]),
        expires_at: batch.expires_at,
        expiry: batch.expiry,
        details: Details::Instagram {
            method: "app",
            comments: counter(&data["comment_count"]),
            caption: nonempty(text(first([&data["caption"]["text"], &data["caption"]]))),
            created_at: positive(integer(&data["taken_at"]))
                .filter(|t| *t <= 253402300799)
                .and_then(|ts| DateTime::from_timestamp(ts, 0)),
            third_party_download_eligible: data["is_third_party_downloads_eligible"].as_bool(),
            media,
        },
    })
}

pub fn legacy(batch: &Batch<'_>, id: &str, data: &Value) -> Result<Post> {
    let usable = array(&data["media"])
        .iter()
        .filter(|v| v["url"].as_str().is_some_and(|s| !s.is_empty()))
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
                (Kind::Video, "mp4")
            } else {
                (Kind::Image, "jpg")
            };
            let stem = if carousel {
                format!("{id}_{}", position + 1)
            } else {
                id.to_owned()
            };
            let asset = batch.register(
                vec![text(&item["url"])],
                kind,
                format!("{stem}.{ext}"),
                position,
                0,
            );
            let thumbnail = nonempty(text(&item["thumbnail"])).map(|url| {
                batch.register(
                    vec![url],
                    Kind::Thumbnail,
                    format!("{stem}_thumbnail.jpg"),
                    position,
                    0,
                )
            });
            InstagramMedia {
                position,
                media_type: kind,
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
