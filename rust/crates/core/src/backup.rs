//! Versioned, checksummed JSON backup/restore for the Rust app's `Store`.
//!
//! This intentionally replaces the old Android/desktop ZIP of
//! `settings.preferences_pb` + `Music Database` (Room) with a forward-compatible
//! archive:
//!
//! ```text
//! {
//!   "format": "wavora-backup",
//!   "version": 1,
//!   "created_at": 1760000000,
//!   "app_version": "0.1.0",
//!   "data": { ... },
//!   "checksum": "crc32:1234abcd"
//! }
//! ```
//!
//! - Writes are atomic (temporary file in the target directory + `sync_all` + rename).
//! - The checksum covers the compact serialization of `data`.
//! - Restore fully parses, checks format/version/checksum and validates every record
//!   before touching the store.
//! - Only public `Store` methods are used, so the SQLite connection is never closed or
//!   poked at directly. Because `Store` does not expose transactions or raw SQL, the
//!   restore is "validate first, then apply" with a best-effort snapshot rollback if an
//!   apply step fails.
//! - Legacy Aira ZIP archives (`PK..` magic) are detected and rejected with a clear error;
//!   the replay of old protobuf settings + Room database is a migration concern, not a
//!   Rust-store restore.
//!
//! Data covered:
//! settings (`settings_json`), liked tracks, recent tracks, local playlists + tracks,
//! followed artists, downloads metadata, full `play_history` rows (track, `played_at`,
//! `played_ms`), search history, and an optional queue snapshot supplied by the caller
//! (see [`create_backup_with_queue`]).
//!
//! Not covered: arbitrary settings keys besides `settings_json`, and queue persistence
//! (`Store` has no queue table/API; the queue snapshot is returned in
//! [`RestoreSummary::queue`] for the player). Restore also clears `lyrics_cache` so stale
//! cached lyrics from before the restore do not linger.

use std::collections::HashSet;
#[cfg(unix)]
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::models::{DownloadRecord, FollowedArtist, LikeStatus, PlaybackQueueState, Track};
use crate::settings::AutoBackupFrequency;
use crate::store::Store;

/// Archive envelope identifier.
pub const BACKUP_FORMAT: &str = "wavora-backup";
/// Current archive format version.
pub const BACKUP_FORMAT_VERSION: u32 = 1;
/// Prefix stored in the envelope's `checksum` field.
pub const CHECKSUM_PREFIX: &str = "crc32:";

/// Maximum number of records fetched when exporting a table. `i64::MAX` maps to SQLite's
/// `LIMIT` cap and effectively means "all rows".
const ALL_ROWS: i64 = i64::MAX;

/// One local playlist with its ordered tracks.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupPlaylist {
    /// Original row id in the source store (informational; ids are reassigned on restore).
    #[serde(default)]
    pub source_id: Option<i64>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub tracks: Vec<Track>,
}

/// A play-history row shape matching the old/rust DB columns.
///
/// Backed by `Store::play_history_entries` (export) and
/// `Store::insert_play_history_entry` (restore), preserving `played_at` and `played_ms`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupPlayHistoryEntry {
    #[serde(default)]
    pub track: Track,
    #[serde(default)]
    pub played_at: i64,
    #[serde(default)]
    pub played_ms: i64,
}

/// All user data captured in a backup.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BackupData {
    /// Raw `settings_json` value (the single settings row used by `AppSettings`).
    #[serde(default)]
    pub settings: Option<serde_json::Value>,
    #[serde(default)]
    pub liked_tracks: Vec<Track>,
    #[serde(default)]
    pub disliked_tracks: Vec<Track>,
    #[serde(default)]
    pub recent_tracks: Vec<Track>,
    #[serde(default)]
    pub local_playlists: Vec<BackupPlaylist>,
    #[serde(default)]
    pub followed_artists: Vec<FollowedArtist>,
    #[serde(default)]
    pub downloads: Vec<DownloadRecord>,
    #[serde(default)]
    pub play_history: Vec<BackupPlayHistoryEntry>,
    #[serde(default)]
    pub search_history: Vec<String>,
    /// Optional playback queue snapshot. Not persisted by `Store`; returned on restore.
    #[serde(default)]
    pub queue: Option<PlaybackQueueState>,
}

/// Number of records per section, useful for summaries and UI.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupCounts {
    #[serde(default)]
    pub liked_tracks: usize,
    #[serde(default)]
    pub disliked_tracks: usize,
    #[serde(default)]
    pub recent_tracks: usize,
    #[serde(default)]
    pub local_playlists: usize,
    #[serde(default)]
    pub playlist_tracks: usize,
    #[serde(default)]
    pub followed_artists: usize,
    #[serde(default)]
    pub downloads: usize,
    #[serde(default)]
    pub play_history: usize,
    #[serde(default)]
    pub search_history: usize,
}

impl BackupCounts {
    fn from_data(data: &BackupData) -> Self {
        Self {
            liked_tracks: data.liked_tracks.len(),
            disliked_tracks: data.disliked_tracks.len(),
            recent_tracks: data.recent_tracks.len(),
            local_playlists: data.local_playlists.len(),
            playlist_tracks: data
                .local_playlists
                .iter()
                .map(|playlist| playlist.tracks.len())
                .sum(),
            followed_artists: data.followed_artists.len(),
            downloads: data.downloads.len(),
            play_history: data.play_history.len(),
            search_history: data.search_history.len(),
        }
    }
}

/// Result of [`create_backup`] / [`create_backup_with_queue`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupSummary {
    pub format_version: u32,
    pub created_at: i64,
    pub app_version: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub checksum: String,
    pub counts: BackupCounts,
    pub queue_included: bool,
}

