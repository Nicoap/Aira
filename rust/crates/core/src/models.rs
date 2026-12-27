use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artists: String,
    pub album: Option<String>,
    /// YouTube Music album browse id (`MPREb_...`). Older persisted tracks/backup JSON
    /// do not carry this field and deserialize as `None`.
    #[serde(default)]
    pub album_id: Option<String>,
    pub duration_secs: Option<u32>,
    pub thumbnail: Option<String>,
}

impl Track {
    pub fn subtitle(&self) -> String {
        let mut out = if self.artists.trim().is_empty() {
            "Unknown artist".to_string()
        } else {
            self.artists.clone()
        };
        if let Some(d) = self.duration_secs {
            if d > 0 {
                out.push_str(" • ");
                out.push_str(&format_duration(d));
            }
        }
        out
    }
}

pub fn format_duration(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// YouTube Music / InnerTube rating state for a track.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum LikeStatus {
    Like,
    Dislike,
    #[default]
    #[serde(alias = "NONE", alias = "INDIFFERENT")]
    None,
}

impl LikeStatus {
    /// YouTube's `likeStatus` string (`LIKE`, `DISLIKE`, `INDIFFERENT`).
    pub fn as_yt_str(self) -> &'static str {
        match self {
            LikeStatus::Like => "LIKE",
            LikeStatus::Dislike => "DISLIKE",
            LikeStatus::None => "INDIFFERENT",
        }
    }

    /// Storage value used by `Store` (`LIKE`, `DISLIKE`; `None` is not stored).
    pub fn as_storage_str(self) -> Option<&'static str> {
        match self {
            LikeStatus::Like => Some("LIKE"),
            LikeStatus::Dislike => Some("DISLIKE"),
            LikeStatus::None => None,
        }
    }

    pub fn from_storage_str(value: &str) -> Self {
        match value.trim().to_ascii_uppercase().as_str() {
            "LIKE" => LikeStatus::Like,
            "DISLIKE" => LikeStatus::Dislike,
            _ => LikeStatus::None,
        }
    }

    /// Parse the InnerTube `likeStatus` enum (tolerates lowercase/legacy names).
    pub fn parse_yt_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_uppercase().as_str() {
            "LIKE" => Some(LikeStatus::Like),
            "DISLIKE" => Some(LikeStatus::Dislike),
            "INDIFFERENT" | "NONE" => Some(LikeStatus::None),
            _ => None,
        }
    }

    /// Result of pressing a like/dislike button while the track is in `self` state.
    pub fn toggled_with(self, pressed: LikeStatus) -> LikeStatus {
        match pressed {
            LikeStatus::None => LikeStatus::None,
            other if self == other => LikeStatus::None,
            other => other,
        }
    }
}

/// Result of a paginated remote library fetch.
///
/// `complete` is only true when the remote paginator was exhausted and no
/// items were cut off by the safety cap. Reconciliation of remote removals
/// must only run for complete snapshots so a mid-pagination error or cap
/// never wipes local data.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteCollection<T> {
    pub items: Vec<T>,
    pub complete: bool,
}

impl<T> RemoteCollection<T> {
    pub fn complete(items: Vec<T>) -> Self {
        Self {
            items,
            complete: true,
        }
    }

    pub fn partial(items: Vec<T>) -> Self {
        Self {
            items,
            complete: false,
        }
    }
}

/// Target type of a queued local -> YouTube Music write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteTargetKind {
    Video,
    Playlist,
    Artist,
}

impl RemoteTargetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RemoteTargetKind::Video => "video",
            RemoteTargetKind::Playlist => "playlist",
            RemoteTargetKind::Artist => "artist",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "video" => Some(RemoteTargetKind::Video),
            "playlist" | "album" => Some(RemoteTargetKind::Playlist),
            "artist" | "channel" => Some(RemoteTargetKind::Artist),
            _ => None,
        }
    }
}

