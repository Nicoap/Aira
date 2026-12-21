//! YouTube Music (InnerTube WEB_REMIX) rating helpers.
//!
//! The Rust port originally stored likes only in SQLite. Ratings are written
//! through the same InnerTube endpoints the YouTube Music web client uses:
//!
//! * `POST https://music.youtube.com/youtubei/v1/like/like`          (LIKE)
//! * `POST https://music.youtube.com/youtubei/v1/like/dislike`       (DISLIKE)
//! * `POST https://music.youtube.com/youtubei/v1/like/removelike`    (INDIFFERENT)
//!
//! Body: `{ "context": { "client": ... }, "target": { "videoId": "..." } }`.
//! Auth: browser `Cookie` header plus `Authorization: SAPISIDHASH <ts>_<sha1>`
//! (sha1 of `"<ts> <sapisid> https://music.youtube.com"`). `X-Goog-AuthUser`
//! and `X-Goog-PageId` select the active account/brand channel and come from
//! the music.youtube.com shell config (`ytcfg`).
//!
//! The current rating is read from the `next` response. YouTube moved the
//! like/dislike renderers from `playerOverlays.playerOverlayRenderer.actions[]
//! .likeButtonRenderer.likeStatus` to `...videoActionBar.videoActionBarViewModel
//! .buttons[].buttonViewModel.segmentedLikeDislikeButtonViewModel...
//! .likeStatusEntity.likeStatus`, so the parser searches recursively inside
//! `playerOverlays` for the first known `likeStatus` enum value.

use serde_json::{json, Value};
use sha1::{Digest, Sha1};

use crate::models::LikeStatus;

pub const MUSIC_ORIGIN: &str = "https://music.youtube.com";
pub const MUSIC_API_BASE: &str = "https://music.youtube.com/youtubei/v1";
pub const WEB_REMIX_CLIENT_NAME: &str = "WEB_REMIX";
pub const WEB_REMIX_CLIENT_ID: &str = "67";
/// Fallback only; the live version is read from the music.youtube.com shell.
pub const WEB_REMIX_CLIENT_VERSION: &str = "1.20241211.14.00";
pub const WEB_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const SAPISID_COOKIE_NAMES: [&str; 3] = ["SAPISID", "__Secure-3PAPISID", "__Secure-1PAPISID"];

/// Active YouTube Music account scope read from the music.youtube.com shell.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionScope {
    pub logged_in: bool,
    pub auth_user: String,
    pub page_id: Option<String>,
    pub data_sync_id: Option<String>,
    pub visitor_data: Option<String>,
    pub client_version: Option<String>,
}

impl SessionScope {
    pub fn auth_user(&self) -> &str {
        if self.auth_user.trim().is_empty() {
            "0"
        } else {
            self.auth_user.trim()
        }
    }

    pub fn client_version(&self) -> &str {
        self.client_version
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(WEB_REMIX_CLIENT_VERSION)
    }
}

/// Extract the `SAPISID`-family secret from a `Cookie` header.
pub fn sapisid_from_cookie(cookie: &str) -> Option<&str> {
    let mut jar: Vec<(&str, &str)> = Vec::new();
    for entry in cookie.split(';') {
        let Some((name, value)) = entry.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if !name.is_empty() && !value.is_empty() {
            jar.push((name, value));
        }
    }
    SAPISID_COOKIE_NAMES
        .iter()
        .find_map(|wanted| jar.iter().find(|(name, _)| name == wanted).map(|(_, v)| *v))
}

/// Build the `SAPISIDHASH <timestamp>_<sha1>` Authorization header value.
pub fn sapisid_hash_header(cookie: &str, origin: &str, timestamp_secs: i64) -> Option<String> {
    let sapisid = sapisid_from_cookie(cookie)?;
    let mut hasher = Sha1::new();
    hasher.update(timestamp_secs.to_string().as_bytes());
    hasher.update(b" ");
    hasher.update(sapisid.as_bytes());
    hasher.update(b" ");
    hasher.update(origin.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    Some(format!("SAPISIDHASH {timestamp_secs}_{hex}"))
}

pub fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// InnerTube mutation endpoint for a rating action.
pub fn rating_endpoint(rating: LikeStatus) -> &'static str {
    match rating {
        LikeStatus::Like => "like/like",
        LikeStatus::Dislike => "like/dislike",
        LikeStatus::None => "like/removelike",
    }
}

