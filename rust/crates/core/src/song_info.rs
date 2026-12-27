//! Song metadata (old `YouTube.getSongInfo` / `SongInfoEntity`) for the Now
//! Playing Description tab.
//!
//! Primary source is the regular YouTube WEB `next` endpoint (the same
//! endpoint the old Kotlin client queried through `Ytmusic.next(WEB, ...)`),
//! which carries the owner card, subscriber text, publication date and full
//! video description. A `player` response (`videoDetails` / microformat) is
//! used as a fallback for title/author/description/view count when `next`
//! fails or is incomplete. Like/dislike/view counts come from Return YouTube
//! Dislike and are strictly optional: an unavailable RYD endpoint never fails
//! the whole metadata fetch and no placeholder zeroes are produced.

use serde_json::{json, Value};

pub const YOUTUBE_ORIGIN: &str = "https://www.youtube.com";
pub const YOUTUBE_API_BASE: &str = "https://www.youtube.com/youtubei/v1";
pub const WEB_CLIENT_NAME: &str = "WEB";
/// `X-YouTube-Client-Name` for the regular WEB client.
pub const WEB_CLIENT_ID: &str = "1";
pub const WEB_CLIENT_VERSION: &str = "2.20241211.00.00";
pub const RYD_API_URL: &str = "https://returnyoutubedislikeapi.com/Votes";

/// A credit from a YouTube Music byline. Punctuation belongs to the displayed name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArtistCredit {
    pub name: String,
    pub browse_id: String,
}

/// Metadata for one video/song, matching the old Kotlin `SongInfo` model.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SongInfo {
    pub video_id: String,
    pub title: Option<String>,
    pub author: Option<String>,
    pub author_id: Option<String>,
    pub artists: Vec<ArtistCredit>,
    pub author_thumbnail: Option<String>,
    /// Album name/id from the YouTube Music watch-next byline (`MPREb_...`).
    pub album: Option<String>,
    pub album_id: Option<String>,
    pub description: Option<String>,
    pub upload_date: Option<String>,
    pub subscribers: Option<String>,
    pub view_count: Option<u64>,
    pub likes: Option<u64>,
    pub dislikes: Option<u64>,
}

/// Optional Return YouTube Dislike counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RydCounts {
    pub likes: Option<u64>,
    pub dislikes: Option<u64>,
    pub view_count: Option<u64>,
}

impl RydCounts {
    pub fn is_empty(&self) -> bool {
        self.likes.is_none() && self.dislikes.is_none() && self.view_count.is_none()
    }
}

/// Strings fed into the existing `now-*` Slint properties. Empty strings mean
/// "unknown" and are hidden by the Description tab.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SongInfoUi {
    pub author: String,
    pub author_subs: String,
    pub upload_date: String,
    pub view_count: String,
    pub like_count: String,
    pub dislike_count: String,
    pub description: String,
    pub author_thumbnail: Option<String>,
}

impl SongInfo {
    pub fn new(video_id: &str) -> Self {
        Self {
            video_id: video_id.trim().to_string(),
            ..Self::default()
        }
    }

    /// True when no metadata field is known (only the video id may be set).
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.author.is_none()
            && self.author_id.is_none()
            && self.artists.is_empty()
            && self.author_thumbnail.is_none()
            && self.album.is_none()
            && self.album_id.is_none()
            && self.description.is_none()
            && self.upload_date.is_none()
            && self.subscribers.is_none()
            && self.view_count.is_none()
            && self.likes.is_none()
            && self.dislikes.is_none()
    }

    /// Fill only unknown fields from another partial source.
    pub fn merge_missing(&mut self, other: SongInfo) {
        if self.video_id.trim().is_empty() {
            self.video_id = other.video_id;
        }
        if self.title.is_none() {
            self.title = other.title;
        }
        if self.author.is_none() {
            self.author = other.author;
        }
        if self.artists.is_empty() {
            self.artists = other.artists;
        }
        if self.author_id.is_none() {
            self.author_id = other.author_id;
        }
        if self.author_thumbnail.is_none() {
            self.author_thumbnail = other.author_thumbnail;
        }
        if self.album.is_none() {
            self.album = other.album;
        }
        if self.album_id.is_none() {
            self.album_id = other.album_id;
        }
        if self.description.is_none() {
            self.description = other.description;
        }
        if self.upload_date.is_none() {
            self.upload_date = other.upload_date;
        }
        if self.subscribers.is_none() {
            self.subscribers = other.subscribers;
        }
        if self.view_count.is_none() {
            self.view_count = other.view_count;
        }
        if self.likes.is_none() {
            self.likes = other.likes;
        }
        if self.dislikes.is_none() {
            self.dislikes = other.dislikes;
        }
    }

    /// Apply RYD counts. RYD's view count is preferred over the rounded /
    /// localized view text from YouTube, matching the old Kotlin client.
    pub fn apply_ryd(&mut self, counts: RydCounts) {
        if let Some(likes) = counts.likes {
            self.likes = Some(likes);
        }
        if let Some(dislikes) = counts.dislikes {
            self.dislikes = Some(dislikes);
        }
        if let Some(view_count) = counts.view_count {
            self.view_count = Some(view_count);
        }
    }

    pub fn ui_fields(&self) -> SongInfoUi {
        SongInfoUi {
            author: self.author.clone().unwrap_or_default(),
            author_subs: self.subscribers.clone().unwrap_or_default(),
            upload_date: self.upload_date.clone().unwrap_or_default(),
            view_count: self.view_count.map(format_count).unwrap_or_default(),
            like_count: self.likes.map(format_count).unwrap_or_default(),
            dislike_count: self.dislikes.map(format_count).unwrap_or_default(),
            description: self.description.clone().unwrap_or_default(),
            author_thumbnail: self
                .author_thumbnail
                .clone()
                .filter(|url| !url.trim().is_empty()),
        }
    }
}

