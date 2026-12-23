//! YouTube Music (InnerTube WEB_REMIX) remote playlist management.
//!
//! Request builders and response parsers for managing playlists owned by the
//! signed-in account on YouTube Music:
//!
//! * `POST /youtubei/v1/playlist/create`        - create a private playlist
//! * `POST /youtubei/v1/browse/edit_playlist`   - rename / describe / add / remove / move
//! * `POST /youtubei/v1/playlist/delete`        - delete an owned playlist
//! * `POST /youtubei/v1/browse` (`browseId=VL<id>`) - read the current remote track order
//!
//! Auth (cookie + `SAPISIDHASH` + delegated page id) is shared with `ratings.rs`.
//! The pure diff planners in this module are used by the desktop playlist sync
//! outbox to turn a local playlist snapshot into a deterministic action list.

use serde_json::{json, Value};

use crate::ratings::{
    build_context, normalize_playlist_id, parse_error_message, SessionScope, MUSIC_API_BASE,
};

pub const CREATE_PLAYLIST_ENDPOINT: &str = "playlist/create";
pub const EDIT_PLAYLIST_ENDPOINT: &str = "browse/edit_playlist";
pub const DELETE_PLAYLIST_ENDPOINT: &str = "playlist/delete";
pub const BROWSE_ENDPOINT: &str = "browse";

/// Safety cap for playlist pagination while reading the remote snapshot.
pub const REMOTE_PLAYLIST_MAX_PAGES: usize = 60;

pub fn create_playlist_url() -> String {
    format!("{MUSIC_API_BASE}/{CREATE_PLAYLIST_ENDPOINT}?prettyPrint=false")
}

pub fn edit_playlist_url() -> String {
    format!("{MUSIC_API_BASE}/{EDIT_PLAYLIST_ENDPOINT}?prettyPrint=false")
}

pub fn delete_playlist_url() -> String {
    format!("{MUSIC_API_BASE}/{DELETE_PLAYLIST_ENDPOINT}?prettyPrint=false")
}

pub fn browse_playlist_url() -> String {
    format!("{MUSIC_API_BASE}/{BROWSE_ENDPOINT}?prettyPrint=false")
}

/// One remote playlist row as returned by `browse VL<id>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemotePlaylistTrack {
    pub video_id: String,
    /// Opaque per-membership id required by remove/move actions. Empty when the
    /// response did not expose one (older/partial renderers).
    pub set_video_id: String,
}

/// Typed `browse/edit_playlist` action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlaylistEditAction {
    SetTitle(String),
    SetDescription(String),
    AddVideo {
        video_id: String,
    },
    RemoveVideo {
        video_id: String,
        set_video_id: String,
    },
    MoveBefore {
        set_video_id: String,
        successor_set_video_id: Option<String>,
    },
}

impl PlaylistEditAction {
    /// JSON shape matching the WEB_REMIX client (and the old Kotlin
    /// `EditPlaylistBody.Action` model).
    pub fn to_json(&self) -> Value {
        match self {
            PlaylistEditAction::SetTitle(title) => json!({
                "action": "ACTION_SET_PLAYLIST_NAME",
                "playlistName": title,
            }),
            PlaylistEditAction::SetDescription(description) => json!({
                "action": "ACTION_SET_PLAYLIST_DESCRIPTION",
                "playlistDescription": description,
            }),
            PlaylistEditAction::AddVideo { video_id } => json!({
                "action": "ACTION_ADD_VIDEO",
                "addedVideoId": video_id,
            }),
            PlaylistEditAction::RemoveVideo {
                video_id,
                set_video_id,
            } => json!({
                "action": "ACTION_REMOVE_VIDEO",
                "removedVideoId": video_id,
                "setVideoId": set_video_id,
            }),
            PlaylistEditAction::MoveBefore {
                set_video_id,
                successor_set_video_id,
            } => json!({
                "action": "ACTION_MOVE_VIDEO_BEFORE",
                "setVideoId": set_video_id,
                "movedSetVideoIdSuccessor": successor_set_video_id,
            }),
        }
    }
}

