pub mod backup;
pub mod background_fit;
pub mod browse;
pub mod catalog;
pub mod discord;
pub mod discovery;
pub mod downloads;
pub mod lyrics;
pub mod models;
pub mod network;
pub mod playlist_web;
pub mod ratings;
pub mod scrobble;
pub mod settings;
pub mod song_info;
pub mod sponsorblock;
pub mod store;
pub mod stream_proxy;
pub mod theme;
pub mod watch_tracking;
pub mod yt_media;
pub mod yt_tv;
pub mod ytmusic_account;
pub mod ytmusic_playlists;

pub use backup::{
    create_backup, create_backup_with_queue, create_backup_with_queue_and_downloads,
    restore_backup, BackupSummary, RestoreSummary,
};
pub use catalog::Catalog;
pub use discovery::{generate_genre_mix, generate_local_mix, listening_analytics, ListeningAnalytics};
pub use discord::{DiscordActivity, DiscordRpc, DiscordRpcSettings};
pub use downloads::{
    download_to_file, download_to_file_cancellable, is_cancel_error, is_download_cancelled,
    DownloadProgress,
};
pub use lyrics::{LyricLine, LyricsDocument, LyricsProviderId, LyricsService};
pub use models::{
    offline_retry_backoff_secs, Card, CardKind, ExploreFeed, ExploreShortcut, HomeFeed,
    HomeSection, LikeStatus, OfflinePlaylistProgress, OfflinePlaylistTrack, RemoteAction,
    RemoteCollection, RemoteOutboxEntry, RemoteTargetKind, Track, outbox_backoff_secs,
};
pub use scrobble::{ScrobbleManager, ScrobbleSettings};
pub use settings::AppSettings;
pub use song_info::{SongInfo, SongInfoUi};
pub use sponsorblock::{SkipSegment, SkipTracker, SponsorBlockClient};
pub use store::Store;
pub use yt_media::{CaptionTrack, ResolvedMedia};
pub use theme::{
    find_theme_preset, Rgba, Theme, ThemeColors, ThemeInput, WavoraPalette, WavoraThemePreset,
    WAVORA_THEME_PRESETS,
};

use std::path::PathBuf;

/// Directory for the new Rust client's data (separate from the old Kotlin app).
pub fn app_data_dir() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local).join("Aira").join("rust");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".aira").join("rust");
    }
    PathBuf::from(".aira-rust")
}