/// Format an integer with comma grouping like Kotlin `"%,d".format(value)`.
pub fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Parse the full view count from a localized text like `"1,848,531,444 views"`
/// or `"1 848 531 просмотров"`. Returns `None` for compact/abbreviated values
/// such as `"1.8B views"` or `"1,8 млн"` so callers can use a numeric source.
pub fn parse_count_text(text: &str) -> Option<u64> {
    let token: String = text
        .trim()
        .chars()
        .take_while(|c| {
            c.is_ascii_digit() || matches!(c, ',' | '.' | ' ' | '\u{00A0}' | '\u{202F}' | '\'')
        })
        .collect();
    let token =
        token.trim_matches(|c: char| matches!(c, ',' | '.' | ' ' | '\u{00A0}' | '\u{202F}' | '\''));
    if token.is_empty() || !token.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    if token.chars().all(|c| c.is_ascii_digit()) {
        return token.parse().ok();
    }
    let groups: Vec<&str> = token
        .split(|c: char| !c.is_ascii_digit())
        .filter(|g| !g.is_empty())
        .collect();
    if groups.is_empty() || groups[0].len() > 3 {
        return None;
    }
    if groups.iter().skip(1).any(|g| g.len() != 3) {
        return None;
    }
    let digits: String = groups.concat();
    digits.parse().ok()
}

/// Request URL for `/next`.
pub fn web_next_url() -> String {
    format!("{YOUTUBE_API_BASE}/next?prettyPrint=false")
}

/// Return YouTube Dislike URL for a video id.
pub fn ryd_url(video_id: &str) -> String {
    format!("{RYD_API_URL}?videoId={video_id}")
}

/// Request body for the regular YouTube WEB `next` endpoint.
pub fn build_web_next_body(hl: &str, gl: &str, video_id: &str) -> Value {
    json!({
        "context": {
            "client": {
                "clientName": WEB_CLIENT_NAME,
                "clientVersion": WEB_CLIENT_VERSION,
                "hl": hl,
                "gl": gl,
            }
        },
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
    })
}

fn value_u64(value: &Value) -> Option<u64> {
    if let Some(n) = value.as_u64() {
        return Some(n);
    }
    if let Some(n) = value.as_i64() {
        return (n >= 0).then_some(n as u64);
    }
    if let Some(n) = value.as_f64() {
        return (n >= 0.0 && n.is_finite()).then_some(n.round() as u64);
    }
    value.as_str().and_then(|s| {
        let trimmed = s.trim();
        trimmed
            .parse::<u64>()
            .ok()
            .or_else(|| parse_count_text(trimmed))
    })
}

fn non_empty_owned(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn rich_text(value: &Value) -> Option<String> {
    if let Some(s) = value.as_str() {
        return non_empty_owned(s);
    }
    if let Some(s) = value.get("simpleText").and_then(Value::as_str) {
        return non_empty_owned(s);
    }
    if let Some(runs) = value.get("runs").and_then(Value::as_array) {
        let joined: String = runs
            .iter()
            .filter_map(|run| run.get("text").and_then(Value::as_str))
            .collect();
        return non_empty_owned(&joined);
    }
    if let Some(s) = value.get("content").and_then(Value::as_str) {
        return non_empty_owned(s);
    }
    None
}

fn text_or_accessibility(value: Option<&Value>) -> Option<String> {
    let value = value?;
    rich_text(value).or_else(|| {
        value
            .pointer("/accessibility/accessibilityData/label")
            .and_then(Value::as_str)
            .and_then(non_empty_owned)
    })
}

fn find_key<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => {
            if let Some(found) = map.get(key) {
                return Some(found);
            }
            map.values().find_map(|child| find_key(child, key))
        }
        Value::Array(items) => items.iter().find_map(|child| find_key(child, key)),
        _ => None,
    }
}

fn microformat(value: &Value) -> Option<&Value> {
    value
        .pointer("/microformat/microformatDataRenderer")
        .or_else(|| value.pointer("/microformat/playerMicroformatRenderer"))
}

/// Old Kotlin removed the `" - Topic"` / `" - Chủ đề"` suffixes from
/// auto-generated artist channel names.
pub fn clean_author_name(raw: &str) -> Option<String> {
    let cleaned = raw.replace(" - Topic", "").replace(" - Chủ đề", "");
    non_empty_owned(&cleaned)
}

/// Normalize YouTube upload dates. Human date text (`"Oct 24, 2009"`) is kept
/// as-is; ISO-8601 timestamps (`"2009-10-25T13:57:33+07:00"`) are reduced to
/// their `YYYY-MM-DD` date part.
pub fn normalize_upload_date(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return Some(trimmed[..10].to_string());
    }
    Some(trimmed.to_string())
}

fn upscale_author_thumbnail(url: &str) -> String {
    // Old client requested the 48px owner avatar and replaced the size
    // parameter with `s960` before loading it into the artist card. YouTube
    // currently sends `s88` avatars and exposes collaborators in a list.
    if let Some(idx) = url.rfind("=s") {
        let rest = &url[idx + 2..];
        let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits > 0 && (rest.len() == digits || rest[digits..].starts_with('-')) {
            return format!("{}=s960{}", &url[..idx], &rest[digits..]);
        }
    }
    url.to_string()
}

fn clean_visible_text(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| {
            !matches!(
                *c,
                '\u{200e}'
                    | '\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
            )
        })
        .collect();
    non_empty_owned(&cleaned)
}