/// Action of a queued local -> YouTube Music write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RemoteAction {
    Like,
    Dislike,
    None,
    Subscribe,
    Unsubscribe,
}

impl RemoteAction {
    pub fn as_str(self) -> &'static str {
        match self {
            RemoteAction::Like => "LIKE",
            RemoteAction::Dislike => "DISLIKE",
            RemoteAction::None => "NONE",
            RemoteAction::Subscribe => "SUBSCRIBE",
            RemoteAction::Unsubscribe => "UNSUBSCRIBE",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_uppercase().as_str() {
            "LIKE" => Some(RemoteAction::Like),
            "DISLIKE" => Some(RemoteAction::Dislike),
            "NONE" | "INDIFFERENT" | "REMOVE" => Some(RemoteAction::None),
            "SUBSCRIBE" => Some(RemoteAction::Subscribe),
            "UNSUBSCRIBE" => Some(RemoteAction::Unsubscribe),
            _ => None,
        }
    }

    pub fn like_status(self) -> Option<LikeStatus> {
        match self {
            RemoteAction::Like => Some(LikeStatus::Like),
            RemoteAction::Dislike => Some(LikeStatus::Dislike),
            RemoteAction::None => Some(LikeStatus::None),
            RemoteAction::Subscribe | RemoteAction::Unsubscribe => None,
        }
    }

    pub fn from_like_status(status: LikeStatus) -> Self {
        match status {
            LikeStatus::Like => RemoteAction::Like,
            LikeStatus::Dislike => RemoteAction::Dislike,
            LikeStatus::None => RemoteAction::None,
        }
    }
}

/// Mapping of a local playlist to a YouTube Music playlist owned by the
/// signed-in account, plus the last title/description acknowledged remotely.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalPlaylistRemoteLink {
    pub local_playlist_id: i64,
    pub remote_playlist_id: String,
    pub synced_name: String,
    pub synced_description: String,
}

/// Durable playlist synchronization task (`playlist_sync_outbox`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaylistSyncTask {
    pub local_playlist_id: i64,
    /// `create` (no remote id yet), `sync` (linked) or `delete` (remote delete).
    pub kind: String,
    pub remote_playlist_id: Option<String>,
    pub title: String,
    pub description: String,
    pub track_ids: Vec<String>,
    pub revision: i64,
    pub created_at: i64,
    pub attempts: i64,
    pub next_attempt_at: i64,
    pub last_error: Option<String>,
}

/// Sync state shown on the local playlist detail page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalPlaylistSyncState {
    pub remote_playlist_id: Option<String>,
    pub pending: bool,
    pub pending_kind: Option<String>,
    pub last_error: Option<String>,
    pub attempts: i64,
}

/// Durable local -> remote write waiting to be acknowledged by YouTube Music.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteOutboxEntry {
    pub id: i64,
    pub kind: RemoteTargetKind,
    pub target_id: String,
    pub action: RemoteAction,
    pub created_at: i64,
    pub attempts: i64,
    pub next_attempt_at: i64,
    pub last_error: Option<String>,
}

/// Exponential retry delay (5s, 10s, 20s, ... capped at 1 hour) after the
/// given number of failed remote write attempts (1-based).
pub fn outbox_backoff_secs(attempts: i64) -> i64 {
    let attempts = attempts.max(1);
    let exp = (attempts - 1).min(10) as u32;
    5i64.saturating_mul(1i64 << exp).min(3600)
}

/// Exponential retry delay for automatic offline playlist downloads
/// (30s, 60s, 120s, ... capped at 1 hour) after the given failed attempt count.
pub fn offline_retry_backoff_secs(attempts: i64) -> i64 {
    let attempts = attempts.max(1);
    let exp = (attempts - 1).min(7) as u32;
    30i64.saturating_mul(1i64 << exp).min(3600)
}