pub fn build_create_playlist_body(
    hl: &str,
    gl: &str,
    scope: &SessionScope,
    title: &str,
    description: Option<&str>,
) -> Value {
    let mut body = json!({
        "context": build_context(hl, gl, scope),
        "title": title.trim(),
        "privacyStatus": "PRIVATE",
    });
    if let Some(description) = description {
        body["description"] = json!(description);
    }
    body
}

pub fn build_edit_playlist_body(
    hl: &str,
    gl: &str,
    scope: &SessionScope,
    playlist_id: &str,
    actions: &[PlaylistEditAction],
) -> Value {
    json!({
        "context": build_context(hl, gl, scope),
        "playlistId": normalize_playlist_id(playlist_id),
        "actions": actions.iter().map(PlaylistEditAction::to_json).collect::<Vec<_>>(),
    })
}

pub fn build_delete_playlist_body(
    hl: &str,
    gl: &str,
    scope: &SessionScope,
    playlist_id: &str,
) -> Value {
    json!({
        "context": build_context(hl, gl, scope),
        "playlistId": normalize_playlist_id(playlist_id),
    })
}

/// First page of a remote playlist (own/saved). The `VL` prefix is required for
/// the WEB_REMIX browse renderer.
pub fn build_browse_playlist_body(
    hl: &str,
    gl: &str,
    scope: &SessionScope,
    playlist_id: &str,
) -> Value {
    let id = normalize_playlist_id(playlist_id);
    json!({
        "context": build_context(hl, gl, scope),
        "browseId": format!("VL{id}"),
    })
}

pub fn build_browse_playlist_continuation_body(
    hl: &str,
    gl: &str,
    scope: &SessionScope,
    continuation: &str,
) -> Value {
    json!({
        "context": build_context(hl, gl, scope),
        "continuation": continuation,
    })
}

/// Extract the created playlist id from a `playlist/create` response.
pub fn parse_created_playlist_id(value: &Value) -> Option<String> {
    let raw = value.get("playlistId")?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    let id = normalize_playlist_id(raw);
    if id.is_empty() {
        None
    } else {
        Some(id)
    }
}

fn find_object<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => {
            if let Some(found) = map.get(key) {
                return Some(found);
            }
            for child in map.values() {
                if let Some(found) = find_object(child, key) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(|item| find_object(item, key)),
        _ => None,
    }
}

fn text_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Parse one playlist item renderer into a remote row.
fn parse_playlist_item(item: &Value) -> Option<RemotePlaylistTrack> {
    if let Some(renderer) = item.get("playlistVideoRenderer") {
        let video_id = text_field(renderer, "videoId")?;
        let set_video_id = text_field(renderer, "setVideoId").unwrap_or_default();
        return Some(RemotePlaylistTrack {
            video_id,
            set_video_id,
        });
    }
    if let Some(renderer) = item.get("musicResponsiveListItemRenderer") {
        let data = renderer.get("playlistItemData");
        let video_id = data
            .and_then(|d| text_field(d, "videoId"))
            .or_else(|| {
                find_object(renderer, "playlistItemData").and_then(|d| text_field(d, "videoId"))
            })
            .or_else(|| {
                // Last-resort fallback for older renderers: the first watchEndpoint
                // videoId inside the row belongs to the playlist item itself.
                find_object(renderer, "watchEndpoint").and_then(|w| text_field(w, "videoId"))
            })?;
        let set_video_id = data
            .and_then(|d| {
                text_field(d, "playlistSetVideoId").or_else(|| text_field(d, "setVideoId"))
            })
            .or_else(|| {
                find_object(renderer, "playlistItemData").and_then(|d| {
                    text_field(d, "playlistSetVideoId").or_else(|| text_field(d, "setVideoId"))
                })
            })
            .unwrap_or_default();
        return Some(RemotePlaylistTrack {
            video_id,
            set_video_id,
        });
    }
    None
}

