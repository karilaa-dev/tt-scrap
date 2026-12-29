use crate::{
    Error, Result,
    model::{Asset, Details, Kind, Post, Source},
    operation::Operation,
    platform::{Service, resolve::Platform},
    validation::{self, Delivery, Fields, Selector, TelegramRequest},
};
use serde_json::{Value, json};
use std::sync::Arc;

pub(super) struct Item {
    pub source: Arc<Source>,
    pub cover: Option<Arc<Asset>>,
    pub rendition_size: Option<(u32, u32)>,
    pub duration: Option<i64>,
}
pub(super) struct Plan {
    pub items: Vec<Item>,
    pub fields: Fields,
    pub mixed_media: bool,
    pub document: bool,
}

fn allowed(key: &str, kind: Kind, document: bool, album: bool, mixed_media: bool) -> bool {
    match key {
        "allow_paid_broadcast"
        | "business_connection_id"
        | "chat_id"
        | "direct_messages_topic_id"
        | "disable_notification"
        | "message_effect_id"
        | "message_thread_id"
        | "protect_content"
        | "reply_parameters" => true,
        "caption" | "caption_entities" | "parse_mode" => !album || mixed_media,
        "callback_query_id" | "receiver_user_id" | "reply_markup" | "suggested_post_parameters" => {
            !album
        }
        "disable_content_type_detection" => document && (!album || mixed_media),
        _ if document => !validation::known(key),
        "has_spoiler" | "show_caption_above_media" => {
            if album {
                mixed_media
            } else {
                matches!(kind, Kind::Video | Kind::Image)
            }
        }
        "start_timestamp" | "supports_streaming" => {
            if album {
                mixed_media
            } else {
                kind == Kind::Video
            }
        }
        "width" | "height" => !album && kind == Kind::Video,
        "performer" | "title" => !album && kind == Kind::Audio,
        "duration" => !album && matches!(kind, Kind::Video | Kind::Audio),
        _ => !validation::known(key),
    }
}

fn parameters(
    mut fields: Fields,
    kind: Kind,
    document: bool,
    album: bool,
    mixed_media: bool,
    defaults: Value,
) -> Result<Fields> {
    let invalid = fields
        .iter()
        .filter(|(key, v)| !v.is_null() && !allowed(key, kind, document, album, mixed_media))
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>();
    if !invalid.is_empty() {
        return Err(Error::new(
            "telegram_parameter_not_supported",
            format!(
                "Parameters are invalid for this delivery: {}",
                invalid.join(", ")
            ),
            422,
        ));
    }
    if let Value::Object(defaults) = defaults {
        for (k, v) in defaults {
            fields.entry(k).or_insert(v);
        }
    }
    fields.retain(|_, v| !v.is_null());
    Ok(fields)
}

impl Plan {
    pub async fn resolve(
        s: &Service,
        request: TelegramRequest,
        platform: Platform,
        op: &Operation,
    ) -> Result<Self> {
        let TelegramRequest {
            source,
            delivery,
            refresh,
            parameters: fields,
        } = request;
        let post = match &source {
            Selector::Url(raw) => Some(s.extract(platform, raw, refresh, op).await?.post),
            Selector::Extraction(id) => Some(s.get(id, platform)?),
            Selector::Video(_) => None,
        };
        if delivery == Delivery::Audio {
            let music = match post
                .as_ref()
                .and_then(|p| p.music.as_ref())
                .filter(|m| m.audio.is_some())
            {
                Some(m) => m.clone(),
                None => {
                    let id = match &source {
                        Selector::Video(id) => id,
                        _ => &post.as_ref().ok_or_else(Error::invalid)?.source_id,
                    };
                    s.music(id, refresh, op).await?.music.clone()
                }
            };
            let fields = parameters(
                fields,
                Kind::Audio,
                false,
                false,
                false,
                json!({
                    "duration":music.duration_seconds,"title":music.title,"performer":music.author
                }),
            )?;
            let asset = music.audio.as_ref().ok_or_else(Error::missing_asset)?;
            let source = s.assets.get_id(asset.asset_id)?;
            return Ok(Self {
                items: vec![Item {
                    source,
                    cover: music.cover.clone(),
                    rendition_size: None,
                    duration: None,
                }],
                fields,
                mixed_media: false,
                document: false,
            });
        }
        Self::from_post(
            s,
            post.as_deref().ok_or_else(Error::invalid)?,
            fields,
            delivery == Delivery::Document,
        )
    }

    pub(super) fn from_post(
        s: &Service,
        post: &Post,
        fields: Fields,
        document: bool,
    ) -> Result<Self> {
        let mixed_media = matches!(post.details, Details::Instagram { .. } | Details::X { .. });
        let item = |asset: &Asset, cover, rendition_size, duration| -> Result<Item> {
            Ok(Item {
                source: s.assets.get_id(asset.asset_id)?,
                cover,
                rendition_size,
                duration,
            })
        };
        let items = match &post.details {
            Details::TikTok { media } => media
                .iter()
                .map(|asset| item(asset, post.cover.clone(), None, post.duration_seconds))
                .collect::<Result<Vec<_>>>()?,
            Details::Instagram { media, .. } => media
                .iter()
                .map(|m| item(&m.asset, m.thumbnail.clone(), None, None))
                .collect::<Result<Vec<_>>>()?,
            Details::X { media, .. } => media
                .iter()
                .map(|m| {
                    let size = m
                        .width
                        .zip(m.height)
                        .and_then(|(w, h)| Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?)));
                    item(&m.asset, m.thumbnail.clone(), size, m.duration_seconds)
                })
                .collect::<Result<Vec<_>>>()?,
        };
        let Some(first) = items.first() else {
            return Err(Error::upstream("Post contained no media"));
        };
        let kind = first.source.asset.kind;
        let album = items.len() > 1;
        let mut defaults = json!({});
        if document && (!album || mixed_media) {
            defaults["disable_content_type_detection"] = Value::Bool(true);
        }
        if !document && !album && kind == Kind::Video {
            defaults["supports_streaming"] = Value::Bool(true);
            defaults["duration"] = json!(first.duration);
        }
        let fields = parameters(fields, kind, document, album, mixed_media, defaults)?;
        Ok(Self {
            items,
            fields,
            mixed_media,
            document,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn delivery_field_matrix_and_explicit_null_defaults() {
        assert!(allowed("caption", Kind::Video, false, true, true));
        assert!(!allowed("caption", Kind::Image, false, true, false));
        assert!(!allowed("height", Kind::Image, false, false, true));
        assert!(!allowed("title", Kind::Video, false, false, false));
        assert!(allowed("title", Kind::Audio, false, false, false));
        assert!(allowed("extension", Kind::Video, true, true, true));
        let fields = json!({"supports_streaming":null,"custom":[1,false]})
            .as_object()
            .unwrap()
            .clone();
        let result = parameters(
            fields,
            Kind::Video,
            false,
            false,
            false,
            json!({"supports_streaming":true,"duration":7}),
        )
        .unwrap();
        assert!(!result.contains_key("supports_streaming"));
        assert_eq!(result["custom"], json!([1, false]));
        assert_eq!(result["duration"], 7);
    }
}