/// Result of [`restore_backup`].
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RestoreSummary {
    pub format_version: u32,
    pub created_at: i64,
    pub app_version: String,
    /// Size of the archive file read.
    pub bytes: u64,
    pub checksum: String,
    /// Number of records written back to the store (unsupported sections are zero).
    pub restored: BackupCounts,
    pub settings_restored: bool,
    /// Queue snapshot from the archive, handed back to the caller; not stored in SQLite.
    pub queue: Option<PlaybackQueueState>,
    /// Non-fatal notes about sections the public `Store` API could not persist.
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct BackupEnvelope {
    #[serde(default)]
    format: String,
    #[serde(default)]
    version: u32,
    #[serde(default)]
    created_at: i64,
    #[serde(default)]
    app_version: String,
    #[serde(default)]
    data: serde_json::Value,
    #[serde(default)]
    checksum: String,
}

struct ParsedBackup {
    format_version: u32,
    created_at: i64,
    app_version: String,
    checksum: String,
    data: BackupData,
}

// ---------------------------------------------------------------------------
// Checksum (CRC32/IEEE, no extra dependency)
// ---------------------------------------------------------------------------

/// CRC32 (IEEE 802.3, polynomial `0xEDB88320`) of `bytes`.
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn checksum_of(data_value: &serde_json::Value) -> Result<String> {
    let bytes = serde_json::to_vec(data_value).context("failed to serialize backup data")?;
    Ok(format!("{CHECKSUM_PREFIX}{:08x}", crc32(&bytes)))
}

// ---------------------------------------------------------------------------
// Collecting data from Store (public API only)
// ---------------------------------------------------------------------------

/// Reads all data accessible through `Store`'s public API into a [`BackupData`].
pub fn collect_backup_data(store: &Store) -> Result<BackupData> {
    collect_backup_data_with_queue(store, None)
}

/// Like [`collect_backup_data`], optionally embedding a playback queue snapshot.
pub fn collect_backup_data_with_queue(
    store: &Store,
    queue: Option<&PlaybackQueueState>,
) -> Result<BackupData> {
    collect_backup_data_with_queue_and_downloads(store, queue, true)
}

/// Like [`collect_backup_data_with_queue`], optionally omitting downloaded-track
/// records (the `backup.backup_downloaded` preference).
pub fn collect_backup_data_with_queue_and_downloads(
    store: &Store,
    queue: Option<&PlaybackQueueState>,
    include_downloads: bool,
) -> Result<BackupData> {
    let settings = match store.get_setting(crate::settings::SETTINGS_JSON_KEY) {
        None => None,
        Some(raw) => Some(
            serde_json::from_str::<serde_json::Value>(&raw)
                .context("stored settings_json is not valid JSON; cannot create backup")?,
        ),
    };

    let liked_tracks = store
        .liked_tracks(ALL_ROWS)
        .context("failed to read liked tracks for backup")?;
    let disliked_tracks = store
        .disliked_tracks(ALL_ROWS)
        .context("failed to read disliked tracks for backup")?;
    let recent_tracks = store
        .recent_tracks(ALL_ROWS)
        .context("failed to read recent tracks for backup")?;

    let playlist_summaries = store
        .local_playlists()
        .context("failed to read local playlists for backup")?;
    let mut local_playlists = Vec::with_capacity(playlist_summaries.len());
    for summary in playlist_summaries {
        let tracks = store
            .local_playlist_tracks(summary.id)
            .with_context(|| format!("failed to read tracks of playlist '{}'", summary.name))?;
        local_playlists.push(BackupPlaylist {
            source_id: Some(summary.id),
            name: summary.name,
            tracks,
        });
    }

    let followed_artists = store
        .followed_artists(ALL_ROWS)
        .context("failed to read followed artists for backup")?;
    let downloads = if include_downloads {
        store
            .downloaded_tracks(ALL_ROWS)
            .context("failed to read downloads for backup")?
    } else {
        Vec::new()
    };
    let search_history = store
        .search_history(ALL_ROWS)
        .context("failed to read search history for backup")?;
    let play_history = store
        .play_history_entries(ALL_ROWS)
        .context("failed to read play history for backup")?
        .into_iter()
        .map(|(track, played_at, played_ms)| BackupPlayHistoryEntry {
            track,
            played_at,
            played_ms,
        })
        .collect();

    Ok(BackupData {
        settings,
        liked_tracks,
        disliked_tracks,
        recent_tracks,
        local_playlists,
        followed_artists,
        downloads,
        play_history,
        search_history,
        queue: queue.cloned(),
    })
}

// ---------------------------------------------------------------------------
// Creating backups
// ---------------------------------------------------------------------------

/// Creates a versioned, checksummed JSON backup at `path` atomically.
///
/// The parent directory is created if needed. An existing file at `path` is replaced only
/// after the complete new archive has been written and synced to a temporary file in the
/// same directory; failures leave any previous backup untouched.
pub fn create_backup(store: &Store, path: &Path) -> Result<BackupSummary> {
    create_backup_with_queue(store, path, None)
}

/// Like [`create_backup`], embedding `queue` as the queue snapshot.
pub fn create_backup_with_queue(
    store: &Store,
    path: &Path,
    queue: Option<&PlaybackQueueState>,
) -> Result<BackupSummary> {
    create_backup_with_queue_and_downloads(store, path, queue, true)
}

/// Like [`create_backup_with_queue`], optionally omitting downloaded-track records
/// (the `backup.backup_downloaded` preference). When `include_downloads` is false the
/// archive restores an empty downloads list, matching the old client where unchecking
/// "Backup downloaded data" excluded downloaded songs from the backup.
pub fn create_backup_with_queue_and_downloads(
    store: &Store,
    path: &Path,
    queue: Option<&PlaybackQueueState>,
    include_downloads: bool,
) -> Result<BackupSummary> {
    let data = collect_backup_data_with_queue_and_downloads(store, queue, include_downloads)?;
    write_backup_data(&data, path)
}

fn encode_backup(data: &BackupData, created_at: i64) -> Result<(Vec<u8>, String)> {
    let data_value = serde_json::to_value(data).context("failed to serialize backup data")?;
    let checksum = checksum_of(&data_value)?;
    let envelope = BackupEnvelope {
        format: BACKUP_FORMAT.to_string(),
        version: BACKUP_FORMAT_VERSION,
        created_at,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        data: data_value,
        checksum: checksum.clone(),
    };
    let bytes = serde_json::to_vec_pretty(&envelope).context("failed to encode backup archive")?;
    Ok((bytes, checksum))
}

fn write_backup_data(data: &BackupData, path: &Path) -> Result<BackupSummary> {
    let created_at = now_secs();
    let (bytes, checksum) = encode_backup(data, created_at)?;
    write_atomic(path, &bytes)?;
    Ok(BackupSummary {
        format_version: BACKUP_FORMAT_VERSION,
        created_at,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        path: path.to_path_buf(),
        bytes: bytes.len() as u64,
        checksum,
        counts: BackupCounts::from_data(data),
        queue_included: data.queue.is_some(),
    })
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow!("backup path has no file name: {}", path.display()))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create backup directory {}", parent.display()))?;

    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        ".{}.tmp-{}-{}-{}",
        file_name.to_string_lossy(),
        std::process::id(),
        now_nanos(),
        counter
    );
    let tmp_path = parent.join(tmp_name);

    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .with_context(|| {
                format!(
                    "failed to create temporary backup file {}",
                    tmp_path.display()
                )
            })?;
        file.write_all(bytes)
            .with_context(|| format!("failed to write backup {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to sync backup {}", tmp_path.display()))?;
        drop(file);
        std::fs::rename(&tmp_path, path).with_context(|| {
            format!(
                "failed to move backup into place: {} -> {}",
                tmp_path.display(),
                path.display()
            )
        })?;
        Ok(())
    })();

    if let Err(error) = result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(error);
    }

    // Best-effort directory sync so the rename is durable on Unix.
    #[cfg(unix)]
    {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Parsing / validation
// ---------------------------------------------------------------------------

fn is_zip_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"PK\x05\x06")
        || bytes.starts_with(b"PK\x07\x08")
}

fn validate_track(track: &Track, context: &str) -> Result<()> {
    if track.id.trim().is_empty() {
        bail!("invalid backup: {context} has an empty video id");
    }
    Ok(())
}

fn validate_backup_data(data: &BackupData) -> Result<()> {
    if let Some(settings) = &data.settings {
        if !settings.is_object() {
            bail!("invalid backup: settings must be a JSON object");
        }
    }

    let mut seen_ids = HashSet::new();
    for (index, track) in data.liked_tracks.iter().enumerate() {
        validate_track(track, &format!("liked_tracks[{index}]"))?;
        if !seen_ids.insert(track.id.as_str()) {
            bail!("invalid backup: duplicate liked track '{}'", track.id);
        }
    }

    let mut seen_disliked_ids = HashSet::new();
    for (index, track) in data.disliked_tracks.iter().enumerate() {
        validate_track(track, &format!("disliked_tracks[{index}]"))?;
        if !seen_disliked_ids.insert(track.id.as_str()) {
            bail!("invalid backup: duplicate disliked track '{}'", track.id);
        }
        if seen_ids.contains(track.id.as_str()) {
            bail!(
                "invalid backup: track '{}' is both liked and disliked",
                track.id
            );
        }
    }

    let mut seen_ids = HashSet::new();
    for (index, track) in data.recent_tracks.iter().enumerate() {
        validate_track(track, &format!("recent_tracks[{index}]"))?;
        if !seen_ids.insert(track.id.as_str()) {
            bail!("invalid backup: duplicate recent track '{}'", track.id);
        }
    }

    for (index, playlist) in data.local_playlists.iter().enumerate() {
        if playlist.name.trim().is_empty() {
            bail!("invalid backup: local_playlists[{index}] has an empty name");
        }
        let mut playlist_track_ids = HashSet::new();
        for (track_index, track) in playlist.tracks.iter().enumerate() {
            validate_track(
                track,
                &format!("local_playlists[{index}].tracks[{track_index}]"),
            )?;
            if !playlist_track_ids.insert(track.id.as_str()) {
                bail!(
                    "invalid backup: playlist '{}' contains duplicate track '{}'",
                    playlist.name,
                    track.id
                );
            }
        }
    }

    let mut seen_artist_ids = HashSet::new();
    for (index, artist) in data.followed_artists.iter().enumerate() {
        if artist.id.trim().is_empty() {
            bail!("invalid backup: followed_artists[{index}] has an empty artist id");
        }
        if !seen_artist_ids.insert(artist.id.as_str()) {
            bail!("invalid backup: duplicate followed artist '{}'", artist.id);
        }
    }

    let mut seen_download_ids = HashSet::new();
    for (index, download) in data.downloads.iter().enumerate() {
        validate_track(&download.track, &format!("downloads[{index}].track"))?;
        if !seen_download_ids.insert(download.track.id.as_str()) {
            bail!("invalid backup: duplicate download '{}'", download.track.id);
        }
    }

    for (index, entry) in data.play_history.iter().enumerate() {
        validate_track(&entry.track, &format!("play_history[{index}].track"))?;
    }

    for (index, query) in data.search_history.iter().enumerate() {
        if query.trim().is_empty() {
            bail!("invalid backup: search_history[{index}] is empty");
        }
    }

    Ok(())
}