fn continuation_from_shelf(shelf: &Value) -> Option<String> {
    if let Some(continuations) = shelf.get("continuations").and_then(|v| v.as_array()) {
        for continuation in continuations {
            if let Some(token) = continuation
                .pointer("/nextContinuationData/continuation")
                .and_then(|v| v.as_str())
                .or_else(|| {
                    continuation
                        .pointer("/continuationCommand/token")
                        .and_then(|v| v.as_str())
                })
            {
                if !token.trim().is_empty() {
                    return Some(token.trim().to_string());
                }
            }
        }
    }
    None
}

/// Parse a playlist browse/continuation response into remote track rows and the
/// next continuation token (if the shelf is paginated).
pub fn parse_remote_playlist_tracks_page(
    value: &Value,
) -> (Vec<RemotePlaylistTrack>, Option<String>) {
    let shelf = find_object(value, "musicPlaylistShelfRenderer")
        .or_else(|| find_object(value, "musicPlaylistShelfContinuation"));
    let Some(shelf) = shelf else {
        return (Vec::new(), None);
    };
    let mut tracks = Vec::new();
    let mut continuation = continuation_from_shelf(shelf);
    if let Some(contents) = shelf.get("contents").and_then(|v| v.as_array()) {
        for item in contents {
            if let Some(track) = parse_playlist_item(item) {
                tracks.push(track);
            }
            if continuation.is_none() {
                if let Some(renderer) = item.get("continuationItemRenderer") {
                    continuation = renderer
                        .pointer("/continuationEndpoint/continuationCommand/token")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
            }
        }
    }
    (tracks, continuation)
}

/// Dedupe video ids preserving first-seen order and dropping blanks.
pub fn normalize_desired_video_ids(video_ids: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for id in video_ids {
        let id = id.trim();
        if id.is_empty() {
            continue;
        }
        if !out.iter().any(|existing: &String| existing == id) {
            out.push(id.to_string());
        }
    }
    out
}

/// Phase 1: compute removals (tracks no longer wanted, plus duplicate remote
/// rows) and additions (desired tracks missing remotely). Additions are
/// appended in desired order; ordering is fixed by [`plan_moves`] afterwards.
pub fn plan_add_remove(
    remote: &[RemotePlaylistTrack],
    desired_video_ids: &[String],
) -> Vec<PlaylistEditAction> {
    let desired = normalize_desired_video_ids(desired_video_ids);
    let mut actions = Vec::new();
    let mut kept: Vec<String> = Vec::new();
    for row in remote {
        let wanted = desired.iter().any(|id| id == &row.video_id);
        let already_kept = kept.iter().any(|id| id == &row.video_id);
        if wanted && !already_kept {
            kept.push(row.video_id.clone());
        } else {
            actions.push(PlaylistEditAction::RemoveVideo {
                video_id: row.video_id.clone(),
                set_video_id: row.set_video_id.clone(),
            });
        }
    }
    for id in &desired {
        if !kept.iter().any(|existing| existing == id) {
            actions.push(PlaylistEditAction::AddVideo {
                video_id: id.clone(),
            });
        }
    }
    actions
}

/// Phase 2: compute `ACTION_MOVE_VIDEO_BEFORE` actions that turn `remote` (which
/// must already contain exactly the desired unique tracks) into `desired` order.
/// Returns `Err` when the sets differ, because moving cannot fix membership.
pub fn plan_moves(
    remote: &[RemotePlaylistTrack],
    desired_video_ids: &[String],
) -> Result<Vec<PlaylistEditAction>, String> {
    let desired = normalize_desired_video_ids(desired_video_ids);
    let mut current: Vec<RemotePlaylistTrack> = remote.to_vec();
    // Validate membership: same count, no unknown ids, no duplicates.
    let mut seen: Vec<&str> = Vec::new();
    for row in &current {
        if !desired.iter().any(|id| id == &row.video_id) {
            return Err(format!(
                "remote playlist still contains unexpected track {}",
                row.video_id
            ));
        }
        if seen.contains(&row.video_id.as_str()) {
            return Err(format!(
                "remote playlist still contains duplicate track {}",
                row.video_id
            ));
        }
        seen.push(&row.video_id);
    }
    if current.len() != desired.len() {
        return Err(format!(
            "remote playlist has {} tracks but {} were expected",
            current.len(),
            desired.len()
        ));
    }
    let mut actions = Vec::new();
    for (index, wanted) in desired.iter().enumerate() {
        if current[index].video_id == *wanted {
            continue;
        }
        let Some(from) = current
            .iter()
            .position(|row| row.video_id == *wanted)
            .filter(|from| *from > index)
        else {
            continue;
        };
        if current[from].set_video_id.trim().is_empty() {
            return Err(format!(
                "remote playlist track {wanted} has no setVideoId and cannot be moved"
            ));
        }
        let moved = current.remove(from);
        let successor = current
            .get(index)
            .map(|row| row.set_video_id.clone())
            .filter(|id| !id.trim().is_empty());
        current.insert(index, moved.clone());
        actions.push(PlaylistEditAction::MoveBefore {
            set_video_id: moved.set_video_id,
            successor_set_video_id: successor,
        });
    }
    Ok(actions)
}

/// Validate that no action requires a missing `setVideoId`.
pub fn validate_set_video_ids(actions: &[PlaylistEditAction]) -> Result<(), String> {
    for action in actions {
        match action {
            PlaylistEditAction::RemoveVideo {
                video_id,
                set_video_id,
            } if set_video_id.trim().is_empty() => {
                return Err(format!(
                    "remote playlist track {video_id} has no setVideoId and cannot be removed"
                ));
            }
            PlaylistEditAction::MoveBefore { set_video_id, .. }
                if set_video_id.trim().is_empty() =>
            {
                return Err("remote playlist item has no setVideoId and cannot be moved".into());
            }
            _ => {}
        }
    }
    Ok(())
}

/// Parse an InnerTube error payload (`error.message` / HTTP failure body) so
/// callers can surface a readable reason.
pub fn error_message(value: &Value) -> Option<String> {
    parse_error_message(value)
}

/// Result of one remote playlist synchronization pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemotePlaylistSyncReport {
    pub added: usize,
    pub removed: usize,
    pub moved: usize,
    pub title_updated: bool,
    pub description_updated: bool,
}