/// One queued/known track of a saved YouTube playlist kept offline.
#[derive(Clone, Debug)]
pub struct OfflinePlaylistTrack {
    pub playlist_id: String,
    pub playlist_title: String,
    pub track: Track,
    pub state: String,
    pub attempts: i64,
    pub next_attempt_at: i64,
    pub last_error: Option<String>,
}

/// Aggregate persisted progress of automatic offline playlist downloads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OfflinePlaylistProgress {
    pub total: i64,
    pub done: i64,
    pub pending: i64,
    pub failed: i64,
    pub active_playlist: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardKind {
    Track,
    Album,
    Playlist,
    Artist,
}

impl CardKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CardKind::Track => "track",
            CardKind::Album => "album",
            CardKind::Playlist => "playlist",
            CardKind::Artist => "artist",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Card {
    pub key: String,
    pub kind: CardKind,
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub thumbnail: Option<String>,
    pub round: bool,
    pub track: Option<Track>,
    /// Remote playlist id for album cards when YouTube Music exposes the
    /// album's `audioPlaylistId` in the tile response.
    pub playlist_id: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct HomeSection {
    pub title: String,
    pub cards: Vec<Card>,
}

#[derive(Clone, Debug, Default)]
pub struct HomeFeed {
    pub quick_picks: Vec<Card>,
    /// Heading supplied by YouTube Music for the quick-picks shelf ("Quick picks",
    /// "Быстрый выбор", ...). Empty when the host should use its default label.
    pub quick_title: String,
    pub sections: Vec<HomeSection>,
    /// Explore category tiles (New releases, Charts, Moods & genres, ...) embedded in Home.
    pub explore_shortcuts: Vec<ExploreShortcut>,
    /// Continuation token for the next page of Home shelves (`Load more`).
    pub continuation: Option<String>,
}

/// Clickable category tile returned by the Explore feed (old `musicNavigationButtonRenderer`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExploreShortcut {
    pub title: String,
    pub browse_id: String,
    pub params: Option<String>,
    pub color: Option<u32>,
}

/// YouTube Music Explore (`FEmusic_explore`) shelves and category tiles.
#[derive(Clone, Debug, Default)]
pub struct ExploreFeed {
    pub sections: Vec<HomeSection>,
    pub shortcuts: Vec<ExploreShortcut>,
}

impl ExploreFeed {
    pub fn is_empty(&self) -> bool {
        self.sections.is_empty() && self.shortcuts.is_empty()
    }
}

#[derive(Clone, Debug, Default)]
pub struct SearchResults {
    pub tracks: Vec<Card>,
    pub albums: Vec<Card>,
    pub artists: Vec<Card>,
    pub playlists: Vec<Card>,
    pub videos: Vec<Card>,
}

impl SearchResults {
    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
            && self.albums.is_empty()
            && self.artists.is_empty()
            && self.playlists.is_empty()
            && self.videos.is_empty()
    }
}

#[derive(Clone, Debug)]
pub struct DetailPage {
    pub kind: CardKind,
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub description: String,
    pub cover: Option<String>,
    pub tracks: Vec<Track>,
    pub sections: Vec<HomeSection>,
    /// Remote YouTube Music playlist id associated with the page: the
    /// album's `audioPlaylistId` (OLAK5uy_...) for albums, the playlist id
    /// for playlists, `None` for artists. Used for remote save/like writes.
    pub playlist_id: Option<String>,
    /// Continuation token for the next page of tracks (playlists only). `None`
    /// when all tracks were returned or the page kind is not paginated.
    pub continuation: Option<String>,
}