fn parse_backup_bytes(bytes: &[u8]) -> Result<ParsedBackup> {
    if is_zip_magic(bytes) {
        bail!(
            "legacy Aira ZIP backup is not supported by restore_backup (found ZIP archive); \
             this build restores versioned JSON backups created by create_backup"
        );
    }
    if bytes.is_empty() {
        bail!("invalid backup archive: file is empty");
    }

    let envelope: BackupEnvelope = serde_json::from_slice(bytes)
        .context("invalid backup archive: expected JSON backup envelope")?;

    if envelope.format != BACKUP_FORMAT {
        bail!(
            "invalid backup archive: unsupported format '{}' (expected '{BACKUP_FORMAT}')",
            envelope.format
        );
    }
    if envelope.version == 0 {
        bail!("invalid backup archive: version 0 is not valid");
    }
    if envelope.version > BACKUP_FORMAT_VERSION {
        bail!(
            "unsupported backup version {} (this build supports up to version {BACKUP_FORMAT_VERSION})",
            envelope.version
        );
    }
    if envelope.version != BACKUP_FORMAT_VERSION {
        bail!(
            "unsupported backup version {} (expected version {BACKUP_FORMAT_VERSION})",
            envelope.version
        );
    }

    let actual_checksum = checksum_of(&envelope.data)?;
    if envelope
        .checksum
        .trim()
        .to_ascii_lowercase()
        .ne(&actual_checksum)
    {
        bail!(
            "backup checksum mismatch (archive has '{}', computed '{actual_checksum}')",
            envelope.checksum
        );
    }

    let data: BackupData = serde_json::from_value(envelope.data)
        .context("invalid backup archive: malformed data section")?;
    validate_backup_data(&data)?;

    Ok(ParsedBackup {
        format_version: envelope.version,
        created_at: envelope.created_at,
        app_version: envelope.app_version,
        checksum: actual_checksum,
        data,
    })
}

fn parse_backup_file(path: &Path, bytes: &[u8]) -> Result<ParsedBackup> {
    parse_backup_bytes(bytes).with_context(|| format!("failed to read backup {}", path.display()))
}

// ---------------------------------------------------------------------------
// Restoring
// ---------------------------------------------------------------------------

/// Restores a backup created by [`create_backup`] into `store`.
///
/// The archive is completely parsed, version-checked, checksum-verified and validated
/// before any existing data is changed. The SQLite connection is never closed. If an
/// apply step fails, the function attempts to roll the store back to a pre-restore
/// snapshot collected through the same public `Store` API.
///
/// Queue persistence is not available through `Store`; the queue snapshot is returned in
/// [`RestoreSummary::queue`] and noted in [`RestoreSummary::warnings`].
pub fn restore_backup(store: &mut Store, path: &Path) -> Result<RestoreSummary> {
    let bytes =
        std::fs::read(path).with_context(|| format!("failed to open backup {}", path.display()))?;
    let parsed = parse_backup_file(path, &bytes)?;

    // Snapshot accessible state for best-effort rollback before mutating anything.
    let previous = collect_backup_data(store)?;

    let applied = match apply_backup_data(store, &parsed.data) {
        Ok(applied) => applied,
        Err(error) => {
            let rollback = apply_backup_data(store, &previous);
            return match rollback {
                Ok(_) => Err(error.context(
                    "restore failed; previous data was rolled back (settings/history caveats apply)",
                )),
                Err(rollback_error) => Err(anyhow!(
                    "restore failed: {error:#}; rollback also failed: {rollback_error:#}"
                )),
            };
        }
    };

    let mut warnings = Vec::new();
    if parsed.data.queue.is_some() {
        warnings.push(
            "queue snapshot is returned in RestoreSummary::queue and was not persisted: \
             Store has no queue persistence API"
                .to_string(),
        );
    }
    if !applied.settings_restored {
        warnings.push(
            "backup contained no settings_json; existing settings were left unchanged".to_string(),
        );
    }

    Ok(RestoreSummary {
        format_version: parsed.format_version,
        created_at: parsed.created_at,
        app_version: parsed.app_version,
        bytes: bytes.len() as u64,
        checksum: parsed.checksum,
        restored: applied.counts,
        settings_restored: applied.settings_restored,
        queue: parsed.data.queue.clone(),
        warnings,
    })
}

struct AppliedRestore {
    counts: BackupCounts,
    settings_restored: bool,
}