pub fn rating_url(rating: LikeStatus) -> String {
    format!(
        "{MUSIC_API_BASE}/{}?prettyPrint=false",
        rating_endpoint(rating)
    )
}

/// Normalize a YouTube Music playlist id for API targets (`VL` browse prefix stripped).
pub fn normalize_playlist_id(playlist_id: &str) -> String {
    let trimmed = playlist_id.trim();
    trimmed
        .strip_prefix("VL")
        .unwrap_or(trimmed)
        .trim()
        .to_string()
}

/// Radio/mix playlists (`RD*`) cannot be saved to the YouTube Music library;
/// old `PlaylistRepositoryImpl.updatePlaylistLiked` skips the remote call for them.
pub fn is_radio_playlist_id(playlist_id: &str) -> bool {
    normalize_playlist_id(playlist_id).starts_with("RD")
}

/// InnerTube endpoint for saving/removing an album (`audioPlaylistId`) or playlist.
/// Playlist targets only support like / removelike (no dislike), matching the old
/// Kotlin `Ytmusic.setPlaylistLiked`.
pub fn playlist_rating_endpoint(rating: LikeStatus) -> &'static str {
    match rating {
        LikeStatus::Like => "like/like",
        _ => "like/removelike",
    }
}

pub fn playlist_rating_url(rating: LikeStatus) -> String {
    format!(
        "{MUSIC_API_BASE}/{}?prettyPrint=false",
        playlist_rating_endpoint(rating)
    )
}

/// InnerTube endpoint for subscribing/unsubscribing an artist channel.
pub fn subscription_endpoint(subscribed: bool) -> &'static str {
    if subscribed {
        "subscription/subscribe"
    } else {
        "subscription/unsubscribe"
    }
}

pub fn subscription_url(subscribed: bool) -> String {
    format!(
        "{MUSIC_API_BASE}/{}?prettyPrint=false",
        subscription_endpoint(subscribed)
    )
}

pub fn next_url() -> String {
    format!("{MUSIC_API_BASE}/next?prettyPrint=false")
}

pub fn account_menu_url() -> String {
    format!("{MUSIC_API_BASE}/account/account_menu?prettyPrint=false")
}

pub fn account_switcher_url() -> String {
    format!("{MUSIC_ORIGIN}/getAccountSwitcherEndpoint")
}

/// Build the WEB_REMIX context block shared by rating reads/writes.
pub fn build_context(hl: &str, gl: &str, scope: &SessionScope) -> Value {
    let mut client = json!({
        "clientName": WEB_REMIX_CLIENT_NAME,
        "clientVersion": scope.client_version(),
        "hl": hl,
        "gl": gl,
    });
    if let Some(visitor) = scope
        .visitor_data
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        client["visitorData"] = json!(visitor);
    }
    let mut user = json!({ "lockedSafetyMode": false });
    if let Some(data_sync_id) = scope
        .data_sync_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        user["onBehalfOfUser"] = json!(data_sync_id);
    }
    json!({
        "client": client,
        "user": user,
        "request": { "useSsl": true },
    })
}

/// Request body for `/like/like`, `/like/dislike` or `/like/removelike`.
pub fn build_rating_body(
    hl: &str,
    gl: &str,
    scope: &SessionScope,
    video_id: &str,
    _rating: LikeStatus,
) -> Value {
    json!({
        "context": build_context(hl, gl, scope),
        "target": { "videoId": video_id },
    })
}

/// Request body for saving/removing an album (`audioPlaylistId`) or playlist:
/// `target.playlistId` with the `VL` browse prefix stripped.
pub fn build_playlist_rating_body(
    hl: &str,
    gl: &str,
    scope: &SessionScope,
    playlist_id: &str,
    _rating: LikeStatus,
) -> Value {
    json!({
        "context": build_context(hl, gl, scope),
        "target": { "playlistId": normalize_playlist_id(playlist_id) },
    })
}

/// Request body for `/subscription/subscribe` and `/subscription/unsubscribe`
/// (old Kotlin `SubscribeBody`: `channelIds: [channelId]` + WEB_REMIX context).
pub fn build_subscribe_body(
    hl: &str,
    gl: &str,
    scope: &SessionScope,
    channel_id: &str,
    _subscribed: bool,
) -> Value {
    json!({
        "context": build_context(hl, gl, scope),
        "channelIds": [channel_id.trim()],
    })
}

