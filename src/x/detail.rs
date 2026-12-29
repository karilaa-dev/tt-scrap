//! Deserialize X's guest and post responses directly from the body. Serde
//! skips arbitrary fields (including quoted posts, users' bios and palettes).
//! Only the requested post and its optional visibility wrapper are decoded.
use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, MapAccess, SeqAccess, Visitor},
};
use std::fmt;

const MAX_ATTACHMENTS: usize = 16;
const MAX_VIDEO_VARIANTS: usize = 64;

fn nullable<'de, D, T>(de: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(de)?.unwrap_or_default())
}

// Counts are sent as both JSON integers and decimal strings. Invalid values
// are unknown, which is distinct from displaying a zero.
fn count<'de, D: Deserializer<'de>>(de: D) -> Result<Option<i64>, D::Error> {
    struct Count;
    impl<'de> Visitor<'de> for Count {
        type Value = Option<i64>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a non-negative integer or decimal string")
        }
        fn visit_str<E>(self, s: &str) -> Result<Self::Value, E> {
            Ok(s.parse::<i64>().ok().filter(|&n| n >= 0))
        }
        fn visit_i64<E>(self, n: i64) -> Result<Self::Value, E> {
            Ok((n >= 0).then_some(n))
        }
        fn visit_u64<E>(self, n: u64) -> Result<Self::Value, E> {
            Ok(i64::try_from(n).ok())
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            // Includes out-of-range numbers in serde_json arbitrary precision mode.
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }
    de.deserialize_any(Count)
}

// Both APIs use the first error code. An error without a code must still
// take precedence over a partial response.
fn first_error<'de, D: Deserializer<'de>>(de: D) -> Result<Option<Option<i64>>, D::Error> {
    #[derive(Deserialize)]
    struct ApiError {
        code: Option<i64>,
    }
    struct Errors;
    impl<'de> Visitor<'de> for Errors {
        type Value = Option<Option<i64>>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("an array of X errors")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let first = seq.next_element::<ApiError>()?.map(|err| err.code);
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(first)
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
    }
    de.deserialize_any(Errors)
}

#[derive(Deserialize)]
pub(crate) struct ActivatePayload {
    #[serde(default, rename = "errors", deserialize_with = "first_error")]
    pub first_error: Option<Option<i64>>,
    pub guest_token: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct PostEnvelope {
    #[serde(default, rename = "errors", deserialize_with = "first_error")]
    pub first_error: Option<Option<i64>>,
    #[serde(default, rename = "data", deserialize_with = "post_data")]
    pub tweet_result: TweetResultField,
}

#[derive(Default)]
pub(crate) enum TweetResultField {
    #[default]
    Invalid,
    Unavailable,
    Present(Box<TweetResult>),
}

fn post_data<'de, D: Deserializer<'de>>(de: D) -> Result<TweetResultField, D::Error> {
    #[derive(Default, Deserialize)]
    struct Data {
        #[serde(default, rename = "tweetResult")]
        tweet_result: TweetResultField,
    }
    Ok(nullable::<_, Data>(de)?.tweet_result)
}

// An absent tweetResult indicates protocol drift. X returns null, an empty
// object or a null result for posts that no longer exist.
impl<'de> Deserialize<'de> for TweetResultField {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier)]
        enum Key {
            #[serde(rename = "result")]
            Result,
            #[serde(other)]
            Other,
        }
        struct Container;
        impl<'de> Visitor<'de> for Container {
            type Value = TweetResultField;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an X tweetResult")
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(TweetResultField::Unavailable)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut empty = true;
                let mut result = None;
                while let Some(key) = map.next_key()? {
                    empty = false;
                    match key {
                        Key::Result => result = Some(map.next_value::<Option<Box<TweetResult>>>()?),
                        Key::Other => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(match result {
                    Some(Some(tweet)) => TweetResultField::Present(tweet),
                    None if !empty => TweetResultField::Invalid,
                    _ => TweetResultField::Unavailable,
                })
            }
        }
        de.deserialize_any(Container)
    }
}

#[derive(Default, Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TweetType {
    #[default]
    #[serde(skip)]
    None,
    Tweet,
    #[serde(rename = "TweetWithVisibilityResults")]
    VisibilityResults,
    #[serde(rename = "TweetUnavailable")]
    Unavailable,
    #[serde(rename = "TweetTombstone")]
    Tombstone,
    #[serde(other)]
    Other,
}

#[derive(Default, Debug, Deserialize, Clone, Copy)]
pub(crate) enum UnavailableReason {
    Protected,
    #[serde(
        rename = "LoggedOut",
        alias = "NsfwLoggedOut",
        alias = "NsfwViewerHasNoStatedAge"
    )]
    Restricted,
    #[default]
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize, Clone, Copy)]
enum ViewState {
    EnabledWithCount,
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize, Clone, Copy)]
pub(crate) struct ViewCount {
    state: Option<ViewState>,
    #[serde(default, deserialize_with = "count")]
    count: Option<i64>,
}

impl ViewCount {
    pub fn visible(self) -> Option<i64> {
        match self.state {
            Some(ViewState::Other) => None,
            _ => self.count,
        }
    }
}

#[derive(Default, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MediaType {
    Photo,
    Video,
    AnimatedGif,
    #[default]
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
enum Format {
    #[serde(rename = "video/mp4")]
    Mp4,
    #[serde(other)]
    Other,
}