fn collaborator_item(owner: &Value) -> Option<&Value> {
    let runs = owner
        .pointer("/attributedTitle/commandRuns")
        .and_then(Value::as_array)?;
    runs.iter().find_map(|run| {
        run.pointer("/onTap/innertubeCommand/showDialogCommand/panelLoadingStrategy/inlineContent/dialogViewModel/customContent/listViewModel/listItems/0/listItemViewModel")
    })
}

fn pick_avatar_stack_thumbnail(owner: &Value) -> Option<String> {
    let avatars = owner
        .pointer("/avatarStack/avatarStackViewModel/avatars")
        .and_then(Value::as_array)?;
    for avatar in avatars {
        let sources = avatar
            .pointer("/avatarViewModel/image/sources")
            .and_then(Value::as_array)?;
        if let Some(url) = sources
            .iter()
            .filter_map(|s| s.get("url").and_then(Value::as_str))
            .find_map(non_empty_owned)
        {
            return Some(upscale_author_thumbnail(&url));
        }
    }
    None
}

fn pick_author_thumbnail(owner: &Value) -> Option<String> {
    if let Some(url) = pick_avatar_stack_thumbnail(owner) {
        return Some(url);
    }
    let thumbs = owner
        .pointer("/thumbnail/thumbnails")
        .and_then(Value::as_array)?;
    let mut candidates: Vec<(String, u64)> = Vec::new();
    for thumb in thumbs {
        let Some(url) = thumb
            .get("url")
            .and_then(Value::as_str)
            .and_then(non_empty_owned)
        else {
            continue;
        };
        let height = thumb
            .get("height")
            .or_else(|| thumb.get("width"))
            .and_then(value_u64)
            .unwrap_or(0);
        candidates.push((url, height));
    }
    if candidates.is_empty() {
        return None;
    }
    let chosen = candidates
        .iter()
        .find(|(_, height)| *height == 48)
        .or_else(|| candidates.iter().max_by_key(|(_, height)| *height))
        .map(|(url, _)| url.clone())?;
    Some(upscale_author_thumbnail(&chosen))
}

fn watch_next_contents(root: &Value) -> Vec<&Value> {
    const POINTERS: [&str; 4] = [
        "/contents/twoColumnWatchNextResults/results/results/contents",
        "/contents/twoColumnWatchNextResults/results/contents",
        "/contents/singleColumnWatchNextResults/results/results/contents",
        "/contents/singleColumnWatchNextResults/results/contents",
    ];
    let mut out = Vec::new();
    for pointer in POINTERS {
        if let Some(items) = root.pointer(pointer).and_then(Value::as_array) {
            out.extend(items.iter());
        }
    }
    out
}

fn parse_primary_into(info: &mut SongInfo, primary: &Value) {
    if info.title.is_none() {
        info.title = primary.get("title").and_then(rich_text);
    }
    if info.upload_date.is_none() {
        info.upload_date = primary
            .get("dateText")
            .and_then(rich_text)
            .and_then(|d| normalize_upload_date(&d));
    }
    if info.view_count.is_none() {
        let view_text = primary
            .pointer("/viewCount/videoViewCountRenderer/viewCount/simpleText")
            .and_then(Value::as_str)
            .or_else(|| {
                primary
                    .pointer("/viewCount/videoViewCountRenderer/shortViewCount/simpleText")
                    .and_then(Value::as_str)
            });
        if let Some(views) = view_text.and_then(parse_count_text) {
            info.view_count = Some(views);
        }
    }
}

fn parse_secondary_into(info: &mut SongInfo, secondary: &Value) {
    let owner = secondary.pointer("/owner/videoOwnerRenderer");
    if let Some(owner) = owner {
        // Current WEB `next` responses expose collaborators in a dialog list
        // under `attributedTitle.commandRuns[0]` and use `avatarStack` for
        // avatars. Older responses have `title` / `subscriberCountText` /
        // `thumbnail.thumbnails` directly on the renderer.
        let collaborator = collaborator_item(owner);
        if let Some(item) = collaborator {
            if info.author.is_none() {
                info.author = item
                    .pointer("/title/content")
                    .and_then(Value::as_str)
                    .and_then(clean_visible_text);
                if info.author.is_none() {
                    info.author = item
                        .get("title")
                        .and_then(rich_text)
                        .and_then(|name| clean_visible_text(&name));
                }
            }
            if info.author_id.is_none() {
                info.author_id = item
                    .get("title")
                    .and_then(|title| find_key(title, "browseEndpoint"))
                    .and_then(|endpoint| endpoint.get("browseId"))
                    .and_then(Value::as_str)
                    .and_then(non_empty_owned);
            }
            if info.subscribers.is_none() {
                let subtitle = item
                    .pointer("/subtitle/content")
                    .and_then(Value::as_str)
                    .and_then(clean_visible_text);
                if let Some(subtitle) = subtitle {
                    let parts: Vec<&str> = subtitle
                        .split(['•', '·'])
                        .map(str::trim)
                        .filter(|part| !part.is_empty())
                        .collect();
                    // The subscriber label is localized ("477K subscribers",
                    // "477 тыс. подписчиков", ...), so use the bullet-separated
                    // second segment instead of matching English text.
                    if parts.len() > 1 {
                        info.subscribers = non_empty_owned(parts[parts.len() - 1]);
                    } else if parts
                        .first()
                        .map(|part| part.to_ascii_lowercase().contains("subscriber"))
                        .unwrap_or(false)
                    {
                        info.subscribers = non_empty_owned(parts[0]);
                    }
                    if info.author.is_none() {
                        info.author = parts
                            .first()
                            .map(|part| part.trim_start_matches('@'))
                            .and_then(non_empty_owned);
                    }
                }
            }
        }
        if info.author.is_none() {
            info.author = owner
                .get("title")
                .and_then(rich_text)
                .and_then(|name| clean_author_name(&name));
        }
        if info.author_id.is_none() {
            info.author_id = owner
                .pointer("/navigationEndpoint/browseEndpoint/browseId")
                .and_then(Value::as_str)
                .and_then(non_empty_owned);
        }
        if info.author_thumbnail.is_none() {
            info.author_thumbnail = pick_author_thumbnail(owner);
        }
        if info.subscribers.is_none() {
            info.subscribers = text_or_accessibility(owner.get("subscriberCountText"));
        }
    }
    if info.description.is_none() {
        info.description = secondary
            .pointer("/attributedDescription/content")
            .and_then(Value::as_str)
            .and_then(non_empty_owned)
            .or_else(|| secondary.get("description").and_then(rich_text))
            .or_else(|| {
                find_key(secondary, "attributedDescription")
                    .and_then(|d| d.get("content"))
                    .and_then(Value::as_str)
                    .and_then(non_empty_owned)
            });
    }
}