fn apply_backup_data(store: &Store, data: &BackupData) -> Result<AppliedRestore> {
    // Clear existing user data using only public Store methods.
    for track in store
        .liked_tracks(ALL_ROWS)
        .context("failed to read existing liked tracks")?
    {
        store
            .set_liked(&track, false)
            .context("failed to clear existing liked tracks")?;
    }
    for track in store
        .disliked_tracks(ALL_ROWS)
        .context("failed to read existing disliked tracks")?
    {
        store
            .set_rating(&track, LikeStatus::None)
            .context("failed to clear existing disliked tracks")?;
    }
    store
        .clear_recent()
        .context("failed to clear existing recent tracks")?;
    store
        .clear_play_history()
        .context("failed to clear existing play history")?;
    store
        .clear_lyrics_cache()
        .context("failed to clear existing lyrics cache")?;
    for playlist in store
        .local_playlists()
        .context("failed to read existing local playlists")?
    {
        store
            .delete_playlist(playlist.id)
            .with_context(|| format!("failed to delete existing playlist '{}'", playlist.name))?;
    }
    for artist in store
        .followed_artists(ALL_ROWS)
        .context("failed to read existing followed artists")?
    {
        store
            .set_followed_artist(&artist, false)
            .context("failed to clear existing followed artists")?;
    }
    for download in store
        .downloaded_tracks(ALL_ROWS)
        .context("failed to read existing downloads")?
    {
        store
            .remove_download(&download.track.id)
            .context("failed to clear existing downloads")?;
    }
    store
        .clear_search_history()
        .context("failed to clear existing search history")?;

    // Settings: single settings_json row.
    let mut settings_restored = false;
    if let Some(settings) = &data.settings {
        let raw = serde_json::to_string(settings).context("failed to encode settings_json")?;
        store
            .set_setting(crate::settings::SETTINGS_JSON_KEY, &raw)
            .context("failed to restore settings")?;
        settings_restored = true;
    }

    for track in &data.liked_tracks {
        store
            .set_liked(track, true)
            .with_context(|| format!("failed to restore liked track '{}'", track.id))?;
    }
    for track in &data.disliked_tracks {
        store
            .set_rating(track, LikeStatus::Dislike)
            .with_context(|| format!("failed to restore disliked track '{}'", track.id))?;
    }
    for track in &data.recent_tracks {
        store
            .add_recent(track)
            .with_context(|| format!("failed to restore recent track '{}'", track.id))?;
    }
    for entry in &data.play_history {
        store
            .insert_play_history_entry(&entry.track, entry.played_at, entry.played_ms)
            .with_context(|| {
                format!(
                    "failed to restore play history entry '{}' at {}",
                    entry.track.id, entry.played_at
                )
            })?;
    }

    // Create playlists in reverse so the store's `ORDER BY created_at DESC, id DESC`
    // yields the same playlist order as the backup.
    for playlist in data.local_playlists.iter().rev() {
        let playlist_id = store
            .create_playlist(&playlist.name)
            .with_context(|| format!("failed to restore playlist '{}'", playlist.name))?;
        for track in &playlist.tracks {
            store
                .add_track_to_playlist(playlist_id, track)
                .with_context(|| {
                    format!(
                        "failed to restore track '{}' into playlist '{}'",
                        track.id, playlist.name
                    )
                })?;
        }
    }

    for artist in &data.followed_artists {
        store
            .set_followed_artist(artist, true)
            .with_context(|| format!("failed to restore followed artist '{}'", artist.id))?;
    }
    for download in &data.downloads {
        store
            .save_download(download)
            .with_context(|| format!("failed to restore download '{}'", download.track.id))?;
    }
    for query in &data.search_history {
        store
            .add_search_history(query)
            .context("failed to restore search history")?;
    }

    // The queue snapshot has no Store API and is returned in RestoreSummary::queue.
    let counts = BackupCounts::from_data(data);

    Ok(AppliedRestore {
        counts,
        settings_restored,
    })
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

/// Automatic backup scheduling helpers (`backup.auto_backup_*`). The old desktop client
/// only exposed these rows on Android; the Rust desktop client runs the same schedule in
/// `app_data_dir()/backups` so the persisted preferences have a real effect.
pub const AUTO_BACKUP_PREFIX: &str = "auto-backup-";

pub fn auto_backup_interval_ms(frequency: AutoBackupFrequency) -> u64 {
    match frequency {
        AutoBackupFrequency::Daily => 24 * 60 * 60 * 1000,
        AutoBackupFrequency::Weekly => 7 * 24 * 60 * 60 * 1000,
        AutoBackupFrequency::Monthly => 30 * 24 * 60 * 60 * 1000,
    }
}

/// True when auto-backup is enabled and the configured interval elapsed since the last run.
/// `last_time_ms == 0` (never backed up) is due immediately.
pub fn auto_backup_due(
    enabled: bool,
    last_time_ms: u64,
    frequency: AutoBackupFrequency,
    now_ms: u64,
) -> bool {
    if !enabled {
        return false;
    }
    if last_time_ms == 0 {
        return true;
    }
    now_ms.saturating_sub(last_time_ms) >= auto_backup_interval_ms(frequency)
}

pub fn auto_backup_file_path(dir: &Path, now_ms: u64) -> PathBuf {
    dir.join(format!("{AUTO_BACKUP_PREFIX}{now_ms}.json"))
}

/// Keep only the newest `max_files` automatic backups in `dir`; returns how many were removed.
/// Manual backups and unrelated files are ignored.
pub fn prune_auto_backups(dir: &Path, max_files: u32) -> Result<usize> {
    if !dir.exists() {
        return Ok(0);
    }
    let keep = max_files.max(1) as usize;
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("failed to read backup directory {}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.starts_with(AUTO_BACKUP_PREFIX) && name.ends_with(".json"))
                .unwrap_or(false)
        })
        .collect();
    files.sort();
    let mut removed = 0usize;
    if files.len() > keep {
        for old in files.drain(..files.len() - keep) {
            if std::fs::remove_file(&old).is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Track;

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "wavora-backup-test-{label}-{}-{}-{counter}",
                std::process::id(),
                now_nanos()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn track(id: &str, title: &str) -> Track {
        Track {
            id: id.to_string(),
            title: title.to_string(),
            artists: "Artist".to_string(),
            album: Some("Album".to_string()),
            album_id: Some("MPREb_TEST".to_string()),
            duration_secs: Some(180),
            thumbnail: Some("https://example.invalid/thumb.jpg".to_string()),
        }
    }

    fn temp_files_in(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect()
    }

    #[test]
    fn auto_backup_schedule_and_pruning_helpers() {
        use crate::settings::AutoBackupFrequency;
        assert_eq!(
            auto_backup_interval_ms(AutoBackupFrequency::Daily),
            86_400_000
        );
        assert_eq!(
            auto_backup_interval_ms(AutoBackupFrequency::Weekly),
            604_800_000
        );
        assert_eq!(
            auto_backup_interval_ms(AutoBackupFrequency::Monthly),
            2_592_000_000
        );
        assert!(!auto_backup_due(
            false,
            0,
            AutoBackupFrequency::Daily,
            1_000
        ));
        assert!(auto_backup_due(true, 0, AutoBackupFrequency::Daily, 1_000));
        assert!(!auto_backup_due(
            true,
            1_000,
            AutoBackupFrequency::Daily,
            1_000 + 86_399_999
        ));
        assert!(auto_backup_due(
            true,
            1_000,
            AutoBackupFrequency::Daily,
            1_000 + 86_400_000
        ));

        let dir = TestDir::new("auto-backup-prune");
        for ts in [1000u64, 2000, 3000, 4000, 5000] {
            std::fs::write(auto_backup_file_path(&dir.path, ts), "{}").unwrap();
        }
        // Manual backups are never pruned.
        let manual = dir.join("manual-backup.json");
        std::fs::write(&manual, "{}").unwrap();
        assert_eq!(prune_auto_backups(&dir.path, 2).unwrap(), 3);
        let remaining: Vec<String> = std::fs::read_dir(&dir.path)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(remaining.contains(&"auto-backup-4000.json".to_string()));
        assert!(remaining.contains(&"auto-backup-5000.json".to_string()));
        assert!(remaining.contains(&"manual-backup.json".to_string()));
        assert!(!remaining.contains(&"auto-backup-1000.json".to_string()));
        assert_eq!(prune_auto_backups(&dir.path, 0).unwrap(), 1);
        assert_eq!(prune_auto_backups(&dir.join("missing"), 3).unwrap(), 0);
    }

    #[test]
    fn backup_restore_preserves_panel_opacity_settings() {
        let dir = TestDir::new("panel-opacity");
        let source = Store::open(&dir.join("source.db")).unwrap();
        let mut settings = crate::settings::AppSettings::default();
        // 0% and 100% are both valid panel opacities and must survive backup/restore.
        settings.appearance.navigation_rail_opacity = 0.0;
        settings.appearance.mini_player_bar_opacity = 0.58;
        settings.appearance.now_playing_pane_opacity = 0.76;
        settings.appearance.chips_opacity = 0.55;
        settings.appearance.cards_opacity = 0.6;
        settings.appearance.dialogs_opacity = 1.0;
        settings.appearance.panels_opacity = 0.45;
        settings
            .appearance
            .theme_overrides
            .insert("surface_container_high".into(), "#112233".into());
        settings.appearance.theme_active_preset = "custom:p1".into();
        settings.appearance.theme_recent_colors = vec!["#112233".into(), "#445566".into()];
        let mut preset = crate::settings::CustomThemePreset {
            id: "p1".into(),
            name: "Backup Theme".into(),
            background_color: "#0B1D2A".into(),
            surface_color: "#102A3A".into(),
            text_color: "#E6F4FF".into(),
            primary_color: "#3EC6FF".into(),
            ..crate::settings::CustomThemePreset::default()
        };
        preset.overrides.insert("outline".into(), "#AABBCC".into());
        preset.opacities.chips_opacity = 0.5;
        settings.appearance.theme_presets.push(preset);
        settings
            .appearance
            .theme_builtin_overrides
            .push(crate::settings::ThemeOverride {
                base: "nord".into(),
                primary_color: "#FFCC00".into(),
                ..crate::settings::ThemeOverride::default()
            });
        settings.save(&source).unwrap();

        let backup_path = dir.join("panel-opacity-backup.json");
        create_backup(&source, &backup_path).unwrap();
        drop(source);

        let mut target = Store::open(&dir.join("target.db")).unwrap();
        let restore = restore_backup(&mut target, &backup_path).unwrap();
        assert!(restore.settings_restored);
        let raw = target
            .get_setting(crate::settings::SETTINGS_JSON_KEY)
            .expect("restored settings_json");
        let restored = crate::settings::AppSettings::from_json(&raw).unwrap();
        assert_eq!(restored.appearance.navigation_rail_opacity, 0.0);
        assert!((restored.appearance.mini_player_bar_opacity - 0.58).abs() < 1e-6);
        assert!((restored.appearance.now_playing_pane_opacity - 0.76).abs() < 1e-6);
        assert!((restored.appearance.chips_opacity - 0.55).abs() < 1e-6);
        assert!((restored.appearance.cards_opacity - 0.6).abs() < 1e-6);
        assert_eq!(restored.appearance.dialogs_opacity, 1.0);
        assert!((restored.appearance.panels_opacity - 0.45).abs() < 1e-6);
        // Theme Studio data survives backup/restore: custom preset, override map, built-in
        // override, active preset pointer and recent dropper colours.
        assert_eq!(restored.appearance.theme_active_preset, "custom:p1");
        assert_eq!(restored.appearance.theme_presets.len(), 1);
        let restored_preset = &restored.appearance.theme_presets[0];
        assert_eq!(restored_preset.name, "Backup Theme");
        assert_eq!(restored_preset.primary_color, "#3EC6FF");
        assert_eq!(
            restored_preset.overrides.get("outline").map(String::as_str),
            Some("#AABBCC")
        );
        assert!((restored_preset.opacities.chips_opacity - 0.5).abs() < 1e-6);
        assert_eq!(restored.appearance.theme_builtin_overrides.len(), 1);
        assert_eq!(
            restored.appearance.theme_builtin_overrides[0].primary_color,
            "#FFCC00"
        );
        assert_eq!(
            restored
                .appearance
                .theme_overrides
                .get("surface_container_high")
                .map(String::as_str),
            Some("#112233")
        );
        assert_eq!(
            restored.appearance.theme_recent_colors,
            vec!["#112233".to_string(), "#445566".to_string()]
        );
    }

    fn seed_store(store: &Store) {
        store
            .set_setting(
                crate::settings::SETTINGS_JSON_KEY,
                r#"{"general":{"language":"en-US"},"playback":{"player_volume":0.75}}"#,
            )
            .unwrap();

        for (id, title) in [
            ("liked-a", "Liked A"),
            ("liked-b", "Liked B"),
            ("liked-c", "Liked C"),
        ] {
            store.set_liked(&track(id, title), true).unwrap();
        }
        for (id, title) in [("recent-a", "Recent A"), ("recent-b", "Recent B")] {
            store.add_recent(&track(id, title)).unwrap();
        }

        let road = store.create_playlist("Road Trip").unwrap();
        store
            .add_track_to_playlist(road, &track("r1", "Road One"))
            .unwrap();
        store
            .add_track_to_playlist(road, &track("r2", "Road Two"))
            .unwrap();
        let chill = store.create_playlist("Chill").unwrap();
        store
            .add_track_to_playlist(chill, &track("c1", "Chill One"))
            .unwrap();

        store
            .set_followed_artist(
                &FollowedArtist {
                    id: "artist-1".into(),
                    name: "Artist One".into(),
                    thumbnail: None,
                },
                true,
            )
            .unwrap();
        store
            .set_followed_artist(
                &FollowedArtist {
                    id: "artist-2".into(),
                    name: "Artist Two".into(),
                    thumbnail: Some("https://example.invalid/a2.jpg".into()),
                },
                true,
            )
            .unwrap();

        store
            .save_download(&DownloadRecord {
                track: track("dl-1", "Download One"),
                file_path: "/music/dl-1.m4a".into(),
                quality: "HIGH".into(),
                downloaded_at: 1_700_000_100,
            })
            .unwrap();
        store
            .save_download(&DownloadRecord {
                track: track("dl-2", "Download Two"),
                file_path: "/music/dl-2.m4a".into(),
                quality: "LOW".into(),
                downloaded_at: 1_700_000_000,
            })
            .unwrap();

        store.add_search_history("first query").unwrap();
        store.add_search_history("second query").unwrap();
    }

    fn sorted_ids<'a>(ids: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
        let mut out: Vec<&str> = ids.into_iter().collect();
        out.sort_unstable();
        out
    }

    #[test]
    fn crc32_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn backup_roundtrip_preserves_background_mirror_settings() {
        let dir = TestDir::new("backup-bg-mirror");
        let source = Store::open(&dir.join("source.db")).unwrap();
        let mut settings = crate::settings::AppSettings::default();
        settings.appearance.background_image = "C:/pics/wall.png".into();
        settings.appearance.background_fit = crate::settings::BackgroundFit::Tile;
        settings.appearance.background_scale = 1.6;
        settings.appearance.background_mirror_x = true;
        settings.appearance.background_mirror_y = true;
        settings.save(&source).unwrap();

        let backup_path = dir.join("backup.json");
        create_backup(&source, &backup_path).unwrap();

        let mut target = Store::open(&dir.join("target.db")).unwrap();
        target
            .set_setting(
                crate::settings::SETTINGS_JSON_KEY,
                r#"{"appearance":{"background_image":"C:/old.png"}}"#,
            )
            .unwrap();
        let restore = restore_backup(&mut target, &backup_path).unwrap();
        assert!(restore.settings_restored);
        let restored = crate::settings::AppSettings::load(&target);
        assert_eq!(restored.appearance.background_image, "C:/pics/wall.png");
        assert_eq!(
            restored.appearance.background_fit,
            crate::settings::BackgroundFit::Tile
        );
        assert_eq!(restored.appearance.background_scale, 1.6);
        assert!(restored.appearance.background_mirror_x);
        assert!(restored.appearance.background_mirror_y);

        // An older backup without the mirror fields restores with both toggles off.
        target
            .set_setting(
                crate::settings::SETTINGS_JSON_KEY,
                r#"{"appearance":{"background_image":"C:/pics/legacy.png"}}"#,
            )
            .unwrap();
        let legacy_backup = dir.join("backup-legacy.json");
        create_backup(&target, &legacy_backup).unwrap();
        let mut legacy_target = Store::open(&dir.join("legacy-target.db")).unwrap();
        restore_backup(&mut legacy_target, &legacy_backup).unwrap();
        let legacy = crate::settings::AppSettings::load(&legacy_target);
        assert_eq!(legacy.appearance.background_image, "C:/pics/legacy.png");
        assert!(!legacy.appearance.background_mirror_x);
        assert!(!legacy.appearance.background_mirror_y);
    }

    #[test]
    fn roundtrip_restores_all_accessible_data_and_overwrites_existing() {
        let dir = TestDir::new("roundtrip");
        let source = Store::open(&dir.join("source.db")).unwrap();
        seed_store(&source);

        let backup_path = dir.join("backup.json");
        let summary = create_backup(&source, &backup_path).unwrap();
        assert_eq!(summary.format_version, BACKUP_FORMAT_VERSION);
        assert_eq!(summary.counts.liked_tracks, 3);
        assert_eq!(summary.counts.recent_tracks, 2);
        assert_eq!(summary.counts.local_playlists, 2);
        assert_eq!(summary.counts.playlist_tracks, 3);
        assert_eq!(summary.counts.followed_artists, 2);
        assert_eq!(summary.counts.downloads, 2);
        assert_eq!(summary.counts.play_history, 0);
        assert_eq!(summary.counts.search_history, 2);
        assert!(!summary.queue_included);
        assert!(summary.checksum.starts_with(CHECKSUM_PREFIX));
        assert_eq!(
            std::fs::metadata(&backup_path).unwrap().len(),
            summary.bytes
        );
        assert!(temp_files_in(&dir.path).is_empty());
        drop(source);

        // Target store already has data that must be replaced.
        let mut target = Store::open(&dir.join("target.db")).unwrap();
        target
            .set_setting(crate::settings::SETTINGS_JSON_KEY, r#"{"old":true}"#)
            .unwrap();
        target
            .set_liked(&track("old-liked", "Old Liked"), true)
            .unwrap();
        target
            .add_recent(&track("old-recent", "Old Recent"))
            .unwrap();
        let old_playlist = target.create_playlist("Old Playlist").unwrap();
        target
            .add_track_to_playlist(old_playlist, &track("old-p", "Old P"))
            .unwrap();
        target
            .set_followed_artist(
                &FollowedArtist {
                    id: "old-artist".into(),
                    name: "Old Artist".into(),
                    thumbnail: None,
                },
                true,
            )
            .unwrap();
        target
            .save_download(&DownloadRecord {
                track: track("old-dl", "Old Download"),
                file_path: "/old".into(),
                quality: "LOW".into(),
                downloaded_at: 1,
            })
            .unwrap();
        target.add_search_history("old search").unwrap();

        let restore = restore_backup(&mut target, &backup_path).unwrap();
        assert_eq!(restore.format_version, BACKUP_FORMAT_VERSION);
        assert_eq!(restore.checksum, summary.checksum);
        assert!(restore.settings_restored);
        assert_eq!(restore.restored.liked_tracks, 3);
        assert_eq!(restore.restored.recent_tracks, 2);
        assert_eq!(restore.restored.local_playlists, 2);
        assert_eq!(restore.restored.playlist_tracks, 3);
        assert_eq!(restore.restored.followed_artists, 2);
        assert_eq!(restore.restored.downloads, 2);
        assert_eq!(restore.restored.play_history, 0);
        assert_eq!(restore.restored.search_history, 2);
        assert!(restore.queue.is_none());
        assert!(!restore.warnings.iter().any(|w| w.contains("queue")));

        assert_eq!(
            target
                .get_setting(crate::settings::SETTINGS_JSON_KEY)
                .as_deref(),
            Some(r#"{"general":{"language":"en-US"},"playback":{"player_volume":0.75}}"#)
        );

        let liked = target.liked_tracks(100).unwrap();
        assert_eq!(
            sorted_ids(liked.iter().map(|t| t.id.as_str())),
            vec!["liked-a", "liked-b", "liked-c"]
        );
        assert!(!target.is_liked("old-liked"));

        let recent = target.recent_tracks(100).unwrap();
        assert_eq!(
            sorted_ids(recent.iter().map(|t| t.id.as_str())),
            vec!["recent-a", "recent-b"]
        );

        // Playlist order and track order are deterministic and preserved.
        let playlists = target.local_playlists().unwrap();
        let names: Vec<&str> = playlists.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["Chill", "Road Trip"]);
        let road = playlists.iter().find(|p| p.name == "Road Trip").unwrap();
        let road_tracks: Vec<String> = target
            .local_playlist_tracks(road.id)
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(road_tracks, vec!["r1".to_string(), "r2".to_string()]);

        let followed = target.followed_artists(100).unwrap();
        assert_eq!(
            sorted_ids(followed.iter().map(|a| a.id.as_str())),
            vec!["artist-1", "artist-2"]
        );
        assert!(!target.is_followed_artist("old-artist"));

        // Downloads keep their original downloaded_at timestamps => exact order.
        let downloads = target.downloaded_tracks(100).unwrap();
        let dl_ids: Vec<&str> = downloads.iter().map(|d| d.track.id.as_str()).collect();
        assert_eq!(dl_ids, vec!["dl-1", "dl-2"]);
        assert_eq!(downloads[0].downloaded_at, 1_700_000_100);
        assert_eq!(downloads[0].file_path, "/music/dl-1.m4a");
        assert_eq!(downloads[1].quality, "LOW");
        assert!(!target.is_downloaded("old-dl"));

        let history: HashSet<String> = target.search_history(100).unwrap().into_iter().collect();
        assert!(history.contains("first query"));
        assert!(history.contains("second query"));
        assert!(!history.contains("old search"));
        drop(target);
    }

    #[test]
    fn queue_snapshot_is_backed_up_and_returned_on_restore() {
        let dir = TestDir::new("queue");
        let source = Store::open(&dir.join("source.db")).unwrap();
        seed_store(&source);
        let queue = PlaybackQueueState {
            queue: vec![track("q1", "Queue One"), track("q2", "Queue Two")],
            index: Some(1),
            position_secs: 42.5,
            shuffle: true,
            repeat_mode: "all".into(),
            ..Default::default()
        };
        let path = dir.join("with-queue.json");
        let summary = create_backup_with_queue(&source, &path, Some(&queue)).unwrap();
        assert!(summary.queue_included);
        drop(source);

        let mut target = Store::open(&dir.join("target.db")).unwrap();
        let restore = restore_backup(&mut target, &path).unwrap();
        let restored_queue = restore.queue.expect("queue snapshot returned");
        assert_eq!(restored_queue.queue.len(), 2);
        assert_eq!(restored_queue.queue[0].id, "q1");
        assert_eq!(restored_queue.index, Some(1));
        assert!((restored_queue.position_secs - 42.5).abs() < f64::EPSILON);
        assert!(restored_queue.shuffle);
        assert_eq!(restored_queue.repeat_mode, "all");
        assert!(restore
            .warnings
            .iter()
            .any(|warning| warning.contains("queue snapshot")));
        drop(target);
    }

    #[test]
    fn overwriting_existing_backup_is_atomic_and_leaves_no_temp_files() {
        let dir = TestDir::new("atomic");
        let store = Store::open(&dir.join("store.db")).unwrap();
        seed_store(&store);
        let path = dir.join("backup.json");

        let first = create_backup(&store, &path).unwrap();
        let first_contents = std::fs::read(&path).unwrap();
        assert!(temp_files_in(&dir.path).is_empty());

        store.set_liked(&track("liked-d", "Liked D"), true).unwrap();
        let second = create_backup(&store, &path).unwrap();
        let second_contents = std::fs::read(&path).unwrap();
        assert_ne!(first_contents, second_contents);
        assert_eq!(second.counts.liked_tracks, 4);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), second.bytes);
        assert!(temp_files_in(&dir.path).is_empty());
        // Old summary field remains sane; both archives are valid JSON.
        assert_ne!(first.checksum, second.checksum);
        let _: serde_json::Value = serde_json::from_slice(&second_contents).unwrap();
        drop(store);
    }

    #[test]
    fn failed_write_keeps_existing_file_and_cleans_temp_file() {
        let dir = TestDir::new("failed-write");
        let store = Store::open(&dir.join("store.db")).unwrap();
        seed_store(&store);

        // Target is an existing directory => rename must fail.
        let target_dir = dir.join("target-dir");
        std::fs::create_dir_all(&target_dir).unwrap();
        let marker = target_dir.join("marker.txt");
        std::fs::write(&marker, b"keep me").unwrap();

        let error = create_backup(&store, &target_dir).unwrap_err();
        assert!(!error.to_string().is_empty());
        assert!(target_dir.is_dir());
        assert_eq!(std::fs::read(&marker).unwrap(), b"keep me");
        assert!(
            temp_files_in(&dir.path).is_empty(),
            "temporary backup files leaked: {:?}",
            temp_files_in(&dir.path)
        );
        drop(store);
    }

    #[test]
    fn invalid_json_truncated_and_empty_archives_are_rejected_without_changes() {
        let dir = TestDir::new("invalid");
        let mut store = Store::open(&dir.join("store.db")).unwrap();
        store.set_liked(&track("keep", "Keep"), true).unwrap();
        store
            .set_setting(crate::settings::SETTINGS_JSON_KEY, r#"{"keep":1}"#)
            .unwrap();

        for (name, contents) in [
            ("garbage.json", b"definitely not json".as_slice()),
            ("empty.json", b"".as_slice()),
            (
                "truncated.json",
                br#"{"format":"wavora-backup","version":1"#.as_slice(),
            ),
            ("array.json", b"[]".as_slice()),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, contents).unwrap();
            let error = restore_backup(&mut store, &path).unwrap_err();
            let message = format!("{error:#}");
            assert!(
                message.contains("invalid backup") || message.contains("failed to read backup"),
                "unexpected error for {name}: {message}"
            );
            assert!(store.is_liked("keep"), "store mutated by {name}");
            assert_eq!(
                store
                    .get_setting(crate::settings::SETTINGS_JSON_KEY)
                    .as_deref(),
                Some(r#"{"keep":1}"#)
            );
        }

        let missing = dir.join("does-not-exist.json");
        let error = restore_backup(&mut store, &missing).unwrap_err();
        assert!(format!("{error:#}").contains("failed to open backup"));
        drop(store);
    }

    #[test]
    fn legacy_zip_magic_is_detected_with_clear_error() {
        let dir = TestDir::new("legacy-zip");
        let mut store = Store::open(&dir.join("store.db")).unwrap();
        store.set_liked(&track("keep", "Keep"), true).unwrap();

        let zip_path = dir.join("aira_backup_legacy.zip");
        // Minimal bytes with a ZIP local-file-header magic; enough to detect the format.
        std::fs::write(&zip_path, b"PK\x03\x04legacy zip payload").unwrap();
        let error = restore_backup(&mut store, &zip_path).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("legacy Aira ZIP backup is not supported"),
            "{message}"
        );
        assert!(message.contains("ZIP"), "{message}");
        assert!(store.is_liked("keep"));

        let empty_zip = dir.join("empty.zip");
        std::fs::write(&empty_zip, b"PK\x05\x06").unwrap();
        let error = restore_backup(&mut store, &empty_zip).unwrap_err();
        assert!(format!("{error:#}").contains("legacy Aira ZIP backup is not supported"));
        drop(store);
    }

    #[test]
    fn version_and_format_are_validated() {
        let dir = TestDir::new("version");
        let store = Store::open(&dir.join("source.db")).unwrap();
        seed_store(&store);
        let path = dir.join("good.json");
        create_backup(&store, &path).unwrap();
        let good: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        drop(store);

        let mut target = Store::open(&dir.join("target.db")).unwrap();
        target.set_liked(&track("keep", "Keep"), true).unwrap();

        // Newer version.
        let mut newer = good.clone();
        newer["version"] = serde_json::json!(BACKUP_FORMAT_VERSION + 1);
        let newer_path = dir.join("newer.json");
        std::fs::write(&newer_path, serde_json::to_vec(&newer).unwrap()).unwrap();
        let error = restore_backup(&mut target, &newer_path).unwrap_err();
        assert!(format!("{error:#}").contains("unsupported backup version"));
        assert!(target.is_liked("keep"));

        // Version 0.
        let mut zero = good.clone();
        zero["version"] = serde_json::json!(0);
        let zero_path = dir.join("zero.json");
        std::fs::write(&zero_path, serde_json::to_vec(&zero).unwrap()).unwrap();
        let error = restore_backup(&mut target, &zero_path).unwrap_err();
        assert!(format!("{error:#}").contains("version 0 is not valid"));
        assert!(target.is_liked("keep"));

        // Wrong format id.
        let mut wrong_format = good.clone();
        wrong_format["format"] = serde_json::json!("something-else");
        let wrong_path = dir.join("wrong-format.json");
        std::fs::write(&wrong_path, serde_json::to_vec(&wrong_format).unwrap()).unwrap();
        let error = restore_backup(&mut target, &wrong_path).unwrap_err();
        assert!(format!("{error:#}").contains("unsupported format"));
        assert!(target.is_liked("keep"));
        drop(target);
    }

    #[test]
    fn tampered_data_fails_checksum_before_mutation() {
        let dir = TestDir::new("checksum");
        let store = Store::open(&dir.join("source.db")).unwrap();
        seed_store(&store);
        let path = dir.join("good.json");
        create_backup(&store, &path).unwrap();
        let mut envelope: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        drop(store);

        envelope["data"]["liked_tracks"][0]["title"] = serde_json::json!("Tampered");
        let tampered_path = dir.join("tampered.json");
        std::fs::write(&tampered_path, serde_json::to_vec(&envelope).unwrap()).unwrap();

        let mut target = Store::open(&dir.join("target.db")).unwrap();
        target.set_liked(&track("keep", "Keep"), true).unwrap();
        target
            .add_recent(&track("keep-recent", "Keep Recent"))
            .unwrap();
        let playlist = target.create_playlist("Keep Playlist").unwrap();
        target
            .add_track_to_playlist(playlist, &track("keep-track", "Keep Track"))
            .unwrap();

        let error = restore_backup(&mut target, &tampered_path).unwrap_err();
        assert!(format!("{error:#}").contains("checksum mismatch"));
        assert!(target.is_liked("keep"));
        assert!(target
            .recent_tracks(10)
            .unwrap()
            .iter()
            .any(|t| t.id == "keep-recent"));
        assert!(target
            .local_playlists()
            .unwrap()
            .iter()
            .any(|p| p.name == "Keep Playlist"));
        drop(target);
    }

    #[test]
    fn structurally_invalid_data_with_valid_checksum_is_rejected_before_mutation() {
        let dir = TestDir::new("validation");
        let mut target = Store::open(&dir.join("target.db")).unwrap();
        target.set_liked(&track("keep", "Keep"), true).unwrap();
        target
            .set_setting(crate::settings::SETTINGS_JSON_KEY, r#"{"keep":1}"#)
            .unwrap();

        // Empty playlist name.
        let bad_playlist = BackupData {
            local_playlists: vec![BackupPlaylist {
                source_id: None,
                name: "   ".into(),
                tracks: vec![track("t1", "Track")],
            }],
            ..Default::default()
        };
        let (bytes, _) = encode_backup(&bad_playlist, now_secs()).unwrap();
        let path = dir.join("bad-playlist.json");
        std::fs::write(&path, bytes).unwrap();
        let error = restore_backup(&mut target, &path).unwrap_err();
        assert!(format!("{error:#}").contains("empty name"));
        assert!(target.is_liked("keep"));
        assert_eq!(
            target
                .get_setting(crate::settings::SETTINGS_JSON_KEY)
                .as_deref(),
            Some(r#"{"keep":1}"#)
        );

        // Duplicate track inside one playlist.
        let duplicate_tracks = BackupData {
            local_playlists: vec![BackupPlaylist {
                source_id: None,
                name: "Dup".into(),
                tracks: vec![track("dup", "One"), track("dup", "Two")],
            }],
            ..Default::default()
        };
        let (bytes, _) = encode_backup(&duplicate_tracks, now_secs()).unwrap();
        let path = dir.join("dup-tracks.json");
        std::fs::write(&path, bytes).unwrap();
        let error = restore_backup(&mut target, &path).unwrap_err();
        assert!(format!("{error:#}").contains("duplicate track"));
        assert!(target.is_liked("keep"));

        // Empty video id.
        let bad_track = BackupData {
            liked_tracks: vec![Track {
                id: "   ".into(),
                title: "No Id".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let (bytes, _) = encode_backup(&bad_track, now_secs()).unwrap();
        let path = dir.join("bad-track.json");
        std::fs::write(&path, bytes).unwrap();
        let error = restore_backup(&mut target, &path).unwrap_err();
        assert!(format!("{error:#}").contains("empty video id"));
        assert!(target.is_liked("keep"));

        // Non-object settings.
        let bad_settings = BackupData {
            settings: Some(serde_json::json!([1, 2, 3])),
            ..Default::default()
        };
        let (bytes, _) = encode_backup(&bad_settings, now_secs()).unwrap();
        let path = dir.join("bad-settings.json");
        std::fs::write(&path, bytes).unwrap();
        let error = restore_backup(&mut target, &path).unwrap_err();
        assert!(format!("{error:#}").contains("settings must be a JSON object"));
        assert!(target.is_liked("keep"));
        drop(target);
    }

    #[test]
    fn play_history_roundtrips_and_restore_clears_stale_history_and_lyrics_cache() {
        let dir = TestDir::new("play-history");
        let source = Store::open(&dir.join("source.db")).unwrap();
        source
            .insert_play_history_entry(&track("h1", "History One"), 1_700_000_100, 42_000)
            .unwrap();
        source
            .insert_play_history_entry(&track("h2", "History Two"), 1_700_000_000, 0)
            .unwrap();
        let collected = collect_backup_data(&source).unwrap();
        assert_eq!(collected.play_history.len(), 2);
        assert_eq!(collected.play_history[0].track.id, "h1");
        assert_eq!(collected.play_history[0].played_at, 1_700_000_100);
        assert_eq!(collected.play_history[0].played_ms, 42_000);

        let path = dir.join("history.json");
        let summary = create_backup(&source, &path).unwrap();
        assert_eq!(summary.counts.play_history, 2);
        drop(source);

        let mut store = Store::open(&dir.join("store.db")).unwrap();
        store
            .insert_play_history_entry(&track("stale", "Stale History"), 1_700_000_050, 999)
            .unwrap();
        store
            .add_recent(&track("stale-recent", "Stale Recent"))
            .unwrap();
        store
            .cache_lyrics("h1", "lrclib", "stale cached lyrics", Some("LRC"), "")
            .unwrap();
        store
            .cache_lyrics(
                "other",
                "youtube",
                "stale other lyrics",
                Some("YOUTUBE"),
                "",
            )
            .unwrap();

        let restore = restore_backup(&mut store, &path).unwrap();
        assert_eq!(restore.restored.play_history, 2);
        assert!(!restore
            .warnings
            .iter()
            .any(|warning| warning.contains("play-history")));

        let entries = store.play_history_entries(100).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0.id, "h1");
        assert_eq!(entries[0].1, 1_700_000_100);
        assert_eq!(entries[0].2, 42_000);
        assert_eq!(entries[1].0.id, "h2");
        assert_eq!(entries[1].1, 1_700_000_000);
        assert_eq!(entries[1].2, 0);
        assert!(store.recent_tracks(100).unwrap().is_empty());
        assert!(store.cached_lyrics("h1", "lrclib").unwrap().is_none());
        assert!(store.cached_lyrics("other", "youtube").unwrap().is_none());
        drop(store);
    }

    #[test]
    fn backup_of_empty_store_roundtrips() {
        let dir = TestDir::new("empty");
        let store = Store::open(&dir.join("empty.db")).unwrap();
        let path = dir.join("empty-backup.json");
        let summary = create_backup(&store, &path).unwrap();
        assert_eq!(summary.counts, BackupCounts::default());
        drop(store);

        let mut target = Store::open(&dir.join("target.db")).unwrap();
        target.set_liked(&track("old", "Old"), true).unwrap();
        let restore = restore_backup(&mut target, &path).unwrap();
        assert_eq!(restore.restored, BackupCounts::default());
        assert!(target.liked_tracks(10).unwrap().is_empty());
        assert!(target.local_playlists().unwrap().is_empty());
        drop(target);
    }

    #[test]
    fn backup_file_is_valid_envelope_json() {
        let dir = TestDir::new("envelope");
        let store = Store::open(&dir.join("store.db")).unwrap();
        seed_store(&store);
        let path = dir.join("backup.json");
        let summary = create_backup(&store, &path).unwrap();
        let envelope: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(envelope["format"], BACKUP_FORMAT);
        assert_eq!(envelope["version"], BACKUP_FORMAT_VERSION);
        assert_eq!(envelope["checksum"], summary.checksum);
        assert!(envelope["created_at"].as_i64().unwrap() > 0);
        assert_eq!(envelope["app_version"], env!("CARGO_PKG_VERSION"));
        assert!(envelope["data"]["liked_tracks"].is_array());
        assert_eq!(
            envelope["data"]["liked_tracks"].as_array().unwrap().len(),
            3
        );
        drop(store);
    }

    #[test]
    fn backup_downloaded_preference_controls_download_records() {
        let dir = TestDir::new("backup-downloaded-pref");
        let source = Store::open(&dir.join("source.db")).unwrap();
        seed_store(&source);
        assert_eq!(source.downloaded_tracks(100).unwrap().len(), 2);

        let without = dir.path.join("without.json");
        let summary =
            create_backup_with_queue_and_downloads(&source, &without, None, false).unwrap();
        assert_eq!(summary.counts.downloads, 0);

        let mut target = Store::open(&dir.join("target.db")).unwrap();
        seed_store(&target);
        let restored = restore_backup(&mut target, &without).unwrap();
        assert_eq!(restored.restored.downloads, 0);
        assert!(target.downloaded_tracks(100).unwrap().is_empty());

        let with = dir.path.join("with.json");
        let summary = create_backup_with_queue_and_downloads(&source, &with, None, true).unwrap();
        assert_eq!(summary.counts.downloads, 2);
        let restored = restore_backup(&mut target, &with).unwrap();
        assert_eq!(restored.restored.downloads, 2);
    }

    #[test]
    fn disliked_tracks_roundtrip_and_restore_clears_stale_ratings() {
        let dir = TestDir::new("dislikes");
        let source = Store::open(&dir.join("source.db")).unwrap();
        source
            .set_rating(&track("liked-1", "Liked"), LikeStatus::Like)
            .unwrap();
        source
            .set_rating(&track("disliked-1", "Disliked"), LikeStatus::Dislike)
            .unwrap();
        let path = dir.join("ratings.json");
        let summary = create_backup(&source, &path).unwrap();
        assert_eq!(summary.counts.liked_tracks, 1);
        assert_eq!(summary.counts.disliked_tracks, 1);

        let mut target = Store::open(&dir.join("target.db")).unwrap();
        target
            .set_rating(&track("old-liked", "Old Liked"), LikeStatus::Like)
            .unwrap();
        target
            .set_rating(&track("old-disliked", "Old Disliked"), LikeStatus::Dislike)
            .unwrap();
        let restored = restore_backup(&mut target, &path).unwrap();
        assert_eq!(restored.restored.liked_tracks, 1);
        assert_eq!(restored.restored.disliked_tracks, 1);
        assert!(!target.is_liked("old-liked"));
        assert!(!target.is_disliked("old-disliked"));
        assert!(target.is_liked("liked-1"));
        assert!(target.is_disliked("disliked-1"));
        assert!(!target.is_liked("disliked-1"));
    }
}