#[derive(Debug)]
pub(crate) struct VideoVariant {
    pub bitrate: i64,
    pub url: String,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct VideoInfo {
    #[serde(default, deserialize_with = "count")]
    pub duration_millis: Option<i64>,
    #[serde(default, rename = "variants", deserialize_with = "variants")]
    pub mp4_variants: Vec<VideoVariant>,
}

fn variants<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<VideoVariant>, D::Error> {
    #[derive(Deserialize)]
    struct Variant {
        content_type: Option<Format>,
        #[serde(default, deserialize_with = "count")]
        bitrate: Option<i64>,
        url: Option<String>,
    }
    struct Variants;
    impl<'de> Visitor<'de> for Variants {
        type Value = Vec<VideoVariant>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a list of X video variants")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut list = Vec::new();
            while let Some(v) = seq.next_element::<Option<Variant>>()? {
                if let Some(Variant {
                    content_type: Some(Format::Mp4),
                    url: Some(url),
                    bitrate,
                }) = v
                {
                    list.push(VideoVariant {
                        url,
                        bitrate: bitrate.unwrap_or(0),
                    });
                    if list.len() == MAX_VIDEO_VARIANTS {
                        while seq.next_element::<IgnoredAny>()?.is_some() {}
                        break;
                    }
                }
            }
            Ok(list)
        }
    }
    de.deserialize_seq(Variants)
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct Size {
    #[serde(default, deserialize_with = "count")]
    pub width: Option<i64>,
    #[serde(default, deserialize_with = "count")]
    pub height: Option<i64>,
}

#[derive(Debug, Deserialize)]
enum AvailabilityStatus {
    Unavailable,
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct Availability {
    status: Option<AvailabilityStatus>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct XMedia {
    #[serde(default, rename = "type", deserialize_with = "nullable")]
    pub kind: MediaType,
    ext_media_availability: Option<Availability>,
    pub url: Option<String>,
    pub media_url_https: Option<String>,
    #[serde(default, deserialize_with = "nullable")]
    pub original_info: Size,
    #[serde(default, deserialize_with = "nullable")]
    pub video_info: VideoInfo,
}

impl XMedia {
    pub fn unavailable(&self) -> bool {
        matches!(
            self.ext_media_availability,
            Some(Availability {
                status: Some(AvailabilityStatus::Unavailable)
            })
        )
    }
}

// Only an absent extended media list permits the legacy entities fallback.
// Never silently truncate an album or publish just its preview.
#[derive(Default, Debug)]
pub(crate) enum MediaList {
    #[default]
    Absent,
    Invalid,
    TooMany,
    Items(Vec<XMedia>),
}

impl<'de> Deserialize<'de> for MediaList {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct Media;
        impl<'de> Visitor<'de> for Media {
            type Value = MediaList;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a list of X attachments")
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(MediaList::Invalid)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while items.len() < MAX_ATTACHMENTS {
                    match seq.next_element()? {
                        Some(item) => items.push(item),
                        None => return Ok(MediaList::Items(items)),
                    }
                }
                if seq.next_element::<IgnoredAny>()?.is_some() {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    return Ok(MediaList::TooMany);
                }
                Ok(MediaList::Items(items))
            }
        }
        de.deserialize_any(Media)
    }
}

#[derive(Default, Debug, Deserialize)]
pub(crate) struct Entities {
    #[serde(default)]
    pub media: MediaList,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TweetLegacy {
    pub id_str: Option<String>,
    pub created_at: Option<String>,
    #[serde(default, deserialize_with = "count")]
    pub favorite_count: Option<i64>,
    #[serde(default, deserialize_with = "count")]
    pub reply_count: Option<i64>,
    pub full_text: Option<String>,
    #[serde(default, deserialize_with = "nullable")]
    pub extended_entities: Entities,
    #[serde(default, deserialize_with = "nullable")]
    pub entities: Entities,
}

#[derive(Debug, Deserialize)]
struct ResultObject<T> {
    result: Option<T>,
}
#[derive(Debug, Deserialize)]
struct ScreenName {
    screen_name: Option<String>,
}
#[derive(Debug, Deserialize)]
struct User {
    core: Option<ScreenName>,
    legacy: Option<ScreenName>,
}
#[derive(Debug, Deserialize)]
struct Core {
    user_results: Option<ResultObject<User>>,
}
#[derive(Debug, Deserialize)]
struct NoteText {
    text: Option<String>,
}
#[derive(Debug, Deserialize)]
struct Note {
    note_tweet_results: Option<ResultObject<NoteText>>,
}

pub(crate) type TweetResult = Tweet<Tweet<IgnoredAny>>;

#[derive(Debug, Deserialize)]
pub(crate) struct Tweet<Nested> {
    #[serde(default, rename = "__typename", deserialize_with = "nullable")]
    pub typename: TweetType,
    #[serde(default, deserialize_with = "nullable")]
    pub reason: UnavailableReason,
    pub rest_id: Option<String>,
    pub tweet: Option<Box<Nested>>,
    pub views: Option<ViewCount>,
    pub view_count_info: Option<ViewCount>,
    core: Option<Core>,
    note_tweet: Option<Note>,
    pub legacy: Option<TweetLegacy>,
}

impl<T> Tweet<T> {
    pub fn handles(&self) -> impl Iterator<Item = &str> {
        let user = self
            .core
            .as_ref()
            .and_then(|core| core.user_results.as_ref())
            .and_then(|users| users.result.as_ref());
        user.into_iter()
            .flat_map(|user| [user.core.as_ref(), user.legacy.as_ref()])
            .flatten()
            .filter_map(|profile| profile.screen_name.as_deref())
    }

    pub fn note_text(&self) -> Option<&str> {
        self.note_tweet
            .as_ref()?
            .note_tweet_results
            .as_ref()?
            .result
            .as_ref()?
            .text
            .as_deref()
    }
}