fn apply_microformat_fallback(info: &mut SongInfo, mf: &Value) {
    if info.title.is_none() {
        info.title = mf.get("title").and_then(rich_text);
    }
    if info.author.is_none() {
        info.author = mf
            .pointer("/pageOwnerDetails/name")
            .and_then(Value::as_str)
            .or_else(|| mf.get("ownerChannelName").and_then(Value::as_str))
            .and_then(clean_author_name);
    }
    if info.author_id.is_none() {
        info.author_id = mf
            .pointer("/pageOwnerDetails/externalChannelId")
            .and_then(Value::as_str)
            .or_else(|| mf.get("externalChannelId").and_then(Value::as_str))
            .and_then(non_empty_owned);
    }
    if info.upload_date.is_none() {
        info.upload_date = mf
            .get("uploadDate")
            .or_else(|| mf.get("publishDate"))
            .and_then(Value::as_str)
            .and_then(normalize_upload_date);
    }
    if info.view_count.is_none() {
        info.view_count = mf.get("viewCount").and_then(value_u64);
    }
}

/// Parse a regular YouTube WEB `next` response.
pub fn parse_web_next(root: &Value) -> SongInfo {
    let mut info = SongInfo::default();
    let contents = watch_next_contents(root);
    let mut primary: Option<&Value> = None;
    let mut secondary: Option<&Value> = None;
    for item in contents {
        if primary.is_none() {
            primary = item.get("videoPrimaryInfoRenderer");
        }
        if secondary.is_none() {
            secondary = item.get("videoSecondaryInfoRenderer");
        }
    }
    let primary = primary.or_else(|| find_key(root, "videoPrimaryInfoRenderer"));
    let secondary = secondary.or_else(|| find_key(root, "videoSecondaryInfoRenderer"));
    if let Some(primary) = primary {
        parse_primary_into(&mut info, primary);
    }
    if let Some(secondary) = secondary {
        parse_secondary_into(&mut info, secondary);
    }
    if let Some(mf) = microformat(root) {
        apply_microformat_fallback(&mut info, mf);
    }
    info
}

/// Parse a `player` response (`videoDetails` + optional microformat). Used as
/// a fallback when `next` is unavailable / incomplete.
pub fn parse_player_song_info(root: &Value) -> SongInfo {
    let mut info = SongInfo::default();
    if let Some(details) = root.get("videoDetails") {
        info.video_id = details
            .get("videoId")
            .and_then(Value::as_str)
            .and_then(non_empty_owned)
            .unwrap_or_default();
        info.title = details.get("title").and_then(rich_text);
        info.author = details
            .get("author")
            .and_then(rich_text)
            .and_then(|name| clean_author_name(&name));
        info.author_id = details
            .get("channelId")
            .and_then(Value::as_str)
            .and_then(non_empty_owned);
        info.description = details
            .get("shortDescription")
            .and_then(Value::as_str)
            .and_then(non_empty_owned);
        info.view_count = details.get("viewCount").and_then(value_u64);
    }
    if let Some(mf) = microformat(root) {
        apply_microformat_fallback(&mut info, mf);
    }
    info
}

/// Request body for the YouTube Music WEB_REMIX `/next` endpoint (used to read the
/// album link from the current track's watch-next byline).
pub fn build_ytm_next_body(hl: &str, gl: &str, video_id: &str) -> Value {
    json!({
        "context": {
            "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": crate::ratings::WEB_REMIX_CLIENT_VERSION,
                "hl": hl,
                "gl": gl,
            }
        },
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
    })
}

/// Extract `(album name, album id)` for `video_id` from a YouTube Music WEB_REMIX
/// `/next` response. The current track is the matching `playlistPanelVideoRenderer`
/// in the queue panel; its `longBylineText.runs` carry an album run whose
/// `navigationEndpoint.browseEndpoint` points to an `MPREb_...` album page.
/// Returns `(None, None)` for videos that are not associated with an album.
pub fn parse_ytm_next_album(root: &Value, video_id: &str) -> (Option<String>, Option<String>) {
    let info = parse_ytm_byline(root, video_id);
    (info.album, info.album_id)
}