impl RemotePlaylistSyncReport {
    pub fn changed(&self) -> bool {
        self.added > 0
            || self.removed > 0
            || self.moved > 0
            || self.title_updated
            || self.description_updated
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scope() -> SessionScope {
        SessionScope {
            logged_in: true,
            auth_user: "0".into(),
            page_id: Some("page-1".into()),
            data_sync_id: None,
            visitor_data: None,
            client_version: Some("1.20250101.00.00".into()),
        }
    }

    fn row(video_id: &str, set_video_id: &str) -> RemotePlaylistTrack {
        RemotePlaylistTrack {
            video_id: video_id.into(),
            set_video_id: set_video_id.into(),
        }
    }

    #[test]
    fn create_body_and_parse_strip_vl_prefix() {
        let body = build_create_playlist_body(
            "en",
            "US",
            &scope(),
            "  Road trip  ",
            Some("Local playlist"),
        );
        assert_eq!(body["title"], "Road trip");
        assert_eq!(body["privacyStatus"], "PRIVATE");
        assert_eq!(body["description"], "Local playlist");
        assert_eq!(body["context"]["client"]["clientName"], "WEB_REMIX");
        assert_eq!(
            body["context"]["client"]["clientVersion"],
            "1.20250101.00.00"
        );
        assert!(body.get("videoIds").is_none());
        assert_eq!(
            parse_created_playlist_id(&json!({"playlistId": "VLPLabc123"})).as_deref(),
            Some("PLabc123")
        );
        assert_eq!(
            parse_created_playlist_id(&json!({"playlistId": "PLabc123"})).as_deref(),
            Some("PLabc123")
        );
        assert!(parse_created_playlist_id(&json!({})).is_none());
    }

    #[test]
    fn edit_and_delete_bodies_use_canonical_playlist_id_and_actions() {
        let actions = vec![
            PlaylistEditAction::SetTitle("New name".into()),
            PlaylistEditAction::SetDescription("Desc".into()),
            PlaylistEditAction::AddVideo {
                video_id: "vid1".into(),
            },
            PlaylistEditAction::RemoveVideo {
                video_id: "vid2".into(),
                set_video_id: "SET2".into(),
            },
            PlaylistEditAction::MoveBefore {
                set_video_id: "SET3".into(),
                successor_set_video_id: Some("SET4".into()),
            },
            PlaylistEditAction::MoveBefore {
                set_video_id: "SET5".into(),
                successor_set_video_id: None,
            },
        ];
        let body = build_edit_playlist_body("en", "US", &scope(), "VLPLxyz", &actions);
        assert_eq!(body["playlistId"], "PLxyz");
        let sent = body["actions"].as_array().unwrap();
        assert_eq!(sent.len(), 6);
        assert_eq!(sent[0]["action"], "ACTION_SET_PLAYLIST_NAME");
        assert_eq!(sent[0]["playlistName"], "New name");
        assert_eq!(sent[1]["action"], "ACTION_SET_PLAYLIST_DESCRIPTION");
        assert_eq!(sent[1]["playlistDescription"], "Desc");
        assert_eq!(sent[2]["action"], "ACTION_ADD_VIDEO");
        assert_eq!(sent[2]["addedVideoId"], "vid1");
        assert_eq!(sent[3]["action"], "ACTION_REMOVE_VIDEO");
        assert_eq!(sent[3]["removedVideoId"], "vid2");
        assert_eq!(sent[3]["setVideoId"], "SET2");
        assert_eq!(sent[4]["action"], "ACTION_MOVE_VIDEO_BEFORE");
        assert_eq!(sent[4]["setVideoId"], "SET3");
        assert_eq!(sent[4]["movedSetVideoIdSuccessor"], "SET4");
        assert!(sent[5]["movedSetVideoIdSuccessor"].is_null());

        let delete = build_delete_playlist_body("en", "US", &scope(), "VLPLxyz");
        assert_eq!(delete["playlistId"], "PLxyz");
        assert_eq!(
            create_playlist_url(),
            "https://music.youtube.com/youtubei/v1/playlist/create?prettyPrint=false"
        );
        assert_eq!(
            delete_playlist_url(),
            "https://music.youtube.com/youtubei/v1/playlist/delete?prettyPrint=false"
        );
        assert!(edit_playlist_url().ends_with("/browse/edit_playlist?prettyPrint=false"));
    }

    #[test]
    fn browse_body_uses_vl_prefix_and_parses_responsive_shelf() {
        let body = build_browse_playlist_body("en", "US", &scope(), "VLPLxyz");
        assert_eq!(body["browseId"], "VLPLxyz");
        assert_eq!(body["context"]["client"]["clientName"], "WEB_REMIX");
        let response = json!({
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "secondaryContents": {
                        "sectionListRenderer": {
                            "contents": [{
                                "musicPlaylistShelfRenderer": {
                                    "contents": [
                                        {"musicResponsiveListItemRenderer": {
                                            "playlistItemData": {"videoId": "v1", "playlistSetVideoId": "S1"}
                                        }},
                                        {"musicResponsiveListItemRenderer": {
                                            "playlistItemData": {"videoId": "v2", "playlistSetVideoId": "S2"}
                                        }}
                                    ],
                                    "continuations": [{
                                        "nextContinuationData": {"continuation": "TOKEN1"}
                                    }]
                                }
                            }]
                        }
                    }
                }
            }
        });
        let (tracks, cont) = parse_remote_playlist_tracks_page(&response);
        assert_eq!(tracks, vec![row("v1", "S1"), row("v2", "S2")]);
        assert_eq!(cont.as_deref(), Some("TOKEN1"));