/// Request body for `/next` used to read the current rating.
pub fn build_next_body(hl: &str, gl: &str, scope: &SessionScope, video_id: &str) -> Value {
    json!({
        "context": build_context(hl, gl, scope),
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
    })
}

/// Parse the `ytcfg` values from the music.youtube.com shell HTML.
pub fn parse_session_scope(html: &str) -> SessionScope {
    fn capture(html: &str, pattern: &str) -> Option<String> {
        let re = regex::Regex::new(pattern).ok()?;
        re.captures(html)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().trim().to_string())
            .filter(|s| !s.is_empty())
    }
    let logged_in = regex::Regex::new(r#""LOGGED_IN"\s*:\s*(true|false)"#)
        .ok()
        .and_then(|re| re.captures(html))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str() == "true")
        .unwrap_or(false);
    let data_sync_raw = capture(html, r#""DATASYNC_ID"\s*:\s*"([^"]+)""#);
    let data_sync_id = data_sync_raw
        .as_deref()
        .and_then(|v| v.split("||").next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    SessionScope {
        logged_in,
        auth_user: capture(html, r#""SESSION_INDEX"\s*:\s*"?(\d+)"#)
            .unwrap_or_else(|| "0".to_string()),
        page_id: capture(html, r#""DELEGATED_SESSION_ID"\s*:\s*"([^"]+)""#),
        data_sync_id,
        visitor_data: capture(html, r#""VISITOR_DATA"\s*:\s*"([^"]+)""#),
        client_version: capture(html, r#""INNERTUBE_CLIENT_VERSION"\s*:\s*"([^"]+)""#),
    }
}

fn find_like_status(value: &Value) -> Option<LikeStatus> {
    match value {
        Value::Object(map) => {
            if let Some(status) = map
                .get("likeStatus")
                .and_then(|v| v.as_str())
                .and_then(LikeStatus::parse_yt_str)
            {
                return Some(status);
            }
            for child in map.values() {
                if let Some(found) = find_like_status(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(find_like_status),
        _ => None,
    }
}

/// Extract the current rating from a `/next` (or `/browse`) response.
///
/// Searches `playerOverlays` first (the player action bar), then the rest of
/// the response as a fallback for older/newer layouts.
pub fn parse_like_status(value: &Value) -> Option<LikeStatus> {
    if let Some(overlays) = value.get("playerOverlays") {
        return find_like_status(overlays);
    }
    find_like_status(value)
}

/// Innertube can answer HTTP 200 with an `error` object for a refused write.
pub fn parse_error_message(value: &Value) -> Option<String> {
    let error = value.get("error")?;
    if let Some(message) = error.get("message").and_then(|v| v.as_str()) {
        if !message.trim().is_empty() {
            return Some(message.trim().to_string());
        }
    }
    Some(error.to_string())
}

fn rich_text(value: &Value) -> String {
    if let Some(s) = value.as_str() {
        return s.trim().to_string();
    }
    if let Some(s) = value.get("simpleText").and_then(|v| v.as_str()) {
        return s.trim().to_string();
    }
    value
        .pointer("/runs/0/text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

fn best_thumbnail(photo: Option<&Value>) -> Option<String> {
    let photo = photo?;
    let list = photo
        .get("thumbnails")
        .and_then(|v| v.as_array())
        .or_else(|| photo.as_array())?;
    list.iter()
        .rev()
        .find_map(|t| t.get("url").and_then(|u| u.as_str()).map(str::to_string))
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

/// Signed-in account identity parsed from the WEB_REMIX account menu or the youtube.com
/// account switcher endpoint (old `AccountInfo`: name, email/handle, pageId, thumbnail).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountProfileInfo {
    pub name: String,
    pub email: String,
    pub page_id: Option<String>,
    pub thumb: Option<String>,
}

fn account_item_info(item: &Value) -> Option<AccountProfileInfo> {
    let name = item.get("accountName").map(rich_text).unwrap_or_default();
    let name = if name.is_empty() {
        item.get("email").map(rich_text).unwrap_or_default()
    } else {
        name
    };
    if name.is_empty() {
        return None;
    }
    let email = item
        .get("channelHandle")
        .map(rich_text)
        .filter(|s| !s.is_empty())
        .or_else(|| item.get("email").map(rich_text).filter(|s| !s.is_empty()))
        .unwrap_or_default();
    let thumb = item
        .get("accountPhoto")
        .or_else(|| item.get("thumbnail"))
        .and_then(|p| best_thumbnail(Some(p)));
    let page_id = item
        .get("onBehalfOfParameter")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            item.pointer("/serviceEndpoint/selectActiveIdentityEndpoint/supportedTokens")
                .and_then(Value::as_array)
                .and_then(|tokens| {
                    tokens.iter().find_map(|token| {
                        token
                            .pointer("/pageIdToken/pageId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    })
                })
        });
    Some(AccountProfileInfo {
        name,
        email,
        page_id,
        thumb,
    })
}

/// Parse `account/account_menu` with the full identity (name, email/handle, thumbnail).
pub fn parse_account_menu_info(value: &Value) -> Option<AccountProfileInfo> {
    if let Some(header) = find_key(value, "activeAccountHeaderRenderer") {
        if let Some(info) = account_item_info(header) {
            return Some(info);
        }
    }
    let account_name = find_key(value, "accountName")?;
    let name = rich_text(account_name);
    if name.is_empty() {
        return None;
    }
    let thumb = value
        .pointer("/actions/0/openPopupAction/popup/multiPageMenuRenderer/header/activeAccountHeaderRenderer/accountPhoto")
        .and_then(|p| best_thumbnail(Some(p)));
    Some(AccountProfileInfo {
        name,
        email: String::new(),
        page_id: None,
        thumb,
    })
}

/// Parse all accounts returned by the account switcher endpoint (old
/// `getAccountListWithPageId` / `toListAccountInfo`). Tolerates the older
/// `contents.accounts` fixture shape as a single-account fallback.
pub fn parse_account_switcher_accounts(body: &str) -> Vec<AccountProfileInfo> {
    let trimmed = body.trim_start();
    let json_text = trimmed.strip_prefix(")]}'").unwrap_or(trimmed).trim_start();
    let Ok(value) = serde_json::from_str::<Value>(json_text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(items) = value
        .pointer(
            "/data/contents/0/accountSectionListRenderer/contents/0/accountItemSectionRenderer/contents",
        )
        .and_then(Value::as_array)
    {
        for entry in items {
            if let Some(info) = entry.get("accountItem").and_then(account_item_info) {
                out.push(info);
            }
        }
    }
    if out.is_empty() {
        if let Some(info) = find_account_entry(&value) {
            let name = info.0;
            let thumb = info.1;
            // Try to enrich the legacy shape with email/pageId if present nearby.
            let email = find_key(&value, "channelHandle")
                .map(rich_text)
                .unwrap_or_default();
            let page_id = find_key(&value, "onBehalfOfParameter")
                .and_then(Value::as_str)
                .map(str::to_string);
            out.push(AccountProfileInfo {
                name,
                email,
                page_id,
                thumb,
            });
        }
    }
    out
}

/// Parse the XSSI-prefixed `getAccountSwitcherEndpoint` response (first account).
pub fn parse_account_switcher_info(body: &str) -> Option<AccountProfileInfo> {
    parse_account_switcher_accounts(body).into_iter().next()
}

/// Parse `account/account_menu`: prefers the active account header, falls back
/// to the first `accountName` richtext in the response.
pub fn parse_account_menu(value: &Value) -> Option<(String, Option<String>)> {
    parse_account_menu_info(value).map(|info| (info.name, info.thumb))
}

fn find_account_entry(value: &Value) -> Option<(String, Option<String>)> {
    match value {
        Value::Object(map) => {
            if let Some(account_name) = map.get("accountName") {
                let name = rich_text(account_name);
                if !name.is_empty() {
                    let thumb = map
                        .get("accountPhoto")
                        .or_else(|| map.get("thumbnail"))
                        .and_then(|p| best_thumbnail(Some(p)));
                    return Some((name, thumb));
                }
            }
            if let Some(email) = map.get("email") {
                let name = rich_text(email);
                if !name.is_empty() {
                    let thumb = map
                        .get("accountPhoto")
                        .or_else(|| map.get("thumbnail"))
                        .and_then(|p| best_thumbnail(Some(p)));
                    return Some((name, thumb));
                }
            }
            for child in map.values() {
                if let Some(found) = find_account_entry(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(find_account_entry),
        _ => None,
    }
}

/// Parse the XSSI-prefixed `getAccountSwitcherEndpoint` response.
pub fn parse_account_switcher(body: &str) -> Option<(String, Option<String>)> {
    parse_account_switcher_info(body).map(|info| (info.name, info.thumb))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rating_endpoints_match_youtube_music_web_client() {
        assert_eq!(rating_endpoint(LikeStatus::Like), "like/like");
        assert_eq!(rating_endpoint(LikeStatus::Dislike), "like/dislike");
        assert_eq!(rating_endpoint(LikeStatus::None), "like/removelike");
        assert_eq!(
            rating_url(LikeStatus::Dislike),
            "https://music.youtube.com/youtubei/v1/like/dislike?prettyPrint=false"
        );
    }

    #[test]
    fn sapisid_hash_is_stable_and_supports_secure_cookie_names() {
        // sha1("1700000000 secret https://music.youtube.com")
        let expected =
            sapisid_hash_header("SAPISID=secret; LOGIN_INFO=x", MUSIC_ORIGIN, 1_700_000_000)
                .expect("hash");
        assert!(expected.starts_with("SAPISIDHASH 1700000000_"));
        assert_eq!(
            sapisid_hash_header("__Secure-3PAPISID=secret", MUSIC_ORIGIN, 1_700_000_000),
            Some(expected.clone())
        );
        assert_eq!(
            sapisid_hash_header("__Secure-1PAPISID=secret", MUSIC_ORIGIN, 1_700_000_000),
            Some(expected)
        );
        assert_eq!(
            sapisid_hash_header("LOGIN_INFO=x", MUSIC_ORIGIN, 1_700_000_000),
            None
        );
    }

    #[test]
    fn rating_body_uses_target_video_id_and_context() {
        let scope = SessionScope {
            logged_in: true,
            auth_user: "0".into(),
            page_id: Some("page123".into()),
            data_sync_id: Some("sync456".into()),
            visitor_data: Some("Cgtvisit".into()),
            client_version: Some("1.20260101.01.00".into()),
        };
        let body = build_rating_body("en", "US", &scope, "dQw4w9WgXcQ", LikeStatus::Dislike);
        assert_eq!(body["target"]["videoId"], "dQw4w9WgXcQ");
        assert!(body.get("rating").is_none());
        assert_eq!(body["context"]["client"]["clientName"], "WEB_REMIX");
        assert_eq!(
            body["context"]["client"]["clientVersion"],
            "1.20260101.01.00"
        );
        assert_eq!(body["context"]["client"]["visitorData"], "Cgtvisit");
        assert_eq!(body["context"]["user"]["onBehalfOfUser"], "sync456");
        assert_eq!(body["context"]["user"]["lockedSafetyMode"], false);
    }

    #[test]
    fn playlist_rating_and_subscription_builders_match_old_ytmusic_requests() {
        let scope = SessionScope {
            logged_in: true,
            auth_user: "1".into(),
            page_id: Some("page123".into()),
            data_sync_id: Some("sync456".into()),
            visitor_data: Some("Cgtvisit".into()),
            client_version: Some("1.20260101.01.00".into()),
        };
        assert_eq!(normalize_playlist_id("VLPLabc123"), "PLabc123");
        assert_eq!(normalize_playlist_id("  PLabc123  "), "PLabc123");
        assert_eq!(normalize_playlist_id("OLAK5uy_album"), "OLAK5uy_album");
        assert!(is_radio_playlist_id("VLRDCLAK5uy_x"));
        assert!(is_radio_playlist_id("RDCLAK5uy_x"));
        assert!(!is_radio_playlist_id("VLPLabc123"));

        assert_eq!(playlist_rating_endpoint(LikeStatus::Like), "like/like");
        assert_eq!(
            playlist_rating_endpoint(LikeStatus::None),
            "like/removelike"
        );
        assert_eq!(
            playlist_rating_endpoint(LikeStatus::Dislike),
            "like/removelike"
        );
        assert_eq!(
            playlist_rating_url(LikeStatus::Like),
            "https://music.youtube.com/youtubei/v1/like/like?prettyPrint=false"
        );
        let body = build_playlist_rating_body("en", "US", &scope, "VLPLabc123", LikeStatus::Like);
        assert_eq!(body["target"]["playlistId"], "PLabc123");
        assert!(body["target"].get("videoId").is_none());
        assert_eq!(body["context"]["client"]["clientName"], "WEB_REMIX");
        assert_eq!(body["context"]["user"]["onBehalfOfUser"], "sync456");

        assert_eq!(subscription_endpoint(true), "subscription/subscribe");
        assert_eq!(subscription_endpoint(false), "subscription/unsubscribe");
        assert_eq!(
            subscription_url(false),
            "https://music.youtube.com/youtubei/v1/subscription/unsubscribe?prettyPrint=false"
        );
        let subscribe = build_subscribe_body("en", "US", &scope, " UCchannel123 ", true);
        assert_eq!(subscribe["channelIds"], serde_json::json!(["UCchannel123"]));
        assert_eq!(subscribe["context"]["client"]["clientName"], "WEB_REMIX");
        let unsubscribe = build_subscribe_body("en", "US", &scope, "UCchannel123", false);
        assert_eq!(unsubscribe["channelIds"], subscribe["channelIds"]);
    }

    #[test]
    fn session_scope_parses_ytcfg_fields() {
        let html = r#"<script>ytcfg.set({"LOGGED_IN":true,"DATASYNC_ID":"1234567890||987654321","DELEGATED_SESSION_ID":"page-1","SESSION_INDEX":"2","VISITOR_DATA":"Cgtabc","INNERTUBE_CLIENT_VERSION":"1.20261213.16.00"});</script>"#;
        let scope = parse_session_scope(html);
        assert!(scope.logged_in);
        assert_eq!(scope.data_sync_id.as_deref(), Some("1234567890"));
        assert_eq!(scope.page_id.as_deref(), Some("page-1"));
        assert_eq!(scope.auth_user, "2");
        assert_eq!(scope.visitor_data.as_deref(), Some("Cgtabc"));
        assert_eq!(scope.client_version(), "1.20261213.16.00");
    }

    #[test]
    fn session_scope_handles_signed_out_shell() {
        let scope = parse_session_scope(r#"{"LOGGED_IN":false}"#);
        assert!(!scope.logged_in);
        assert_eq!(scope.auth_user(), "0");
        assert_eq!(scope.client_version(), WEB_REMIX_CLIENT_VERSION);
    }

    #[test]
    fn like_status_parses_current_video_action_bar_shape() {
        let payload = json!({
            "playerOverlays": {
                "playerOverlayRenderer": {
                    "videoActionBar": {
                        "videoActionBarViewModel": {
                            "buttons": [{
                                "buttonViewModel": {
                                    "segmentedLikeDislikeButtonViewModel": {
                                        "likeButtonViewModel": {
                                            "likeButtonViewModel": {
                                                "likeStatusEntity": { "likeStatus": "DISLIKE" }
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
        assert_eq!(parse_like_status(&payload), Some(LikeStatus::Dislike));
    }

    #[test]
    fn like_status_parses_legacy_actions_shape_and_signed_out_value() {
        let legacy = json!({
            "playerOverlays": {
                "playerOverlayRenderer": {
                    "actions": [{ "likeButtonRenderer": { "likeStatus": "LIKE" } }]
                }
            }
        });
        assert_eq!(parse_like_status(&legacy), Some(LikeStatus::Like));
        let signed_out = json!({
            "playerOverlays": {
                "playerOverlayRenderer": {
                    "videoActionBar": {
                        "videoActionBarViewModel": {
                            "likeStatusEntity": { "likeStatus": "INDIFFERENT" }
                        }
                    }
                }
            },
            "comments": [{ "likeStatus": "LIKE" }]
        });
        assert_eq!(parse_like_status(&signed_out), Some(LikeStatus::None));
        assert_eq!(parse_like_status(&json!({"contents": {}})), None);
    }

    #[test]
    fn like_status_ignores_comments_outside_player_overlays() {
        let payload = json!({
            "playerOverlays": { "playerOverlayRenderer": { "actions": [] } },
            "contents": [{ "likeStatus": "LIKE" }]
        });
        assert_eq!(parse_like_status(&payload), None);
        let no_overlays = json!({ "playerOverlay": { "likeStatus": "DISLIKE" } });
        assert_eq!(parse_like_status(&no_overlays), Some(LikeStatus::Dislike));
    }

    #[test]
    fn innertube_error_object_is_detected() {
        let error_body = json!({
            "error": { "code": 401, "message": "You must be signed in to perform this operation." }
        });
        assert_eq!(
            parse_error_message(&error_body).as_deref(),
            Some("You must be signed in to perform this operation.")
        );
        assert!(parse_error_message(&json!({"responseContext": {}})).is_none());
    }

    #[test]
    fn account_menu_parser_prefers_active_header_and_photo() {
        let payload = json!({
            "actions": [{
                "openPopupAction": {
                    "popup": { "multiPageMenuRenderer": { "header": {
                        "activeAccountHeaderRenderer": {
                            "accountName": { "runs": [{ "text": "Active User" }] },
                            "accountPhoto": { "thumbnails": [
                                { "url": "https://example/small.jpg", "width": 64 },
                                { "url": "https://example/large.jpg", "width": 256 }
                            ] }
                        }
                    } } }
                }
            }],
            "other": { "accountName": { "simpleText": "Wrong User" } }
        });
        let (name, thumb) = parse_account_menu(&payload).expect("parsed");
        assert_eq!(name, "Active User");
        assert_eq!(thumb.as_deref(), Some("https://example/large.jpg"));
    }

    #[test]
    fn account_switcher_parser_strips_xssi_prefix() {
        let body = ")]}'\n{\"contents\":{\"accounts\":[{\"accountName\":{\"simpleText\":\"Switch User\"},\"accountPhoto\":{\"thumbnails\":[{\"url\":\"https://example/a.jpg\"}]}}]}}";
        let (name, thumb) = parse_account_switcher(body).expect("parsed");
        assert_eq!(name, "Switch User");
        assert_eq!(thumb.as_deref(), Some("https://example/a.jpg"));
    }

    #[test]
    fn account_menu_info_includes_email_handle_and_photo() {
        let payload: Value = serde_json::from_str(
            r#"{"actions":[{"openPopupAction":{"popup":{"multiPageMenuRenderer":{"header":{"activeAccountHeaderRenderer":{"accountName":{"runs":[{"text":"Active User"}]},"channelHandle":{"runs":[{"text":"@active"}]},"accountPhoto":{"thumbnails":[{"url":"https://example/small.jpg","width":64},{"url":"https://example/large.jpg","width":256}]}}}}}}}]}"#,
        )
        .unwrap();
        let info = parse_account_menu_info(&payload).expect("info");
        assert_eq!(info.name, "Active User");
        assert_eq!(info.email, "@active");
        assert_eq!(info.thumb.as_deref(), Some("https://example/large.jpg"));
        assert!(info.page_id.is_none());
    }

    #[test]
    fn account_switcher_accounts_lists_multiple_accounts_with_page_ids() {
        let payload = json!({
            "data": { "contents": [{
                "accountSectionListRenderer": { "contents": [{
                    "accountItemSectionRenderer": { "contents": [
                        { "accountItem": {
                            "accountName": { "simpleText": "Alice" },
                            "channelHandle": { "simpleText": "alice@example.com" },
                            "accountPhoto": { "thumbnails": [{ "url": "https://example/alice.jpg" }] },
                            "onBehalfOfParameter": "page-alice"
                        }},
                        { "accountItem": {
                            "accountName": { "simpleText": "Bob" },
                            "channelHandle": { "simpleText": "bob@example.com" },
                            "accountPhoto": { "thumbnails": [{ "url": "https://example/bob.jpg" }] },
                            "serviceEndpoint": { "selectActiveIdentityEndpoint": {
                                "supportedTokens": [{ "pageIdToken": { "pageId": "page-bob" } }]
                            }}
                        }}
                    ]}
                }]}
            }]}
        });
        let body = String::from(")]}'\n") + &payload.to_string();
        let accounts = parse_account_switcher_accounts(&body);
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0].name, "Alice");
        assert_eq!(accounts[0].email, "alice@example.com");
        assert_eq!(accounts[0].page_id.as_deref(), Some("page-alice"));
        assert_eq!(
            accounts[0].thumb.as_deref(),
            Some("https://example/alice.jpg")
        );
        assert_eq!(accounts[1].name, "Bob");
        assert_eq!(accounts[1].email, "bob@example.com");
        assert_eq!(accounts[1].page_id.as_deref(), Some("page-bob"));
        let first = parse_account_switcher_info(&body).expect("first");
        assert_eq!(first.name, "Alice");
        assert!(parse_account_switcher_accounts("not json").is_empty());
    }
}