/// One page of additional playlist tracks returned by a continuation token.
#[derive(Clone, Debug, Default)]
pub struct PlaylistPage {
    pub tracks: Vec<Track>,
    /// Token for the page after this one, or `None` when exhausted.
    pub continuation: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct LyricsData {
    pub body: String,
    pub footer: String,
}

#[derive(Clone, Debug)]
pub struct LocalPlaylistSummary {
    pub id: i64,
    pub name: String,
    pub track_count: i64,
    pub thumbnail: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TopArtist {
    pub name: String,
    pub plays: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TopAlbum {
    pub title: String,
    pub artists: String,
    pub plays: i64,
    pub thumbnail: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GoogleAccount {
    /// Primary key: account email/handle, falling back to page id or display name when the
    /// account menu/switcher payload omits an email.
    pub email: String,
    pub name: String,
    pub thumbnail_url: String,
    /// YouTube cookie header used to switch back to this account (plaintext, like old Room DB).
    pub cookie: String,
    pub page_id: String,
    pub is_used: bool,
    pub added_at: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FollowedArtist {
    pub id: String,
    pub name: String,
    pub thumbnail: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DownloadRecord {
    pub track: Track,
    pub file_path: String,
    pub quality: String,
    pub downloaded_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlaybackQueueState {
    /// Display name captured when playback starts, independent of later navigation.
    #[serde(default)]
    pub context_title: String,
    pub queue: Vec<Track>,
    pub index: Option<usize>,
    pub position_secs: f64,
    pub shuffle: bool,
    pub repeat_mode: String,
    /// Source playlist id when the queue was started from a paginated remote
    /// playlist, so continuation pages can still be fetched after restart.
    #[serde(default)]
    pub playlist_id: Option<String>,
    /// Continuation token for the next page of the source playlist.
    #[serde(default)]
    pub continuation: Option<String>,
    /// True when the queue came from an explicit playlist or a deliberately played single
    /// track, so disliked tracks are allowed to stay queued. Autoplay/recommendation queues
    /// leave this `false` and exclude disliked tracks.
    #[serde(default)]
    pub allow_disliked: bool,
}

impl Default for PlaybackQueueState {
    fn default() -> Self {
        Self {
            context_title: String::new(),
            queue: Vec::new(),
            index: None,
            position_secs: 0.0,
            shuffle: false,
            repeat_mode: "off".into(),
            playlist_id: None,
            continuation: None,
            allow_disliked: false,
        }
    }
}

pub const EQUALIZER_BAND_FREQS: [f32; 10] = [
    31.25, 62.5, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EqualizerSettings {
    pub enabled: bool,
    pub preamp: f32,
    pub bands: [f32; 10],
}

impl Default for EqualizerSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            preamp: 0.0,
            bands: [0.0; 10],
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GenreItem {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub is_mood: bool,
    pub color: u32,
}

#[derive(Clone, Debug, Default)]
pub struct GenreSection {
    pub title: String,
    pub subgenre_id: Option<String>,
    pub cards: Vec<Card>,
}

#[derive(Clone, Debug, Default)]
pub struct GenrePage {
    pub id: String,
    pub title: String,
    pub sections: Vec<GenreSection>,
}

/// Page returned by the "More albums" / "More singles" browse screen.
#[derive(Clone, Debug, Default)]
pub struct MoreAlbumsPage {
    pub title: String,
    pub cards: Vec<Card>,
}

#[derive(Clone, Debug, Default)]
pub struct SearchSuggestion {
    pub terms: Vec<String>,
    pub cards: Vec<Card>,
}

#[cfg(test)]
mod tests {
    use super::PlaybackQueueState;

    #[test]
    fn playback_queue_state_accepts_legacy_json_without_continuation_fields() {
        let legacy =
            r#"{"queue":[],"index":null,"position_secs":0.0,"shuffle":false,"repeat_mode":"off"}"#;
        let state: PlaybackQueueState = serde_json::from_str(legacy).unwrap();
        assert!(state.playlist_id.is_none());
        assert!(state.continuation.is_none());
        let roundtrip = serde_json::to_string(&state).unwrap();
        let parsed: PlaybackQueueState = serde_json::from_str(&roundtrip).unwrap();
        assert!(parsed.playlist_id.is_none());
        assert!(parsed.continuation.is_none());
    }
}