        let page2 = json!({
            "continuationContents": {
                "musicPlaylistShelfContinuation": {
                    "contents": [
                        {"musicResponsiveListItemRenderer": {
                            "playlistItemData": {"videoId": "v3", "playlistSetVideoId": "S3"}
                        }},
                        {"continuationItemRenderer": {
                            "continuationEndpoint": {"continuationCommand": {"token": "TOKEN2"}}
                        }}
                    ]
                }
            }
        });
        let (tracks2, cont2) = parse_remote_playlist_tracks_page(&page2);
        assert_eq!(tracks2, vec![row("v3", "S3")]);
        assert_eq!(cont2.as_deref(), Some("TOKEN2"));
    }

    #[test]
    fn parses_legacy_playlist_video_renderer() {
        let response = json!({
            "contents": {"musicPlaylistShelfRenderer": {"contents": [
                {"playlistVideoRenderer": {"videoId": "a", "setVideoId": "SA"}},
                {"playlistVideoRenderer": {"videoId": "b"}}
            ]}}
        });
        let (tracks, cont) = parse_remote_playlist_tracks_page(&response);
        assert_eq!(tracks, vec![row("a", "SA"), row("b", "")]);
        assert!(cont.is_none());
    }

    #[test]
    fn add_remove_plan_handles_missing_removed_and_duplicate_rows() {
        let remote = vec![
            row("a", "SA1"),
            row("b", "SB1"),
            row("b", "SB2"),
            row("c", "SC1"),
        ];
        let desired = vec![
            "b".to_string(),
            "d".to_string(),
            "a".to_string(),
            "d".to_string(),
        ];
        let actions = plan_add_remove(&remote, &desired);
        assert_eq!(
            actions,
            vec![
                PlaylistEditAction::RemoveVideo {
                    video_id: "b".into(),
                    set_video_id: "SB2".into()
                },
                PlaylistEditAction::RemoveVideo {
                    video_id: "c".into(),
                    set_video_id: "SC1".into()
                },
                PlaylistEditAction::AddVideo {
                    video_id: "d".into()
                },
            ]
        );
    }

    #[test]
    fn move_plan_reorders_with_before_actions_and_handles_empty_playlist() {
        let remote = vec![row("a", "SA"), row("b", "SB"), row("c", "SC")];
        let moves = plan_moves(
            &remote,
            &["b".to_string(), "c".to_string(), "a".to_string()],
        )
        .unwrap();
        assert_eq!(
            moves,
            vec![
                PlaylistEditAction::MoveBefore {
                    set_video_id: "SB".into(),
                    successor_set_video_id: Some("SA".into())
                },
                PlaylistEditAction::MoveBefore {
                    set_video_id: "SC".into(),
                    successor_set_video_id: Some("SA".into())
                },
            ]
        );
        assert!(plan_moves(&[], &[]).unwrap().is_empty());
        // Already in order -> no moves.
        assert!(plan_moves(&remote, &["a".into(), "b".into(), "c".into()])
            .unwrap()
            .is_empty());
        // Membership mismatch is an error.
        assert!(plan_moves(&remote, &["a".into(), "b".into()]).is_err());
        assert!(plan_moves(&remote, &["a".into(), "b".into(), "x".into()]).is_err());
    }

    #[test]
    fn validation_rejects_actions_missing_set_video_id() {
        assert!(validate_set_video_ids(&[PlaylistEditAction::AddVideo {
            video_id: "x".into()
        }])
        .is_ok());
        assert!(validate_set_video_ids(&[PlaylistEditAction::RemoveVideo {
            video_id: "x".into(),
            set_video_id: "".into()
        }])
        .is_err());
        assert!(validate_set_video_ids(&[PlaylistEditAction::MoveBefore {
            set_video_id: "".into(),
            successor_set_video_id: None
        }])
        .is_err());
    }

    #[test]
    fn error_message_reads_innertube_error_payload() {
        let payload = json!({"error": {"code": 401, "message": "You must be signed in"}});
        assert_eq!(
            error_message(&payload).as_deref(),
            Some("You must be signed in")
        );
        assert!(error_message(&json!({"playlistId": "PL1"})).is_none());
    }
}