/// Resolve credits and album only from the requested queue item, including video wrappers.
pub fn parse_ytm_byline(root: &Value, video_id: &str) -> SongInfo {
    let mut info = SongInfo::new(video_id);
    let Some(contents) = root.pointer(
        "/contents/singleColumnMusicWatchNextResultsRenderer/tabbedRenderer/watchNextTabbedResultsRenderer/tabs/0/tabRenderer/content/musicQueueRenderer/content/playlistPanelRenderer/contents",
    ).and_then(Value::as_array) else {
        return info;
    };
    for item in contents {
        for path in [
            "/playlistPanelVideoRenderer",
            "/playlistPanelVideoWrapperRenderer/primaryRenderer/playlistPanelVideoRenderer",
            "/playlistPanelVideoWrapperRenderer/counterpart/0/playlistPanelVideoRenderer",
        ] {
            let Some(renderer) = item.pointer(path) else { continue };
            if renderer.get("videoId").and_then(Value::as_str) != Some(info.video_id.as_str()) {
                continue;
            }
            (info.album, info.album_id) = album_from_playlist_panel_renderer(renderer);
            for byline in ["/longBylineText/runs", "/shortBylineText/runs"] {
                let Some(runs) = renderer.pointer(byline).and_then(Value::as_array) else { continue };
                for run in runs {
                    let Some(endpoint) = run.pointer("/navigationEndpoint/browseEndpoint") else { continue };
                    let id = endpoint.get("browseId").and_then(Value::as_str).unwrap_or("").trim();
                    let name = run.get("text").and_then(Value::as_str).unwrap_or("").trim();
                    let kind = endpoint.pointer("/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
                        .and_then(Value::as_str).unwrap_or("");
                    if !name.is_empty() && !id.is_empty()
                        && (id.starts_with("UC") || kind == "MUSIC_PAGE_TYPE_ARTIST")
                        && !info.artists.iter().any(|a| a.browse_id == id)
                    {
                        info.artists.push(ArtistCredit { name: name.into(), browse_id: id.into() });
                    }
                }
            }
            if !info.is_empty() { return info; }
        }
    }
    info
}

fn album_from_playlist_panel_renderer(renderer: &Value) -> (Option<String>, Option<String>) {
    let mut album_name: Option<String> = None;
    let mut album_id: Option<String> = None;
    for key in ["longBylineText", "shortBylineText"] {
        let Some(runs) = renderer
            .pointer(&format!("/{key}/runs"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for run in runs {
            let browse_id = run
                .pointer("/navigationEndpoint/browseEndpoint/browseId")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let page_type = run
                .pointer("/navigationEndpoint/browseEndpoint/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
                .and_then(Value::as_str)
                .unwrap_or("");
            if browse_id.starts_with("MPRE") || page_type == "MUSIC_PAGE_TYPE_ALBUM" {
                let text = run
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if !text.is_empty() {
                    album_name = non_empty_owned(text);
                }
                if !browse_id.is_empty() {
                    album_id = non_empty_owned(browse_id);
                }
                if album_name.is_some() || album_id.is_some() {
                    return (album_name, album_id);
                }
            }
        }
    }
    // Some responses omit the byline album link but keep the "Go to album" menu
    // entry with the album browse id. Read the id only (the menu label is not
    // the album name).
    if let Some(menu_items) = renderer
        .pointer("/menu/menuRenderer/items")
        .and_then(Value::as_array)
    {
        for item in menu_items {
            let Some(nav) = item
                .get("menuNavigationItemRenderer")
                .and_then(|m| m.get("navigationEndpoint"))
            else {
                continue;
            };
            let browse_id = nav
                .pointer("/browseEndpoint/browseId")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let page_type = nav
                .pointer("/browseEndpoint/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
                .and_then(Value::as_str)
                .unwrap_or("");
            if browse_id.starts_with("MPRE") || page_type == "MUSIC_PAGE_TYPE_ALBUM" {
                if !browse_id.is_empty() {
                    return (album_name, non_empty_owned(browse_id));
                }
            }
        }
    }
    (album_name, album_id)
}

/// Parse Return YouTube Dislike `/Votes` JSON. Missing fields, negative
/// values and deleted videos produce `None` instead of fake zeroes.
pub fn parse_ryd_counts(root: &Value) -> RydCounts {
    if root
        .get("deleted")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return RydCounts::default();
    }
    RydCounts {
        likes: root.get("likes").and_then(value_u64),
        dislikes: root.get("dislikes").and_then(value_u64),
        view_count: root.get("viewCount").and_then(value_u64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn web_next_fixture() -> Value {
        json!({
            "contents": {
                "twoColumnWatchNextResults": {
                    "results": {
                        "results": {
                            "contents": [
                                { "videoPrimaryInfoRenderer": {
                                    "title": { "runs": [{ "text": "Never Gonna Give You Up" }] },
                                    "dateText": { "simpleText": "Oct 24, 2009" },
                                    "viewCount": { "videoViewCountRenderer": {
                                        "viewCount": { "simpleText": "1,848,531,444 views" },
                                        "shortViewCount": { "simpleText": "1.8B views" }
                                    } }
                                } },
                                { "videoSecondaryInfoRenderer": {
                                    "owner": { "videoOwnerRenderer": {
                                        "thumbnail": { "thumbnails": [
                                            { "url": "https://yt3.ggpht.com/avatar=s48-c-k-c0x00ffffff-no-rj", "width": 48, "height": 48 },
                                            { "url": "https://yt3.ggpht.com/avatar=s176-c-k-c0x00ffffff-no-rj", "width": 176, "height": 176 }
                                        ] },
                                        "title": { "runs": [
                                            { "text": "Rick Astley - Topic", "navigationEndpoint": {} }
                                        ] },
                                        "navigationEndpoint": { "browseEndpoint": { "browseId": "UCuAXFkgsw1L7xaCfnd5JJOw" } },
                                        "subscriberCountText": { "simpleText": "4.57M subscribers" }
                                    } },
                                    "attributedDescription": { "content": "Official video description\nline two" }
                                } }
                            ]
                        }
                    }
                }
            },
            "microformat": {
                "microformatDataRenderer": {
                    "uploadDate": "2009-10-25T13:57:33+07:00",
                    "viewCount": "1848531444"
                }
            }
        })
    }

    #[test]
    fn parses_web_next_owner_stats_description_date_and_counts() {
        let info = parse_web_next(&web_next_fixture());
        assert_eq!(info.title.as_deref(), Some("Never Gonna Give You Up"));
        assert_eq!(info.author.as_deref(), Some("Rick Astley"));
        assert_eq!(info.author_id.as_deref(), Some("UCuAXFkgsw1L7xaCfnd5JJOw"));
        assert_eq!(
            info.author_thumbnail.as_deref(),
            Some("https://yt3.ggpht.com/avatar=s960-c-k-c0x00ffffff-no-rj")
        );
        assert_eq!(info.subscribers.as_deref(), Some("4.57M subscribers"));
        assert_eq!(
            info.description.as_deref(),
            Some("Official video description\nline two")
        );
        assert_eq!(info.upload_date.as_deref(), Some("Oct 24, 2009"));
        assert_eq!(info.view_count, Some(1_848_531_444));
        let ui = info.ui_fields();
        assert_eq!(ui.author, "Rick Astley");
        assert_eq!(ui.author_subs, "4.57M subscribers");
        assert_eq!(ui.upload_date, "Oct 24, 2009");
        assert_eq!(ui.view_count, "1,848,531,444");
        assert_eq!(ui.description, "Official video description\nline two");
        assert_eq!(ui.like_count, "");
        assert_eq!(ui.dislike_count, "");
    }

    #[test]
    fn parses_collaborator_owner_fields_from_current_web_next() {
        let item = json!({
            "listItemViewModel": {
                "title": {
                    "content": "Aiobahn",
                    "commandRuns": [{ "onTap": { "innertubeCommand": {
                        "browseEndpoint": { "browseId": "UC3XZCxTQ55JkT35W27Jtbyg" }
                    } } }]
                },
                "subtitle": { "content": "\u{200e}\u{2068}@Aiobahn\u{2069} • \u{2068}477K subscribers\u{2069}" }
            }
        });
        let dialog = json!({ "inlineContent": { "dialogViewModel": {
            "customContent": { "listViewModel": { "listItems": [item] } }
        } } });
        let command = json!({ "showDialogCommand": {
            "panelLoadingStrategy": dialog
        } });
        let run = json!({ "onTap": { "innertubeCommand": command } });
        let owner = json!({
            "attributedTitle": {
                "content": "Aiobahn and 2 more",
                "commandRuns": [run]
            },
            "avatarStack": { "avatarStackViewModel": { "avatars": [
                { "avatarViewModel": { "image": { "sources": [
                    { "url": "https://yt3.ggpht.com/avatar=s88-c-k-c0x00ffffff-no-rj" }
                ] } } },
                { "avatarViewModel": { "image": { "sources": [
                    { "url": "https://yt3.ggpht.com/second=s88-c-k-c0x00ffffff-no-rj" }
                ] } } }
            ] } }
        });
        let secondary = json!({
            "owner": { "videoOwnerRenderer": owner },
            "attributedDescription": { "content": "Description" }
        });
        let payload = json!({
            "contents": {
                "twoColumnWatchNextResults": { "results": { "results": { "contents": [
                    { "videoSecondaryInfoRenderer": secondary }
                ] } } }
            }
        });
        let info = parse_web_next(&payload);
        assert_eq!(info.author.as_deref(), Some("Aiobahn"));
        assert_eq!(info.author_id.as_deref(), Some("UC3XZCxTQ55JkT35W27Jtbyg"));
        assert_eq!(info.subscribers.as_deref(), Some("477K subscribers"));
        assert_eq!(
            info.author_thumbnail.as_deref(),
            Some("https://yt3.ggpht.com/avatar=s960-c-k-c0x00ffffff-no-rj")
        );
        let ui = info.ui_fields();
        assert_eq!(ui.author, "Aiobahn");
        assert_eq!(ui.author_subs, "477K subscribers");
        assert!(ui.author_thumbnail.is_some());
    }

    #[test]
    fn parses_legacy_description_and_topic_suffix() {
        let payload = json!({
            "contents": {
                "twoColumnWatchNextResults": {
                    "results": { "results": { "contents": [
                        { "videoSecondaryInfoRenderer": {
                            "owner": { "videoOwnerRenderer": {
                                "title": { "simpleText": "Artist Name - Topic" },
                                "subscriberCountText": {
                                    "accessibility": { "accessibilityData": { "label": "12K subscribers" } }
                                }
                            } },
                            "description": { "runs": [
                                { "text": "Legacy " },
                                { "text": "description" }
                            ] }
                        } }
                    ] } }
                }
            }
        });
        let info = parse_web_next(&payload);
        assert_eq!(info.author.as_deref(), Some("Artist Name"));
        assert_eq!(info.subscribers.as_deref(), Some("12K subscribers"));
        assert_eq!(info.description.as_deref(), Some("Legacy description"));
        assert!(info.author_thumbnail.is_none());
        assert!(info.upload_date.is_none());
    }

    #[test]
    fn parses_player_video_details_and_microformat_fallback() {
        let payload = json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": {
                "videoId": "dQw4w9WgXcQ",
                "title": "Rick Astley - Never Gonna Give You Up",
                "author": "Rick Astley - Topic",
                "channelId": "UCuAXFkgsw1L7xaCfnd5JJOw",
                "shortDescription": "The official video",
                "viewCount": "1848531444"
            },
            "microformat": {
                "playerMicroformatRenderer": {
                    "publishDate": "2009-10-25T13:57:33+07:00",
                    "ownerChannelName": "Rick Astley"
                }
            }
        });
        let info = parse_player_song_info(&payload);
        assert_eq!(info.video_id, "dQw4w9WgXcQ");
        assert_eq!(
            info.title.as_deref(),
            Some("Rick Astley - Never Gonna Give You Up")
        );
        assert_eq!(info.author.as_deref(), Some("Rick Astley"));
        assert_eq!(info.author_id.as_deref(), Some("UCuAXFkgsw1L7xaCfnd5JJOw"));
        assert_eq!(info.description.as_deref(), Some("The official video"));
        assert_eq!(info.view_count, Some(1_848_531_444));
        assert_eq!(info.upload_date.as_deref(), Some("2009-10-25"));
        assert!(info.subscribers.is_none());

        // Empty/blocked player response yields no metadata (not fake values).
        let blocked = json!({
            "playabilityStatus": { "status": "LOGIN_REQUIRED", "reason": "Sign in" }
        });
        assert!(parse_player_song_info(&blocked).is_empty());
    }

    #[test]
    fn parses_ryd_counts_and_ignores_missing_deleted_or_negative() {
        let payload = json!({
            "id": "dQw4w9WgXcQ",
            "likes": 19_594_515,
            "dislikes": 524_304,
            "rating": 4.895,
            "viewCount": 1_848_335_585,
            "deleted": false
        });
        let counts = parse_ryd_counts(&payload);
        assert_eq!(counts.likes, Some(19_594_515));
        assert_eq!(counts.dislikes, Some(524_304));
        assert_eq!(counts.view_count, Some(1_848_335_585));
        assert!(!counts.is_empty());

        let deleted = parse_ryd_counts(&json!({
            "likes": 10, "dislikes": 2, "viewCount": 100, "deleted": true
        }));
        assert!(deleted.is_empty());

        let missing = parse_ryd_counts(&json!({ "error": "not found" }));
        assert!(missing.is_empty());

        let negative = parse_ryd_counts(&json!({
            "likes": -1, "dislikes": -1, "viewCount": -1
        }));
        assert!(negative.is_empty());
    }

    #[test]
    fn merges_sources_and_prefers_ryd_view_count() {
        let mut info = parse_web_next(&web_next_fixture());
        let player = parse_player_song_info(&json!({
            "videoDetails": {
                "title": "Player title ignored because next already has one",
                "author": "Fallback Author",
                "shortDescription": "Fallback description",
                "viewCount": "100"
            }
        }));
        info.merge_missing(player);
        assert_eq!(info.title.as_deref(), Some("Never Gonna Give You Up"));
        assert_eq!(info.author.as_deref(), Some("Rick Astley"));
        assert_eq!(info.view_count, Some(1_848_531_444));
        info.apply_ryd(RydCounts {
            likes: Some(19_594_515),
            dislikes: Some(524_304),
            view_count: Some(1_848_335_585),
        });
        assert_eq!(info.view_count, Some(1_848_335_585));
        assert_eq!(info.likes, Some(19_594_515));
        assert_eq!(info.dislikes, Some(524_304));
        let ui = info.ui_fields();
        assert_eq!(ui.view_count, "1,848,335,585");
        assert_eq!(ui.like_count, "19,594,515");
        assert_eq!(ui.dislike_count, "524,304");
    }

    #[test]
    fn merge_fills_missing_fields_from_player_only() {
        let mut info = SongInfo::new("abc");
        assert!(info.is_empty());
        let player = parse_player_song_info(&json!({
            "videoDetails": {
                "videoId": "abc",
                "title": "Track",
                "author": "Channel",
                "shortDescription": "Description",
                "viewCount": "42"
            }
        }));
        info.merge_missing(player);
        assert_eq!(info.video_id, "abc");
        assert_eq!(info.title.as_deref(), Some("Track"));
        assert_eq!(info.author.as_deref(), Some("Channel"));
        assert_eq!(info.description.as_deref(), Some("Description"));
        assert_eq!(info.view_count, Some(42));
        assert_eq!(info.ui_fields().view_count, "42");
    }

    #[test]
    fn formats_counts_and_parses_localized_full_view_text() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1,000");
        assert_eq!(format_count(19_594_515), "19,594,515");
        assert_eq!(format_count(1_848_531_444), "1,848,531,444");
        assert_eq!(parse_count_text("1,848,531,444 views"), Some(1_848_531_444));
        assert_eq!(parse_count_text("1 848 531 просмотров"), Some(1_848_531));
        assert_eq!(parse_count_text("1.848.531 Aufrufe"), Some(1_848_531));
        assert_eq!(parse_count_text("1848531"), Some(1_848_531));
        // Compact/abbreviated text is not a full count.
        assert_eq!(parse_count_text("1.8B views"), None);
        assert_eq!(parse_count_text("1,8 млн просмотров"), None);
        assert_eq!(parse_count_text("No views"), None);
    }

    #[test]
    fn normalizes_dates_and_request_shapes() {
        assert_eq!(
            normalize_upload_date("Oct 24, 2009").as_deref(),
            Some("Oct 24, 2009")
        );
        assert_eq!(
            normalize_upload_date("2009-10-25T13:57:33+07:00").as_deref(),
            Some("2009-10-25")
        );
        assert_eq!(normalize_upload_date("   "), None);
        assert_eq!(clean_author_name("Name - Chủ đề").as_deref(), Some("Name"));
        assert_eq!(clean_author_name("  "), None);

        let body = build_web_next_body("ru", "RU", "dQw4w9WgXcQ");
        assert_eq!(body["videoId"], "dQw4w9WgXcQ");
        assert_eq!(body["context"]["client"]["clientName"], "WEB");
        assert_eq!(body["context"]["client"]["hl"], "ru");
        assert_eq!(body["context"]["client"]["gl"], "RU");
        assert_eq!(
            web_next_url(),
            "https://www.youtube.com/youtubei/v1/next?prettyPrint=false"
        );
        assert_eq!(
            ryd_url("dQw4w9WgXcQ"),
            "https://returnyoutubedislikeapi.com/Votes?videoId=dQw4w9WgXcQ"
        );
    }

    #[test]
    fn parses_album_link_from_ytm_watch_next_byline() {
        // Shape of a live WEB_REMIX `/next` response (trimmed to the queue panel entry).
        let fixture = json!({
            "contents": {
                "singleColumnMusicWatchNextResultsRenderer": {
                    "tabbedRenderer": {
                        "watchNextTabbedResultsRenderer": {
                            "tabs": [{
                                "tabRenderer": {
                                    "content": {
                                        "musicQueueRenderer": {
                                            "content": {
                                                "playlistPanelRenderer": {
                                                    "contents": [{
                                                        "playlistPanelVideoRenderer": {
                                                            "videoId": "lYBUbBu4W08",
                                                            "title": { "runs": [{ "text": "Never Gonna Give You Up" }] },
                                                            "longBylineText": { "runs": [
                                                                { "text": "Rick Astley", "navigationEndpoint": { "browseEndpoint": {
                                                                    "browseId": "UCwZEU0wAwIyZb4x5G_KJp2w",
                                                                    "browseEndpointContextSupportedConfigs": { "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ARTIST" } }
                                                                } } },
                                                                { "text": " \u{2022} " },
                                                                { "text": "Whenever You Need Somebody", "navigationEndpoint": { "browseEndpoint": {
                                                                    "browseId": "MPREb_dcYZhAh5urI",
                                                                    "browseEndpointContextSupportedConfigs": { "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ALBUM" } }
                                                                } } },
                                                                { "text": " \u{2022} " },
                                                                { "text": "1987" }
                                                            ] }
                                                        }
                                                    }]
                                                }
                                            }
                                        }
                                    }
                                }
                            }]
                        }
                    }
                }
            }
        });
        let mut with_artists = fixture.clone();
        let runs = with_artists.pointer_mut(
            "/contents/singleColumnMusicWatchNextResultsRenderer/tabbedRenderer/watchNextTabbedResultsRenderer/tabs/0/tabRenderer/content/musicQueueRenderer/content/playlistPanelRenderer/contents/0/playlistPanelVideoRenderer/longBylineText/runs"
        ).unwrap().as_array_mut().unwrap();
        runs.clear();
        for (text, id) in [("A & B", "UC1"), ("C, D", "UC2"), ("A & B", "UC1"), ("Album", "MPREb_X")] {
            runs.push(json!({"text": text, "navigationEndpoint": {"browseEndpoint": {"browseId": id}}}));
        }
        let info = parse_ytm_byline(&with_artists, "lYBUbBu4W08");
        assert_eq!(info.artists.len(), 2);
        assert_eq!(info.artists[0].name, "A & B");
        assert_eq!(info.artists[1].browse_id, "UC2");
        assert!(parse_ytm_byline(&with_artists, "other").artists.is_empty());

        let (album, album_id) = parse_ytm_next_album(&fixture, "lYBUbBu4W08");
        assert_eq!(album.as_deref(), Some("Whenever You Need Somebody"));
        assert_eq!(album_id.as_deref(), Some("MPREb_dcYZhAh5urI"));
        // A different requested video id must not borrow the first entry's album.
        assert_eq!(parse_ytm_next_album(&fixture, "other"), (None, None));
    }

    #[test]
    fn ytm_next_without_album_returns_none() {
        let fixture = json!({
            "contents": {
                "singleColumnMusicWatchNextResultsRenderer": {
                    "tabbedRenderer": {
                        "watchNextTabbedResultsRenderer": {
                            "tabs": [{
                                "tabRenderer": {
                                    "content": {
                                        "musicQueueRenderer": {
                                            "content": {
                                                "playlistPanelRenderer": {
                                                    "contents": [{
                                                        "playlistPanelVideoRenderer": {
                                                            "videoId": "4fndeDfaWCg",
                                                            "longBylineText": { "runs": [
                                                                { "text": "Backstreet Boys", "navigationEndpoint": { "browseEndpoint": {
                                                                    "browseId": "UCQsJi7L4_zXzYRN2X0Fw3Zg",
                                                                    "browseEndpointContextSupportedConfigs": { "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ARTIST" } }
                                                                } } },
                                                                { "text": " \u{2022} " },
                                                                { "text": "1,8B views" }
                                                            ] }
                                                        }
                                                    }]
                                                }
                                            }
                                        }
                                    }
                                }
                            }]
                        }
                    }
                }
            }
        });
        assert_eq!(parse_ytm_next_album(&fixture, "4fndeDfaWCg"), (None, None));
        assert_eq!(parse_ytm_next_album(&json!({}), "x"), (None, None));
    }

    #[test]
    fn song_info_model_merges_album_fields() {
        let mut info = SongInfo::new("v1");
        info.merge_missing(SongInfo {
            album: Some("Album A".into()),
            album_id: Some("MPREb_A".into()),
            ..Default::default()
        });
        assert_eq!(info.album.as_deref(), Some("Album A"));
        assert_eq!(info.album_id.as_deref(), Some("MPREb_A"));
        assert!(!info.is_empty());
        let mut keep = info.clone();
        keep.merge_missing(SongInfo {
            album: Some("Other".into()),
            ..Default::default()
        });
        assert_eq!(keep.album.as_deref(), Some("Album A"));
    }
}
