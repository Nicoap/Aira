#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio_visualizer;
mod background;
mod browser_login;
mod eyedropper;
mod localization;
mod media_session;
mod notifications;
mod playback_effects;
mod playback_log;
mod platform_win;
mod remix;
mod scrobbling;
mod track_credits;
mod video_surface;
mod wallpaper_clip;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use aira_core::backup::{auto_backup_due, auto_backup_file_path, prune_auto_backups};
use aira_core::catalog::card_from_track;
use aira_core::discord::{
    DiscordActivity, DiscordRpc, DiscordRpcSettings, DEFAULT_APPLICATION_ID,
};
use aira_core::scrobble::{
    is_scrobble_eligible, LastFmClient, ListenBrainzClient, ScrobbleManager, ScrobbleSettings,
    ScrobbleTrack,
};
use aira_core::models::{
    DetailPage, DownloadRecord, ExploreFeed, ExploreShortcut, FollowedArtist, GenreItem, GenrePage, GoogleAccount,
    LocalPlaylistSummary, LyricsData, MoreAlbumsPage, PlaybackQueueState, PlaylistPage,
    RemoteAction, RemoteCollection, RemoteTargetKind, SearchResults,
};
use aira_core::lyrics::{
    is_timed_document, load_cached_with_source, parse_for_provider, save_cached_with_source,
    translated_caption_url, LyricsDocument, LyricsProviderId, LyricsService,
};
use aira_core::network;
use aira_core::ratings::{self, AccountProfileInfo};
use aira_core::sponsorblock::{fetch_skip_segments, SkipAction, SkipSegment, SkipTracker};
use aira_core::settings::{
    AudioQuality, AutoBackupFrequency, CustomThemePreset, LocalPlaylistFilter, LyricsProvider,
    PinnedLibraryItem, ProxyType, RepeatMode as SettingsRepeatMode, SettingsLoadStatus,
    ThemeOpacities, UpdateChannel, VideoQuality, Wallpaper, WallpaperMediaKind,
};
#[cfg(test)]
use aira_core::settings::ThemeOverride;
use aira_core::theme::{
    builtin_preset_input, export_theme_preset_json, find_theme_preset, import_theme_preset_json,
    is_overridable_theme_token, theme_contrast_warnings, theme_token_color,
    theme_token_def, Rgba, Theme, ThemeInput, ThemeTokenGroup, THEME_TOKEN_GROUPS,
    WAVORA_THEME_PRESETS,
};
use aira_core::{
    app_data_dir, create_backup_with_queue_and_downloads, download_to_file_cancellable,
    generate_genre_mix, generate_local_mix, is_cancel_error, restore_backup, AppSettings, Card,
    CardKind, Catalog, HomeFeed, LikeStatus, ResolvedMedia, SongInfo, Store, Track,
};
use aira_player::MpvPlayer;
use aira_ui::visualizer::{self, VisualFrame, VisualizerSensitivity, VisualizerStyle};
use aira_ui::wave::{BarMetrics, WaveClock};
use aira_ui::{
    AccountItem, AppWindow, CardItem, CheckOption, DialogOption, GenreChip, HomeRowItem, IslandWindow,
    LyricLineItem, LyricWordItem, PinnedItem, RecentColor, RemixEffectItem, ThemePresetCard,
    ThemeTokenRow, TrayPopupWindow, WallpaperItem,
};
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel,
};

const COVER_SIZE: u32 = 180;
/// Track rows display 44 px artwork (66 px at 150% scaling); 72 px keeps them crisp while
/// cutting decoded cover memory and decode work by ~43% versus the old 96 px buffers.
const ROW_COVER_SIZE: u32 = 72;
const NOW_COVER_SIZE: u32 = 360;
const DETAIL_COVER_SIZE: u32 = 320;
/// Decoded artwork kept in memory before LRU eviction starts (old hard clear was at >400).
const IMAGE_CACHE_MAX_ENTRIES: usize = 400;
/// Default decoded-artwork byte budget when the legacy unlimited setting (-1) is active.
const DEFAULT_IMAGE_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Cover fetch worker threads; old single/dual worker serialized large home/search bursts.
const IMAGE_WORKER_THREADS: usize = 6;
/// Transient image fetch attempts per URL (covers network resets and flaky thumbnail CDNs).
const IMAGE_MAX_ATTEMPTS: u32 = 3;
const AUTHOR_THUMB_SIZE: u32 = 176;
/// Maximum in-place genre/browse overlay shelves; the paginated base Home grows dynamically.
const MAX_HOME_ROWS: usize = 30;
/// Decoded artwork events drained per UI tick; keeps bursts from blocking input/render.
const IMAGE_EVENTS_PER_TICK: usize = 16;
/// Maximum UI-thread time spent applying artwork events per 100 ms tick.
const IMAGE_EVENT_BUDGET_MS: u64 = 6;
/// Priority given to visible queue-row covers in the image worker queue: below the
/// now-playing/detail cover (0), alongside backdrop/avatar art (1) and ahead of general
/// card shelves (2).
const QUEUE_VISIBLE_COVER_PRIORITY: u8 = 1;

/// How `build_cards` should populate covers while rebuilding a card list model.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CoverFetch {
    /// No artwork at all (hidden list).
    None,
    /// Keep only already-decoded cache hits, never enqueue network work.
    CacheOnly,
    /// Resolve cache hits and enqueue missing covers for download.
    Request,
}

fn model_rc<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(v)))
}

fn media_load_ready(confirmed: Option<(u64, Instant)>, seq: u64, loaded: Option<Instant>, blocked: bool) -> bool {
    !blocked && loaded.is_some_and(|at| confirmed == Some((seq, at)))
}

/// Allocate the next sequence number for an async request. Responses carrying an older
/// sequence number are stale and must be ignored by their event handler.
fn next_request_seq(counter: &mut u64) -> u64 {
    *counter = counter.wrapping_add(1);
    *counter
}

fn is_current_request(current: u64, seq: u64) -> bool {
    current == seq
}

/// Parse keys like `home-row3` / `home-overlay-row2` into a zero-based row index.
fn parse_numbered_row_key(list: &str, prefix: &str, max: usize) -> Option<usize> {
    let n: usize = list.strip_prefix(prefix)?.parse().ok()?;
    if (1..=max).contains(&n) {
        Some(n - 1)
    } else {
        None
    }
}

/// Stable id linking the Now Playing UI (`root.now-track-id`) and queue rows.
fn now_track_id_for(track_id: &str) -> String {
    format!("track:{track_id}")
}

/// Current-row highlight condition shared with Slint (`item.id == root.now-track-id`).
#[cfg(test)]
fn now_track_id_matches(now_track_id: &str, track_id: &str) -> bool {
    now_track_id == now_track_id_for(track_id)
}

/// Rating flags shown by rows/queues for a track (`Like`, `Dislike`, `None`).
fn track_rating_flags(store: &Store, track_id: &str) -> (bool, bool) {
    (store.is_liked(track_id), store.is_disliked(track_id))
}

fn rating_flags_from_map(
    ratings: &HashMap<String, LikeStatus>,
    track_id: &str,
) -> (bool, bool) {
    match ratings.get(track_id).copied().unwrap_or(LikeStatus::None) {
        LikeStatus::Like => (true, false),
        LikeStatus::Dislike => (false, true),
        LikeStatus::None => (false, false),
    }
}

/// Playback speed bounds shared by the speed/pitch sheet (old sheet clamps 0.2x–2.0x in 0.1 steps).
const MIN_PLAYBACK_SPEED: f32 = 0.2;
const MAX_PLAYBACK_SPEED: f32 = 2.0;

/// Apply a 0.1x step to the persisted playback speed, clamped to 0.2x..2.0x.
fn adjusted_playback_speed(current: f32, delta: f32) -> f32 {
    let current = if current.is_finite() {
        current.clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED)
    } else {
        1.0
    };
    let current_tenths = (current * 10.0).round() as i32;
    let delta_tenths = (delta * 10.0).round() as i32;
    let min_tenths = (MIN_PLAYBACK_SPEED * 10.0).round() as i32;
    let max_tenths = (MAX_PLAYBACK_SPEED * 10.0).round() as i32;
    (current_tenths.saturating_add(delta_tenths).clamp(min_tenths, max_tenths) as f32) / 10.0
}

/// Format the playback speed for the UI (`x1.0`, `x1.3`, ...).
fn playback_speed_label(speed: f32) -> String {
    let speed = if speed.is_finite() {
        speed.clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED)
    } else {
        1.0
    };
    format!("x{speed:.1}")
}

/// Map a normalized 0..1 speed slider position onto the persisted base speed (0.2x..2.0x,
/// quantised to 0.05x steps so the value stays readable and matches the stepper's 0.1x steps).
fn playback_speed_from_unit(value: f32) -> f32 {
    let v = if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let raw = MIN_PLAYBACK_SPEED + v * (MAX_PLAYBACK_SPEED - MIN_PLAYBACK_SPEED);
    ((raw * 20.0).round() / 20.0).clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED)
}

/// Apply a whole-semitone pitch step, clamped to -12..+12.
fn adjusted_pitch_semitones(current: i32, delta: i32) -> i32 {
    current.saturating_add(delta).clamp(-12, 12)
}

/// New ordered video ids after moving one track of a local playlist one slot.
fn reordered_playlist_ids(tracks: &[Track], from: usize, to: usize) -> Option<Vec<String>> {
    if from >= tracks.len() || to >= tracks.len() || from == to {
        return None;
    }
    let mut ids: Vec<String> = tracks.iter().map(|t| t.id.clone()).collect();
    ids.swap(from, to);
    Some(ids)
}

/// Local "Suggest" for a local playlist: prefers a seeded local mix and falls back to
/// liked/recent/downloaded tracks, excluding what is already in the playlist.
fn suggested_tracks_for_playlist(
    store: &Store,
    existing_ids: &HashSet<String>,
    seed: u64,
    limit: usize,
) -> Vec<Track> {
    if limit == 0 {
        return Vec::new();
    }
    let mut seen = existing_ids.clone();
    let mut out = Vec::new();
    let mix_limit = limit
        .saturating_add(existing_ids.len())
        .saturating_add(8);
    for track in generate_local_mix(store, seed, mix_limit) {
        if out.len() >= limit {
            break;
        }
        if seen.insert(track.id.clone()) {
            out.push(track);
        }
    }
    if out.len() < limit {
        let mut fallback = store.liked_tracks(100).unwrap_or_default();
        fallback.extend(store.recent_tracks(100).unwrap_or_default());
        fallback.extend(
            store
                .downloaded_tracks(100)
                .unwrap_or_default()
                .into_iter()
                .map(|record| record.track),
        );
        for track in fallback {
            if out.len() >= limit {
                break;
            }
            if !store.is_disliked(&track.id) && seen.insert(track.id.clone()) {
                out.push(track);
            }
        }
    }
    out
}

/// Proxy-aware HTTP client used by `Catalog::http` (TV player JS, ratings, account profile).
fn build_catalog_http_client(settings: &AppSettings) -> anyhow::Result<reqwest::Client> {
    let builder = network::client_builder(&settings.network)?;
    Ok(builder.build()?)
}

/// Apply proxy HTTP client and saved browser cookie to a catalog. Shared by startup and
/// `rebuild_catalog()` so language/country/proxy changes never drop either one.
fn configure_catalog_network(catalog: &mut Catalog, settings: &AppSettings) {
    match build_catalog_http_client(settings) {
        Ok(client) => catalog.set_http_client(client),
        Err(e) => eprintln!(
            "[network] failed to build proxy HTTP client: {e:#}; using default client"
        ),
    }
    catalog.set_direct_stream(settings.network.direct_stream_enabled);
    catalog.set_page_id_override(&settings.account.page_id);
    let cookie = settings.account.cookie.trim();
    if !cookie.is_empty() {
        catalog.prime_auth_cookie(cookie);
    }
}

/// Explicit-content filter shared by playback start and prefetch. The scraper `Track` model has
/// no explicit flag, so this uses title/album markers (best effort, documented).
/// `playback.save_state_of_playback` gates restoring shuffle/repeat from saved settings.
fn restored_playback_state(
    save_state: bool,
    shuffle: bool,
    repeat: SettingsRepeatMode,
) -> (bool, SettingsRepeatMode) {
    if save_state {
        (shuffle, repeat)
    } else {
        (false, SettingsRepeatMode::Off)
    }
}

/// Browser-style Back transition: pop the back stack (falling back to `back_page`) and move the
/// current page onto the forward stack. Returns the page to activate, or `None` when already at
/// the fallback with an empty back stack.
fn history_back_step(
    page_stack: &mut Vec<String>,
    forward_stack: &mut Vec<String>,
    current: &str,
    back_page: &str,
) -> Option<String> {
    let target = match page_stack.pop() {
        Some(target) => target,
        None => {
            if back_page == current {
                return None;
            }
            back_page.to_string()
        }
    };
    forward_stack.push(current.to_string());
    Some(target)
}

/// Browser-style Forward transition: undo a Back step and push the current page onto the back
/// stack so repeated Back/Forward cycles stay symmetric.
fn history_forward_step(
    page_stack: &mut Vec<String>,
    forward_stack: &mut Vec<String>,
    current: &str,
) -> Option<String> {
    let target = forward_stack.pop()?;
    page_stack.push(current.to_string());
    Some(target)
}

/// A stream that has never started producing playback is retried as a load stall after 8s.
/// Once mpv has actually started playing, reaching EOF resets `time-pos` to 0 and makes the
/// player idle; treating that idle state as an initial load stall would replay the finished
/// track instead of letting the end-of-track handler advance the queue.
fn should_retry_initial_load_stall(
    playback_started: bool,
    load_elapsed: f64,
    idle: bool,
    paused: bool,
) -> bool {
    // A resumed stream may freeze at a nonzero start offset before its first frame.
    !playback_started && load_elapsed > VIDEO_RECOVERY_LOAD_GRACE_SECS && idle && !paused
}

/// Total stream attempts per track, including its initial resolve/load.
const VIDEO_RECOVERY_MAX_ATTEMPTS: u32 = 3;
/// An EOF/idle stop while at least this much of a known-duration track is still ahead is
/// treated as a premature interruption, not as the real end of the track.
const PREMATURE_EOF_MIN_REMAINING_SECS: f64 = 3.0;
/// Grace period after a recovery reload before an idle mpv is treated as a failed reload.
const VIDEO_RECOVERY_LOAD_GRACE_SECS: f64 = 8.0;
/// Upper bound for one fresh stream resolve during recovery so a hung CDN cannot stall resume.
const VIDEO_RECOVERY_RESOLVE_TIMEOUT_SECS: u64 = 14;
/// Prefetched media older than this is discarded instead of used, because provisional stream
/// URLs can expire or become stale while queued. A miss simply resolves fresh.
const PRELOADED_STREAM_MAX_AGE: Duration = Duration::from_secs(8 * 60);

/// Backoff before recovery attempt `attempt` (0-based): 250 ms, 800 ms, 2 s.
fn video_recovery_backoff_ms(attempt: u32) -> u64 {
    match attempt {
        0 => 250,
        1 => 800,
        _ => 2_000,
    }
}

/// First recovery attempt re-requests the video stream; later attempts fall back to the
/// audio-only stream so the same track keeps playing at the same position.
fn video_recovery_include_video(attempt: u32, originally_wants_video: bool) -> bool {
    originally_wants_video && attempt == 0
}

/// Detect an abrupt mid-track stop: mpv reports EOF or goes idle while the known duration
/// still has a substantial tail remaining (expired stream URL / HTTP 403 / HLS segment
/// failure / decoder error often surfaces as early EOF with time reset to 0).
/// Returns the playback position (seconds) to resume from, or `None` for a true track end.
fn video_playback_ended_prematurely(
    _video_playback: bool,
    playback_started: bool,
    paused: bool,
    eof_or_idle: bool,
    last_playing_secs: f64,
    reported_time_secs: f64,
    duration_secs: f64,
) -> Option<f64> {
    if !playback_started || paused || !eof_or_idle {
        return None;
    }
    if !duration_secs.is_finite() || duration_secs <= PREMATURE_EOF_MIN_REMAINING_SECS {
        return None;
    }
    let last = if last_playing_secs.is_finite() {
        last_playing_secs.max(0.0)
    } else {
        0.0
    };
    let reported = if reported_time_secs.is_finite() {
        reported_time_secs.max(0.0)
    } else {
        0.0
    };
    // Normal playback reports the current position; a load/network error resets time-pos to
    // 0 before mpv goes idle, so fall back to the last position observed while playing.
    let position = if reported >= 0.5 { reported } else { last }.min(duration_secs);
    if duration_secs - position < PREMATURE_EOF_MIN_REMAINING_SECS {
        return None;
    }
    Some(position)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VideoRecoveryPhase {
    /// Backoff timer running before the next fresh resolve.
    WaitingToResolve,
    /// Fresh URL resolve is in flight for `attempt`.
    Resolving,
    /// Fresh media was loaded into mpv; waiting for playback to reach the resume position.
    Reloading,
}

/// Initial-load and mid-track recovery state. Track metadata and the resume position
/// survive retries; exhausting the budget surfaces an error and visits the next eligible track.
#[derive(Clone, Debug)]
struct VideoRecoveryState {
    track_id: String,
    title: String,
    position_secs: f64,
    attempt: u32,
    phase: VideoRecoveryPhase,
    next_action_at: Instant,
    reloaded_at: Option<Instant>,
    audio_only_fallback: bool,
    video_requested: bool,
    progress_from: Option<f64>,
    corrective_seek_sent: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum RecoveryReloadAction {
    Wait,
    Observe(f64),
    Seek,
    Resumed,
    Retry,
}

fn next_recovery_attempt(attempt: u32) -> Option<u32> {
    attempt.checked_add(1).filter(|&next| next < VIDEO_RECOVERY_MAX_ATTEMPTS)
}

fn playback_result_is_current(
    current_seq: u64,
    result_seq: u64,
    current_track_id: Option<&str>,
    result_track_id: &str,
) -> bool {
    current_seq == result_seq && current_track_id == Some(result_track_id)
}

#[derive(Default)]
struct PlaybackFailureTraversal {
    failed: HashSet<String>,
    /// Freeze the eligible set on the first failure: concurrent playlist prefetch must
    /// not extend an all-failing traversal indefinitely.
    queue_ids: Option<HashSet<String>>,
}

impl PlaybackFailureTraversal {
    fn record_failure(&mut self, track_id: &str, queue_ids: impl Iterator<Item = String>) {
        if self.queue_ids.is_none() {
            self.queue_ids = Some(queue_ids.collect());
        }
        self.failed.insert(track_id.to_string());
    }

    fn eligible(&self, track_id: &str) -> bool {
        self.queue_ids.as_ref().map(|ids| ids.contains(track_id)).unwrap_or(false)
            && !self.failed.contains(track_id)
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

impl VideoRecoveryState {
    fn matches_result(&self, track_id: &str, attempt: u32) -> bool {
        self.track_id == track_id
            && self.attempt == attempt
            && self.phase == VideoRecoveryPhase::Resolving
    }

    /// A non-idle flag alone is not proof of recovery: require actual clock progress.
    /// The absolute deadline also bounds frozen buffering and repeated ineffective seeks.
    fn reload_action(&self, elapsed: f64, playing: bool, time: f64) -> RecoveryReloadAction {
        if playing && time.is_finite() && time + 2.5 >= self.position_secs {
            if self.progress_from.map(|from| time > from + 0.05).unwrap_or(false) {
                return RecoveryReloadAction::Resumed;
            }
            if elapsed >= VIDEO_RECOVERY_LOAD_GRACE_SECS {
                return RecoveryReloadAction::Retry;
            }
            if self.progress_from.is_none() {
                return RecoveryReloadAction::Observe(time);
            }
        } else if elapsed >= VIDEO_RECOVERY_LOAD_GRACE_SECS {
            return RecoveryReloadAction::Retry;
        } else if playing && time + 2.5 < self.position_secs && elapsed >= 1.0
            && !self.corrective_seek_sent
        {
            return RecoveryReloadAction::Seek;
        }
        RecoveryReloadAction::Wait
    }
}

fn interrupted_position(time: f64, last_position: f64) -> f64 {
    if time > 0.5 { time } else { last_position }
}

fn idle_at_track_end(time: f64, last_position: f64, duration: f64) -> bool {
    duration > 0.5 && duration - interrupted_position(time, last_position)
        < PREMATURE_EOF_MIN_REMAINING_SECS.min(duration * 0.5)
}

/// Unknown-duration EOF cannot safely be distinguished from a genuine end. Non-EOF
/// idle/frozen playback can still be recovered without guessing a duration.
fn playback_stall_candidate(
    started: bool,
    paused: bool,
    eof: bool,
    ended: bool,
    seeking: bool,
    time: f64,
    previous_time: f64,
    last_position: f64,
    duration: f64,
) -> bool {
    started && !paused && !eof && !ended && !seeking
        && !idle_at_track_end(time, last_position, duration)
        && (time - previous_time).abs() < 0.001
}

/// Non-destructive stream resolution / failure tracking for the current playback
/// attempt. Kept separate from the Slint callbacks so the retry behavior is
/// deterministic in unit tests:
/// - a failed resolve leaves the current track and mini-player metadata visible
///   (callers must not clear `now-track-id`), while `error_key` records the status;
/// - the resolving flag lets the caller cancel in-flight work on manual pause;
/// - the next play/pause after a failure starts a fresh resolve;
/// - a final failure stays visible and retryable if no eligible queued track remains.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PlaybackAttemptState {
    resolving: bool,
    error_key: Option<String>,
}

impl PlaybackAttemptState {
    fn begin_resolve(&mut self) {
        self.resolving = true;
        self.error_key = None;
    }

    fn resolved_playing(&mut self) {
        self.resolving = false;
        self.error_key = None;
    }

    fn failed(&mut self, message_key: &str) {
        self.resolving = false;
        self.error_key = Some(message_key.to_string());
    }

    fn reset(&mut self) {
        self.resolving = false;
        self.error_key = None;
    }

    fn ignores_toggle(&self) -> bool {
        self.resolving
    }
}

/// The bottom MiniPlayerBar visibility predicate mirrors `now-title != "" &&
/// now-track-id != ""` in app.slint. Keeping the id derived from the current
/// track on resolution failure is what keeps the bar visible and retryable.
fn retained_now_track_id(current_track: Option<&Track>) -> String {
    current_track
        .map(|track| now_track_id_for(&track.id))
        .unwrap_or_default()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LyricDisplayLine {
    start_ms: u64,
    end_ms: u64,
    text: String,
    words: Vec<(u64, String)>,
}

/// Whether lyrics are currently visible either in the Now Playing side panel or the fullscreen
/// overlay. Used to keep requests/refresh logic in sync with both presentation surfaces.
fn lyrics_requested_for(np_tab: &str, fullscreen_open: bool) -> bool {
    np_tab == "lyrics" || fullscreen_open
}

fn lyrics_visible(ui: &AppWindow) -> bool {
    lyrics_requested_for(&ui.get_np_tab(), ui.get_show_fullscreen_lyrics())
}

/// Timed lines starting at 0:00 are valid seek targets; only negative sentinel values are ignored.
fn lyrics_seek_target_secs(ms: i32) -> Option<f64> {
    (ms >= 0).then_some(ms as f64 / 1000.0)
}

fn explicit_track_blocked(settings: &AppSettings, track: &Track) -> bool {
    !settings.content.explicit_content_enabled
        && playback_effects::looks_explicit(&track.title, track.album.as_deref())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DownloadSource {
    url: String,
    extension: &'static str,
    is_video: bool,
}

/// Choose what `download_track` saves. Muxed video (progressive MP4/HLS) is saved as video when
/// the setting is enabled; adaptive-only video streams cannot be muxed by the desktop downloader
/// and honestly fall back to the audio stream.
fn select_download_source(media: &ResolvedMedia, include_video: bool) -> DownloadSource {
    if include_video && media.is_video_track {
        if let Some(video_url) = media.video_url.as_deref().filter(|u| !u.is_empty()) {
            if media.video_muxed {
                return DownloadSource {
                    url: video_url.to_string(),
                    extension: media.video_extension(),
                    is_video: true,
                };
            }
        }
    }
    DownloadSource {
        url: media.audio_url.clone(),
        extension: media.audio_extension(),
        is_video: false,
    }
}

fn format_cache_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn update_channel_label(channel: UpdateChannel) -> &'static str {
    match channel {
        UpdateChannel::GitHubRelease => "GitHub Releases",
        UpdateChannel::Fdroid => "F-Droid (Android only)",
        UpdateChannel::GitHubFossNightly => "Nightly (Android only)",
    }
}

fn update_channel_from_label(value: &str) -> UpdateChannel {
    let lower = value.to_ascii_lowercase();
    if lower.contains("fdroid") || lower.contains("f-droid") {
        UpdateChannel::Fdroid
    } else if lower.contains("nightly") {
        UpdateChannel::GitHubFossNightly
    } else {
        UpdateChannel::GitHubRelease
    }
}

fn backup_frequency_label(frequency: AutoBackupFrequency) -> &'static str {
    match frequency {
        AutoBackupFrequency::Daily => "Daily",
        AutoBackupFrequency::Weekly => "Weekly",
        AutoBackupFrequency::Monthly => "Monthly",
    }
}

fn backup_frequency_from_label(value: &str) -> AutoBackupFrequency {
    match value.trim().to_ascii_lowercase().as_str() {
        "weekly" => AutoBackupFrequency::Weekly,
        "monthly" => AutoBackupFrequency::Monthly,
        _ => AutoBackupFrequency::Daily,
    }
}

/// UTC `YYYY-MM-DD HH:MM` for the auto-backup "Last backup" row (no chrono dependency).
fn format_epoch_ms_utc(ms: u64) -> String {
    let total_secs = (ms / 1000) as i64;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

fn auto_backup_last_label(last_time_ms: u64) -> String {
    if last_time_ms == 0 {
        "Never".to_string()
    } else {
        format_epoch_ms_utc(last_time_ms)
    }
}

fn cache_limit_label(max_song_cache_size_mb: i64) -> &'static str {
    if max_song_cache_size_mb <= 0 {
        "Unlimited"
    } else {
        match max_song_cache_size_mb {
            64 => "64 MB",
            128 => "128 MB",
            256 => "256 MB",
            512 => "512 MB",
            1024 => "1024 MB",
            _ => "Custom",
        }
    }
}

fn cache_limit_from_label(value: &str) -> i64 {
    let lower = value.trim().to_ascii_lowercase();
    if lower.starts_with("unlimited") {
        return -1;
    }
    lower
        .split(|c: char| !c.is_ascii_digit())
        .find_map(|part| part.parse::<i64>().ok())
        .filter(|mb| *mb > 0)
        .unwrap_or(-1)
}

fn local_playlist_filter_label(filter: LocalPlaylistFilter) -> &'static str {
    match filter {
        LocalPlaylistFilter::OlderFirst => "Older first",
        LocalPlaylistFilter::NewerFirst => "Newer first",
        LocalPlaylistFilter::Title => "Title",
        LocalPlaylistFilter::CustomOrder => "Custom order",
    }
}

fn local_playlist_filter_from_label(value: &str) -> LocalPlaylistFilter {
    match value.trim().to_ascii_lowercase().as_str() {
        "newer first" => LocalPlaylistFilter::NewerFirst,
        "title" => LocalPlaylistFilter::Title,
        "custom order" => LocalPlaylistFilter::CustomOrder,
        _ => LocalPlaylistFilter::OlderFirst,
    }
}

/// Apply `content.local_playlist_filter` to the stored playlist summaries (old
/// `LocalPlaylistViewModel` filter states).
fn sort_local_playlists(mut lists: Vec<LocalPlaylistSummary>, filter: LocalPlaylistFilter) -> Vec<LocalPlaylistSummary> {
    match filter {
        LocalPlaylistFilter::OlderFirst | LocalPlaylistFilter::CustomOrder => {
            lists.sort_by_key(|p| p.id);
        }
        LocalPlaylistFilter::NewerFirst => {
            lists.sort_by(|a, b| b.id.cmp(&a.id));
        }
        LocalPlaylistFilter::Title => {
            lists.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.id.cmp(&b.id)));
        }
    }
    lists
}

fn sync_auto_backup_ui(ui: &AppWindow, settings: &AppSettings) {
    ui.set_auto_backup_enabled(settings.backup.auto_backup_enabled);
    ui.set_auto_backup_frequency(backup_frequency_label(settings.backup.auto_backup_frequency).into());
    ui.set_auto_backup_max_files(format!("Keep {} backups", settings.backup.auto_backup_max_files.max(1)).into());
    ui.set_last_backup_label(auto_backup_last_label(settings.backup.auto_backup_last_time_ms).into());
    ui.set_cache_limit_label(cache_limit_label(settings.storage.max_song_cache_size_mb).into());
    ui.set_local_playlist_filter_label(local_playlist_filter_label(settings.content.local_playlist_filter).into());
}

/// Stable key for the saved-account table: email/handle when present, else page id, else the
/// display name (the account switcher often exposes only a channel handle).
fn google_account_key(info: &AccountProfileInfo) -> String {
    let email = info.email.trim();
    if !email.is_empty() {
        return email.to_string();
    }
    if let Some(page_id) = info.page_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return page_id.to_string();
    }
    let name = info.name.trim();
    if name.is_empty() {
        "current".to_string()
    } else {
        name.to_string()
    }
}

fn account_key_from_settings(settings: &AppSettings) -> String {
    let page_id = settings.account.page_id.trim();
    if !page_id.is_empty() {
        return page_id.to_string();
    }
    let name = settings.account.account_name.trim();
    if !name.is_empty() {
        return name.to_string();
    }
    "current".to_string()
}

/// Up to two uppercase initials for the account avatar fallback (first letters of the
/// first two words of the display name, or the first letter of an email/name).
fn account_initials(name: &str, email: &str) -> String {
    let trimmed_name = name.trim();
    let source = if trimmed_name.is_empty() {
        email.trim()
    } else {
        trimmed_name
    };
    if source.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    if trimmed_name.is_empty() {
        if let Some(first) = source.chars().find(|c| c.is_alphanumeric()) {
            out.extend(first.to_uppercase());
        }
        return out;
    }
    let mut words = source
        .split(|c: char| c.is_whitespace() || matches!(c, '.' | '_' | '-' | '@' | '+'))
        .filter(|w| !w.is_empty());
    if let Some(first) = words.next().and_then(|w| w.chars().find(|c| c.is_alphanumeric())) {
        out.extend(first.to_uppercase());
    }
    if let Some(second) = words.next().and_then(|w| w.chars().find(|c| c.is_alphanumeric())) {
        out.extend(second.to_uppercase());
    }
    out
}

fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn unix_now_secs() -> u64 {
    unix_now_ms() / 1000
}

fn sleep_timer_remaining_secs(deadline_epoch: u64, now_epoch: u64) -> Option<u64> {
    deadline_epoch
        .checked_sub(now_epoch)
        .filter(|remaining| *remaining > 0)
}

/// Push the combined effects (EQ/normalise/skip-silent/pitch/DJ/fade gain) to libmpv.
fn apply_player_audio(
    player: &MpvPlayer,
    settings: &AppSettings,
    volume: f32,
    muted: bool,
    stage: playback_effects::FadeStage,
    last_signature: &mut String,
) {
    let dj = stage.dj_cutoffs(settings.playback.crossfade_dj_mode);
    let filter = playback_effects::build_audio_filter(&settings.playback, &settings.equalizer, dj);
    let signature = filter.clone().unwrap_or_default();
    if signature != *last_signature {
        let _ = player.set_audio_filter(&signature);
        *last_signature = signature;
    }
    // Manual base speed multiplied by all active remix preset factors (clamped 0.25..4.0).
    let _ = player.set_rate(playback_effects::effective_speed(&settings.playback) as f64);
    let gain = playback_effects::master_gain(volume, muted, stage);
    let _ = player.set_volume((gain * 100.0) as f64);
    let _ = player.set_mute(muted);
}

/// Push the loaded (or cleared) custom background into the Slint root.
fn sync_background_to_ui(
    ui: &AppWindow,
    settings: &AppSettings,
    background: &background::BackgroundState,
) {
    let a = &settings.appearance;
    ui.set_background_image_path(a.background_image.clone().into());
    ui.set_background_brightness(a.background_brightness);
    ui.set_background_blur(a.background_blur);
    ui.set_background_opacity(a.background_opacity);
    ui.set_background_image_opacity(a.background_opacity);
    ui.set_background_fit(a.background_fit.as_str().into());
    ui.set_background_scale(a.background_scale);
    ui.set_background_offset_x(a.background_offset_x);
    ui.set_background_offset_y(a.background_offset_y);
    ui.set_background_mirror_x(a.background_mirror_x);
    ui.set_background_mirror_y(a.background_mirror_y);
    ui.set_background_image_aspect(background.aspect_ratio().unwrap_or(16.0 / 9.0));
    let active = background.is_active();
    if let Some(image) = background.current_image() {
        ui.set_background_image(image);
    } else {
        ui.set_background_image(Image::default());
    }
    ui.set_background_image_enabled(active);
    sync_wallpaper_library_to_ui(ui, settings);
}

thread_local! {
    /// Decoded library tile thumbnails keyed by content-hash asset path (UI thread only).
    static WALLPAPER_THUMB_CACHE: RefCell<HashMap<String, Image>> = RefCell::new(HashMap::new());
}

/// Small cached preview for a wallpaper library tile. Missing files yield an empty image.
fn wallpaper_thumbnail_for(path: &str) -> Image {
    if path.trim().is_empty() {
        return Image::default();
    }
    if let Some(hit) = WALLPAPER_THUMB_CACHE.with(|cache| cache.borrow().get(path).cloned()) {
        return hit;
    }
    let decoded = background::decode_wallpaper_thumbnail(Path::new(path), 256).unwrap_or_default();
    WALLPAPER_THUMB_CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        if map.len() >= 96 {
            map.clear();
        }
        map.insert(path.to_string(), decoded.clone());
    });
    decoded
}

/// Push the saved wallpaper library list + active wallpaper id into Theme Studio.
fn sync_wallpaper_library_to_ui(ui: &AppWindow, settings: &AppSettings) {
    let a = &settings.appearance;
    let items: Vec<WallpaperItem> = a
        .wallpapers
        .iter()
        .map(|w| {
            let preview = wallpaper_thumbnail_for(&w.file);
            let has_preview = preview.size().width > 0 && preview.size().height > 0;
            WallpaperItem {
                id: w.id.clone().into(),
                name: w.name.clone().into(),
                path: w.file.clone().into(),
                is_gif: w.media == WallpaperMediaKind::Gif,
                active: w.id == a.active_wallpaper_id,
                preview,
                has_preview,
            }
        })
        .collect();
    ui.set_studio_wallpapers(ModelRc::new(VecModel::from(items)));
    ui.set_studio_wallpaper_id(a.active_wallpaper_id.clone().into());
    ui.set_studio_wallpaper_active_name(
        a.active_wallpaper()
            .map(|w| w.name.clone())
            .unwrap_or_default()
            .into(),
    );
}

/// Snapshot of the wallpaper attached to a Theme Studio preset card preview.
struct CardWallpaperPreview {
    image: Image,
    aspect: f32,
    fit: &'static str,
    scale: f32,
    offset_x: f32,
    offset_y: f32,
    opacity: f32,
}

/// Resolve the wallpaper referenced by a theme preset/override (library entry id, saved
/// snapshot, or legacy path). Returns the active live frame when the referenced wallpaper is
/// currently selected (honouring mirror/brightness/blur processing), otherwise a decoded
/// thumbnail of the first frame. `None` = no wallpaper, the card shows theme colours only.
fn preset_card_wallpaper(
    ui: &AppWindow,
    a: &aira_core::settings::AppearanceSettings,
    wallpaper_id: &str,
    snapshot: Option<&Wallpaper>,
    legacy_path: &str,
) -> Option<CardWallpaperPreview> {
    let library = if !wallpaper_id.trim().is_empty() {
        a.wallpaper(wallpaper_id.trim()).cloned()
    } else if !legacy_path.trim().is_empty() {
        a.wallpapers
            .iter()
            .find(|w| w.file == legacy_path.trim())
            .cloned()
    } else {
        None
    };
    let settings = library.clone().or_else(|| snapshot.cloned());
    let file = settings
        .as_ref()
        .map(|w| w.file.clone())
        .filter(|f| !f.is_empty())
        .or_else(|| Some(legacy_path.trim().to_string()).filter(|f| !f.is_empty()))?;
    let is_active = (!a.active_wallpaper_id.is_empty()
        && (a.active_wallpaper_id == wallpaper_id.trim()
            || library.as_ref().map(|w| w.id == a.active_wallpaper_id).unwrap_or(false)))
        || a.background_image.trim() == file;
    let active_image = ui.get_background_image();
    let has_active =
        active_image.size().width > 0 && active_image.size().height > 0 && a.background_image.trim() == file;
    let (image, aspect) = if is_active && has_active {
        (
            active_image,
            ui.get_background_image_aspect().max(0.01),
        )
    } else {
        let thumb = wallpaper_thumbnail_for(&file);
        let size = thumb.size();
        if size.width == 0 || size.height == 0 {
            return None;
        }
        (thumb, size.width as f32 / size.height.max(1) as f32)
    };
    let w = settings.unwrap_or_else(|| Wallpaper {
        file,
        ..Wallpaper::default()
    });
    Some(CardWallpaperPreview {
        image,
        aspect,
        fit: w.fit.as_str(),
        scale: w.scale,
        offset_x: w.offset_x,
        offset_y: w.offset_y,
        opacity: w.opacity,
    })
}

/// True unless this is a throwaway cargo/test build. Test binaries must never overwrite the
/// installed app's protocol handler or autostart registry entry. `AIRA_NO_SHELL_REGISTER=1`
/// forces it off explicitly; custom cargo target dirs (`aira-target-*`, debug, deps) are also
/// skipped while the normal `rust/target/release/aira-desktop.exe` build keeps working.
fn shell_integration_allowed_for(env_flag: Option<&str>, exe_path: Option<&str>) -> bool {
    if let Some(v) = env_flag {
        if matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ) {
            return false;
        }
    }
    if let Some(exe) = exe_path {
        let path = exe.replace('/', "\\").to_ascii_lowercase();
        let normal_release = path.ends_with("\\rust\\target\\release\\aira-desktop.exe");
        let test_target = path.contains("\\target\\debug\\")
            || path.contains("\\target\\release\\deps\\")
            || path.contains("\\aira-target-");
        if test_target && !normal_release {
            return false;
        }
    }
    true
}

fn shell_integration_allowed() -> bool {
    let env_flag = std::env::var("AIRA_NO_SHELL_REGISTER").ok();
    let exe = std::env::current_exe().ok();
    shell_integration_allowed_for(env_flag.as_deref(), exe.as_ref().and_then(|p| p.to_str()))
}

fn main() -> anyhow::Result<()> {
    let dir = app_data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let startup_args: Vec<String> = std::env::args().skip(1).collect();
    let startup_silent = platform_win::has_silent_flag(&startup_args);
    let startup_link = platform_win::parse_deep_link_from_args(&startup_args).and_then(|r| r.ok());

    #[cfg(windows)]
    let _instance_guard = match platform_win::SingleInstanceGuard::acquire_default() {
        Ok(guard) if !guard.is_first_instance() => {
            let args: Vec<String> = std::env::args().skip(1).collect();
            let payload = platform_win::find_deep_link_arg(&args).unwrap_or("");
            let _ = platform_win::forward_to_existing_instance(payload);
            return Ok(());
        }
        Ok(guard) => Some(guard),
        Err(e) => {
            eprintln!("[platform] single instance guard: {e}");
            None
        }
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(2)
        .enable_all()
        .thread_name("aira-async")
        .build()?;

    let store = Store::open(&dir.join("music.db"))?;
    let loaded_settings = AppSettings::load_with_recovery(&store);
    let settings_missing = matches!(loaded_settings.status, SettingsLoadStatus::Missing);
    let settings_can_persist = loaded_settings.can_persist();
    let settings_load_warning = match &loaded_settings.status {
        SettingsLoadStatus::Salvaged {
            backup_key,
            dropped_fields,
        } => {
            let lang = &loaded_settings.settings.content.language;
            if dropped_fields.is_empty() {
                Some(localization::host_format(
                    lang,
                    "settings_repaired",
                    &[backup_key],
                ))
            } else {
                Some(localization::host_format(
                    lang,
                    "settings_salvaged",
                    &[&dropped_fields.join(", "), backup_key],
                ))
            }
        }
        SettingsLoadStatus::Corrupt { backup_key, error } => {
            let lang = &loaded_settings.settings.content.language;
            match backup_key {
                Some(key) => Some(localization::host_format(
                    lang,
                    "settings_corrupt_preserved",
                    &[error, key],
                )),
                None => Some(localization::host_format(
                    lang,
                    "settings_corrupt_untouched",
                    &[error],
                )),
            }
        }
        SettingsLoadStatus::Missing | SettingsLoadStatus::Loaded => None,
    };
    let mut settings = loaded_settings.settings;
    if let Some(warning) = &settings_load_warning {
        eprintln!("[settings] {warning}");
    }
    // A bound album/playlist theme is only active during playback. If the previous session
    // ended while one was applied, put the user's own theme back before showing the UI.
    if settings.restore_theme_binding_default_if_any() {
        let _ = settings.save(&store);
    }
    normalize_builtin_active_theme(&mut settings);
    // Migrate values written by early Rust builds before the typed settings store existed.
    if settings_missing {
        if let Some(v) = store
            .get_setting("volume")
            .and_then(|v| v.parse::<f32>().ok())
        {
            settings.playback.player_volume = v.clamp(0.0, 1.0);
        }
        if let Some(q) = store.get_setting("audio_quality") {
            settings.playback.audio_quality = match q.as_str() {
                "high" => AudioQuality::High,
                "low" => AudioQuality::Low,
                _ => AudioQuality::Medium,
            };
        }
        if let Some(r) = store.get_setting("repeat_mode") {
            settings.playback.repeat_mode = SettingsRepeatMode::from_str_lossy(&r);
        }
        if let Some(sh) = store.get_setting("shuffle") {
            settings.playback.shuffle = sh == "1";
        }
        let _ = settings.save(&store);
    }
    // Old AppViewModel: reset the counter when the app version changes, then
    // openApp() increments it. First launch after install/update is 1 -> onboarding.
    let current_app_version = env!("CARGO_PKG_VERSION");
    let had_saved_settings = !settings_missing;
    if settings.general.app_version != current_app_version {
        if !had_saved_settings {
            settings.general.open_app_time = 0;
        }
        settings.general.app_version = current_app_version.to_string();
    }
    settings.general.open_app_time = settings.general.open_app_time.saturating_add(1);
    if settings_can_persist {
        let _ = settings.save(&store);
    }
    let normalized_language = language_code_from_label(&settings.content.language);
    if normalized_language != settings.content.language {
        settings.content.language = normalized_language;
        if settings_can_persist {
            let _ = settings.save(&store);
        }
    }
    media_session::initialize_windows_app_identity();
    if shell_integration_allowed() {
        let _ = platform_win::register_aira_protocol();
        let _ = platform_win::sync_autostart(
            settings.desktop.launch_at_startup,
            settings.desktop.silent_startup,
        );
    }

    let client_builder = network::client_builder(&settings.network).unwrap_or_else(|e| {
        eprintln!("[network] proxy configuration ignored: {e:#}");
        reqwest::Client::builder()
    });
    let mut catalog = Catalog::new_with_client_builder_locale(
        &dir.join("rustypipe"),
        client_builder,
        &settings.content.language,
        &settings.content.location,
    )?;
    catalog.set_content_preferences(
        settings.content.chart_key.clone(),
        settings.content.home_limit,
    );
    configure_catalog_network(&mut catalog, &settings);
    let catalog = Arc::new(catalog);
    let volume = settings.playback.player_volume.clamp(0.0, 1.0);
    let audio_quality = settings.playback.audio_quality.as_str().to_string();
    let (saved_shuffle, saved_repeat) = restored_playback_state(
        settings.playback.save_state_of_playback,
        settings.playback.shuffle,
        settings.playback.repeat_mode,
    );
    let repeat_mode = saved_repeat.as_str().to_string();
    let shuffle_on = saved_shuffle;

    let ui = AppWindow::new()?;
    // Player-control motion engine (spring solver + single active-only frame clock).
    let motion_host = aira_ui::motion_host::MotionHost::new();
    motion_host.attach_app(&ui);
    // Liquid volume vessel solver + active-only 16 ms clock (runs only while a popover is open
    // and the liquid is not settled).
    let liquid_host = aira_ui::liquid::LiquidHost::new();
    liquid_host.attach_app(&ui);
    apply_theme_to_ui(&ui, &settings);
    sync_settings_to_ui(&ui, &settings);
    localization::apply_slint_language(&settings.content.language);
    ui.set_show_onboarding(settings.general.open_app_time == 1);
    ui.set_volume(volume);
    ui.set_audio_quality(
        match settings.playback.audio_quality {
            AudioQuality::High => "high",
            AudioQuality::Medium => "standard",
            AudioQuality::Low => "low",
        }
        .into(),
    );
    ui.set_repeat_mode(repeat_mode.clone().into());
    ui.set_shuffle_on(shuffle_on);
    ui.set_active_page("home".into());
    ui.set_is_loading(true);
    if let Some(warning) = settings_load_warning {
        ui.set_status_text(warning.into());
    }

    let (event_tx, event_rx) = mpsc::channel::<UiEvent>();
    let (image_event_tx, image_event_rx) = mpsc::channel::<ImageEvent>();
    let image_queue = Arc::new(ImageQueue::default());
    let image_proxy = Arc::new(Mutex::new(
        network::proxy_url(&settings.network).ok().flatten(),
    ));
    for n in 0..IMAGE_WORKER_THREADS {
        let queue = image_queue.clone();
        let tx = image_event_tx.clone();
        let proxy = image_proxy.clone();
        let _ = std::thread::Builder::new()
            .name(format!("aira-image-{n}"))
            .spawn(move || image_worker(queue, tx, proxy));
    }
    drop(image_event_tx);

    let platform_window = match platform_win::MessageWindow::new({
        let tx = event_tx.clone();
        move |event| {
            let _ = tx.send(UiEvent::Platform(event));
        }
    }) {
        Ok(w) => Some(w),
        Err(e) => {
            eprintln!("[platform] message window: {e}");
            None
        }
    };
    const APP_ICON_ICO: &[u8] =
        include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/aira.ico"));
    let tray = platform_window.as_ref().and_then(|w| {
        let (icon, owns_icon) = match platform_win::load_app_icon(APP_ICON_ICO) {
            Ok(icon) => (icon, true),
            Err(_) => (platform_win::load_default_app_icon().ok()?, false),
        };
        platform_win::TrayIcon::with_icon(
            w.hwnd(),
            platform_win::TRAY_DEFAULT_ICON_ID,
            "Aira",
            icon,
            owns_icon,
        )
        .ok()
    });
    let hotkeys = platform_window.as_ref().map(|w| {
        let mut manager = platform_win::HotkeyManager::new(w.hwnd());
        let _ = manager.register_defaults();
        let _ = manager.register(&platform_win::HotkeyBinding::new(
            platform_win::HotkeyAction::Fullscreen,
            platform_win::HotkeyModifiers::NO_REPEAT,
            platform_win::vk::F11,
        ));
        manager
    });

    let (api_key, api_secret) = scrobbling::credentials();
    let (feedback_tx, feedback_rx) = tokio::sync::mpsc::unbounded_channel();
    let scrobble = match (
        LastFmClient::with_network_config(
            api_key,
            api_secret,
            &settings.network,
        ),
        ListenBrainzClient::with_network(&settings.network),
    ) {
        (Ok(lastfm), Ok(listenbrainz)) => {
            let mut manager = ScrobbleManager::new(lastfm, listenbrainz);
            let sc = &settings.scrobbling;
            manager.set_settings(ScrobbleSettings {
                lastfm_enabled: sc.last_fm.enabled,
                lastfm_username: sc.last_fm.username.clone(),
                lastfm_session_key: sc.last_fm.session_key.clone(),
                listenbrainz_enabled: sc.listen_brainz.enabled,
                listenbrainz_token: sc.listen_brainz.token.clone(),
            });
            let manager = Arc::new(tokio::sync::Mutex::new(manager));
            runtime.spawn(scrobbling::Feedback::run(manager.clone(), feedback_rx));
            Some(manager)
        }
        _ => None,
    };

    let mut saved_queue: Option<PlaybackQueueState> = if settings.playback.save_recent_song_and_queue {
        store
            .get_setting("saved_playback_queue_json")
            .and_then(|raw| serde_json::from_str(&raw).ok())
    } else {
        None
    };
    // Persisted queue rows from older builds carry no `album_id`; fill album name/id
    // from the local track->album map so album navigation works right after restore.
    if let Some(saved) = saved_queue.as_mut() {
        for track in &mut saved.queue {
            store.hydrate_track_album(track);
        }
        // Queues persisted by older builds (or before a track was disliked) must not keep
        // disliked tracks in an automatic queue; explicit playlist/single queues are exempt.
        if saved_queue_access(saved) == QueueAccess::Auto {
            let mut shuffle_order = Vec::new();
            let mut shuffle_cursor = 0usize;
            prune_disliked_from_auto_queue(
                &mut saved.queue,
                &mut saved.index,
                &mut shuffle_order,
                &mut shuffle_cursor,
                |id| store.is_disliked(id),
            );
        }
    }
    let initial_queue_access = saved_queue
        .as_ref()
        .map(saved_queue_access)
        .unwrap_or_default();
    let restored_track = saved_queue
        .as_ref()
        .and_then(|q| q.index.and_then(|i| q.queue.get(i).cloned()));
    let restored_duration = restored_track
        .as_ref()
        .and_then(|t| t.duration_secs)
        .unwrap_or(0) as f64;
    let restored_time = saved_queue
        .as_ref()
        .map(|q| q.position_secs.max(0.0))
        .unwrap_or(0.0);
    let restored_frac = if restored_duration > 0.5 {
        (restored_time / restored_duration).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let restored_pos_text = format_duration(restored_time as u32);
    let restored_dur_text = format_duration(restored_duration as u32);

    // Same floating rect + maximized flag that the old `Aira/MainWindow` preferences stored:
    // when maximized only the flag is persisted and the last floating geometry is kept.
    let restored_window = platform_win::restore_window_state();
    let restored_floating = platform_win::WindowState {
        maximized: false,
        ..restored_window
    };
    let initial_catalog_locale = (
        settings.content.language.clone(),
        settings.content.location.clone(),
    );
    let lyrics_cache_bytes = store
        .lyrics_cache_stats()
        .map(|(_, bytes)| bytes.max(0) as u64)
        .unwrap_or(0);
    let (bg_request_tx, bg_request_rx) = mpsc::channel::<background::BackgroundRequest>();
    let (bg_response_tx, bg_response_rx) = mpsc::channel::<background::BackgroundResponse>();
    let _ = std::thread::Builder::new()
        .name("aira-background".into())
        .spawn(move || background::run_worker(bg_request_rx, bg_response_tx));
    // Bar geometry reported by the Slint WaveSeekBar instances; kept outside AppState's
    // RefCell so layout-triggered metric callbacks can never collide with a state borrow.
    let wave_metrics: Rc<RefCell<HashMap<String, BarMetrics>>> =
        Rc::new(RefCell::new(HashMap::new()));
    // Visible queue row window reported by Slint (start, end exclusive; (-1,-1) when hidden).
    // Kept outside AppState's RefCell because it is written from a layout-time UI callback.
    let queue_range_signal: Rc<Cell<(i32, i32)>> = Rc::new(Cell::new((-1, -1)));
    let (studio_pick_tx, studio_pick_rx) = std::sync::mpsc::channel::<(String, String)>();
    let state = Rc::new(RefCell::new(AppState {
        studio_pick_tx,
        studio_pick_rx,
        studio_pick_timer: None,
        wave_clock: WaveClock::new(Instant::now()),
        wave_metrics: wave_metrics.clone(),
        wave_last_metrics: HashMap::new(),
        wave_paths: HashMap::new(),
        wave_animating: false,
        wave_last_frac: 0.0,
        wave_last_pos_sec: u64::MAX,
        wave_ui: None,
        wave_scrub_seek_at: None,
        wave_island_sec: u64::MAX,
        last_window_observed: None,
        window_dirty_since: None,
        last_saved_floating: Some(restored_floating),
        pending_search_focus: false,
        library_refresh_at: None,
        outbox_flushing: false,
        pending_sync_after_outbox: false,
        playlist_sync_flushing: false,
        playlist_sync_pending: false,
        last_outbox_check: None,
        remote_sync_in_flight: false,
        remote_sync_pending: false,
        last_library_sync_at: None,
        offline_sync_in_progress: false,
        offline_sync_pending: false,
        offline_sync_total: 0,
        offline_sync_done: 0,
        offline_active_track: None,
        offline_status_text: String::new(),
        resume_candidate: restored_track.as_ref().filter(|_| restored_time > 0.5).map(|t| (t.id.clone(), restored_time)),
        pending_seek_secs: None,
        last_tray_toggle: Instant::now() - Duration::from_secs(10),
        last_tray_hide: None,
        scrobble,
        feedback_tx,
        scrobbled_seq: 0,
        watch_session: RefCell::new(None),
        current_playback_tracking: RefCell::new(None),
        watch_generation: Cell::new(0),
        discord: None,
        discord_key: String::new(),
        discord_last_attempt: None,
        media_session: None,
        media_open_in_flight: false,
        media_open_failed: false,
        media_last_open_attempt: None,
        media_ready_load: None,
        pinned_cover_keys: Vec::new(),
        media_publish_key: None,
        media_last_publish: None,
        tray,
        tray_popup: None,
        tray_popup_open: false,
        tray_popup_opened_at: Instant::now() - Duration::from_secs(10),
        tray_popup_armed: false,
        last_titlebar_apply: Instant::now(),
        last_island_periodic_sync: Instant::now(),
        last_tray_popup_periodic_sync: Instant::now(),
        main_icon_reapplied: false,
        _platform_window: platform_window,
        _hotkeys: hotkeys,
        background: background::BackgroundState::default(),
        background_dirty_at: None,
        background_timer: None,
        background_tx: Some(bg_request_tx),
        background_seq: 0,
        background_pending_spec: None,
        background_error_reported: None,
        background_save_at: None,
        live_audio_gate: playback_effects::LiveAudioApplyGate::default(),
        live_audio_timer: None,
        eq_save_at: None,
        panel_opacity_save_at: None,
        island_sensitivity_save_at: None,
        island_wave_timer: None,
        island_wave_cache: None,
        island_visualizer: VisualFrame::default(),
        island_visualizer_last_tick: None,
        island_visualizer_debug_at: None,
        island_audio_capture: None,
        island_morph_until: None,
        video_timer: None,
        last_ui_page: String::new(),
        last_ui_library_tab: "your".into(),
        last_ui_now_visible: false,
        queue_range_signal,
        queue_visible_range: None,
        queue_covers_dirty: false,
        queue_cover_view: ModelRc::default(),
        lyrics_cache_bytes,
        cache_ui_dirty: false,
        recorded_queue_albums: HashSet::new(),
        fade_stage: playback_effects::FadeStage::None,
        fade_in_started: None,
        last_filter_signature: String::new(),
        preloaded_streams: Arc::new(Mutex::new(HashMap::new())),
        muted: false,
        catalog,
        catalog_locale: initial_catalog_locale,
        store,
        settings,
        runtime: runtime.handle().clone(),
        player: None,
        current_track: restored_track.clone(),
        queue: saved_queue.as_ref().map(|q| q.queue.clone()).unwrap_or_default(),
        queue_index: saved_queue.as_ref().and_then(|q| q.index),
        play_seq: 0,
        playback_attempt: PlaybackAttemptState::default(),
        login_seq: 0,
        profile_seq: 0,
        rating_status_seq: 0,
        artist_seq: 0,
        song_info_seq: 0,
        song_info_cache: HashMap::new(),
        image_cache: ImageCache::new(),
        requested_images: HashSet::new(),
        account_thumb_key: None,
        accounts: AccountListState::new(),
        image_tx: image_queue,
        image_proxy,
        event_tx: event_tx.clone(),
        quick: CardList::new(),
        rows: Vec::new(),
        home_row_titles: Vec::new(),
        home_shortcuts: Vec::new(),
        home_continuation: None,
        home_loading_more: false,
        home_more_failed: false,
        home_loaded_tokens: HashSet::new(),
        home_more_seq: 0,
        home_overlay_rows: std::array::from_fn(|_| CardList::new()),
        home_overlay_row_titles: std::array::from_fn(|_| String::new()),
        home_overlay_shortcuts: Vec::new(),
        home_overlay_kind: String::new(),
        home_overlay_title: String::new(),
        home_overlay_loading: false,
        home_view_seq: 0,
        account_mixes: CardList::new(),
        mixes_seq: 0,
        search: CardList::new(),
        search_videos: CardList::new(),
        search_suggestions: CardList::new(),
        search_albums: CardList::new(),
        search_artists: CardList::new(),
        search_playlists: CardList::new(),
        suggest_seq: 0,
        search_seq: 0,
        genre_mix_seq: 0,
        genre_mix_id: None,
        genre_mix_loading: false,
        liked: CardList::new(),
        disliked: CardList::new(),
        recent: CardList::new(),
        followed_artists: CardList::new(),
        saved_albums: CardList::new(),
        saved_playlists: CardList::new(),
        saved_tracks: CardList::new(),
        downloaded_tracks: CardList::new(),
        queue_list: CardList::new(),
        local_playlists: CardList::new(),
        local_mix: CardList::new(),
        more_albums: CardList::new(),
        more_albums_seq: 0,
        artist_shelves: [""; 5],
        detail_artist_id: None,
        detail_tracks: CardList::new(),
        detail_continuation: None,
        detail_loading_more: false,
        detail_more_seq: 0,
        detail_cards: std::array::from_fn(|_| CardList::new()),
        stats_artists: CardList::new(),
        stats_albums: CardList::new(),
        stats_tracks: CardList::new(),
        stats_range_days: 30,
        stats_artist_thumbs: HashMap::new(),
        stats_artist_fetching: HashSet::new(),
        volume,
        audio_quality,
        repeat_mode,
        shuffle_on,
        shuffle_order: Vec::new(),
        shuffle_cursor: 0,
        queue_context: saved_queue.as_ref().map(|q| q.context_title.clone()).unwrap_or_default(),
        queue_playlist_id: saved_queue.as_ref().and_then(|q| q.playlist_id.clone()),
        queue_continuation: saved_queue.as_ref().and_then(|q| q.continuation.clone()),
        queue_local_source: false,
        queue_access: initial_queue_access,
        queue_loading_more: false,
        queue_more_seq: 0,
        pending_queue_advance: false,
        duration: restored_duration,
        current_time: restored_time,
        position_frac: restored_frac,
        seek_hold_until: Instant::now(),
        loaded_at: None,
        playback_started: false,
        ended: false,
        now_cover_key: None,
        now_author_key: None,
        detail_cover_key: None,
        last_position_text: restored_pos_text.clone(),
        last_duration_text: restored_dur_text.clone(),
        last_is_playing: false,
        last_player_loading: false,
        last_playback_loading: false,
        current_page: "home".to_string(),
        back_page: "home".to_string(),
        page_stack: Vec::new(),
        forward_stack: Vec::new(),
        detail_seq: 0,
        detail_local_id: None,
        detail_request: None,
        detail_entity: None,
        detail_playlist_id: None,
        lyrics_seq: 0,
        lyrics_lines: Vec::new(),
        lyrics_active: -1,
        lyrics_synced: false,
        lyrics_time_ms: 0,
        radio_seq: 0,
        sponsor_seq: 0,
        skip_segments: Vec::new(),
        skip_tracker: SkipTracker::new(),
        downloading: HashSet::new(),
        download_cancels: HashMap::new(),
        player_video_mode: false,
        player_video_embedded: false,
        video_subtitle_line: String::new(),
        video_frame_live: false,
        stalled_since: None,
        sleep_deadline: None,
        sleep_end_of_track: false,
        saved_volume: volume,
        last_queue_save: Instant::now(),
        lastfm_password: String::new(),
        stream_retry_count: 0,
        failed_playback_tracks: PlaybackFailureTraversal::default(),
        playback_start_recorded: false,
        last_playing_pos: restored_time,
        video_recovery: None,
        current_stream_video_mode: false,
        resolve_started_at: None,
        last_position_log_at: None,
        last_player_state_log: String::new(),
        all_genres: Vec::new(),
        home_chip_pending: Vec::new(),
        island: None,
        island_open: false,
        island_suppressed: false,
        island_fullscreen_check: None,
        island_expanded: false,
        island_shrink_at: None,
        notifications: notifications::NotificationCenter::load(&dir),
        last_announcements_refresh: None,
        announcements_in_flight: false,
        pending_update_url: String::new(),
        update_status_key: "update_up_to_date".to_string(),
        update_status_arg: String::new(),
        pending_restore_path: None,
        last_auto_backup_attempt: None,
        track_menu_target: None,
        track_menu_origin: None,
        track_menu_cover_key: None,
        credits: track_credits::Credits::default(),
        playlist_picker_track: None,
        theme_binding_active_source: None,
        theme_binding_manual: false,
    }));

    install_models(&ui, &state.borrow());
    state.borrow_mut().publish_pinned(&ui);
    install_callbacks(&ui, &state, &event_tx);
    setup_island(&ui, &state, &motion_host);
    setup_tray_popup(&ui, &state);
    {
        let mut st = state.borrow_mut();
        st.reload_background(&ui);
        // Restore a persisted sleep timer (extension key; old backend lost it on exit).
        // An absolute deadline preserves the remaining time across restarts.
        let pb = &st.settings.playback;
        if pb.sleep_timer_end_of_track {
            st.sleep_end_of_track = true;
        } else if let Some(deadline_epoch) = pb.sleep_timer_deadline_epoch {
            let now_epoch = unix_now_secs();
            if let Some(remaining) = sleep_timer_remaining_secs(deadline_epoch, now_epoch) {
                st.sleep_deadline = Some(Instant::now() + Duration::from_secs(remaining));
            } else {
                st.sleep_deadline = None;
                st.sleep_end_of_track = false;
                st.settings.playback.sleep_timer_minutes = 0;
                st.settings.playback.sleep_timer_deadline_epoch = None;
                let _ = st.settings.save(&st.store);
            }
        } else if pb.sleep_timer_minutes > 0 {
            let seconds = pb.sleep_timer_minutes as u64 * 60;
            st.sleep_deadline = Some(Instant::now() + Duration::from_secs(seconds));
            st.settings.playback.sleep_timer_deadline_epoch = Some(unix_now_secs() + seconds);
            let _ = st.settings.save(&st.store);
        }
        st.sync_sleep_timer_ui(&ui);
        st.sync_cache_ui(&ui);
        st.ensure_account_migrated();
        st.sync_account_ui(&ui);
    }
    {
        // Restore a saved YouTube Music session into the freshly built catalog (manual cookie
        // or rustypipe's persisted OAuth token).
        let (catalog, runtime, tx, logged_in, cookie) = {
            let s = state.borrow();
            (
                s.catalog.clone(),
                s.runtime.clone(),
                s.event_tx.clone(),
                s.settings.account.logged_in,
                s.settings.account.cookie.clone(),
            )
        };
        if logged_in {
            runtime.spawn(async move {
                let result = if cookie.trim().is_empty() {
                    catalog.auth_check_login().await
                } else {
                    catalog.set_auth_cookie(cookie.trim()).await
                }
                .map_err(|e| format!("{e:#}"));
                let _ = tx.send(UiEvent::SessionRestore(result));
            });
        }
    }

    {
        let mut st = state.borrow_mut();
        if let Some(track) = restored_track.clone() {
            ui.set_now_context(st.queue_context.clone().into());
            ui.set_now_title(track.title.clone().into());
            ui.set_now_track_id(now_track_id_for(&track.id).into());
            apply_now_metadata(&ui, &track, &st.settings.content.language);
            ui.set_position(restored_frac);
            ui.set_position_text(restored_pos_text.clone().into());
            ui.set_duration_text(restored_dur_text.clone().into());
            ui.set_liked(st.store.is_liked(&track.id));
            ui.set_disliked(st.store.is_disliked(&track.id));
            st.request_now_images(&ui);
            st.request_remote_rating(&track);
            st.request_song_info(&ui, &track);
        }
        st.refresh_library(&ui);
        st.refresh_local_playlists(&ui);
        st.refresh_queue(&ui);
        // Restored queues must start with a valid shuffle permutation so the first Next
        // after a restart already follows shuffle order (W2-11).
        if st.shuffle_on && !st.queue.is_empty() {
            let cur = st
                .queue_index
                .unwrap_or(0)
                .min(st.queue.len().saturating_sub(1));
            st.rebuild_shuffle_order(cur);
        } else if !st.shuffle_on {
            st.shuffle_order.clear();
            st.shuffle_cursor = 0;
        }
        st.fetch_home(&ui);
        st.fetch_genres(&ui);
        if st.settings.content.keep_youtube_playlist_offline {
            st.request_offline_playlist_sync(&ui);
        }
        st.update_offline_playlist_status(&ui);
        st.refresh_notifications_ui(&ui);
        if st.notifications.needs_announcements_refresh(unix_now()) {
            st.request_announcements();
        }
    }

    let timer = slint::Timer::default();
    {
        let state_timer = state.clone();
        let ui_weak = ui.as_weak();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(100),
            move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let mut st = state_timer.borrow_mut();
                    while let Ok(event) = event_rx.try_recv() {
                        st.handle_event(&ui, event);
                    }
                    // Artwork arrives concurrently from several workers; apply a bounded
                    // batch per tick so a Home/Search cover burst cannot monopolise the
                    // UI thread for hundreds of milliseconds.
                    let image_started = Instant::now();
                    let mut applied = 0usize;
                    while applied < IMAGE_EVENTS_PER_TICK {
                        match image_event_rx.try_recv() {
                            Ok(event) => {
                                st.handle_image_event(&ui, event);
                                applied += 1;
                                if image_started.elapsed()
                                    >= Duration::from_millis(IMAGE_EVENT_BUDGET_MS)
                                {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    while let Ok(response) = bg_response_rx.try_recv() {
                        st.handle_background_response(&ui, response);
                    }
                    st.poll_player(&ui);
                    if !st.main_icon_reapplied {
                        if let Some(hwnd) = main_window_hwnd(&ui) {
                            if platform_win::is_native_window_visible(hwnd) {
                                platform_win::apply_window_icon(hwnd, 1);
                                st.main_icon_reapplied = true;
                            }
                        }
                    }
                    // Wave bars: feed/refresh the playback clock and wake or sleep the shared
                    // 60 Hz ticker (`wave-tick` on AppWindow) based on what it actually needs.
                    st.update_wave(&ui);
                    st.tick_integrations(&ui);
                }
            },
        );
    }
    // Dedicated fast timer for the animated background so GIF delays (20-100 ms) are honoured
    // without polling player/integrations at 60 Hz. It stays stopped while no animated
    // background is loaded or the window is hidden/minimised; main tick re-evaluates.
    let background_timer = slint::Timer::default();
    {
        let state_timer = Rc::downgrade(&state);
        let ui_weak = ui.as_weak();
        background_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(16),
            move || {
                if let (Some(ui), Some(state)) = (ui_weak.upgrade(), state_timer.upgrade()) {
                    let mut st = state.borrow_mut();
                    st.tick_background(&ui);
                    st.sync_background_timer(&ui);
                }
            },
        );
        background_timer.stop();
    }
    // Fast timer for coalesced live EQ/preamp applies + debounced settings persistence. Runs only
    // while a fader drag is pending (20 ms ticks over the 70 ms coalescing window, latest-wins).
    let live_audio_timer = slint::Timer::default();
    {
        let state_timer = Rc::downgrade(&state);
        live_audio_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(20),
            move || {
                if let Some(state) = state_timer.upgrade() {
                    let mut st = state.borrow_mut();
                    st.tick_live_eq_apply();
                }
            },
        );
        live_audio_timer.stop();
    }
    state.borrow_mut().live_audio_timer = Some(live_audio_timer);
    // Polls Dynamic Dropper results delivered by the picker worker thread through a Send
    // channel and applies them to the colour dialog or Theme Studio draft on the UI thread.
    let studio_pick_timer = slint::Timer::default();
    {
        let state_timer = Rc::downgrade(&state);
        let ui_weak = ui.as_weak();
        studio_pick_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(50),
            move || {
                let (Some(ui), Some(state)) = (ui_weak.upgrade(), state_timer.upgrade()) else {
                    return;
                };
                let mut queued = Vec::new();
                {
                    let Ok(st) = state.try_borrow() else { return };
                    while let Ok(item) = st.studio_pick_rx.try_recv() {
                        queued.push(item);
                    }
                }
                for (target, hex) in queued {
                    let Ok(mut s) = state.try_borrow_mut() else { return };
                    if target == "@dialog" {
                        ui.set_dlg_color_eyedropper_busy(false);
                        if hex.is_empty() || !ui.get_dlg_visible() || ui.get_dlg_kind() != "color" {
                            continue;
                        }
                        if let Some(rgb) = aira_core::theme::parse_hex(&hex) {
                            let canonical = rgb.hex();
                            set_color_dialog_draft(&ui, rgb, &canonical);
                            remember_recent_color(&mut s.settings, &canonical);
                            let _ = s.settings.save(&s.store);
                            sync_studio_to_ui(&ui, &s.settings);
                        }
                    } else {
                        if hex.is_empty() || !apply_draft_token_color(&mut s.settings, &target, &hex)
                        {
                            continue;
                        }
                        remember_recent_color(&mut s.settings, &hex);
                        let _ = s.settings.save(&s.store);
                        apply_theme_to_ui(&ui, &s.settings);
                        sync_settings_to_ui(&ui, &s.settings);
                        sync_studio_to_ui(&ui, &s.settings);
                        let lang = s.settings.content.language.clone();
                        let label = theme_token_def(&target)
                            .map(|d| localization::host_text(&lang, d.label_key))
                            .unwrap_or_else(|| localization::host_text(&lang, "token.primary"));
                        ui.set_studio_status(
                            localization::host_format(&lang, "studio_picked", &[&hex, &label])
                                .into(),
                        );
                    }
                }
            },
        );
    }
    state.borrow_mut().studio_pick_timer = Some(studio_pick_timer);
    // Fast timer for the Dynamic Island visualizer (~30 fps). Reads the real WASAPI
    // process-loopback analysis of Aira's own audio, drops/blends envelope values and pushes
    // geometry props. Only runs while the island is open, playing and the style is reactive;
    // capture thread and timer are stopped otherwise.
    let island_wave_timer = slint::Timer::default();
    {
        let state_timer = Rc::downgrade(&state);
        island_wave_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(33),
            move || {
                if let Some(state) = state_timer.upgrade() {
                    state.borrow_mut().tick_island_wave();
                }
            },
        );
        island_wave_timer.stop();
    }
    {
        let mut st = state.borrow_mut();
        st.background_timer = Some(background_timer);
        st.island_wave_timer = Some(island_wave_timer);
    }

    // Pull decoded video frames into Slint at ~30 Hz only while inline video is actually active.
    // The timer is stopped in idle/audio-only playback so it cannot wake the UI thread at 60 Hz.
    // mpv signals new frames at video fps; Kotlin's VlcVideoFrameSurface also caps near 30 fps.
    let video_timer = slint::Timer::default();
    {
        let state_timer = state.clone();
        let ui_weak = ui.as_weak();
        video_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(33),
            move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let mut st = state_timer.borrow_mut();
                    st.sync_video_surface(&ui);
                }
            },
        );
        video_timer.stop();
    }
    state.borrow_mut().video_timer = Some(video_timer);

    if !startup_silent {
        ui.show()?;
    }
    {
        let st = state.borrow_mut();
        // Main window must behave like a normal window; never inherit topmost styling.
        st.ensure_main_window_normal(&ui);
    }
    if let Some(hwnd) = main_window_hwnd(&ui) {
        // Force the embedded Aira icon onto the freshly shown window (the Slint winit window
        // otherwise carries a generic default icon until something explicitly assigns it).
        platform_win::apply_window_icon(hwnd, 1);
        let nav_tx = event_tx.clone();
        if !platform_win::install_mouse_navigation_hook(hwnd, move |event| {
            let _ = nav_tx.send(UiEvent::Platform(event));
        }) {
            eprintln!("[platform] failed to install mouse back/forward hook");
        } else if !platform_win::enable_file_drop(hwnd) {
            eprintln!("[platform] failed to enable wallpaper file drop");
        }
    }
    {
        let scale = ui.window().scale_factor().max(1.0);
        let logical = restored_window.physical_to_logical(scale);
        ui.window().set_size(slint::LogicalSize::new(
            logical.width as f32,
            logical.height as f32,
        ));
        if restored_window.has_saved_position() {
            ui.window().set_position(slint::WindowPosition::Physical(
                slint::PhysicalPosition::new(restored_window.x, restored_window.y),
            ));
        } else {
            ui.window().set_position(slint::WindowPosition::Physical(
                slint::PhysicalPosition::new(40, 40),
            ));
        }
        if restored_window.maximized {
            ui.window().set_maximized(true);
        }
    }
    {
        let st = state.borrow();
        apply_dark_titlebar(&ui, &st.settings);
    }
    if let Some(link) = startup_link {
        state.borrow_mut().handle_deep_link(&ui, link);
    }
    let auto_check_updates = state.borrow().settings.updates.auto_check_for_updates;
    if auto_check_updates {
        state.borrow_mut().check_for_updates(&ui, false);
    }
    {
        // Old DesktopApp: closing the main window hides it to the tray and keeps playback,
        // the Dynamic Island and timers alive. Without a tray there is nothing to restore from,
        // so closing quits. `--silent` starts hidden, hence the loop must survive a hidden window.
        let close_state = state.clone();
        let close_ui = ui.as_weak();
        ui.window().on_close_requested(move || match close_ui.upgrade() {
            Some(ui) => close_state.borrow_mut().on_close_requested(&ui),
            None => slint::CloseRequestResponse::HideWindow,
        });
    }
    slint::run_event_loop_until_quit()?;
    {
        let mut st = state.borrow_mut();
        if let Some(mut session) = st.media_session.take() {
            session.close();
        }
        st.persist_queue_state();
        st.save_window_state_now(&ui);
        st.flush_background_save();
        st.flush_panel_opacity_save();
        st.flush_island_sensitivity_save();
        st.flush_live_eq_apply();
    }
    drop(timer);
    Ok(())
}

/// Windows draws the non-client caption: ask DWM for a dark caption matching the Aira theme.
#[cfg(target_os = "windows")]
fn apply_dark_titlebar(ui: &AppWindow, settings: &AppSettings) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let handle = ui.window().window_handle();
    let Ok(handle) = handle.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let hwnd = win32.hwnd.get() as isize;
    let theme = theme_from_settings(settings);
    fn colorref(c: Rgba) -> u32 {
        ((c.b as u32) << 16) | ((c.g as u32) << 8) | (c.r as u32)
    }
    platform_win::apply_titlebar_theme(
        hwnd,
        theme.dark,
        colorref(theme.colors.surface),
        colorref(theme.colors.on_surface),
        colorref(theme.colors.surface),
    );
}

#[cfg(not(target_os = "windows"))]
fn apply_dark_titlebar(_ui: &AppWindow, _settings: &AppSettings) {}

fn theme_from_settings(settings: &AppSettings) -> Theme {
    derived_theme(
        settings.appearance.theme_mode,
        &settings.appearance.primary_color,
        &settings.appearance.background_color,
        &settings.appearance.surface_color,
        &settings.appearance.text_color,
        &settings.appearance.secondary_text_color,
        &settings.appearance.theme_overrides,
    )
}

/// Derive a semantic theme from the four key colours plus advanced token overrides.
#[allow(clippy::too_many_arguments)]
fn derived_theme(
    mode: aira_core::settings::ThemeMode,
    primary: &str,
    background: &str,
    surface: &str,
    text: &str,
    secondary_text: &str,
    overrides: &std::collections::BTreeMap<String, String>,
) -> Theme {
    Theme::derive_with_overrides(
        &ThemeInput {
            mode,
            primary: primary.to_string(),
            background: background.to_string(),
            surface: surface.to_string(),
            text: text.to_string(),
            secondary_text: secondary_text.to_string(),
        },
        overrides,
    )
}

fn slint_color(c: Rgba) -> slint::Color {
    slint::Color::from_argb_u8(c.a, c.r, c.g, c.b)
}

fn apply_theme_to_ui(ui: &AppWindow, settings: &AppSettings) {
    let theme = theme_from_settings(settings);
    let c = &theme.colors;
    let p = &theme.palette;
    ui.set_theme_background(slint_color(c.background));
    ui.set_theme_surface(slint_color(c.surface));
    ui.set_theme_player_panel(slint_color(c.player_panel));
    ui.set_theme_surface_variant(slint_color(c.surface_variant));
    ui.set_theme_surface_bright(slint_color(c.surface_bright));
    ui.set_theme_surface_dim(slint_color(c.surface_dim));
    ui.set_theme_surface_container_lowest(slint_color(c.surface_container_lowest));
    ui.set_theme_surface_container_low(slint_color(c.surface_container_low));
    ui.set_theme_surface_container(slint_color(c.surface_container));
    ui.set_theme_surface_container_high(slint_color(c.surface_container_high));
    ui.set_theme_surface_container_highest(slint_color(c.surface_container_highest));
    // Old Kotlin shimmerBackground was #7E383737 (49% alpha basalt) and shimmerLine #4D4848.
    // Keep the same alpha/contrast recipe but derive the hue from the active theme's
    // surfaceVariant/onSurface so light, custom and photo backgrounds stay coherent.
    ui.set_theme_shimmer_base(slint_color(c.surface_variant.with_alpha(0x7E)));
    ui.set_theme_shimmer_highlight(slint_color(aira_core::theme::lerp_color(
        c.surface_variant,
        c.on_surface,
        0.16,
    )));
    ui.set_theme_surface_tint(slint_color(c.surface_tint));
    ui.set_theme_primary(slint_color(c.primary));
    ui.set_theme_on_primary(slint_color(c.on_primary));
    ui.set_theme_primary_container(slint_color(c.primary_container));
    ui.set_theme_on_primary_container(slint_color(c.on_primary_container));
    ui.set_theme_secondary(slint_color(c.secondary));
    ui.set_theme_on_secondary(slint_color(c.on_secondary));
    ui.set_theme_secondary_container(slint_color(c.secondary_container));
    ui.set_theme_on_secondary_container(slint_color(c.on_secondary_container));
    ui.set_theme_tertiary(slint_color(c.tertiary));
    ui.set_theme_on_tertiary(slint_color(c.on_tertiary));
    ui.set_theme_tertiary_container(slint_color(c.tertiary_container));
    ui.set_theme_on_tertiary_container(slint_color(c.on_tertiary_container));
    ui.set_theme_text(slint_color(c.on_surface));
    ui.set_theme_on_background(slint_color(c.on_background));
    ui.set_theme_on_surface(slint_color(c.on_surface));
    ui.set_theme_on_surface_variant(slint_color(c.on_surface_variant));
    ui.set_theme_outline(slint_color(c.outline));
    ui.set_theme_outline_variant(slint_color(c.outline_variant));
    ui.set_theme_error(slint_color(c.error));
    ui.set_theme_on_error(slint_color(c.on_error));
    ui.set_theme_error_container(slint_color(c.error_container));
    ui.set_theme_on_error_container(slint_color(c.on_error_container));
    ui.set_theme_inverse_surface(slint_color(c.inverse_surface));
    ui.set_theme_inverse_on_surface(slint_color(c.inverse_on_surface));
    ui.set_theme_inverse_primary(slint_color(c.inverse_primary));
    ui.set_theme_palette_ground(slint_color(p.ground));
    ui.set_theme_palette_surface1(slint_color(p.surface1));
    ui.set_theme_palette_surface2(slint_color(p.surface2));
    ui.set_theme_palette_hairline(slint_color(p.hairline));
    ui.set_theme_palette_ink(slint_color(p.ink));
    ui.set_theme_palette_muted(slint_color(p.muted));
    let (g1, g2) = theme.accent_brush();
    ui.set_theme_accent_gradient_start(slint_color(g1));
    ui.set_theme_accent_gradient_end(slint_color(g2));
    let volume = aira_core::theme::liquid_control_tokens(&theme);
    ui.set_theme_volume_card(slint_color(volume.card));
    ui.set_theme_volume_vessel(slint_color(volume.vessel));
    ui.set_theme_volume_liquid_top(slint_color(volume.liquid_top));
    ui.set_theme_volume_liquid_bottom(slint_color(volume.liquid_bottom));
    ui.set_theme_volume_meniscus(slint_color(volume.meniscus));
    ui.set_theme_volume_icon_accent(slint_color(volume.icon_accent));
    ui.set_theme_volume_icon_on_open(slint_color(volume.icon_on_open));
    ui.set_theme_volume_shadow(slint_color(volume.shadow));
    ui.set_theme_dark(theme.dark);
    let preset = find_theme_preset(
        &settings.appearance.background_color,
        &settings.appearance.surface_color,
        &settings.appearance.text_color,
        &settings.appearance.primary_color,
    )
    .map(|p| p.id)
    .unwrap_or("custom");
    ui.set_theme_preset(preset.into());
    ui.set_theme_primary_hex(c.primary.hex().into());
    ui.set_theme_background_hex(c.background.hex().into());
    ui.set_theme_surface_hex(c.surface.hex().into());
    ui.set_theme_text_hex(c.on_surface.hex().into());
    ui.set_theme_secondary_hex(c.on_surface_variant.hex().into());
    ui.set_theme_secondary_raw(settings.appearance.secondary_text_color.clone().into());

    let mini = &settings.desktop.mini_player;
    ui.set_mini_theme_enabled(mini.theme_enabled);
    let mini_bg = if mini.theme_enabled {
        aira_core::theme::parse_hex(&mini.background_color).unwrap_or(c.surface)
    } else {
        c.surface
    };
    let mini_accent = if mini.theme_enabled {
        aira_core::theme::parse_hex(&mini.accent_color).unwrap_or(c.primary)
    } else {
        c.primary
    };
    ui.set_mini_player_background(slint_color(mini_bg));
    ui.set_mini_player_accent(slint_color(mini_accent));
    ui.set_mini_player_background_hex(mini_bg.hex().into());
    ui.set_mini_player_accent_hex(mini_accent.hex().into());
    apply_dark_titlebar(ui, settings);
}

// ---------------------------------------------------------------------------
// Theme Studio helpers (host side)
// ---------------------------------------------------------------------------

fn studio_group_def(id: &str) -> Option<&'static ThemeTokenGroup> {
    THEME_TOKEN_GROUPS.iter().find(|g| g.id == id)
}

#[allow(clippy::too_many_arguments)]
fn theme_preset_card(
    id: String,
    name: String,
    badge: String,
    builtin: bool,
    active: bool,
    overridden: bool,
    theme: &Theme,
    wallpaper: Option<&CardWallpaperPreview>,
) -> ThemePresetCard {
    let c = &theme.colors;
    ThemePresetCard {
        id: id.into(),
        name: name.into(),
        badge: badge.into(),
        builtin,
        active,
        overridden,
        background: slint_color(c.background),
        surface: slint_color(c.surface),
        surface_low: slint_color(c.surface_container_low),
        surface_high: slint_color(c.surface_container_high),
        surface_highest: slint_color(c.surface_container_highest),
        accent: slint_color(c.primary),
        on_accent: slint_color(c.on_primary),
        text: slint_color(c.on_surface),
        muted: slint_color(c.on_surface_variant),
        outline: slint_color(c.outline_variant),
        preview_wallpaper: wallpaper
            .map(|w| w.image.clone())
            .unwrap_or_default(),
        has_wallpaper: wallpaper.is_some(),
        wallpaper_aspect: wallpaper.map(|w| w.aspect).unwrap_or(16.0 / 9.0),
        wallpaper_fit: wallpaper
            .map(|w| w.fit.to_string())
            .unwrap_or_else(|| "cover".to_string())
            .into(),
        wallpaper_scale: wallpaper.map(|w| w.scale).unwrap_or(1.0),
        wallpaper_offset_x: wallpaper.map(|w| w.offset_x).unwrap_or(0.0),
        wallpaper_offset_y: wallpaper.map(|w| w.offset_y).unwrap_or(0.0),
        wallpaper_opacity: wallpaper.map(|w| w.opacity).unwrap_or(0.85),
        dark: theme.dark,
    }
}

/// Rebuild every Theme Studio model/property from settings: gallery cards (built-in + custom),
/// preview draft tokens, active editor rows for the selected group, recent dropper colours and
/// the contrast validation banner. Never touches the runtime Theme.
fn sync_studio_to_ui(ui: &AppWindow, settings: &AppSettings) {
    let lang = settings.content.language.as_str();
    let a = &settings.appearance;
    let theme = theme_from_settings(settings);
    let c = &theme.colors;
    ui.set_studio_pv_bg(slint_color(c.background));
    ui.set_studio_pv_surface(slint_color(c.surface));
    ui.set_studio_pv_player_panel(slint_color(c.player_panel));
    ui.set_studio_pv_surface_low(slint_color(c.surface_container_low));
    ui.set_studio_pv_surface_high(slint_color(c.surface_container_high));
    ui.set_studio_pv_surface_highest(slint_color(c.surface_container_highest));
    ui.set_studio_pv_accent(slint_color(c.primary));
    ui.set_studio_pv_on_accent(slint_color(c.on_primary));
    ui.set_studio_pv_text(slint_color(c.on_surface));
    ui.set_studio_pv_muted(slint_color(c.on_surface_variant));
    ui.set_studio_pv_outline(slint_color(c.outline_variant));
    ui.set_studio_pv_dark(theme.dark);
    ui.set_studio_pv_rail_opacity(a.navigation_rail_opacity);
    ui.set_studio_pv_mini_opacity(a.mini_player_bar_opacity);
    ui.set_studio_pv_pane_opacity(a.now_playing_pane_opacity);
    ui.set_studio_pv_chips_opacity(a.chips_opacity);
    ui.set_studio_pv_cards_opacity(a.cards_opacity);
    ui.set_studio_pv_dialogs_opacity(a.dialogs_opacity);
    ui.set_studio_pv_panels_opacity(a.panels_opacity);

    let active = a.theme_active_preset.trim().to_string();
    let (active_name, is_builtin) = if let Some(id) = active.strip_prefix("custom:") {
        match a.find_custom_preset(id) {
            Some(p) => (p.name.clone(), false),
            None => ("Graphite".to_string(), true),
        }
    } else if let Some(base) = active.strip_prefix("builtin:") {
        let name = WAVORA_THEME_PRESETS
            .iter()
            .find(|p| p.id == base)
            .map(|p| p.label.to_string())
            .unwrap_or_else(|| "Graphite".to_string());
        (name, true)
    } else {
        ("Graphite".to_string(), true)
    };
    ui.set_studio_active_id(active.clone().into());
    ui.set_studio_active_name(active_name.into());
    ui.set_studio_active_builtin(is_builtin);
    // Built-in presets are immutable: edits can only be kept by saving a separate custom theme.
    ui.set_studio_active_overridden(false);

    let target = ui.get_studio_dropper_target().to_string();
    let target_label = theme_token_def(&target)
        .map(|d| localization::host_text(lang, d.label_key))
        .unwrap_or_else(|| localization::host_text(lang, "token.primary"));
    ui.set_studio_dropper_target_label(target_label.into());

    // ---- Gallery cards (filtered live by the preset search query) ----
    // Each custom card previews the wallpaper referenced by its preset (library id, saved
    // snapshot or legacy path) with that wallpaper's fit/scale/offset/opacity; presets without
    // a wallpaper (or whose asset is missing) show the theme colours only. Built-in cards are
    // always rendered from the pristine preset definition and cannot be overridden in place.
    let preset_query = ui.get_studio_preset_query().trim().to_lowercase();
    let mut cards: Vec<ThemePresetCard> = Vec::new();
    for preset in WAVORA_THEME_PRESETS {
        if !preset_query.is_empty() && !preset.label.to_lowercase().contains(&preset_query) {
            continue;
        }
        let card_theme = Theme::derive(&builtin_preset_input(preset.id).unwrap_or_default());
        let id = format!("builtin:{}", preset.id);
        let badge = localization::host_text(lang, "studio_badge_builtin");
        cards.push(theme_preset_card(
            id.clone(),
            preset.label.to_string(),
            badge,
            true,
            active == id,
            false,
            &card_theme,
            None,
        ));
    }
    for preset in &a.theme_presets {
        if !preset_query.is_empty() && !preset.name.to_lowercase().contains(&preset_query) {
            continue;
        }
        let card_theme = derived_theme(
            preset.theme_mode,
            &preset.primary_color,
            &preset.background_color,
            &preset.surface_color,
            &preset.text_color,
            &preset.secondary_text_color,
            &preset.overrides,
        );
        let id = format!("custom:{}", preset.id);
        let wallpaper = preset_card_wallpaper(
            ui,
            a,
            &preset.wallpaper_id,
            preset.wallpaper_settings.as_ref(),
            &preset.wallpaper,
        );
        cards.push(theme_preset_card(
            id.clone(),
            preset.name.clone(),
            localization::host_text(lang, "studio_badge_custom"),
            false,
            active == id,
            false,
            &card_theme,
            wallpaper.as_ref(),
        ));
    }
    ui.set_studio_presets(ModelRc::new(VecModel::from(cards)));

    // ---- Editor token rows for the selected group ----
    let group_id = ui.get_studio_group().to_string();
    let (group_label, rows) = if group_id == "opacity" {
        (
            localization::host_text(lang, "group.opacity"),
            Vec::<ThemeTokenRow>::new(),
        )
    } else {
        let group = studio_group_def(&group_id)
            .or_else(|| studio_group_def("common"))
            .expect("common token group exists");
        let label = localization::host_text(lang, group.label_key);
        let mut rows = Vec::new();
        for token in group.tokens {
            let Some(color) = theme_token_color(&theme, token.id) else {
                continue;
            };
            rows.push(ThemeTokenRow {
                id: token.id.into(),
                group: group.id.into(),
                label: localization::host_text(lang, token.label_key).into(),
                hex: color.hex().into(),
                swatch: slint_color(color),
                overridden: !token.core && a.theme_overrides.contains_key(token.id),
                core: token.core,
            });
        }
        (label, rows)
    };
    ui.set_studio_group_label(group_label.into());
    ui.set_studio_token_rows(ModelRc::new(VecModel::from(rows)));

    // ---- Recent Dynamic Dropper colours ----
    let recent: Vec<RecentColor> = a
        .theme_recent_colors
        .iter()
        .filter_map(|hex| {
            aira_core::theme::parse_hex(hex).map(|color| RecentColor {
                hex: hex.clone().into(),
                swatch: slint_color(color),
            })
        })
        .collect();
    ui.set_studio_recent(ModelRc::new(VecModel::from(recent)));

    // ---- Contrast validation warning ----
    let warnings = theme_contrast_warnings(&theme);
    if let Some(first) = warnings.first() {
        let mut text = localization::host_format(
            lang,
            "theme_contrast_warning",
            &[
                &localization::host_text(lang, first.token_key),
                &localization::host_text(lang, first.against_key),
                &format!("{:.1}", first.ratio),
                &format!("{:.1}", first.required),
            ],
        );
        if warnings.len() > 1 {
            text.push(' ');
            text.push_str(&localization::host_format(
                lang,
                "theme_contrast_more",
                &[&(warnings.len() - 1).to_string()],
            ));
        }
        ui.set_studio_contrast(text.into());
    } else {
        ui.set_studio_contrast("".into());
    }
}

/// Built-in preset id that the current draft is based on (used by Restore and saved copies).
fn active_base_builtin_id(settings: &AppSettings) -> String {
    let a = &settings.appearance;
    if let Some(base) = a.theme_active_preset.strip_prefix("builtin:") {
        if WAVORA_THEME_PRESETS.iter().any(|p| p.id == base) {
            return base.to_string();
        }
    }
    if let Some(id) = a.theme_active_preset.strip_prefix("custom:") {
        if let Some(preset) = a.find_custom_preset(id) {
            if WAVORA_THEME_PRESETS.iter().any(|p| p.id == preset.base_preset) {
                return preset.base_preset.clone();
            }
        }
    }
    "graphite".to_string()
}

fn pack_custom_palette(a: &aira_core::settings::AppearanceSettings) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        a.background_color, a.surface_color, a.text_color, a.primary_color, a.secondary_text_color
    )
}

/// Apply one token value to the Theme Studio draft (settings.appearance). Core tokens update
/// the four key colours; advanced tokens go to the override map; anything unknown is rejected.
fn apply_draft_token_color(settings: &mut AppSettings, token: &str, raw_hex: &str) -> bool {
    let trimmed = raw_hex.trim();
    if token == "secondary-text" {
        let a = &mut settings.appearance;
        if trimmed.eq_ignore_ascii_case("auto") {
            a.secondary_text_color = "auto".to_string();
        } else if let Some(color) = aira_core::theme::parse_hex(trimmed) {
            a.secondary_text_color = color.hex();
        } else {
            return false;
        }
        a.custom_palette = pack_custom_palette(a);
        return true;
    }
    let Some(color) = aira_core::theme::parse_hex(trimmed) else {
        return false;
    };
    let hex = color.hex();
    let a = &mut settings.appearance;
    match token {
        "background" | "surface" | "primary" | "text" => {
            match token {
                "background" => a.background_color = hex,
                "surface" => a.surface_color = hex,
                "primary" => a.primary_color = hex,
                _ => a.text_color = hex,
            }
            a.custom_palette = pack_custom_palette(a);
            true
        }
        other if is_overridable_theme_token(other) => {
            a.theme_overrides.insert(other.to_string(), hex);
            true
        }
        _ => false,
    }
}

/// Resolve the saved (persisted) colour of one token in the active theme/preset/override.
/// Used by Restore so it returns to the last saved value, never the built-in default unless
/// that is what the active preset/override actually stores.
fn saved_token_color_for_active(settings: &AppSettings, token: &str) -> Option<String> {
    let a = &settings.appearance;
    let active = a.theme_active_preset.trim();
    let theme = if let Some(id) = active.strip_prefix("custom:") {
        let p = a.find_custom_preset(id)?;
        derived_theme(
            p.theme_mode,
            &p.primary_color,
            &p.background_color,
            &p.surface_color,
            &p.text_color,
            &p.secondary_text_color,
            &p.overrides,
        )
    } else if let Some(base) = active.strip_prefix("builtin:") {
        Theme::derive(&builtin_preset_input(base)?)
    } else {
        Theme::derive(&builtin_preset_input("graphite")?)
    };
    theme_token_color(&theme, token).map(|c| c.hex())
}

fn saved_secondary_text_for_active(settings: &AppSettings) -> String {
    let a = &settings.appearance;
    let active = a.theme_active_preset.trim();
    if let Some(id) = active.strip_prefix("custom:") {
        if let Some(p) = a.find_custom_preset(id) {
            return p.secondary_text_color.clone();
        }
    }
    "auto".to_string()
}

/// Saved element opacities of the active theme/preset (built-ins use pristine defaults).
fn saved_opacities_for_active(settings: &AppSettings) -> ThemeOpacities {
    let a = &settings.appearance;
    let active = a.theme_active_preset.trim();
    if let Some(id) = active.strip_prefix("custom:") {
        if let Some(p) = a.find_custom_preset(id) {
            return p.opacities;
        }
    }
    ThemeOpacities::default()
}

/// Restore one token to its last saved value in the active theme/preset/override (not the
/// built-in default when the preset or override stores a different value).
fn restore_draft_token(settings: &mut AppSettings, token: &str) -> bool {
    let Some(saved) = saved_token_color_for_active(settings, token) else {
        return false;
    };
    if !apply_draft_token_color(settings, token, &saved) {
        return false;
    }
    if token == "text" {
        let secondary = saved_secondary_text_for_active(settings);
        settings.appearance.secondary_text_color = secondary;
        settings.appearance.custom_palette = pack_custom_palette(&settings.appearance);
    }
    true
}

fn custom_preset_from_draft(settings: &AppSettings, id: String, name: String) -> CustomThemePreset {
    let a = &settings.appearance;
    let (wallpaper_id, wallpaper_settings, wallpaper) = a.active_wallpaper_snapshot();
    let mut preset = CustomThemePreset {
        id,
        name: name.trim().chars().take(64).collect(),
        base_preset: active_base_builtin_id(settings),
        theme_mode: a.theme_mode,
        background_color: a.background_color.clone(),
        surface_color: a.surface_color.clone(),
        text_color: a.text_color.clone(),
        primary_color: a.primary_color.clone(),
        secondary_text_color: a.secondary_text_color.clone(),
        overrides: a.theme_overrides.clone(),
        opacities: a.opacities(),
        wallpaper,
        wallpaper_id,
        wallpaper_settings,
        mini_player_theme_enabled: settings.desktop.mini_player.theme_enabled,
        mini_player_background_color: settings.desktop.mini_player.background_color.clone(),
        mini_player_accent_color: settings.desktop.mini_player.accent_color.clone(),
    };
    preset.sanitize();
    preset
}

fn next_custom_preset_id(settings: &AppSettings) -> String {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut n = 0u32;
    loop {
        let candidate = if n == 0 {
            format!("custom-{stamp}")
        } else {
            format!("custom-{stamp}-{n}")
        };
        if settings.appearance.find_custom_preset(&candidate).is_none() {
            return candidate;
        }
        n = n.saturating_add(1);
    }
}

fn load_builtin_preset_into_draft(settings: &mut AppSettings, base: &str) {
    let Some(preset) = WAVORA_THEME_PRESETS.iter().find(|p| p.id == base) else {
        return;
    };
    // Built-in presets are immutable: always load the pristine definition and ignore any
    // legacy `theme_builtin_overrides` data from older builds. Edits must be saved as a
    // separate custom preset.
    let input = builtin_preset_input(preset.id).unwrap_or_default();
    let a = &mut settings.appearance;
    a.theme_mode = input.mode;
    a.background_color = input.background;
    a.surface_color = input.surface;
    a.text_color = input.text;
    a.primary_color = input.primary;
    a.secondary_text_color = input.secondary_text;
    a.theme_overrides.clear();
    a.set_opacities(ThemeOpacities::default());
    a.apply_theme_wallpaper_reference("", None, "");
    a.custom_palette = pack_custom_palette(a);
    a.theme_active_preset = format!("builtin:{}", preset.id);
    let mp = &mut settings.desktop.mini_player;
    mp.theme_enabled = false;
    mp.background_color = "auto".to_string();
    mp.accent_color = "auto".to_string();
}

/// Built-in presets are immutable: discard any draft colours/opacities that older builds or
/// unsaved Theme Studio previews may have persisted while a built-in preset was active.
/// The wallpaper library/selection and mini-player custom colours remain untouched.
fn normalize_builtin_active_theme(settings: &mut AppSettings) {
    let active = settings.appearance.theme_active_preset.trim().to_string();
    let Some(base) = active.strip_prefix("builtin:") else {
        return;
    };
    let Some(input) = builtin_preset_input(base) else {
        return;
    };
    let a = &mut settings.appearance;
    a.theme_mode = input.mode;
    a.background_color = input.background;
    a.surface_color = input.surface;
    a.text_color = input.text;
    a.primary_color = input.primary;
    a.secondary_text_color = input.secondary_text;
    a.theme_overrides.clear();
    a.set_opacities(ThemeOpacities::default());
    a.custom_palette = pack_custom_palette(a);
}

fn load_custom_preset_into_draft(settings: &mut AppSettings, id: &str) -> bool {
    let Some(preset) = settings.appearance.find_custom_preset(id).cloned() else {
        return false;
    };
    let a = &mut settings.appearance;
    a.theme_mode = preset.theme_mode;
    a.background_color = preset.background_color;
    a.surface_color = preset.surface_color;
    a.text_color = preset.text_color;
    a.primary_color = preset.primary_color;
    a.secondary_text_color = preset.secondary_text_color;
    a.theme_overrides = preset.overrides;
    a.set_opacities(preset.opacities);
    a.apply_theme_wallpaper_reference(
        &preset.wallpaper_id,
        preset.wallpaper_settings.as_ref(),
        &preset.wallpaper,
    );
    a.custom_palette = pack_custom_palette(a);
    a.theme_active_preset = format!("custom:{id}");
    let mp = &mut settings.desktop.mini_player;
    mp.theme_enabled = preset.mini_player_theme_enabled;
    mp.background_color = preset.mini_player_background_color;
    mp.accent_color = preset.mini_player_accent_color;
    true
}

/// Apply an existing Theme Studio preset by id using the exact same draft-loading path as
/// selecting it in the gallery (built-in presets always load their pristine definition; custom
/// presets apply colours, advanced overrides and opacities). Returns false for deleted/unknown
/// preset ids so callers can fall back gracefully to the user's default theme.
fn apply_theme_preset_by_id(settings: &mut AppSettings, preset_id: &str) -> bool {
    if let Some(base) = preset_id.strip_prefix("builtin:") {
        if WAVORA_THEME_PRESETS.iter().any(|p| p.id == base) {
            load_builtin_preset_into_draft(settings, base);
            return true;
        }
        false
    } else if let Some(custom_id) = preset_id.strip_prefix("custom:") {
        load_custom_preset_into_draft(settings, custom_id)
    } else {
        false
    }
}

/// Record a Dynamic Dropper / dialog colour into the recent list and persist the draft.
fn remember_recent_color(settings: &mut AppSettings, hex: &str) {
    let mut recent = settings.appearance.theme_recent_colors.clone();
    if eyedropper::push_recent_color(&mut recent, hex) {
        settings.appearance.theme_recent_colors = recent;
    }
}

/// Launch the live Dynamic Dropper from the Theme Studio editor (toolbar button or a token's
/// eyedropper button). The picked colour is applied immediately to the draft token, added to
/// the recent colours and reflected in the editor rows + live preview.
fn start_studio_picker(ui: &AppWindow, state: &Rc<RefCell<AppState>>, target: String) {
    // The picker worker thread only sends the picked HEX through the Send channel; the
    // 50 ms studio-pick timer applies it on the UI thread with access to AppState.
    let tx = state.borrow().studio_pick_tx.clone();
    let started = eyedropper::start_picker(move |picked| {
        // Empty HEX = cancelled; the timer then clears the dialog busy state if needed.
        let _ = tx.send((target.clone(), picked.unwrap_or_default()));
    });
    if !started {
        let lang = state.borrow().settings.content.language.clone();
        ui.set_studio_status(localization::host_text(&lang, "studio_dropper_busy").into());
    }
}

/// Push the persisted Dynamic Island visualizer master + five frequency-band sensitivity
/// multipliers and selected frequency band into the Settings controls.
fn sync_island_sensitivity_to_ui(
    ui: &AppWindow,
    mini: &aira_core::settings::MiniPlayerSettings,
) {
    ui.set_island_visualizer_sensitivity(mini.island_visualizer_sensitivity);
    let bands = mini.island_visualizer_band_sensitivity;
    ui.set_island_sensitivity_bass(bands[0]);
    ui.set_island_sensitivity_low_mid(bands[1]);
    ui.set_island_sensitivity_mid(bands[2]);
    ui.set_island_sensitivity_high_mid(bands[3]);
    ui.set_island_sensitivity_treble(bands[4]);
}

/// Initial draft for the color picker dialog: returns the field text plus whether it is the
/// special "auto" secondary-text value. Mirrors the inputs the old HEX-only dialog was opened
/// with (resolved theme colours for primary/text/secondary, stored values for the other rows).
fn color_dialog_initial_state(settings: &AppSettings, section: &str) -> (String, bool) {
    let theme = theme_from_settings(settings);
    let c = &theme.colors;
    let mini = &settings.desktop.mini_player;
    if let Some(color) = theme_token_color(&theme, section) {
        return (color.hex(), false);
    }
    match section {
        "primary" => (c.primary.hex(), false),
        "background" => (c.background.hex(), false),
        "surface" => (c.surface.hex(), false),
        "text" => (c.on_surface.hex(), false),
        "secondary-text" => {
            let raw = settings.appearance.secondary_text_color.trim();
            if raw.eq_ignore_ascii_case("auto") || raw.is_empty() {
                ("auto".to_string(), true)
            } else {
                match aira_core::theme::parse_hex(raw) {
                    Some(parsed) => (parsed.hex(), false),
                    None => ("auto".to_string(), true),
                }
            }
        }
        "mini-background" => {
            let bg = if mini.theme_enabled {
                aira_core::theme::parse_hex(&mini.background_color).unwrap_or(c.surface)
            } else {
                c.surface
            };
            (bg.hex(), false)
        }
        "mini-accent" => {
            let accent = if mini.theme_enabled {
                aira_core::theme::parse_hex(&mini.accent_color).unwrap_or(c.primary)
            } else {
                c.primary
            };
            (accent.hex(), false)
        }
        _ => ("#FDC5E2".to_string(), false),
    }
}

/// Resolved RGB used by the picker preview for the "auto" secondary text colour.
fn color_dialog_auto_rgb(settings: &AppSettings) -> Rgba {
    let secondary = theme_from_settings(settings).colors.on_surface_variant;
    Rgba::new(secondary.r, secondary.g, secondary.b)
}

/// Pushes a parsed colour into the Slint dialog state: HSV sliders, live swatch, HEX field.
fn set_color_dialog_draft(ui: &AppWindow, rgb: Rgba, input: &str) {
    let (h, s, v) = rgb.to_hsv();
    ui.set_dlg_color_h(h);
    ui.set_dlg_color_s(s);
    ui.set_dlg_color_v(v);
    ui.set_dlg_color_preview(slint_color(rgb));
    ui.set_dlg_input(input.into());
    ui.set_dlg_color_valid(true);
}

fn language_code_from_label(label: &str) -> String {
    let l = label.trim();
    let lower = l.to_lowercase();
    let code = match l {
        "English" => "en-US",
        "Azərbaycan" | "Azərbaycanca" | "Azerbaijani" => "az-AZ",
        "繁體中文" | "繁體中文 (Traditional Chinese)" | "中文 (Traditional Chinese)" => "zh-Hant-TW",
        "简体中文 (Simplified Chinese)" | "中文 (Simplified Chinese)" | "中文" | "简体中文" => "zh-CN",
        "العربية" | "اللغة العربية" | "العربية (Saudi Arabia)" => "ar-SA",
        "Tiếng Việt" | "Tieng Viet" => "vi-VN",
        "Italiano" => "it-IT",
        "Deutsch" => "de-DE",
        "Русский" => "ru-RU",
        "Türkçe" | "Turkce" => "tr-TR",
        "Suomi" => "fi-FI",
        "Polski" => "pl-PL",
        "Português" | "Portugues" => "pt-PT",
        "Français" | "Francais" => "fr-FR",
        "Español" | "Espanol" => "es-ES",
        "Bahasa Indonesia" => "id-ID",
        "Українська" => "uk-UA",
        "עברית" => "iw-IL",
        "हिन्दी" => "hi-IN",
        "ไทย" | "ภาษาไทย" => "th-TH",
        "Nederlands" => "nl-NL",
        "한국어" => "ko-KR",
        "Català" => "ca-ES",
        "فارسی" => "fa-AF",
        "Български" | "български" => "bg-BG",
        "日本語" => "ja-JP",
        "Svenska" => "sv-SE",
        "Čeština" | "Cestina" => "cs-CZ",
        "Magyar" => "hu-HU",
        "Română" | "Romana" => "ro-RO",
        "Ελληνικά" => "el-GR",
        other if other.contains('-') => return other.to_string(),
        _ => {
            if lower.contains("simplified") || l.contains("简体") {
                "zh-CN"
            } else if lower.contains("traditional") || l.contains("繁體") {
                "zh-Hant-TW"
            } else if lower.contains("arabic") || l.contains("العربية") {
                "ar-SA"
            } else {
                "en-US"
            }
        }
    };
    code.to_string()
}

fn language_label_from_code(code: &str) -> &'static str {
    match code {
        "en-US" => "English",
        "vi-VN" => "Tiếng Việt",
        "it-IT" => "Italiano",
        "de-DE" => "Deutsch",
        "ru-RU" => "Русский",
        "tr-TR" => "Türkçe",
        "fi-FI" => "Suomi",
        "pl-PL" => "Polski",
        "pt-PT" => "Português",
        "fr-FR" => "Français",
        "es-ES" => "Español",
        "id-ID" => "Bahasa Indonesia",
        "ar-SA" => "العربية",
        "ja-JP" => "日本語",
        "zh-CN" => "中文",
        "zh-Hant-TW" | "zh-TW" => "繁體中文",
        "uk-UA" => "Українська",
        "iw-IL" | "he-IL" => "עברית",
        "az-AZ" => "Azərbaycanca",
        "hi-IN" => "हिन्दी",
        "th-TH" => "ไทย",
        "nl-NL" => "Nederlands",
        "ko-KR" => "한국어",
        "ca-ES" => "Català",
        "fa-AF" => "فارسی",
        "bg-BG" => "Български",
        _ => "English",
    }
}

fn eq_to_unit(db: f32) -> f32 {
    ((db + 20.0) / 40.0).clamp(0.0, 1.0)
}

fn audio_quality_label(q: AudioQuality) -> &'static str {
    q.legacy_label()
}

fn sync_settings_to_ui(ui: &AppWindow, settings: &AppSettings) {
    ui.set_account_logged_in(settings.account.logged_in);
    let account_label = if settings.account.account_name.trim().is_empty()
        || settings.account.account_name.trim() == "YouTube Music account"
    {
        localization::host_text(&settings.content.language, "youtube_music_account")
    } else {
        settings.account.account_name.clone()
    };
    ui.set_account_name(account_label.into());
    let initials = if settings.account.logged_in {
        let computed = account_initials(&settings.account.account_name, "");
        if computed.is_empty() {
            "YT".to_string()
        } else {
            computed
        }
    } else {
        String::new()
    };
    ui.set_account_initials(initials.into());
    ui.set_app_language(language_label_from_code(&settings.content.language).into());
    ui.set_onboarding_language(language_label_from_code(&settings.content.language).into());
    ui.set_content_country(settings.content.location.clone().into());
    ui.set_audio_quality(match settings.playback.audio_quality {
        AudioQuality::High => "high",
        AudioQuality::Medium => "standard",
        AudioQuality::Low => "low",
    }
    .into());
    ui.set_download_quality(audio_quality_label(settings.downloads.audio_quality).into());
    ui.set_video_quality(settings.playback.video_quality.as_str().into());
    ui.set_video_download_quality(settings.downloads.video_quality.as_str().into());
    ui.set_autoplay_video(settings.playback.watch_video_instead_of_playing_audio);
    ui.set_download_video(settings.downloads.download_video_enabled);
    ui.set_download_folder(settings.downloads.download_folder.clone().into());
    ui.set_send_listening_data(settings.privacy.send_back_to_google_enabled());
    ui.set_explicit_enabled(settings.content.explicit_content_enabled);
    ui.set_keep_playlist_offline(settings.content.keep_youtube_playlist_offline);
    ui.set_combine_local_youtube_liked(settings.content.combine_local_and_youtube_liked);
    ui.set_local_tracking(settings.privacy.local_tracking_enabled);
    ui.set_proxy_enabled(settings.network.using_proxy);
    ui.set_proxy_type(match settings.network.proxy_type {
        ProxyType::Http => "HTTP",
        ProxyType::Socks => "SOCKS",
    }
    .into());
    ui.set_proxy_host(settings.network.proxy_host.clone().into());
    ui.set_proxy_port(settings.network.proxy_port.to_string().into());
    ui.set_proxy_username_value(settings.network.proxy_username.clone().into());
    ui.set_save_playback_state(settings.playback.save_state_of_playback);
    ui.set_save_last_played(settings.playback.save_recent_song_and_queue);
    ui.set_endless_queue(settings.playback.endless_queue);
    ui.set_direct_stream(settings.network.direct_stream_enabled);
    ui.set_launch_at_startup(settings.desktop.launch_at_startup);
    ui.set_silent_startup(settings.desktop.silent_startup);
    ui.set_preload_count(settings.playback.media_preload_count.to_string().into());
    ui.set_crossfade_enabled(settings.playback.crossfade_enabled);
    ui.set_automix_enabled(settings.playback.automix_enabled);
    ui.set_crossfade_dj_mode(settings.playback.crossfade_dj_mode);
    ui.set_normalize_volume(settings.playback.normalize_volume);
    ui.set_skip_silent(settings.playback.skip_silent);
    ui.set_crossfade_duration(
        if settings.playback.crossfade_duration_ms == 0 || settings.playback.automix_enabled {
            "Auto".to_string()
        } else {
            format!("{}s", settings.playback.crossfade_duration_ms / 1000)
        }
        .into(),
    );
    ui.set_lyrics_provider(match settings.lyrics.provider {
        LyricsProvider::Lrclib => "LRCLIB",
        LyricsProvider::BetterLyrics => "BetterLyrics",
        LyricsProvider::YouTube => "YouTube transcript",
    }
    .into());
    ui.set_subtitle_language(settings.lyrics.youtube_subtitle_language.clone().into());
    ui.set_translation_enabled(settings.lyrics.translation_enabled);
    ui.set_translation_language(settings.lyrics.translation_language.clone().into());
    ui.set_update_channel(update_channel_label(settings.updates.channel).into());
    ui.set_island_expand_on_hover(settings.desktop.mini_player.island_expand_on_hover);
    ui.set_island_hide_fullscreen(settings.desktop.mini_player.island_hide_fullscreen);
    ui.set_island_visualizer_style(
        VisualizerStyle::from_code(&settings.desktop.mini_player.island_visualizer_style)
            .code()
            .into(),
    );
    sync_island_sensitivity_to_ui(ui, &settings.desktop.mini_player);
    ui.set_discord_enabled(settings.discord.rich_presence_enabled);
    ui.set_discord_button_1_label(settings.discord.button_one_label.clone().into());
    ui.set_discord_button_1_url(settings.discord.button_one_url.clone().into());
    ui.set_discord_button_2_label(settings.discord.button_two_label.clone().into());
    ui.set_discord_button_2_url(settings.discord.button_two_url.clone().into());
    ui.set_discord_small_image_url(settings.discord.small_image_url.clone().into());
    ui.set_sponsorblock_enabled(settings.sponsor_block.enabled);
    let sb_categories = settings.sponsorblock_enabled_categories();
    ui.set_sponsorblock_categories(
        localization::sponsorblock_categories(&settings.content.language, &sb_categories).into(),
    );
    let cats = &settings.sponsor_block.categories;
    ui.set_cat_sponsor(cats.sponsor);
    ui.set_cat_selfpromo(cats.selfpromo);
    ui.set_cat_interaction(cats.interaction);
    ui.set_cat_intro(cats.intro);
    ui.set_cat_outro(cats.outro);
    ui.set_cat_preview(cats.preview);
    ui.set_cat_music_offtopic(cats.music_offtopic);
    ui.set_cat_poi_highlight(cats.poi_highlight);
    ui.set_cat_filler(cats.filler);
    ui.set_backup_downloaded(settings.backup.backup_downloaded);
    ui.set_auto_check_updates(settings.updates.auto_check_for_updates);
    sync_auto_backup_ui(ui, settings);
    let appearance = &settings.appearance;
    ui.set_background_image_path(appearance.background_image.clone().into());
    ui.set_background_brightness(appearance.background_brightness);
    ui.set_background_blur(appearance.background_blur);
    ui.set_background_opacity(appearance.background_opacity);
    ui.set_background_image_opacity(appearance.background_opacity);
    ui.set_background_fit(appearance.background_fit.as_str().into());
    ui.set_background_scale(appearance.background_scale);
    ui.set_background_offset_x(appearance.background_offset_x);
    ui.set_background_offset_y(appearance.background_offset_y);
    ui.set_background_mirror_x(appearance.background_mirror_x);
    ui.set_background_mirror_y(appearance.background_mirror_y);
    ui.set_navigation_rail_opacity(appearance.navigation_rail_opacity);
    ui.set_mini_player_bar_opacity(appearance.mini_player_bar_opacity);
    ui.set_now_playing_pane_opacity(appearance.now_playing_pane_opacity);
    ui.set_chips_opacity(appearance.chips_opacity);
    ui.set_cards_opacity(appearance.cards_opacity);
    ui.set_dialogs_opacity(appearance.dialogs_opacity);
    ui.set_panels_opacity(appearance.panels_opacity);
    sync_wallpaper_library_to_ui(ui, settings);
    sync_studio_to_ui(ui, settings);
    let eq = &settings.equalizer;
    ui.set_eq_enabled(eq.enabled);
    ui.set_eq_preset(if eq.preset_name.is_empty() {
        "Flat".to_string()
    } else {
        eq.preset_name.clone()
    }
    .into());
    ui.set_eq_preamp(eq_to_unit(eq.preamp));
    ui.set_eq_band1(eq_to_unit(eq.band_amps[0]));
    ui.set_eq_band2(eq_to_unit(eq.band_amps[1]));
    ui.set_eq_band3(eq_to_unit(eq.band_amps[2]));
    ui.set_eq_band4(eq_to_unit(eq.band_amps[3]));
    ui.set_eq_band5(eq_to_unit(eq.band_amps[4]));
    ui.set_eq_band6(eq_to_unit(eq.band_amps[5]));
    ui.set_eq_band7(eq_to_unit(eq.band_amps[6]));
    ui.set_eq_band8(eq_to_unit(eq.band_amps[7]));
    ui.set_eq_band9(eq_to_unit(eq.band_amps[8]));
    ui.set_eq_band10(eq_to_unit(eq.band_amps[9]));
    sync_remix_to_ui(ui, settings);
    ui.set_app_fullscreen(false);
    ui.set_listenbrainz_enabled(settings.scrobbling.listen_brainz.enabled);
    ui.set_listenbrainz_token(settings.scrobbling.listen_brainz.token.clone().into());
    ui.set_lastfm_enabled(settings.scrobbling.last_fm.enabled);
    ui.set_lastfm_connected(!settings.scrobbling.last_fm.session_key.is_empty());
    ui.set_lastfm_username(settings.scrobbling.last_fm.username.clone().into());
    ui.set_show_login(false);
}

/// Push the combined speed/pitch state and the localized remix chip models into the UI.
///
/// Effective values are manual base composed with all enabled presets (`remix::compose`), so the
/// sheet always shows what the host actually sends to mpv (`set_rate` + asetrate/atempo chain).
fn sync_remix_to_ui(ui: &AppWindow, settings: &AppSettings) {
    let comp = remix::compose(
        settings.playback.playback_speed,
        settings.playback.pitch_semitones,
        &settings.playback.remix_effects,
    );
    let speed_label = remix::effective_speed_label(comp.effective_speed);
    ui.set_playback_speed_label(speed_label.clone().into());
    ui.set_effective_speed_label(speed_label.into());
    ui.set_effective_pitch_label(remix::effective_pitch_label(comp.effective_pitch).into());
    ui.set_base_speed(comp.base_speed);
    ui.set_base_pitch(comp.base_pitch as f32);
    ui.set_base_speed_label(playback_speed_label(comp.base_speed).into());
    ui.set_pitch_semitones(comp.base_pitch.to_string().into());
    ui.set_remix_active_count(comp.active_count as i32);

    let lang = settings.content.language.as_str();
    let items = |group: remix::RemixGroup| -> Vec<RemixEffectItem> {
        remix::REMIX_EFFECTS
            .iter()
            .filter(|effect| effect.group == group)
            .map(|effect| RemixEffectItem {
                id: effect.id.into(),
                label: remix::effect_label(effect, lang).into(),
                active: comp.active_ids.iter().any(|id| *id == effect.id),
            })
            .collect()
    };
    ui.set_remix_speed_effects(model_rc(items(remix::RemixGroup::Speed)));
    ui.set_remix_tone_effects(model_rc(items(remix::RemixGroup::SpaceAndTone)));
    let names: Vec<&str> = comp
        .active_ids
        .iter()
        .filter_map(|id| remix::find(id))
        .map(|effect| remix::effect_label(effect, lang))
        .collect();
    ui.set_remix_active_names(
        if names.is_empty() {
            String::new()
        } else {
            names.join(" · ")
        }
        .into(),
    );
}

fn open_external_url(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = url;
    }
}

/// Adds local listening-based shelves ahead of remote shelves so Home reflects what this
/// user actually plays even when signed out or YouTube Music returns generic charts.
fn augment_personal_home_sections(store: &Store, sections: &mut Vec<aira_core::HomeSection>, lang: &str) {
    let mut existing: HashSet<String> = sections
        .iter()
        .map(|s| s.title.trim().to_lowercase())
        .collect();
    let mut rows: Vec<aira_core::HomeSection> = Vec::new();
    let mut push = |title: &str, cards: Vec<Card>| {
        if cards.is_empty() || !existing.insert(title.to_lowercase()) {
            return;
        }
        rows.push(aira_core::HomeSection { title: title.to_string(), cards });
    };

    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64 | 1)
        .unwrap_or(1);
    let mix: Vec<Card> = generate_local_mix(store, seed, 18)
        .into_iter()
        .map(card_from_track)
        .collect();
    if mix.len() >= 3 {
        push("Made for you", mix);
    }

    let recent: Vec<Card> = store
        .recent_tracks(18)
        .unwrap_or_default()
        .into_iter()
        .filter(|track| !store.is_disliked(&track.id))
        .map(card_from_track)
        .collect();
    if recent.len() >= 3 {
        push("Jump back in", recent);
    }

    let followed: Vec<Card> = store
        .followed_artists(18)
        .unwrap_or_default()
        .into_iter()
        .map(|artist| Card {
            key: format!("artist:{}", artist.id),
            kind: CardKind::Artist,
            id: artist.id,
            title: artist.name,
            subtitle: localization::host_text(lang, "artist_label").into(),
            thumbnail: artist.thumbnail,
            round: true,
            track: None,
            playlist_id: None,
        })
        .collect();
    push("Artists you follow", followed);

    let albums: Vec<Card> = store
        .saved_albums(18)
        .unwrap_or_default()
        .into_iter()
        .filter(|card| card.kind == CardKind::Album)
        .collect();
    push("Albums in your library", albums);

    let playlists: Vec<Card> = store
        .saved_playlists(18)
        .unwrap_or_default()
        .into_iter()
        .filter(|card| card.kind == CardKind::Playlist)
        .collect();
    push("Playlists in your library", playlists);

    let liked: Vec<Card> = store
        .liked_tracks(18)
        .unwrap_or_default()
        .into_iter()
        .filter(|track| !store.is_disliked(&track.id))
        .map(card_from_track)
        .collect();
    push("Liked songs", liked);

    if !rows.is_empty() {
        rows.append(sections);
        *sections = rows;
    }
}

/// Publish the active Home shelves to Slint. Each row keeps a reference to the same
/// `VecModel<CardItem>` stored in the host, so asynchronous artwork updates and rating
/// updates keep working without rebuilding. While a Home chip / Explore shortcut is active
/// the in-place overlay rows and shortcuts replace the base feed (the base stays cached).
fn sync_home_rows_ui(ui: &AppWindow, st: &AppState) {
    let overlay = !st.home_overlay_kind.is_empty();
    let rows: Vec<HomeRowItem> = if overlay {
        (0..MAX_HOME_ROWS)
            .filter(|&i| !st.home_overlay_rows[i].entries.is_empty())
            .map(|i| HomeRowItem {
                title: st.home_overlay_row_titles[i].clone().into(),
                list_key: format!("home-overlay-row{}", i + 1).into(),
                items: ModelRc::from(st.home_overlay_rows[i].model.clone()),
            })
            .collect()
    } else {
        (0..st.rows.len())
            .filter(|&i| !st.rows[i].entries.is_empty())
            .map(|i| HomeRowItem {
                title: st.home_row_titles[i].clone().into(),
                list_key: format!("home-row{}", i + 1).into(),
                items: ModelRc::from(st.rows[i].model.clone()),
            })
            .collect()
    };
    ui.set_home_rows(model_rc(rows));
    let chips: Vec<GenreChip> = if overlay {
        st.home_overlay_shortcuts
            .iter()
            .enumerate()
            .map(|(i, shortcut)| GenreChip {
                id: format!("overlay-{i}").into(),
                name: shortcut.title.clone().into(),
            })
            .collect()
    } else {
        st.home_shortcuts
            .iter()
            .enumerate()
            .map(|(i, shortcut)| GenreChip {
                id: i.to_string().into(),
                name: shortcut.title.clone().into(),
            })
            .collect()
    };
    ui.set_home_shortcuts(model_rc(chips));
    ui.set_home_overlay_mode(overlay);
    ui.set_home_overlay_loading(overlay && st.home_overlay_loading);
    ui.set_home_overlay_title(st.home_overlay_title.clone().into());
    ui.set_home_genre_mode(overlay && st.home_overlay_kind == "genre");
    ui.set_home_has_more(!overlay && st.home_continuation.is_some());
    ui.set_home_loading_more(st.home_loading_more);
    ui.set_home_more_failed(st.home_more_failed);
}

fn install_models(ui: &AppWindow, st: &AppState) {
    ui.set_quick_items(ModelRc::from(st.quick.model.clone()));
    sync_home_rows_ui(ui, st);
    ui.set_account_mixes(ModelRc::from(st.account_mixes.model.clone()));
    ui.set_search_items(ModelRc::from(st.search.model.clone()));
    ui.set_search_videos(ModelRc::from(st.search_videos.model.clone()));
    ui.set_search_suggestion_cards(ModelRc::from(st.search_suggestions.model.clone()));
    ui.set_search_albums(ModelRc::from(st.search_albums.model.clone()));
    ui.set_search_artists(ModelRc::from(st.search_artists.model.clone()));
    ui.set_search_playlists(ModelRc::from(st.search_playlists.model.clone()));
    ui.set_liked_items(ModelRc::from(st.liked.model.clone()));
    ui.set_disliked_items(ModelRc::from(st.disliked.model.clone()));
    ui.set_recent_items(ModelRc::from(st.recent.model.clone()));
    ui.set_followed_artists(ModelRc::from(st.followed_artists.model.clone()));
    ui.set_saved_albums(ModelRc::from(st.saved_albums.model.clone()));
    ui.set_saved_playlists(ModelRc::from(st.saved_playlists.model.clone()));
    ui.set_saved_tracks(ModelRc::from(st.saved_tracks.model.clone()));
    ui.set_library_downloaded(ModelRc::from(st.downloaded_tracks.model.clone()));
    ui.set_queue_items(ModelRc::from(st.queue_list.model.clone()));
    ui.set_local_playlists(ModelRc::from(st.local_playlists.model.clone()));
    ui.set_detail_tracks(ModelRc::from(st.detail_tracks.model.clone()));
    ui.set_detail_cards_a(ModelRc::from(st.detail_cards[0].model.clone()));
    ui.set_detail_cards_b(ModelRc::from(st.detail_cards[1].model.clone()));
    ui.set_detail_cards_c(ModelRc::from(st.detail_cards[2].model.clone()));
    ui.set_detail_cards_d(ModelRc::from(st.detail_cards[3].model.clone()));
    ui.set_detail_cards_e(ModelRc::from(st.detail_cards[4].model.clone()));
    ui.set_more_albums_items(ModelRc::from(st.more_albums.model.clone()));
    ui.set_stats_artists(ModelRc::from(st.stats_artists.model.clone()));
    ui.set_stats_albums(ModelRc::from(st.stats_albums.model.clone()));
    ui.set_stats_tracks(ModelRc::from(st.stats_tracks.model.clone()));
}

fn install_callbacks(
    ui: &AppWindow,
    state: &Rc<RefCell<AppState>>,
    _event_tx: &Sender<UiEvent>,
) {
    let weak = ui.as_weak();
    aira_ui::local_search::install(ui);
    state.borrow_mut().wave_ui = Some(weak.clone());
    track_credits::install(ui, state);

    // ---- Queue virtualization: Slint reports the rendered row window; host loads covers
    // for that window only instead of enqueueing all 600+ queue entries at once. ----
    {
        let signal = state.borrow().queue_range_signal.clone();
        ui.on_queue_visible_range(move |start, end| {
            signal.set((start, end));
        });
    }
    // ---- Material You wave progress bars: shared scrub callbacks, geometry + 60 Hz tick ----
    {
        // Layout-reported bar sizes (logical px); stored outside AppState to stay re-entrancy
        // safe while the state is mutably borrowed during layout/property changes.
        let metrics = state.borrow().wave_metrics.clone();
        ui.on_wave_metrics(move |id, width, height| {
            metrics
                .borrow_mut()
                .insert(id.as_str().to_string(), BarMetrics::new(width, height));
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_seek_start(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().wave_begin_scrub(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_seek_preview(move |value| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().wave_preview_scrub(&ui, value);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_seek_end(move |value| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().wave_end_scrub(&ui, value);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_wave_tick(move || {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let now = Instant::now();
            let keep = s.tick_wave(&ui);
            s.set_wave_animating(&ui, keep, now);
        });
    }

    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_nav_home(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let already_home = s.current_page == "home";
                s.forward_stack.clear();
                s.current_page = "home".into();
                ui.set_active_page("home".into());
                if already_home {
                    s.begin_refresh_home(&ui);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_nav_search(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().open_home_search(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_nav_library(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let already_library = s.current_page == "library";
                s.forward_stack.clear();
                s.current_page = "library".into();
                ui.set_active_page("library".into());
                s.refresh_library(&ui);
                s.refresh_local_playlists(&ui);
                if already_library {
                    s.begin_refresh_library(&ui);
                } else if s.account_has_cookie() && s.account_mixes.entries.is_empty() {
                    s.fetch_account_mixes(&ui);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_nav_settings(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                s.forward_stack.clear();
                s.current_page = "settings".into();
                ui.set_active_page("settings".into());
                ui.set_audio_quality(
                    match s.settings.playback.audio_quality {
                        AudioQuality::High => "high",
                        AudioQuality::Medium => "standard",
                        AudioQuality::Low => "low",
                    }
                    .into(),
                );
                ui.set_repeat_mode(s.repeat_mode.clone().into());
                ui.set_shuffle_on(s.shuffle_on);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_nav_back(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().go_back(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_nav_forward(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().go_forward(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_search(move |query| {
            let q = query.trim().to_string();
            if q.is_empty() {
                return;
            }
            let Some(ui) = w.upgrade() else { return };
            ui.set_active_page("home".into());
            ui.set_home_scroll_y(0.0);
            ui.set_search_text(q.clone().into());
            ui.set_search_tab("all".into());
            ui.set_search_field_active(false);
            ui.set_search_suggestion_terms(model_rc(Vec::<slint::SharedString>::new()));
            ui.set_is_loading(true);
            let mut s = st.borrow_mut();
            s.forward_stack.clear();
            s.current_page = "home".into();
            s.suggest_seq += 1;
            let seq = next_request_seq(&mut s.search_seq);
            let _ = s.store.add_search_history(&q);
            s.refresh_search_history(&ui);
            s.set_card_list(ListRef::SearchSuggestions, &[], 80);
            let catalog = s.catalog.clone();
            let tx = s.event_tx.clone();
            let rt = s.runtime.clone();
            rt.spawn(async move {
                let result = catalog.search_all(&q).await.map_err(|e| format!("{e:#}"));
                let _ = tx.send(UiEvent::Search { seq, result });
            });
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_search_query_edited(move |query| {
            let Some(ui) = w.upgrade() else { return };
            let q = query.trim().to_string();
            let mut s = st.borrow_mut();
            s.suggest_seq += 1;
            let seq = s.suggest_seq;
            if q.is_empty() {
                s.set_card_list(ListRef::SearchSuggestions, &[], 80);
                ui.set_search_suggestion_terms(model_rc(Vec::<slint::SharedString>::new()));
                return;
            }
            let catalog = s.catalog.clone();
            let tx = s.event_tx.clone();
            s.runtime.spawn(async move {
                tokio::time::sleep(Duration::from_millis(180)).await;
                let result = catalog
                    .suggestions(&q)
                    .await
                    .map(|s| (s.terms, s.cards))
                    .map_err(|e| format!("{e:#}"));
                let _ = tx.send(UiEvent::Suggestions { seq, result });
            });
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_search_suggest(move |query| {
            let q = query.trim().to_string();
            if q.is_empty() {
                return;
            }
            if let Some(ui) = w.upgrade() {
                ui.set_active_page("home".into());
                ui.set_home_scroll_y(0.0);
                ui.set_search_text(q.clone().into());
                ui.set_search_field_active(false);
                let mut s = st.borrow_mut();
                s.current_page = "home".into();
                s.run_search(&ui, &q);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_clear_search_history(move || {
            if let Some(ui) = w.upgrade() {
                let s = st.borrow();
                let _ = s.store.clear_search_history();
                s.refresh_search_history(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_home_genre_selected(move |id| {
            let Some(ui) = w.upgrade() else { return };
            let id = id.to_string();
            let mut s = st.borrow_mut();
            ui.set_home_scroll_y(0.0);
            if let Some(shortcut_id) = id.strip_prefix("s:") {
                // Unified Home chip strip: an enabled Explore shortcut chip behaves exactly
                // like the old embedded Explore shortcut (filters Home in place).
                s.select_home_shortcut(&ui, &format!("s:{shortcut_id}"));
                return;
            }
            if id.is_empty() {
                // "All": leave the in-place genre / shortcut feed and restore the cached base
                // Home shelves (Home header stays visible in both states).
                s.reset_home_overlay(&ui);
                if s.current_page != "home" {
                    s.page_stack.clear();
                    s.forward_stack.clear();
                    s.current_page = "home".into();
                    s.back_page = "home".into();
                    ui.set_active_page("home".into());
                }
                if s.quick.entries.is_empty() && s.rows.iter().all(|r| r.entries.is_empty()) {
                    s.fetch_home(&ui);
                }
                return;
            }
            s.begin_home_genre_view(&ui, &id);
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_play_search_video(move |idx| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut()
                    .activate_list(&ui, ListRef::SearchVideos, idx.max(0) as usize);
            }
        });
    }
    {
        let w = weak.clone();
        ui.on_set_search_tab(move |tab| {
            if let Some(ui) = w.upgrade() {
                ui.set_search_tab(tab);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_play_quick(move |idx| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut()
                    .activate_list(&ui, ListRef::Quick, idx.max(0) as usize);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_play_row(move |row, idx| {
            if let Some(ui) = w.upgrade() {
                if row > 0 {
                    let mut s = st.borrow_mut();
                    let visible_index = row as usize - 1;
                    let list = if s.home_overlay_active() {
                        let Some(row) = s.home_overlay_rows.iter().enumerate()
                            .filter(|(_, row)| !row.entries.is_empty())
                            .nth(visible_index).map(|(i, _)| i) else { return };
                        ListRef::OverlayRow(row)
                    } else {
                        let Some(row) = s.rows.iter().enumerate()
                            .filter(|(_, row)| !row.entries.is_empty())
                            .nth(visible_index).map(|(i, _)| i) else { return };
                        ListRef::Row(row)
                    };
                    s.activate_list(&ui, list, idx.max(0) as usize);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_load_more_home(move |retry| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().load_more_home(&ui, retry);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_open_account_mix(move |idx| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().activate_list(
                    &ui,
                    ListRef::AccountMixes,
                    idx.max(0) as usize,
                );
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_explore_shortcut_selected(move |id| {
            let Some(ui) = w.upgrade() else { return };
            let id = id.to_string();
            st.borrow_mut().select_home_shortcut(&ui, &id);
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_play_search(move |idx| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut()
                    .activate_list(&ui, ListRef::Search, idx.max(0) as usize);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_open_search_album(move |idx| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                if let Some(card) = s.search_albums.entries.get(idx.max(0) as usize).cloned() {
                    s.open_detail(&ui, card.kind, card.id);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_open_search_artist(move |idx| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                if let Some(card) = s.search_artists.entries.get(idx.max(0) as usize).cloned() {
                    s.open_detail(&ui, card.kind, card.id);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_open_search_playlist(move |idx| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                if let Some(card) = s.search_playlists.entries.get(idx.max(0) as usize).cloned() {
                    s.open_detail(&ui, card.kind, card.id);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_play_liked(move |idx| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut()
                    .activate_list(&ui, ListRef::Liked, idx.max(0) as usize);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_play_disliked(move |idx| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut()
                    .activate_list(&ui, ListRef::Disliked, idx.max(0) as usize);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_play_stats_track(move |idx| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut()
                    .activate_list(&ui, ListRef::StatsTracks, idx.max(0) as usize);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_row_like(move |list, idx| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let list = list.to_string();
                let idx = idx.max(0) as usize;
                let Some(track) = s.row_track(&list, idx) else { return; };
                s.toggle_track_like(&ui, &track);
                let (liked, disliked) = track_rating_flags(&s.store, &track.id);
                s.row_apply_liked(&list, idx, &track.id, liked, disliked);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_row_more(move |list, idx| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                s.show_track_menu(&ui, list.as_str(), idx.max(0) as usize);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_row_context(move |list, idx| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                s.show_track_menu(&ui, list.as_str(), idx.max(0) as usize);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_close_track_menu(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().close_track_menu(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_track_menu_like(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let Some(track) = s.track_menu_target.clone() else { return; };
                s.toggle_track_like(&ui, &track);
                if let Some((list, idx)) = s.track_menu_origin.clone() {
                    let (liked, disliked) = track_rating_flags(&s.store, &track.id);
                    s.row_apply_liked(&list, idx, &track.id, liked, disliked);
                    ui.set_track_menu_liked(liked);
                    ui.set_track_menu_disliked(disliked);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_track_menu_dislike(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let Some(track) = s.track_menu_target.clone() else { return; };
                s.toggle_track_dislike(&ui, &track);
                if let Some((list, idx)) = s.track_menu_origin.clone() {
                    let (liked, disliked) = track_rating_flags(&s.store, &track.id);
                    s.row_apply_liked(&list, idx, &track.id, liked, disliked);
                    ui.set_track_menu_liked(liked);
                    ui.set_track_menu_disliked(disliked);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_track_menu_play_next(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let Some(track) = s.track_menu_target.clone() else { return; };
                s.close_track_menu(&ui);
                s.insert_track_after_current(&ui, track, true);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_track_menu_add_queue(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let Some(track) = s.track_menu_target.clone() else { return; };
                s.insert_track_after_current(&ui, track.clone(), false);
                if s.queue.iter().any(|t| t.id == track.id) {
                    ui.set_track_menu_in_queue(true);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_track_menu_radio(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let Some(track) = s.track_menu_target.clone() else { return; };
                s.close_track_menu(&ui);
                s.radio_seq += 1;
                let seq = s.radio_seq;
                let catalog = s.catalog.clone();
                let tx = s.event_tx.clone();
                let rt = s.runtime.clone();
                rt.spawn(async move {
                    let result = catalog.radio_tracks(&track.id).await.map_err(|e| format!("{e:#}"));
                    let _ = tx.send(UiEvent::Radio { seq, result });
                });
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_track_menu_download(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let Some(track) = s.track_menu_target.clone() else { return; };
                s.download_track(&ui, track.clone());
                s.sync_track_menu_download(&ui, &track.id);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_track_menu_remove_queue(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let index = s.track_menu_queue_index(false);
                s.close_track_menu(&ui);
                drop(s);
                if let Some(index) = index {
                    ui.invoke_queue_remove(index as i32);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_track_menu_remove_playlist(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let track = s.track_menu_target.clone();
                let origin = s.track_menu_origin.clone();
                let Some(id) = s.detail_local_id else {
                    s.close_track_menu(&ui);
                    return;
                };
                if let (Some(track), Some((list, _idx))) = (track, origin) {
                    if list == "detail" {
                        let _ = s.store.remove_track_from_playlist(id, &track.id);
                        s.apply_local_detail(&ui, id);
                        s.refresh_local_playlists(&ui);
                        s.mark_local_playlist_dirty(&ui, id);
                        ui.set_status_text(localization::host_text(&s.settings.content.language, "removed_from_playlist").into());
                    }
                }
                s.close_track_menu(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_track_menu_move_up(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                if let Some((list, idx)) = s.track_menu_origin.clone() {
                    if list == "detail" && s.move_local_playlist_track(&ui, idx, -1) {
                        ui.set_status_text(localization::host_text(&s.settings.content.language, "track_order_updated").into());
                    }
                }
                let movement = s.track_menu_queue_index(true).map(|from| (from, from.saturating_sub(1)));
                s.close_track_menu(&ui);
                drop(s);
                if let Some((from, to)) = movement {
                    ui.invoke_queue_move(from as i32, to as i32);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_track_menu_move_down(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                if let Some((list, idx)) = s.track_menu_origin.clone() {
                    if list == "detail" && s.move_local_playlist_track(&ui, idx, 1) {
                        ui.set_status_text(localization::host_text(&s.settings.content.language, "track_order_updated").into());
                    }
                }
                let movement = s.track_menu_queue_index(true).map(|from| (from, from + 1));
                s.close_track_menu(&ui);
                drop(s);
                if let Some((from, to)) = movement {
                    ui.invoke_queue_move(from as i32, to as i32);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_track_menu_add_playlist(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let Some(track) = s.track_menu_target.clone() else { return; };
                s.close_track_menu(&ui);
                s.playlist_picker_track = Some(track);
                s.refresh_local_playlists(&ui);
                ui.set_show_playlist_picker(true);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_track_menu_queue_start(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let movement = s.track_menu_queue_index(true).map(|from| (from, 0));
                s.close_track_menu(&ui);
                drop(s);
                if let Some((from, to)) = movement {
                    ui.invoke_queue_move(from as i32, to as i32);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_track_menu_queue_end(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let movement = s.track_menu_queue_index(true).map(|from| (from, s.queue.len().saturating_sub(1)));
                s.close_track_menu(&ui);
                drop(s);
                if let Some((from, to)) = movement {
                    ui.invoke_queue_move(from as i32, to as i32);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_track_menu_queue_dedupe(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                if s.queue.len() >= 2 {
                    let current_id = s
                        .queue_index
                        .and_then(|i| s.queue.get(i))
                        .map(|t| t.id.clone());
                    let mut seen = HashSet::new();
                    let mut deduped = Vec::with_capacity(s.queue.len());
                    for track in s.queue.drain(..) {
                        if seen.insert(track.id.clone()) {
                            deduped.push(track);
                        }
                    }
                    let new_index = current_id.and_then(|id| deduped.iter().position(|t| t.id == id));
                    s.queue = deduped;
                    if new_index.is_some() {
                        s.queue_index = new_index;
                    } else if s.queue.is_empty() {
                        s.queue_index = None;
                    } else if let Some(cur) = s.queue_index {
                        s.queue_index = Some(cur.min(s.queue.len() - 1));
                    }
                    if s.shuffle_on {
                        let cur = s.queue_index.unwrap_or(0);
                        s.rebuild_shuffle_order(cur);
                    }
                    s.refresh_queue(&ui);
                    s.persist_queue_state();
                }
                s.close_track_menu(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_track_menu_open_album(move || {
            if let Some(ui) = w.upgrade() {
                let album_id = {
                    let mut s = st.borrow_mut();
                    let id = s
                        .track_menu_target
                        .as_ref()
                        .and_then(|t| t.album_id.clone())
                        .unwrap_or_default();
                    s.close_track_menu(&ui);
                    id
                };
                if !album_id.trim().is_empty() {
                    ui.invoke_open_album(album_id.into());
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_track_menu_share(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let Some(track) = s.track_menu_target.clone() else { return; };
                let url = format!("https://music.youtube.com/watch?v={}", track.id);
                match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(url)) {
                    Ok(()) => ui.set_status_text(s.tr("link_copied").into()),
                    Err(e) => {
                        eprintln!("[share] clipboard: {e}");
                        ui.set_status_text(s.tr("error_open_link").into());
                    }
                }
                s.close_track_menu(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_play_recent(move |idx| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut()
                    .activate_list(&ui, ListRef::Recent, idx.max(0) as usize);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_play_local_mix(move |idx| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut()
                    .activate_list(&ui, ListRef::LocalMix, idx.max(0) as usize);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_load_more_detail(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().load_more_detail(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_play_downloaded_track(move |idx| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().activate_list(
                    &ui,
                    ListRef::DownloadedTracks,
                    idx.max(0) as usize,
                );
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_open_library_artist(move |idx| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                if let Some(card) = s.followed_artists.entries.get(idx.max(0) as usize).cloned() {
                    s.open_detail(&ui, CardKind::Artist, card.id);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_open_saved_album(move |idx| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut()
                    .activate_list(&ui, ListRef::SavedAlbums, idx.max(0) as usize);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_open_saved_playlist(move |idx| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut()
                    .activate_list(&ui, ListRef::SavedPlaylists, idx.max(0) as usize);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_play_saved_track(move |idx| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut()
                    .activate_list(&ui, ListRef::SavedTracks, idx.max(0) as usize);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_open_album(move |id| {
            if let Some(ui) = w.upgrade() {
                let id = id.trim().to_string();
                if id.is_empty() {
                    return;
                }
                st.borrow_mut().open_detail(&ui, CardKind::Album, id);
            }
        });
    }
    {
        let w = weak.clone();
        ui.on_enter_fullscreen(move || {
            if let Some(ui) = w.upgrade() {
                ui.window().set_fullscreen(true);
                ui.set_app_fullscreen(true);
            }
        });
    }
    {
        let w = weak.clone();
        ui.on_exit_fullscreen(move || {
            if let Some(ui) = w.upgrade() {
                ui.window().set_fullscreen(false);
                ui.set_app_fullscreen(false);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_seek_backward_5(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().seek_relative(&ui, -5.0);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_seek_forward_5(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().seek_relative(&ui, 5.0);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_play_queue(move |idx| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let i = idx.max(0) as usize;
                if let Some(track) = s.queue.get(i).cloned() {
                    let queue = s.queue.clone();
                    s.play_track(&ui, track, queue, i);
                }
            }
        });
    }

    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_queue_like(move |idx| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let idx = idx.max(0) as usize;
                let Some(track) = s.queue.get(idx).cloned() else { return };
                s.toggle_track_like(&ui, &track);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_queue_remove(move |idx| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let idx = idx.max(0) as usize;
                if idx >= s.queue.len() {
                    return;
                }
                s.queue.remove(idx);
                let mut stop_now = false;
                match s.queue_index {
                    Some(cur) if idx < cur => s.queue_index = Some(cur - 1),
                    Some(cur) if idx == cur => {
                        if s.queue.is_empty() {
                            s.queue_index = None;
                            stop_now = true;
                        } else {
                            let next = idx.min(s.queue.len() - 1);
                            s.queue_index = Some(next);
                            let track = s.queue[next].clone();
                            let queue = s.queue.clone();
                            s.play_track(&ui, track, queue, next);
                        }
                    }
                    _ => {}
                }
                if stop_now {
                    s.clear_queue_source();
                    s.stop_from_media_session(&ui);
                    ui.set_now_visible(false);
                }
                if s.shuffle_on {
                    let cur = s.queue_index.unwrap_or(0);
                    s.rebuild_shuffle_order(cur);
                }
                s.refresh_queue(&ui);
                s.persist_queue_state();
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_queue_move(move |from, to| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let from = from.max(0) as usize;
                let to = to.max(0) as usize;
                let reordered = {
                    let state = &mut *s;
                    reorder_queue_state(
                        &mut state.queue,
                        &mut state.queue_index,
                        &mut state.shuffle_order,
                        &mut state.shuffle_cursor,
                        from,
                        to,
                    )
                };
                if !reordered {
                    return;
                }
                // Shuffle order is normally remapped in place (keeps the shuffled next/previous
                // sequence and current cursor); only rebuild if it was not a valid permutation.
                if s.shuffle_on && s.shuffle_order.len() != s.queue.len() {
                    let cur = s.queue_index.unwrap_or(0);
                    s.rebuild_shuffle_order(cur);
                }
                // Reuse the already-built queue rows instead of rebuilding every CardItem and
                // resetting the whole model on drop (the pointer drag already reordered visually).
                if !s.queue_list.reorder(from, to) {
                    s.refresh_queue(&ui);
                } else {
                    s.sync_queue_position_ui(&ui);
                }
                s.persist_queue_state();
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_queue_dedupe(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                if s.queue.len() < 2 {
                    return;
                }
                let current_id = s
                    .queue_index
                    .and_then(|i| s.queue.get(i))
                    .map(|t| t.id.clone());
                let mut seen = HashSet::new();
                let mut deduped = Vec::with_capacity(s.queue.len());
                for track in s.queue.drain(..) {
                    if seen.insert(track.id.clone()) {
                        deduped.push(track);
                    }
                }
                let new_index = current_id.and_then(|id| deduped.iter().position(|t| t.id == id));
                s.queue = deduped;
                if new_index.is_some() {
                    s.queue_index = new_index;
                } else if s.queue.is_empty() {
                    s.queue_index = None;
                } else if let Some(cur) = s.queue_index {
                    s.queue_index = Some(cur.min(s.queue.len() - 1));
                }
                if s.shuffle_on {
                    let cur = s.queue_index.unwrap_or(0);
                    s.rebuild_shuffle_order(cur);
                }
                s.refresh_queue(&ui);
                s.persist_queue_state();
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_open_detail_card(move |section, idx| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let sec = section.max(0) as usize;
                if sec < s.detail_cards.len() {
                    s.activate_list(&ui, ListRef::DetailCards(sec), idx.max(0) as usize);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_open_more_albums(move |kind| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().open_more_albums(&ui, kind.as_str());
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_open_more_album(move |idx| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut()
                    .activate_list(&ui, ListRef::MoreAlbums, idx.max(0) as usize);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_play_detail_track(move |idx| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let entries = s.detail_tracks.entries.clone();
                let tracks: Vec<Track> = entries.iter().filter_map(|c| c.track.clone()).collect();
                let i = idx.max(0) as usize;
                if let Some(card) = entries.get(i) {
                    if let Some(track) = card.track.clone() {
                        let start = tracks
                            .iter()
                            .position(|t| t.id == track.id)
                            .unwrap_or(i);
                        s.play_detail_queue(&ui, track, tracks, start);
                    }
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_play_detail_all(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                if s.genre_mix_id.is_some() {
                    s.start_genre_mix(&ui);
                    return;
                }
                let tracks: Vec<Track> = s
                    .detail_tracks
                    .entries
                    .iter()
                    .filter_map(|c| c.track.clone())
                    .collect();
                if let Some(first) = tracks.first().cloned() {
                    s.play_detail_queue(&ui, first, tracks, 0);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_open_theme_bind(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().open_theme_bind_picker(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_add_detail_all(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                s.add_detail_all_to_queue(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_play_genre_mix(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().start_genre_mix(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_detail_download(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let tracks = s.detail_tracks_vec();
                if tracks.is_empty() {
                    if let Some(track) = s.current_track.clone() {
                        s.download_track(&ui, track);
                    }
                } else {
                    for track in tracks {
                        s.download_track(&ui, track);
                    }
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_detail_toggle_like(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                if s.detail_local_id.is_some() {
                    s.toggle_local_detail_like(&ui);
                    return;
                }
                let Some((kind, id)) = s.detail_request.clone() else {
                    s.toggle_like_current(&ui);
                    return;
                };
                match kind {
                    CardKind::Album => s.toggle_album_saved(&ui, &id),
                    CardKind::Playlist => s.toggle_playlist_saved(&ui, &id),
                    CardKind::Artist => s.toggle_artist_follow(&ui, &id),
                    CardKind::Track => {}
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_detail_start_radio(move || {
            if w.upgrade().is_some() {
                let mut s = st.borrow_mut();
                let Some(track) = s.detail_first_track().or_else(|| s.current_track.clone()) else {
                    return;
                };
                s.radio_seq += 1;
                let seq = s.radio_seq;
                let catalog = s.catalog.clone();
                let tx = s.event_tx.clone();
                let rt = s.runtime.clone();
                rt.spawn(async move {
                    let result = catalog.radio_tracks(&track.id).await.map_err(|e| format!("{e:#}"));
                    let _ = tx.send(UiEvent::Radio { seq, result });
                });
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_detail_toggle_shuffle(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let mut tracks = s.detail_tracks_vec();
                if tracks.is_empty() {
                    s.toggle_shuffle_state(&ui);
                } else {
                    let cur = s.queue_index.unwrap_or(0);
                    s.shuffle_on = !s.shuffle_on;
                    if s.settings.playback.save_state_of_playback {
                        s.settings.playback.shuffle = s.shuffle_on;
                        let _ = s.settings.save(&s.store);
                    }
                    ui.set_shuffle_on(s.shuffle_on);
                    if s.shuffle_on {
                        let seed = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_nanos() as u64)
                            .unwrap_or(1);
                        let mut state = seed | 1;
                        for i in (1..tracks.len()).rev() {
                            state ^= state << 13;
                            state ^= state >> 7;
                            state ^= state << 17;
                            let j = (state as usize) % (i + 1);
                            tracks.swap(i, j);
                        }
                        let _ = cur;
                    }
                    if let Some(first) = tracks.first().cloned() {
                        s.play_detail_queue(&ui, first, tracks, 0);
                    }
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_open_local_playlist(move |idx| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                if let Some(card) = s.local_playlists.entries.get(idx.max(0) as usize).cloned() {
                    if let Ok(id) = card.id.parse::<i64>() {
                        s.open_local_detail(&ui, id);
                    }
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_create_playlist(move || {
            if let Some(ui) = w.upgrade() {
                let (n, lang) = {
                    let s = st.borrow();
                    (
                        s.store.local_playlists().map(|v| v.len() + 1).unwrap_or(1),
                        s.settings.content.language.clone(),
                    )
                };
                let name = localization::host_format(&lang, "default_playlist_name", &[&n.to_string()]);
                ui.set_dlg_kind("text".into());
                ui.set_dlg_section("playlist-create".into());
                ui.set_dlg_title(localization::host_text(&lang, "dialog_new_playlist_title").into());
                ui.set_dlg_message(localization::host_text(&lang, "dialog_new_playlist_message").into());
                ui.set_dlg_input(name.into());
                ui.set_dlg_confirm_label(localization::host_text(&lang, "confirm_create").into());
                ui.set_dlg_dismiss_label(localization::host_text(&lang, "cancel").into());
                ui.set_dlg_visible(true);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_open_playlist_picker(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                s.playlist_picker_track = None;
                s.refresh_local_playlists(&ui);
                ui.set_show_playlist_picker(true);
            }
        });
    }
    {
        let w = weak.clone();
        ui.on_close_playlist_picker(move || {
            if let Some(ui) = w.upgrade() {
                ui.set_show_playlist_picker(false);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_add_current_to_playlist(move |idx| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let card = s.local_playlists.entries.get(idx.max(0) as usize).cloned();
                let track = s
                    .playlist_picker_track
                    .take()
                    .or_else(|| s.current_track.clone());
                let mut synced_ids: Vec<i64> = Vec::new();
                if let (Some(card), Some(track)) = (card, track) {
                    if let Ok(id) = card.id.parse::<i64>() {
                        if matches!(s.store.add_track_to_playlist(id, &track), Ok(true)) {
                            s.refresh_local_playlists(&ui);
                            if s.detail_local_id == Some(id) {
                                s.apply_local_detail(&ui, id);
                            }
                            synced_ids.push(id);
                        }
                    }
                } else {
                }
                for id in synced_ids {
                    s.mark_local_playlist_dirty(&ui, id);
                }
                ui.set_show_playlist_picker(false);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_add_current_to_detail(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                if let (Some(id), Some(track)) = (s.detail_local_id, s.current_track.clone()) {
                    if matches!(s.store.add_track_to_playlist(id, &track), Ok(true)) {
                        s.apply_local_detail(&ui, id);
                        s.refresh_local_playlists(&ui);
                        s.mark_local_playlist_dirty(&ui, id);
                    }
                } else {
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_local_sync_action(move || {
            if let Some(ui) = w.upgrade() {
                let id = st.borrow().detail_local_id;
                if let Some(id) = id {
                    let mut s = st.borrow_mut();
                    s.sync_local_playlist_action(&ui, id);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_open_now_playing(move || {
            if let Some(ui) = w.upgrade() {
                if st.borrow().current_track.is_none() {
                    return;
                }
                ui.set_now_visible(true);
                st.borrow_mut().request_now_images(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        ui.on_close_now_playing(move || {
            if let Some(ui) = w.upgrade() {
                ui.set_now_visible(false);
            }
        });
    }
    {
        let w = weak.clone();
        ui.on_open_queue_tab(move || {
            if let Some(ui) = w.upgrade() {
                ui.set_np_tab("queue".into());
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_open_lyrics(move || {
            if let Some(ui) = w.upgrade() {
                ui.set_np_tab("lyrics".into());
                let mut s = st.borrow_mut();
                let Some(track) = s.current_track.clone() else {
                    ui.set_lyrics_loading(false);
                    ui.set_lyrics_text("".into());
                    ui.set_lyrics_meta("".into());
                    ui.set_lyrics_lines(model_rc(Vec::<LyricLineItem>::new()));
                    ui.set_lyrics_active(-1);
                    ui.set_lyrics_time_ms(0);
                    s.lyrics_lines.clear();
                    s.lyrics_active = -1;
                    s.lyrics_time_ms = 0;
                    return;
                };
                s.request_lyrics(&ui, track);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_open_fullscreen_lyrics(move || {
            if let Some(ui) = w.upgrade() {
                ui.set_show_fullscreen_lyrics(true);
                let mut s = st.borrow_mut();
                let Some(track) = s.current_track.clone() else {
                    ui.set_lyrics_loading(false);
                    ui.set_lyrics_text("".into());
                    ui.set_lyrics_meta("".into());
                    ui.set_lyrics_lines(model_rc(Vec::<LyricLineItem>::new()));
                    ui.set_lyrics_active(-1);
                    ui.set_lyrics_time_ms(0);
                    s.lyrics_lines.clear();
                    s.lyrics_active = -1;
                    s.lyrics_time_ms = 0;
                    return;
                };
                s.request_lyrics(&ui, track);
            }
        });
    }
    {
        let w = weak.clone();
        ui.on_close_fullscreen_lyrics(move || {
            if let Some(ui) = w.upgrade() {
                ui.set_show_fullscreen_lyrics(false);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_start_radio(move || {
            if w.upgrade().is_some() {
                let mut s = st.borrow_mut();
                s.radio_seq += 1;
                let seq = s.radio_seq;
                let Some(track) = s.current_track.clone() else {
                    return;
                };
                let catalog = s.catalog.clone();
                let tx = s.event_tx.clone();
                let rt = s.runtime.clone();
                rt.spawn(async move {
                    let result = catalog.radio_tracks(&track.id).await.map_err(|e| format!("{e:#}"));
                    let _ = tx.send(UiEvent::Radio { seq, result });
                });
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_toggle_play(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().toggle_play_pause(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_prev_track(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().step_track(&ui, -1);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_next_track(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().step_track(&ui, 1);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_toggle_shuffle(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().toggle_shuffle_state(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_cycle_repeat(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let next = match s.repeat_mode.as_str() {
                    "off" => "all",
                    "all" => "one",
                    _ => "off",
                };
                s.repeat_mode = next.to_string();
                if s.settings.playback.save_state_of_playback {
                    s.settings.playback.repeat_mode = match next {
                        "all" => SettingsRepeatMode::All,
                        "one" => SettingsRepeatMode::One,
                        _ => SettingsRepeatMode::Off,
                    };
                    let _ = s.store.set_setting("repeat_mode", next);
                    let _ = s.settings.save(&s.store);
                }
                ui.set_repeat_mode(next.into());
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_set_quality(move |q| {
            if let Some(ui) = w.upgrade() {
                let aq = match q.as_str() {
                    "high" => AudioQuality::High,
                    "low" => AudioQuality::Low,
                    "medium" => AudioQuality::Medium,
                    _ => AudioQuality::Medium,
                };
                let value = aq.as_str();
                let ui_value = match aq {
                    AudioQuality::High => "high",
                    AudioQuality::Medium => "standard",
                    AudioQuality::Low => "low",
                };
                let mut s = st.borrow_mut();
                s.audio_quality = value.to_string();
                s.settings.playback.audio_quality = aq;
                let _ = s.store.set_setting("audio_quality", value);
                let _ = s.settings.save(&s.store);
                ui.set_audio_quality(ui_value.into());
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_clear_recent(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let _ = s.store.clear_recent();
                s.refresh_library(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_seek(move |value| {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let v = value.clamp(0.0, 1.0);
            if (v - s.position_frac).abs() < 0.003 {
                return;
            }
            let dur = s.duration;
            if dur > 0.5 {
                s.seek_absolute_seconds(&ui, (v as f64) * dur);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_set_volume(move |value| {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let v = value.clamp(0.0, 1.0);
            if (v - s.volume).abs() < 0.002 {
                return;
            }
            s.volume = v;
            if v > 0.001 {
                s.saved_volume = v;
            }
            if s.muted {
                s.muted = false;
            }
            ui.set_volume(v);
            let _ = s.store.set_setting("volume", &format!("{v:.4}"));
            s.settings.playback.player_volume = v;
            s.apply_playback_processing();
            let _ = s.settings.save(&s.store);
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_toggle_like(move || {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.toggle_like_current(&ui);
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_toggle_dislike(move || {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.toggle_dislike_current(&ui);
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_nav_statistics(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                s.forward_stack.clear();
                s.current_page = "statistics".into();
                ui.set_active_page("statistics".into());
                s.refresh_library(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_setting_changed(move |section, value| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                s.handle_setting_changed(&ui, &section, &value);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_notifications_refresh(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                s.request_announcements();
                s.refresh_notifications_ui(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_notifications_opened(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                if s.notifications.mark_all_read() {
                    s.refresh_notifications_ui(&ui);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_notification_dismiss(move |id| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                if s.notifications.dismiss(id.as_str()) {
                    s.refresh_notifications_ui(&ui);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_notification_open(move |id| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                s.open_notification(&ui, id.as_str());
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_background_setting_changed(move |field, value| {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let field = field.as_str();
            if !s.settings.appearance.apply_background_slider(field, value) {
                return;
            }
            let a = &s.settings.appearance;
            let brightness = a.background_brightness;
            let blur = a.background_blur;
            let opacity = a.background_opacity;
            let scale = a.background_scale;
            let offset_x = a.background_offset_x;
            let offset_y = a.background_offset_y;
            match field {
                "brightness" => {
                    ui.set_background_brightness(brightness);
                    // Reprocessing blur/brightness is debounced to avoid re-blurring on every drag tick.
                    s.background_dirty_at = Some(Instant::now() + Duration::from_millis(160));
                }
                "blur" => {
                    ui.set_background_blur(blur);
                    s.background_dirty_at = Some(Instant::now() + Duration::from_millis(160));
                }
                "opacity" => {
                    ui.set_background_opacity(opacity);
                    ui.set_background_image_opacity(opacity);
                }
                "scale" => {
                    // Size and offsets are render-only transforms in Slint (no frame re-upload),
                    // so they apply immediately and stay smooth for animated GIFs.
                    ui.set_background_scale(scale);
                }
                "offset-x" => {
                    ui.set_background_offset_x(offset_x);
                }
                "offset-y" => {
                    ui.set_background_offset_y(offset_y);
                }
                _ => return,
            }
            // Debounce persistence during slider drags: pointer-move callbacks can arrive at
            // display rate, and saving SQLite settings synchronously on every tick stuttered the
            // live background transform. tick_background flushes shortly after the drag pauses.
            s.background_save_at = Some(Instant::now() + Duration::from_millis(220));
        });
    }
    // ---- Wallpaper library callbacks (Theme Studio > Wallpaper) ----
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_background_wallpaper_add(move || {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let lang = s.settings.content.language.clone();
            let title = localization::host_text(&lang, "background_pick_title");
            if let Some(path) = platform_win::pick_image_file(&title, &lang) {
                match s.add_wallpaper_from_file(&ui, std::path::Path::new(&path), None) {
                    Ok(()) => {
                        let status = localization::host_text(&lang, "wallpaper_added");
                        ui.set_studio_status(status.into());
                    }
                    Err(e) => {
                        let headline = localization::host_text(&lang, "wallpaper_copy_error");
                        ui.set_studio_status(format!("{headline}: {e}").into());
                    }
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_background_wallpaper_paste(move || {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.paste_wallpaper_from_clipboard(&ui);
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_background_wallpaper_select(move |id| {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            if !s.settings.appearance.select_wallpaper(id.as_str()) {
                return;
            }
            s.settings.clamp_in_place();
            let _ = s.settings.save(&s.store);
            s.reload_background(&ui);
            sync_studio_to_ui(&ui, &s.settings);
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_background_wallpaper_rename(move |id, name| {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let lang = s.settings.content.language.clone();
            if !s.settings.appearance.rename_wallpaper(id.as_str(), name.as_str()) {
                let status = localization::host_text(&lang, "wallpaper_rename_required");
                ui.set_studio_status(status.into());
                return;
            }
            let _ = s.settings.save(&s.store);
            sync_wallpaper_library_to_ui(&ui, &s.settings);
            sync_studio_to_ui(&ui, &s.settings);
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_background_wallpaper_delete(move |id| {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            if !s.settings.appearance.remove_wallpaper(id.as_str()) {
                return;
            }
            s.settings.clamp_in_place();
            let _ = s.settings.save(&s.store);
            s.reload_background(&ui);
            sync_studio_to_ui(&ui, &s.settings);
            let lang = s.settings.content.language.clone();
            let status = localization::host_text(&lang, "wallpaper_deleted");
            ui.set_studio_status(status.into());
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_theme_preset_changed(move |preset| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let p = preset.as_str();
                if p != "custom" {
                    // Legacy preset selector: apply the full built-in preset (including any
                    // saved override, opacities and wallpaper reference) so every switching path
                    // stays consistent and the background image is reloaded.
                    if WAVORA_THEME_PRESETS.iter().any(|t| t.id == p) {
                        load_builtin_preset_into_draft(&mut s.settings, p);
                        let _ = s.settings.save(&s.store);
                        apply_theme_to_ui(&ui, &s.settings);
                        sync_settings_to_ui(&ui, &s.settings);
                        s.reload_background(&ui);
                        s.sync_island();
                        s.note_manual_theme_change(&ui);
                    }
                } else {
                    // Old applyCustomTheme: if a custom preset is active, reload its saved
                    // snapshot; otherwise restore the legacy packed palette
                    // background|surface|text|primary|secondary.
                    let active_custom = s
                        .settings
                        .appearance
                        .theme_active_preset
                        .strip_prefix("custom:")
                        .map(str::to_string);
                    if let Some(id) = active_custom.filter(|id| {
                        s.settings.appearance.find_custom_preset(id).is_some()
                    }) {
                        load_custom_preset_into_draft(&mut s.settings, &id);
                        let _ = s.settings.save(&s.store);
                        apply_theme_to_ui(&ui, &s.settings);
                        sync_settings_to_ui(&ui, &s.settings);
                        s.reload_background(&ui);
                        s.sync_island();
                        s.note_manual_theme_change(&ui);
                        return;
                    }
                    let parts: Vec<String> = s
                        .settings
                        .appearance
                        .custom_palette
                        .split('|')
                        .map(|p| p.trim().to_string())
                        .collect();
                    let parsed = if parts.len() == 5 {
                        let bg = aira_core::theme::parse_hex(&parts[0]);
                        let surface = aira_core::theme::parse_hex(&parts[1]);
                        let text = aira_core::theme::parse_hex(&parts[2]);
                        let primary = aira_core::theme::parse_hex(&parts[3]);
                        let secondary = if parts[4].eq_ignore_ascii_case("auto") {
                            Some("auto".to_string())
                        } else {
                            aira_core::theme::parse_hex(&parts[4]).map(|c| c.hex())
                        };
                        match (bg, surface, text, primary, secondary) {
                            (Some(bg), Some(surface), Some(text), Some(primary), Some(secondary)) => {
                                Some((bg.hex(), surface.hex(), text.hex(), primary.hex(), secondary))
                            }
                            _ => None,
                        }
                    } else {
                        None
                    };
                    if let Some((bg, surface, text, primary, secondary)) = parsed {
                        s.settings.appearance.background_color = bg;
                        s.settings.appearance.surface_color = surface;
                        s.settings.appearance.text_color = text;
                        s.settings.appearance.primary_color = primary;
                        s.settings.appearance.secondary_text_color = secondary;
                        let _ = s.settings.save(&s.store);
                        apply_theme_to_ui(&ui, &s.settings);
                        sync_settings_to_ui(&ui, &s.settings);
                        s.reload_background(&ui);
                        s.sync_island();
                        s.note_manual_theme_change(&ui);
                    } else {
                        ui.set_status_text(s.tr("custom_palette_missing").into());
                    }
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_reset_theme(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                // Reset / Restore reloads the ACTIVE theme from its last saved values
                // (built-in override, custom preset or plain built-in preset) — never a
                // hard-coded Graphite replacement. Only an unknown/deleted id falls back.
                let active = s
                    .settings
                    .appearance
                    .theme_active_preset
                    .trim()
                    .to_string();
                if active.is_empty() || !apply_theme_preset_by_id(&mut s.settings, &active) {
                    s.settings.reset_theme_to_defaults();
                }
                let _ = s.settings.save(&s.store);
                apply_theme_to_ui(&ui, &s.settings);
                sync_settings_to_ui(&ui, &s.settings);
                ui.set_studio_status("".into());
                s.reload_background(&ui);
                s.sync_island();
                s.note_manual_theme_change(&ui);
            }
        });
    }
    {
        // Live element opacity sliders (Theme Studio > Opacity group): update the Slint
        // property/preview immediately so backgrounds fade smoothly while dragging, and
        // debounce settings persistence.
        let w = weak.clone();
        let st = state.clone();
        ui.on_panel_opacity_changed(move |panel, value| {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let panel = panel.as_str();
            if !s.settings.appearance.apply_panel_opacity_slider(panel, value) {
                return;
            }
            let a = &s.settings.appearance;
            match panel {
                "navigation-rail" => {
                    ui.set_navigation_rail_opacity(a.navigation_rail_opacity);
                    ui.set_studio_pv_rail_opacity(a.navigation_rail_opacity);
                }
                "mini-player-bar" => {
                    ui.set_mini_player_bar_opacity(a.mini_player_bar_opacity);
                    ui.set_studio_pv_mini_opacity(a.mini_player_bar_opacity);
                }
                "now-playing-pane" => {
                    ui.set_now_playing_pane_opacity(a.now_playing_pane_opacity);
                    ui.set_studio_pv_pane_opacity(a.now_playing_pane_opacity);
                }
                "chips" => {
                    ui.set_chips_opacity(a.chips_opacity);
                    ui.set_studio_pv_chips_opacity(a.chips_opacity);
                }
                "cards" => {
                    ui.set_cards_opacity(a.cards_opacity);
                    ui.set_studio_pv_cards_opacity(a.cards_opacity);
                }
                "dialogs" => {
                    ui.set_dialogs_opacity(a.dialogs_opacity);
                    ui.set_studio_pv_dialogs_opacity(a.dialogs_opacity);
                }
                "panels" => {
                    ui.set_panels_opacity(a.panels_opacity);
                    ui.set_studio_pv_panels_opacity(a.panels_opacity);
                }
                _ => return,
            }
            s.note_manual_theme_change(&ui);
            s.panel_opacity_save_at = Some(Instant::now() + Duration::from_millis(180));
        });
    }
    {
        // Color dialog Done / token edits: core tokens update the four key colours, advanced
        // tokens go to the override map. Studio edits are a draft (live preview only); the
        // runtime theme applies on Tune Theme / Save theme / Save as Preset. Built-in presets
        // are never updated in place; their edits can only be saved as a separate custom theme.
        // Live island visualizer sensitivity sliders (master + selected frequency band).
        let w = weak.clone();
        let st = state.clone();
        ui.on_island_sensitivity_changed(move |band, value| {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let value = aira_core::settings::clamp_island_sensitivity(value);
            let band = band.as_str();
            if band == "master" {
                s.settings.desktop.mini_player.island_visualizer_sensitivity = value;
            } else if let Some(idx) = VisualizerSensitivity::band_index(band) {
                s.settings.desktop.mini_player.island_visualizer_band_sensitivity[idx] = value;
            } else {
                return;
            }
            sync_island_sensitivity_to_ui(&ui, &s.settings.desktop.mini_player);
            s.apply_island_sensitivity();
            s.island_sensitivity_save_at = Some(Instant::now() + Duration::from_millis(180));
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_theme_color_set(move |field, value| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let f = field.as_str();
                let v = value.trim();
                if f == "mini-background" || f == "mini-accent" {
                    if let Some(parsed) = aira_core::theme::parse_hex(v) {
                        if f == "mini-background" {
                            s.settings.desktop.mini_player.background_color = parsed.hex();
                        } else {
                            s.settings.desktop.mini_player.accent_color = parsed.hex();
                        }
                        remember_recent_color(&mut s.settings, v);
                        let _ = s.settings.save(&s.store);
                        apply_theme_to_ui(&ui, &s.settings);
                        sync_settings_to_ui(&ui, &s.settings);
                    } else {
                        ui.set_status_text(s.tr("invalid_color_format").into());
                    }
                    return;
                }
                if apply_draft_token_color(&mut s.settings, f, v) {
                    remember_recent_color(&mut s.settings, v);
                    let _ = s.settings.save(&s.store);
                    // Apply the draft immediately so Accent/Primary/Background/Text edits are
                    // visible across the live UI and the Theme Studio preview without needing
                    // to press Preview first.
                    apply_theme_to_ui(&ui, &s.settings);
                    sync_settings_to_ui(&ui, &s.settings);
                    if f == "background" {
                        s.reload_background(&ui);
                    }
                    s.sync_island();
                    ui.set_studio_status("".into());
                } else {
                    let message = s.tr("invalid_color_format");
                    ui.set_status_text(message.clone().into());
                    ui.set_studio_status(message.into());
                }
            }
        });
    }
    // ---- HSV/HEX color picker dialog (old ColorPickerDialog + native screen eyedropper) ----
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_color_dialog_init(move |section| {
            if let Some(ui) = w.upgrade() {
                let s = st.borrow();
                let (text, is_auto) = color_dialog_initial_state(&s.settings, section.as_str());
                let rgb = if is_auto {
                    color_dialog_auto_rgb(&s.settings)
                } else {
                    aira_core::theme::parse_hex(&text).unwrap_or(Rgba::new(0xFD, 0xC5, 0xE2))
                };
                ui.set_dlg_color_eyedropper_busy(false);
                set_color_dialog_draft(&ui, rgb, &text);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_color_dialog_hex_edited(move |text| {
            if let Some(ui) = w.upgrade() {
                let raw = text.as_str();
                let s = st.borrow();
                if ui.get_dlg_section() == "secondary-text" && raw.trim().eq_ignore_ascii_case("auto") {
                    let rgb = color_dialog_auto_rgb(&s.settings);
                    let (h, sat, v) = rgb.to_hsv();
                    ui.set_dlg_color_h(h);
                    ui.set_dlg_color_s(sat);
                    ui.set_dlg_color_v(v);
                    ui.set_dlg_color_preview(slint_color(rgb));
                    ui.set_dlg_color_valid(true);
                } else if let Some(rgb) = aira_core::theme::parse_hex(raw) {
                    let (h, sat, v) = rgb.to_hsv();
                    ui.set_dlg_color_h(h);
                    ui.set_dlg_color_s(sat);
                    ui.set_dlg_color_v(v);
                    ui.set_dlg_color_preview(slint_color(rgb));
                    ui.set_dlg_color_valid(true);
                } else {
                    ui.set_dlg_color_valid(false);
                }
            }
        });
    }
    {
        let w = weak.clone();
        ui.on_color_dialog_hsv(move |h, s, v| {
            if let Some(ui) = w.upgrade() {
                let rgb = aira_core::theme::hsv_to_rgb(h, s, v);
                ui.set_dlg_color_preview(slint_color(rgb));
                ui.set_dlg_input(rgb.hex().into());
                ui.set_dlg_color_valid(true);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_color_dialog_eyedropper(move || {
            let Some(ui) = w.upgrade() else { return };
            if ui.get_dlg_color_eyedropper_busy() {
                return;
            }
            ui.set_dlg_color_eyedropper_busy(true);
            let tx = st.borrow().studio_pick_tx.clone();
            let started = eyedropper::start_picker(move |picked| {
                // "@dialog" is routed by the studio-pick timer into the colour dialog.
                let _ = tx.send(("@dialog".to_string(), picked.unwrap_or_default()));
            });
            if !started {
                ui.set_dlg_color_eyedropper_busy(false);
            }
        });
    }
    // ---- Theme Studio callbacks ----
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_studio_opened(move || {
            if let Some(ui) = w.upgrade() {
                let s = st.borrow();
                sync_studio_to_ui(&ui, &s.settings);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_studio_group_changed(move |_group| {
            if let Some(ui) = w.upgrade() {
                let s = st.borrow();
                sync_studio_to_ui(&ui, &s.settings);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_studio_preset_selected(move |id| {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let id = id.as_str();
            let loaded = if let Some(base) = id.strip_prefix("builtin:") {
                if WAVORA_THEME_PRESETS.iter().any(|p| p.id == base) {
                    load_builtin_preset_into_draft(&mut s.settings, base);
                    true
                } else {
                    false
                }
            } else if let Some(custom_id) = id.strip_prefix("custom:") {
                load_custom_preset_into_draft(&mut s.settings, custom_id)
            } else {
                false
            };
            if !loaded {
                return;
            }
            let lang = s.settings.content.language.clone();
            let _ = s.settings.save(&s.store);
            apply_theme_to_ui(&ui, &s.settings);
            sync_settings_to_ui(&ui, &s.settings);
            s.reload_background(&ui);
            s.sync_island();
            s.note_manual_theme_change(&ui);
            ui.set_studio_status(localization::host_text(&lang, "studio_applied").into());
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_studio_tune_theme(move || {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let lang = s.settings.content.language.clone();
            let _ = s.settings.save(&s.store);
            apply_theme_to_ui(&ui, &s.settings);
            sync_settings_to_ui(&ui, &s.settings);
            s.reload_background(&ui);
            s.sync_island();
            s.note_manual_theme_change(&ui);
            ui.set_studio_status(localization::host_text(&lang, "studio_applied").into());
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_studio_save_preset(move |name| {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let name = name.trim().to_string();
            let active_custom = s
                .settings
                .appearance
                .theme_active_preset
                .strip_prefix("custom:")
                .map(|id| id.to_string());
            let lang = s.settings.content.language.clone();
            let status_key;
            if name.is_empty() {
                // "Save as Preset" on the selected custom preset updates it in place.
                let Some(id) = active_custom else { return };
                let mut updated = custom_preset_from_draft(&s.settings, id.clone(), String::new());
                if updated.name.is_empty() || updated.name == "Custom" {
                    updated.name = s
                        .settings
                        .appearance
                        .find_custom_preset(&id)
                        .map(|p| p.name.clone())
                        .unwrap_or_else(|| "Custom".to_string());
                }
                updated.id = id.clone();
                if let Some(existing) = s
                    .settings
                    .appearance
                    .theme_presets
                    .iter_mut()
                    .find(|p| p.id == id)
                {
                    *existing = updated;
                }
                status_key = "studio_preset_updated";
            } else {
                let id = next_custom_preset_id(&s.settings);
                let preset = custom_preset_from_draft(&s.settings, id.clone(), name);
                s.settings.appearance.theme_presets.push(preset);
                s.settings.appearance.theme_active_preset = format!("custom:{id}");
                status_key = "studio_preset_saved";
            }
            s.settings.clamp_in_place();
            let _ = s.settings.save(&s.store);
            apply_theme_to_ui(&ui, &s.settings);
            sync_settings_to_ui(&ui, &s.settings);
            s.sync_island();
            s.note_manual_theme_change(&ui);
            ui.set_studio_status(localization::host_text(&lang, status_key).into());
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_studio_duplicate_preset(move |name| {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let trimmed = name.trim();
            let fallback = format!("{} Copy", ui.get_studio_active_name());
            let id = next_custom_preset_id(&s.settings);
            let preset = custom_preset_from_draft(
                &s.settings,
                id.clone(),
                if trimmed.is_empty() { fallback } else { trimmed.to_string() },
            );
            s.settings.appearance.theme_presets.push(preset);
            s.settings.appearance.theme_active_preset = format!("custom:{id}");
            s.settings.clamp_in_place();
            let lang = s.settings.content.language.clone();
            let _ = s.settings.save(&s.store);
            apply_theme_to_ui(&ui, &s.settings);
            sync_settings_to_ui(&ui, &s.settings);
            s.sync_island();
            s.note_manual_theme_change(&ui);
            ui.set_studio_status(localization::host_text(&lang, "studio_preset_saved").into());
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_studio_rename_preset(move |name| {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let trimmed: String = name.trim().chars().take(64).collect();
            if trimmed.is_empty() {
                let lang = s.settings.content.language.clone();
                ui.set_studio_status(localization::host_text(&lang, "studio_name_required").into());
                return;
            }
            let Some(id) = s
                .settings
                .appearance
                .theme_active_preset
                .strip_prefix("custom:")
                .map(|v| v.to_string())
            else {
                return;
            };
            if let Some(preset) = s
                .settings
                .appearance
                .theme_presets
                .iter_mut()
                .find(|p| p.id == id)
            {
                preset.name = trimmed;
            }
            let lang = s.settings.content.language.clone();
            let _ = s.settings.save(&s.store);
            sync_settings_to_ui(&ui, &s.settings);
            ui.set_studio_status(localization::host_text(&lang, "studio_preset_renamed").into());
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_studio_delete_preset(move || {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let Some(id) = s
                .settings
                .appearance
                .theme_active_preset
                .strip_prefix("custom:")
                .map(|v| v.to_string())
            else {
                return;
            };
            s.settings
                .appearance
                .theme_presets
                .retain(|p| p.id != id);
            load_builtin_preset_into_draft(&mut s.settings, "graphite");
            // Drop bindings that referenced the deleted preset, then put the user's own theme
            // back if that preset was owning the playback theme right now.
            s.settings.clamp_in_place();
            s.sync_detail_theme_badge(&ui);
            let lang = s.settings.content.language.clone();
            if s.theme_binding_active_source.is_some() {
                s.restore_default_theme(&ui);
            } else {
                let _ = s.settings.save(&s.store);
                apply_theme_to_ui(&ui, &s.settings);
                sync_settings_to_ui(&ui, &s.settings);
                s.sync_island();
            }
            ui.set_studio_status(localization::host_text(&lang, "studio_preset_deleted").into());
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_studio_export_preset(move || {
            let Some(ui) = w.upgrade() else { return };
            // Snapshot the draft, then release the state borrow before opening the modal file
            // dialog (the dialog pumps window messages).
            let (lang, active_name, json) = {
                let s = st.borrow();
                let lang = s.settings.content.language.clone();
                let active_name = ui.get_studio_active_name().to_string();
                let id = s
                    .settings
                    .appearance
                    .theme_active_preset
                    .strip_prefix("custom:")
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "export".to_string());
                let preset = custom_preset_from_draft(&s.settings, id, active_name.clone());
                let json = match export_theme_preset_json(&preset) {
                    Ok(json) => json,
                    Err(err) => {
                        ui.set_studio_status(err.into());
                        return;
                    }
                };
                (lang, active_name, json)
            };
            let default_name = format!(
                "{}.json",
                active_name
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                    .collect::<String>()
            );
            let title = localization::host_text(&lang, "studio_export_title");
            let Some(path) = platform_win::pick_save_file(&default_name, "json", &title, &lang)
            else {
                return;
            };
            let result = std::fs::write(&path, json);
            let status = match result {
                Ok(()) => localization::host_format(&lang, "studio_exported", &[&path]),
                Err(err) => format!("{err}"),
            };
            ui.set_studio_status(status.into());
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_studio_import_preset(move || {
            let Some(ui) = w.upgrade() else { return };
            let lang = st.borrow().settings.content.language.clone();
            let title = localization::host_text(&lang, "studio_import_title");
            let Some(path) = platform_win::pick_open_file("json", &title, &lang) else {
                return;
            };
            let raw = match std::fs::read_to_string(&path) {
                Ok(raw) => raw,
                Err(err) => {
                    ui.set_studio_status(format!("{err}").into());
                    return;
                }
            };
            let mut preset = match import_theme_preset_json(&raw) {
                Ok(preset) => preset,
                Err(err) => {
                    let message =
                        localization::host_format(&lang, "studio_import_failed", &[&err]);
                    ui.set_studio_status(message.into());
                    return;
                }
            };
            let mut s = st.borrow_mut();
            let id = next_custom_preset_id(&s.settings);
            preset.id = id.clone();
            preset.sanitize();
            let name = preset.name.clone();
            s.settings.appearance.theme_presets.push(preset);
            if !load_custom_preset_into_draft(&mut s.settings, &id) {
                return;
            }
            s.settings.clamp_in_place();
            let _ = s.settings.save(&s.store);
            apply_theme_to_ui(&ui, &s.settings);
            sync_settings_to_ui(&ui, &s.settings);
            s.sync_island();
            s.note_manual_theme_change(&ui);
            ui.set_studio_status(
                localization::host_format(&lang, "studio_imported", &[&name]).into(),
            );
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_studio_token_committed(move |token, hex| {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let token = token.to_string();
            if apply_draft_token_color(&mut s.settings, token.as_str(), hex.as_str()) {
                remember_recent_color(&mut s.settings, hex.as_str());
                let _ = s.settings.save(&s.store);
                apply_theme_to_ui(&ui, &s.settings);
                sync_settings_to_ui(&ui, &s.settings);
                if token == "background" {
                    s.reload_background(&ui);
                }
                s.sync_island();
                ui.set_studio_status("".into());
            } else {
                let lang = s.settings.content.language.clone();
                ui.set_studio_status(localization::host_text(&lang, "invalid_hex").into());
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_studio_token_eyedropper(move |token| {
            let Some(ui) = w.upgrade() else { return };
            let target = token.to_string();
            ui.set_studio_dropper_target(target.clone().into());
            {
                let s = st.borrow();
                let lang = s.settings.content.language.as_str();
                let label = theme_token_def(&target)
                    .map(|d| localization::host_text(lang, d.label_key))
                    .unwrap_or_else(|| localization::host_text(lang, "token.primary"));
                ui.set_studio_dropper_target_label(label.into());
            }
            start_studio_picker(&ui, &st, target);
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_studio_preset_query_changed(move |_query| {
            if let Some(ui) = w.upgrade() {
                let s = st.borrow();
                sync_studio_to_ui(&ui, &s.settings);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_studio_token_restore(move |token| {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            if restore_draft_token(&mut s.settings, token.as_str()) {
                let _ = s.settings.save(&s.store);
                apply_theme_to_ui(&ui, &s.settings);
                sync_settings_to_ui(&ui, &s.settings);
                let lang = s.settings.content.language.clone();
                ui.set_studio_status(localization::host_text(&lang, "studio_token_restored").into());
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_studio_restore_group(move |group| {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let group = group.as_str();
            let saved = saved_opacities_for_active(&s.settings);
            if group == "opacity" {
                s.settings.appearance.set_opacities(saved);
            } else {
                let defs: Vec<&'static str> = studio_group_def(group)
                    .map(|g| g.tokens.iter().map(|t| t.id).collect())
                    .unwrap_or_default();
                for token in defs {
                    restore_draft_token(&mut s.settings, token);
                }
            }
            let _ = s.settings.save(&s.store);
            sync_settings_to_ui(&ui, &s.settings);
            let lang = s.settings.content.language.clone();
            ui.set_studio_status(localization::host_text(&lang, "studio_group_restored").into());
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_onboarding_finished(move |language| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                if !language.trim().is_empty() {
                    s.settings.content.language = language_code_from_label(&language);
                }
                localization::apply_slint_language(&s.settings.content.language);
                let label = language_label_from_code(&s.settings.content.language);
                ui.set_app_language(label.into());
                ui.set_onboarding_language(label.into());
                let _ = s.settings.save(&s.store);
                ui.set_show_onboarding(false);
                sync_settings_to_ui(&ui, &s.settings);
                let locale_matches = s.catalog_locale.0 == s.settings.content.language
                    && s.catalog_locale.1 == s.settings.content.location;
                if !locale_matches {
                    if let Err(e) = s.rebuild_catalog() {
                        let msg = format!("{}: {e}", s.tr("error_catalog_rebuild"));
                        ui.set_status_text(msg.into());
                    }
                    s.apply_locale_change_to_ui(&ui);
                }
                s.fetch_genres(&ui);
                s.fetch_home(&ui);
                s.fetch_account_mixes(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_login_close(move || {
            if let Some(ui) = w.upgrade() {
                {
                    let mut s = st.borrow_mut();
                    s.login_seq = s.login_seq.wrapping_add(1);
                    browser_login::set_login_attempt_epoch(s.login_seq);
                }
                ui.set_login_busy(false);
                ui.set_login_status("".into());
                ui.set_show_login(false);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_refresh_home(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                s.begin_refresh_home(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_refresh_library(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                s.begin_refresh_library(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_retry_home(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().begin_refresh_home(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_close_mini_player(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                s.cancel_playback_recovery(&ui);
                s.resume_candidate = None;
                if let Some(player) = &s.player {
                    let _ = player.stop();
                }
                s.player = None;
                s.current_track = None;
                s.queue.clear();
                s.queue_index = None;
                s.shuffle_order.clear();
                s.shuffle_cursor = 0;
                s.clear_queue_source();
                s.restore_default_theme(&ui);
                s.current_time = 0.0;
                s.duration = 0.0;
                s.ended = true;
                s.playback_attempt.reset();
                ui.set_now_visible(false);
                ui.set_is_playing(false);
                ui.set_liked(false);
                ui.set_disliked(false);
                ui.set_position(0.0);
                ui.set_position_text("0:00".into());
                ui.set_duration_text("0:00".into());
                ui.set_now_title(localization::host_text(&s.settings.content.language, "select_a_track").into());
                ui.set_now_track_id("".into());
                clear_now_metadata(&ui);
                s.discord_key.clear();
                s.refresh_queue(&ui);
                s.persist_queue_state();
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_toggle_mini_player(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().toggle_island(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_eq_value_changed(move |field, value| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                // Moving a band/preamp fader is an explicit equalizer change: auto-enable it so
                // the user hears the adjustment immediately instead of a silent dimmed control.
                if !s.settings.equalizer.enabled {
                    s.settings.equalizer.enabled = true;
                    ui.set_eq_enabled(true);
                }
                let db = value.clamp(0.0, 1.0) * 40.0 - 20.0;
                let name = field.as_str();
                if name == "preamp" {
                    s.settings.equalizer.set_preamp_db(db);
                } else {
                    let idx = match name {
                        "band1" => 0,
                        "band2" => 1,
                        "band3" => 2,
                        "band4" => 3,
                        "band5" => 4,
                        "band6" => 5,
                        "band7" => 6,
                        "band8" => 7,
                        "band9" => 8,
                        "band10" => 9,
                        _ => 0,
                    };
                    s.settings.equalizer.set_band_db(idx, db);
                }
                // Editing a curated preset switches to Custom 1; editing Custom 2 keeps
                // Custom 2. Save the whole edited active state into that slot (old
                // EqualizerViewModel custom-slot persistence).
                let slot = if s.settings.equalizer.preset_name == "Custom 2" {
                    2
                } else {
                    1
                };
                s.settings.equalizer.save_to_custom_slot(slot);
                let preset = s.settings.equalizer.preset_name.clone();
                ui.set_eq_preset(preset.into());
                // Pointer-move callbacks fire at pointer-event speed: persist and rewrite mpv's
                // full `af` graph are deferred/coalesced (latest-wins, ~70 ms) instead of blocking
                // the UI and reloading the filter chain on every tick. The final value is always
                // flushed after the drag pauses, so release ends on the exact slider value.
                s.schedule_live_eq_apply(Instant::now());
            }
        });
    }
    {
        let w = weak.clone();
        ui.on_open_now_playing_menu(move || {
            if let Some(ui) = w.upgrade() {
                ui.set_show_now_menu(true);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_sleep_timer_set(move |value| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().set_sleep_timer_value(&ui, value.as_str());
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_lyrics_seek(move |ms| {
            let Some(target) = lyrics_seek_target_secs(ms) else {
                return;
            };
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                if s.player.is_some() || s.video_recovery.is_some() {
                    s.note_playback_seek(target);
                    if let Some(player) = &s.player {
                        let _ = player.seek_absolute(target);
                    }
                    s.seek_hold_until = Instant::now() + Duration::from_millis(1200);
                    s.current_time = target;
                    let frac = if s.duration > 0.5 {
                        (target / s.duration).clamp(0.0, 1.0) as f32
                    } else {
                        0.0
                    };
                    s.position_frac = frac;
                    ui.set_position(frac);
                    ui.set_position_text(format_duration(target as u32).into());
                    s.wave_clock.seek(target, Instant::now());
                    s.lyrics_time_ms = ms as u64;
                    ui.set_lyrics_time_ms(ms);
                    let active = AppState::active_lyric_line(&s.lyrics_lines, ms as u64);
                    if active != s.lyrics_active {
                        s.lyrics_active = active;
                        ui.set_lyrics_active(active);
                    }
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_login_start_oauth(move || {
            let Some(ui) = w.upgrade() else { return };
            let (catalog, runtime, tx) = {
                let s = st.borrow();
                (s.catalog.clone(), s.runtime.clone(), s.event_tx.clone())
            };
            ui.set_login_busy(true);
            ui.set_login_oauth_code("".into());
            ui.set_login_status("".into());
            runtime.spawn(async move {
                match catalog.auth_get_code().await {
                    Ok(code) => {
                        let _ = tx.send(UiEvent::LoginCode {
                            user_code: code.user_code.clone(),
                            url: code.verification_url.clone(),
                        });
                        let result = catalog
                            .auth_wait_login(&code)
                            .await
                            .map_err(|e| format!("{e:#}"));
                        let _ = tx.send(UiEvent::LoginDone(result));
                    }
                    Err(e) => {
                        let _ = tx.send(UiEvent::LoginDone(Err(format!("{e:#}"))));
                    }
                }
            });
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_login_browser(move || {
            let Some(ui) = w.upgrade() else { return };
            // A repeated click (or clicking browser sign-in again after a
            // stalled launch) must not be silently swallowed: cancel the old
            // attempt and start a fresh one with its own sequence token.
            let (catalog, runtime, tx, seq) = {
                let mut s = st.borrow_mut();
                s.login_seq = s.login_seq.wrapping_add(1);
                browser_login::set_login_attempt_epoch(s.login_seq);
                (
                    s.catalog.clone(),
                    s.runtime.clone(),
                    s.event_tx.clone(),
                    s.login_seq,
                )
            };
            ui.set_login_busy(true);
            ui.set_login_oauth_code("".into());
            ui.set_login_status("".into());
            let profile_dir = app_data_dir().join("browser-login-profile");
            let host_hwnd = {
                use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                ui.window()
                    .window_handle()
                    .window_handle()
                    .ok()
                    .and_then(|h| match h.as_raw() {
                        RawWindowHandle::Win32(w) => Some(w.hwnd.get() as isize),
                        _ => None,
                    })
            };
            runtime.spawn(async move {
                let cookie = tokio::task::spawn_blocking(move || {
                    browser_login::run_browser_login(
                        &profile_dir,
                        Duration::from_secs(600),
                        host_hwnd,
                        seq,
                    )
                })
                .await
                .unwrap_or_else(|e| Err(format!("browser sign-in task failed: {e}")));
                match cookie {
                    Ok(cookie) => {
                        let result = catalog
                            .set_auth_cookie(&cookie)
                            .await
                            .map_err(|e| format!("{e:#}"));
                        let _ = tx.send(UiEvent::ManualLogin {
                            seq,
                            cookie: Some(cookie),
                            result,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(UiEvent::ManualLogin {
                            seq,
                            cookie: None,
                            result: Err(e),
                        });
                    }
                }
            });
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_account_dialog_open(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                s.ensure_account_migrated();
                s.sync_account_ui(&ui);
                if s.settings.account.logged_in {
                    s.spawn_account_profile_refresh(false);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_account_select(move |email| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().switch_account(&ui, email.as_str());
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_account_guest(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().switch_to_guest(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        ui.on_close_account_dialog(move || {
            if let Some(ui) = w.upgrade() {
                ui.set_show_account_dialog(false);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_login_cancel_browser(move || {
            if let Some(ui) = w.upgrade() {
                {
                    let mut s = st.borrow_mut();
                    s.login_seq = s.login_seq.wrapping_add(1);
                    browser_login::set_login_attempt_epoch(s.login_seq);
                }
                // The cancelled attempt's result will arrive with a stale seq
                // and be ignored, so clear the busy flag here immediately.
                ui.set_login_busy(false);
                ui.set_login_status("".into());
            }
        });
    }
    {
        let w = weak.clone();
        ui.on_login_open_url(move || {
            if let Some(ui) = w.upgrade() {
                let url = ui.get_login_oauth_url();
                let url = if url.trim().is_empty() { "https://www.google.com/device".to_string() } else { url.to_string() };
                open_external_url(&url);
            }
        });
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_login_copy_code(move || {
            if let Some(ui) = w.upgrade() {
                let code = ui.get_login_oauth_code().to_string();
                if code.trim().is_empty() { return; }
                let lang = st.borrow().settings.content.language.clone();
                match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(code)) {
                    Ok(()) => { ui.set_login_status(localization::host_text(&lang, "code_copied").into()); }
                    Err(e) => { ui.set_login_status(format!("{}: {e}", localization::host_text(&lang, "copy_code_failed")).into()); }
                }
            }
        });
    }
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_dlg_filter_edited(move |query| {
            if let Some(ui) = w.upgrade() {
                if ui.get_dlg_section() != "bind-theme" {
                    return;
                }
                let q = query.trim().to_lowercase();
                let all = st.borrow().theme_bind_picker_options();
                let filtered: Vec<DialogOption> = if q.is_empty() {
                    all
                } else {
                    all.into_iter()
                        .filter(|opt| opt.label.to_lowercase().contains(&q))
                        .collect()
                };
                ui.set_dlg_options(ModelRc::new(VecModel::from(filtered)));
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_dlg_check_toggle(move |value| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                if ui.get_dlg_section() != "home-chips" {
                    return;
                }
                let v = value.to_string();
                if let Some(pos) = s.home_chip_pending.iter().position(|x| x == &v) {
                    s.home_chip_pending.remove(pos);
                } else {
                    s.home_chip_pending.push(v);
                }
                s.refresh_chip_dialog_options(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_home_chips_toggle_all(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let all: Vec<String> = s
                    .chip_dialog_options()
                    .into_iter()
                    .map(|(_, value)| value)
                    .collect();
                let all_selected = !all.is_empty()
                    && all.iter().all(|v| s.home_chip_pending.iter().any(|p| p == v));
                if all_selected {
                    s.home_chip_pending.clear();
                } else {
                    s.home_chip_pending = all;
                }
                s.refresh_chip_dialog_options(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_home_chips_save(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                s.settings.content.home_chip_ids = s.home_chip_pending.clone();
                s.settings.content.home_chip_ids_configured = true;
                let _ = s.settings.save(&s.store);
                ui.set_dlg_visible(false);
                let items = s.all_genres.clone();
                s.apply_genres(&ui, &items);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_search_closed(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                s.search_seq = s.search_seq.wrapping_add(1);
                s.suggest_seq = s.suggest_seq.wrapping_add(1);
                ui.set_is_loading(false);
                ui.set_search_field_active(false);
                ui.set_search_suggestion_terms(model_rc(Vec::<slint::SharedString>::new()));
                s.set_card_list(ListRef::SearchSuggestions, &[], 80);
                ui.set_home_scroll_y(0.0);
                ui.set_active_page("home".into());
                s.current_page = "home".into();
                s.forward_stack.clear();
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_pin_detail(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().toggle_pin_current_detail(&ui);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_unpin_item(move |idx| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let i = idx.max(0) as usize;
                if i < s.settings.content.pinned_items.len() {
                    s.settings.content.pinned_items.remove(i);
                    let _ = s.settings.save(&s.store);
                    s.publish_pinned(&ui);
                    s.refresh_detail_pinned(&ui);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_open_pinned(move |idx| {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().open_pinned(&ui, idx.max(0) as usize);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_shortcut(move |action| {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            match action.as_str() {
                "search" => s.open_home_search(&ui),
                "play-pause" => s.toggle_playback(&ui),
                "backward" => s.seek_relative(&ui, -5.0),
                "forward" => s.seek_relative(&ui, 5.0),
                "next" => {
                    let _ = s.step_track(&ui, 1);
                }
                "previous" => {
                    let _ = s.step_track(&ui, -1);
                }
                "volume-up" => s.adjust_volume(&ui, 0.05),
                "volume-down" => s.adjust_volume(&ui, -0.05),
                "mute" => {
                    // Old AppShortcuts M: volume>0 -> remember & set 0, else restore remembered
                    // (at least 10%); it changes the volume rather than a separate mute flag.
                    if s.volume > 0.0 {
                        s.saved_volume = s.volume;
                        s.set_volume_level(&ui, 0.0);
                    } else {
                        let v = s.saved_volume.max(0.1);
                        s.set_volume_level(&ui, v);
                    }
                }
                "like" => s.toggle_like_current(&ui),
                "nav-back" => {
                    s.go_back(&ui);
                }
                "nav-forward" => {
                    s.go_forward(&ui);
                }
                _ => {}
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_speed_step(move |delta| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let next = adjusted_playback_speed(s.settings.playback.playback_speed, delta as f32);
                s.settings.playback.playback_speed = next;
                s.apply_playback_processing();
                let _ = s.settings.save(&s.store);
                sync_remix_to_ui(&ui, &s.settings);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_speed_set(move |value| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                s.settings.playback.playback_speed = playback_speed_from_unit(value);
                s.apply_playback_processing();
                let _ = s.settings.save(&s.store);
                sync_remix_to_ui(&ui, &s.settings);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_pitch_step(move |delta| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let next = adjusted_pitch_semitones(s.settings.playback.pitch_semitones, delta);
                s.settings.playback.pitch_semitones = next;
                s.apply_playback_processing();
                let _ = s.settings.save(&s.store);
                sync_remix_to_ui(&ui, &s.settings);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_pitch_set(move |value| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let next = if value.is_finite() {
                    (value.round() as i32).clamp(-12, 12)
                } else {
                    0
                };
                s.settings.playback.pitch_semitones = next;
                s.apply_playback_processing();
                let _ = s.settings.save(&s.store);
                sync_remix_to_ui(&ui, &s.settings);
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_toggle_remix_effect(move |id| {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                let mut enabled = s.settings.playback.remix_effects.clone();
                if remix::toggle_effect(&mut enabled, id.as_str()) {
                    s.settings.playback.remix_effects = enabled;
                    s.apply_playback_processing();
                    let _ = s.settings.save(&s.store);
                    sync_remix_to_ui(&ui, &s.settings);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_clear_remix_effects(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                if !s.settings.playback.remix_effects.is_empty() {
                    s.settings.playback.remix_effects.clear();
                    s.apply_playback_processing();
                    let _ = s.settings.save(&s.store);
                    sync_remix_to_ui(&ui, &s.settings);
                }
            }
        });
    }
    {
        let w = weak.clone();
        let st = state.clone();
        ui.on_reset_speed_pitch(move || {
            if let Some(ui) = w.upgrade() {
                let mut s = st.borrow_mut();
                // Header Reset neutralises the whole popover: manual speed/pitch, every remix
                // preset and the equalizer (flat, disabled). The EQ section also has its own
                // per-section reset via `eq-reset`.
                s.settings.playback.playback_speed = 1.0;
                s.settings.playback.pitch_semitones = 0;
                s.settings.playback.remix_effects.clear();
                s.settings.equalizer.enabled = false;
                s.settings.equalizer.apply_preset("Flat");
                s.apply_playback_processing();
                let _ = s.settings.save(&s.store);
                sync_settings_to_ui(&ui, &s.settings);
            }
        });
    }
    let _ = weak;
}

#[derive(Debug)]
enum UiEvent {
    MusicTracking {
        generation: u64,
        tracking: aira_core::watch_tracking::PlaybackTracking,
        itag: u32,
    },
    Home(Result<HomeFeed, String>),
    HomeBrowse {
        seq: u64,
        result: Result<ExploreFeed, String>,
    },
    HomeMore {
        seq: u64,
        result: Result<HomeFeed, String>,
    },
    AccountMixes {
        seq: u64,
        result: Result<Vec<Card>, String>,
    },
    Search {
        seq: u64,
        result: Result<SearchResults, String>,
    },
    StatsArtistThumbs(Vec<(String, Option<String>)>),
    Suggestions {
        seq: u64,
        result: Result<(Vec<String>, Vec<Card>), String>,
    },
    Genres(Result<Vec<GenreItem>, String>),
    GenrePage {
        seq: u64,
        result: Result<GenrePage, String>,
    },
    GenreMix {
        seq: u64,
        result: Result<Vec<Track>, String>,
    },
    MoreAlbums {
        seq: u64,
        result: Result<MoreAlbumsPage, String>,
    },
    Detail {
        seq: u64,
        result: Result<DetailPage, String>,
    },
    DetailContinuation {
        seq: u64,
        playlist_id: String,
        result: Result<PlaylistPage, String>,
    },
    QueueContinuation {
        seq: u64,
        playlist_id: String,
        continuation: String,
        result: Result<PlaylistPage, String>,
    },
    Lyrics {
        seq: u64,
        result: Result<LyricsData, String>,
        meta: String,
        doc: Option<LyricsDocument>,
    },
    LyricsCache {
        track_id: String,
        provider: LyricsProviderId,
        source_provider: LyricsProviderId,
        raw: String,
        doc: LyricsDocument,
    },
    SharedTrack(Result<Track, String>),
    Radio {
        seq: u64,
        result: Result<Vec<Track>, String>,
    },
    StreamResolved {
        seq: u64,
        track: Track,
        result: Result<ResolvedMedia, String>,
    },
    StreamRecovered {
        seq: u64,
        track_id: String,
        attempt: u32,
        audio_only_fallback: bool,
        result: Result<ResolvedMedia, String>,
    },
    SkipSegments {
        seq: u64,
        result: Result<Vec<SkipSegment>, String>,
    },
    Platform(platform_win::WindowEvent),
    MediaSessionOpened(Option<media_session::MediaSession>),
    MediaCommand(media_session::MediaCommand),
    DownloadProgress {
        track_id: String,
        title: String,
        downloaded: u64,
        total: Option<u64>,
    },
    DownloadDone {
        track: Track,
        file_path: String,
        quality: String,
        result: Result<u64, String>,
    },
    OfflinePlaylistFetched {
        playlist_id: String,
        title: String,
        result: Result<(String, Vec<Track>), String>,
    },
    OfflinePlaylistScanDone,
    LastFmLogin(Result<String, String>),
    LoginCode { user_code: String, url: String },
    LoginDone(Result<(), String>),
    ManualLogin {
        seq: u64,
        cookie: Option<String>,
        result: Result<(), String>,
    },
    SessionRestore(Result<(), String>),
    AccountProfile {
        seq: u64,
        result: Result<FetchedAccountProfile, String>,
    },
    OpenArtist { seq: u64, result: Result<Option<String>, String> },
    TrackByline(SongInfo),
    TrackAlbumResolved {
        track_id: String,
        album: Option<String>,
        album_id: Option<String>,
    },
    RemoteLibrary {
        started_at: i64,
        liked: Result<RemoteCollection<Track>, String>,
        history: Result<RemoteCollection<Track>, String>,
        artists: Result<RemoteCollection<Card>, String>,
        saved_albums: Result<RemoteCollection<Card>, String>,
        saved_playlists: Result<RemoteCollection<Card>, String>,
        saved_tracks: Result<RemoteCollection<Track>, String>,
    },
    RatingStatus {
        seq: u64,
        track: Track,
        result: Result<LikeStatus, String>,
    },
    OutboxFlushed {
        results: Vec<OutboxAttemptResult>,
        then_sync: bool,
    },
    PlaylistSyncFinished {
        outcomes: Vec<PlaylistSyncOutcome>,
    },
    SongInfo {
        seq: u64,
        track_id: String,
        result: Result<SongInfo, String>,
    },
    LogoutDone,
    UpdateCheck(Result<UpdateInfo, String>),
    Announcements(Result<Vec<notifications::Announcement>, String>),
}

#[derive(Clone, Debug)]
struct OutboxAttemptResult {
    id: i64,
    action: RemoteAction,
    result: Result<(), String>,
}

#[derive(Clone, Debug)]
struct PlaylistSyncOutcome {
    local_playlist_id: i64,
    revision: i64,
    kind: String,
    title: String,
    description_updated: Option<String>,
    remote_playlist_id: Option<String>,
    result: Result<(), String>,
}

#[derive(Clone, Debug)]
struct UpdateInfo {
    version: String,
    notes: String,
    url: String,
}

#[derive(Clone, Debug)]
struct FetchedAccountProfile {
    primary: AccountProfileInfo,
    accounts: Vec<AccountProfileInfo>,
}

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Resolve the account display name/avatar: browser-cookie profile first when a
/// cookie session is present (TV OAuth has no token for cookie logins), with the
/// TV OAuth accounts endpoint as fallback. Also collects the multi-account switcher
/// list (best effort) so browser login can seed all Google accounts.
async fn fetch_account_profile(
    catalog: &Catalog,
    cookie: &str,
) -> Result<FetchedAccountProfile, String> {
    let cookie = cookie.trim();
    if !cookie.is_empty() {
        match catalog.account_profile_cookie_info(cookie).await {
            Ok(mut primary) => {
                let mut accounts = catalog.accounts_list_cookie(cookie).await.unwrap_or_default();
                let home = if primary
                    .thumb
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                {
                    catalog.account_profile_home_cookie(cookie).await.ok()
                } else {
                    None
                };
                ratings::resolve_account_profiles(&mut primary, &mut accounts, home.as_ref());
                return Ok(FetchedAccountProfile { primary, accounts });
            }
            Err(cookie_err) => {
                let cookie_err = format!("{cookie_err:#}");
                match catalog.account_profile().await {
                    Ok((name, thumb)) => {
                        let info = AccountProfileInfo {
                            name,
                            email: String::new(),
                            page_id: None,
                            thumb: thumb.and_then(|t| ratings::clean_avatar_url(&t)),
                        };
                        return Ok(FetchedAccountProfile {
                            accounts: vec![info.clone()],
                            primary: info,
                        });
                    }
                    Err(tv_err) => {
                        if let Ok(info) = catalog.account_profile_home_cookie(cookie).await {
                            if !info.name.trim().is_empty() {
                                return Ok(FetchedAccountProfile {
                                    accounts: vec![info.clone()],
                                    primary: info,
                                });
                            }
                        }
                        return Err(format!(
                            "cookie profile: {cookie_err}; TV profile: {tv_err:#}"
                        ));
                    }
                }
            }
        }
    }
    let (name, thumb) = catalog
        .account_profile()
        .await
        .map_err(|e| format!("{e:#}"))?;
    let info = AccountProfileInfo {
        name,
        email: String::new(),
        page_id: None,
        thumb: thumb.and_then(|t| ratings::clean_avatar_url(&t)),
    };
    Ok(FetchedAccountProfile {
        accounts: vec![info.clone()],
        primary: info,
    })
}

fn version_newer(latest: &str, current: &str) -> bool {
    let parse = |s: &str| -> Vec<u32> {
        s.trim_start_matches('v')
            .split(|c: char| !c.is_ascii_digit())
            .filter(|p| !p.is_empty())
            .filter_map(|p| p.parse::<u32>().ok())
            .collect()
    };
    parse(latest) > parse(current)
}


#[derive(Clone)]
struct ImageCacheEntry {
    image: Image,
    bytes: usize,
}

/// Bounded LRU cache of decoded artwork. Entries are touched on lookup so home/search
/// scroll bursts evict least-recently-shown covers instead of wiping the whole cache
/// (which caused visible covers to disappear and be re-downloaded on every refresh).
struct ImageCache {
    entries: HashMap<String, ImageCacheEntry>,
    order: VecDeque<String>,
    bytes: usize,
}

impl ImageCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    fn bytes(&self) -> usize {
        self.bytes
    }

    fn get(&mut self, key: &str) -> Option<&Image> {
        if !self.entries.contains_key(key) {
            return None;
        }
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            if let Some(k) = self.order.remove(pos) {
                self.order.push_back(k);
            }
        }
        self.entries.get(key).map(|entry| &entry.image)
    }

    fn insert(&mut self, key: String, image: Image, bytes: usize) -> Option<Image> {
        if let Some(old) = self.entries.get(&key) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
        }
        self.order.push_back(key.clone());
        self.bytes = self.bytes.saturating_add(bytes);
        self.entries
            .insert(key, ImageCacheEntry { image, bytes })
            .map(|entry| entry.image)
    }

    #[cfg(test)]
    fn remove(&mut self, key: &str) -> Option<Image> {
        let entry = self.entries.remove(key)?;
        self.bytes = self.bytes.saturating_sub(entry.bytes);
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        Some(entry.image)
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
    }

    /// Evict least-recently-used entries until both limits hold. Returns evicted keys so
    /// callers can drop them from the in-flight dedup set and allow a later re-request.
    fn evict_to_limits(&mut self, max_entries: usize, max_bytes: usize) -> Vec<String> {
        let mut evicted = Vec::new();
        loop {
            let over_entries = self.entries.len() > max_entries;
            let over_bytes = self.bytes > max_bytes;
            if !over_entries && !over_bytes {
                break;
            }
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(entry.bytes);
                evicted.push(oldest);
            }
        }
        evicted
    }
}

/// Effective decoded-artwork byte budget. The legacy `-1` setting means "unlimited"; cap it
/// with a sane default so browsing large libraries cannot grow decoded cover memory without bound.
fn image_cache_byte_limit(max_song_cache_size_mb: i64) -> usize {
    if max_song_cache_size_mb > 0 {
        (max_song_cache_size_mb as usize).saturating_mul(1024 * 1024)
    } else {
        DEFAULT_IMAGE_CACHE_BYTES
    }
}

/// Only lists rendered by the current page/tab/overlay keep decoded artwork. Everything else
/// drops its cover buffers (entries/text stay loaded) and re-requests covers when shown again.
fn list_is_active_for(
    which: ListRef,
    page: &str,
    library_tab: &str,
    now_visible: bool,
) -> bool {
    let in_library = page == "library";
    match which {
        ListRef::Quick | ListRef::Row(_) | ListRef::OverlayRow(_) => page == "home",
        ListRef::AccountMixes => in_library && library_tab == "mixes",
        // Search is rendered inline on Home (and detail pickers can still live on other
        // pages); gating solely on the legacy "search" page left every search/suggestion
        // cover unrequested and empty.
        ListRef::Search
        | ListRef::SearchVideos
        | ListRef::SearchSuggestions
        | ListRef::SearchAlbums
        | ListRef::SearchArtists
        | ListRef::SearchPlaylists => matches!(page, "home" | "search"),
        ListRef::Liked => in_library && library_tab == "liked",
        ListRef::Disliked => in_library && library_tab == "disliked",
        ListRef::Recent => {
            page == "statistics" || (in_library && (library_tab == "your" || library_tab == "recent"))
        }
        ListRef::FollowedArtists => in_library && library_tab == "followed",
        ListRef::SavedAlbums => {
            in_library && matches!(library_tab, "your" | "favorite" | "albums")
        }
        ListRef::SavedPlaylists => in_library && library_tab == "favorite",
        ListRef::SavedTracks => in_library && library_tab == "favorite",
        ListRef::DownloadedTracks => in_library && library_tab == "downloaded",
        ListRef::Queue => now_visible,
        // Small list also rendered by the add-to-playlist picker on any page.
        ListRef::LocalPlaylists => true,
        ListRef::LocalMix => page == "local-mix",
        ListRef::MoreAlbums => page == "more-albums",
        ListRef::DetailTracks | ListRef::DetailCards(_) => page == "detail",
        ListRef::StatsArtists | ListRef::StatsAlbums => page == "statistics",
        ListRef::StatsTracks => page == "statistics" || (in_library && library_tab == "most"),
    }
}

fn sync_card_list_covers(
    list: &mut CardList,
    active: bool,
    cache: &mut ImageCache,
    requested: &mut HashSet<String>,
    queue: &Arc<ImageQueue>,
) {
    if active {
        list.hydrate_covers(cache, requested, queue);
    } else {
        for key in list.release_covers() {
            requested.remove(&key);
        }
    }
}

struct ImageJob {
    key: String,
    url: String,
    fallback_url: Option<String>,
    size: u32,
    avatar: bool,
    cookie: Option<String>,
    /// Lower values fetch first: 0 = now-playing cover/detail art, 1 = backdrop/avatar, 2 = rows/cards.
    priority: u8,
}

#[derive(Default)]
struct ImageQueueInner {
    high: VecDeque<ImageJob>,
    normal: VecDeque<ImageJob>,
}

#[derive(Default)]
struct ImageQueue {
    inner: Mutex<ImageQueueInner>,
    cv: Condvar,
}

enum ImageRequestKind<'a> {
    Cover { priority: u8 },
    Avatar { cookie: Option<&'a str> },
}

impl ImageQueue {
    fn push(&self, job: ImageJob) {
        if let Ok(mut q) = self.inner.lock() {
            if job.priority <= 1 {
                q.high.push_back(job);
            } else {
                q.normal.push_back(job);
            }
            self.cv.notify_one();
        }
    }

    fn pop(&self) -> ImageJob {
        let mut q = self.inner.lock().unwrap();
        loop {
            if let Some(job) = q.high.pop_front().or_else(|| q.normal.pop_front()) {
                return job;
            }
            q = self.cv.wait(q).unwrap();
        }
    }

    #[cfg(test)]
    fn pending_len(&self) -> usize {
        self.inner
            .lock()
            .map(|q| q.high.len() + q.normal.len())
            .unwrap_or(0)
    }
}

/// Build the blocking HTTP client used for cover art with the currently configured proxy.
fn build_image_client(proxy_url: Option<&str>) -> Option<reqwest::blocking::Client> {
    let mut builder = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(8))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AiraRust/0.1");
    if let Some(url) = proxy_url {
        if let Ok(proxy) = reqwest::Proxy::all(url) {
            builder = builder.proxy(proxy);
        }
    }
    builder.build().ok()
}

/// Only send the saved Google cookie to Google/YouTube-owned media hosts.
fn is_trusted_avatar_host(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    const SUFFIXES: [&str; 6] = [
        "googleusercontent.com",
        "ggpht.com",
        "google.com",
        "youtube.com",
        "ytimg.com",
        "gstatic.com",
    ];
    SUFFIXES
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
}

fn image_request(
    client: &reqwest::blocking::Client,
    url: &str,
    job: &ImageJob,
) -> reqwest::blocking::RequestBuilder {
    let mut req = client.get(url);
    if job.avatar {
        req = req
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
            )
            .header("Accept", "image/avif,image/webp,image/apng,image/*,*/*;q=0.8")
            .header("Referer", "https://music.youtube.com/")
            .header("Origin", "https://music.youtube.com");
        if let Some(cookie) = job.cookie.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
            if is_trusted_avatar_host(url) {
                req = req.header("Cookie", cookie);
            }
        }
    }
    req
}

fn decode_image_job(bytes: &[u8], size: u32) -> anyhow::Result<(u32, u32, Vec<u8>)> {
    let img = image::load_from_memory(bytes)?;
    let rgba = img.resize_to_fill(size, size, image::imageops::FilterType::Triangle)
        .to_rgba8();
    let (width, height) = rgba.dimensions();
    Ok((width, height, rgba.into_raw()))
}

fn is_retryable_image_error(err: &anyhow::Error) -> bool {
    if let Some(req_err) = err.downcast_ref::<reqwest::Error>() {
        if let Some(status) = req_err.status() {
            return status.is_server_error() || status.as_u16() == 408 || status.as_u16() == 429;
        }
        // Timeouts, resets, DNS/TLS handshake hiccups are transient.
        return true;
    }
    // Invalid/truncated image payloads and other local decode errors won't heal on retry.
    if err.downcast_ref::<image::ImageError>().is_some() {
        return false;
    }
    true
}

fn image_retry_backoff(attempt: u32) -> Duration {
    Duration::from_millis(150 * (1u64 << attempt.min(4)))
}

fn fetch_image_url(
    client: &reqwest::blocking::Client,
    job: &ImageJob,
    url: &str,
) -> anyhow::Result<(u32, u32, Vec<u8>)> {
    let mut last_err = None;
    for attempt in 0..IMAGE_MAX_ATTEMPTS {
        let result = (|| -> anyhow::Result<(u32, u32, Vec<u8>)> {
            let resp = image_request(client, url, job)
                .send()?
                .error_for_status()?;
            let bytes = resp.bytes()?;
            decode_image_job(&bytes, job.size)
        })();
        match result {
            Ok(decoded) => return Ok(decoded),
            Err(err) => {
                let retryable = is_retryable_image_error(&err);
                last_err = Some(err);
                if !retryable || attempt + 1 >= IMAGE_MAX_ATTEMPTS {
                    break;
                }
                std::thread::sleep(image_retry_backoff(attempt));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("image fetch failed")))
}

fn fetch_image_job(
    client: &reqwest::blocking::Client,
    job: &ImageJob,
) -> anyhow::Result<(u32, u32, Vec<u8>)> {
    match fetch_image_url(client, job, &job.url) {
        Ok(decoded) => Ok(decoded),
        Err(primary_err) => {
            if let Some(fallback) = job
                .fallback_url
                .as_deref()
                .filter(|fallback| *fallback != job.url)
            {
                fetch_image_url(client, job, fallback).map_err(|fallback_err| {
                    anyhow::anyhow!("{primary_err}; fallback: {fallback_err}")
                })
            } else {
                Err(primary_err)
            }
        }
    }
}

/// Decoded artwork delivered off the UI thread. Building the `slint::Image`
/// (and accent sampling for priority art) on the worker avoids copying/building
/// on the UI event loop for every cover in a Home/Search burst.
enum ImageEvent {
    Loaded {
        key: String,
        buffer: SharedPixelBuffer<Rgba8Pixel>,
        bytes: usize,
    },
    Failed {
        key: String,
    },
}

fn image_worker(
    queue: Arc<ImageQueue>,
    tx: Sender<ImageEvent>,
    proxy_url: Arc<Mutex<Option<String>>>,
) {
    let mut current_proxy: Option<String> = None;
    let mut client: Option<reqwest::blocking::Client> = None;
    loop {
        let job = queue.pop();
        // Rebuild the client when the proxy settings change at runtime.
        let wanted = proxy_url.lock().ok().and_then(|g| g.clone());
        if client.is_none() || wanted != current_proxy {
            client = build_image_client(wanted.as_deref());
            current_proxy = wanted;
        }
        let Some(client) = client.as_ref() else {
            let _ = tx.send(ImageEvent::Failed { key: job.key });
            continue;
        };
        let event = match fetch_image_job(client, &job) {
            Ok((width, height, pixels)) => {
                let bytes = pixels.len();
                let buffer =
                    SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&pixels, width, height);
                ImageEvent::Loaded {
                    key: job.key,
                    buffer,
                    bytes,
                }
            }
            Err(err) => {
                eprintln!(
                    "[image] failed to load {} image: {err:#}",
                    if job.avatar { "avatar" } else { "artwork" }
                );
                ImageEvent::Failed { key: job.key }
            }
        };
        if tx.send(event).is_err() {
            break;
        }
    }
}

struct AccountListState {
    model: Rc<VecModel<AccountItem>>,
    entries: Vec<GoogleAccount>,
    keys: Vec<Option<String>>,
}

impl AccountListState {
    fn new() -> Self {
        Self {
            model: Rc::new(VecModel::from(Vec::<AccountItem>::new())),
            entries: Vec::new(),
            keys: Vec::new(),
        }
    }

    fn set_entries(
        &mut self,
        entries: Vec<GoogleAccount>,
        items: Vec<AccountItem>,
        keys: Vec<Option<String>>,
    ) {
        self.entries = entries;
        self.keys = keys;
        self.model.set_vec(items);
    }

    fn apply_image(&mut self, key: &str, image: &Image) -> bool {
        let mut changed = false;
        for i in 0..self.keys.len() {
            if self.keys[i].as_deref() == Some(key) {
                if let Some(entry) = self.entries.get(i) {
                    self.model.set_row_data(
                        i,
                        AccountItem {
                            id: entry.email.clone().into(),
                            name: entry.name.clone().into(),
                            email: entry.email.clone().into(),
                            initials: account_initials(&entry.name, &entry.email).into(),
                            thumb: image.clone(),
                            is_used: entry.is_used,
                        },
                    );
                    changed = true;
                }
            }
        }
        changed
    }
}

struct CardList {
    model: Rc<VecModel<CardItem>>,
    entries: Vec<Card>,
    keys: Vec<Option<String>>,
    covers: Vec<Image>,
    /// Decoded artwork edge used when this list requests/hydrates covers.
    cover_size: u32,
    /// Map from artwork cache key to row indices so a decoded cover updates only the
    /// matching rows instead of scanning every list (and every queue row) linearly.
    key_index: HashMap<String, Vec<usize>>,
}

impl CardList {
    fn new() -> Self {
        Self {
            model: Rc::new(VecModel::from(Vec::<CardItem>::new())),
            entries: Vec::new(),
            keys: Vec::new(),
            covers: Vec::new(),
            cover_size: 0,
            key_index: HashMap::new(),
        }
    }

    fn set_cards(
        &mut self,
        cards: Vec<Card>,
        mut items: Vec<CardItem>,
        keys: Vec<Option<String>>,
        cover_size: u32,
    ) {
        // Preserve already decoded covers by cache key across list refreshes. A cover that
        // was LRU-evicted (or is still loading) otherwise reset to `Image::default()` and
        // visibly disappeared until the fetch worker delivered it again.
        let mut previous_by_key: HashMap<String, Image> = HashMap::new();
        for (i, key) in self.keys.iter().enumerate() {
            if let Some(key) = key {
                if let Some(cover) = self.covers.get(i) {
                    if cover.size().width > 0 {
                        previous_by_key.insert(key.clone(), cover.clone());
                    }
                }
            }
        }
        let mut covers = Vec::with_capacity(items.len());
        for (i, item) in items.iter_mut().enumerate() {
            let mut cover = item.cover.clone();
            if cover.size().width == 0 {
                if let Some(previous) = keys
                    .get(i)
                    .and_then(|key| key.as_ref())
                    .and_then(|key| previous_by_key.get(key))
                {
                    cover = previous.clone();
                    item.cover = cover.clone();
                }
            }
            covers.push(cover);
        }
        self.covers = covers;
        self.entries = cards;
        self.keys = keys;
        self.cover_size = cover_size;
        self.key_index.clear();
        for (i, key) in self.keys.iter().enumerate() {
            if let Some(key) = key {
                self.key_index.entry(key.clone()).or_default().push(i);
            }
        }
        self.model.set_vec(items);
    }

    /// Drop every decoded cover held by this list and return the cache keys it released.
    /// Used for pages/tabs that are not currently visible so inactive models do not retain
    /// tens of megabytes of decoded artwork indefinitely.
    fn release_covers(&mut self) -> Vec<String> {
        let mut released = Vec::new();
        for i in 0..self.entries.len() {
            if let Some(key) = self.keys.get(i).and_then(|k| k.clone()) {
                released.push(key);
            }
            if let Some(cover) = self.covers.get_mut(i) {
                *cover = Image::default();
            }
            if let Some(slot) = self.keys.get_mut(i) {
                *slot = None;
            }
            if let Some(mut item) = self.model.row_data(i) {
                if item.cover.size().width > 0 {
                    item.cover = Image::default();
                    self.model.set_row_data(i, item);
                }
            }
        }
        self.key_index.clear();
        released
    }

    /// Re-request artwork for every entry of a list that became visible again.
    fn hydrate_covers(
        &mut self,
        cache: &mut ImageCache,
        requested: &mut HashSet<String>,
        queue: &Arc<ImageQueue>,
    ) -> bool {
        let end = self.entries.len();
        self.hydrate_covers_range(cache, requested, queue, 0, end, 2)
    }

    /// Hydrate only the `[start, end)` window of rows. Used by the virtualized queue so
    /// opening a 600+ track queue requests/decodes artwork for the viewport (+ overscan)
    /// instead of enqueueing hundreds of covers behind each other. `priority` is forwarded
    /// to the image worker queue (visible queue rows use 1 so they jump ahead of card art).
    fn hydrate_covers_range(
        &mut self,
        cache: &mut ImageCache,
        requested: &mut HashSet<String>,
        queue: &Arc<ImageQueue>,
        start: usize,
        end: usize,
        priority: u8,
    ) -> bool {
        if self.cover_size == 0 || self.entries.is_empty() {
            return false;
        }
        let end = end.min(self.entries.len());
        if start >= end {
            return false;
        }
        let mut changed = false;
        for i in start..end {
            if self.keys.get(i).and_then(|k| k.as_ref()).is_some() {
                continue;
            }
            let Some(thumb) = self.entries[i].thumbnail.as_deref() else {
                continue;
            };
            let (image, key) = AppState::cover_for_priority(
                cache,
                requested,
                queue,
                Some(thumb),
                self.cover_size,
                priority,
            );
            if let Some(key) = key {
                if self.keys.len() <= i {
                    self.keys.resize(i + 1, None);
                }
                self.keys[i] = Some(key.clone());
                self.key_index.entry(key).or_default().push(i);
            }
            if image.size().width > 0 {
                if self.covers.len() <= i {
                    self.covers.resize(i + 1, Image::default());
                }
                self.covers[i] = image.clone();
                if let Some(mut item) = self.model.row_data(i) {
                    item.cover = image;
                    self.model.set_row_data(i, item);
                    changed = true;
                }
            }
        }
        changed
    }

    fn apply_image(&mut self, key: &str, image: &Image) -> bool {
        let Some(indices) = self.key_index.get(key).cloned() else {
            return false;
        };
        let mut changed = false;
        for i in indices {
            if i >= self.covers.len() {
                continue;
            }
            self.covers[i] = image.clone();
            if let Some(mut item) = self.model.row_data(i) {
                item.cover = image.clone();
                self.model.set_row_data(i, item);
                changed = true;
            }
        }
        changed
    }

    /// Move an already-built row without rebuilding cards, covers or rating flags. This is
    /// the drop-time path for pointer queue reordering, so a large queue does not re-query
    /// the store or reset every row model on release.
    fn reorder(&mut self, from: usize, to: usize) -> bool {
        let len = self.entries.len();
        if len < 2 || from >= len || to >= len || from == to {
            return false;
        }
        debug_assert_eq!(self.keys.len(), len);
        debug_assert_eq!(self.covers.len(), len);
        let entry = self.entries.remove(from);
        self.entries.insert(to, entry);
        if self.keys.len() == len {
            let key = self.keys.remove(from);
            self.keys.insert(to, key);
        }
        if self.covers.len() == len {
            let cover = self.covers.remove(from);
            self.covers.insert(to, cover);
        }
        if let Some(item) = self.model.row_data(from) {
            self.model.remove(from);
            self.model.insert(to, item);
        } else {
            // Model out of sync with entries: rebuild the row list defensively.
            let count = self.entries.len();
            let _ = count;
        }
        true
    }

    /// Refresh the heart/rating flag of every track card from a snapshot taken once per
    /// refresh instead of issuing two SQLite point queries per card on the UI thread.
    fn sync_liked_from_ratings(&mut self, ratings: &HashMap<String, LikeStatus>) {
        for (i, card) in self.entries.iter().enumerate() {
            if card.kind != CardKind::Track {
                continue;
            }
            let (liked, disliked) = rating_flags_from_map(ratings, &card.id);
            if let Some(mut item) = self.model.row_data(i) {
                if item.liked != liked || item.disliked != disliked {
                    item.liked = liked;
                    item.disliked = disliked;
                    self.model.set_row_data(i, item);
                }
            }
        }
    }
}

/// How the current queue was started. Only an explicit playlist or a deliberately played
/// single track may keep disliked tracks; automatic/recommendation queues exclude them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum QueueAccess {
    /// Autoplay / recommendation / mix / search / list-context queue.
    #[default]
    Auto,
    /// One deliberately played track.
    SingleTrack,
    /// Explicit remote or local playlist.
    Playlist,
}

impl QueueAccess {
    fn allows_disliked(self) -> bool {
        !matches!(self, QueueAccess::Auto)
    }
}

#[derive(Clone, Debug)]
enum QueueSource {
    RemotePlaylist {
        playlist_id: String,
        continuation: Option<String>,
        /// Album/playlist detail page binding key when playback started from that page.
        binding_key: Option<String>,
    },
    /// Playback started from an album detail page. Access stays Auto (matching the previous
    /// behaviour where album playback used `Other` and pruned disliked tracks); only the
    /// album/playlist theme binding key is new.
    Album {
        album_id: String,
    },
    LocalPlaylist {
        id: Option<i64>,
    },
    SingleTrack,
    Other,
}

impl QueueSource {
    fn access(&self) -> QueueAccess {
        match self {
            QueueSource::RemotePlaylist { .. } | QueueSource::LocalPlaylist { .. } => {
                QueueAccess::Playlist
            }
            QueueSource::SingleTrack => QueueAccess::SingleTrack,
            QueueSource::Album { .. } | QueueSource::Other => QueueAccess::Auto,
        }
    }

    /// Theme binding key for a specific album/playlist source, or None for auto/radio/single
    /// track/unrelated sources that must restore the user's default theme.
    fn binding_key(&self) -> Option<String> {
        match self {
            QueueSource::RemotePlaylist { binding_key, .. } => binding_key.clone(),
            QueueSource::Album { album_id } if !album_id.trim().is_empty() => {
                Some(format!("album:{album_id}"))
            }
            QueueSource::LocalPlaylist { id } => id.map(|id| format!("local:{id}")),
            _ => None,
        }
    }
}

/// Remove every disliked track from an automatically built queue. The explicitly clicked
/// entry at `current_index` is always kept (even when disliked) so a deliberate single-track
/// play still works; the returned index points at it in the filtered queue.
fn filter_auto_queue_tracks(
    tracks: Vec<Track>,
    current_index: usize,
    is_disliked: impl Fn(&str) -> bool,
) -> (Vec<Track>, usize) {
    let mut kept = Vec::with_capacity(tracks.len());
    let mut new_index = 0usize;
    for (index, track) in tracks.into_iter().enumerate() {
        if index == current_index || !is_disliked(&track.id) {
            if index == current_index {
                new_index = kept.len();
            }
            kept.push(track);
        }
    }
    if current_index >= kept.len() && !kept.is_empty() {
        new_index = new_index.min(kept.len() - 1);
    }
    (kept, new_index)
}

/// Drop all disliked tracks from an automatic track source (radio, mixes, suggestions).
fn filter_disliked_tracks(
    tracks: Vec<Track>,
    is_disliked: impl Fn(&str) -> bool,
) -> Vec<Track> {
    tracks
        .into_iter()
        .filter(|track| !is_disliked(&track.id))
        .collect()
}

/// Remove disliked tracks from an automatic queue while keeping the currently playing entry.
/// Remaps `queue_index`, the shuffle permutation (source indices) and `shuffle_cursor` so the
/// current track and playback order stay valid. Returns `true` when anything was removed.
fn prune_disliked_from_auto_queue(
    queue: &mut Vec<Track>,
    queue_index: &mut Option<usize>,
    shuffle_order: &mut Vec<usize>,
    shuffle_cursor: &mut usize,
    is_disliked: impl Fn(&str) -> bool,
) -> bool {
    let old_len = queue.len();
    if old_len == 0 {
        return false;
    }
    let old_current = queue_index.filter(|&index| index < old_len);
    let mut old_to_new: Vec<Option<usize>> = Vec::with_capacity(old_len);
    let mut kept: Vec<Track> = Vec::with_capacity(old_len);
    let mut removed = false;
    for (index, track) in queue.drain(..).enumerate() {
        if Some(index) == old_current || !is_disliked(&track.id) {
            old_to_new.push(Some(kept.len()));
            kept.push(track);
        } else {
            old_to_new.push(None);
            removed = true;
        }
    }
    *queue = kept;
    if !removed {
        return false;
    }
    *queue_index = match old_current {
        Some(current) => old_to_new
            .get(current)
            .copied()
            .flatten()
            .or_else(|| (!queue.is_empty()).then_some(0)),
        None => queue_index.filter(|&current| current < queue.len()),
    };
    if shuffle_order.len() == old_len {
        *shuffle_order = shuffle_order
            .iter()
            .filter_map(|&old| old_to_new.get(old).copied().flatten())
            .collect();
        *shuffle_cursor = queue_index
            .and_then(|current| shuffle_order.iter().position(|&index| index == current))
            .unwrap_or(0);
    } else {
        shuffle_order.clear();
        *shuffle_cursor = 0;
    }
    true
}

fn should_prune_disliked_queue(access: QueueAccess) -> bool {
    matches!(access, QueueAccess::Auto)
}

fn saved_queue_access(queue: &PlaybackQueueState) -> QueueAccess {
    if queue.playlist_id.is_some() {
        QueueAccess::Playlist
    } else if queue.allow_disliked {
        QueueAccess::SingleTrack
    } else {
        QueueAccess::Auto
    }
}

/// Start fetching the next playlist page when this many (or fewer) entries remain
/// including the current one, matching the old player's `< 3` near-end trigger.
const QUEUE_CONTINUATION_PREFETCH_WINDOW: usize = 3;

fn should_preload_queue_continuation(queue_len: usize, current_index: usize) -> bool {
    queue_len > 0 && queue_len.saturating_sub(current_index) <= QUEUE_CONTINUATION_PREFETCH_WINDOW
}

/// Insert a source index into the shuffle permutation immediately after `current`.
/// Old indices at/after `inserted_at` shift by one to stay aligned with the source
/// queue after the insertion. Returns the shuffle cursor position of `current`.
fn insert_play_next_shuffle_index(
    order: &mut Vec<usize>,
    old_len: usize,
    current: usize,
    inserted_at: usize,
) -> usize {
    if old_len == 0 {
        order.clear();
        order.push(inserted_at);
        return 0;
    }
    if order.len() != old_len || !order.iter().any(|&index| index == current) {
        order.clear();
        order.extend(0..old_len);
        if let Some(pos) = order.iter().position(|&index| index == current) {
            order.swap(0, pos);
        }
    }
    let current_pos = order.iter().position(|&index| index == current).unwrap_or(0);
    for index in order.iter_mut() {
        if *index >= inserted_at {
            *index += 1;
        }
    }
    let insert_pos = (current_pos + 1).min(order.len());
    order.insert(insert_pos, inserted_at);
    current_pos
}

fn append_shuffle_index(order: &mut Vec<usize>, old_len: usize, new_index: usize) -> bool {
    if order.len() == old_len {
        order.push(new_index);
        true
    } else {
        false
    }
}

/// Apply a drag / context-menu reorder (`from` -> `to`, final source index) to the playback
/// queue. The currently playing entry stays selected by identity (its index follows the move),
/// and a shuffle permutation (if present) is remapped to the new source indices so it remains
/// a valid permutation of the same tracks and the shuffle cursor keeps pointing at the current
/// entry. Returns `false` for out-of-range or no-op moves.
fn reorder_queue_state<T>(
    queue: &mut Vec<T>,
    queue_index: &mut Option<usize>,
    shuffle_order: &mut [usize],
    shuffle_cursor: &mut usize,
    from: usize,
    to: usize,
) -> bool {
    let len = queue.len();
    if len < 2 || from >= len || to >= len || from == to {
        return false;
    }
    let item = queue.remove(from);
    queue.insert(to, item);
    if let Some(cur) = *queue_index {
        *queue_index = Some(if cur == from {
            to
        } else if from < cur && to >= cur {
            cur - 1
        } else if from > cur && to <= cur {
            cur + 1
        } else {
            cur
        });
    }
    for slot in shuffle_order.iter_mut() {
        *slot = if *slot == from {
            to
        } else if from < to && *slot > from && *slot <= to {
            *slot - 1
        } else if from > to && *slot >= to && *slot < from {
            *slot + 1
        } else {
            *slot
        };
    }
    if let Some(cur) = *queue_index {
        if let Some(pos) = shuffle_order.iter().position(|&index| index == cur) {
            *shuffle_cursor = pos;
        }
    }
    true
}

/// Upcoming source indices in actual playback order (shuffle order when active,
/// sequential otherwise), wrapping only for repeat-all and never returning the
/// current entry or duplicates.
fn upcoming_queue_indices(
    queue_len: usize,
    current_index: usize,
    shuffle_order: Option<&[usize]>,
    repeat_all: bool,
    count: usize,
) -> Vec<usize> {
    if queue_len <= 1 || count == 0 || current_index >= queue_len {
        return Vec::new();
    }
    let sequential: Vec<usize>;
    let order: &[usize] = match shuffle_order {
        Some(order) if order.len() == queue_len => order,
        _ => {
            sequential = (0..queue_len).collect();
            &sequential
        }
    };
    let Some(pos) = order.iter().position(|&index| index == current_index) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    let limit = if repeat_all {
        count.saturating_add(queue_len)
    } else {
        order.len().saturating_sub(pos + 1)
    };
    let mut step = 1usize;
    while result.len() < count && step <= limit {
        let position = pos + step;
        let index = if position < order.len() {
            order[position]
        } else if repeat_all {
            order[position % order.len()]
        } else {
            break;
        };
        if index != current_index && index < queue_len && !result.contains(&index) {
            result.push(index);
        }
        step += 1;
    }
    result
}

fn downloaded_playback_media(track_id: &str, file_path: String) -> ResolvedMedia {
    let mp4 = Path::new(&file_path).extension().and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("m4a") || e.eq_ignore_ascii_case("mp4"))
        .unwrap_or(false);
    ResolvedMedia {
        video_id: track_id.to_string(),
        audio_url: file_path,
        audio_mime: if mp4 { "audio/mp4" } else { "audio/webm" }.into(),
        audio_content_length: None,
        audio_itag: 0,
        audio_bitrate: 0,
        video_url: None,
        video_mime: None,
        video_content_length: None,
        video_muxed: false,
        video_itag: None,
        video_height: None,
        hls_url: None,
        is_video_track: false,
        source: "download".into(),
        captions: Vec::new(),
        playback_tracking: None,
    }
}

fn next_failed_playback_index(
    queue_len: usize,
    current: usize,
    shuffle_order: Option<&[usize]>,
    repeat_all: bool,
    mut eligible: impl FnMut(usize) -> bool,
) -> Option<usize> {
    upcoming_queue_indices(queue_len, current, shuffle_order, repeat_all, queue_len)
        .into_iter().find(|&index| eligible(index))
}

/// Host-side snapshot identity for the Windows media session. A change triggers an immediate
/// publish; otherwise the position is re-published every 5 seconds to correct drift.
#[derive(Clone, Debug, PartialEq, Eq)]
struct MediaPublishKey {
    track_id: Option<String>,
    title: String,
    artist: String,
    album: Option<String>,
    artwork_uri: Option<String>,
    is_playing: bool,
    can_go_next: bool,
    can_go_previous: bool,
    duration_ms: i64,
    shuffle_enabled: bool,
    repeat_mode: media_session::MediaRepeat,
}

/// Active YouTube playback-telemetry session (one CPN per stream playback).
struct WatchTelemetrySession {
    cpn: String,
    tracking: aira_core::watch_tracking::PlaybackTracking,
    /// Start of the current contiguous playback segment (`st`).
    period_start_ms: i64,
    /// Last observed player position.
    last_position_ms: i64,
    /// Position at the last watch-time heartbeat.
    last_emit_position_ms: i64,
    playing: bool,
    inflight: Arc<std::sync::atomic::AtomicUsize>,
}

/// Heartbeat period for watch-time beacons while playing.
const WATCH_HEARTBEAT_MS: i64 = 20_000;
const WATCH_FIRST_REPORT_MS: i64 = 5_540;
/// Max concurrent background telemetry requests per playback.
const WATCH_MAX_INFLIGHT: usize = 4;

struct AppState {
    scrobble: Option<Arc<tokio::sync::Mutex<ScrobbleManager>>>,
    feedback_tx: tokio::sync::mpsc::UnboundedSender<scrobbling::Feedback>,
    scrobbled_seq: u64,
    /// Current playback telemetry session (None when disabled, logged out, local/offline or
    /// when the resolved stream carried no `playbackTracking` block).
    watch_session: RefCell<Option<WatchTelemetrySession>>,
    /// Tracking info of the currently loaded stream, kept so enabling the toggle mid-track
    /// can start sending without re-resolving.
    current_playback_tracking: RefCell<Option<(aira_core::watch_tracking::PlaybackTracking, u32)>>,
    watch_generation: Cell<u64>,
    discord: Option<DiscordRpc>,
    discord_key: String,
    discord_last_attempt: Option<Instant>,
    /// Windows SMTC media session (None until the main window handle is available / on failure).
    media_session: Option<media_session::MediaSession>,
    media_open_in_flight: bool,
    media_open_failed: bool,
    media_last_open_attempt: Option<Instant>,
    media_ready_load: Option<(u64, Instant)>,
    pinned_cover_keys: Vec<Option<String>>,
    media_publish_key: Option<MediaPublishKey>,
    media_last_publish: Option<Instant>,
    tray: Option<platform_win::TrayIcon>,
    tray_popup: Option<Rc<TrayPopupWindow>>,
    tray_popup_open: bool,
    tray_popup_opened_at: Instant,
    tray_popup_armed: bool,
    last_titlebar_apply: Instant,
    last_island_periodic_sync: Instant,
    last_tray_popup_periodic_sync: Instant,
    /// Re-apply the embedded window icon once after the first event-loop tick so a late
    /// Slint/winit window-property sync cannot leave the large icon cleared.
    main_icon_reapplied: bool,
    _platform_window: Option<platform_win::MessageWindow>,
    _hotkeys: Option<platform_win::HotkeyManager>,
    background: background::BackgroundState,
    background_dirty_at: Option<Instant>,
    background_timer: Option<slint::Timer>,
    background_tx: Option<Sender<background::BackgroundRequest>>,
    /// Dynamic Dropper / colour-dialog pick results (target id or "@dialog", HEX or empty
    /// on cancel) sent by the picker worker thread and polled on the UI thread.
    studio_pick_tx: std::sync::mpsc::Sender<(String, String)>,
    studio_pick_rx: std::sync::mpsc::Receiver<(String, String)>,
    studio_pick_timer: Option<slint::Timer>,
    background_seq: u64,
    background_pending_spec: Option<(String, f32, f32, bool, bool)>,
    background_error_reported: Option<String>,
    island_wave_timer: Option<slint::Timer>,
    island_wave_cache: Option<IslandWaveCacheKey>,
    island_morph_until: Option<Instant>,
    video_timer: Option<slint::Timer>,
    /// Last active page/library tab/now-visible seen from Slint; drives per-page artwork retention.
    last_ui_page: String,
    last_ui_library_tab: String,
    last_ui_now_visible: bool,
    /// Queue tab visible row window signalled by Slint + last applied hydration range.
    queue_range_signal: Rc<Cell<(i32, i32)>>,
    queue_visible_range: Option<(usize, usize)>,
    queue_covers_dirty: bool,
    queue_cover_view: ModelRc<CardItem>,
    lyrics_cache_bytes: u64,
    cache_ui_dirty: bool,
    recorded_queue_albums: HashSet<String>,
    /// Debounced persistence for background slider drags (avoids a synchronous SQLite/settings
    /// save on every pointer-move tick, which made size/offset drags stutter).
    background_save_at: Option<Instant>,
    /// Latest-wins gate/coalescer + debounced save for live EQ/preamp fader drags.
    live_audio_gate: playback_effects::LiveAudioApplyGate,
    live_audio_timer: Option<slint::Timer>,
    eq_save_at: Option<Instant>,
    /// Debounced persistence for the Settings panel-opacity slider drags.
    panel_opacity_save_at: Option<Instant>,
    /// Debounced persistence for the Settings island visualizer sensitivity sliders.
    island_sensitivity_save_at: Option<Instant>,
    fade_stage: playback_effects::FadeStage,
    fade_in_started: Option<Instant>,
    last_filter_signature: String,
    preloaded_streams: Arc<Mutex<HashMap<String, (Instant, ResolvedMedia)>>>,
    muted: bool,
    catalog: Arc<Catalog>,
    catalog_locale: (String, String),
    store: Store,
    settings: AppSettings,
    runtime: tokio::runtime::Handle,
    player: Option<MpvPlayer>,
    current_track: Option<Track>,
    queue: Vec<Track>,
    queue_index: Option<usize>,
    play_seq: u64,
    /// Stream resolution / failure state for the current `play_seq` attempt.
    playback_attempt: PlaybackAttemptState,
    login_seq: u64,
    profile_seq: u64,
    rating_status_seq: u64,
    artist_seq: u64,
    song_info_seq: u64,
    song_info_cache: HashMap<String, SongInfo>,
    image_cache: ImageCache,
    requested_images: HashSet<String>,
    account_thumb_key: Option<String>,
    accounts: AccountListState,
    image_tx: Arc<ImageQueue>,
    image_proxy: Arc<Mutex<Option<String>>>,
    event_tx: Sender<UiEvent>,
    quick: CardList,
    rows: Vec<CardList>,
    home_row_titles: Vec<String>,
    /// Explore category tiles embedded in the base Home feed.
    home_shortcuts: Vec<ExploreShortcut>,
    /// Continuation token for automatically loaded FEmusic_home shelves.
    home_continuation: Option<String>,
    home_loading_more: bool,
    home_more_failed: bool,
    home_loaded_tokens: HashSet<String>,
    home_more_seq: u64,
    /// In-place Home feed used while a chip (genre/mood) or Explore shortcut filters Home.
    home_overlay_rows: [CardList; MAX_HOME_ROWS],
    home_overlay_row_titles: [String; MAX_HOME_ROWS],
    home_overlay_shortcuts: Vec<ExploreShortcut>,
    /// Empty for the base Home feed, otherwise "genre" or "browse".
    home_overlay_kind: String,
    home_overlay_title: String,
    home_overlay_loading: bool,
    /// Cancels stale in-place Home genre/browse responses when the selection changes.
    home_view_seq: u64,
    account_mixes: CardList,
    mixes_seq: u64,
    search: CardList,
    search_videos: CardList,
    search_suggestions: CardList,
    search_albums: CardList,
    search_artists: CardList,
    search_playlists: CardList,
    suggest_seq: u64,
    search_seq: u64,
    genre_mix_seq: u64,
    genre_mix_id: Option<String>,
    genre_mix_loading: bool,
    liked: CardList,
    disliked: CardList,
    recent: CardList,
    followed_artists: CardList,
    saved_albums: CardList,
    saved_playlists: CardList,
    saved_tracks: CardList,
    downloaded_tracks: CardList,
    queue_list: CardList,
    local_playlists: CardList,
    local_mix: CardList,
    more_albums: CardList,
    more_albums_seq: u64,
    artist_shelves: [&'static str; 5],
    detail_artist_id: Option<String>,
    detail_tracks: CardList,
    detail_continuation: Option<String>,
    detail_loading_more: bool,
    detail_more_seq: u64,
    detail_cards: [CardList; 5],
    stats_artists: CardList,
    stats_albums: CardList,
    stats_tracks: CardList,
    stats_range_days: u32,
    /// Resolved artist portraits keyed by artist credit; `None` records a completed fetch
    /// with no usable artwork so repeated statistics refreshes don't hammer the network.
    stats_artist_thumbs: HashMap<String, Option<String>>,
    stats_artist_fetching: HashSet<String>,
    volume: f32,
    audio_quality: String,
    repeat_mode: String,
    shuffle_on: bool,
    shuffle_order: Vec<usize>,
    shuffle_cursor: usize,
    queue_context: String,
    queue_playlist_id: Option<String>,
    queue_continuation: Option<String>,
    queue_local_source: bool,
    /// Source class of the live queue; drives disliked-track queue maintenance.
    queue_access: QueueAccess,
    queue_loading_more: bool,
    queue_more_seq: u64,
    pending_queue_advance: bool,
    duration: f64,
    current_time: f64,
    position_frac: f32,
    seek_hold_until: Instant,
    loaded_at: Option<Instant>,
    playback_started: bool,
    ended: bool,
    now_cover_key: Option<String>,
    now_author_key: Option<String>,
    detail_cover_key: Option<String>,
    last_position_text: String,
    last_duration_text: String,
    last_is_playing: bool,
    last_player_loading: bool,
    last_playback_loading: bool,
    current_page: String,
    back_page: String,
    page_stack: Vec<String>,
    forward_stack: Vec<String>,
    detail_seq: u64,
    detail_local_id: Option<i64>,
    detail_request: Option<(CardKind, String)>,
    detail_entity: Option<Card>,
    detail_playlist_id: Option<String>,
    lyrics_seq: u64,
    lyrics_lines: Vec<LyricDisplayLine>,
    lyrics_active: i32,
    lyrics_synced: bool,
    lyrics_time_ms: u64,
    radio_seq: u64,
    sponsor_seq: u64,
    skip_segments: Vec<SkipSegment>,
    skip_tracker: SkipTracker,
    downloading: HashSet<String>,
    download_cancels: HashMap<String, Arc<AtomicBool>>,
    player_video_mode: bool,
    /// True when the current video player renders frames into Slint via libmpv's software
    /// render API (`MpvPlayer::new_video_rendered`) instead of an audio-only player.
    player_video_embedded: bool,
    /// Last synced lyric line pushed as the video caption overlay in Slint.
    video_subtitle_line: String,
    /// True when a video-frame image was uploaded and must be cleared when video ends.
    video_frame_live: bool,
    stalled_since: Option<Instant>,
    sleep_deadline: Option<Instant>,
    sleep_end_of_track: bool,
    saved_volume: f32,
    last_queue_save: Instant,
    lastfm_password: String,
    stream_retry_count: u32,
    /// Failed ids in the current automatic traversal; manual play starts a fresh traversal.
    failed_playback_tracks: PlaybackFailureTraversal,
    playback_start_recorded: bool,
    /// Last position observed while mpv was actually playing; used to resume after a
    /// premature EOF/error resets time-pos to zero.
    last_playing_pos: f64,
    /// Active mid-track stream recovery (fresh URL + reload + seek back), if any.
    video_recovery: Option<VideoRecoveryState>,
    /// True when the current track was started with a video stream (even if the player later
    /// fell back to audio-only), so mid-track interruptions stay guarded.
    current_stream_video_mode: bool,
    /// Start of the latest online resolve, for latency logging.
    resolve_started_at: Option<Instant>,
    /// Throttles periodic position entries in the playback log.
    last_position_log_at: Option<Instant>,
    /// Last logged mpv state tuple so only transitions are written.
    last_player_state_log: String,
    all_genres: Vec<GenreItem>,
    home_chip_pending: Vec<String>,
    island: Option<Rc<IslandWindow>>,
    island_open: bool,
    island_suppressed: bool,
    island_fullscreen_check: Option<Instant>,
    island_expanded: bool,
    island_shrink_at: Option<Instant>,
    /// Browser-independent blend of real WASAPI process-loopback analysis frames (attack/release).
    island_visualizer: VisualFrame,
    island_visualizer_last_tick: Option<Instant>,
    /// Throttles opt-in `AIRA_ISLAND_DEBUG` host diagnostics to one line per second.
    island_visualizer_debug_at: Option<Instant>,
    /// Aira-only WASAPI process-loopback capture worker; exists only while the island is
    /// visible, playing and the selected visualizer style is reactive.
    island_audio_capture: Option<audio_visualizer::AudioCapture>,
    notifications: notifications::NotificationCenter,
    last_announcements_refresh: Option<Instant>,
    announcements_in_flight: bool,
    pending_update_url: String,
    update_status_key: String,
    update_status_arg: String,
    pending_restore_path: Option<String>,
    last_auto_backup_attempt: Option<Instant>,
    track_menu_target: Option<Track>,
    track_menu_origin: Option<(String, usize)>,
    track_menu_cover_key: Option<String>,
    credits: track_credits::Credits,
    /// Album/playlist binding key whose bound preset is currently owning the playback theme.
    theme_binding_active_source: Option<String>,
    /// True after the user manually picked/tuned a theme during a bound source; the manual
    /// theme stays displayed and the binding re-applies next time that source starts.
    theme_binding_manual: bool,
    /// Track selected for the "Add to a playlist" picker when opened from a row's
    /// context sheet (`None` means the Now Playing current track).
    playlist_picker_track: Option<Track>,
    last_window_observed: Option<platform_win::WindowState>,
    window_dirty_since: Option<Instant>,
    last_saved_floating: Option<platform_win::WindowState>,
    pending_search_focus: bool,
    library_refresh_at: Option<Instant>,
    outbox_flushing: bool,
    pending_sync_after_outbox: bool,
    playlist_sync_flushing: bool,
    playlist_sync_pending: bool,
    last_outbox_check: Option<Instant>,
    remote_sync_in_flight: bool,
    remote_sync_pending: bool,
    last_library_sync_at: Option<Instant>,
    offline_sync_in_progress: bool,
    offline_sync_pending: bool,
    offline_sync_total: usize,
    offline_sync_done: usize,
    offline_active_track: Option<String>,
    offline_status_text: String,
    resume_candidate: Option<(String, f64)>,
    pending_seek_secs: Option<f64>,
    last_tray_toggle: Instant,
    last_tray_hide: Option<Instant>,
    // ---- Material You wave progress bars (playback seek bars only; see aira_ui::wave) ----
    wave_clock: WaveClock,
    wave_metrics: Rc<RefCell<HashMap<String, BarMetrics>>>,
    wave_last_metrics: HashMap<String, BarMetrics>,
    /// Last path pushed to each bar ("np", "mini", "zen", "fs", "island") to skip redundant
    /// Slint property writes (and path tessellation) when nothing changed.
    wave_paths: HashMap<String, String>,
    /// True while the single shared 60 Hz `wave-tick` timer is enabled.
    wave_animating: bool,
    wave_last_frac: f32,
    wave_last_pos_sec: u64,
    wave_ui: Option<slint::Weak<AppWindow>>,
    wave_scrub_seek_at: Option<Instant>,
    wave_island_sec: u64,
}

const WAVE_SCRUB_SEEK_INTERVAL_MS: u64 = 140;

/// Which wave seek bars are actually rendered right now. The host uses this to avoid building
/// and pushing path strings for hidden panels (only the mini bar is visible on Home while
/// playing; the maximized/Zen/fullscreen panels exist in the tree but are hidden).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WaveSurfaces {
    mini: bool,
    np: bool,
    zen: bool,
    fs: bool,
    island: bool,
}

impl WaveSurfaces {
    fn any_main(self) -> bool {
        self.mini || self.np || self.zen || self.fs
    }

    fn any(self) -> bool {
        self.any_main() || self.island
    }
}

#[allow(clippy::too_many_arguments)]
fn wave_surfaces_for(
    main_visible: bool,
    has_track: bool,
    app_fullscreen: bool,
    now_visible: bool,
    now_maximized: bool,
    show_fullscreen_lyrics: bool,
    zen_controls_visible: bool,
    island_open: bool,
    island_expanded: bool,
) -> WaveSurfaces {
    // Fullscreen lyrics is an opaque overlay above the whole shell (including the mini bar and
    // maximized panel), so only its own wave bar needs updates while it is shown.
    let lyrics_overlay = show_fullscreen_lyrics;
    WaveSurfaces {
        mini: main_visible && has_track && !app_fullscreen && !lyrics_overlay,
        np: main_visible && now_visible && now_maximized && !app_fullscreen && !lyrics_overlay,
        zen: main_visible && app_fullscreen && !show_fullscreen_lyrics && zen_controls_visible,
        fs: main_visible && show_fullscreen_lyrics,
        island: island_open && island_expanded,
    }
}


/// Dynamic Island rest and expanded logical window sizes. Widths and top-aligned content
/// (264x36 compact / 424x178 expanded) match Kotlin IslandCompactSize / IslandExpandedSize;
/// heights add the reserved 24 px downward-wave margin (max 20 px bend + accent glow):
/// compact 36 + 24 = 60, expanded 178 + 24 = 202. The window stays flush with the top edge.
const ISLAND_COMPACT_WIDTH: f32 = 264.0;
const ISLAND_COMPACT_HEIGHT: f32 = 60.0;
const ISLAND_EXPANDED_WIDTH: f32 = 424.0;
const ISLAND_EXPANDED_HEIGHT: f32 = 202.0;
/// Kotlin IslandAnimationMs = 320; MiniPlayerWindow shrinks the OS window after animation + 80 ms.
const ISLAND_ANIMATION_MS: u64 = 320;
const ISLAND_SHRINK_GRACE_MS: u64 = 80;
const ISLAND_SHRINK_DELAY_MS: u64 = ISLAND_ANIMATION_MS + ISLAND_SHRINK_GRACE_MS;

/// Cache key for the island visualizer path props so repeated `sync_island` calls (100 ms
/// tick) and idle frames do not recompute/re-tessellate identical geometry. `VisualFrame` is
/// a plain value type and `island_visualizer` is pruned to exact zero when idle.
#[derive(Clone, PartialEq)]
struct IslandWaveCacheKey {
    style: VisualizerStyle,
    playing: bool,
    has_track: bool,
    frame: VisualFrame,
}

impl IslandWaveCacheKey {
    fn new(style: VisualizerStyle, playing: bool, has_track: bool, frame: &VisualFrame) -> Self {
        Self {
            style,
            playing,
            has_track,
            frame: *frame,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IslandPlacement {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

fn island_logical_size(expanded: bool) -> (f32, f32) {
    if expanded {
        (ISLAND_EXPANDED_WIDTH, ISLAND_EXPANDED_HEIGHT)
    } else {
        (ISLAND_COMPACT_WIDTH, ISLAND_COMPACT_HEIGHT)
    }
}

/// Kotlin `playing = controller.isPlaying && hasTrack`: the vinyl only spins for a real track.
fn island_playing(is_playing: bool, has_track: bool) -> bool {
    is_playing && has_track
}

/// Single gate for the 30 fps island visualizer timer + Aira process-loopback capture.
/// Runs whenever either the host open flag or the island window's own `shown` property says
/// the island is visible (self-healing if one side lags), a real track is playing and the
/// selected style is reactive (all five styles are). Compact and expanded/pinned layouts both
/// animate; hidden islands, paused playback, no track and reactive=false stop capture+timer.
fn island_wave_should_run(
    island_open: bool,
    island_shown: bool,
    is_playing: bool,
    has_track: bool,
    style: VisualizerStyle,
) -> bool {
    (island_open || island_shown) && island_playing(is_playing, has_track) && style.is_reactive()
}

/// Top-center placement for the island window, flush with the top screen edge (y = 0).
fn island_placement(expanded: bool, scale_factor: f32, screen_width: i32) -> IslandPlacement {
    let (lw, lh) = island_logical_size(expanded);
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let pw = (lw * scale).round() as i32;
    let ph = (lh * scale).round() as i32;
    let screen_w = screen_width.max(pw);
    IslandPlacement {
        x: (screen_w - pw) / 2,
        y: 0,
        width: pw,
        height: ph,
    }
}

fn reposition_island(island: &IslandWindow, expanded: bool) {
    let (lw, lh) = island_logical_size(expanded);
    island.set_window_expanded(expanded);
    island.window().set_size(slint::LogicalSize::new(lw, lh));
    let placement = island_placement(
        expanded,
        island.window().scale_factor(),
        platform_win::primary_monitor_width(),
    );
    island.window().set_position(slint::WindowPosition::Physical(
        slint::PhysicalPosition::new(placement.x, placement.y),
    ));
    platform_win::configure_island_window(
        "Aira - Mini Player",
        placement.x,
        placement.y,
        placement.width,
        placement.height,
    );
}

fn setup_island(
    ui: &AppWindow,
    state: &Rc<RefCell<AppState>>,
    motion: &aira_ui::motion_host::MotionHost,
) {
    let island = match IslandWindow::new() {
        Ok(i) => i,
        Err(e) => {
            eprintln!("[island] failed to create window: {e}");
            return;
        }
    };
    motion.attach_island(&island);
    let hover = state
        .borrow()
        .store
        .get_setting("island_expand_on_hover")
        .map(|v| v != "false")
        .unwrap_or(state.borrow().settings.desktop.mini_player.island_expand_on_hover);
    state
        .borrow_mut()
        .settings
        .desktop
        .mini_player
        .island_expand_on_hover = hover;
    ui.set_island_expand_on_hover(hover);
    island.set_hover_mode(hover);
    {
        let st = state.clone();
        island.on_expand_changed(move |expanded| {
            let mut s = st.borrow_mut();
            s.island_expanded = expanded;
            s.island_morph_until = Some(Instant::now() + Duration::from_millis(400));
            s.island_wave_cache = None;
            if expanded {
                // Old MiniPlayerWindow grows the OS window immediately when opening, then shrinks
                // only after IslandAnimationMs + 80ms; keep the expanded window alive while the
                // Slint capsule animates shut and shrink in tick_integrations.
                s.island_shrink_at = None;
                if let Some(isl) = s.island.clone() {
                    reposition_island(&isl, true);
                }
            } else {
                s.island_shrink_at =
                    Some(Instant::now() + Duration::from_millis(ISLAND_SHRINK_DELAY_MS));
            }
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        island.on_toggle_play(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().toggle_playback(&ui);
            }
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        island.on_prev_track(move || {
            if let Some(ui) = w.upgrade() {
                let _ = st.borrow_mut().step_track(&ui, -1);
            }
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        island.on_next_track(move || {
            if let Some(ui) = w.upgrade() {
                let _ = st.borrow_mut().step_track(&ui, 1);
            }
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        island.on_toggle_like(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().toggle_like_current(&ui);
            }
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        island.on_toggle_dislike(move || {
            if let Some(ui) = w.upgrade() {
                st.borrow_mut().toggle_dislike_current(&ui);
            }
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        island.on_seek(move |value| {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let v = value.clamp(0.0, 1.0);
            if (v - s.position_frac).abs() < 0.003 {
                return;
            }
            let dur = s.duration;
            if dur > 0.5 {
                s.seek_absolute_seconds(&ui, (v as f64) * dur);
            }
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        island.on_set_volume(move |value| {
            let Some(ui) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let v = value.clamp(0.0, 1.0);
            if (v - s.volume).abs() < 0.002 {
                return;
            }
            s.volume = v;
            if v > 0.001 {
                s.saved_volume = v;
            }
            if s.muted {
                s.muted = false;
            }
            ui.set_volume(v);
            s.apply_playback_processing();
            let _ = s.store.set_setting("volume", &format!("{v:.4}"));
            s.settings.playback.player_volume = v;
            let _ = s.settings.save(&s.store);
        });
    }
    // Dynamic Island wave seek bar shares the main window's clock + 60 Hz ticker.
    {
        let metrics = state.borrow().wave_metrics.clone();
        island.on_wave_metrics(move |id, width, height| {
            metrics
                .borrow_mut()
                .insert(id.as_str().to_string(), BarMetrics::new(width, height));
        });
    }
    {
        let st = state.clone();
        island.on_seek_start(move || {
            let main_ui = st.borrow().wave_ui.as_ref().and_then(|w| w.upgrade());
            if let Some(main_ui) = main_ui {
                st.borrow_mut().wave_begin_scrub(&main_ui);
            }
        });
    }
    {
        let st = state.clone();
        island.on_seek_preview(move |value| {
            let main_ui = st.borrow().wave_ui.as_ref().and_then(|w| w.upgrade());
            if let Some(main_ui) = main_ui {
                st.borrow_mut().wave_preview_scrub(&main_ui, value);
            }
        });
    }
    {
        let st = state.clone();
        island.on_seek_end(move |value| {
            let main_ui = st.borrow().wave_ui.as_ref().and_then(|w| w.upgrade());
            if let Some(main_ui) = main_ui {
                st.borrow_mut().wave_end_scrub(&main_ui, value);
            }
        });
    }
    state.borrow_mut().island = Some(Rc::new(island));
    state.borrow_mut().sync_island();
}

/// Create the custom Slint tray popup window once at startup. It is hidden until the tray icon's
/// right-click callback asks for it; clicking a row routes through the same `handle_tray_action`
/// path the native menu used, and also works for the tray's left-click restore.
fn setup_tray_popup(ui: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let popup = match TrayPopupWindow::new() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[tray] failed to create popup window: {e}");
            return;
        }
    };
    {
        let st = state.clone();
        let w = ui.as_weak();
        popup.on_chosen(move |choice| {
            let Some(ui) = w.upgrade() else { return };
            let action = match choice.as_str() {
                "open" => platform_win::TrayMenuAction::OpenApp,
                "play-pause" => platform_win::TrayMenuAction::PlayPause,
                "previous" => platform_win::TrayMenuAction::Previous,
                "next" => platform_win::TrayMenuAction::Next,
                "like" => platform_win::TrayMenuAction::Like,
                "shuffle" => platform_win::TrayMenuAction::Shuffle,
                "repeat" => platform_win::TrayMenuAction::Repeat,
                "mini-player" => platform_win::TrayMenuAction::ToggleMiniPlayer,
                "quit" => platform_win::TrayMenuAction::Quit,
                _ => return,
            };
            {
                let mut s = st.borrow_mut();
                s.hide_tray_popup();
            }
            st.borrow_mut().handle_tray_action(&ui, action);
        });
    }
    state.borrow_mut().tray_popup = Some(Rc::new(popup));
}

/// Main window position/size in Slint's physical units (`Window::size()` / `position()`).
fn current_window_state(ui: &AppWindow) -> platform_win::WindowState {
    let size = ui.window().size();
    let pos = ui.window().position();
    platform_win::WindowState {
        x: pos.x,
        y: pos.y,
        width: size.width,
        height: size.height,
        maximized: ui.window().is_maximized(),
    }
}

/// Raw Win32 HWND of Aira's main Slint window (None on non-Windows or before `show()`).
fn main_window_hwnd(ui: &AppWindow) -> Option<isize> {
    #[cfg(target_os = "windows")]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(handle) = ui.window().window_handle().window_handle() {
            if let RawWindowHandle::Win32(win32) = handle.as_raw() {
                return Some(win32.hwnd.get() as isize);
            }
        }
    }
    let _ = ui;
    None
}

#[cfg(target_os = "windows")]
fn focus_main_window(ui: &AppWindow) {
    if let Some(hwnd) = main_window_hwnd(ui) {
        platform_win::restore_and_focus_window(hwnd);
    }
}

#[cfg(not(target_os = "windows"))]
fn focus_main_window(_ui: &AppWindow) {}

#[cfg(target_os = "windows")]
fn set_main_window_native_visible(ui: &AppWindow, visible: bool) {
    if let Some(hwnd) = main_window_hwnd(ui) {
        platform_win::set_native_window_visible(hwnd, visible);
    }
}

#[cfg(not(target_os = "windows"))]
fn set_main_window_native_visible(_ui: &AppWindow, _visible: bool) {}

#[cfg(target_os = "windows")]
fn main_window_native_visible(ui: &AppWindow) -> bool {
    if let Some(hwnd) = main_window_hwnd(ui) {
        return platform_win::is_native_window_visible(hwnd);
    }
    ui.window().is_visible()
}

#[cfg(not(target_os = "windows"))]
fn main_window_native_visible(ui: &AppWindow) -> bool {
    ui.window().is_visible()
}

/// True while the main window currently owns the OS foreground (non-Windows always true).
fn main_window_is_foreground(ui: &AppWindow) -> bool {
    main_window_hwnd(ui)
        .map(platform_win::is_foreground_window)
        .unwrap_or(true)
}

/// Gate for animated custom backgrounds: animate only while the window is visible, not
/// minimised and focused, so a full-window GIF repaint never burns CPU in the background.
fn background_animation_should_run(
    animated: bool,
    visible: bool,
    minimized: bool,
    foreground: bool,
) -> bool {
    animated && visible && !minimized && foreground
}

impl AppState {
    /// Main window is a normal top-level window, never topmost (Island/tray popup are separate).
    fn ensure_main_window_normal(&self, ui: &AppWindow) {
        if let Some(hwnd) = main_window_hwnd(ui) {
            platform_win::ensure_window_not_topmost(hwnd);
        }
    }

    /// Pull newly decoded libmpv frames into the Slint `video-frame` image (Kotlin
    /// `VlcVideoFrameSurface` parity: video is drawn by the UI canvas itself, so compact/
    /// maximized 16:9 slots clip and round it, Zen overlays controls on top, and no native
    /// child HWND can cover Slint content). Also publishes the synced lyric caption. Called
    /// from the 16 ms video timer while video playback is active.
    fn sync_video_surface(&mut self, ui: &AppWindow) {
        let active = self.player_video_mode
            && self.player_video_embedded
            && self.player.is_some()
            && self.current_track.is_some();
        if let Some(timer) = &self.video_timer {
            if active {
                if !timer.running() {
                    timer.restart();
                }
            } else if timer.running() {
                timer.stop();
            }
        }
        // Kotlin keeps the video slot active for the whole video-track playback (black until the
        // first frame, last frame while paused/buffering). `player_video_mode` is cleared on stop/
        // error/track change, so no per-tick mpv property polling is needed here.
        let mode = active;
        if ui.get_video_mode() != mode {
            ui.set_video_mode(mode);
        }
        if !active {
            if self.video_frame_live {
                self.video_frame_live = false;
                ui.set_video_frame(Image::default());
            }
            if !self.video_subtitle_line.is_empty() {
                self.video_subtitle_line.clear();
                ui.set_video_caption("".into());
            }
            return;
        }
        if let Some(player) = self.player.as_mut() {
            if let Some(frame) = player.next_video_frame() {
                ui.set_video_frame(video_surface::frame_to_image(&frame));
                self.video_frame_live = true;
                player.recycle_video_frame(frame);
            }
        }
        // Synced lyrics double as video captions, like Kotlin's MediaPlayerViewWithSubtitle.
        let line = if self.lyrics_synced && self.lyrics_active >= 0 {
            self.lyrics_lines
                .get(self.lyrics_active as usize)
                .map(|l| l.text.clone())
                .unwrap_or_default()
        } else {
            String::new()
        };
        if line != self.video_subtitle_line {
            self.video_subtitle_line = line.clone();
            ui.set_video_caption(line.into());
        }
    }

    fn tr(&self, key: &str) -> String {
        localization::host_text(&self.settings.content.language, key)
    }

    fn trf(&self, key: &str, args: &[&str]) -> String {
        localization::host_format(&self.settings.content.language, key, args)
    }

    /// Binding key for the detail page currently shown: `album:<id>`, `playlist:<id>` or
    /// `local:<id>`; artists/genres have no theme binding.
    fn detail_binding_key(&self) -> Option<String> {
        if let Some(id) = self.detail_local_id {
            return Some(format!("local:{id}"));
        }
        let (kind, id) = self.detail_request.as_ref()?;
        match kind {
            CardKind::Album => Some(format!("album:{id}")),
            CardKind::Playlist => Some(format!("playlist:{id}")),
            _ => None,
        }
    }

    /// Push the bound theme preset name (or empty = unbound) for the detail page badge/button.
    fn sync_detail_theme_badge(&self, ui: &AppWindow) {
        let name = self
            .detail_binding_key()
            .and_then(|key| self.settings.appearance.theme_binding_name(&key))
            .unwrap_or_default();
        if ui.get_detail_theme_name() != name.as_str() {
            ui.set_detail_theme_name(name.into());
        }
    }

    /// Restore the user's own theme captured before a bound album/playlist preset was applied.
    /// Safe to call when no binding theme is active (no-op, no UI churn).
    fn restore_default_theme(&mut self, ui: &AppWindow) {
        let had_state = self.theme_binding_active_source.is_some()
            || self.theme_binding_manual
            || self.settings.appearance.theme_binding_default.is_some();
        self.theme_binding_active_source = None;
        self.theme_binding_manual = false;
        let restored = self.settings.restore_theme_binding_default_if_any();
        if !restored && !had_state {
            return;
        }
        let _ = self.settings.save(&self.store);
        if restored {
            apply_theme_to_ui(ui, &self.settings);
            self.reload_background(ui);
            sync_settings_to_ui(ui, &self.settings);
            self.sync_island();
        }
    }

    /// Enter a playback source. When it is an album/playlist with a valid bound preset, snapshot
    /// the user's theme (first time) and apply the preset through the same full path as Theme
    /// Studio selection. Unbound, auto/radio/mix and unknown sources restore the default theme.
    fn enter_playback_theme_source(&mut self, ui: &AppWindow, source_key: Option<&str>) {
        let Some(key) = source_key else {
            self.restore_default_theme(ui);
            return;
        };
        let bound_preset = self
            .settings
            .appearance
            .theme_bindings
            .get(key)
            .cloned()
            .filter(|id| self.settings.appearance.is_known_theme_preset(id));
        let Some(preset_id) = bound_preset else {
            self.restore_default_theme(ui);
            return;
        };
        let preset_name = self
            .settings
            .appearance
            .theme_preset_display_name(&preset_id)
            .unwrap_or_default();
        if self.settings.appearance.theme_binding_default.is_none() {
            let snapshot = self.settings.capture_theme_default();
            self.settings.appearance.theme_binding_default = Some(snapshot);
        }
        if !apply_theme_preset_by_id(&mut self.settings, &preset_id) {
            self.restore_default_theme(ui);
            return;
        }
        self.theme_binding_active_source = Some(key.to_string());
        self.theme_binding_manual = false;
        let _ = self.settings.save(&self.store);
        apply_theme_to_ui(ui, &self.settings);
        self.reload_background(ui);
        sync_settings_to_ui(ui, &self.settings);
        self.sync_island();
        let source_label = if key.starts_with("album:") { "album" } else { "playlist" };
        ui.set_status_text(
            format!("Theme \"{preset_name}\" applied for this {source_label}.").into(),
        );
    }

    /// Called after any manual theme pick/tune/reset while a bound source is playing: keep the
    /// manual theme displayed, remember it as the new default snapshot, keep the binding, and
    /// tell the user why the bound theme is temporarily not shown.
    fn note_manual_theme_change(&mut self, ui: &AppWindow) {
        let Some(source_key) = self.theme_binding_active_source.clone() else {
            return;
        };
        if self.theme_binding_manual || self.settings.appearance.theme_binding_default.is_none() {
            return;
        }
        self.theme_binding_manual = true;
        let snapshot = self.settings.capture_theme_default();
        self.settings.appearance.theme_binding_default = Some(snapshot);
        let _ = self.settings.save(&self.store);
        let source_label = if source_key.starts_with("album:") { "album" } else { "playlist" };
        let bound_name = self
            .settings
            .appearance
            .theme_binding_name(&source_key)
            .unwrap_or_else(|| "Bound".to_string());
        ui.set_status_text(
            format!(
                "\"{bound_name}\" theme is bound to this {source_label}, but your manual theme is shown for now. It applies again next time playback starts from this {source_label}."
            )
            .into(),
        );
    }

    /// Only presets belong in the searchable list. Removal is a separate action.
    fn theme_bind_picker_options(&self) -> Vec<DialogOption> {
        let mut options: Vec<DialogOption> = Vec::new();
        for preset in WAVORA_THEME_PRESETS {
            options.push(DialogOption {
                label: preset.label.to_string().into(),
                value: format!("builtin:{}", preset.id).into(),
            });
        }
        for preset in &self.settings.appearance.theme_presets {
            options.push(DialogOption {
                label: preset.name.clone().into(),
                value: format!("custom:{}", preset.id).into(),
            });
        }
        options
    }

    /// Open the Theme Studio preset picker for the current album/playlist detail page.
    fn open_theme_bind_picker(&mut self, ui: &AppWindow) {
        let Some(key) = self.detail_binding_key() else {
            return;
        };
        let options = self.theme_bind_picker_options();
        let current = self
            .settings
            .appearance
            .theme_bindings
            .get(&key)
            .filter(|id| self.settings.appearance.is_known_theme_preset(id))
            .cloned()
            .unwrap_or_default();
        let is_album = key.starts_with("album:");
        ui.set_dlg_kind("select".into());
        ui.set_dlg_section("bind-theme".into());
        ui.set_dlg_title(self.tr(if is_album { "album_theme" } else { "playlist_theme" }).into());
        ui.set_dlg_message(self.tr("playback_theme_hint").into());
        ui.set_dlg_options(ModelRc::new(VecModel::from(options)));
        ui.set_dlg_selected(current.into());
        ui.set_dlg_input("".into());
        ui.set_dlg_confirm_label(self.tr("apply").into());
        ui.set_dlg_dismiss_label(self.tr("cancel").into());
        ui.set_dlg_visible(true);
    }

    /// Bind/unbind the current detail album/playlist to an existing preset id (empty = unbind).
    fn apply_detail_theme_binding(&mut self, ui: &AppWindow, preset_id: &str) {
        let Some(key) = self.detail_binding_key() else {
            return;
        };
        let preset_id = preset_id.trim();
        if preset_id.is_empty() {
            self.settings.appearance.theme_bindings.remove(&key);
        } else if self.settings.appearance.is_known_theme_preset(preset_id) {
            self.settings
                .appearance
                .theme_bindings
                .insert(key.clone(), preset_id.to_string());
        } else {
            return;
        }
        let _ = self.settings.save(&self.store);
        self.sync_detail_theme_badge(ui);
        if self.theme_binding_active_source.as_deref() == Some(key.as_str()) {
            if self.theme_binding_manual {
                // Manual selection stays displayed; a removed binding just drops the override
                // marker (the manual theme is already the default snapshot).
                if preset_id.is_empty() {
                    self.restore_default_theme(ui);
                }
            } else {
                self.enter_playback_theme_source(ui, Some(key.as_str()));
            }
        }
    }

    /// Push the playback loading state to every play/pause surface (main window, Dynamic
    /// Island and tray popup) so they all show the in-place spinner while a track resolves or
    /// buffers.
    fn sync_playback_loading(&mut self, ui: &AppWindow, loading: bool) {
        if self.last_playback_loading != loading {
            self.last_playback_loading = loading;
            ui.set_playback_loading(loading);
        }
        if let Some(island) = self.island.as_ref() {
            if island.get_loading() != loading {
                island.set_loading(loading);
            }
        }
        if let Some(popup) = self.tray_popup.as_ref() {
            if popup.get_loading() != loading {
                popup.set_loading(loading);
            }
        }
    }

    fn sync_island(&mut self) {
        if !self.island_open || self.island_suppressed {
            return;
        }
        let Some(island) = self.island.clone() else {
            return;
        };
        let theme = theme_from_settings(&self.settings);
        let mini = &self.settings.desktop.mini_player;
        let bg = if mini.theme_enabled {
            aira_core::theme::parse_hex(&mini.background_color).unwrap_or(theme.colors.surface)
        } else {
            theme.colors.surface
        };
        let accent = if mini.theme_enabled {
            aira_core::theme::parse_hex(&mini.accent_color).unwrap_or(theme.colors.primary)
        } else {
            theme.colors.primary
        };
        let lum = (0.2126 * bg.r as f32 + 0.7152 * bg.g as f32 + 0.0722 * bg.b as f32) / 255.0;
        let text = if lum > 0.5 {
            Rgba::new(0, 0, 0)
        } else {
            Rgba::new(255, 255, 255)
        };
        let secondary = text.with_alpha(158);
        island.set_bg_color(slint_color(bg));
        island.set_accent_color(slint_color(accent));
        island.set_text_color(slint_color(text));
        island.set_secondary_color(slint_color(secondary));
        let has_track = self.current_track.is_some();
        island.set_has_track(has_track);
        if let Some(track) = &self.current_track {
            island.set_track_title(track.title.clone().into());
            island.set_track_subtitle(track.artists.clone().into());
            let rating = self.store.rating_of(&track.id);
            island.set_liked(rating == LikeStatus::Like);
            island.set_disliked(rating == LikeStatus::Dislike);
        } else {
            island.set_track_title("Aira".into());
            island.set_track_subtitle("".into());
            island.set_liked(false);
            island.set_disliked(false);
        }
        island.set_is_playing(island_playing(self.last_is_playing, has_track));
        let hover_mode = self.settings.desktop.mini_player.island_expand_on_hover;
        island.set_hover_mode(hover_mode);
        island.set_loading(self.last_playback_loading);
        island.set_position(self.position_frac);
        island.set_position_text(format_duration_short(self.current_time.max(0.0) as u32).into());
        island.set_duration_text(format_duration_short(self.duration.max(0.0) as u32).into());
        island.set_volume(self.volume);
        let cover_key = self.now_cover_key.clone();
        let cover = cover_key
            .as_ref()
            .and_then(|k| self.image_cache.get(k))
            .cloned()
            .unwrap_or_default();
        island.set_cover(cover);
        self.push_island_wave(
            &island,
            island_playing(self.last_is_playing, has_track),
            has_track,
        );
    }

    /// Selected island visualizer style from persisted settings (legacy Bars/Pulse/Off
    /// settings migrate to Wave, the previous default Stereo migrates to the new primary Liquid
    /// equalizer, unknown/empty values fall back to Liquid).
    fn island_visualizer_style(&self) -> VisualizerStyle {
        VisualizerStyle::from_code(&self.settings.desktop.mini_player.island_visualizer_style)
    }

    /// Persisted master + per-frequency sensitivity for the real-audio analyzer.
    fn island_visualizer_sensitivity(&self) -> VisualizerSensitivity {
        let mini = &self.settings.desktop.mini_player;
        VisualizerSensitivity::new(
            mini.island_visualizer_sensitivity,
            mini.island_visualizer_band_sensitivity,
        )
    }

    /// Push the selected visualizer's geometry to the island: every style (Liquid, Stereo,
    /// Mountain, Mirror, Wave, Breathe) deforms only the lower silhouette edge (with the accent contour
    /// following the same points). Paused, silent or trackless frames go exact flat.
    fn push_island_wave(&mut self, island: &IslandWindow, playing: bool, has_track: bool) {
        let style = self.island_visualizer_style();
        let active = if playing {
            self.island_visualizer
        } else {
            VisualFrame::default()
        };
        let wave_key = IslandWaveCacheKey::new(style, playing, has_track, &active);
        if self.island_wave_cache.as_ref() == Some(&wave_key) {
            return;
        }
        self.island_wave_cache = Some(wave_key);
        let props = visualizer::island_visual_props(
            style,
            (ISLAND_COMPACT_WIDTH, ISLAND_COMPACT_HEIGHT),
            (ISLAND_EXPANDED_WIDTH, ISLAND_EXPANDED_HEIGHT),
            &active,
            playing,
        );
        island.set_silhouette_path_compact(props.silhouette_compact.into());
        island.set_silhouette_path_expanded(props.silhouette_expanded.into());
        island.set_edge_path_compact(props.edge_compact.into());
        island.set_edge_path_expanded(props.edge_expanded.into());
    }

    fn ensure_island_capture(&mut self) {
        // The worker retries activation failures internally while it is alive; replace a
        // handle whose worker died (panic/spawn failure) so capture self-heals under the host.
        if self
            .island_audio_capture
            .as_ref()
            .is_some_and(|capture| capture.is_alive())
        {
            return;
        }
        if self.island_audio_capture.is_some() {
            self.island_audio_capture = None;
        }
        self.island_audio_capture = Some(audio_visualizer::AudioCapture::start_with_sensitivity(
            self.island_visualizer_sensitivity(),
        ));
    }

    /// Apply current persisted sensitivity to a live capture worker and invalidate the path
    /// cache so the next tick renders with the new response.
    fn apply_island_sensitivity(&mut self) {
        let sensitivity = self.island_visualizer_sensitivity();
        if let Some(capture) = &self.island_audio_capture {
            capture.set_sensitivity(sensitivity);
        }
        self.island_wave_cache = None;
    }

    fn stop_island_capture(&mut self) {
        // Dropping joins the worker (~25 ms worst case) and zeroes its shared frame.
        self.island_audio_capture = None;
        self.island_visualizer = VisualFrame::default();
        self.island_visualizer_last_tick = None;
    }

    /// ~30 fps visualizer tick: read the latest real-audio analysis frame, blend attack/release
    /// (fast rise, smooth drop to idle when capture is unavailable/silent) and update paths.
    fn tick_island_wave(&mut self) {
        let Some(island) = self.island.clone() else {
            return;
        };
        let has_track = self.current_track.is_some();
        let style = self.island_visualizer_style();
        if !island_wave_should_run(
            self.island_open && !self.island_suppressed,
            island.get_shown(),
            self.last_is_playing,
            has_track,
            style,
        ) {
            return;
        }
        self.ensure_island_capture();
        let sensitivity = self.island_visualizer_sensitivity();
        if let Some(capture) = &self.island_audio_capture {
            capture.set_sensitivity(sensitivity);
        }
        let raw = self
            .island_audio_capture
            .as_ref()
            .map(|capture| capture.latest())
            .unwrap_or_default();
        let now = Instant::now();
        let dt = self
            .island_visualizer_last_tick
            .map(|last| now.saturating_duration_since(last).as_secs_f32())
            .unwrap_or(0.033)
            .clamp(0.0, 0.2);
        self.island_visualizer_last_tick = Some(now);
        self.island_visualizer.blend(&raw, dt);
        if std::env::var_os("AIRA_ISLAND_DEBUG").is_some() {
            let due = self
                .island_visualizer_debug_at
                .map_or(true, |at| now.duration_since(at) >= Duration::from_secs(1));
            if due {
                self.island_visualizer_debug_at = Some(now);
                let (status, published, last_error) = match &self.island_audio_capture {
                    Some(capture) => (
                        capture.status(),
                        capture.published_frames(),
                        capture.last_error(),
                    ),
                    None => (audio_visualizer::CaptureStatus::Unavailable, 0, None),
                };
                let wave_peak = self
                    .island_visualizer
                    .wave
                    .iter()
                    .chain(self.island_visualizer.wave_left.iter())
                    .chain(self.island_visualizer.wave_right.iter())
                    .fold(0.0f32, |m, v| m.max(v.abs()));
                eprintln!(
                    "[island-visualizer] host style={} open={} shown={} playing={} capture={:?} frames={} err={:?} raw_level={:.3} level={:.3} bass={:.3} breath={:.3} wave_peak={:.3}",
                    style.code(),
                    self.island_open && !self.island_suppressed,
                    island.get_shown(),
                    island_playing(self.last_is_playing, has_track),
                    status,
                    published,
                    last_error,
                    raw.level,
                    self.island_visualizer.level,
                    self.island_visualizer.bass,
                    self.island_visualizer.breath,
                    wave_peak
                );
            }
        }
        self.push_island_wave(&island, true, has_track);
    }

    // ---- Material You wave progress bars (all playback seek bars share one clock + ticker) ----

    /// Main-window bars are only pushed when the specific Slint element that renders them is
    /// actually visible: pushing hidden panel paths every tick forced Slint to re-tessellate
    /// paths and update bindings for the compact/maximized/Zen/fullscreen panels on every frame.
    fn wave_surfaces_visible(&self, ui: &AppWindow) -> WaveSurfaces {
        let main_visible = main_window_native_visible(ui) && !ui.window().is_minimized();
        wave_surfaces_for(
            main_visible,
            self.current_track.is_some(),
            ui.get_app_fullscreen(),
            ui.get_now_visible(),
            ui.get_now_maximized(),
            ui.get_show_fullscreen_lyrics(),
            ui.get_zen_controls_visible(),
            self.island_open && !self.island_suppressed,
            self.island_expanded,
        )
    }

    /// Gate the single shared 60 Hz Slint timer (`wave-ticker` -> `wave-tick`). When starting
    /// from idle, reset the tick anchor so the phase/fade never jump across the sleep gap.
    fn set_wave_animating(&mut self, ui: &AppWindow, animating: bool, now: Instant) {
        if animating == self.wave_animating {
            return;
        }
        self.wave_animating = animating;
        if animating {
            self.wave_clock.resume(now);
        }
        ui.set_wave_animating(animating);
    }

    /// Render + store the played-wave path for `id` if it changed since the last push.
    fn wave_path_changed(
        clock: &WaveClock,
        wave_paths: &mut HashMap<String, String>,
        id: &str,
        metrics: &HashMap<String, BarMetrics>,
        now: Instant,
    ) -> Option<String> {
        let m = *metrics.get(id)?;
        let path = clock.render_path(m, now);
        if wave_paths.get(id) == Some(&path) {
            return None;
        }
        wave_paths.insert(id.to_string(), path.clone());
        Some(path)
    }

    /// Compute the current wave frame and push only changed props to the visible bars, plus
    /// the interpolated position/time so thumbs and played lengths move at 60 Hz.
    fn push_wave_paths(&mut self, ui: &AppWindow, now: Instant, surf: WaveSurfaces) {
        let display = self.wave_clock.display(now);
        let metrics_dirty;
        {
            let metrics = self.wave_metrics.borrow();
            let clock = &self.wave_clock;
            let paths = &mut self.wave_paths;
            if surf.mini {
                if let Some(p) =
                    Self::wave_path_changed(clock, paths, "mini", &metrics, now)
                {
                    ui.set_wave_path_mini(p.into());
                }
            }
            if surf.np {
                if let Some(p) = Self::wave_path_changed(clock, paths, "np", &metrics, now) {
                    ui.set_wave_path_np(p.into());
                }
            }
            if surf.zen {
                if let Some(p) = Self::wave_path_changed(clock, paths, "zen", &metrics, now) {
                    ui.set_wave_path_zen(p.into());
                }
            }
            if surf.fs {
                if let Some(p) = Self::wave_path_changed(clock, paths, "fs", &metrics, now) {
                    ui.set_wave_path_fs(p.into());
                }
            }
            if surf.island {
                if let Some(p) =
                    Self::wave_path_changed(clock, paths, "island", &metrics, now)
                {
                    if let Some(island) = &self.island {
                        island.set_wave_path(p.into());
                    }
                }
            }
            metrics_dirty = *metrics != self.wave_last_metrics;
        }
        if metrics_dirty {
            self.wave_last_metrics = self.wave_metrics.borrow().clone();
        }
        if (surf.any_main() || surf.island) && display.duration_secs > 0.5 {
            let frac_changed = (display.fraction - self.position_frac).abs() >= 0.0003;
            if frac_changed {
                self.position_frac = display.fraction;
                if surf.any_main() {
                    ui.set_position(display.fraction);
                }
            }
            if surf.any_main() {
                let sec = display.time_secs.max(0.0) as u64;
                if sec != self.wave_last_pos_sec {
                    self.wave_last_pos_sec = sec;
                    let pos_text = format_duration(sec as u32);
                    if pos_text != self.last_position_text {
                        self.last_position_text = pos_text.clone();
                        ui.set_position_text(pos_text.into());
                    }
                }
            }
            if surf.island {
                if let Some(island) = &self.island {
                    island.set_position(self.position_frac);
                    let sec = display.time_secs.max(0.0) as u64;
                    if sec != self.wave_island_sec {
                        self.wave_island_sec = sec;
                        island.set_position_text(format_duration_short(sec as u32).into());
                    }
                }
            }
        }
        self.wave_last_frac = display.fraction;
    }

    /// One shared 60 Hz tick (driven by the AppWindow `wave-ticker` timer): advance phase +
    /// amplitude fade, push changed paths/positions. Returns whether the ticker must stay on.
    fn tick_wave(&mut self, ui: &AppWindow) -> bool {
        let now = Instant::now();
        let surf = self.wave_surfaces_visible(ui);
        if !surf.any() {
            return false;
        }
        self.wave_clock.tick(now);
        self.push_wave_paths(ui, now, surf);
        self.wave_clock.needs_tick(true)
    }

    /// Called on the 100 ms player/integration poll: wake the shared ticker when the clock has
    /// work (playing, fading, scrubbing) and put it to sleep once paused/flat, or push a static
    /// frame when only the position/resize changed while idle.
    fn update_wave(&mut self, ui: &AppWindow) {
        let now = Instant::now();
        let surf = self.wave_surfaces_visible(ui);
        let visible = surf.any();
        let need = self.wave_clock.needs_tick(visible);
        if visible && !need {
            let metrics_dirty = *self.wave_metrics.borrow() != self.wave_last_metrics;
            let frac = self.wave_clock.displayed_fraction(now);
            if metrics_dirty || (frac - self.wave_last_frac).abs() > 0.0003 {
                self.wave_clock.tick(now);
                self.push_wave_paths(ui, now, surf);
            }
        }
        self.set_wave_animating(ui, need, now);
    }

    /// Pointer pressed on a wave bar: freeze phase, anchor the clock at the displayed
    /// position and make sure the shared ticker is running for the amplitude reduction.
    fn wave_begin_scrub(&mut self, ui: &AppWindow) {
        let now = Instant::now();
        if !self.wave_clock.scrubbing() {
            self.wave_clock.begin_scrub(now);
            self.wave_scrub_seek_at = None;
            self.seek_hold_until = now + Duration::from_millis(1400);
        }
        self.wave_clock.tick(now);
        self.tick_wave(ui);
        self.set_wave_animating(ui, true, now);
    }

    /// Pointer moved while scrubbing: preview position in the UI every move, issue the mpv
    /// seek at most every `WAVE_SCRUB_SEEK_INTERVAL_MS` (first move seeks immediately).
    fn wave_preview_scrub(&mut self, ui: &AppWindow, value: f32) {
        let now = Instant::now();
        let v = value.clamp(0.0, 1.0);
        if !self.wave_clock.scrubbing() {
            self.wave_begin_scrub(ui);
        }
        self.wave_clock.scrub_preview(v);
        self.position_frac = v;
        ui.set_position(v);
        let dur = self.duration;
        if dur > 0.5 {
            let target = v as f64 * dur;
            self.note_playback_seek(target);
            let text = format_duration(target as u32);
            if text != self.last_position_text {
                self.last_position_text = text.clone();
                ui.set_position_text(text.into());
            }
            let due = match self.wave_scrub_seek_at {
                Some(at) => {
                    now.duration_since(at) >= Duration::from_millis(WAVE_SCRUB_SEEK_INTERVAL_MS)
                }
                None => true,
            };
            if due {
                if let Some(player) = &self.player {
                    let _ = player.seek_absolute(target);
                    self.wave_scrub_seek_at = Some(now);
                    self.wave_clock.seek(target, now);
                }
            }
        }
        self.wave_clock.tick(now);
        self.tick_wave(ui);
        self.set_wave_animating(ui, true, now);
    }

    /// Pointer released: commit the final seek immediately (no throttle), resume smooth
    /// interpolation from the released position and let the amplitude recover.
    fn wave_end_scrub(&mut self, ui: &AppWindow, value: f32) {
        let now = Instant::now();
        let v = value.clamp(0.0, 1.0);
        if !self.wave_clock.scrubbing() {
            self.wave_begin_scrub(ui);
        }
        self.wave_clock.scrub_preview(v);
        let dur = self.duration;
        if dur > 0.5 {
            let target = v as f64 * dur;
            if let Some(player) = &self.player {
                let _ = player.seek_absolute(target);
            }
            self.seek_hold_until = now + Duration::from_millis(1200);
            self.position_frac = v;
            self.current_time = target;
            ui.set_position(v);
            let text = format_duration(target as u32);
            self.last_position_text = text.clone();
            ui.set_position_text(text.into());
            self.wave_clock.end_scrub(target, now);
        } else {
            let _origin = self.wave_clock.cancel_scrub(now);
        }
        self.wave_scrub_seek_at = None;
        self.wave_clock.tick(now);
        let keep = self.tick_wave(ui);
        self.set_wave_animating(ui, keep || self.wave_clock.needs_tick(true), now);
    }

    /// Request the background be decoded/processed on the dedicated worker thread. The
    /// Slint transforms (fit/scale/offset/opacity) update immediately; the decoded frames
    /// arrive later via `handle_background_response`, so slider drags never block the UI.
    fn reload_background(&mut self, ui: &AppWindow) {
        let path = self.settings.appearance.background_image.trim().to_string();
        if path.is_empty() {
            self.background_seq = self.background_seq.wrapping_add(1);
            self.background_pending_spec = None;
            self.background_error_reported = None;
            self.background.clear();
            sync_background_to_ui(ui, &self.settings, &self.background);
            self.sync_background_timer(ui);
            return;
        }
        let brightness = self.settings.appearance.background_brightness.clamp(0.25, 1.75);
        let blur = self.settings.appearance.background_blur.clamp(0.0, 40.0);
        let mirror_x = self.settings.appearance.background_mirror_x;
        let mirror_y = self.settings.appearance.background_mirror_y;
        let spec = (path.clone(), brightness, blur, mirror_x, mirror_y);
        // Never display the previous preset's image while a different file decodes.
        if self.background.path != path && self.background.is_active() {
            self.background.clear();
            self.sync_background_timer(ui);
        }
        sync_background_to_ui(ui, &self.settings, &self.background);
        if self.background_pending_spec.as_ref() == Some(&spec) {
            return;
        }
        self.background_pending_spec = Some(spec);
        self.background_seq = self.background_seq.wrapping_add(1);
        let seq = self.background_seq;
        if let Some(tx) = &self.background_tx {
            let _ = tx.send(background::BackgroundRequest {
                seq,
                path,
                brightness,
                blur,
                mirror_x,
                mirror_y,
            });
        }
    }

    /// Import one photo/GIF file into `app_data/backgrounds/` (stable content-hash name) and
    /// register it as the active wallpaper in the saved library.
    fn add_wallpaper_from_file(
        &mut self,
        ui: &AppWindow,
        source: &Path,
        display_name: Option<String>,
    ) -> Result<(), String> {
        let dest_dir = app_data_dir().join("backgrounds");
        let copied = background::import_background_file(source, &dest_dir)?;
        let name = display_name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| aira_core::settings::wallpaper_name_from_path(&source.to_string_lossy()));
        self.register_wallpaper_asset(ui, copied, name);
        Ok(())
    }

    /// Import raw image/GIF bytes (clipboard formats) into `app_data/backgrounds/` and make
    /// the new library entry active. GIF magic bytes always keep the `.gif` extension so the
    /// animation stays intact; static DIB fallbacks arrive as PNG.
    fn add_wallpaper_from_bytes(
        &mut self,
        ui: &AppWindow,
        bytes: &[u8],
        ext: &str,
        name: String,
    ) -> Result<(), String> {
        let dest_dir = app_data_dir().join("backgrounds");
        let copied = background::import_background_bytes(bytes, ext, &dest_dir)?;
        self.register_wallpaper_asset(ui, copied, name);
        Ok(())
    }

    fn register_wallpaper_asset(&mut self, ui: &AppWindow, copied: PathBuf, name: String) {
        let copied_str = copied.to_string_lossy().into_owned();
        let is_gif = std::fs::read(&copied)
            .map(|bytes| background::is_gif_bytes(&bytes[..bytes.len().min(6)]))
            .unwrap_or(false);
        let media = if is_gif {
            WallpaperMediaKind::Gif
        } else {
            WallpaperMediaKind::Photo
        };
        self.settings.appearance.add_wallpaper(copied_str, name, media);
        self.settings.clamp_in_place();
        let _ = self.settings.save(&self.store);
        self.reload_background(ui);
        sync_studio_to_ui(ui, &self.settings);
    }

    /// Add every supported image/GIF path from a file picker/clipboard/Explorer drop.
    /// Returns how many wallpapers were added; `Err` carries the last import error.
    fn add_wallpapers_from_paths(&mut self, ui: &AppWindow, paths: &[String]) -> Result<usize, String> {
        let mut added = 0usize;
        let mut last_error: Option<String> = None;
        for raw in paths {
            let path = raw.trim();
            if path.is_empty() {
                continue;
            }
            // Browser drags often drop an extension-less cached temp image; sniff its magic
            // bytes instead of rejecting it just because the name has no image extension.
            let supported = background::is_supported_extension(path)
                || (Path::new(path).extension().is_none()
                    && std::fs::read(path)
                        .map(|bytes| {
                            background::is_supported_image_bytes(&bytes[..bytes.len().min(16)])
                        })
                        .unwrap_or(false));
            if !supported {
                continue;
            }
            match self.add_wallpaper_from_file(ui, Path::new(path), None) {
                Ok(()) => added += 1,
                Err(error) => last_error = Some(error),
            }
        }
        if added == 0 {
            Err(last_error.unwrap_or_else(|| "unsupported file type".to_string()))
        } else {
            Ok(added)
        }
    }

    /// Explorer / browser file drop on the Wallpaper tab: import every dropped photo/GIF.
    fn handle_wallpaper_files_dropped(&mut self, ui: &AppWindow, files: Vec<String>) {
        let wallpaper_tab = ui.get_settings_page() == "theme" && ui.get_studio_tab() == "wallpaper";
        if !wallpaper_tab || files.is_empty() {
            return;
        }
        let lang = self.settings.content.language.clone();
        match self.add_wallpapers_from_paths(ui, &files) {
            Ok(_) => {
                let status = localization::host_text(&lang, "wallpaper_added");
                ui.set_studio_status(status.into());
            }
            Err(error) => {
                let headline = localization::host_text(&lang, "wallpaper_copy_error");
                ui.set_studio_status(format!("{headline}: {error}").into());
            }
        }
    }

    /// Ctrl+V / Paste button on the Wallpaper tab: read whatever image the Windows clipboard
    /// exposes (files incl. GIF paths, raw PNG/GIF, HTML data URI, or DIB bitmap -> PNG).
    fn paste_wallpaper_from_clipboard(&mut self, ui: &AppWindow) {
        let lang = self.settings.content.language.clone();
        match wallpaper_clip::read_clipboard_wallpaper() {
            Ok(wallpaper_clip::ClipPayload::Files(paths)) => {
                match self.add_wallpapers_from_paths(ui, &paths) {
                    Ok(_) => {
                        let status = localization::host_text(&lang, "wallpaper_added");
                        ui.set_studio_status(status.into());
                    }
                    Err(error) => {
                        let headline = localization::host_text(&lang, "wallpaper_copy_error");
                        ui.set_studio_status(format!("{headline}: {error}").into());
                    }
                }
            }
            Ok(wallpaper_clip::ClipPayload::Image { bytes, ext, .. }) => {
                let base = localization::host_text(&lang, "wallpaper_clip_name");
                let name = format!("{base} {}", self.settings.appearance.wallpapers.len() + 1);
                match self.add_wallpaper_from_bytes(ui, &bytes, ext, name) {
                    Ok(()) => {
                        let status = localization::host_text(&lang, "wallpaper_added");
                        ui.set_studio_status(status.into());
                    }
                    Err(error) => {
                        let headline = localization::host_text(&lang, "wallpaper_copy_error");
                        ui.set_studio_status(format!("{headline}: {error}").into());
                    }
                }
            }
            Err(_) => {
                let status = localization::host_text(&lang, "wallpaper_clip_empty");
                ui.set_studio_status(status.into());
            }
        }
    }

    fn handle_background_response(
        &mut self,
        ui: &AppWindow,
        response: background::BackgroundResponse,
    ) {
        if response.seq != self.background_seq {
            return;
        }
        self.background_pending_spec = None;
        match response.result {
            Ok(processed) => {
                self.background_error_reported = None;
                // Wrapping pixel buffers into Slint images is cheap on the UI thread; the
                // expensive decode/blur happened on the background worker.
                let frames: Vec<background::BackgroundFrame> = processed
                    .frames
                    .into_iter()
                    .map(|frame| background::BackgroundFrame {
                        image: Image::from_rgba8(frame.buffer),
                        delay: frame.delay,
                    })
                    .collect();
                let mirror = response.mirror;
                self.background.install_loaded(
                    response.path,
                    response.params,
                    mirror,
                    frames,
                    processed.aspect,
                    processed.animated,
                );
                sync_background_to_ui(ui, &self.settings, &self.background);
                // Refresh Theme Studio cards/preview so the active wallpaper card switches from
                // its static thumbnail to the live processed GIF/photo frame.
                sync_studio_to_ui(ui, &self.settings);
                self.sync_background_timer(ui);
            }
            Err(error) => {
                eprintln!("[background] failed to load {}: {error}", response.path);
                self.background.install_error(response.path, error.clone());
                sync_background_to_ui(ui, &self.settings, &self.background);
                self.sync_background_timer(ui);
                if self.background_error_reported.as_deref() != Some(error.as_str()) {
                    self.background_error_reported = Some(error.clone());
                    let lang = &self.settings.content.language;
                    let headline = localization::host_text(lang, "background_load_error");
                    ui.set_status_text(format!("{headline}: {error}").into());
                }
            }
        }
    }

    fn sync_background_timer(&mut self, ui: &AppWindow) {
        if !self.background.should_animate() {
            if let Some(timer) = &self.background_timer {
                if timer.running() {
                    timer.stop();
                }
            }
            return;
        }
        let should_run = background_animation_should_run(
            self.background.should_animate(),
            main_window_native_visible(ui),
            ui.window().is_minimized(),
            main_window_is_foreground(ui),
        );
        if let Some(timer) = &self.background_timer {
            if should_run {
                if !timer.running() {
                    timer.restart();
                }
            } else if timer.running() {
                timer.stop();
            }
        }
    }

    fn sync_island_wave_timer(&mut self) {
        let has_track = self.current_track.is_some();
        let style = self.island_visualizer_style();
        let island_shown = self
            .island
            .as_ref()
            .map(|island| island.get_shown())
            .unwrap_or(false);
        // Only run audio capture + the 30 fps timer while the island is visible, playing and
        // the style actually animates; otherwise join the capture worker and settle to idle.
        let should_run = island_wave_should_run(
            self.island_open && !self.island_suppressed,
            island_shown,
            self.last_is_playing,
            has_track,
            style,
        );
        if should_run {
            self.ensure_island_capture();
        } else {
            let had_capture = self.island_audio_capture.is_some();
            self.stop_island_capture();
            if had_capture && (self.island_open || island_shown) {
                if let Some(island) = self.island.clone() {
                    self.push_island_wave(&island, false, has_track);
                }
            }
        }
        if let Some(timer) = &self.island_wave_timer {
            if should_run {
                if !timer.running() {
                    timer.restart();
                }
            } else if timer.running() {
                timer.stop();
            }
        }
    }

    fn flush_background_save(&mut self) {
        if self.background_save_at.take().is_some() {
            let _ = self.settings.save(&self.store);
        }
    }

    fn flush_panel_opacity_save(&mut self) {
        if self.panel_opacity_save_at.take().is_some() {
            let _ = self.settings.save(&self.store);
        }
    }

    fn flush_island_sensitivity_save(&mut self) {
        if self.island_sensitivity_save_at.take().is_some() {
            let _ = self.settings.save(&self.store);
        }
    }

    fn tick_background(&mut self, ui: &AppWindow) {
        let now = Instant::now();
        if let Some(at) = self.background_save_at {
            if now >= at {
                self.background_save_at = None;
                let _ = self.settings.save(&self.store);
            }
        }
        if let Some(at) = self.background_dirty_at {
            if now >= at {
                self.background_dirty_at = None;
                self.reload_background(ui);
                return;
            }
        }
        // Pause GIF animation while the main window is hidden, minimised, or not the foreground
        // window (covered by another app): full-window repaints stop until the user returns.
        if !background_animation_should_run(
            true,
            main_window_native_visible(ui),
            ui.window().is_minimized(),
            main_window_is_foreground(ui),
        ) {
            return;
        }
        if let background::TickResult::Frame(image) = self.background.tick(Instant::now()) {
            ui.set_background_image(image);
        }
    }

    fn open_tray_popup(&mut self, ui: &AppWindow, cursor: (i32, i32)) {
        let Some(popup) = self.tray_popup.clone() else {
            return;
        };
        let visible = main_window_native_visible(ui);
        let labels = localization::tray_menu_labels(&self.settings.content.language);
        popup.set_window_visible(visible);
        popup.set_is_playing(self.last_is_playing);
        popup.set_loading(self.last_playback_loading);
        popup.set_previous_enabled(self.queue_index.map(|i| i > 0).unwrap_or(false));
        popup.set_next_enabled(
            self.queue_index
                .map(|i| i + 1 < self.queue.len())
                .unwrap_or(false),
        );
        popup.set_mini_player_open(self.island_open);
        popup.set_liked(
            self.current_track
                .as_ref()
                .map(|t| self.store.is_liked(&t.id))
                .unwrap_or(false),
        );
        popup.set_lbl_open_app(labels.open_app.clone().into());
        popup.set_lbl_play(labels.play.clone().into());
        popup.set_lbl_pause(labels.pause.clone().into());
        popup.set_lbl_previous(labels.previous.clone().into());
        popup.set_lbl_next(labels.next.clone().into());
        popup.set_lbl_like(labels.like.clone().into());
        popup.set_lbl_unlike(labels.unlike.clone().into());
        popup.set_lbl_shuffle(labels.shuffle.clone().into());
        popup.set_lbl_repeat(labels.repeat.clone().into());
        popup.set_lbl_open_mini(labels.open_mini_player.clone().into());
        popup.set_lbl_close_mini(labels.close_mini_player.clone().into());
        popup.set_lbl_quit(labels.quit.clone().into());
        popup.set_lbl_now_playing(labels.now_playing.clone().into());
        popup.set_lbl_paused(labels.paused.clone().into());
        self.sync_tray_popup_now_playing(ui);
        let logical_height =
            platform_win::tray_popup_logical_height(visible, self.current_track.is_some());
        let _ = popup.show();
        popup
            .window()
            .set_size(slint::LogicalSize::new(platform_win::TRAY_POPUP_LOGICAL_WIDTH, logical_height));
        let scale = popup.window().scale_factor().max(1.0);
        let pw = (platform_win::TRAY_POPUP_LOGICAL_WIDTH * scale).round() as i32;
        let ph = (logical_height * scale).round() as i32;
        let (x, y) = platform_win::tray_popup_position_at_cursor(cursor, (pw, ph));
        popup
            .window()
            .set_position(slint::WindowPosition::Physical(slint::PhysicalPosition::new(x, y)));
        platform_win::configure_tray_popup_window(platform_win::TRAY_POPUP_TITLE, x, y, pw, ph);
        platform_win::focus_window_by_title(platform_win::TRAY_POPUP_TITLE);
        self.tray_popup_open = true;
        self.tray_popup_armed = false;
        self.tray_popup_opened_at = Instant::now();
    }

    /// Keep the tray popup's active-track header (cover, title, artist, playback status, like
    /// state) in sync with Now Playing whenever the popup is open or about to be shown.
    fn sync_tray_popup_now_playing(&self, ui: &AppWindow) {
        let Some(popup) = self.tray_popup.clone() else {
            return;
        };
        let has_track = self.current_track.is_some();
        popup.set_has_track(has_track);
        popup.set_is_playing(self.last_is_playing);
        popup.set_loading(self.last_playback_loading);
        popup.set_liked(
            self.current_track
                .as_ref()
                .map(|t| self.store.is_liked(&t.id))
                .unwrap_or(false),
        );
        let title = self
            .current_track
            .as_ref()
            .map(|t| t.title.clone())
            .unwrap_or_default();
        let artist = self
            .current_track
            .as_ref()
            .map(|t| {
                let value = t.artists.trim();
                if value.is_empty() {
                    localization::host_text(&self.settings.content.language, "unknown_artist")
                } else {
                    value.to_string()
                }
            })
            .unwrap_or_default();
        popup.set_now_title(title.into());
        popup.set_now_artist(artist.into());
        popup.set_now_cover(if has_track {
            ui.get_now_cover()
        } else {
            Image::default()
        });
    }

    fn hide_tray_popup(&mut self) {
        if let Some(popup) = self.tray_popup.clone() {
            let _ = popup.hide();
        }
        self.tray_popup_open = false;
        self.tray_popup_armed = false;
    }

    fn tick_tray_popup(&mut self, ui: &AppWindow) {
        if !self.tray_popup_open {
            return;
        }
        // Track/cover/playback changes can land while the popup stays open; refresh the
        // header at a calm 500 ms cadence instead of rewriting every prop 10x/second.
        if self.last_tray_popup_periodic_sync.elapsed() >= Duration::from_millis(500) {
            self.last_tray_popup_periodic_sync = Instant::now();
            self.sync_tray_popup_now_playing(ui);
        }
        // A tray callback can arrive while the right mouse button is still held
        // (or the shell may deliver the context callback twice for one click).
        // Wait until every mouse button is released once before arming the
        // outside-click dismissal; otherwise the first tick sees the same held
        // button over the taskbar (outside the popup) and immediately hides it.
        if !self.tray_popup_armed {
            if !platform_win::any_mouse_button_down() {
                self.tray_popup_armed = true;
            }
            return;
        }
        // Winit/Windows can move focus between our own windows (the Dynamic Island
        // and popup) after activation; do not dismiss just because foreground
        // changed to another Aira window. A fresh click outside the popup dismisses it.
        if self.tray_popup_opened_at.elapsed() < Duration::from_millis(100) {
            return;
        }
        if platform_win::any_mouse_button_down()
            && !platform_win::cursor_over_window_title(platform_win::TRAY_POPUP_TITLE)
        {
            self.hide_tray_popup();
        }
    }

    /// Persist the main window flags exactly like old `persistMainWindowPrefs`: a maximized
    /// window only stores `maximized=true` and keeps the previous floating rect, a minimized
    /// window never overwrites the saved coordinates.
    fn record_window_state(&mut self, current: &platform_win::WindowState, minimized: bool) {
        let state = if current.maximized {
            let mut s = self.last_saved_floating.unwrap_or(*current);
            s.maximized = true;
            s
        } else if minimized {
            let mut s = self.last_saved_floating.unwrap_or(*current);
            s.maximized = false;
            s
        } else {
            let s = platform_win::WindowState {
                maximized: false,
                ..*current
            };
            self.last_saved_floating = Some(s);
            s
        };
        let _ = platform_win::save_window_state(&state);
    }

    fn save_window_state_now(&mut self, ui: &AppWindow) {
        let minimized = ui.window().is_minimized();
        let current = current_window_state(ui);
        self.record_window_state(&current, minimized);
    }

    /// Old DesktopApp debounced running-window preference persistence: 600 ms after the last
    /// size/position/maximized change.
    fn maybe_autosave_window_state(&mut self, ui: &AppWindow) {
        if !ui.window().is_visible() || ui.window().is_minimized() {
            return;
        }
        let current = current_window_state(ui);
        if self.last_window_observed != Some(current) {
            self.last_window_observed = Some(current);
            self.window_dirty_since = Some(Instant::now());
        }
        if let Some(since) = self.window_dirty_since {
            if since.elapsed() >= Duration::from_millis(600) {
                self.window_dirty_since = None;
                self.record_window_state(&current, false);
            }
        }
    }

    fn on_close_requested(&mut self, ui: &AppWindow) -> slint::CloseRequestResponse {
        self.persist_queue_state();
        self.save_window_state_now(ui);
        self.flush_background_save();
        self.flush_panel_opacity_save();
        self.flush_island_sensitivity_save();
        if self.tray.is_none() {
            let _ = slint::quit_event_loop();
        }
        slint::CloseRequestResponse::HideWindow
    }

    fn hide_main_window(&mut self, ui: &AppWindow) {
        self.persist_queue_state();
        self.save_window_state_now(ui);
        self.flush_background_save();
        self.flush_panel_opacity_save();
        self.flush_island_sensitivity_save();
        self.last_tray_hide = Some(Instant::now());
        set_main_window_native_visible(ui, false);
        let _ = ui.hide();
    }

    fn restore_main_window(&mut self, ui: &AppWindow) {
        // Ensure Slint's own visibility flag and the native HWND agree before focusing: a hidden
        // Slint window on Windows is re-shown with SW_SHOW, and minimised windows are restored.
        let _ = ui.show();
        set_main_window_native_visible(ui, true);
        ui.window().set_minimized(false);
        self.ensure_main_window_normal(ui);
        focus_main_window(ui);
        // Some Windows shells deactivate the foreground lock right after a tray click; retry on
        // the next UI tick if the first SetForegroundWindow was refused while hidden.
        if !platform_win::is_window_title_foreground("Aira") {
            focus_main_window(ui);
        }
    }

    fn toggle_main_window_from_tray(&mut self, ui: &AppWindow) {
        let visible = main_window_native_visible(ui);
        // A single shell click can surface as several notifications (NIN_SELECT followed by a
        // legacy button-up / double-click). Suppress repeats within a short window, and never let
        // a trailing duplicate event from the click that just hid the window re-open it.
        if self.last_tray_toggle.elapsed() < Duration::from_millis(650) {
            return;
        }
        if !visible {
            if let Some(hidden) = self.last_tray_hide {
                if hidden.elapsed() < Duration::from_millis(250) {
                    return;
                }
            }
        }
        self.hide_tray_popup();
        self.last_tray_toggle = Instant::now();
        if visible && !ui.window().is_minimized() {
            self.hide_main_window(ui);
        } else {
            self.restore_main_window(ui);
        }
    }

    fn sync_island_visibility(&mut self) {
        if !self.island_open { return; }
        let enabled = self.settings.desktop.mini_player.island_hide_fullscreen;
        if !enabled && !self.island_suppressed { return; }
        if enabled && self.island_fullscreen_check.is_some_and(|t| t.elapsed() < Duration::from_millis(400)) {
            return;
        }
        self.island_fullscreen_check = Some(Instant::now());
        let hide = enabled && platform_win::fullscreen_on_island_display();
        if self.island_suppressed == hide { return; }
        let Some(island) = self.island.clone() else { return };
        if hide {
            if island.hide().is_err() { return; }
            island.set_shown(false);
        } else {
            if island.show().is_err() { return; }
            island.set_shown(true);
            reposition_island(&island, self.island_expanded);
        }
        self.island_suppressed = hide;
        self.sync_island_wave_timer();
    }

    fn toggle_island(&mut self, _ui: &AppWindow) {
        let Some(island) = self.island.clone() else {
            return;
        };
        if self.island_open {
            let _ = island.hide();
            island.set_expanded(false);
            island.set_window_expanded(false);
            island.set_shown(false);
            self.island_open = false;
            self.island_suppressed = false;
            self.island_fullscreen_check = None;
            self.island_expanded = false;
            self.island_shrink_at = None;
        } else {
            self.island_open = true;
            if self.settings.desktop.mini_player.island_hide_fullscreen
                && platform_win::fullscreen_on_island_display()
            {
                self.island_suppressed = true;
                return;
            }
            self.island_expanded = false;
            island.set_expanded(false);
            island.set_shown(true);
            self.sync_island();
            let _ = island.show();
            reposition_island(&island, false);
        }
        self.sync_island_wave_timer();
    }

    fn handle_setting_changed(&mut self, ui: &AppWindow, section: &str, value: &str) {
        let bool_val = matches!(value, "true" | "1" | "yes" | "on");
        match section {
            "bind-theme" => {
                self.apply_detail_theme_binding(ui, value);
                return;
            }
            "home" if value == "edit-chips" => {
                if self.all_genres.is_empty() {
                    self.fetch_genres(ui);
                }
                self.home_chip_pending = self.enabled_home_chip_ids();
                self.refresh_chip_dialog_options(ui);
                ui.set_dlg_kind("chips".into());
                ui.set_dlg_section("home-chips".into());
                ui.set_dlg_title(self.tr("dialog_genre_chips_title").into());
                ui.set_dlg_message(self.tr("dialog_genre_chips_message").into());
                ui.set_dlg_confirm_label(self.tr("save").into());
                ui.set_dlg_dismiss_label(self.tr("cancel").into());
                ui.set_dlg_visible(true);
                return;
            }
            "language" => {
                let code = language_code_from_label(value);
                self.settings.content.language = code;
                let label = language_label_from_code(&self.settings.content.language);
                ui.set_app_language(label.into());
                ui.set_onboarding_language(label.into());
                localization::apply_slint_language(&self.settings.content.language);
            }
            "content-country" => {
                self.settings.content.location = value.to_string();
            }
            "quality" | "download-quality" => {
                let lower = value.to_ascii_lowercase();
                let aq = if lower.contains("low") {
                    AudioQuality::Low
                } else if lower.contains("medium") || lower.contains("standard") {
                    AudioQuality::Medium
                } else {
                    AudioQuality::High
                };
                if section == "quality" {
                    self.settings.playback.audio_quality = aq;
                    self.audio_quality = aq.as_str().to_string();
                    ui.set_audio_quality(
                        match aq {
                            AudioQuality::High => "high",
                            AudioQuality::Medium => "standard",
                            AudioQuality::Low => "low",
                        }
                        .into(),
                    );
                } else {
                    self.settings.downloads.audio_quality = aq;
                    ui.set_download_quality(audio_quality_label(aq).into());
                }
            }
            "autoplay-video" => {
                self.settings.playback.watch_video_instead_of_playing_audio = bool_val
            }
            "video-quality" | "video-download-quality" => {
                let vq = match value.to_ascii_lowercase().as_str() {
                    "1080p" => VideoQuality::P1080,
                    "360p" => VideoQuality::P360,
                    _ => VideoQuality::P720,
                };
                if section == "video-quality" {
                    self.settings.playback.video_quality = vq;
                    ui.set_video_quality(vq.as_str().into());
                } else {
                    self.settings.downloads.video_quality = vq;
                    ui.set_video_download_quality(vq.as_str().into());
                }
            }
            "download-video" => self.settings.downloads.download_video_enabled = bool_val,
            "download-folder" => {
                if value == "reset" {
                    self.settings.downloads.download_folder =
                        app_data_dir().join("downloads").to_string_lossy().into_owned();
                } else if value == "pick" {
                    if let Some(folder) = platform_win::pick_folder(&self.tr("select_download_folder")) {
                        self.settings.downloads.download_folder = folder;
                    }
                } else {
                    self.settings.downloads.download_folder = value.to_string();
                }
                ui.set_download_folder(self.settings.downloads.download_folder.clone().into());
            }
            "send-listening-data" => {
                // YouTube Music playback tracking (videostatsPlaybackUrl/WatchtimeUrl from the
                // player response) sent with the signed-in browser cookie while playing.
                self.settings.privacy.send_back_to_google = bool_val;
                self.settings.privacy.send_back_to_google_configured = true;
                ui.set_send_listening_data(bool_val);
                if !bool_val || !self.watch_tracking_active() {
                    *self.watch_session.borrow_mut() = None;
                }
            }
            "explicit-enabled" => self.settings.content.explicit_content_enabled = bool_val,
            "keep-playlist-offline" => {
                self.settings.content.keep_youtube_playlist_offline = bool_val;
                if bool_val {
                    let _ = self.store.retry_failed_offline_tracks(unix_now());
                    self.request_offline_playlist_sync(ui);
                } else {
                    if let Some(track_id) = self.offline_active_track.clone() {
                        if let Some(flag) = self.download_cancels.get(&track_id) {
                            flag.store(true, Ordering::Relaxed);
                        }
                        let _ = self
                            .store
                            .reset_offline_track_pending(&track_id, unix_now());
                    }
                    ui.set_status_text(self.tr("offline_playlist_paused").into());
                }
                self.update_offline_playlist_status(ui);
            }
            "combine-local-youtube-liked" => {
                self.settings
                    .content
                    .set_combine_local_and_youtube_liked(bool_val);
            }
            "local-tracking" => self.settings.privacy.local_tracking_enabled = bool_val,
            "proxy-enabled" => self.settings.network.using_proxy = bool_val,
            "proxy-type" => {
                self.settings.network.proxy_type = if value.eq_ignore_ascii_case("socks") {
                    ProxyType::Socks
                } else {
                    ProxyType::Http
                };
            }
            "proxy-host" if value != "edit" => self.settings.network.proxy_host = value.to_string(),
            "proxy-port" if value != "edit" => {
                if let Ok(port) = value.parse::<u16>() {
                    self.settings.network.proxy_port = port;
                }
            }
            "proxy-username" if value != "edit" => {
                self.settings.network.proxy_username = value.to_string();
            }
            "proxy-password" if value != "edit" => {
                // Empty input clears a previously saved proxy password (old dialog prefilled the
                // field; the Rust dialog intentionally starts blank, so blank means clear).
                self.settings.network.proxy_password = value.to_string();
            }
            "save-playback-state" => {
                self.settings.playback.save_state_of_playback = bool_val;
                if !bool_val {
                    // Turning the toggle off clears saved shuffle/repeat state so the next
                    // launch starts from defaults (old "Save shuffle and repeat mode").
                    self.settings.playback.shuffle = false;
                    self.settings.playback.repeat_mode = SettingsRepeatMode::Off;
                    let _ = self.store.set_setting("shuffle", "0");
                    let _ = self.store.set_setting("repeat_mode", "off");
                }
            }
            "save-last-played" => self.settings.playback.save_recent_song_and_queue = bool_val,
            "endless-queue" => self.settings.playback.endless_queue = bool_val,
            "direct-stream" => {
                self.settings.network.direct_stream_enabled = bool_val;
                self.catalog.set_direct_stream(bool_val);
                if let Ok(mut map) = self.preloaded_streams.lock() {
                    map.clear();
                }
            }
            "local-playlist-filter" => {
                self.settings.content.local_playlist_filter =
                    local_playlist_filter_from_label(value);
                self.refresh_local_playlists(ui);
            }
            "cache-limit" => {
                self.settings.storage.max_song_cache_size_mb = cache_limit_from_label(value);
                self.enforce_cache_limit(ui);
            }
            "storage" if value == "clear-cache" => {
                self.clear_local_caches(ui);
            }
            "translation-enabled" => {
                self.settings.lyrics.translation_enabled = bool_val;
                if self.current_track.is_some() && lyrics_visible(ui) {
                    if let Some(track) = self.current_track.clone() {
                        self.request_lyrics(ui, track);
                    }
                }
            }
            "translation-language" => {
                self.settings.lyrics.translation_language = value.trim().to_string();
                if self.current_track.is_some() && lyrics_visible(ui) {
                    if let Some(track) = self.current_track.clone() {
                        self.request_lyrics(ui, track);
                    }
                }
            }
            "auto-backup-enabled" => {
                self.settings.backup.auto_backup_enabled = bool_val;
            }
            "auto-backup-frequency" => {
                self.settings.backup.auto_backup_frequency =
                    backup_frequency_from_label(value);
            }
            "auto-backup-max-files" => {
                if let Some(v) = value
                    .split(|c: char| !c.is_ascii_digit())
                    .find_map(|p| p.parse::<u32>().ok())
                {
                    self.settings.backup.auto_backup_max_files = v.clamp(1, 50);
                }
                let dir = app_data_dir().join("backups");
                let _ = prune_auto_backups(&dir, self.settings.backup.auto_backup_max_files);
            }
            "update-channel" => {
                self.settings.updates.channel = update_channel_from_label(value);
            }
            "launch-at-startup" => {
                self.settings.desktop.launch_at_startup = bool_val;
                if shell_integration_allowed() {
                    let _ = platform_win::sync_autostart(
                        self.settings.desktop.launch_at_startup,
                        self.settings.desktop.silent_startup,
                    );
                }
            }
            "silent-startup" => {
                self.settings.desktop.silent_startup = bool_val;
                if shell_integration_allowed() {
                    let _ = platform_win::sync_autostart(
                        self.settings.desktop.launch_at_startup,
                        self.settings.desktop.silent_startup,
                    );
                }
            }
            "preload-count" => {
                if let Ok(v) = value.parse::<u8>() {
                    self.settings.playback.media_preload_count = v.min(5);
                }
            }
            "crossfade-enabled" => {
                self.settings.playback.crossfade_enabled = bool_val;
                self.reset_fade_state();
                self.apply_playback_processing();
            }
            "automix-enabled" => {
                self.settings.playback.automix_enabled = bool_val;
                if bool_val {
                    self.settings.playback.crossfade_duration_ms = 0;
                }
                self.reset_fade_state();
                self.apply_playback_processing();
            }
            "crossfade-dj-mode" => {
                self.settings.playback.crossfade_dj_mode = bool_val;
                self.apply_playback_processing();
            }
            "normalize-volume" => {
                self.settings.playback.normalize_volume = bool_val;
                self.apply_playback_processing();
            }
            "skip-silent" => {
                self.settings.playback.skip_silent = bool_val;
                self.apply_playback_processing();
            }
            "pitch-semitones" => {
                if let Ok(v) = value.trim().trim_start_matches('+').parse::<i32>() {
                    let semis = v.clamp(-12, 12);
                    self.settings.playback.pitch_semitones = semis;
                    ui.set_pitch_semitones(semis.to_string().into());
                }
                self.apply_playback_processing();
            }
            "background-fit" => {
                self.settings.appearance.background_fit =
                    aira_core::settings::BackgroundFit::from_str_lossy(value);
                // Remember the fit on the active wallpaper library entry too.
                self.settings.appearance.commit_background_edits_in_place();
                let fit = self.settings.appearance.background_fit;
                ui.set_background_fit(fit.as_str().into());
                if let Some(active) = self.settings.appearance.active_wallpaper().cloned() {
                    sync_background_to_ui(ui, &self.settings, &self.background);
                    let _ = active;
                }
            }
            "background-mirror-x" | "background-mirror-y" => {
                let enabled = value.trim().eq_ignore_ascii_case("true");
                if section == "background-mirror-x" {
                    self.settings.appearance.background_mirror_x = enabled;
                    ui.set_background_mirror_x(enabled);
                } else {
                    self.settings.appearance.background_mirror_y = enabled;
                    ui.set_background_mirror_y(enabled);
                }
                self.settings.appearance.commit_background_edits_in_place();
                // Mirroring flips processed pixels on the background worker; the raw static
                // photo stays cached there so toggling applies live without re-reading disk.
                self.reload_background(ui);
            }
            "background-pick" => {
                let lang = self.settings.content.language.clone();
                let title = localization::host_text(&lang, "background_pick_title");
                if let Some(path) = platform_win::pick_image_file(&title, &lang) {
                    if let Err(e) =
                        self.add_wallpaper_from_file(ui, std::path::Path::new(&path), None)
                    {
                        let headline = localization::host_text(&lang, "background_copy_error");
                        ui.set_status_text(format!("{headline}: {e}").into());
                    }
                }
            }
            "background-clear" => {
                // Deselect (theme colours only); the wallpaper stays saved in the library.
                self.settings.appearance.select_wallpaper("");
                self.reload_background(ui);
                sync_studio_to_ui(ui, &self.settings);
            }
            "crossfade-duration" => {
                let ms = if value.eq_ignore_ascii_case("auto") {
                    0
                } else {
                    value.trim_end_matches('s').parse::<u32>().unwrap_or(0) * 1000
                };
                self.settings.playback.set_crossfade_duration_ms(ms);
                self.reset_fade_state();
                self.apply_playback_processing();
            }
            "lyrics-provider" => {
                self.settings.lyrics.provider = match value.to_ascii_lowercase().as_str() {
                    "betterlyrics" | "better_lyrics" => LyricsProvider::BetterLyrics,
                    "youtube" | "youtube transcript" => LyricsProvider::YouTube,
                    _ => LyricsProvider::Lrclib,
                };
                if self.current_track.is_some() && lyrics_visible(ui) {
                    if let Some(track) = self.current_track.clone() {
                        self.request_lyrics(ui, track);
                    }
                }
            }
            "subtitle-language" => {
                self.settings.lyrics.youtube_subtitle_language = value.trim().to_string();
                if self.current_track.is_some() && lyrics_visible(ui) {
                    if let Some(track) = self.current_track.clone() {
                        self.request_lyrics(ui, track);
                    }
                }
            }
            "discord-enabled" => {
                self.settings.discord.rich_presence_enabled = bool_val;
                self.discord_key.clear();
                self.discord_last_attempt = None;
            }
            "discord-button-1-label" if value != "edit" => {
                self.settings.discord.button_one_label = value.to_string();
            }
            "discord-button-1-url" if value != "edit" => {
                self.settings.discord.button_one_url = value.to_string();
            }
            "discord-button-2-label" if value != "edit" => {
                self.settings.discord.button_two_label = value.to_string();
            }
            "discord-button-2-url" if value != "edit" => {
                self.settings.discord.button_two_url = value.to_string();
            }
            "discord-small-image" if value != "edit" => {
                self.settings.discord.small_image_url = value.to_string();
            }
            "sponsorblock-enabled" => self.settings.sponsor_block.enabled = bool_val,
            "sponsorblock-categories" => {
                let v = value.to_ascii_lowercase();
                let c = &mut self.settings.sponsor_block.categories;
                c.sponsor = v.contains("sponsor");
                c.selfpromo = v.contains("self");
                c.interaction = v.contains("interaction");
                c.intro = v.contains("intro");
                c.outro = v.contains("outro");
                c.preview = v.contains("preview");
                c.music_offtopic = v.contains("music");
                c.poi_highlight = v.contains("highlight");
                c.filler = v.contains("filler");
            }
            "backup-downloaded" => self.settings.backup.backup_downloaded = bool_val,
            "backup" => match value {
                "save" => {
                    let lang = self.settings.content.language.clone();
                    if let Some(path) = platform_win::pick_save_file(
                        "aira_backup.json",
                        "json",
                        &self.tr("save_backup_title"),
                        &lang,
                    ) {
                        self.backup_to_path(ui, &path);
                    }
                }
                "restore" => {
                    let lang = self.settings.content.language.clone();
                    if let Some(path) = platform_win::pick_open_file(
                        "json",
                        &self.tr("restore_backup_title"),
                        &lang,
                    ) {
                        self.pending_restore_path = Some(path);
                        ui.set_dlg_kind("confirm".into());
                        ui.set_dlg_section("restore-confirm".into());
                        ui.set_dlg_title(self.tr("restore_backup_title").into());
                        ui.set_dlg_message(self.tr("restore_backup_confirm").into());
                        ui.set_dlg_confirm_label(self.tr("confirm_restore").into());
                        ui.set_dlg_dismiss_label(self.tr("cancel").into());
                        ui.set_dlg_selected("".into());
                        ui.set_dlg_visible(true);
                    }
                }
                _ => {}
            },
            "restore-confirm" => {
                ui.set_dlg_visible(false);
                if let Some(path) = self.pending_restore_path.take() {
                    self.restore_from_path(ui, &path);
                }
            }
            "auto-check-updates" => self.settings.updates.auto_check_for_updates = bool_val,
            "update" if value == "check" => {
                self.check_for_updates(ui, true);
            }
            "update-download" if value == "open" => {
                let url = if self.pending_update_url.is_empty() {
                    "https://github.com/Nicoap/Aira/releases/latest".to_string()
                } else {
                    self.pending_update_url.clone()
                };
                open_external_url(&url);
            }
            "author" | "github" | "issues" | "support" => {
                let url = match section {
                    "author" | "github" => "https://github.com/Nicoap/Aira",
                    "issues" => "https://github.com/Nicoap/Aira/issues",
                    "support" => "https://boosty.to/nicoap",
                    _ => "https://github.com/Nicoap/Aira",
                };
                open_external_url(url);
            }
            "libraries" => {
                ui.set_show_libraries_sheet(true);
            }
            "home" => match value {
                "local-mix" => {
                    self.open_local_mix(ui);
                }
                _ => {}
            },
            "local-mix" => {
                if value == "refresh" {
                    self.refresh_local_mix(ui);
                }
            }
            "local" => match value {
                "rename" => {
                    if let Some(id) = self.detail_local_id {
                        let cur = self
                            .store
                            .local_playlists()
                            .unwrap_or_default()
                            .into_iter()
                            .find(|p| p.id == id)
                            .map(|p| p.name)
                            .unwrap_or_default();
                        ui.set_dlg_kind("text".into());
                        ui.set_dlg_section("local-rename".into());
                        ui.set_dlg_title(self.tr("dialog_rename_playlist_title").into());
                        ui.set_dlg_message("".into());
                        ui.set_dlg_input(cur.into());
                        ui.set_dlg_confirm_label(self.tr("save").into());
                        ui.set_dlg_dismiss_label(self.tr("cancel").into());
                        ui.set_dlg_visible(true);
                    }
                }
                "delete" => {
                    if self.detail_local_id.is_some() {
                        ui.set_dlg_kind("confirm".into());
                        ui.set_dlg_section("local-delete-confirm".into());
                        ui.set_dlg_title(self.tr("dialog_delete_playlist_title").into());
                        ui.set_dlg_message(self.tr("dialog_delete_playlist_message").into());
                        ui.set_dlg_confirm_label(self.tr("confirm_delete").into());
                        ui.set_dlg_dismiss_label(self.tr("cancel").into());
                        ui.set_dlg_visible(true);
                    }
                }
                "suggest" => self.suggest_for_local_playlist(ui),
                "unlink" => {
                    if let Some(id) = self.detail_local_id {
                        let _ = self.store.unlink_local_playlist_remote(id);
                        self.refresh_local_sync_ui(ui, id);
                        ui.set_status_text(self.tr("local_sync_unlinked").into());
                    }
                }
                _ => {}
            },
            "local-rename" => {
                if let Some(id) = self.detail_local_id {
                    let name = value.trim();
                    if !name.is_empty() {
                        if self.store.rename_playlist(id, name).is_ok() {
                            ui.set_detail_title(name.to_string().into());
                            self.refresh_local_playlists(ui);
                            self.mark_local_playlist_dirty(ui, id);
                            ui.set_status_text(self.tr("playlist_renamed").into());
                        }
                    }
                }
            }
            "local-delete-confirm" => {
                if let Some(id) = self.detail_local_id.take() {
                    let remote_delete = self
                        .store
                        .delete_local_playlist_with_sync_cleanup(id)
                        .ok()
                        .flatten()
                        .is_some();
                    ui.set_show_track_menu(false);
                    self.refresh_local_playlists(ui);
                    self.forward_stack.clear();
                    self.current_page = "library".into();
                    ui.set_library_tab("local".into());
                    ui.set_active_page("library".into());
                    ui.set_status_text(self.tr("playlist_deleted").into());
                    if remote_delete {
                        self.spawn_playlist_sync_flush();
                    }
                }
            }
            "detail-download" => {
                if let Some(track) = self.current_track.clone() {
                    self.download_track(ui, track);
                }
            }
            "mini-theme-enabled" => {
                self.settings.desktop.mini_player.theme_enabled = bool_val;
                apply_theme_to_ui(ui, &self.settings);
                self.sync_island();
            }
            "island-hide-fullscreen" => {
                self.settings.desktop.mini_player.island_hide_fullscreen = bool_val;
                self.island_fullscreen_check = None;
                self.sync_island_visibility();
            }
            "island-expand-on-hover" => {
                self.settings.desktop.mini_player.island_expand_on_hover = bool_val;
                let _ = self.store.set_setting(
                    "island_expand_on_hover",
                    if bool_val { "true" } else { "false" },
                );
                ui.set_island_expand_on_hover(bool_val);
                if let Some(island) = self.island.clone() {
                    island.set_hover_mode(bool_val);
                }
            }
            "island-visualizer-style" => {
                let style = VisualizerStyle::from_code(value);
                self.settings.desktop.mini_player.island_visualizer_style =
                    style.code().to_string();
                let _ = self
                    .store
                    .set_setting("island_visualizer_style", style.code());
                ui.set_island_visualizer_style(style.code().into());
                self.island_wave_cache = None;
                let has_track = self.current_track.is_some();
                let playing = island_playing(self.last_is_playing, has_track);
                self.sync_island_wave_timer();
                if self.island_open {
                    if let Some(island) = self.island.clone() {
                        self.push_island_wave(&island, playing, has_track);
                    }
                }
            }
            "island-visualizer-sensitivity-reset" => {
                self.settings
                    .desktop
                    .mini_player
                    .reset_island_visualizer_sensitivity();
                sync_island_sensitivity_to_ui(ui, &self.settings.desktop.mini_player);
                self.apply_island_sensitivity();
                let _ = self.settings.save(&self.store);
            }
            "stats-range" => {
                if let Ok(days) = value.parse::<u32>() {
                    self.stats_range_days = days.clamp(7, 365);
                    ui.set_stats_range_label(self.stats_range_days.to_string().into());
                    self.refresh_statistics(ui);
                }
            }
            "sleep-timer" => {
                self.set_sleep_timer_value(ui, value);
            }
            "eq-enabled" => {
                self.settings.equalizer.enabled = bool_val;
                self.apply_playback_processing();
            }
            "eq-reset" => {
                self.settings.equalizer.reset_to_default();
                let eq = &self.settings.equalizer;
                ui.set_eq_preset(if eq.preset_name.is_empty() { "Flat".to_string() } else { eq.preset_name.clone() }.into());
                ui.set_eq_preamp(eq_to_unit(eq.preamp));
                ui.set_eq_band1(eq_to_unit(eq.band_amps[0]));
                ui.set_eq_band2(eq_to_unit(eq.band_amps[1]));
                ui.set_eq_band3(eq_to_unit(eq.band_amps[2]));
                ui.set_eq_band4(eq_to_unit(eq.band_amps[3]));
                ui.set_eq_band5(eq_to_unit(eq.band_amps[4]));
                ui.set_eq_band6(eq_to_unit(eq.band_amps[5]));
                ui.set_eq_band7(eq_to_unit(eq.band_amps[6]));
                ui.set_eq_band8(eq_to_unit(eq.band_amps[7]));
                ui.set_eq_band9(eq_to_unit(eq.band_amps[8]));
                ui.set_eq_band10(eq_to_unit(eq.band_amps[9]));
                self.apply_playback_processing();
            }
            "eq-preset" => {
                match value {
                    "Custom 1" => {
                        self.settings.equalizer.load_custom_slot(1);
                    }
                    "Custom 2" => {
                        self.settings.equalizer.load_custom_slot(2);
                    }
                    "Bass" => {
                        self.settings.equalizer.apply_preset("Bass Boost");
                    }
                    "Flat" => {
                        self.settings.equalizer.apply_preset("Flat");
                    }
                    other => {
                        if !self.settings.equalizer.apply_preset(other) {
                            self.settings.equalizer.apply_preset("Flat");
                        }
                    }
                }
                // Selecting an EQ preset from the popover should be audible right away, so turn
                // the equalizer on automatically when it was disabled.
                self.settings.equalizer.enabled = true;
                ui.set_eq_enabled(true);
                let eq = &self.settings.equalizer;
                ui.set_eq_preset(if eq.preset_name.is_empty() {
                    "Flat".to_string()
                } else {
                    eq.preset_name.clone()
                }
                .into());
                ui.set_eq_preamp(eq_to_unit(eq.preamp));
                ui.set_eq_band1(eq_to_unit(eq.band_amps[0]));
                ui.set_eq_band2(eq_to_unit(eq.band_amps[1]));
                ui.set_eq_band3(eq_to_unit(eq.band_amps[2]));
                ui.set_eq_band4(eq_to_unit(eq.band_amps[3]));
                ui.set_eq_band5(eq_to_unit(eq.band_amps[4]));
                ui.set_eq_band6(eq_to_unit(eq.band_amps[5]));
                ui.set_eq_band7(eq_to_unit(eq.band_amps[6]));
                ui.set_eq_band8(eq_to_unit(eq.band_amps[7]));
                ui.set_eq_band9(eq_to_unit(eq.band_amps[8]));
                ui.set_eq_band10(eq_to_unit(eq.band_amps[9]));
                self.apply_playback_processing();
            }
            "listenbrainz-enabled" => {
                self.settings.scrobbling.listen_brainz.enabled = bool_val;
                if let Some(manager) = self.scrobble.clone() {
                    self.runtime.spawn(async move {
                        manager.lock().await.set_listenbrainz_enabled(bool_val);
                    });
                }
            }
            "listenbrainz-token" if value != "edit" => {
                self.settings.scrobbling.listen_brainz.token = value.trim().to_string();
            }
            "listenbrainz" if value == "connect" => {
                self.settings.scrobbling.listen_brainz.enabled = true;
                let token = self.settings.scrobbling.listen_brainz.token.clone();
                if let Some(manager) = self.scrobble.clone() {
                    let tok = token.clone();
                    self.runtime.spawn(async move {
                        let mut guard = manager.lock().await;
                        guard.set_listenbrainz_token(tok);
                        guard.set_listenbrainz_enabled(true);
                    });
                }
            }
            "lastfm-username" if value != "edit" => {
                self.settings.scrobbling.last_fm.username = value.to_string();
            }
            "lastfm-password" if value != "edit" => {
                self.lastfm_password = value.to_string();
            }
            "lastfm-enabled" => {
                self.settings.scrobbling.last_fm.enabled = bool_val;
                if let Some(manager) = self.scrobble.clone() {
                    let enabled = bool_val;
                    self.runtime.spawn(async move {
                        let mut guard = manager.lock().await;
                        guard.set_lastfm_enabled(enabled);
                    });
                }
            }
            "lastfm" if value == "disconnect" => {
                self.settings.scrobbling.last_fm.session_key.clear();
                self.settings.scrobbling.last_fm.enabled = false;
                self.lastfm_password.clear();
                if let Some(manager) = self.scrobble.clone() {
                    self.runtime.spawn(async move {
                        let mut guard = manager.lock().await;
                        guard.clear_lastfm_session();
                    });
                }
            }
            "lastfm" if value == "connect" => {
                let username = ui.get_lastfm_username().to_string();
                let password = ui.get_lastfm_password().to_string();
                self.settings.scrobbling.last_fm.username = username.clone();
                self.lastfm_password = password.clone();
                if let Some(manager) = self.scrobble.clone() {
                    let tx = self.event_tx.clone();
                    let user = username.trim().to_string();
                    let pass = password;
                    self.runtime.spawn(async move {
                        let result = {
                            let guard = manager.lock().await;
                            guard
                                .lastfm()
                                .get_mobile_session(&user, &pass)
                                .await
                                .map_err(|e| e.to_string())
                        };
                        let _ = tx.send(UiEvent::LastFmLogin(result));
                    });
                } else {
                    ui.set_status_text(self.tr("lastfm_missing_keys").into());
                }
            }
            "open-url" => {
                open_external_url(value);
            }
            "youtube-logout" => {
                ui.set_login_busy(true);
                let catalog = self.catalog.clone();
                let tx = self.event_tx.clone();
                self.runtime.spawn(async move {
                    let _ = catalog.auth_logout().await;
                    let _ = tx.send(UiEvent::LogoutDone);
                });
            }
            "login-token" => {
                let token = value.trim().to_string();
                if token.is_empty() {
                    ui.set_login_status(self.tr("login_paste_valid_cookie").into());
                } else {
                    // Old validateAndSaveYouTubeCookie: validate/apply the cookie through the
                    // network client first; only a successful session becomes logged in.
                    ui.set_login_busy(true);
                    ui.set_login_status("".into());
                    let catalog = self.catalog.clone();
                    let tx = self.event_tx.clone();
                    self.runtime.spawn(async move {
                        let result = catalog
                            .set_auth_cookie(&token)
                            .await
                            .map_err(|e| format!("{e:#}"));
                        let _ = tx.send(UiEvent::ManualLogin {
                            seq: 0,
                            cookie: Some(token),
                            result,
                        });
                    });
                }
            }
            "login" if value == "manual" => {
                ui.set_show_login(true);
            }
            "playlist-create" => {
                let name = value.trim();
                if name.is_empty() {
                    ui.set_status_text(self.tr("playlist_name_empty").into());
                } else {
                    match self.store.create_playlist(name) {
                        Ok(id) => {
                            self.refresh_local_playlists(ui);
                            self.open_local_detail(ui, id);
                            ui.set_status_text(self.tr("playlist_created").into());
                        }
                        Err(e) => {
                            ui.set_status_text(format!("{}: {e:#}", self.tr("error_playlist_create")).into());
                        }
                    }
                }
            }
            _ => {}
        }
        if matches!(
            section,
            "local" | "local-rename" | "local-delete-confirm" | "playlist-create"
        ) {
            return;
        }
        let _ = self.settings.save(&self.store);
        if !matches!(section, "login" | "login-token") {
            sync_settings_to_ui(ui, &self.settings);
        }
        self.sync_cache_ui(ui);
        self.sync_account_ui(ui);
        if matches!(section, "auto-backup-enabled" | "auto-backup-frequency" | "auto-backup-max-files") {
            if self.settings.backup.auto_backup_enabled {
                self.maybe_run_auto_backup(ui);
            }
        }
        if matches!(
            section,
            "language"
                | "content-country"
                | "proxy-enabled"
                | "proxy-type"
                | "proxy-host"
                | "proxy-port"
                | "proxy-username"
                | "proxy-password"
        ) {
            if section.starts_with("proxy-") {
                match network::proxy_url(&self.settings.network) {
                    Ok(url) => {
                        if let Ok(mut guard) = self.image_proxy.lock() {
                            *guard = url;
                        }
                    }
                    Err(e) => {
                        ui.set_status_text(format!("{}: {e:#}", self.tr("error_proxy_settings")).into());
                    }
                }
            }
            let is_locale_section = matches!(section, "language" | "content-country");
            let locale_matches = self.catalog_locale.0 == self.settings.content.language
                && self.catalog_locale.1 == self.settings.content.location;
            if !is_locale_section || !locale_matches {
                match self.rebuild_catalog() {
                    Ok(()) => {
                        if is_locale_section {
                            self.apply_locale_change_to_ui(ui);
                        } else {
                            self.fetch_genres(ui);
                        }
                    }
                    Err(e) => {
                        ui.set_status_text(format!("{}: {e}", self.tr("error_catalog_rebuild")).into());
                    }
                }
            }
        }
    }

    fn apply_genres(&mut self, ui: &AppWindow, items: &[GenreItem]) {
        // Unified Home chip strip: All + enabled moods/genres + enabled embedded Explore
        // shortcuts in one horizontally scrollable row. Fresh profiles show only All.
        let enabled = self.enabled_home_chip_ids();
        let mut chips: Vec<GenreChip> = Vec::with_capacity(items.len() + 1);
        chips.push(GenreChip {
            id: "".into(),
            name: "All".into(),
        });
        let mut moods: Vec<GenreChip> = Vec::new();
        let mut genres: Vec<GenreChip> = Vec::new();
        for g in items {
            let id = format!("g:{}", g.id);
            if !enabled.iter().any(|e| e == &id) {
                continue;
            }
            let chip = GenreChip {
                id: g.id.clone().into(),
                name: g.name.clone().into(),
            };
            chips.push(chip.clone());
            if g.is_mood {
                moods.push(chip);
            } else {
                genres.push(chip);
            }
        }
        let shortcuts = self.home_shortcuts.clone();
        for shortcut in &shortcuts {
            let id = Self::shortcut_chip_id(shortcut);
            if enabled.iter().any(|e| e == &id) {
                chips.push(GenreChip {
                    id: id.into(),
                    name: shortcut.title.clone().into(),
                });
            }
        }
        ui.set_home_chips(model_rc(chips));
        ui.set_home_moods(model_rc(moods));
        ui.set_home_genres(model_rc(genres));
    }

    fn shortcut_chip_id(shortcut: &ExploreShortcut) -> String {
        format!(
            "s:{}:{}",
            shortcut.browse_id,
            shortcut.params.as_deref().unwrap_or("")
        )
    }

    /// Enabled Home chip ids. Existing profiles that saved the legacy `|`-joined genre chip
    /// titles are migrated by name; a fresh profile (both fields empty) has only All enabled.
    fn enabled_home_chip_ids(&self) -> Vec<String> {
        let content = &self.settings.content;
        if content.home_chip_ids_configured || !content.home_chip_ids.is_empty() {
            return content.home_chip_ids.clone();
        }
        let legacy_names: Vec<String> = content
            .home_genre_chip_titles
            .iter()
            .flat_map(|v| v.split('|'))
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if legacy_names.is_empty() {
            return Vec::new();
        }
        self.all_genres
            .iter()
            .filter(|g| legacy_names.iter().any(|n| n == &g.name.to_lowercase()))
            .map(|g| format!("g:{}", g.id))
            .collect()
    }

    /// Ordered (label, value) pairs shown in the "Choose genres" chips dialog.
    fn chip_dialog_options(&self) -> Vec<(String, String)> {
        let mut options: Vec<(String, String)> = Vec::new();
        for g in &self.all_genres {
            options.push((g.name.clone(), format!("g:{}", g.id)));
        }
        for shortcut in &self.home_shortcuts {
            options.push((
                format!("Explore · {}", shortcut.title),
                Self::shortcut_chip_id(shortcut),
            ));
        }
        options
    }

    fn refresh_chip_dialog_options(&self, ui: &AppWindow) {
        let options = self.chip_dialog_options();
        let total = options.len();
        let selected = options
            .iter()
            .filter(|(_, value)| self.home_chip_pending.iter().any(|p| p == value))
            .count();
        let opts: Vec<CheckOption> = options
            .into_iter()
            .map(|(label, value)| CheckOption {
                label: label.into(),
                value: value.clone().into(),
                checked: self.home_chip_pending.iter().any(|p| p == &value),
            })
            .collect();
        ui.set_dlg_check_options(model_rc(opts));
        let lang = self.settings.content.language.clone();
        let toggle_key = if total > 0 && selected >= total {
            "clear_all"
        } else {
            "select_all"
        };
        ui.set_dlg_chips_toggle_label(localization::host_text(&lang, toggle_key).into());
    }

    fn publish_pinned(&mut self, ui: &AppWindow) {
        self.pinned_cover_keys.clear();
        let entries = &self.settings.content.pinned_items;
        let mut out: Vec<PinnedItem> = Vec::with_capacity(entries.len());
        for item in entries {
            let (cover, key) = Self::cover_for_priority(
                &mut self.image_cache,
                &mut self.requested_images,
                &self.image_tx,
                if item.thumbnail.trim().is_empty() {
                    None
                } else {
                    Some(item.thumbnail.as_str())
                },
                96,
                1,
            );
            self.pinned_cover_keys.push(key);
            out.push(PinnedItem {
                id: item.id.clone().into(),
                kind: item.kind.clone().into(),
                title: item.title.clone().into(),
                subtitle: item.subtitle.clone().into(),
                cover,
            });
        }
        ui.set_pinned_items(model_rc(out));
    }

    fn is_pinned(&self, kind: &str, id: &str) -> bool {
        self.settings
            .content
            .pinned_items
            .iter()
            .any(|p| p.kind == kind && p.id == id)
    }

    fn refresh_detail_pinned(&self, ui: &AppWindow) {
        let pinned = if let Some(local_id) = self.detail_local_id {
            self.is_pinned("local", &local_id.to_string())
        } else if let Some((kind, id)) = self.detail_request.as_ref() {
            match kind {
                CardKind::Album => self.is_pinned("album", id),
                CardKind::Playlist => self.is_pinned("playlist", id),
                _ => false,
            }
        } else {
            false
        };
        ui.set_detail_pinned(pinned);
    }

    fn toggle_pin_current_detail(&mut self, ui: &AppWindow) {
        let (kind, id, title, subtitle, thumbnail) = if let Some(local_id) = self.detail_local_id {
            let thumbnail = self
                .store
                .local_playlist_tracks(local_id)
                .ok()
                .and_then(|tracks| tracks.into_iter().find_map(|t| t.thumbnail))
                .unwrap_or_default();
            (
                "local".to_string(),
                local_id.to_string(),
                ui.get_detail_title().to_string(),
                ui.get_detail_subtitle().to_string(),
                thumbnail,
            )
        } else if let Some((kind, id)) = self.detail_request.clone() {
            let kind = match kind {
                CardKind::Album => "album",
                CardKind::Playlist => "playlist",
                _ => return,
            };
            let thumbnail = self
                .detail_entity
                .as_ref()
                .and_then(|c| c.thumbnail.clone())
                .unwrap_or_default();
            (
                kind.to_string(),
                id,
                ui.get_detail_title().to_string(),
                ui.get_detail_subtitle().to_string(),
                thumbnail,
            )
        } else {
            return;
        };
        if id.trim().is_empty() || title.trim().is_empty() {
            return;
        }
        if let Some(pos) = self
            .settings
            .content
            .pinned_items
            .iter()
            .position(|p| p.kind == kind && p.id == id)
        {
            self.settings.content.pinned_items.remove(pos);
        } else {
            self.settings
                .content
                .pinned_items
                .insert(0, PinnedLibraryItem {
                    kind,
                    id,
                    title,
                    subtitle,
                    thumbnail,
                });
        }
        let _ = self.settings.save(&self.store);
        self.publish_pinned(ui);
        self.refresh_detail_pinned(ui);
    }

    fn open_pinned(&mut self, ui: &AppWindow, idx: usize) {
        let Some(item) = self.settings.content.pinned_items.get(idx).cloned() else {
            return;
        };
        match item.kind.as_str() {
            "local" => {
                if let Ok(id) = item.id.parse::<i64>() {
                    self.open_local_detail(ui, id);
                }
            }
            "album" => self.open_detail(ui, CardKind::Album, item.id),
            "playlist" => self.open_detail(ui, CardKind::Playlist, item.id),
            _ => {}
        }
    }

    /// Focus the in-place Home search bar (there is no dedicated Search page/rail item).
    fn open_home_search(&mut self, ui: &AppWindow) {
        if self.current_page != "home" {
            self.forward_stack.clear();
            self.page_stack.clear();
            self.back_page = "home".into();
            self.current_page = "home".into();
            ui.set_active_page("home".into());
            ui.set_home_scroll_y(0.0);
        }
        self.refresh_search_history(ui);
        if ui.get_search_text().is_empty() {
            ui.set_search_tab("all".into());
        }
        ui.set_search_field_active(true);
        self.pending_search_focus = true;
    }

    fn rebuild_catalog(&mut self) -> Result<(), String> {
        let builder = network::client_builder(&self.settings.network)
            .map_err(|e| format!("{e:#}"))?;
        let dir = app_data_dir().join("rustypipe");
        let mut catalog = Catalog::new_with_client_builder_locale(
            &dir,
            builder,
            &self.settings.content.language,
            &self.settings.content.location,
        )
        .map_err(|e| format!("{e:#}"))?;
        catalog.set_content_preferences(
            self.settings.content.chart_key.clone(),
            self.settings.content.home_limit,
        );
        // Preserve the configured proxy client and browser cookie on the fresh catalog.
        configure_catalog_network(&mut catalog, &self.settings);
        let cookie = self.settings.account.cookie.trim().to_string();
        let new_catalog = Arc::new(catalog);
        // Re-apply a saved browser session to the new rustypipe client. The
        // scoring/profile path works immediately via prime_auth_cookie above;
        // rustypipe's cookie cache is normally reloaded from disk as well.
        if !cookie.is_empty() {
            let catalog_for_auth = new_catalog.clone();
            self.runtime.spawn(async move {
                if let Err(e) = catalog_for_auth.set_auth_cookie(&cookie).await {
                    eprintln!("[auth] failed to reapply saved cookie after catalog rebuild: {e:#}");
                }
            });
        }
        self.catalog = new_catalog;
        self.catalog_locale = (
            self.settings.content.language.clone(),
            self.settings.content.location.clone(),
        );
        // Media resolved with the old locale/cookie/proxy may no longer be valid.
        if let Ok(mut map) = self.preloaded_streams.lock() {
            map.clear();
        }
        Ok(())
    }

    fn apply_lyrics_document_internal(doc: &LyricsDocument) -> (bool, Vec<LyricDisplayLine>) {
        let synced = is_timed_document(doc);
        if !synced {
            return (false, Vec::new());
        }
        let rich = doc.sync_type == "RICH_SYNCED";
        let lines = doc
            .lines
            .iter()
            .filter_map(|line| {
                let text = clean_lyric_words(&line.words, rich);
                if text.is_empty() {
                    None
                } else {
                    let words = if rich {
                        Self::parse_rich_sync_words(&line.words)
                    } else {
                        Vec::new()
                    };
                    Some(LyricDisplayLine {
                        start_ms: line.start_ms,
                        end_ms: line.end_ms,
                        text,
                        words,
                    })
                }
            })
            .collect();
        (true, lines)
    }

    /// Parse `<MM:SS.mm>` / `<MM:SS.mmm>` rich-sync word tags into `(start_ms, word)` pairs.
    /// Timestamp-less text falls back to the plain line text in the UI.
    fn parse_rich_sync_words(words: &str) -> Vec<(u64, String)> {
        let mut result = Vec::new();
        let mut cursor = 0usize;
        while let Some(rel_open) = words[cursor..].find('<') {
            let open = cursor + rel_open;
            let Some(rel_close) = words[open + 1..].find('>') else {
                break;
            };
            let close = open + 1 + rel_close;
            let stamp = &words[open + 1..close];
            let Some(start_ms) = Self::parse_rich_timestamp_ms(stamp) else {
                cursor = close + 1;
                continue;
            };
            let text_start = close + 1;
            let text_end = words[text_start..]
                .find('<')
                .map(|rel| text_start + rel)
                .unwrap_or(words.len());
            let chunk = words[text_start..text_end].trim();
            if !chunk.is_empty() {
                for word in chunk.split_whitespace() {
                    result.push((start_ms, word.to_string()));
                }
            }
            cursor = text_end;
        }
        result
    }

    fn parse_rich_timestamp_ms(stamp: &str) -> Option<u64> {
        let (minutes, rest) = stamp.trim().split_once(':')?;
        let (seconds, fraction) = rest.split_once('.')?;
        let minutes: u64 = minutes.parse().ok()?;
        let seconds: u64 = seconds.parse().ok()?;
        let fraction_digits: String = fraction.chars().take(3).collect();
        let fraction: u64 = fraction_digits.parse().ok()?;
        let millis = match fraction_digits.len() {
            1 => fraction * 100,
            2 => fraction * 10,
            _ => fraction,
        };
        Some(minutes * 60_000 + seconds * 1_000 + millis)
    }

    /// Last timed line whose start is at or before playback time. Time 0 means the track has not
    /// started yet, matching the old Kotlin LyricsView (`now <= 0 -> -1`).
    fn active_lyric_line(lines: &[LyricDisplayLine], time_ms: u64) -> i32 {
        if time_ms == 0 || lines.is_empty() {
            return -1;
        }
        let mut active = -1i32;
        for (index, line) in lines.iter().enumerate() {
            if line.start_ms <= time_ms {
                active = index as i32;
            } else {
                break;
            }
        }
        active
    }

    /// Convert timed display lines into Slint model rows. Rich-sync words get an `end_ms`
    /// (next word start, else line end, else a 500 ms fallback) so the UI can wipe each word
    /// left-to-right over its real duration like Kotlin `AnimatedWord`.
    fn lyric_line_items(lines: &[LyricDisplayLine]) -> Vec<LyricLineItem> {
        lines
            .iter()
            .map(|line| {
                let words: Vec<LyricWordItem> = line
                    .words
                    .iter()
                    .enumerate()
                    .map(|(index, (start, text))| {
                        let end = line
                            .words
                            .get(index + 1)
                            .map(|(next_start, _)| *next_start)
                            .unwrap_or_else(|| {
                                if line.end_ms > *start {
                                    line.end_ms
                                } else {
                                    start.saturating_add(500)
                                }
                            });
                        LyricWordItem {
                            start_ms: (*start).min(i32::MAX as u64) as i32,
                            end_ms: end.max(*start).min(i32::MAX as u64) as i32,
                            text: text.clone().into(),
                        }
                    })
                    .collect();
                LyricLineItem {
                    time_ms: line.start_ms.min(i32::MAX as u64) as i32,
                    end_ms: line.end_ms.min(i32::MAX as u64) as i32,
                    text: line.text.clone().into(),
                    words: model_rc(words),
                }
            })
            .collect()
    }

    fn apply_lyrics_document(&mut self, ui: &AppWindow, doc: &LyricsDocument, meta: &str) {
        let (synced, lines) = Self::apply_lyrics_document_internal(doc);
        self.lyrics_synced = synced;
        self.lyrics_lines = lines;
        let items = Self::lyric_line_items(&self.lyrics_lines);
        ui.set_lyrics_lines(model_rc(items));
        ui.set_lyrics_meta(meta.into());
        self.lyrics_active = -1;
        ui.set_lyrics_active(-1);
        self.lyrics_time_ms = 0;
        ui.set_lyrics_time_ms(0);
    }

    fn request_lyrics(&mut self, ui: &AppWindow, track: Track) {
        self.lyrics_seq += 1;
        let seq = self.lyrics_seq;
        ui.set_lyrics_loading(true);
        ui.set_lyrics_text("".into());
        ui.set_lyrics_meta("".into());
        ui.set_lyrics_lines(model_rc(Vec::<LyricLineItem>::new()));
        ui.set_lyrics_active(-1);
        ui.set_lyrics_time_ms(0);
        self.lyrics_lines.clear();
        self.lyrics_active = -1;
        self.lyrics_synced = false;
        self.lyrics_time_ms = 0;
        let provider = match self.settings.lyrics.provider {
            LyricsProvider::Lrclib => LyricsProviderId::Lrclib,
            LyricsProvider::BetterLyrics => LyricsProviderId::BetterLyrics,
            LyricsProvider::YouTube => LyricsProviderId::Youtube,
        };
        // YouTube timedtext supports `tlang=` machine translation; translated captions bypass
        // the provider-keyed cache so toggling translation never serves stale source captions.
        let translation_lang = if self.settings.lyrics.translation_enabled {
            self.settings.lyrics.translation_language.trim().to_string()
        } else {
            String::new()
        };
        let bypass_cache = provider == LyricsProviderId::Youtube && !translation_lang.is_empty();
        let mut cached_plain = false;
        if !bypass_cache {
            if let Ok(Some((doc, source))) = load_cached_with_source(&self.store, &track.id, provider) {
                let meta = lyrics_meta(&doc, source.unwrap_or(provider), &self.settings.content.language);
                ui.set_lyrics_loading(false);
                ui.set_lyrics_text(document_text(&doc).into());
                self.apply_lyrics_document(ui, &doc, &meta);
                if is_timed_document(&doc) {
                    return;
                }
                // A cached plain-text row may be stale (LRCLIB often has several records for
                // one song and older builds cached a plain-only upload even when a synced row
                // exists). Show it immediately as a fallback, but still ask the network for a
                // synced source and upgrade the cache/UI if one is found.
                cached_plain = true;
            }
        }
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        let rt = self.runtime.clone();
        let subtitle_lang = self.settings.lyrics.youtube_subtitle_language.clone();
        let lyrics_lang = self.settings.content.language.clone();
        rt.spawn(async move {
            let fetched = fetch_lyrics_document(
                &catalog,
                &track,
                provider,
                &subtitle_lang,
                &translation_lang,
            )
            .await;
            match fetched {
                Ok(fetched) => {
                    let FetchedLyrics { doc, raw, provider: source_provider } = fetched;
                    if cached_plain && !is_timed_document(&doc) {
                        // No synced source anywhere: keep the already-visible cached plain
                        // lyrics instead of resetting the pane/scroll position.
                        return;
                    }
                    let meta = lyrics_meta(&doc, source_provider, &lyrics_lang);
                    if !bypass_cache {
                        let _ = tx.send(UiEvent::LyricsCache {
                            track_id: track.id.clone(),
                            provider,
                            source_provider,
                            raw,
                            doc: doc.clone(),
                        });
                    }
                    let result = Ok(LyricsData {
                        body: document_text(&doc),
                        footer: String::new(),
                    });
                    let _ = tx.send(UiEvent::Lyrics {
                        seq,
                        result,
                        meta,
                        doc: Some(doc.clone()),
                    });
                }
                Err(e) => {
                    if cached_plain {
                        return;
                    }
                    let _ = tx.send(UiEvent::Lyrics {
                        seq,
                        result: Err(format!("{e:#}")),
                        meta: String::new(),
                        doc: None,
                    });
                }
            }
        });
    }

    fn row_card_list_mut(&mut self, list: &str) -> Option<&mut CardList> {
        if list == "home-quick" {
            return Some(&mut self.quick);
        }
        if let Some(i) = parse_numbered_row_key(list, "home-row", self.rows.len()) {
            return Some(&mut self.rows[i]);
        }
        if let Some(i) = parse_numbered_row_key(list, "home-overlay-row", MAX_HOME_ROWS) {
            return Some(&mut self.home_overlay_rows[i]);
        }
        match list {
            "search" => Some(&mut self.search),
            "search-videos" => Some(&mut self.search_videos),
            "search-albums" => Some(&mut self.search_albums),
            "search-artists" => Some(&mut self.search_artists),
            "search-playlists" => Some(&mut self.search_playlists),
            "followed-artists" => Some(&mut self.followed_artists),
            "saved-albums" => Some(&mut self.saved_albums),
            "saved-playlists" => Some(&mut self.saved_playlists),
            "local-playlists" => Some(&mut self.local_playlists),
            "account-mixes" => Some(&mut self.account_mixes),
            "detail" => Some(&mut self.detail_tracks),
            "recent" => Some(&mut self.recent),
            "liked" => Some(&mut self.liked),
            "disliked" => Some(&mut self.disliked),
            "downloaded" => Some(&mut self.downloaded_tracks),
            "saved-tracks" => Some(&mut self.saved_tracks),
            "stats-tracks" => Some(&mut self.stats_tracks),
            "queue" => Some(&mut self.queue_list),
            "local-mix" => Some(&mut self.local_mix),
            "more-albums" => Some(&mut self.more_albums),
            _ => None,
        }
    }

    fn row_track(&self, list: &str, idx: usize) -> Option<Track> {
        let cl = if list == "home-quick" {
            &self.quick
        } else if let Some(i) = parse_numbered_row_key(list, "home-row", self.rows.len()) {
            &self.rows[i]
        } else if let Some(i) = parse_numbered_row_key(list, "home-overlay-row", MAX_HOME_ROWS) {
            &self.home_overlay_rows[i]
        } else {
            match list {
            "search" => &self.search,
            "search-videos" => &self.search_videos,
            "search-albums" => &self.search_albums,
            "search-artists" => &self.search_artists,
            "search-playlists" => &self.search_playlists,
            "followed-artists" => &self.followed_artists,
            "saved-albums" => &self.saved_albums,
            "saved-playlists" => &self.saved_playlists,
            "local-playlists" => &self.local_playlists,
            "account-mixes" => &self.account_mixes,
            "detail" => &self.detail_tracks,
            "recent" => &self.recent,
            "liked" => &self.liked,
            "disliked" => &self.disliked,
            "downloaded" => &self.downloaded_tracks,
            "saved-tracks" => &self.saved_tracks,
            "stats-tracks" => &self.stats_tracks,
            "queue" => &self.queue_list,
            "local-mix" => &self.local_mix,
            "more-albums" => &self.more_albums,
            _ => return None,
            }
        };
        cl.entries.get(idx).and_then(|c| c.track.clone())
    }

    fn row_apply_liked(
        &mut self,
        list: &str,
        idx: usize,
        track_id: &str,
        liked: bool,
        disliked: bool,
    ) {
        if let Some(cl) = self.row_card_list_mut(list) {
            // Rating changes rebuild library lists (liked/disliked rows may disappear or
            // shift), so only touch the row if the same track still occupies this index.
            let same_track = cl
                .entries
                .get(idx)
                .map(|card| card.id == track_id)
                .unwrap_or(false);
            if !same_track {
                return;
            }
            if let Some(mut item) = cl.model.row_data(idx) {
                item.liked = liked;
                item.disliked = disliked;
                cl.model.set_row_data(idx, item);
            }
        }
    }

    fn account_has_cookie(&self) -> bool {
        self.settings.account.logged_in && !self.settings.account.cookie.trim().is_empty()
    }

    fn refresh_all_rating_marks(&mut self) {
        let ratings = self.store.all_ratings().unwrap_or_default();
        self.quick.sync_liked_from_ratings(&ratings);
        for row in &mut self.rows {
            row.sync_liked_from_ratings(&ratings);
        }
        for row in &mut self.home_overlay_rows {
            row.sync_liked_from_ratings(&ratings);
        }
        self.account_mixes.sync_liked_from_ratings(&ratings);
        self.search.sync_liked_from_ratings(&ratings);
        self.search_videos.sync_liked_from_ratings(&ratings);
        self.search_suggestions.sync_liked_from_ratings(&ratings);
        self.search_albums.sync_liked_from_ratings(&ratings);
        self.search_artists.sync_liked_from_ratings(&ratings);
        self.search_playlists.sync_liked_from_ratings(&ratings);
        self.liked.sync_liked_from_ratings(&ratings);
        self.disliked.sync_liked_from_ratings(&ratings);
        self.recent.sync_liked_from_ratings(&ratings);
        self.followed_artists.sync_liked_from_ratings(&ratings);
        self.saved_albums.sync_liked_from_ratings(&ratings);
        self.saved_playlists.sync_liked_from_ratings(&ratings);
        self.saved_tracks.sync_liked_from_ratings(&ratings);
        self.downloaded_tracks.sync_liked_from_ratings(&ratings);
        self.queue_list.sync_liked_from_ratings(&ratings);
        self.local_playlists.sync_liked_from_ratings(&ratings);
        self.local_mix.sync_liked_from_ratings(&ratings);
        self.more_albums.sync_liked_from_ratings(&ratings);
        self.detail_tracks.sync_liked_from_ratings(&ratings);
        for cards in &mut self.detail_cards {
            cards.sync_liked_from_ratings(&ratings);
        }
        self.stats_artists.sync_liked_from_ratings(&ratings);
        self.stats_albums.sync_liked_from_ratings(&ratings);
        self.stats_tracks.sync_liked_from_ratings(&ratings);
    }

    /// Reload only the lists whose membership depends on local like/dislike state. In-place
    /// rating marks on Home/search/queue/detail are already updated by
    /// `refresh_all_rating_marks`, so a heart click no longer reloads the whole library.
    fn refresh_rating_lists(&mut self, _ui: &AppWindow) {
        let ratings = self.store.all_ratings().unwrap_or_default();
        let liked = self.store.liked_tracks(i64::MAX).unwrap_or_default();
        self.set_track_list_with_ratings(
            ListRef::Liked,
            &liked,
            ROW_COVER_SIZE,
            &ratings,
        );
        let disliked = self.store.disliked_tracks(i64::MAX).unwrap_or_default();
        self.set_track_list_with_ratings(
            ListRef::Disliked,
            &disliked,
            ROW_COVER_SIZE,
            &ratings,
        );
    }

    fn refresh_saved_tracks_list(&mut self, _ui: &AppWindow) {
        let ratings = self.store.all_ratings().unwrap_or_default();
        let saved = self.store.saved_tracks(i64::MAX).unwrap_or_default();
        self.set_track_list_with_ratings(
            ListRef::SavedTracks,
            &saved,
            ROW_COVER_SIZE,
            &ratings,
        );
    }

    fn refresh_recent_list(&mut self, _ui: &AppWindow) {
        let ratings = self.store.all_ratings().unwrap_or_default();
        let recent = self.store.recent_tracks(i64::MAX).unwrap_or_default();
        self.set_track_list_with_ratings(
            ListRef::Recent,
            &recent,
            ROW_COVER_SIZE,
            &ratings,
        );
    }

    fn refresh_downloaded_list(&mut self, _ui: &AppWindow) {
        let ratings = self.store.all_ratings().unwrap_or_default();
        let downloaded: Vec<Track> = self
            .store
            .downloaded_tracks(i64::MAX)
            .unwrap_or_default()
            .into_iter()
            .map(|record| record.track)
            .collect();
        self.set_track_list_with_ratings(
            ListRef::DownloadedTracks,
            &downloaded,
            ROW_COVER_SIZE,
            &ratings,
        );
    }

    /// Called after playback records the current track into Recent / play history. Only the
    /// recent list (and visible statistics when needed) changes; the rest of the library
    /// was previously reloaded and rebuilt on the UI thread for every stream resolve.
    fn on_play_recorded(&mut self, ui: &AppWindow) {
        self.refresh_recent_list(ui);
        let stats_visible = self.current_page == "statistics" || self.current_page == "library";
        if stats_visible {
            self.refresh_statistics(ui);
        }
    }

    /// Read the server-side rating for the current track when signed in with a
    /// browser cookie. Stale responses are ignored via `rating_status_seq`.
    fn request_remote_rating(&mut self, track: &Track) {
        if !self.account_has_cookie() {
            return;
        }
        // A queued local write is authoritative until it reaches YouTube; reading
        // the old server state now would only risk stale UI flicker.
        if self
            .store
            .has_pending_remote_write(RemoteTargetKind::Video, &track.id)
        {
            return;
        }
        self.rating_status_seq += 1;
        let seq = self.rating_status_seq;
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        let track = track.clone();
        self.runtime.spawn(async move {
            let result = catalog
                .rating_status(&track.id)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::RatingStatus { seq, track, result });
        });
    }

    /// Fetch YouTube song metadata for the Now Playing Description tab.
    /// Responses are guarded by `song_info_seq`; session cache hits apply
    /// immediately without another network round trip.
    fn request_song_info(&mut self, ui: &AppWindow, track: &Track) {
        self.sync_current_credits(ui, track);
        let track_id = track.id.trim().to_string();
        if track_id.is_empty() {
            return;
        }
        self.song_info_seq += 1;
        let seq = self.song_info_seq;
        let artist_unknown = track.artists.trim().is_empty();
        self.now_author_key = None;
        if let Some(info) = self.song_info_cache.get(&track_id).cloned() {
            let (thumb, key) = Self::cover_for(
                &mut self.image_cache,
                &mut self.requested_images,
                &self.image_tx,
                info.author_thumbnail.as_deref(),
                AUTHOR_THUMB_SIZE,
            );
            self.now_author_key = key;
            apply_song_info_metadata(ui, &info, thumb, artist_unknown);
            self.receive_credits(ui, &info);
            return;
        }
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            let result = catalog
                .song_info(&track_id)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::SongInfo {
                seq,
                track_id,
                result,
            });
        });
    }

    /// Apply album name/id resolved from YouTube Music watch-next to every loaded copy of
    /// the track (Now Playing, queue, lists, context-menu target) and remember it locally.
    fn apply_song_info_album(&mut self, ui: &AppWindow, track_id: &str, info: &SongInfo) {
        let album = info
            .album
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let album_id = info
            .album_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if album.is_none() && album_id.is_none() {
            return;
        }
        let fill = |track: &mut Track, album: &Option<String>, album_id: &Option<String>| -> bool {
            if track.id != track_id {
                return false;
            }
            let mut changed = false;
            if track.album.as_deref().map(str::trim).unwrap_or("").is_empty() {
                if let Some(a) = album {
                    track.album = Some(a.clone());
                    changed = true;
                }
            }
            if track.album_id.as_deref().map(str::trim).unwrap_or("").is_empty() {
                if let Some(id) = album_id {
                    track.album_id = Some(id.clone());
                    changed = true;
                }
            }
            changed
        };
        let mut changed_any = false;
        for track in &mut self.queue {
            changed_any |= fill(track, &album, &album_id);
        }
        if let Some(track) = self.track_menu_target.as_mut() {
            changed_any |= fill(track, &album, &album_id);
        }
        if let Some(track) = self.current_track.as_mut() {
            changed_any |= fill(track, &album, &album_id);
        }
        self.for_each_card_list_mut(|cl| {
            for card in &mut cl.entries {
                if let Some(track) = card.track.as_mut() {
                    if fill(track, &album, &album_id) {
                        changed_any = true;
                    }
                }
            }
        });
        if !changed_any {
            return;
        }
        if let Some(track) = self.current_track.clone() {
            let _ = self.store.remember_track_album(&track);
            let album_text = track.album.clone().unwrap_or_default();
            let album_id_text = track.album_id.clone().unwrap_or_default();
            ui.set_now_album(album_text.clone().into());
            ui.set_now_album_id(album_id_text.into());
            let artist = now_artist_line(&track, &self.settings.content.language);
            let desc = if album_text.trim().is_empty() {
                artist
            } else {
                format!("{artist}    {album_text}")
            };
            ui.set_now_description(desc.into());
        }
        if let Some(track) = self.track_menu_target.as_ref().filter(|t| t.id == track_id) {
            self.sync_track_menu_album(ui, track);
            let _ = self.store.remember_track_album(track);
        }
        self.persist_queue_state();
    }

    fn for_each_card_list_mut(&mut self, mut f: impl FnMut(&mut CardList)) {
        f(&mut self.quick);
        for row in &mut self.rows {
            f(row);
        }
        for row in &mut self.home_overlay_rows {
            f(row);
        }
        f(&mut self.search);
        f(&mut self.search_videos);
        f(&mut self.search_suggestions);
        f(&mut self.search_albums);
        f(&mut self.search_artists);
        f(&mut self.search_playlists);
        f(&mut self.liked);
        f(&mut self.disliked);
        f(&mut self.recent);
        f(&mut self.followed_artists);
        f(&mut self.saved_albums);
        f(&mut self.saved_playlists);
        f(&mut self.saved_tracks);
        f(&mut self.downloaded_tracks);
        f(&mut self.queue_list);
        f(&mut self.local_playlists);
        f(&mut self.local_mix);
        f(&mut self.more_albums);
        f(&mut self.detail_tracks);
        for cards in &mut self.detail_cards {
            f(cards);
        }
        f(&mut self.stats_artists);
        f(&mut self.stats_albums);
        f(&mut self.stats_tracks);
    }

    /// Flush due durable local->remote writes. When `then_sync` is set the full
    /// remote library snapshot is fetched after the outbox attempt finishes so
    /// acknowledged writes are visible and pending failures stay protected.
    fn spawn_outbox_flush(&mut self, then_sync: bool) {
        if !self.account_has_cookie() {
            if then_sync {
                self.spawn_remote_library_fetch();
            }
            return;
        }
        if self.outbox_flushing {
            if then_sync {
                self.pending_sync_after_outbox = true;
            }
            return;
        }
        let now = unix_now();
        let entries = self.store.due_remote_writes(now, 50).unwrap_or_default();
        if entries.is_empty() {
            if then_sync {
                self.spawn_remote_library_fetch();
            }
            return;
        }
        self.outbox_flushing = true;
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            let mut results = Vec::with_capacity(entries.len());
            for entry in entries {
                let result = match (entry.kind, entry.action) {
                    (RemoteTargetKind::Video, action) => {
                        let rating = action.like_status().unwrap_or(LikeStatus::None);
                        catalog
                            .set_rating(&entry.target_id, rating)
                            .await
                            .map_err(|e| format!("{e:#}"))
                    }
                    (RemoteTargetKind::Playlist, action) => {
                        let rating = action.like_status().unwrap_or(LikeStatus::None);
                        catalog
                            .set_playlist_rating(&entry.target_id, rating)
                            .await
                            .map_err(|e| format!("{e:#}"))
                    }
                    (RemoteTargetKind::Artist, RemoteAction::Subscribe) => catalog
                        .set_artist_subscription(&entry.target_id, true)
                        .await
                        .map_err(|e| format!("{e:#}")),
                    (RemoteTargetKind::Artist, RemoteAction::Unsubscribe) => catalog
                        .set_artist_subscription(&entry.target_id, false)
                        .await
                        .map_err(|e| format!("{e:#}")),
                    (RemoteTargetKind::Artist, _) => {
                        Err("Invalid action queued for artist target".to_string())
                    }
                };
                results.push(OutboxAttemptResult {
                    id: entry.id,
                    action: entry.action,
                    result,
                });
            }
            let _ = tx.send(UiEvent::OutboxFlushed { results, then_sync });
        });
    }

    /// Flush due durable local playlist -> YouTube Music tasks. Each task carries
    /// a snapshot of the local playlist; create tasks persist the remote playlist
    /// id immediately after creation (idempotency guard against duplicate remote
    /// playlists on retry). Failures keep the task for backoff retry without
    /// touching local playlist data.
    fn spawn_playlist_sync_flush(&mut self) {
        if !self.account_has_cookie() {
            return;
        }
        if self.playlist_sync_flushing {
            self.playlist_sync_pending = true;
            return;
        }
        let entries = self
            .store
            .due_playlist_sync_tasks(unix_now(), 10)
            .unwrap_or_default();
        if entries.is_empty() {
            return;
        }
        self.playlist_sync_flushing = true;
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            let db_path = app_data_dir().join("music.db");
            let mut outcomes = Vec::with_capacity(entries.len());
            for task in entries {
                let local_id = task.local_playlist_id;
                let mut kind = task.kind.clone();
                let mut remote_id = task.remote_playlist_id.clone();
                let mut description_updated: Option<String> = None;
                let result: Result<(), String> = async {
                    if kind == "delete" {
                        let Some(rid) = remote_id.clone() else {
                            return Ok(());
                        };
                        catalog
                            .delete_remote_playlist(&rid)
                            .await
                            .map_err(|e| format!("{e:#}"))?;
                        return Ok(());
                    }
                    if kind == "create" {
                        // Idempotency guard: a previous attempt may have created the
                        // remote playlist and persisted the mapping before failing
                        // during the track sync. In that case never create again.
                        let existing_link = Store::open(&db_path)
                            .ok()
                            .and_then(|store| store.local_playlist_remote_link(local_id));
                        if let Some(link) = existing_link {
                            remote_id = Some(link.remote_playlist_id);
                            kind = "sync".into();
                        } else {
                            let description = if task.description.trim().is_empty() {
                                None
                            } else {
                                Some(task.description.as_str())
                            };
                            let created = catalog
                                .create_remote_playlist(&task.title, description)
                                .await
                                .map_err(|e| format!("{e:#}"))?;
                            // Persist the mapping immediately using a short-lived SQLite
                            // connection so a crash/retry can never create a second remote
                            // playlist for the same local playlist.
                            let link_ok = Store::open(&db_path)
                                .and_then(|store| {
                                    if !store.local_playlist_exists(local_id) {
                                        return Ok(false);
                                    }
                                    store
                                        .link_local_playlist_remote(
                                            local_id,
                                            &created,
                                            &task.title,
                                            description,
                                        )
                                        .map(|_| true)
                                })
                                .unwrap_or(false);
                            if !link_ok {
                                // Local playlist vanished (or mapping could not be saved):
                                // remove the freshly created remote playlist to avoid an
                                // orphan/duplicate on the next attempt.
                                let _ = catalog.delete_remote_playlist(&created).await;
                                return Ok(());
                            }
                            remote_id = Some(created);
                            description_updated = description.map(str::to_string);
                            kind = "sync".into();
                        }
                    }
                    // Sync task: read the current mapping (it may have been unlinked
                    // while the task was queued).
                    let link = Store::open(&db_path)
                        .ok()
                        .and_then(|store| store.local_playlist_remote_link(local_id));
                    let Some(link) = link else {
                        return Ok(());
                    };
                    remote_id = Some(link.remote_playlist_id.clone());
                    let title_change = if link.synced_name != task.title {
                        Some(task.title.as_str())
                    } else {
                        None
                    };
                    let description_change = if !task.description.trim().is_empty()
                        && link.synced_description != task.description
                    {
                        description_updated = Some(task.description.clone());
                        Some(task.description.as_str())
                    } else {
                        None
                    };
                    let report = catalog
                        .sync_remote_playlist(
                            &link.remote_playlist_id,
                            title_change,
                            description_change,
                            &task.track_ids,
                        )
                        .await
                        .map_err(|e| format!("{e:#}"))?;
                    eprintln!(
                        "[playlist-sync] synced {} for local {} (+{} -{} ~{})",
                        link.remote_playlist_id,
                        local_id,
                        report.added,
                        report.removed,
                        report.moved
                    );
                    Ok(())
                }
                .await;
                outcomes.push(PlaylistSyncOutcome {
                    local_playlist_id: local_id,
                    revision: task.revision,
                    kind,
                    title: task.title.clone(),
                    description_updated,
                    remote_playlist_id: remote_id,
                    result,
                });
            }
            let _ = tx.send(UiEvent::PlaylistSyncFinished { outcomes });
        });
    }

    fn spawn_remote_library_fetch(&mut self) {
        if !self.account_has_cookie() {
            return;
        }
        if self.remote_sync_in_flight {
            self.remote_sync_pending = true;
            return;
        }
        self.remote_sync_in_flight = true;
        self.last_library_sync_at = Some(Instant::now());
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        let started_at = unix_now();
        self.runtime.spawn(async move {
            let (liked_res, history_res, artists_res, albums_res, playlists_res, tracks_res) = tokio::join!(
                catalog.liked_remote_full(),
                catalog.history_tracks_full(),
                catalog.saved_artists_full(),
                catalog.saved_albums_full(),
                catalog.saved_playlists_full(),
                catalog.saved_tracks_full()
            );
            let _ = tx.send(UiEvent::RemoteLibrary {
                started_at,
                liked: liked_res.map_err(|e| format!("{e:#}")),
                history: history_res.map_err(|e| format!("{e:#}")),
                artists: artists_res.map_err(|e| format!("{e:#}")),
                saved_albums: albums_res.map_err(|e| format!("{e:#}")),
                saved_playlists: playlists_res.map_err(|e| format!("{e:#}")),
                saved_tracks: tracks_res.map_err(|e| format!("{e:#}")),
            });
        });
    }

    fn save_user_rating(&self, track: &Track, rating: LikeStatus) -> bool {
        let previous = self.store.rating_of(&track.id);
        if previous == rating || self.store.set_rating(track, rating).is_err() {
            return false;
        }
        if let Some(event) = scrobbling::Feedback::new(&self.settings.scrobbling, track, previous, rating) {
            let _ = self.feedback_tx.send(event);
        }
        true
    }

    /// Persist a rating locally, refresh every visible like/dislike control and
    /// queue the same state to YouTube Music through the durable outbox.
    fn apply_track_rating(&mut self, ui: &AppWindow, track: &Track, rating: LikeStatus) {
        let changed = self.save_user_rating(track, rating);
        if changed {
            if self.account_has_cookie() {
                // Keep the remote "saved songs" library view optimistic with the click.
                let _ = self
                    .store
                    .set_saved_track(track, rating == LikeStatus::Like);
            }
        }
        // Any pending remote read is now stale relative to the user's click.
        self.rating_status_seq += 1;
        self.refresh_all_rating_marks();
        self.refresh_rating_lists(ui);
        if self.account_has_cookie() {
            self.refresh_saved_tracks_list(ui);
        }
        let is_current = self
            .current_track
            .as_ref()
            .map(|t| t.id == track.id)
            .unwrap_or(false);
        if is_current {
            ui.set_liked(rating == LikeStatus::Like);
            ui.set_disliked(rating == LikeStatus::Dislike);
        }
        self.sync_island();
        self.refresh_detail_liked(ui);
        // Disliking a track removes other disliked tracks from an automatic queue; the
        // current track (even when it was the one disliked) stays until playback moves on.
        if rating == LikeStatus::Dislike {
            self.prune_disliked_queue_if_auto(ui);
        }
        if changed && self.account_has_cookie() {
            let action = RemoteAction::from_like_status(rating);
            let _ = self
                .store
                .enqueue_remote_write(RemoteTargetKind::Video, &track.id, action);
            self.spawn_outbox_flush(false);
        }
        // Disliking the currently playing track skips it immediately. The local rating and
        // remote write above are already committed, so the disliked entry stays in ratings
        // and history; normal queue rules (shuffle, repeat, continuation/radio/end) apply.
        if rating == LikeStatus::Dislike && is_current {
            self.step_track(ui, 1);
        }
    }

    fn toggle_track_like(&mut self, ui: &AppWindow, track: &Track) -> bool {
        let target = self.store.rating_of(&track.id).toggled_with(LikeStatus::Like);
        self.apply_track_rating(ui, track, target);
        target == LikeStatus::Like
    }

    fn toggle_track_dislike(&mut self, ui: &AppWindow, track: &Track) {
        let target = self
            .store
            .rating_of(&track.id)
            .toggled_with(LikeStatus::Dislike);
        self.apply_track_rating(ui, track, target);
    }

    fn detail_fallback_card(&self, kind: CardKind, id: &str) -> Card {
        if let Some(card) = self
            .detail_entity
            .as_ref()
            .filter(|card| card.kind == kind && card.id == id)
        {
            return card.clone();
        }
        Card {
            key: format!("{}:{id}", kind.as_str()),
            kind,
            id: id.to_string(),
            title: String::new(),
            subtitle: String::new(),
            thumbnail: None,
            round: kind == CardKind::Artist,
            track: None,
            playlist_id: None,
        }
    }

    /// Local playlists have no remote entity; their heart toggles track ratings
    /// (existing behavior), now routed through the durable outbox.
    fn toggle_local_detail_like(&mut self, ui: &AppWindow) {
        let tracks = self.detail_tracks_vec();
        if tracks.is_empty() {
            self.toggle_like_current(ui);
            return;
        }
        let any_liked = tracks.iter().any(|t| self.store.is_liked(&t.id));
        let target = if any_liked {
            LikeStatus::None
        } else {
            LikeStatus::Like
        };
        let action = RemoteAction::from_like_status(target);
        let mut queued = false;
        for track in &tracks {
            self.save_user_rating(track, target);
            if self.account_has_cookie() {
                let _ = self
                    .store
                    .set_saved_track(track, target == LikeStatus::Like);
                let _ = self
                    .store
                    .enqueue_remote_write(RemoteTargetKind::Video, &track.id, action);
                queued = true;
            }
        }
        self.rating_status_seq += 1;
        self.refresh_all_rating_marks();
        self.refresh_rating_lists(ui);
        if queued {
            self.refresh_saved_tracks_list(ui);
        }
        let current_matches = self
            .current_track
            .as_ref()
            .map(|cur| tracks.iter().any(|t| t.id == cur.id))
            .unwrap_or(false);
        if current_matches {
            ui.set_liked(target == LikeStatus::Like);
            ui.set_disliked(target == LikeStatus::Dislike);
            self.sync_island();
        }
        self.refresh_detail_liked(ui);
        if queued {
            self.spawn_outbox_flush(false);
        }
    }

    fn toggle_playlist_saved(&mut self, ui: &AppWindow, id: &str) {
        let save = !self.store.is_saved_playlist(id);
        let card = self.detail_fallback_card(CardKind::Playlist, id);
        let _ = self.store.set_saved_playlist(&card, save);
        self.refresh_library(ui);
        self.refresh_detail_liked(ui);
        if self.account_has_cookie() && !aira_core::ratings::is_radio_playlist_id(id) {
            let action = if save {
                RemoteAction::Like
            } else {
                RemoteAction::None
            };
            let _ = self
                .store
                .enqueue_remote_write(RemoteTargetKind::Playlist, id, action);
            self.spawn_outbox_flush(false);
        }
        if self.settings.content.keep_youtube_playlist_offline {
            if save {
                let _ = self.store.retry_failed_offline_tracks(unix_now());
            }
            self.request_offline_playlist_sync(ui);
        }
    }

    fn toggle_album_saved(&mut self, ui: &AppWindow, id: &str) {
        let save = !self.store.is_saved_album(id);
        let card = self.detail_fallback_card(CardKind::Album, id);
        let playlist_id = self
            .detail_playlist_id
            .clone()
            .or_else(|| {
                self.detail_entity
                    .as_ref()
                    .filter(|card| card.kind == CardKind::Album && card.id == id)
                    .and_then(|card| card.playlist_id.clone())
            })
            .or_else(|| self.store.saved_album_playlist_id(id))
            .or_else(|| self.store.album_playlist_id(id));
        let _ = self
            .store
            .set_saved_album(&card, playlist_id.as_deref(), save);
        self.refresh_library(ui);
        self.refresh_detail_liked(ui);
        if self.account_has_cookie() {
            match playlist_id.as_deref() {
                Some(pid) if !aira_core::ratings::is_radio_playlist_id(pid) => {
                    let action = if save {
                        RemoteAction::Like
                    } else {
                        RemoteAction::None
                    };
                    let _ = self
                        .store
                        .enqueue_remote_write(RemoteTargetKind::Playlist, pid, action);
                    self.spawn_outbox_flush(false);
                }
                Some(_) => {}
                None => {
                    eprintln!("[sync] album {id} has no audioPlaylistId; remote save skipped");
                    if save {
                        ui.set_status_text(
                            format!("{}: album playlist id missing", self.tr("error_rating_sync"))
                                .into(),
                        );
                    }
                }
            }
        }
    }

    fn toggle_artist_follow(&mut self, ui: &AppWindow, id: &str) {
        let follow = !self.store.is_followed_artist(id);
        let card = self.detail_fallback_card(CardKind::Artist, id);
        let artist = FollowedArtist {
            id: id.to_string(),
            name: card.title,
            thumbnail: card.thumbnail,
        };
        let _ = self.store.set_followed_artist(&artist, follow);
        self.refresh_library(ui);
        self.refresh_detail_liked(ui);
        if self.account_has_cookie() {
            let action = if follow {
                RemoteAction::Subscribe
            } else {
                RemoteAction::Unsubscribe
            };
            let _ = self
                .store
                .enqueue_remote_write(RemoteTargetKind::Artist, id, action);
            self.spawn_outbox_flush(false);
        }
    }

    fn suggest_for_local_playlist(&mut self, ui: &AppWindow) {
        let Some(id) = self.detail_local_id else {
            ui.set_status_text(self.tr("suggest_open_local").into());
            return;
        };
        let existing = self.store.local_playlist_tracks(id).unwrap_or_default();
        let existing_ids: HashSet<String> = existing.iter().map(|t| t.id.clone()).collect();
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1);
        let suggestions = suggested_tracks_for_playlist(&self.store, &existing_ids, seed, 5);
        if suggestions.is_empty() {
            ui.set_status_text(self.tr("no_suggestions").into());
            return;
        }
        let mut added = 0usize;
        for track in &suggestions {
            if let Ok(true) = self.store.add_track_to_playlist(id, track) {
                added += 1;
            }
        }
        if added > 0 {
            self.apply_local_detail(ui, id);
            self.refresh_local_playlists(ui);
            self.mark_local_playlist_dirty(ui, id);
            ui.set_status_text(self.trf("suggestions_added", &[&added.to_string()]).into());
        } else {
            ui.set_status_text(self.tr("no_suggestions").into());
        }
    }

    fn track_menu_queue_index(&self, queue_only: bool) -> Option<usize> {
        let track = self.track_menu_target.as_ref()?;
        let (list, idx) = self.track_menu_origin.as_ref()?;
        if list == "queue" || list == "current" {
            // Do not redirect a stale queue action to the first duplicate.
            return self.queue.get(*idx).filter(|row| row.id == track.id).map(|_| *idx);
        }
        if queue_only {
            return None;
        }
        self.queue.iter().position(|row| row.id == track.id)
    }

    fn show_track_menu(&mut self, ui: &AppWindow, list: &str, idx: usize) {
        let (mut track, idx) = if list == "current" {
            let Some(track) = self.current_track.clone() else { return; };
            (track, self.queue_index.unwrap_or(usize::MAX))
        } else {
            let Some(track) = self.row_track(list, idx) else { return; };
            (track, idx)
        };
        // Rows coming from old persisted state or video-only renderers may miss the album;
        // fill it from the local track->album map before showing the sheet.
        self.store.hydrate_track_album(&mut track);
        let liked = self.store.is_liked(&track.id);
        let disliked = self.store.is_disliked(&track.id);
        let in_queue = self.queue.iter().any(|t| t.id == track.id);
        let local_detail = list == "detail" && self.detail_local_id.is_some();
        let from_queue = list == "queue"
            || (list == "current" && self.queue.get(idx).is_some_and(|row| row.id == track.id));
        let (cover, cover_key) = Self::cover_for(
            &mut self.image_cache,
            &mut self.requested_images,
            &self.image_tx,
            track.thumbnail.as_deref(),
            96,
        );
        self.track_menu_target = Some(track.clone());
        self.track_menu_origin = Some((list.to_string(), idx));
        self.track_menu_cover_key = cover_key;
        ui.set_track_menu_title(track.title.clone().into());
        self.prepare_menu_credits(ui, &track);
        ui.set_track_menu_cover(cover);
        self.sync_track_menu_album(ui, &track);
        ui.set_track_menu_liked(liked);
        ui.set_track_menu_disliked(disliked);
        ui.set_track_menu_in_queue(in_queue);
        ui.set_track_menu_local(local_detail);
        ui.set_track_menu_from_queue(from_queue);
        ui.set_track_menu_current(list == "current");
        ui.set_track_menu_can_up((local_detail || from_queue) && idx > 0);
        ui.set_track_menu_can_down(
            (local_detail && idx + 1 < self.detail_tracks.entries.len())
                || (from_queue && idx + 1 < self.queue.len()),
        );
        let download_state = if self.store.is_downloaded(&track.id) {
            "downloaded"
        } else if self.downloading.contains(&track.id) {
            "downloading"
        } else {
            "none"
        };
        ui.set_track_menu_download_state(download_state.into());
        ui.set_show_track_menu(true);
        // Video rows and old persisted rows may have no album (or only a name without
        // the MPREb id). Resolve it in the background so the sheet's Album action works
        // immediately instead of staying on "No album".
        let missing_name = track
            .album
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty();
        let missing_id = track
            .album_id
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty();
        if missing_name || missing_id {
            let catalog = self.catalog.clone();
            let tx = self.event_tx.clone();
            let track_id = track.id.clone();
            let title = track.title.clone();
            let artists = track.artists.clone();
            let album_name = track.album.clone().unwrap_or_default();
            self.runtime.spawn(async move {
                let result = if missing_name || album_name.trim().is_empty() {
                    catalog.resolve_track_album(&title, &artists).await
                } else {
                    match catalog.find_album(&album_name, &artists).await {
                        Ok(Some(card)) => Ok((Some(card.title), Some(card.id))),
                        Ok(None) => Ok((None, None)),
                        Err(e) => Err(e),
                    }
                };
                if let Ok((album, album_id)) = result {
                    if album.is_some() || album_id.is_some() {
                        let _ = tx.send(UiEvent::TrackAlbumResolved {
                            track_id,
                            album,
                            album_id,
                        });
                    }
                }
            });
        }
    }

    fn sync_track_menu_album(&self, ui: &AppWindow, track: &Track) {
        let album = track
            .album
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_default()
            .to_string();
        let album_id = track
            .album_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_default()
            .to_string();
        ui.set_track_menu_album(album.into());
        ui.set_track_menu_album_id(album_id.into());
    }

    fn sync_track_menu_download(&self, ui: &AppWindow, track_id: &str) {
        if self
            .track_menu_target
            .as_ref()
            .map(|t| t.id == track_id)
            .unwrap_or(false)
        {
            let state = if self.store.is_downloaded(track_id) {
                "downloaded"
            } else if self.downloading.contains(track_id) {
                "downloading"
            } else {
                "none"
            };
            ui.set_track_menu_download_state(state.into());
        }
    }

    fn close_track_menu(&mut self, ui: &AppWindow) {
        ui.set_show_track_menu(false);
        ui.set_track_menu_local(false);
        ui.set_track_menu_from_queue(false);
        ui.set_track_menu_current(false);
        ui.set_track_menu_can_up(false);
        ui.set_track_menu_can_down(false);
        ui.set_track_menu_album("".into());
        ui.set_track_menu_album_id("".into());
        ui.set_track_menu_cover(Image::default());
        self.track_menu_target = None;
        self.track_menu_origin = None;
        self.track_menu_cover_key = None;
        ui.set_menu_track_id("".into());
        ui.set_menu_credits(ModelRc::default());
    }

    fn insert_track_after_current(&mut self, ui: &AppWindow, track: Track, play_next: bool) {
        if play_next {
            if let Some(cur) = self.queue_index {
                let old_len = self.queue.len();
                let at = (cur + 1).min(old_len);
                self.queue.insert(at, track);
                if self.shuffle_on {
                    self.shuffle_cursor =
                        insert_play_next_shuffle_index(&mut self.shuffle_order, old_len, cur, at);
                }
            } else if self.queue.is_empty() {
                self.queue.push(track);
                self.queue_index = Some(0);
                if self.shuffle_on {
                    self.shuffle_order = vec![0];
                    self.shuffle_cursor = 0;
                }
            } else {
                let old_len = self.queue.len();
                self.queue.insert(0, track);
                if self.shuffle_on {
                    if self.shuffle_order.len() == old_len {
                        for index in self.shuffle_order.iter_mut() {
                            *index += 1;
                        }
                        self.shuffle_order.insert(0, 0);
                        self.shuffle_cursor = 0;
                    } else {
                        self.rebuild_shuffle_order(0);
                    }
                }
            }
        } else {
            // Explicit Add appends an occurrence, even if the song is already playing.
            let old_len = self.queue.len();
            self.queue.push(track);
            if self.shuffle_on && !append_shuffle_index(&mut self.shuffle_order, old_len, old_len) {
                let cur = self.queue_index.unwrap_or(0);
                self.rebuild_shuffle_order(cur);
            }
        }
        self.refresh_queue(ui);
        self.persist_queue_state();
        ui.set_status_text(self.tr(if play_next { "will_play_next" } else { "added_to_queue" }).into());
    }

    fn begin_refresh_home(&mut self, ui: &AppWindow) {
        ui.set_home_refreshing(true);
        ui.set_home_scroll_y(0.0);
        ui.set_home_chip_id("".into());
        ui.set_home_shortcut_id("".into());
        self.home_more_seq = self.home_more_seq.wrapping_add(1);
        self.home_loading_more = false;
        self.home_more_failed = false;
        self.reset_home_overlay(ui);
        // Pull-to-refresh / refresh button must bypass the short Home TTL cache.
        self.catalog.invalidate_home_cache();
        self.fetch_home(ui);
        self.fetch_genres(ui);
        self.fetch_account_mixes(ui);
        self.spawn_library_sync();
        if self.settings.content.keep_youtube_playlist_offline {
            let _ = self.store.retry_failed_offline_tracks(unix_now());
            self.request_offline_playlist_sync(ui);
        }
    }

    fn fetch_account_mixes(&mut self, ui: &AppWindow) {
        if !self.account_has_cookie() {
            self.mixes_seq = self.mixes_seq.wrapping_add(1);
            self.set_card_list(ListRef::AccountMixes, &[], COVER_SIZE);
            ui.set_account_mixes(model_rc(Vec::<CardItem>::new()));
            return;
        }
        self.mixes_seq = self.mixes_seq.wrapping_add(1);
        let seq = self.mixes_seq;
        // Never keep the previous account's mixes visible while the new cookie
        // is being queried or if that request fails.
        self.set_card_list(ListRef::AccountMixes, &[], COVER_SIZE);
        ui.set_account_mixes(model_rc(Vec::<CardItem>::new()));
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            let result = catalog.account_mixes().await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::AccountMixes { seq, result });
        });
    }

    fn home_overlay_active(&self) -> bool {
        !self.home_overlay_kind.is_empty()
    }

    fn clear_home_overlay_rows(&mut self) {
        for i in 0..MAX_HOME_ROWS {
            self.home_overlay_row_titles[i].clear();
            self.set_card_list(ListRef::OverlayRow(i), &[], COVER_SIZE);
        }
    }

    fn set_home_overlay_sections(&mut self, sections: &[aira_core::HomeSection]) {
        self.clear_home_overlay_rows();
        for i in 0..MAX_HOME_ROWS {
            let section = sections.get(i);
            let title = section.map(|s| s.title.clone()).unwrap_or_default();
            let cards = section.map(|s| s.cards.clone()).unwrap_or_default();
            self.home_overlay_row_titles[i] = title;
            self.set_card_list(ListRef::OverlayRow(i), &cards, COVER_SIZE);
        }
    }

    fn set_home_overlay_genre_sections(
        &mut self,
        sections: &[aira_core::models::GenreSection],
    ) {
        self.clear_home_overlay_rows();
        for i in 0..MAX_HOME_ROWS {
            let section = sections.get(i);
            let title = section.map(|s| s.title.clone()).unwrap_or_default();
            let cards = section.map(|s| s.cards.clone()).unwrap_or_default();
            self.home_overlay_row_titles[i] = title;
            self.set_card_list(ListRef::OverlayRow(i), &cards, COVER_SIZE);
        }
    }

    /// Leave the in-place Home genre/shortcut feed and publish the cached base Home again.
    fn reset_home_overlay(&mut self, ui: &AppWindow) {
        self.home_view_seq = self.home_view_seq.wrapping_add(1);
        self.home_overlay_kind.clear();
        self.home_overlay_title.clear();
        self.home_overlay_loading = false;
        self.home_overlay_shortcuts.clear();
        self.clear_home_overlay_rows();
        self.genre_mix_id = None;
        self.genre_mix_seq = self.genre_mix_seq.wrapping_add(1);
        self.genre_mix_loading = false;
        ui.set_genre_mix_loading(false);
        ui.set_is_loading(false);
        sync_home_rows_ui(ui, self);
    }

    /// Filter Home in place for a genre/mood chip. The Home header, title and chip row stay
    /// mounted; only the feed body switches to a loading skeleton and then the genre shelves.
    fn begin_home_genre_view(&mut self, ui: &AppWindow, id: &str) {
        self.home_view_seq = self.home_view_seq.wrapping_add(1);
        let seq = self.home_view_seq;
        self.genre_mix_seq = self.genre_mix_seq.wrapping_add(1);
        self.genre_mix_loading = false;
        ui.set_genre_mix_loading(false);
        self.genre_mix_id = None;
        self.home_overlay_kind = "genre".into();
        self.home_overlay_title = self
            .all_genres
            .iter()
            .find(|g| g.id == id)
            .map(|g| g.name.clone())
            .unwrap_or_default();
        self.home_overlay_loading = true;
        self.home_overlay_shortcuts.clear();
        self.clear_home_overlay_rows();
        sync_home_rows_ui(ui, self);
        ui.set_is_loading(true);
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        let id = id.to_string();
        self.runtime.spawn(async move {
            let result = catalog.genre_page(&id).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::GenrePage { seq, result });
        });
    }

    /// Filter Home in place for an Explore shortcut (New releases, Charts, moods grid ...).
    fn begin_home_browse_view(&mut self, ui: &AppWindow, shortcut: &ExploreShortcut) {
        self.home_view_seq = self.home_view_seq.wrapping_add(1);
        let seq = self.home_view_seq;
        self.genre_mix_seq = self.genre_mix_seq.wrapping_add(1);
        self.genre_mix_loading = false;
        ui.set_genre_mix_loading(false);
        self.genre_mix_id = None;
        self.home_overlay_kind = "browse".into();
        self.home_overlay_title = shortcut.title.clone();
        self.home_overlay_loading = true;
        self.home_overlay_shortcuts.clear();
        self.clear_home_overlay_rows();
        sync_home_rows_ui(ui, self);
        ui.set_is_loading(true);
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        let browse_id = shortcut.browse_id.clone();
        let params = shortcut.params.clone();
        self.runtime.spawn(async move {
            let result = catalog
                .explore_browse(&browse_id, params.as_deref())
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::HomeBrowse { seq, result });
        });
    }

    fn select_home_shortcut(&mut self, ui: &AppWindow, id: &str) {
        let shortcut = if let Some(rest) = id.strip_prefix("overlay-") {
            rest.parse::<usize>()
                .ok()
                .and_then(|i| self.home_overlay_shortcuts.get(i).cloned())
        } else if id.starts_with("s:") {
            self.home_shortcuts
                .iter()
                .find(|s| Self::shortcut_chip_id(s) == id)
                .cloned()
        } else {
            id.trim()
                .parse::<usize>()
                .ok()
                .and_then(|i| self.home_shortcuts.get(i).cloned())
        };
        let Some(shortcut) = shortcut else { return };
        ui.set_home_scroll_y(0.0);
        ui.set_home_chip_id(id.to_string().into());
        ui.set_home_shortcut_id(id.to_string().into());
        if shortcut.browse_id == "FEmusic_moods_and_genres_category" {
            if let Some(params) = shortcut.params.clone() {
                ui.set_home_shortcut_id("".into());
                ui.set_home_chip_id(params.clone().into());
                self.begin_home_genre_view(ui, &params);
                return;
            }
        }
        self.begin_home_browse_view(ui, &shortcut);
    }

    fn load_more_home(&mut self, ui: &AppWindow, retry: bool) {
        if self.home_loading_more || self.home_overlay_active()
            || ui.get_home_refreshing() || ui.get_is_loading()
            || (self.home_more_failed && !retry)
        {
            return;
        }
        let Some(token) = self.home_continuation.clone() else {
            return;
        };
        if self.home_loaded_tokens.contains(&token) {
            self.home_continuation = None;
            sync_home_rows_ui(ui, self);
            return;
        }
        self.home_more_seq = self.home_more_seq.wrapping_add(1);
        let seq = self.home_more_seq;
        self.home_loading_more = true;
        self.home_more_failed = false;
        sync_home_rows_ui(ui, self);
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            let result = catalog
                .home_continuation(&token)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::HomeMore { seq, result });
        });
    }

    fn spawn_library_sync(&mut self) {
        if !self.account_has_cookie() {
            return;
        }
        self.spawn_outbox_flush(true);
    }

    fn begin_refresh_library(&mut self, ui: &AppWindow) {
        if !self.settings.account.cookie.trim().is_empty() {
            self.spawn_library_sync();
        }
        if self.settings.content.keep_youtube_playlist_offline {
            let _ = self.store.retry_failed_offline_tracks(unix_now());
            self.request_offline_playlist_sync(ui);
        }
        self.fetch_account_mixes(ui);
        self.refresh_library(ui);
        self.refresh_local_playlists(ui);
        self.update_offline_playlist_status(ui);
        self.library_refresh_at = Some(Instant::now());
        ui.set_library_scroll_y(0.0);
        ui.set_library_refreshing(true);
    }

    fn fetch_home(&self, ui: &AppWindow) {
        ui.set_is_loading(true);
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            let result = catalog.home().await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::Home(result));
        });
    }

    fn fetch_genres(&self, _ui: &AppWindow) {
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            let result = catalog.genres().await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::Genres(result));
        });
    }

    fn refresh_search_history(&self, ui: &AppWindow) {
        let hist = self.store.search_history(30).unwrap_or_default();
        let items: Vec<slint::SharedString> = hist.into_iter().map(Into::into).collect();
        ui.set_search_history(model_rc(items));
    }

    fn cover_for(
        cache: &mut ImageCache,
        requested: &mut HashSet<String>,
        queue: &Arc<ImageQueue>,
        url: Option<&str>,
        size: u32,
    ) -> (Image, Option<String>) {
        Self::cover_for_ex(
            cache,
            requested,
            queue,
            url,
            size,
            ImageRequestKind::Cover { priority: 2 },
        )
    }

    fn cover_for_priority(
        cache: &mut ImageCache,
        requested: &mut HashSet<String>,
        queue: &Arc<ImageQueue>,
        url: Option<&str>,
        size: u32,
        priority: u8,
    ) -> (Image, Option<String>) {
        Self::cover_for_ex(
            cache,
            requested,
            queue,
            url,
            size,
            ImageRequestKind::Cover { priority },
        )
    }

    fn cover_for_avatar(
        cache: &mut ImageCache,
        requested: &mut HashSet<String>,
        queue: &Arc<ImageQueue>,
        url: Option<&str>,
        size: u32,
        cookie: Option<&str>,
    ) -> (Image, Option<String>) {
        Self::cover_for_ex(
            cache,
            requested,
            queue,
            url,
            size,
            ImageRequestKind::Avatar { cookie },
        )
    }

    fn cover_for_ex(
        cache: &mut ImageCache,
        requested: &mut HashSet<String>,
        queue: &Arc<ImageQueue>,
        url: Option<&str>,
        size: u32,
        kind: ImageRequestKind<'_>,
    ) -> (Image, Option<String>) {
        let (avatar, cookie, priority) = match kind {
            ImageRequestKind::Cover { priority } => (false, None, priority),
            ImageRequestKind::Avatar { cookie } => (true, cookie, 1),
        };
        let normalized = match url {
            Some(raw) if avatar => ratings::clean_avatar_url(raw).unwrap_or_default(),
            Some(raw) => raw.trim().to_string(),
            None => String::new(),
        };
        if normalized.is_empty() {
            return (Image::default(), None);
        }
        let key = if avatar {
            format!("avatar:{size}:{normalized}")
        } else {
            format!("{size}:false:{normalized}")
        };
        if let Some(img) = cache.get(&key) {
            return (img.clone(), Some(key));
        }
        if requested.insert(key.clone()) {
            let primary = sized_url(&normalized, size);
            let fallback_url = if primary != normalized {
                Some(normalized.clone())
            } else {
                None
            };
            queue.push(ImageJob {
                key: key.clone(),
                url: primary,
                fallback_url,
                size,
                avatar,
                cookie: if avatar {
                    cookie
                        .map(str::trim)
                        .filter(|c| !c.is_empty())
                        .map(str::to_string)
                } else {
                    None
                },
                priority,
            });
        }
        (Image::default(), Some(key))
    }

    /// Artist text that is clickable on a card subtitle. Track cards carry the real artists string;
    /// album cards show "Artist" or "Artist • Year" in the subtitle, so strip metadata suffixes and
    /// ignore generic type labels. Playlists and artist cards do not display an author line.
    fn card_artist_text(card: &Card) -> String {
        if let Some(track) = &card.track {
            let raw = track.artists.trim();
            return raw
                .split(['•', '·'])
                .next()
                .unwrap_or(raw)
                .trim()
                .to_string();
        }
        if card.kind == CardKind::Album {
            let head = card.subtitle.split(" • ").next().unwrap_or("").trim();
            if !head.is_empty()
                && !head.starts_with('•')
                && !head.eq_ignore_ascii_case("album")
                && head != "Альбом"
            {
                return head.to_string();
            }
        }
        if card.kind == CardKind::Artist {
            return card.title.trim().to_string();
        }
        String::new()
    }

    /// Look up a cover already present in the decoded cache without enqueueing a fetch.
    /// The virtualized queue uses this when rebuilding its model so cached artwork appears
    /// immediately and missing rows are left to the viewport-range hydration pass.
    fn cover_cached_only(
        cache: &mut ImageCache,
        url: Option<&str>,
        size: u32,
    ) -> (Image, Option<String>) {
        let normalized = url.map(str::trim).filter(|s| !s.is_empty());
        let Some(normalized) = normalized else {
            return (Image::default(), None);
        };
        let key = format!("{size}:false:{normalized}");
        if let Some(img) = cache.get(&key) {
            (img.clone(), Some(key))
        } else {
            (Image::default(), None)
        }
    }

    fn build_cards(
        &mut self,
        cards: &[Card],
        size: u32,
        ratings: &HashMap<String, LikeStatus>,
        cover_mode: CoverFetch,
    ) -> (Vec<CardItem>, Vec<Option<String>>) {
        let mut items = Vec::with_capacity(cards.len());
        let mut keys = Vec::with_capacity(cards.len());
        for card in cards {
            let (cover, key) = match cover_mode {
                CoverFetch::Request => Self::cover_for(
                    &mut self.image_cache,
                    &mut self.requested_images,
                    &self.image_tx,
                    card.thumbnail.as_deref(),
                    size,
                ),
                CoverFetch::CacheOnly => Self::cover_cached_only(
                    &mut self.image_cache,
                    card.thumbnail.as_deref(),
                    size,
                ),
                CoverFetch::None => (Image::default(), None),
            };
            keys.push(key);
            let (liked, disliked) = if card.kind == CardKind::Track {
                rating_flags_from_map(ratings, &card.id)
            } else {
                (false, false)
            };
            items.push(CardItem {
                id: card.key.clone().into(),
                title: card.title.clone().into(),
                subtitle: card.subtitle.clone().into(),
                artists: Self::card_artist_text(card).into(),
                cover,
                is_round: card.round,
                liked,
                disliked,
            });
        }
        (items, keys)
    }

    fn set_card_list(&mut self, which: ListRef, cards: &[Card], size: u32) {
        let ratings = self.store.all_ratings().unwrap_or_default();
        self.set_card_list_with_ratings(which, cards, size, &ratings);
    }

    fn set_card_list_with_ratings(
        &mut self,
        which: ListRef,
        cards: &[Card],
        size: u32,
        ratings: &HashMap<String, LikeStatus>,
    ) {
        // Only the currently visible page/tab/overlay requests and retains decoded artwork.
        // Hidden library tabs, queue rows and search/detail lists keep lightweight entries and
        // re-request covers when their surface becomes visible.
        let fetch_covers = list_is_active_for(
            which,
            &self.current_page,
            &self.last_ui_library_tab,
            self.last_ui_now_visible,
        );
        // Queue rows are virtualized: building the full list must never enqueue artwork for
        // all 600+ entries. Apply cached covers synchronously (no placeholder flash) and let
        // the visible range hydration pass request only viewport+overscan artwork.
        // Detail rows use the same cache-first build and are hydrated explicitly right after
        // every detail list rebuild (cover art + first rows at high priority).
        let cover_mode = if matches!(which, ListRef::Queue | ListRef::DetailTracks) {
            if fetch_covers {
                CoverFetch::CacheOnly
            } else {
                CoverFetch::None
            }
        } else if fetch_covers {
            CoverFetch::Request
        } else {
            CoverFetch::None
        };
        let (items, keys) = self.build_cards(cards, size, ratings, cover_mode);
        let target = match which {
            ListRef::Quick => &mut self.quick,
            ListRef::Row(i) if i < self.rows.len() => &mut self.rows[i],
            ListRef::OverlayRow(i) if i < MAX_HOME_ROWS => &mut self.home_overlay_rows[i],
            ListRef::AccountMixes => &mut self.account_mixes,
            ListRef::Search => &mut self.search,
            ListRef::SearchVideos => &mut self.search_videos,
            ListRef::SearchSuggestions => &mut self.search_suggestions,
            ListRef::SearchAlbums => &mut self.search_albums,
            ListRef::SearchArtists => &mut self.search_artists,
            ListRef::SearchPlaylists => &mut self.search_playlists,
            ListRef::Liked => &mut self.liked,
            ListRef::Disliked => &mut self.disliked,
            ListRef::Recent => &mut self.recent,
            ListRef::FollowedArtists => &mut self.followed_artists,
            ListRef::SavedAlbums => &mut self.saved_albums,
            ListRef::SavedPlaylists => &mut self.saved_playlists,
            ListRef::SavedTracks => &mut self.saved_tracks,
            ListRef::DownloadedTracks => &mut self.downloaded_tracks,
            ListRef::Queue => &mut self.queue_list,
            ListRef::LocalPlaylists => &mut self.local_playlists,
            ListRef::LocalMix => &mut self.local_mix,
            ListRef::MoreAlbums => &mut self.more_albums,
            ListRef::DetailTracks => &mut self.detail_tracks,
            ListRef::DetailCards(i) if i < 5 => &mut self.detail_cards[i],
            ListRef::StatsArtists => &mut self.stats_artists,
            ListRef::StatsAlbums => &mut self.stats_albums,
            ListRef::StatsTracks => &mut self.stats_tracks,
            _ => return,
        };
        target.set_cards(cards.to_vec(), items, keys, size);
    }

    fn set_track_list(&mut self, which: ListRef, tracks: &[Track], size: u32) {
        let ratings = self.store.all_ratings().unwrap_or_default();
        self.set_track_list_with_ratings(which, tracks, size, &ratings);
    }

    fn set_track_list_with_ratings(
        &mut self,
        which: ListRef,
        tracks: &[Track],
        size: u32,
        ratings: &HashMap<String, LikeStatus>,
    ) {
        let cards: Vec<Card> = tracks.iter().cloned().map(card_from_track).collect();
        self.set_card_list_with_ratings(which, &cards, size, ratings);
    }

    /// (Re)build the local "For you" mix from local play history and show it on the
    /// dedicated Local mix screen (old LocalMixScreen / LocalMixViewModel).
    fn refresh_local_mix(&mut self, ui: &AppWindow) {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1);
        let mix = generate_local_mix(&self.store, seed, 25);
        self.set_track_list(ListRef::LocalMix, &mix, ROW_COVER_SIZE);
        if mix.is_empty() {
            ui.set_status_text(self.tr("local_mix_not_enough_history").into());
        }
    }

    fn open_local_mix(&mut self, ui: &AppWindow) {
        if self.current_page != "local-mix" {
            self.page_stack.push(self.current_page.clone());
        }
        self.forward_stack.clear();
        self.current_page = "local-mix".into();
        self.refresh_local_mix(ui);
        ui.set_active_page("local-mix".into());
    }

    fn open_more_albums(&mut self, ui: &AppWindow, section: &str) {
        let Some(artist_id) = self.detail_artist_id.clone() else { return };
        let (kind_key, preview) = match section {
            "tracks" => ("track", self.detail_tracks.entries.clone()),
            "a" | "b" | "c" | "d" | "e" => {
                let i = (section.as_bytes()[0] - b'a') as usize;
                (self.artist_shelves[i], self.detail_cards[i].entries.clone())
            }
            _ => return,
        };
        if kind_key.is_empty() || self.current_page != "detail" { return; }
        self.more_albums_seq = self.more_albums_seq.wrapping_add(1);
        let seq = self.more_albums_seq;
        self.page_stack.push(self.current_page.clone());
        self.forward_stack.clear();
        self.current_page = "more-albums".into();
        let label = self.tr(&format!("artist_{kind_key}"));
        ui.set_more_albums_title(format!("{} · {label}", ui.get_detail_title()).into());
        ui.set_more_albums_error("".into());
        self.set_card_list(ListRef::MoreAlbums, &preview, COVER_SIZE);
        ui.set_artist_section_loading(true);
        ui.set_active_page("more-albums".into());

        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        let rt = self.runtime.clone();
        let kind_req = kind_key.to_string();
        rt.spawn(async move {
            let result = catalog
                .album_more(&artist_id, &kind_req)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::MoreAlbums { seq, result });
        });
    }

    /// Build a shuffled queue from the current mood/genre page's curated playlists
    /// (old MoodViewModel.playGenreMix / MoodScreen shuffle action).
    fn start_genre_mix(&mut self, ui: &AppWindow) {
        if self.genre_mix_loading {
            return;
        }
        let Some(genre_id) = self.genre_mix_id.clone() else {
            return;
        };
        self.genre_mix_loading = true;
        self.genre_mix_seq = self.genre_mix_seq.wrapping_add(1);
        let seq = self.genre_mix_seq;
        ui.set_genre_mix_loading(true);
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64 | 1)
            .unwrap_or(1);
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        let rt = self.runtime.clone();
        rt.spawn(async move {
            let result = generate_genre_mix(&catalog, &genre_id, seed, 40)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::GenreMix { seq, result });
        });
    }

    fn refresh_library(&mut self, ui: &AppWindow) {
        let lists = load_library_track_lists(&self.store);
        let ratings = self.store.all_ratings().unwrap_or_default();
        self.set_track_list_with_ratings(
            ListRef::Liked,
            &lists.liked,
            ROW_COVER_SIZE,
            &ratings,
        );
        self.set_track_list_with_ratings(
            ListRef::Disliked,
            &lists.disliked,
            ROW_COVER_SIZE,
            &ratings,
        );
        self.set_track_list_with_ratings(
            ListRef::Recent,
            &lists.recent,
            ROW_COVER_SIZE,
            &ratings,
        );
        self.set_track_list_with_ratings(
            ListRef::DownloadedTracks,
            &lists.downloaded,
            ROW_COVER_SIZE,
            &ratings,
        );
        let followed: Vec<Card> = self
            .store
            .followed_artists(i64::MAX)
            .unwrap_or_default()
            .into_iter()
            .map(|artist| Card {
                key: format!("artist:{}", artist.id),
                kind: CardKind::Artist,
                id: artist.id,
                title: artist.name,
                subtitle: localization::host_text(&self.settings.content.language, "artist_label").into(),
                thumbnail: artist.thumbnail,
                round: true,
                track: None,
                playlist_id: None,
            })
            .collect();
        self.set_card_list_with_ratings(
            ListRef::FollowedArtists,
            &followed,
            COVER_SIZE,
            &ratings,
        );
        let saved_albums = self.store.saved_albums(i64::MAX).unwrap_or_default();
        let saved_playlists = self.store.saved_playlists(i64::MAX).unwrap_or_default();
        self.set_card_list_with_ratings(
            ListRef::SavedAlbums,
            &saved_albums,
            COVER_SIZE,
            &ratings,
        );
        self.set_card_list_with_ratings(
            ListRef::SavedPlaylists,
            &saved_playlists,
            COVER_SIZE,
            &ratings,
        );
        self.set_track_list_with_ratings(
            ListRef::SavedTracks,
            &lists.saved_tracks,
            ROW_COVER_SIZE,
            &ratings,
        );
        // Statistics are only rendered on the Statistics page or Library tabs.
        // Building 5000-row analytics during Home/settings/detail refreshes is wasted work.
        let stats_visible = self.current_page == "statistics" || self.current_page == "library";
        if stats_visible {
            self.refresh_statistics(ui);
        }
    }

    fn refresh_local_playlists(&mut self, _ui: &AppWindow) {
        let lists: Vec<LocalPlaylistSummary> = sort_local_playlists(
            self.store.local_playlists().unwrap_or_default(),
            self.settings.content.local_playlist_filter,
        );
        let cards: Vec<Card> = lists
            .iter()
            .map(|p| Card {
                key: format!("local:{}", p.id),
                kind: CardKind::Playlist,
                id: p.id.to_string(),
                title: p.name.clone(),
                subtitle: localization::host_format(
                    &self.settings.content.language,
                    "local_playlist_subtitle",
                    &[&localization::track_count(&self.settings.content.language, p.track_count as usize)],
                )
                .into(),
            thumbnail: p.thumbnail.clone(),
                round: false,
                track: None,
                playlist_id: None,
            })
            .collect();
        self.set_card_list(ListRef::LocalPlaylists, &cards, ROW_COVER_SIZE);
    }

    fn total_cache_bytes(&self) -> u64 {
        self.lyrics_cache_bytes
            .saturating_add(self.image_cache.bytes() as u64)
    }

    fn sync_cache_ui(&self, ui: &AppWindow) {
        ui.set_cache_size_label(format_cache_bytes(self.total_cache_bytes()).into());
        ui.set_cache_limit_label(cache_limit_label(self.settings.storage.max_song_cache_size_mb).into());
    }

    fn clear_image_cache(&mut self) {
        self.image_cache.clear();
        self.requested_images.clear();
    }

    fn evict_image_cache_lru(&mut self, limit_bytes: usize) -> usize {
        let evicted = self
            .image_cache
            .evict_to_limits(IMAGE_CACHE_MAX_ENTRIES, limit_bytes);
        for key in &evicted {
            self.requested_images.remove(key);
        }
        evicted.len()
    }

    /// Apply `storage.max_song_cache_size_mb` as a budget for the desktop's local caches
    /// (lyrics cache + decoded artwork). `<= 0` means unlimited.
    fn enforce_cache_limit(&mut self, ui: &AppWindow) {
        let limit_mb = self.settings.storage.max_song_cache_size_mb;
        if limit_mb > 0 {
            let limit_bytes = (limit_mb as u64).saturating_mul(1024 * 1024);
            if self.total_cache_bytes() > limit_bytes {
                let _ = self.store.clear_lyrics_cache();
                self.lyrics_cache_bytes = 0;
                let remaining_limit = limit_bytes.min(usize::MAX as u64) as usize;
                // Trim least-recently-used artwork instead of wiping every visible cover.
                // Current now-playing/detail widgets keep their already displayed image.
                self.evict_image_cache_lru(remaining_limit);
            }
        }
        self.sync_cache_ui(ui);
    }

    fn clear_local_caches(&mut self, ui: &AppWindow) {
        let freed = self.total_cache_bytes();
        let _ = self.store.clear_lyrics_cache();
        self.lyrics_cache_bytes = 0;
        self.clear_image_cache();
        ui.set_now_cover(Image::default());
        self.request_now_images(ui);
        self.sync_cache_ui(ui);
        ui.set_status_text(format!("Cache cleared ({})", format_cache_bytes(freed)).into());
    }

    /// Seed the multi-account table from the legacy single `settings.account` on first run.
    fn ensure_account_migrated(&mut self) {
        if !self.store.google_accounts().unwrap_or_default().is_empty() {
            return;
        }
        if !self.settings.account.logged_in {
            return;
        }
        let cookie = self.settings.account.cookie.trim();
        let name = self.settings.account.account_name.trim();
        if cookie.is_empty() && name.is_empty() {
            return;
        }
        let account = GoogleAccount {
            email: account_key_from_settings(&self.settings),
            name: name.to_string(),
            thumbnail_url: self.settings.account.account_thumb_url.clone(),
            cookie: cookie.to_string(),
            page_id: self.settings.account.page_id.clone(),
            is_used: true,
            added_at: unix_now(),
        };
        if let Err(e) = self.store.save_google_account(&account) {
            eprintln!("[account] migrate single account: {e:#}");
        }
    }

    fn request_account_avatar(&mut self, ui: &AppWindow) {
        let url = ratings::clean_avatar_url(&self.settings.account.account_thumb_url);
        let cookie = if self.settings.account.logged_in {
            Some(self.settings.account.cookie.as_str())
        } else {
            None
        };
        let (image, key) = Self::cover_for_avatar(
            &mut self.image_cache,
            &mut self.requested_images,
            &self.image_tx,
            url.as_deref(),
            96,
            cookie,
        );
        self.account_thumb_key = key;
        let had_avatar = ui.get_account_thumb().size().width > 0;
        if image.size().width > 0 || self.account_thumb_key.is_none() || !had_avatar {
            ui.set_account_thumb(image);
        }
    }

    fn refresh_accounts_ui(&mut self, ui: &AppWindow) {
        let accounts = self.store.google_accounts().unwrap_or_default();
        let mut items = Vec::with_capacity(accounts.len());
        let mut keys = Vec::with_capacity(accounts.len());
        for acc in &accounts {
            let url = ratings::clean_avatar_url(&acc.thumbnail_url);
            let cookie = if acc.cookie.trim().is_empty() {
                None
            } else {
                Some(acc.cookie.as_str())
            };
            let (thumb, key) = Self::cover_for_avatar(
                &mut self.image_cache,
                &mut self.requested_images,
                &self.image_tx,
                url.as_deref(),
                96,
                cookie,
            );
            keys.push(key);
            items.push(AccountItem {
                id: acc.email.clone().into(),
                name: acc.name.clone().into(),
                email: acc.email.clone().into(),
                initials: account_initials(&acc.name, &acc.email).into(),
                thumb,
                is_used: acc.is_used,
            });
        }
        self.accounts.set_entries(accounts, items, keys);
        ui.set_account_items(ModelRc::from(self.accounts.model.clone()));
    }

    fn sync_account_ui(&mut self, ui: &AppWindow) {
        self.request_account_avatar(ui);
        self.refresh_accounts_ui(ui);
    }

    /// Start an async profile refresh and drop stale responses with a sequence guard.
    fn spawn_account_profile_refresh(&mut self, apply_cookie_to_catalog: bool) {
        self.profile_seq = self.profile_seq.wrapping_add(1);
        let seq = self.profile_seq;
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        let cookie = self.settings.account.cookie.trim().to_string();
        self.runtime.spawn(async move {
            if apply_cookie_to_catalog && !cookie.is_empty() {
                let _ = catalog.set_auth_cookie(&cookie).await;
            }
            let profile = fetch_account_profile(&catalog, &cookie).await;
            let _ = tx.send(UiEvent::AccountProfile {
                seq,
                result: profile,
            });
        });
    }

    fn apply_fetched_account_profile(&mut self, ui: &AppWindow, fetched: FetchedAccountProfile) {
        let primary = fetched.primary.clone();
        if !primary.name.trim().is_empty() {
            self.settings.account.account_name = primary.name.clone();
        }
        if let Some(thumb) = primary
            .thumb
            .as_deref()
            .and_then(ratings::clean_avatar_url)
        {
            self.settings.account.account_thumb_url = thumb;
        }
        if let Some(page_id) = primary
            .page_id
            .clone()
            .filter(|p| !p.trim().is_empty())
        {
            self.settings.account.page_id = page_id;
        }
        self.catalog
            .set_page_id_override(&self.settings.account.page_id);
        let cookie = self.settings.account.cookie.trim().to_string();
        if self.settings.account.logged_in && !cookie.is_empty() {
            let primary_key = google_account_key(&primary);
            let existing: HashMap<String, GoogleAccount> = self
                .store
                .google_accounts()
                .unwrap_or_default()
                .into_iter()
                .map(|acc| (acc.email.clone(), acc))
                .collect();
            let fetched_keys: HashSet<String> = fetched
                .accounts
                .iter()
                .map(google_account_key)
                .chain(std::iter::once(primary_key.clone()))
                .collect();
            // Drop a placeholder row created by legacy migration when the real identity differs.
            for acc in existing.values() {
                if acc.email == primary_key || fetched_keys.contains(&acc.email) {
                    continue;
                }
                let same_page = primary
                    .page_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(|p| acc.page_id == p)
                    .unwrap_or(false);
                let same_name_cookie = acc.name == primary.name && acc.cookie == cookie;
                if same_page || same_name_cookie {
                    let _ = self.store.remove_google_account(&acc.email);
                }
            }
            if self.settings.account.account_thumb_url.trim().is_empty() {
                if let Some(prev_thumb) = existing
                    .get(&primary_key)
                    .map(|acc| acc.thumbnail_url.trim())
                    .filter(|thumb| !thumb.is_empty())
                {
                    self.settings.account.account_thumb_url = prev_thumb.to_string();
                }
            }
            let mut accounts = fetched.accounts.clone();
            if accounts.is_empty() {
                accounts.push(primary.clone());
            }
            let now = unix_now();
            for info in accounts {
                let key = google_account_key(&info);
                if key.is_empty() {
                    continue;
                }
                let prev = existing.get(&key);
                let thumbnail_url = info
                    .thumb
                    .as_deref()
                    .and_then(ratings::clean_avatar_url)
                    .or_else(|| {
                        prev.map(|acc| acc.thumbnail_url.trim())
                            .filter(|thumb| !thumb.is_empty())
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                let name = if info.name.trim().is_empty() {
                    prev.map(|acc| acc.name.clone()).unwrap_or_default()
                } else {
                    info.name.clone()
                };
                let page_id = info
                    .page_id
                    .clone()
                    .filter(|p| !p.trim().is_empty())
                    .or_else(|| prev.map(|acc| acc.page_id.clone()))
                    .unwrap_or_default();
                let account = GoogleAccount {
                    email: key.clone(),
                    name,
                    thumbnail_url,
                    cookie: cookie.clone(),
                    page_id,
                    is_used: key == primary_key,
                    added_at: prev.map(|acc| acc.added_at).unwrap_or(now),
                };
                if let Err(e) = self.store.save_google_account(&account) {
                    eprintln!("[account] save profile: {e:#}");
                }
            }
            let _ = self.store.set_used_google_account(Some(&primary_key));
        }
        let _ = self.settings.save(&self.store);
        sync_settings_to_ui(ui, &self.settings);
        self.sync_account_ui(ui);
    }

    fn switch_account(&mut self, ui: &AppWindow, email: &str) {
        let Some(acc) = self
            .store
            .google_accounts()
            .unwrap_or_default()
            .into_iter()
            .find(|a| a.email == email)
        else {
            ui.set_status_text("Account not found".into());
            return;
        };
        let _ = self.store.set_used_google_account(Some(&acc.email));
        // Pending writes belong to the previous account and must never leak into the new one.
        let _ = self.store.clear_remote_writes(None);
        let _ = self.store.clear_playlist_sync_data();
        self.outbox_flushing = false;
        self.pending_sync_after_outbox = false;
        self.playlist_sync_flushing = false;
        self.playlist_sync_pending = false;
        self.settings.account.logged_in = true;
        self.reset_watch_account();
        self.settings.account.cookie = acc.cookie.clone();
        self.settings.account.page_id = acc.page_id.clone();
        self.settings.account.account_name = acc.name.clone();
        self.settings.account.account_thumb_url =
            ratings::clean_avatar_url(&acc.thumbnail_url).unwrap_or_default();
        let _ = self.settings.save(&self.store);
        self.catalog.prime_auth_cookie(&acc.cookie);
        self.catalog.set_page_id_override(&acc.page_id);
        sync_settings_to_ui(ui, &self.settings);
        ui.set_show_account_dialog(false);
        self.sync_account_ui(ui);
        self.refresh_library(ui);
        self.fetch_home(ui);
        self.fetch_genres(ui);
        self.fetch_account_mixes(ui);
        self.spawn_library_sync();
        if let Some(track) = self.current_track.clone() {
            self.request_remote_rating(&track);
        }
        self.spawn_account_profile_refresh(true);
        ui.set_status_text(format!("Switched account: {}", acc.name).into());
    }

    fn switch_to_guest(&mut self, ui: &AppWindow) {
        self.reset_watch_account();
        self.profile_seq = self.profile_seq.wrapping_add(1);
        let _ = self.store.set_used_google_account(None);
        let _ = self.store.clear_remote_writes(None);
        let _ = self.store.clear_playlist_sync_data();
        self.outbox_flushing = false;
        self.pending_sync_after_outbox = false;
        self.playlist_sync_flushing = false;
        self.playlist_sync_pending = false;
        self.settings.account.logged_in = false;
        self.settings.account.cookie.clear();
        self.settings.account.page_id.clear();
        self.settings.account.data_sync_id.clear();
        self.settings.account.visitor_data.clear();
        self.settings.account.account_name.clear();
        self.settings.account.account_thumb_url.clear();
        let _ = self.settings.save(&self.store);
        self.catalog.prime_auth_cookie("");
        self.catalog.set_page_id_override("");
        let catalog = self.catalog.clone();
        self.runtime.spawn(async move {
            let _ = catalog.auth_logout().await;
        });
        sync_settings_to_ui(ui, &self.settings);
        ui.set_show_account_dialog(false);
        self.sync_account_ui(ui);
        self.refresh_library(ui);
        self.fetch_home(ui);
        self.fetch_account_mixes(ui);
        ui.set_status_text("Signed in as guest".into());
    }

    fn queue_snapshot(&self) -> Option<PlaybackQueueState> {
        if self.queue.is_empty() {
            None
        } else {
            Some(PlaybackQueueState {
                queue: self.queue.clone(),
                index: self.queue_index,
                position_secs: self.current_time,
                shuffle: self.shuffle_on,
                repeat_mode: self.repeat_mode.clone(),
                playlist_id: self.queue_playlist_id.clone(),
                continuation: self.queue_continuation.clone(),
                context_title: self.queue_context.clone(),
                allow_disliked: self.queue_access.allows_disliked(),
            })
        }
    }

    fn maybe_run_auto_backup(&mut self, ui: &AppWindow) {
        let now_ms = unix_now_ms();
        let (enabled, last_ms, frequency, include_downloads, max_files) = {
            let backup = &self.settings.backup;
            (
                backup.auto_backup_enabled,
                backup.auto_backup_last_time_ms,
                backup.auto_backup_frequency,
                backup.backup_downloaded,
                backup.auto_backup_max_files,
            )
        };
        if !auto_backup_due(enabled, last_ms, frequency, now_ms) {
            return;
        }
        // Avoid a 100 ms retry storm if the backup directory is unwritable.
        if self
            .last_auto_backup_attempt
            .map(|at| at.elapsed() < Duration::from_secs(60))
            .unwrap_or(false)
        {
            return;
        }
        self.last_auto_backup_attempt = Some(Instant::now());
        let dir = app_data_dir().join("backups");
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("[backup] auto backup dir: {e:#}");
            return;
        }
        let path = auto_backup_file_path(&dir, now_ms);
        let queue = self.queue_snapshot();
        match create_backup_with_queue_and_downloads(
            &self.store,
            &path,
            queue.as_ref(),
            include_downloads,
        ) {
            Ok(summary) => {
                self.settings.backup.auto_backup_last_time_ms = now_ms;
                let _ = self.settings.save(&self.store);
                let removed = prune_auto_backups(&dir, max_files).unwrap_or(0);
                eprintln!(
                    "[backup] auto backup saved {} ({} bytes, pruned {removed})",
                    path.display(),
                    summary.bytes
                );
                sync_auto_backup_ui(ui, &self.settings);
            }
            Err(e) => eprintln!("[backup] auto backup failed: {e:#}"),
        }
    }

    /// Pushes the playing row index and a queue revision counter to the UI so the Queue tab can
    /// auto-scroll to the current track on open, tab switch, track change and queue updates.
    fn sync_queue_position_ui(&self, ui: &AppWindow) {
        let idx = self
            .queue_index
            .map(|i| i as i32)
            .filter(|&i| i >= 0 && (i as usize) < self.queue.len())
            .unwrap_or(-1);
        ui.set_queue_current_index(idx);
        ui.set_queue_revision(ui.get_queue_revision().wrapping_add(1).max(1));
    }

    fn refresh_queue(&mut self, ui: &AppWindow) {
        let queue = self.queue.clone();
        self.set_track_list(ListRef::Queue, &queue, ROW_COVER_SIZE);
        // The rebuilt model starts with cache-only covers; hydrate the current viewport
        // window on the next tick so visible artwork appears without loading the whole queue.
        self.queue_covers_dirty = true;
        self.sync_queue_position_ui(ui);
    }

    fn request_now_images(&mut self, ui: &AppWindow) {
        let url = self.current_track.as_ref().and_then(|t| t.thumbnail.clone());
        let (cover, cover_key) = Self::cover_for_priority(
            &mut self.image_cache,
            &mut self.requested_images,
            &self.image_tx,
            url.as_deref(),
            NOW_COVER_SIZE,
            0,
        );
        // Keep the previously displayed art while a fresh download is in flight instead of
        // flashing a blank artwork placeholder; clear only when there is no cover URL at all.
        let had_cover = ui.get_now_cover().size().width > 0;
        if cover.size().width > 0 || cover_key.is_none() || !had_cover {
            ui.set_now_cover(cover);
        }
        self.now_cover_key = cover_key;
    }

    fn clear_detail_sections(&mut self, ui: &AppWindow) {
        ui.set_detail_more_tracks(false);
        for i in 0..self.detail_cards.len() {
            self.set_card_list(ListRef::DetailCards(i), &[], COVER_SIZE);
            self.set_shelf_header(ui, i, "", false);
        }
    }

    fn set_shelf_header(&mut self, ui: &AppWindow, i: usize, title: &str, artist: bool) {
        let kind = match title {
            "Albums" => "album",
            "Singles" => "single",
            "Playlists" => "playlist",
            "Similar artists" => "artist",
            "Videos" => "video",
            _ => "",
        };
        self.artist_shelves[i] = if artist { kind } else { "" };
        let more = artist && !kind.is_empty() && self.detail_artist_id.as_deref()
            .is_some_and(|id| self.catalog.artist_has_more(id, kind));
        let label = if artist && !kind.is_empty() {
            self.tr(&format!("artist_{kind}"))
        } else {
            title.to_owned()
        };
        match i {
            0 => {
                ui.set_detail_title_a(label.into());
                ui.set_detail_more_a(more);
            }
            1 => {
                ui.set_detail_title_b(label.into());
                ui.set_detail_more_b(more);
            }
            2 => {
                ui.set_detail_title_c(label.into());
                ui.set_detail_more_c(more);
            }
            3 => {
                ui.set_detail_title_d(label.into());
                ui.set_detail_more_d(more);
            }
            4 => {
                ui.set_detail_title_e(label.into());
                ui.set_detail_more_e(more);
            }
            _ => unreachable!(),
        }
    }

    fn refresh_detail_liked(&self, ui: &AppWindow) {
        let (liked, followed) = if self.detail_local_id.is_some() {
            let tracks: Vec<&Track> = self
                .detail_tracks
                .entries
                .iter()
                .filter_map(|c| c.track.as_ref())
                .collect();
            let liked = !tracks.is_empty() && tracks.iter().all(|t| self.store.is_liked(&t.id));
            (liked, false)
        } else if let Some((kind, id)) = self.detail_request.as_ref() {
            match kind {
                CardKind::Album => (self.store.is_saved_album(id), false),
                CardKind::Playlist => (self.store.is_saved_playlist(id), false),
                CardKind::Artist => {
                    let followed = self.store.is_followed_artist(id);
                    (followed, followed)
                }
                CardKind::Track => (false, false),
            }
        } else {
            let tracks: Vec<&Track> = self
                .detail_tracks
                .entries
                .iter()
                .filter_map(|c| c.track.as_ref())
                .collect();
            let liked = !tracks.is_empty() && tracks.iter().all(|t| self.store.is_liked(&t.id));
            (liked, false)
        };
        ui.set_detail_liked(liked);
        ui.set_detail_followed(followed);
    }

    /// Request detail-row covers immediately: above-the-fold rows at high priority so the
    /// opened album/playlist list paints artwork promptly, the rest at normal priority.
    /// Missing per-track thumbnails fall back to the detail cover URL before this runs.
    fn hydrate_detail_covers(&mut self) {
        let len = self.detail_tracks.entries.len();
        if len == 0 {
            return;
        }
        let urgent = len.min(64);
        self.detail_tracks.hydrate_covers_range(
            &mut self.image_cache,
            &mut self.requested_images,
            &self.image_tx,
            0,
            urgent,
            QUEUE_VISIBLE_COVER_PRIORITY,
        );
        if urgent < len {
            self.detail_tracks.hydrate_covers_range(
                &mut self.image_cache,
                &mut self.requested_images,
                &self.image_tx,
                urgent,
                len,
                2,
            );
        }
    }

    fn apply_detail_page(&mut self, ui: &AppWindow, page: DetailPage) {
        let DetailPage {
            kind,
            id,
            title,
            subtitle,
            description,
            cover,
            mut tracks,
            sections,
            playlist_id,
            continuation,
        } = page;
        // Some album payloads and playlist rows omit artwork. Fall back to the first available
        // track cover so neither the hero nor the track list stays blank.
        let cover = cover
            .filter(|url| !url.trim().is_empty())
            .or_else(|| {
                tracks
                    .iter()
                    .find_map(|t| t.thumbnail.clone().filter(|url| !url.trim().is_empty()))
            });
        if let Some(fallback) = cover.as_deref() {
            for track in &mut tracks {
                if track
                    .thumbnail
                    .as_deref()
                    .map(str::trim)
                    .map(str::is_empty)
                    .unwrap_or(true)
                {
                    track.thumbnail = Some(fallback.to_string());
                }
            }
        }
        self.detail_local_id = None;
        ui.set_local_sync_state("".into());
        ui.set_local_sync_linked(false);
        ui.set_local_sync_status("".into());
        self.detail_artist_id = if kind == CardKind::Artist {
            Some(id.clone())
        } else {
            None
        };
            self.detail_cover_key = None;
        self.detail_entity = Some(Card {
            key: format!("{}:{}", kind.as_str(), id),
            kind,
            id: id.clone(),
            title: title.clone(),
            subtitle: subtitle.clone(),
            thumbnail: cover.clone(),
            round: kind == CardKind::Artist,
            track: None,
            playlist_id: playlist_id.clone(),
        });
        self.detail_playlist_id = playlist_id.clone();
        self.detail_continuation = continuation
            .filter(|token| !token.trim().is_empty());
        self.detail_loading_more = false;
        self.detail_more_seq = self.detail_more_seq.wrapping_add(1);
        ui.set_detail_has_more(self.detail_continuation.is_some());
        if kind == CardKind::Album {
            if let Some(pid) = playlist_id.as_deref() {
                let _ = self.store.remember_album_playlist_id(&id, pid);
                let _ = self.store.update_saved_album_playlist_id(&id, pid);
            }
        }
        self.genre_mix_id = None;
        self.genre_mix_loading = false;
        ui.set_genre_mix_loading(false);
        ui.set_detail_kind(kind.as_str().into());
        ui.set_detail_title(title.into());
        ui.set_detail_subtitle(subtitle.into());
        ui.set_detail_description(description.into());
        let (cover_img, key) = Self::cover_for_priority(
            &mut self.image_cache,
            &mut self.requested_images,
            &self.image_tx,
            cover.as_deref(),
            DETAIL_COVER_SIZE,
            0,
        );
        self.detail_cover_key = key;
        let had_detail_cover = ui.get_detail_cover().size().width > 0;
        if cover_img.size().width > 0 || self.detail_cover_key.is_none() || !had_detail_cover {
            ui.set_detail_cover(cover_img);
        }
        self.set_track_list(ListRef::DetailTracks, &tracks, ROW_COVER_SIZE);
        self.hydrate_detail_covers();
        ui.set_detail_more_tracks(self.detail_artist_id.as_deref()
            .is_some_and(|id| self.catalog.artist_has_more(id, "track")));
        for i in 0..self.detail_cards.len() {
            let section = sections.get(i);
            let title = section.map(|s| s.title.as_str()).unwrap_or_default();
            let cards = section.map(|s| s.cards.as_slice()).unwrap_or_default();
            self.set_shelf_header(ui, i, title, kind == CardKind::Artist);
            self.set_card_list(ListRef::DetailCards(i), cards, COVER_SIZE);
        }
        self.refresh_detail_liked(ui);
        self.refresh_detail_pinned(ui);
        self.sync_detail_theme_badge(ui);
    }

    fn detail_queue_source(&self) -> QueueSource {
        if let Some(local_id) = self.detail_local_id {
            return QueueSource::LocalPlaylist { id: Some(local_id) };
        }
        match self.detail_request.as_ref() {
            Some((CardKind::Playlist, request_id)) => {
                let playlist_id = self
                    .detail_playlist_id
                    .clone()
                    .unwrap_or_else(|| request_id.clone());
                let binding_key = if request_id.trim().is_empty() {
                    None
                } else {
                    Some(format!("playlist:{request_id}"))
                };
                QueueSource::RemotePlaylist {
                    playlist_id,
                    continuation: self.detail_continuation.clone(),
                    binding_key,
                }
            }
            Some((CardKind::Album, album_id)) => QueueSource::Album {
                album_id: album_id.clone(),
            },
            _ => QueueSource::Other,
        }
    }

    fn play_detail_queue(
        &mut self,
        ui: &AppWindow,
        track: Track,
        queue: Vec<Track>,
        index: usize,
    ) {
        let source = self.detail_queue_source();
        self.play_track_with_source(ui, track, queue, index, Some(source), ui.get_detail_title().to_string());
    }

    /// Append every track of the opened album / playlist / local playlist to the end of the
    /// live queue in playback order. Existing queue entries are preserved (no duplicates);
    /// shuffle state is extended without disturbing the current cursor or already queued order.
    fn add_detail_all_to_queue(&mut self, ui: &AppWindow) {
        let tracks = self.detail_tracks_vec();
        if tracks.is_empty() {
            return;
        }
        let mut added = 0usize;
        for track in tracks {
            if self.queue.iter().any(|existing| existing.id == track.id) {
                continue;
            }
            let old_len = self.queue.len();
            self.queue.push(track);
            added += 1;
            if self.shuffle_on
                && !append_shuffle_index(&mut self.shuffle_order, old_len, old_len)
            {
                let cur = self.queue_index.unwrap_or(0);
                self.rebuild_shuffle_order(cur);
            }
        }
        if added > 0 {
            self.refresh_queue(ui);
            self.persist_queue_state();
            let msg = self.trf("added_all_to_queue", &[&added.to_string()]);
            ui.set_status_text(msg.into());
        } else {
            ui.set_status_text(self.tr("already_in_queue").into());
        }
    }

    fn load_more_detail(&mut self, _ui: &AppWindow) {
        if self.detail_loading_more || self.detail_local_id.is_some() {
            return;
        }
        let Some(continuation) = self
            .detail_continuation
            .clone()
            .filter(|token| !token.trim().is_empty())
        else {
            return;
        };
        let Some(playlist_id) = self
            .detail_playlist_id
            .clone()
            .or_else(|| self.detail_request.as_ref().map(|(_, id)| id.clone()))
        else {
            return;
        };
        self.detail_loading_more = true;
        self.detail_more_seq = self.detail_more_seq.wrapping_add(1);
        let seq = self.detail_more_seq;
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            let result = catalog
                .playlist_continuation(&playlist_id, &continuation)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::DetailContinuation {
                seq,
                playlist_id,
                result,
            });
        });
    }

    fn apply_history_target(&mut self, ui: &AppWindow, target: String) {
        if target == "detail" {
            self.current_page = "detail".into();
            ui.set_active_page("detail".into());
            return;
        }
        if target == "more-albums" || target == "local-mix" {
            self.current_page = target.clone();
            ui.set_active_page(target.into());
            return;
        }
        self.current_page = target.clone();
        ui.set_active_page(target.into());
        if self.current_page == "library" {
            self.refresh_library(ui);
            self.refresh_local_playlists(ui);
        }
    }

    /// Browser-style Back: pop the page stack, move the current page onto the Forward stack.
    fn go_back(&mut self, ui: &AppWindow) -> bool {
        let current = self.current_page.clone();
        let back_page = self.back_page.clone();
        let Some(target) =
            history_back_step(&mut self.page_stack, &mut self.forward_stack, &current, &back_page)
        else {
            return false;
        };
        self.apply_history_target(ui, target);
        true
    }

    /// Browser-style Forward: undo a Back step; moves the current page back onto the Back stack.
    fn go_forward(&mut self, ui: &AppWindow) -> bool {
        let current = self.current_page.clone();
        let Some(target) =
            history_forward_step(&mut self.page_stack, &mut self.forward_stack, &current)
        else {
            return false;
        };
        self.apply_history_target(ui, target);
        true
    }

    fn open_detail(&mut self, ui: &AppWindow, kind: CardKind, id: String) {
        if kind == CardKind::Track {
            return;
        }
        // A destination chosen from lyrics, Zen or the expanded player must be visible.
        ui.set_show_fullscreen_lyrics(false);
        if ui.get_app_fullscreen() {
            ui.invoke_exit_fullscreen();
        }
        ui.set_now_maximized(false);
        if self.current_page != "detail" {
            self.back_page = self.current_page.clone();
        }
        self.forward_stack.clear();
        self.page_stack.push(self.current_page.clone());
        self.current_page = "detail".into();
        self.detail_local_id = None;
        self.detail_cover_key = None;
        ui.set_detail_pinned(false);
        ui.set_active_page("detail".into());
        self.fetch_detail(ui, kind, id);
    }

    fn refresh_detail(&mut self, ui: &AppWindow, kind: CardKind, id: String) {
        self.detail_local_id = None;
        self.detail_cover_key = None;
        self.fetch_detail(ui, kind, id);
    }

    fn fetch_detail(&mut self, ui: &AppWindow, kind: CardKind, id: String) {
        self.detail_seq += 1;
        let seq = self.detail_seq;
        self.detail_request = Some((kind, id.clone()));
        self.detail_entity = None;
        self.detail_playlist_id = None;
        self.detail_continuation = None;
        self.detail_loading_more = false;
        self.detail_more_seq = self.detail_more_seq.wrapping_add(1);
        self.detail_artist_id = None;
        self.genre_mix_id = None;
        self.genre_mix_seq = self.genre_mix_seq.wrapping_add(1);
        self.genre_mix_loading = false;
        ui.set_genre_mix_loading(false);
        ui.set_is_loading(true);
        ui.set_detail_kind(kind.as_str().into());
        ui.set_detail_title(self.tr("detail_loading").into());
        ui.set_detail_subtitle("".into());
        ui.set_detail_description("".into());
        ui.set_detail_has_more(false);
        ui.set_detail_cover(Image::default());
        self.set_track_list(ListRef::DetailTracks, &[], ROW_COVER_SIZE);
        ui.set_detail_liked(false);
        ui.set_detail_pinned(false);
        self.clear_detail_sections(ui);
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        let rt = self.runtime.clone();
        let lang = self.settings.content.language.clone();
        rt.spawn(async move {
            let result = match kind {
                CardKind::Album => catalog.album_details(&id).await,
                CardKind::Playlist => catalog.playlist_details(&id).await,
                CardKind::Artist => catalog.artist_details(&id).await,
                CardKind::Track => Err(anyhow::anyhow!(
                    localization::host_text(&lang, "detail_unsupported_type")
                )),
            }
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::Detail { seq, result });
        });
    }

    fn refresh_local_sync_ui(&self, ui: &AppWindow, local_id: i64) {
        let state = self.store.local_playlist_sync_state(local_id);
        let lang = &self.settings.content.language;
        let linked = state.remote_playlist_id.is_some();
        let error = state
            .last_error
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty());
        let (state_name, status) = if let Some(err) = error {
            (
                "error",
                localization::host_format(lang, "local_sync_status_error", &[err]),
            )
        } else if state.pending {
            if linked || state.pending_kind.as_deref() == Some("sync") {
                (
                    "pending",
                    localization::host_text(lang, "local_sync_status_syncing"),
                )
            } else {
                (
                    "pending",
                    localization::host_text(lang, "local_sync_status_saving"),
                )
            }
        } else if let Some(remote) = state.remote_playlist_id.as_deref() {
            (
                "synced",
                localization::host_format(lang, "local_sync_status_synced", &[remote]),
            )
        } else {
            ("", String::new())
        };
        ui.set_local_sync_state(state_name.into());
        ui.set_local_sync_linked(linked);
        ui.set_local_sync_status(status.into());
    }

    /// Explicit "Save to YouTube" / "Sync to YouTube" action from the local
    /// playlist detail page. Keeps the local playlist untouched when offline or
    /// signed out; only signed-in sessions enqueue a durable remote sync task.
    fn sync_local_playlist_action(&mut self, ui: &AppWindow, local_id: i64) {
        if !self.account_has_cookie() {
            ui.set_status_text(self.tr("local_sync_need_sign_in").into());
            return;
        }
        let unlinked = self.store.local_playlist_remote_id(local_id).is_none();
        match self.store.enqueue_local_playlist_sync(local_id) {
            Ok(Some(_)) => {
                self.refresh_local_sync_ui(ui, local_id);
                let key = if unlinked {
                    "local_sync_enqueued_save"
                } else {
                    "local_sync_enqueued_sync"
                };
                ui.set_status_text(self.tr(key).into());
                self.spawn_playlist_sync_flush();
            }
            Ok(None) => {}
            Err(e) => {
                ui.set_status_text(
                    format!("{}: {e:#}", self.tr("error_playlist_sync")).into(),
                );
            }
        }
    }

    /// Auto-sync hook after a local playlist mutation. No-op for playlists that
    /// were never saved to YouTube; linked/tracked playlists queue the latest
    /// snapshot and flush in the background.
    fn mark_local_playlist_dirty(&mut self, ui: &AppWindow, local_id: i64) {
        if let Ok(Some(_)) = self.store.mark_local_playlist_dirty(local_id) {
            if self.detail_local_id == Some(local_id) {
                self.refresh_local_sync_ui(ui, local_id);
            }
            self.spawn_playlist_sync_flush();
        }
    }

    fn apply_local_detail(&mut self, ui: &AppWindow, id: i64) -> bool {
        let Some(summary) = self
            .store
            .local_playlists()
            .unwrap_or_default()
            .into_iter()
            .find(|p| p.id == id)
        else {
            return false;
        };
        let mut tracks = self.store.local_playlist_tracks(id).unwrap_or_default();
        let cover = tracks
            .iter()
            .find_map(|t| t.thumbnail.clone().filter(|url| !url.trim().is_empty()));
        if let Some(fallback) = cover.as_deref() {
            for track in &mut tracks {
                if track
                    .thumbnail
                    .as_deref()
                    .map(str::trim)
                    .map(str::is_empty)
                    .unwrap_or(true)
                {
                    track.thumbnail = Some(fallback.to_string());
                }
            }
        }
        self.detail_local_id = Some(id);
        self.detail_request = None;
        self.detail_entity = None;
        self.detail_playlist_id = None;
        self.detail_continuation = None;
        self.detail_loading_more = false;
        self.detail_more_seq = self.detail_more_seq.wrapping_add(1);
        self.detail_artist_id = None;
        self.genre_mix_id = None;
        self.genre_mix_seq = self.genre_mix_seq.wrapping_add(1);
        self.genre_mix_loading = false;
        ui.set_genre_mix_loading(false);
        ui.set_detail_kind("local".into());
        ui.set_detail_title(summary.name.into());
        ui.set_detail_has_more(false);
        let lang = self.settings.content.language.clone();
        ui.set_detail_subtitle(
            localization::host_format(
                &lang,
                "local_playlist_subtitle",
                &[&localization::track_count(&lang, tracks.len())],
            )
            .into(),
        );
        ui.set_detail_description(localization::host_text(&lang, "local_playlist_description").into());
        let (cover_img, key) = Self::cover_for_priority(
            &mut self.image_cache,
            &mut self.requested_images,
            &self.image_tx,
            cover.as_deref(),
            DETAIL_COVER_SIZE,
            0,
        );
        self.detail_cover_key = key;
        let had_detail_cover = ui.get_detail_cover().size().width > 0;
        if cover_img.size().width > 0 || self.detail_cover_key.is_none() || !had_detail_cover {
            ui.set_detail_cover(cover_img);
        }
        self.set_track_list(ListRef::DetailTracks, &tracks, ROW_COVER_SIZE);
        self.hydrate_detail_covers();
        self.clear_detail_sections(ui);
        self.refresh_detail_liked(ui);
        self.refresh_detail_pinned(ui);
        self.sync_detail_theme_badge(ui);
        self.refresh_local_sync_ui(ui, id);
        true
    }

    fn move_local_playlist_track(&mut self, ui: &AppWindow, idx: usize, delta: i32) -> bool {
        let Some(id) = self.detail_local_id else {
            return false;
        };
        let tracks = self.detail_tracks_vec();
        let target = if delta < 0 {
            idx.checked_sub(delta.unsigned_abs() as usize)
        } else {
            idx.checked_add(delta as usize)
        };
        let Some(target) = target else {
            return false;
        };
        let Some(ids) = reordered_playlist_ids(&tracks, idx, target) else {
            return false;
        };
        if let Err(e) = self.store.reorder_playlist(id, &ids) {
            ui.set_status_text(format!("{}: {e:#}", self.tr("error_reorder_playlist")).into());
            return false;
        }
        self.apply_local_detail(ui, id);
        self.refresh_local_playlists(ui);
        self.mark_local_playlist_dirty(ui, id);
        true
    }

    fn open_local_detail(&mut self, ui: &AppWindow, id: i64) -> bool {
        if self.current_page != "detail" {
            self.back_page = self.current_page.clone();
        }
        self.forward_stack.clear();
        self.page_stack.push(self.current_page.clone());
        self.current_page = "detail".into();
        self.detail_seq += 1;
        self.detail_request = None;
        ui.set_active_page("detail".into());
        ui.set_is_loading(false);
        self.apply_local_detail(ui, id)
    }

    fn activate_list(&mut self, ui: &AppWindow, list: ListRef, index: usize) {
        let entries: Vec<Card> = match list {
            ListRef::Quick => self.quick.entries.clone(),
            ListRef::Row(i) if i < self.rows.len() => self.rows[i].entries.clone(),
            ListRef::OverlayRow(i) if i < MAX_HOME_ROWS => {
                self.home_overlay_rows[i].entries.clone()
            }
            ListRef::AccountMixes => self.account_mixes.entries.clone(),
            ListRef::Search => self.search.entries.clone(),
            ListRef::SearchVideos => self.search_videos.entries.clone(),
            ListRef::SearchSuggestions => self.search_suggestions.entries.clone(),
            ListRef::SearchAlbums => self.search_albums.entries.clone(),
            ListRef::SearchArtists => self.search_artists.entries.clone(),
            ListRef::SearchPlaylists => self.search_playlists.entries.clone(),
            ListRef::Liked => self.liked.entries.clone(),
            ListRef::Disliked => self.disliked.entries.clone(),
            ListRef::Recent => self.recent.entries.clone(),
            ListRef::FollowedArtists => self.followed_artists.entries.clone(),
            ListRef::SavedAlbums => self.saved_albums.entries.clone(),
            ListRef::SavedPlaylists => self.saved_playlists.entries.clone(),
            ListRef::SavedTracks => self.saved_tracks.entries.clone(),
            ListRef::DownloadedTracks => self.downloaded_tracks.entries.clone(),
            ListRef::Queue => self.queue_list.entries.clone(),
            ListRef::LocalPlaylists => self.local_playlists.entries.clone(),
            ListRef::LocalMix => self.local_mix.entries.clone(),
            ListRef::MoreAlbums => self.more_albums.entries.clone(),
            ListRef::DetailTracks => self.detail_tracks.entries.clone(),
            ListRef::DetailCards(i) if i < 5 => self.detail_cards[i].entries.clone(),
            ListRef::StatsArtists => self.stats_artists.entries.clone(),
            ListRef::StatsAlbums => self.stats_albums.entries.clone(),
            ListRef::StatsTracks => self.stats_tracks.entries.clone(),
            _ => return,
        };
        let Some(clicked) = entries.get(index).cloned() else {
            return;
        };
        if clicked.kind == CardKind::Track {
            let Some(track) = clicked.track.clone() else {
                return;
            };
            let tracks: Vec<Track> = entries.iter().filter_map(|c| c.track.clone()).collect();
            let start = entries[..index].iter().filter(|row| row.track.is_some()).count();
            if !tracks.is_empty() {
                if matches!(list, ListRef::DetailTracks) {
                    self.play_detail_queue(ui, track, tracks, start);
                } else {
                    let title = match list {
                        ListRef::Quick => ui.get_quick_title().to_string(),
                        ListRef::Row(i) => self.home_row_titles[i].clone(),
                        ListRef::OverlayRow(i) => self.home_overlay_row_titles[i].clone(),
                        ListRef::DetailCards(_) => ui.get_detail_title().to_string(),
                        ListRef::MoreAlbums => ui.get_more_albums_title().to_string(),
                        ListRef::Liked => self.tr("context_liked"),
                        ListRef::Disliked => self.tr("context_disliked"),
                        ListRef::Recent => self.tr("context_recent"),
                        ListRef::SavedTracks => self.tr("context_saved"),
                        ListRef::DownloadedTracks => self.tr("context_downloads"),
                        ListRef::LocalMix | ListRef::AccountMixes => self.tr("context_mix"),
                        ListRef::Search | ListRef::SearchVideos | ListRef::SearchSuggestions => self.tr("context_search"),
                        ListRef::StatsTracks => self.tr("context_top"),
                        ListRef::Queue => return self.play_track(ui, track, tracks, start),
                        _ => String::new(),
                    };
                    self.play_track_with_source(ui, track, tracks, start, Some(QueueSource::Other), title);
                }
            }
        } else {
            self.open_detail(ui, clicked.kind, clicked.id);
        }
    }

    /// A failed resolve/load must never leave the previous stream audible under the new track's
    /// UI (round-2 runtime P0-3). Stop and drop the player and reflect the stopped state.
    ///
    /// The current track, queue and now-playing metadata stay intact so the bottom mini-player
    /// bar remains visible with an error status; play/pause retries resolving the same track.
    /// Start mid-track recovery after mpv stopped unexpectedly far from the known end.
    /// The track stays current and the UI stays in the playing state until recovery either
    /// resumes at `position_secs` or exhausts all attempts.
    fn begin_video_recovery(&mut self, ui: &AppWindow, position_secs: f64, reason: &str) {
        if self.video_recovery.is_some() {
            return;
        }
        let Some(track) = self.current_track.clone() else {
            return;
        };
        if self.stream_retry_count >= VIDEO_RECOVERY_MAX_ATTEMPTS {
            self.finish_video_recovery_failure(ui);
            return;
        }
        let max_pos = if self.duration > 0.5 { self.duration } else { f64::MAX };
        let target = position_secs.clamp(0.0, max_pos);
        let now = Instant::now();
        playback_log::log(
            "recovery.begin",
            &format!(
                "track_id={} title={:?} reason={} position_ms={} duration_ms={} video_mode={} attempt={}",
                track.id,
                playback_log::sanitize_text(&track.title),
                reason,
                (target * 1000.0) as u64,
                (self.duration.max(0.0) * 1000.0) as u64,
                self.player_video_mode,
                self.stream_retry_count
            ),
        );
        self.video_recovery = Some(VideoRecoveryState {
            track_id: track.id,
            title: track.title,
            position_secs: target,
            attempt: self.stream_retry_count,
            phase: VideoRecoveryPhase::WaitingToResolve,
            next_action_at: now + Duration::from_millis(video_recovery_backoff_ms(self.stream_retry_count.saturating_sub(1))),
            reloaded_at: None,
            audio_only_fallback: !video_recovery_include_video(
                self.stream_retry_count.saturating_sub(1),
                self.settings.playback.watch_video_instead_of_playing_audio,
            ),
            video_requested: self.settings.playback.watch_video_instead_of_playing_audio,
            progress_from: None,
            corrective_seek_sent: false,
        });
        self.ended = false;
        self.stalled_since = None;
        self.playback_started = true;
        self.current_time = target;
        self.last_playing_pos = target;
        self.pending_seek_secs = Some(target);
        self.seek_hold_until = now + Duration::from_millis(1400);
        self.wave_clock.seek(target, now);
        // Keep the visible playing state; do not clear the current track.
        self.last_is_playing = true;
        ui.set_is_playing(true);
        ui.set_is_loading(false);
    }

    /// Advance to the next bounded recovery attempt, or surface a real error when exhausted.
    fn advance_video_recovery(&mut self, ui: &AppWindow, reason: &str) {
        let Some(rec) = self.video_recovery.as_ref() else {
            return;
        };
        let Some(next_attempt) = next_recovery_attempt(rec.attempt) else {
            playback_log::log(
                "recovery.exhausted",
                &format!(
                    "track_id={} title={:?} attempts={} position_ms={} reason={} final=playback_failed",
                    rec.track_id,
                    playback_log::sanitize_text(&rec.title),
                    rec.attempt + 1,
                    (rec.position_secs * 1000.0) as u64,
                    reason
                ),
            );
            self.finish_video_recovery_failure(ui);
            return;
        };
        let now = Instant::now();
        let backoff_ms = video_recovery_backoff_ms(next_attempt.saturating_sub(1));
        let audio_only_fallback =
            !video_recovery_include_video(next_attempt.saturating_sub(1), rec.video_requested);
        playback_log::log(
            "recovery.retry_scheduled",
            &format!(
                "track_id={} attempt={} backoff_ms={} audio_only_fallback={} reason={} position_ms={}",
                rec.track_id,
                next_attempt,
                backoff_ms,
                audio_only_fallback,
                reason,
                (rec.position_secs * 1000.0) as u64
            ),
        );
        if let Some(rec) = self.video_recovery.as_mut() {
            rec.attempt = next_attempt;
            rec.phase = VideoRecoveryPhase::WaitingToResolve;
            rec.next_action_at = now + Duration::from_millis(backoff_ms);
            rec.reloaded_at = None;
            rec.audio_only_fallback = audio_only_fallback;
            rec.progress_from = None;
        }
    }

    /// All recovery attempts failed: only now surface the playback error, keeping the track
    /// visible/retryable like other playback failures.
    fn finish_video_recovery_failure(&mut self, ui: &AppWindow) {
        self.resolve_started_at = None;
        self.finish_watch_session(false, None);
        if let Some(player) = &self.player {
            let _ = player.stop();
        }
        self.player = None;
        self.player_video_mode = false;
        self.player_video_embedded = false;
        self.video_recovery = None;
        self.ended = true;
        self.loaded_at = None;
        self.playback_started = false;
        self.stalled_since = None;
        self.pending_seek_secs = None;
        self.last_is_playing = false;
        self.playback_attempt.failed("playback_failed");
        ui.set_is_playing(false);
        ui.set_is_loading(false);
        ui.set_status_text(self.tr("playback_failed").into());
        self.skip_failed_playback(ui);
    }

    /// Failure traversal does not advance to radio or wait for continuation pages. Its
    /// eligible ids are frozen on the first failure, even if background prefetch adds tracks.
    fn skip_failed_playback(&mut self, ui: &AppWindow) {
        if let Some(track) = &self.current_track {
            self.failed_playback_tracks.record_failure(
                &track.id, self.queue.iter().map(|track| track.id.clone()),
            );
        }
        let Some(current) = self.queue_index else { return };
        let order = (self.shuffle_on && self.shuffle_order.len() == self.queue.len())
            .then_some(self.shuffle_order.as_slice());
        let next = next_failed_playback_index(
            self.queue.len(), current, order, self.repeat_mode == "all", |index| {
            let track = &self.queue[index];
            self.failed_playback_tracks.eligible(&track.id)
                && !explicit_track_blocked(&self.settings, track)
                && (self.queue_access != QueueAccess::Auto || !self.store.is_disliked(&track.id))
        });
        if let Some(index) = next {
            let failures = std::mem::take(&mut self.failed_playback_tracks);
            let track = self.queue[index].clone();
            self.play_track(ui, track, self.queue.clone(), index);
            self.failed_playback_tracks = failures;
            // play_track updates metadata/loading; leave a visible explanation for the skip.
            ui.set_status_text(self.tr("playback_failed").into());
        }
    }

    /// Request a fresh stream URL for the same track during recovery. Preloaded entries are
    /// intentionally NOT reused (their URLs may be the ones that just expired).
    fn spawn_video_recovery_resolve(&mut self, attempt: u32, audio_only_fallback: bool) {
        let Some(track_id) = self.current_track.as_ref().map(|t| t.id.clone()) else {
            return;
        };
        if let Some(rec) = self.video_recovery.as_mut() {
            if rec.phase != VideoRecoveryPhase::WaitingToResolve || rec.attempt != attempt {
                return;
            }
            rec.phase = VideoRecoveryPhase::Resolving;
            self.stream_retry_count = attempt + 1;
        } else {
            return;
        }
        let seq = self.play_seq;
        if let Some(record) = self.store.download_record(&track_id).ok().flatten()
            .filter(|record| Path::new(&record.file_path).exists())
        {
            let media = downloaded_playback_media(&track_id, record.file_path);
            let _ = self.event_tx.send(UiEvent::StreamRecovered {
                seq, track_id, attempt, audio_only_fallback: true, result: Ok(media),
            });
            return;
        }
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        let quality = self.audio_quality.clone();
        let video_quality = self.settings.playback.video_quality.as_str().to_string();
        let include_video =
            !audio_only_fallback && self.settings.playback.watch_video_instead_of_playing_audio;
        self.resolve_started_at = Some(Instant::now());
        playback_log::log(
            "recovery.resolve_start",
            &format!(
                "track_id={} attempt={} include_video={} audio_only_fallback={}",
                track_id, attempt, include_video, audio_only_fallback
            ),
        );
        self.runtime.spawn(async move {
            let result = match tokio::time::timeout(
                Duration::from_secs(VIDEO_RECOVERY_RESOLVE_TIMEOUT_SECS),
                catalog.resolve_media(&track_id, &quality, &video_quality, include_video),
            )
            .await
            {
                Ok(Ok(media)) => Ok(media),
                Ok(Err(e)) => Err(format!("{e:#}")),
                Err(_) => Err(format!(
                    "resolve timed out after {VIDEO_RECOVERY_RESOLVE_TIMEOUT_SECS}s"
                )),
            };
            let _ = tx.send(UiEvent::StreamRecovered {
                seq,
                track_id,
                attempt,
                audio_only_fallback,
                result,
            });
        });
    }

    /// Load a freshly resolved stream into the player and resume at the recorded position.
    /// Reuses the current player when its mode still fits, otherwise recreates it; if video
    /// loading fails it falls back to the audio-only stream for the same track/position.
    fn apply_recovered_media(
        &mut self,
        ui: &AppWindow,
        media: &ResolvedMedia,
        audio_only_fallback: bool,
    ) {
        let Some(rec) = self.video_recovery.clone() else {
            return;
        };
        let include_video =
            !audio_only_fallback && self.settings.playback.watch_video_instead_of_playing_audio;
        let (video_url, video_muxed) = if include_video && media.is_video_track {
            match (media.video_url.clone(), &media.hls_url) {
                (Some(v), _) if media.video_muxed => (Some(v), true),
                (Some(v), _) => (Some(v), false),
                (None, Some(hls)) => (Some(hls.clone()), true),
                (None, None) => (None, false),
            }
        } else {
            (None, false)
        };
        let want_video_window = video_url.is_some();
        self.current_stream_video_mode = want_video_window || rec.video_requested;
        if self.player.is_none() || self.player_video_mode != want_video_window {
            if let Some(p) = &self.player {
                let _ = p.stop();
            }
            self.player = None;
            self.player_video_mode = false;
            self.player_video_embedded = false;
            let created = if want_video_window {
                match MpvPlayer::new_video_rendered() {
                    Ok(p) => {
                        self.player_video_embedded = true;
                        Ok(p)
                    }
                    Err(e) => {
                        playback_log::log(
                            "recovery.video_init_failed",
                            &format!(
                                "track_id={} attempt={} error={} fallback=audio_only",
                                rec.track_id,
                                rec.attempt,
                                playback_log::sanitize_text(&format!("{e:#}"))
                            ),
                        );
                        self.player_video_embedded = false;
                        MpvPlayer::new()
                    }
                }
            } else {
                MpvPlayer::new()
            };
            match created {
                Ok(p) => {
                    self.player = Some(p);
                    self.player_video_mode = want_video_window && self.player_video_embedded;
                    self.apply_playback_processing();
                }
                Err(e) => {
                    playback_log::log(
                        "recovery.player_init_failed",
                        &format!(
                            "track_id={} attempt={} error={}",
                            rec.track_id,
                            rec.attempt,
                            playback_log::sanitize_text(&format!("{e:#}"))
                        ),
                    );
                    self.advance_video_recovery(ui, "player_init_failed");
                    return;
                }
            }
        }
        let resume = rec.position_secs.max(0.0);
        let mut load_result = if let Some(player) = &self.player {
            if self.player_video_mode {
                if let Some(vu) = video_url.as_deref() {
                    if video_muxed {
                        player.load_with_audio_range_from(vu, None, None, None, Some(resume))
                    } else {
                        player.load_with_audio_range_from(
                            vu,
                            None,
                            Some(&media.audio_url),
                            None,
                            Some(resume),
                        )
                    }
                } else {
                    player.load_with_audio_range_from(&media.audio_url, None, None, None, Some(resume))
                }
            } else {
                player.load_with_audio_range_from(&media.audio_url, None, None, None, Some(resume))
            }
        } else {
            return;
        };
        let mut fallback_used = !self.player_video_mode;
        if load_result.is_err() && self.player_video_mode {
            playback_log::log(
                "recovery.load_error_fallback_audio",
                &format!(
                    "track_id={} attempt={} position_ms={} error={:?}",
                    rec.track_id,
                    rec.attempt,
                    (resume * 1000.0) as u64,
                    load_result.as_ref().err().map(|e| playback_log::sanitize_text(&e.to_string()))
                ),
            );
            if let Some(player) = &self.player {
                let _ = player.stop();
            }
            self.player = None;
            self.player_video_mode = false;
            self.player_video_embedded = false;
            match MpvPlayer::new() {
                Ok(p) => {
                    self.player = Some(p);
                    self.apply_playback_processing();
                    if let Some(player) = &self.player {
                        load_result = player.load_with_audio_range_from(
                            &media.audio_url,
                            None,
                            None,
                            None,
                            Some(resume),
                        );
                    }
                    fallback_used = true;
                }
                Err(e) => {
                    playback_log::log(
                        "recovery.audio_fallback_init_failed",
                        &format!(
                            "track_id={} attempt={} error={}",
                            rec.track_id,
                            rec.attempt,
                            playback_log::sanitize_text(&format!("{e:#}"))
                        ),
                    );
                    self.advance_video_recovery(ui, "audio_fallback_init_failed");
                    return;
                }
            }
        }
        let load_mode = if self.player_video_mode {
            if video_url.is_some() {
                if video_muxed { "video_muxed" } else { "video_adaptive" }
            } else {
                "audio_fallback"
            }
        } else {
            "audio"
        };
        playback_log::log(
            "recovery.reload",
            &format!(
                "track_id={} title={:?} attempt={} mode={} audio_host={} video_host={} resume_ms={} result={} error={:?} fallback_audio_only={}",
                rec.track_id,
                playback_log::sanitize_text(&rec.title),
                rec.attempt,
                load_mode,
                playback_log::url_host(&media.audio_url),
                video_url.as_deref().map(playback_log::url_host).unwrap_or_default(),
                (resume * 1000.0) as u64,
                if load_result.is_ok() { "ok" } else { "err" },
                load_result.as_ref().err().map(|e| playback_log::sanitize_text(&e.to_string())),
                fallback_used || audio_only_fallback
            ),
        );
        if let Err(_e) = load_result {
            if let Some(player) = &self.player {
                let _ = player.stop();
            }
            self.advance_video_recovery(ui, "reload_load_error");
            return;
        }
        if !self.playback_start_recorded {
            if let Some(track) = self.current_track.clone() {
                self.record_playback_start(ui, &track, media);
            }
        }
        let now = Instant::now();
        if let Some(player) = &self.player {
            let _ = player.set_paused(false);
        }
        if fallback_used {
            // Audio-only fallback: clear the stale video frame/caption surface but keep the
            // same track, queue position and resumed playback position.
            self.video_frame_live = false;
            ui.set_video_frame(Image::default());
            if !self.video_subtitle_line.is_empty() {
                self.video_subtitle_line.clear();
                ui.set_video_caption("".into());
            }
        }
        self.fade_stage = playback_effects::FadeStage::None;
        self.fade_in_started = None;
        self.loaded_at = Some(now);
        self.playback_started = true;
        self.ended = false;
        self.stalled_since = None;
        // loadfile already includes start=. Let recovery issue one corrective seek only
        // if the stream actually starts behind the target.
        self.pending_seek_secs = None;
        self.seek_hold_until = now + Duration::from_millis(1400);
        self.current_time = resume;
        self.last_playing_pos = resume;
        self.wave_clock.seek(resume, now);
        if let Some(rec) = self.video_recovery.as_mut() {
            rec.phase = VideoRecoveryPhase::Reloading;
            rec.corrective_seek_sent = false;
            rec.reloaded_at = Some(now);
            rec.audio_only_fallback = fallback_used || audio_only_fallback;
            rec.progress_from = None;
        }
        self.playback_attempt.resolved_playing();
        self.sync_video_surface(ui);
        self.last_is_playing = true;
        ui.set_is_playing(true);
        ui.set_is_loading(false);
    }

    /// Drive the active recovery state machine from the 100 ms player poll.
    fn tick_video_recovery(&mut self, ui: &AppWindow, ps: &aira_player::PlaybackState) {
        let Some(rec) = self.video_recovery.clone() else {
            return;
        };
        let now = Instant::now();
        let playing = !ps.paused && !ps.idle && !ps.eof;
        match rec.phase {
            VideoRecoveryPhase::WaitingToResolve => {
                if now >= rec.next_action_at {
                    self.spawn_video_recovery_resolve(rec.attempt, rec.audio_only_fallback);
                }
            }
            VideoRecoveryPhase::Resolving => {}
            VideoRecoveryPhase::Reloading => {
                let elapsed = rec
                    .reloaded_at
                    .map(|t| t.elapsed().as_secs_f64())
                    .unwrap_or(0.0);
                let action = rec.reload_action(elapsed, playing, ps.time);
                if let RecoveryReloadAction::Observe(time) = action {
                    if let Some(active) = self.video_recovery.as_mut() {
                        active.progress_from = Some(time);
                    }
                } else if action == RecoveryReloadAction::Seek {
                    if let Some(active) = self.video_recovery.as_mut() {
                        active.corrective_seek_sent = true;
                        active.progress_from = None;
                    }
                    // `start=`/pending seek did not take effect: seek explicitly instead of
                    // letting the track continue from zero.
                    if let Some(player) = &self.player {
                        let _ = player.seek_absolute(rec.position_secs);
                    }
                    self.pending_seek_secs = None;
                    self.seek_hold_until = now + Duration::from_millis(1400);
                    self.current_time = rec.position_secs;
                    self.wave_clock.seek(rec.position_secs, now);
                } else if action == RecoveryReloadAction::Resumed {
                    playback_log::log(
                        "recovery.resumed",
                        &format!(
                            "track_id={} title={:?} attempt={} position_ms={} mpv_time_ms={} audio_only_fallback={}",
                            rec.track_id,
                            playback_log::sanitize_text(&rec.title),
                            rec.attempt,
                            (rec.position_secs * 1000.0) as u64,
                            (ps.time.max(0.0) * 1000.0) as u64,
                            rec.audio_only_fallback
                        ),
                    );
                    self.video_recovery = None;
                    self.pending_seek_secs = None;
                    self.playback_started = true;
                    self.stalled_since = None;
                    self.ended = false;
                    self.last_playing_pos = ps.time.max(rec.position_secs - 0.5).max(0.0);
                    self.playback_attempt.resolved_playing();
                    self.last_is_playing = true;
                    ui.set_is_playing(true);
                    ui.set_is_loading(false);
                } else if action == RecoveryReloadAction::Retry {
                    playback_log::log(
                        "recovery.reload_timeout",
                        &format!(
                            "track_id={} attempt={} position_ms={} elapsed_ms={}",
                            rec.track_id,
                            rec.attempt,
                            (rec.position_secs * 1000.0) as u64,
                            (elapsed * 1000.0) as u64
                        ),
                    );
                    if let Some(player) = &self.player {
                        let _ = player.stop();
                    }
                    self.advance_video_recovery(ui, "load_timeout");
                }
            }
        }
    }

    fn fail_playback(&mut self, ui: &AppWindow, message_key: &str) {
        let resume_position = self.pending_seek_secs.unwrap_or(self.current_time).max(0.0);
        playback_log::log(
            "playback.failed",
            &format!(
                "track_id={} title={:?} reason={} position_ms={} duration_ms={} video_mode={}",
                self.current_track.as_ref().map(|t| t.id.as_str()).unwrap_or(""),
                self.current_track.as_ref().map(|t| playback_log::sanitize_text(&t.title)).unwrap_or_default(),
                message_key,
                (self.current_time.max(0.0) * 1000.0) as u64,
                (self.duration.max(0.0) * 1000.0) as u64,
                self.player_video_mode
            ),
        );
        if let Some(player) = &self.player {
            let _ = player.stop();
        }
        self.player = None;
        self.player_video_mode = false;
        self.player_video_embedded = false;
        self.stalled_since = None;
        self.loaded_at = None;
        self.playback_started = false;
        self.video_recovery = None;
        self.current_stream_video_mode = false;
        self.last_playing_pos = 0.0;
        self.resolve_started_at = None;
        self.ended = false;
        self.last_is_playing = false;
        self.playback_attempt.failed(message_key);
        ui.set_is_playing(false);
        ui.set_is_loading(false);
        // Retain the track id/title in the mini-player; only the status reflects the failure.
        ui.set_now_track_id(retained_now_track_id(self.current_track.as_ref()).into());
        let message = self.tr(message_key);
        ui.set_status_text(message.into());
        self.begin_video_recovery(ui, resume_position, message_key);
    }

    /// Preserve normal first-load history/telemetry/scrobbling when an initial retry succeeds,
    /// without counting a mid-track reload as a new play.
    fn record_playback_start(&mut self, ui: &AppWindow, track: &Track, media: &ResolvedMedia) {
        self.playback_start_recorded = true;
        if self.settings.privacy.local_tracking_enabled {
            let _ = self.store.record_play(track, 0);
        } else {
            let _ = self.store.add_recent(track);
        }
        self.finish_watch_session(true, None);
        // Stream resolvers use anonymous/cookie-only player responses, whose telemetry URLs
        // are not bound to the signed-in account; downloads have no tracking block at all.
        // Seed only the play's format; the signed-in Music player supplies a fresh
        // account-bound tracking block when the first playing tick starts telemetry.
        *self.current_playback_tracking.borrow_mut() =
            aira_core::watch_tracking::playback_seed(&track.id, media.audio_itag);
        self.on_play_recorded(ui);
        self.discord_key.clear();
        if let Some(manager) = self.scrobble.clone() {
            let scrobble_track = ScrobbleTrack::from_track(track);
            self.runtime.spawn(async move {
                let mut guard = manager.lock().await;
                let _ = guard.update_now_playing(&scrobble_track).await;
            });
        }
    }

    fn handle_event(&mut self, ui: &AppWindow, event: UiEvent) {
        match event {
            UiEvent::MusicTracking { generation, tracking, itag } => {
                if generation == self.watch_generation.get() {
                    *self.current_playback_tracking.borrow_mut() = Some((tracking, itag));
                }
            }
            UiEvent::Home(result) => {
                ui.set_is_loading(false);
                ui.set_home_refreshing(false);
                match result {
                    Ok(feed) => {
                        // A fresh first page supersedes any in-flight continuation or in-place filter.
                        self.home_more_seq = self.home_more_seq.wrapping_add(1);
                        self.home_loading_more = false;
                        self.home_more_failed = false;
                        self.home_loaded_tokens.clear();
                        self.home_view_seq = self.home_view_seq.wrapping_add(1);
                        self.home_overlay_kind.clear();
                        self.home_overlay_title.clear();
                        self.home_overlay_loading = false;
                        self.home_overlay_shortcuts.clear();
                        self.clear_home_overlay_rows();
                        self.genre_mix_id = None;
                        self.genre_mix_seq = self.genre_mix_seq.wrapping_add(1);
                        self.genre_mix_loading = false;
                        ui.set_genre_mix_loading(false);
                        self.set_card_list(ListRef::Quick, &feed.quick_picks, ROW_COVER_SIZE);
                        let quick_title = if feed.quick_title.trim().is_empty() {
                            self.tr("listen_again")
                        } else {
                            feed.quick_title.clone()
                        };
                        ui.set_quick_title(quick_title.into());
                        self.rows.clear();
                        self.home_row_titles.clear();
                        let mut sections = feed.sections.clone();
                        augment_personal_home_sections(
                            &self.store,
                            &mut sections,
                            &self.settings.content.language,
                        );
                        self.home_continuation = None;
                        for section in &sections {
                            if section.cards.is_empty() || self.rows.len() >= MAX_HOME_ROWS {
                                continue;
                            }
                            let i = self.rows.len();
                            self.rows.push(CardList::new());
                            self.home_row_titles.push(section.title.clone());
                            self.set_card_list(ListRef::Row(i), &section.cards, COVER_SIZE);
                        }
                        self.home_shortcuts = feed.explore_shortcuts.clone();
                        self.home_continuation = feed
                            .continuation
                            .filter(|token| !token.trim().is_empty());
                        sync_home_rows_ui(ui, self);
                        let genres = self.all_genres.clone();
                        self.apply_genres(ui, &genres);
                    }
                    Err(e) => {
                        ui.set_status_text(format!("{}: {e}", self.tr("error_load")).into());
                    }
                }
            }
            UiEvent::HomeBrowse { seq, result } => {
                if seq != self.home_view_seq {
                    return;
                }
                ui.set_is_loading(false);
                self.home_overlay_loading = false;
                match result {
                    Ok(feed) => {
                        self.home_overlay_kind = "browse".into();
                        self.set_home_overlay_sections(&feed.sections);
                        self.home_overlay_shortcuts = feed.shortcuts;
                        if self.home_overlay_title.trim().is_empty()
                            && !self.home_overlay_shortcuts.is_empty()
                        {
                            self.home_overlay_title = self.tr("explore");
                        }
                        sync_home_rows_ui(ui, self);
                    }
                    Err(e) => {
                        self.reset_home_overlay(ui);
                        ui.set_home_chip_id("".into());
                        ui.set_home_shortcut_id("".into());
                        ui.set_status_text(format!("{}: {e}", self.tr("error_load")).into());
                    }
                }
            }
            UiEvent::HomeMore { seq, result } => {
                if seq != self.home_more_seq {
                    return;
                }
                self.home_loading_more = false;
                match result {
                    Ok(feed) => {
                        if let Some(token) = self.home_continuation.clone() {
                            self.home_loaded_tokens.insert(token);
                        }
                        let mut added = 0usize;
                        for section in &feed.sections {
                            if section.cards.is_empty() || self.rows.iter().enumerate().any(|(i, row)| {
                                self.home_row_titles[i] == section.title
                                    && row.entries.len() == section.cards.len()
                                    && row.entries.iter().zip(&section.cards)
                                        .all(|(a, b)| a.kind == b.kind && a.id == b.id)
                            }) {
                                continue;
                            }
                            let slot = self.rows.len();
                            self.rows.push(CardList::new());
                            self.home_row_titles.push(section.title.clone());
                            self.set_card_list(ListRef::Row(slot), &section.cards, COVER_SIZE);
                            added += 1;
                        }
                        if self.quick.entries.is_empty() && !feed.quick_picks.is_empty() {
                            self.set_card_list(
                                ListRef::Quick,
                                &feed.quick_picks,
                                ROW_COVER_SIZE,
                            );
                        }
                        self.home_continuation = feed.continuation.filter(|token| {
                            !token.trim().is_empty() && !self.home_loaded_tokens.contains(token)
                        });
                        // A page with no new shelves must not cause an automatic request loop.
                        // Keep a fresh token available for an explicit retry.
                        self.home_more_failed = added == 0 && self.home_continuation.is_some();
                        sync_home_rows_ui(ui, self);
                    }
                    Err(e) => {
                        self.home_more_failed = true;
                        sync_home_rows_ui(ui, self);
                        ui.set_status_text(format!("{}: {e}", self.tr("error_load")).into());
                    }
                }
            }
            UiEvent::AccountMixes { seq, result } => {
                if seq != self.mixes_seq {
                    return;
                }
                match result {
                    Ok(cards) => {
                        self.set_card_list(ListRef::AccountMixes, &cards, COVER_SIZE);
                        ui.set_account_mixes(ModelRc::from(self.account_mixes.model.clone()));
                    }
                    Err(e) => {
                        eprintln!("[mixes] {e}");
                    }
                }
            }
            UiEvent::Search { seq, result } => {
                if !is_current_request(self.search_seq, seq) {
                    return;
                }
                ui.set_is_loading(false);
                match result {
                    Ok(res) => {
                        self.set_card_list(ListRef::Search, &res.tracks, ROW_COVER_SIZE);
                        self.set_card_list(ListRef::SearchVideos, &res.videos, ROW_COVER_SIZE);
                        self.set_card_list(ListRef::SearchAlbums, &res.albums, COVER_SIZE);
                        self.set_card_list(ListRef::SearchArtists, &res.artists, COVER_SIZE);
                        self.set_card_list(ListRef::SearchPlaylists, &res.playlists, COVER_SIZE);
                    }
                    Err(e) => {
                        ui.set_status_text(format!("{}: {e}", self.tr("error_search")).into());
                    }
                }
                self.refresh_search_history(ui);
            }
            UiEvent::StatsArtistThumbs(items) => {
                for (name, thumb) in items {
                    self.stats_artist_fetching.remove(&name);
                    self.stats_artist_thumbs.insert(name, thumb);
                }
                if self.current_page == "statistics" {
                    self.refresh_statistics(ui);
                }
            }
            UiEvent::Suggestions { seq, result } => {
                if seq != self.suggest_seq {
                    return;
                }
                match result {
                    Ok((terms, cards)) => {
                        self.set_card_list(ListRef::SearchSuggestions, &cards, 80);
                        let terms: Vec<slint::SharedString> =
                            terms.into_iter().map(Into::into).collect();
                        ui.set_search_suggestion_terms(model_rc(terms));
                    }
                    Err(_) => {
                        self.set_card_list(ListRef::SearchSuggestions, &[], 80);
                        ui.set_search_suggestion_terms(model_rc(Vec::<slint::SharedString>::new()));
                    }
                }
            }
            UiEvent::Genres(result) => {
                if let Ok(items) = result {
                    self.all_genres = items.clone();
                    self.apply_genres(ui, &items);
                    if ui.get_dlg_visible() && ui.get_dlg_section() == "home-chips" {
                        self.refresh_chip_dialog_options(ui);
                    }
                }
            }
            UiEvent::LoginCode { user_code, url } => {
                ui.set_login_oauth_code(user_code.into());
                ui.set_login_oauth_url(url.into());
                ui.set_login_busy(false);
                ui.set_login_status("".into());
            }
            UiEvent::LoginDone(result) => {
                ui.set_login_busy(false);
                match result {
                    Ok(()) => {
                        self.settings.account.logged_in = true;
                        self.settings.account.cookie.clear();
                        if self.settings.account.account_name.trim().is_empty() {
                            self.settings.account.account_name = "YouTube Music account".to_string();
                        }
                        let _ = self.settings.save(&self.store);
                        sync_settings_to_ui(ui, &self.settings);
                        self.sync_account_ui(ui);
                        ui.set_login_status(self.tr("signed_in_successfully").into());
                        ui.set_show_login(false);
                        ui.set_status_text(self.tr("signed_in").into());
                        self.refresh_library(ui);
                        self.fetch_home(ui);
                        self.fetch_genres(ui);
                        self.fetch_account_mixes(ui);
                        self.spawn_account_profile_refresh(false);
                        if let Some(track) = self.current_track.clone() {
                            self.request_remote_rating(&track);
                        }
                    }
                    Err(e) => {
                        ui.set_login_status(format!("{}: {e}", self.tr("sign_in_failed")).into());
                        ui.set_status_text(format!("{}: {e}", self.tr("sign_in_error")).into());
                        let title = self.tr("notif_login_error_title");
                        let body = self.trf("notif_login_error_body", &[&e]);
                        self.notify_local(ui, "login-error", "sync-error", title, body, None);
                    }
                }
            }
            UiEvent::ManualLogin { seq, cookie, result } => {
                // Ignore results from a cancelled/superseded browser attempt;
                // only the latest sequence may touch the login UI/session.
                if seq != 0 && seq != self.login_seq {
                    return;
                }
                ui.set_login_busy(false);
                match result {
                    Ok(()) => {
                        if let Some(cookie) = cookie {
                            self.reset_watch_account();
                            self.settings.account.cookie = cookie;
                        }
                        self.settings.account.logged_in = true;
                        if self.settings.account.account_name.trim().is_empty() {
                            self.settings.account.account_name = "YouTube Music account".to_string();
                        }
                        let _ = self.settings.save(&self.store);
                        sync_settings_to_ui(ui, &self.settings);
                        self.sync_account_ui(ui);
                        ui.set_login_status(self.tr("signed_in_successfully").into());
                        ui.set_show_login(false);
                        ui.set_status_text(self.tr("signed_in").into());
                        self.refresh_library(ui);
                        self.fetch_home(ui);
                        self.fetch_genres(ui);
                        self.fetch_account_mixes(ui);
                        self.spawn_library_sync();
                        self.spawn_account_profile_refresh(false);
                        if let Some(track) = self.current_track.clone() {
                            self.request_remote_rating(&track);
                        }
                    }
                    Err(e) => {
                        let es = e.to_string();
                        if es.contains("cancelled") {
                            ui.set_login_status("".into());
                        } else {
                            let msg = format!("{}: {e}", self.tr("sign_in_failed"));
                            ui.set_login_status(msg.clone().into());
                            ui.set_status_text(format!("{}: {e}", self.tr("sign_in_error")).into());
                            let title = self.tr("notif_login_error_title");
                            let body = self.trf("notif_login_error_body", &[&es]);
                            self.notify_local(ui, "login-error", "sync-error", title, body, None);
                        }
                    }
                }
            }
            UiEvent::LogoutDone => {
                ui.set_login_busy(false);
                self.profile_seq = self.profile_seq.wrapping_add(1);
                self.settings.account.logged_in = false;
                self.settings.account.cookie.clear();
                self.settings.account.page_id.clear();
                self.settings.account.data_sync_id.clear();
                self.settings.account.visitor_data.clear();
                self.settings.account.account_name.clear();
                self.settings.account.account_thumb_url.clear();
                self.finish_watch_session(false, None);
                let _ = self.store.clear_google_accounts();
                let _ = self.store.clear_remote_writes(None);
                let _ = self.store.clear_playlist_sync_data();
                self.outbox_flushing = false;
                self.pending_sync_after_outbox = false;
                self.playlist_sync_flushing = false;
                self.playlist_sync_pending = false;
                let _ = self.settings.save(&self.store);
                self.catalog.prime_auth_cookie("");
                self.catalog.set_page_id_override("");
                sync_settings_to_ui(ui, &self.settings);
                self.sync_account_ui(ui);
                ui.set_status_text(self.tr("signed_out").into());
                self.refresh_library(ui);
                self.fetch_home(ui);
                self.fetch_account_mixes(ui);
            }
            UiEvent::SessionRestore(result) => {
                match result {
                    Ok(()) => {
                        self.spawn_account_profile_refresh(false);
                        if !self.settings.account.cookie.trim().is_empty() {
                            self.spawn_library_sync();
                            self.fetch_account_mixes(ui);
                        }
                        if let Some(track) = self.current_track.clone() {
                            self.request_remote_rating(&track);
                        }
                    }
                    Err(e) => {
                        eprintln!("[auth] saved session could not be applied: {e}");
                        ui.set_status_text(self.tr("session_restore_failed").into());
                        let title = self.tr("notif_session_restore_title");
                        let body = self.trf("notif_session_restore_body", &[&e]);
                        self.notify_local(
                            ui,
                            "session-restore-error",
                            "sync-error",
                            title,
                            body,
                            None,
                        );
                    }
                }
            }
            UiEvent::AccountProfile { seq, result } => {
                if !is_current_request(self.profile_seq, seq) {
                    return;
                }
                match result {
                    Ok(fetched) => self.apply_fetched_account_profile(ui, fetched),
                    Err(e) => {
                        eprintln!("[account] profile refresh failed: {e}");
                    }
                }
            }
            UiEvent::OpenArtist { seq, result } => {
                // A newer artist click supersedes older in-flight lookups.
                if !is_current_request(self.artist_seq, seq) {
                    return;
                }
                match result {
                    Ok(Some(id)) => {
                        self.open_detail(ui, CardKind::Artist, id);
                    }
                    Ok(None) => {
                        ui.set_status_text(self.tr("artist_not_found").into());
                    }
                    Err(e) => {
                        ui.set_status_text(format!("{}: {e}", self.tr("error_artist")).into());
                    }
                }
            }
            UiEvent::RemoteLibrary {
                started_at,
                liked,
                history,
                artists,
                saved_albums,
                saved_playlists,
                saved_tracks,
            } => {
                self.remote_sync_in_flight = false;
                let mut sync_error: Option<String> = None;
                if let Ok(collection) = liked {
                    reconcile_remote_likes(
                        &self.store,
                        &collection.items,
                        collection.complete,
                        started_at,
                        self.settings.content.combine_local_and_youtube_liked,
                    );
                } else if let Err(e) = &liked {
                    eprintln!("[sync] liked songs: {e}");
                    if sync_error.is_none() {
                        sync_error = Some(format!("liked songs: {e}"));
                    }
                }
                if let Ok(collection) = history {
                    reconcile_remote_history(&self.store, &collection.items, started_at);
                } else if let Err(e) = &history {
                    eprintln!("[sync] history: {e}");
                    if sync_error.is_none() {
                        sync_error = Some(format!("history: {e}"));
                    }
                }
                if let Ok(collection) = artists {
                    reconcile_remote_artists(
                        &self.store,
                        &collection.items,
                        collection.complete,
                        started_at,
                    );
                } else if let Err(e) = &artists {
                    eprintln!("[sync] saved artists: {e}");
                    if sync_error.is_none() {
                        sync_error = Some(format!("saved artists: {e}"));
                    }
                }
                if let Ok(collection) = saved_albums {
                    reconcile_remote_saved_albums(
                        &self.store,
                        &collection.items,
                        collection.complete,
                        started_at,
                    );
                } else if let Err(e) = &saved_albums {
                    eprintln!("[sync] saved albums: {e}");
                    if sync_error.is_none() {
                        sync_error = Some(format!("saved albums: {e}"));
                    }
                }
                if let Ok(collection) = saved_playlists {
                    reconcile_remote_saved_playlists(
                        &self.store,
                        &collection.items,
                        collection.complete,
                        started_at,
                    );
                } else if let Err(e) = &saved_playlists {
                    eprintln!("[sync] saved playlists: {e}");
                    if sync_error.is_none() {
                        sync_error = Some(format!("saved playlists: {e}"));
                    }
                }
                if let Ok(collection) = saved_tracks {
                    reconcile_remote_saved_tracks(
                        &self.store,
                        &collection.items,
                        collection.complete,
                        started_at,
                    );
                } else if let Err(e) = &saved_tracks {
                    eprintln!("[sync] saved tracks: {e}");
                    if sync_error.is_none() {
                        sync_error = Some(format!("saved tracks: {e}"));
                    }
                }
                if let Some(err) = sync_error {
                    let title = self.tr("notif_sync_error_title");
                    let body = self.trf("notif_sync_error_body", &[&err]);
                    self.notify_local(ui, "sync-error", "sync-error", title, body, None);
                }
                self.refresh_all_rating_marks();
                self.refresh_library(ui);
                self.refresh_queue(ui);
                self.prune_disliked_queue_if_auto(ui);
                if let Some(id) = self.current_track.as_ref().map(|t| t.id.clone()) {
                    ui.set_liked(self.store.is_liked(&id));
                    ui.set_disliked(self.store.is_disliked(&id));
                }
                self.refresh_detail_liked(ui);
                self.sync_island();
                self.refresh_statistics(ui);
                if self.settings.content.keep_youtube_playlist_offline {
                    self.request_offline_playlist_sync(ui);
                }
                if self.remote_sync_pending {
                    self.remote_sync_pending = false;
                    self.spawn_remote_library_fetch();
                }
                if let Some(track) = self.current_track.clone() {
                    self.request_remote_rating(&track);
                }
            }
            UiEvent::RatingStatus { seq, track, result } => {
                if seq != self.rating_status_seq {
                    return;
                }
                match result {
                    Ok(status) => {
                        // A queued local write wins over an older remote read.
                        if self
                            .store
                            .has_pending_remote_write(RemoteTargetKind::Video, &track.id)
                        {
                            return;
                        }
                        if self.store.rating_of(&track.id) != status {
                            let _ = self.store.set_rating(&track, status);
                            if self.account_has_cookie() {
                                let _ = self
                                    .store
                                    .set_saved_track(&track, status == LikeStatus::Like);
                            }
                            self.refresh_all_rating_marks();
                            self.refresh_library(ui);
                            self.refresh_queue(ui);
                            if status == LikeStatus::Dislike {
                                self.prune_disliked_queue_if_auto(ui);
                            }
                            if self
                                .current_track
                                .as_ref()
                                .map(|t| t.id == track.id)
                                .unwrap_or(false)
                            {
                                ui.set_liked(status == LikeStatus::Like);
                                ui.set_disliked(status == LikeStatus::Dislike);
                            }
                            self.refresh_detail_liked(ui);
                            self.sync_island();
                        }
                    }
                    Err(e) => eprintln!("[rating] status {}: {e}", track.id),
                }
            }
            UiEvent::OutboxFlushed { results, then_sync } => {
                self.outbox_flushing = false;
                let should_sync = then_sync || self.pending_sync_after_outbox;
                self.pending_sync_after_outbox = false;
                let mut first_error: Option<String> = None;
                let now = unix_now();
                for attempt in results {
                    match attempt.result {
                        Ok(()) => {
                            let _ = self.store.ack_remote_write(attempt.id, attempt.action);
                        }
                        Err(e) => {
                            let _ = self
                                .store
                                .fail_remote_write(attempt.id, attempt.action, &e, now);
                            eprintln!("[outbox] remote write failed: {e}");
                            if first_error.is_none() {
                                first_error = Some(e);
                            }
                        }
                    }
                }
                if let Some(err) = first_error {
                    ui.set_status_text(
                        format!("{}: {err}", self.tr("error_rating_sync")).into(),
                    );
                    let title = self.tr("notif_rating_sync_title");
                    let body = self.trf("notif_rating_sync_body", &[&err]);
                    self.notify_local(ui, "rating-sync-error", "sync-error", title, body, None);
                }
                if should_sync {
                    let has_due = self
                        .store
                        .next_remote_write_due_at()
                        .map(|ts| ts <= unix_now())
                        .unwrap_or(false);
                    if has_due {
                        self.spawn_outbox_flush(true);
                    } else {
                        self.spawn_remote_library_fetch();
                    }
                }
            }
            UiEvent::PlaylistSyncFinished { outcomes } => {
                self.playlist_sync_flushing = false;
                let now = unix_now();
                let mut first_error: Option<String> = None;
                let mut any_success = false;
                let mut touched: Vec<i64> = Vec::new();
                for outcome in outcomes {
                    let local_id = outcome.local_playlist_id;
                    if !touched.contains(&local_id) {
                        touched.push(local_id);
                    }
                    match outcome.result {
                        Ok(()) => {
                            any_success = true;
                            if outcome.kind == "delete" {
                                let _ = self.store.ack_playlist_sync(local_id, outcome.revision);
                            } else {
                                let description = outcome
                                    .description_updated
                                    .as_deref()
                                    .filter(|d| !d.trim().is_empty());
                                let _ = self.store.complete_local_playlist_sync(
                                    local_id,
                                    outcome.revision,
                                    &outcome.title,
                                    description,
                                );
                            }
                            if let Some(remote_id) = outcome.remote_playlist_id.as_deref() {
                                eprintln!(
                                    "[playlist-sync] local {} -> {} ok ({})",
                                    local_id, remote_id, outcome.kind
                                );
                            }
                        }
                        Err(e) => {
                            let _ = self.store.fail_playlist_sync(
                                local_id,
                                outcome.revision,
                                &e,
                                now,
                            );
                            eprintln!("[playlist-sync] local {local_id} failed: {e}");
                            if first_error.is_none() {
                                first_error = Some(e);
                            }
                        }
                    }
                }
                if let Some(err) = first_error {
                    ui.set_status_text(
                        format!("{}: {err}", self.tr("error_playlist_sync")).into(),
                    );
                } else if any_success {
                    ui.set_status_text(self.tr("local_sync_done").into());
                }
                if let Some(id) = self.detail_local_id {
                    if touched.contains(&id) {
                        self.apply_local_detail(ui, id);
                    }
                }
                self.refresh_local_playlists(ui);
                if self.playlist_sync_pending {
                    self.playlist_sync_pending = false;
                    self.spawn_playlist_sync_flush();
                } else if self.account_has_cookie()
                    && self
                        .store
                        .next_playlist_sync_due_at()
                        .map(|due| due <= unix_now())
                        .unwrap_or(false)
                {
                    self.spawn_playlist_sync_flush();
                }
            }
            UiEvent::SongInfo {
                seq,
                track_id,
                result,
            } => {
                if !song_info_event_is_current(
                    seq,
                    self.song_info_seq,
                    self.current_track.as_ref().map(|t| t.id.as_str()),
                    &track_id,
                ) {
                    return;
                }
                match result {
                    Ok(info) => {
                        let (thumb, key) = Self::cover_for(
                            &mut self.image_cache,
                            &mut self.requested_images,
                            &self.image_tx,
                            info.author_thumbnail.as_deref(),
                            AUTHOR_THUMB_SIZE,
                        );
                        self.now_author_key = key;
                        let artist_unknown = self
                            .current_track
                            .as_ref()
                            .map(|t| t.artists.trim().is_empty())
                            .unwrap_or(false);
                        apply_song_info_metadata(ui, &info, thumb, artist_unknown);
                        self.receive_credits(ui, &info);
                        self.apply_song_info_album(ui, &track_id, &info);
                        if self.song_info_cache.len() >= 256
                            && !self.song_info_cache.contains_key(&track_id)
                        {
                            self.song_info_cache.clear();
                        }
                        self.song_info_cache.insert(track_id, info);
                    }
                    Err(e) => eprintln!("[songinfo] {track_id}: {e}"),
                }
            }
            UiEvent::TrackByline(info) => self.handle_byline(ui, info),
            UiEvent::TrackAlbumResolved {
                track_id,
                album,
                album_id,
            } => {
                let info = SongInfo {
                    album,
                    album_id,
                    ..Default::default()
                };
                self.apply_song_info_album(ui, &track_id, &info);
            }
            UiEvent::GenrePage { seq, result } => {
                if seq != self.home_view_seq {
                    return;
                }
                ui.set_is_loading(false);
                self.home_overlay_loading = false;
                match result {
                    Ok(page) => {
                        // Filter/replace Home in place: stay on Home (header/chips remain),
                        // publish the genre's shelves as the active Home rows.
                        self.home_overlay_kind = "genre".into();
                        self.home_overlay_title = page.title.clone();
                        self.home_overlay_shortcuts.clear();
                        self.set_home_overlay_genre_sections(&page.sections);
                        self.genre_mix_id = Some(page.id.clone());
                        self.genre_mix_seq = self.genre_mix_seq.wrapping_add(1);
                        self.genre_mix_loading = false;
                        ui.set_genre_mix_loading(false);
                        sync_home_rows_ui(ui, self);
                    }
                    Err(e) => {
                        self.reset_home_overlay(ui);
                        ui.set_home_chip_id("".into());
                        ui.set_home_shortcut_id("".into());
                        ui.set_status_text(format!("{}: {e}", self.tr("error_genre")).into());
                    }
                }
            }
            UiEvent::GenreMix { seq, result } => {
                if seq != self.genre_mix_seq {
                    return;
                }
                self.genre_mix_loading = false;
                ui.set_genre_mix_loading(false);
                let home_genre_feed = self.current_page == "home"
                    && self.home_overlay_kind == "genre"
                    && self.genre_mix_id.is_some();
                if (self.current_page != "detail" && !home_genre_feed) || self.genre_mix_id.is_none()
                {
                    return;
                }
                match result {
                    Ok(tracks) => {
                        let store = &self.store;
                        let tracks = filter_disliked_tracks(tracks, |id| store.is_disliked(id));
                        if let Some(first) = tracks.first().cloned() {
                            let title = if home_genre_feed { self.home_overlay_title.clone() }
                                else { ui.get_detail_title().to_string() };
                            self.play_track_with_source(ui, first, tracks, 0, Some(QueueSource::Other), title);
                        } else {
                            ui.set_status_text(self.tr("genre_mix_not_available").into());
                        }
                    }
                    Err(e) => {
                        ui.set_status_text(
                            format!("{}: {e}", self.tr("genre_mix_not_available")).into(),
                        );
                    }
                }
            }
            UiEvent::MoreAlbums { seq, result } => {
                if seq != self.more_albums_seq {
                    return;
                }
                ui.set_artist_section_loading(false);
                match result {
                    Ok(page) if !page.cards.is_empty() => {
                        self.set_card_list(ListRef::MoreAlbums, &page.cards, COVER_SIZE);
                    }
                    _ => ui.set_more_albums_error(self.tr("artist_section_error").into()),
                }
            }
            UiEvent::Detail { seq, result } => {
                if seq != self.detail_seq {
                    return;
                }
                ui.set_is_loading(false);
                match result {
                    Ok(page) => {
                        self.apply_detail_page(ui, page);
                    }
                    Err(e) => {
                        ui.set_detail_title(self.tr("open_failed").into());
                        ui.set_detail_description(e.into());
                        ui.set_status_text(self.tr("error_load").into());
                    }
                }
            }
            UiEvent::DetailContinuation {
                seq,
                playlist_id,
                result,
            } => {
                if seq != self.detail_more_seq
                    || self.detail_local_id.is_some()
                    || self.detail_playlist_id.as_deref() != Some(playlist_id.as_str())
                    || self
                        .detail_request
                        .as_ref()
                        .map(|(kind, _)| *kind != CardKind::Playlist)
                        .unwrap_or(true)
                {
                    return;
                }
                self.detail_loading_more = false;
                match result {
                    Ok(page) => {
                        let old_token = self.detail_continuation.clone();
                        let old_len = self.detail_tracks.entries.len();
                        if !page.tracks.is_empty() {
                            let mut tracks = self.detail_tracks_vec();
                            tracks.extend(page.tracks);
                            self.set_track_list(ListRef::DetailTracks, &tracks, ROW_COVER_SIZE);
                            self.hydrate_detail_covers();
                        }
                        let next_token = page
                            .continuation
                            .filter(|token| !token.trim().is_empty());
                        if self.detail_tracks.entries.len() == old_len
                            && next_token == old_token
                        {
                            self.detail_continuation = None;
                        } else {
                            self.detail_continuation = next_token;
                        }
                        ui.set_detail_has_more(self.detail_continuation.is_some());
                        self.refresh_detail_liked(ui);
                    }
                    Err(e) => {
                        ui.set_status_text(format!("{}: {e}", self.tr("error_load")).into());
                    }
                }
            }
            UiEvent::QueueContinuation {
                seq,
                playlist_id,
                continuation,
                result,
            } => {
                if seq != self.queue_more_seq
                    || self.queue_playlist_id.as_deref() != Some(playlist_id.as_str())
                    || self.queue_continuation.as_deref() != Some(continuation.as_str())
                {
                    return;
                }
                self.queue_loading_more = false;
                match result {
                    Ok(page) => {
                        let old_len = self.queue.len();
                        if !page.tracks.is_empty() {
                            self.queue.extend(page.tracks);
                            let new_len = self.queue.len();
                            if self.shuffle_on {
                                if self.shuffle_order.len() == old_len {
                                    self.shuffle_order.extend(old_len..new_len);
                                } else if self.shuffle_order.len() != new_len {
                                    let cur = self.queue_index.unwrap_or(0);
                                    self.rebuild_shuffle_order(cur);
                                }
                            }
                            self.refresh_queue(ui);
                        }
                        let next_token = page
                            .continuation
                            .filter(|token| !token.trim().is_empty());
                        if self.queue.len() == old_len
                            && next_token.as_deref() == Some(continuation.as_str())
                        {
                            self.queue_continuation = None;
                        } else {
                            self.queue_continuation = next_token;
                        }
                        self.persist_queue_state();
                        if self.pending_queue_advance {
                            if self.queue.len() > old_len {
                                self.pending_queue_advance = false;
                                let _ = self.step_track(ui, 1);
                            } else if self.queue_continuation.is_some() {
                                self.spawn_queue_continuation_load();
                            } else {
                                self.pending_queue_advance = false;
                                if !self.try_endless_radio(ui) {
                                    self.stop_queue_end(ui);
                                }
                            }
                        } else if self.queue_continuation.is_some() {
                            let _ = self.maybe_load_queue_continuation(ui);
                        }
                    }
                    Err(e) => {
                        eprintln!("[queue] playlist continuation failed: {e}");
                        self.queue_continuation = None;
                        self.persist_queue_state();
                        if self.pending_queue_advance {
                            self.pending_queue_advance = false;
                            if !self.try_endless_radio(ui) {
                                self.stop_queue_end(ui);
                            }
                        }
                    }
                }
            }
            UiEvent::LyricsCache { track_id, provider, source_provider, raw, doc } => {
                let _ = save_cached_with_source(
                    &self.store,
                    &track_id,
                    provider,
                    source_provider,
                    &raw,
                    &doc,
                );
                self.lyrics_cache_bytes = self
                    .store
                    .lyrics_cache_stats()
                    .map(|(_, bytes)| bytes.max(0) as u64)
                    .unwrap_or(self.lyrics_cache_bytes);
                self.cache_ui_dirty = true;
            }
            UiEvent::SharedTrack(result) => match result {
                Ok(track) => {
                    self.play_track_with_source(
                        ui,
                        track.clone(),
                        vec![track],
                        0,
                        Some(QueueSource::SingleTrack),
                        String::new(),
                    );
                }
                Err(e) => {
                    ui.set_status_text(format!("{}: {e}", self.tr("error_open_link")).into());
                }
            },
            UiEvent::Lyrics { seq, result, meta, doc } => {
                if seq != self.lyrics_seq {
                    return;
                }
                ui.set_lyrics_loading(false);
                if let Some(d) = doc {
                    self.apply_lyrics_document(ui, &d, &meta);
                } else {
                    ui.set_lyrics_meta(meta.into());
                    ui.set_lyrics_lines(model_rc(Vec::<LyricLineItem>::new()));
                    ui.set_lyrics_active(-1);
                    ui.set_lyrics_time_ms(0);
                    self.lyrics_lines.clear();
                    self.lyrics_active = -1;
                    self.lyrics_time_ms = 0;
                }
                match result {
                    Ok(lyrics) => {
                        let mut text = lyrics.body.trim().to_string();
                        if !lyrics.footer.trim().is_empty() {
                            if !text.is_empty() {
                                text.push_str("\n\n");
                            }
                            text.push_str(lyrics.footer.trim());
                        }
                        if text.is_empty() {
                        }
                        ui.set_lyrics_text(text.into());
                    }
                    Err(_) => {
                        ui.set_lyrics_text("".into());
                    }
                }
            }
            UiEvent::Radio { seq, result } => {
                if seq != self.radio_seq {
                    return;
                }
                match result {
                    Ok(tracks) => {
                        let store = &self.store;
                        let tracks = filter_disliked_tracks(tracks, |id| store.is_disliked(id));
                        if let Some(first) = tracks.first().cloned() {
                            self.play_track_with_source(
                                ui,
                                first,
                                tracks,
                                0,
                                Some(QueueSource::Other),
                                self.tr("context_radio"),
                            );
                            ui.set_np_tab("queue".into());
                        } else {
                            ui.set_status_text(self.tr("radio_not_found").into());
                        }
                    }
                    Err(_) => {
                        ui.set_status_text(self.tr("radio_start_failed").into());
                    }
                }
            }
            UiEvent::StreamResolved { seq, track, result } => {
                if !playback_result_is_current(
                    self.play_seq, seq, self.current_track.as_ref().map(|t| t.id.as_str()), &track.id,
                ) {
                    return;
                }
                let resolve_elapsed_ms = self
                    .resolve_started_at
                    .map(|t| t.elapsed().as_millis() as u64)
                    .unwrap_or(0);
                self.resolve_started_at = None;
                self.video_recovery = None;
                ui.set_is_loading(false);
                match result {
                    Ok(media) => {
                        playback_log::log(
                            "resolve.done",
                            &format!(
                                "track_id={} title={:?} source={} style={} audio_itag={} audio_ext={} audio_host={} video_itag={:?} video_height={:?} video_host={} hls_host={} video_requested={} elapsed_ms={}",
                                track.id,
                                playback_log::sanitize_text(&track.title),
                                media.source,
                                if self.settings.playback.watch_video_instead_of_playing_audio { "video" } else { "audio" },
                                media.audio_itag,
                                media.audio_extension(),
                                playback_log::url_host(&media.audio_url),
                                media.video_itag,
                                media.video_height,
                                media.video_url.as_deref().map(playback_log::url_host).unwrap_or_default(),
                                media.hls_url.as_deref().map(playback_log::url_host).unwrap_or_default(),
                                media.is_video_track && self.settings.playback.watch_video_instead_of_playing_audio,
                                resolve_elapsed_ms
                            ),
                        );
                        let want_video = self.settings.playback.watch_video_instead_of_playing_audio
                            && media.is_video_track
                            && (media.video_url.is_some() || media.hls_url.is_some());
                        let (video_url, video_muxed) = if want_video {
                            match (media.video_url.clone(), &media.hls_url) {
                                (Some(v), _) if media.video_muxed => (Some(v), true),
                                (Some(v), _) => (Some(v), false),
                                (None, Some(hls)) => (Some(hls.clone()), true),
                                (None, None) => (None, false),
                            }
                        } else {
                            (None, false)
                        };
                        let want_video_window = video_url.is_some();
                        self.current_stream_video_mode = want_video_window;
                        // A new stream invalidates the previous decoded frame/caption immediately,
                        // even when the same rendered player instance is reused for the next track.
                        if self.video_frame_live {
                            self.video_frame_live = false;
                            ui.set_video_frame(Image::default());
                        }
                        if !self.video_subtitle_line.is_empty() {
                            self.video_subtitle_line.clear();
                            ui.set_video_caption("".into());
                        }
                        if self.player.is_none() || self.player_video_mode != want_video_window {
                            if let Some(p) = &self.player {
                                let _ = p.stop();
                            }
                            self.player = None;
                            self.player_video_embedded = false;
                            let created = if want_video_window {
                                // Software-rendered frames uploaded into Slint (Kotlin
                                // VlcVideoFrameSurface parity): no native child HWND, so UI
                                // clipping/z-order/controls behave normally. If libmpv lacks the
                                // render API, keep audio playing instead of opening a detached window.
                                match MpvPlayer::new_video_rendered() {
                                    Ok(p) => {
                                        self.player_video_embedded = true;
                                        Ok(p)
                                    }
                                    Err(e) => {
                                        eprintln!("[video] software video renderer init failed ({e:#}); falling back to audio-only");
                                        self.player_video_embedded = false;
                                        MpvPlayer::new()
                                    }
                                }
                            } else {
                                MpvPlayer::new()
                            };
                            match created {
                                Ok(p) => {
                                    self.player = Some(p);
                                    self.player_video_mode =
                                        want_video_window && self.player_video_embedded;
                                    self.apply_playback_processing();
                                }
                                Err(e) => {
                                    self.fail_playback(ui, "playback_libmpv_missing");
                                    eprintln!("[player] {e:#}");
                                    return;
                                }
                            }
                        }
                        // New stream: reset fade state and enable the incoming fade-in when
                        // crossfade/AutoMix is active.
                        self.fade_stage = playback_effects::FadeStage::None;
                        self.fade_in_started = if playback_effects::effective_crossfade_ms(&self.settings.playback) > 0 {
                            Some(Instant::now())
                        } else {
                            None
                        };
                        let load_result = if let Some(player) = &self.player {
                            if self.player_video_mode {
                                if let Some(vu) = video_url.as_deref() {
                                    if video_muxed {
                                        player.load(vu)
                                    } else {
                                        player.load_with_audio(vu, Some(&media.audio_url))
                                    }
                                } else {
                                    player.load(&media.audio_url)
                                }
                            } else {
                                player.load(&media.audio_url)
                            }
                        } else {
                            return;
                        };
                        let mut load_result = load_result;
                        if load_result.is_err() && self.player_video_mode {
                            if let Some(player) = &self.player {
                                let _ = player.stop();
                            }

                            self.player = None;
                            match MpvPlayer::new() {
                                Ok(p) => {
                                    self.player = Some(p);
                                    self.player_video_mode = false;
                                    self.player_video_embedded = false;
                                    self.apply_playback_processing();
                                    if let Some(player) = &self.player {
                                        load_result = player.load(&media.audio_url);
                                    }
                                }
                                Err(e) => {
                                    self.fail_playback(ui, "playback_libmpv_missing");
                                    eprintln!("[player] {e:#}");
                                    return;
                                }
                            }
                        }
                        let load_mode = if self.player_video_mode {
                            if video_url.is_some() {
                                if video_muxed { "video_muxed" } else { "video_adaptive" }
                            } else {
                                "audio_fallback"
                            }
                        } else {
                            "audio"
                        };
                        playback_log::log(
                            "mpv.load",
                            &format!(
                                "track_id={} title={:?} mode={} audio_host={} video_host={} result={} error={:?}",
                                track.id,
                                playback_log::sanitize_text(&track.title),
                                load_mode,
                                playback_log::url_host(&media.audio_url),
                                video_url.as_deref().map(playback_log::url_host).unwrap_or_default(),
                                if load_result.is_ok() { "ok" } else { "err" },
                                load_result.as_ref().err().map(|e| playback_log::sanitize_text(&e.to_string()))
                            ),
                        );
                        if let Err(e) = load_result {
                            if let Some(player) = &self.player {
                                let _ = player.stop();
                            }
                            self.player = None;
                            self.player_video_mode = false;
                            self.player_video_embedded = false;
                            self.fail_playback(ui, "playback_error");
                            eprintln!("[player] {e:#}");
                            return;
                        }
                        if let Some(player) = &self.player {
                            let _ = player.set_paused(false);
                        }
                        eprintln!(
                            "[stream] resolved track={} source={} audio_itag={} audio_bitrate={} audio_ext={} video_itag={:?} video_height={:?} video={}",
                            track.id,
                            media.source,
                            media.audio_itag,
                            media.audio_bitrate,
                            media.audio_extension(),
                            media.video_itag,
                            media.video_height,
                            want_video_window
                        );
                        self.record_playback_start(ui, &track, &media);
                        self.loaded_at = Some(Instant::now());
                        self.playback_started = false;
                        self.last_playing_pos = self.pending_seek_secs.unwrap_or(0.0).max(0.0);
                        self.stalled_since = None;
                        self.ended = false;
                        let had_playback_error = self.playback_attempt.error_key.is_some();
                        self.playback_attempt.resolved_playing();
                        if had_playback_error {
                            ui.set_status_text("".into());
                        }
                        ui.set_is_playing(true);
                        self.sync_video_surface(ui);
                    }
                    Err(e) => {
                        playback_log::log(
                            "resolve.error",
                            &format!(
                                "track_id={} title={:?} elapsed_ms={} error={}",
                                track.id,
                                playback_log::sanitize_text(&track.title),
                                resolve_elapsed_ms,
                                playback_log::sanitize_text(&e)
                            ),
                        );
                        if let Some(player) = &self.player {
                            let _ = player.stop();
                        }
                        self.player = None;
                        self.player_video_mode = false;
                        self.player_video_embedded = false;
                        self.fail_playback(ui, "stream_resolve_failed");
                        eprintln!("[stream] {e}");
                    }
                }
            }
            UiEvent::StreamRecovered {
                seq,
                track_id,
                attempt,
                audio_only_fallback,
                result,
            } => {
                if !playback_result_is_current(
                    self.play_seq, seq, self.current_track.as_ref().map(|t| t.id.as_str()), &track_id,
                ) {
                    playback_log::log(
                        "recovery.stale",
                        &format!("track_id={track_id} attempt={attempt} reason=play_seq_changed"),
                    );
                    return;
                }
                let matches_recovery = self
                    .video_recovery
                    .as_ref()
                    .map(|r| r.matches_result(&track_id, attempt))
                    .unwrap_or(false);
                if !matches_recovery {
                    playback_log::log(
                        "recovery.stale",
                        &format!("track_id={track_id} attempt={attempt} reason=no_matching_recovery"),
                    );
                    return;
                }
                self.resolve_started_at = None;
                match result {
                    Ok(media) => {
                        playback_log::log(
                            "recovery.resolved",
                            &format!(
                                "track_id={} attempt={} source={} audio_itag={} audio_host={} video_itag={:?} video_host={} hls_host={} fallback_audio_only={}",
                                track_id,
                                attempt,
                                media.source,
                                media.audio_itag,
                                playback_log::url_host(&media.audio_url),
                                media.video_itag,
                                media.video_url.as_deref().map(playback_log::url_host).unwrap_or_default(),
                                media.hls_url.as_deref().map(playback_log::url_host).unwrap_or_default(),
                                audio_only_fallback
                            ),
                        );
                        self.apply_recovered_media(ui, &media, audio_only_fallback);
                    }
                    Err(e) => {
                        playback_log::log(
                            "recovery.resolve_error",
                            &format!(
                                "track_id={} attempt={} error={}",
                                track_id,
                                attempt,
                                playback_log::sanitize_text(&e)
                            ),
                        );
                        self.advance_video_recovery(ui, "resolve_error");
                    }
                }
            }
            UiEvent::SkipSegments { seq, result } => {
                if seq == self.sponsor_seq {
                    match result {
                        Ok(segments) => self.skip_segments = segments,
                        Err(e) => {
                            eprintln!("[sponsorblock] {e}");
                            self.skip_segments.clear();
                        }
                    }
                }
            }
            UiEvent::DownloadProgress {
                track_id,
                title,
                downloaded,
                total,
            } => {
                if !self.downloading.contains(&track_id) {
                    return;
                }
                let mb = downloaded as f64 / 1_048_576.0;
                let text = match total.filter(|t| *t > 0) {
                    Some(total) => {
                        let pct = ((downloaded.min(total) as f64 / total as f64) * 100.0).round() as u32;
                        self.trf(
                            "download_progress",
                            &[
                                &title,
                                &pct.to_string(),
                                &format!("{mb:.1}"),
                                &format!("{:.1}", total as f64 / 1_048_576.0),
                            ],
                        )
                    }
                    None => self.trf(
                        "download_progress_unknown",
                        &[&title, &format!("{mb:.1}")],
                    ),
                };
                ui.set_status_text(text.into());
            }
            UiEvent::DownloadDone {
                track,
                file_path,
                quality,
                result,
            } => {
                self.downloading.remove(&track.id);
                self.download_cancels.remove(&track.id);
                let was_offline = self.offline_active_track.as_deref() == Some(track.id.as_str());
                if was_offline {
                    self.offline_active_track = None;
                }
                match result {
                    Ok(bytes) => {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        let record = DownloadRecord {
                            track: track.clone(),
                            file_path,
                            quality,
                            downloaded_at: now,
                        };
                        if let Err(e) = self.store.save_download(&record) {
                            ui.set_status_text(format!("{}: {e:#}", self.tr("error_download_save")).into());
                            let title = self.tr("notif_download_error_title");
                            let body = self.trf(
                                "notif_download_error_body",
                                &[&track.title, &format!("{e:#}")],
                            );
                            self.notify_local(
                                ui,
                                &format!("download-error:{}", track.id),
                                "download-error",
                                title,
                                body,
                                None,
                            );
                            if was_offline {
                                let _ = self.store.fail_offline_track(
                                    &track.id,
                                    &format!("save download: {e:#}"),
                                    unix_now(),
                                );
                            }
                        } else {
                            if was_offline {
                                let _ = self.store.mark_offline_track_done(&track.id);
                            }
                            ui.set_status_text(
                                self.trf("downloaded_status", &[&track.title, &bytes.to_string()]).into(),
                            );
                            let title = self.tr("notif_download_title");
                            let body = self.trf("notif_download_body", &[&track.title]);
                            self.notify_local(
                                ui,
                                &format!("download:{}", track.id),
                                "download",
                                title,
                                body,
                                None,
                            );
                        }
                        self.refresh_downloaded_list(ui);
                        if was_offline {
                            self.update_offline_playlist_status(ui);
                        }
                        if let Some(id) = self.detail_local_id {
                            self.apply_local_detail(ui, id);
                        }
                    }
                    Err(e) => {
                        if was_offline {
                            if is_cancel_error(&e) {
                                let _ = self.store.reset_offline_track_pending(&track.id, unix_now());
                                if self.settings.content.keep_youtube_playlist_offline {
                                    ui.set_status_text(self.tr("download_cancelled").into());
                                }
                            } else {
                                let _ = self.store.fail_offline_track(&track.id, &e, unix_now());
                                ui.set_status_text(
                                    format!("{}: {e}", self.tr("error_download")).into(),
                                );
                                eprintln!("[offline] download {}: {e}", track.id);
                                let title = self.tr("notif_download_error_title");
                                let body = self.trf("notif_download_error_body", &[&track.title, &e]);
                                self.notify_local(
                                    ui,
                                    &format!("download-error:{}", track.id),
                                    "download-error",
                                    title,
                                    body,
                                    None,
                                );
                            }
                            self.update_offline_playlist_status(ui);
                        } else if is_cancel_error(&e) {
                            ui.set_status_text(self.tr("download_cancelled").into());
                        } else {
                            ui.set_status_text(format!("{}: {e}", self.tr("error_download")).into());
                            eprintln!("[download] {}: {e}", track.id);
                            let title = self.tr("notif_download_error_title");
                            let body = self.trf("notif_download_error_body", &[&track.title, &e]);
                            self.notify_local(
                                ui,
                                &format!("download-error:{}", track.id),
                                "download-error",
                                title,
                                body,
                                None,
                            );
                        }
                    }
                }
                self.sync_track_menu_download(ui, &track.id);
            }
            UiEvent::OfflinePlaylistFetched {
                playlist_id,
                title,
                result,
            } => {
                self.offline_sync_done = self.offline_sync_done.saturating_add(1);
                match result {
                    Ok((fetched_title, tracks)) => {
                        let display_title = if fetched_title.trim().is_empty() {
                            title
                        } else {
                            fetched_title
                        };
                        let now = unix_now();
                        if let Err(e) = self.store.sync_offline_playlist(
                            &playlist_id,
                            &display_title,
                            &tracks,
                            now,
                        ) {
                            eprintln!("[offline] sync playlist {playlist_id}: {e:#}");
                        }
                        // A download row whose file vanished must be re-downloaded.
                        for track in &tracks {
                            if self.store.is_downloaded(&track.id)
                                && !self.download_file_present(&track.id)
                            {
                                let _ = self.store.remove_download(&track.id);
                                let _ = self.store.reset_offline_track_pending(&track.id, now);
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("[offline] playlist {playlist_id} ({title}): {e}");
                        let heading = self.tr("notif_offline_sync_title");
                        let body = self.trf("notif_offline_sync_body", &[&title, &e]);
                        self.notify_local(
                            ui,
                            &format!("offline-sync:{playlist_id}"),
                            "sync-error",
                            heading,
                            body,
                            None,
                        );
                    }
                }
                self.update_offline_playlist_status(ui);
            }
            UiEvent::OfflinePlaylistScanDone => {
                self.offline_sync_in_progress = false;
                self.update_offline_playlist_status(ui);
                if self.offline_sync_pending {
                    self.offline_sync_pending = false;
                    self.request_offline_playlist_sync(ui);
                }
            }
            UiEvent::LastFmLogin(result) => {
                match result {
                    Ok(session) => {
                        let username = self.settings.scrobbling.last_fm.username.clone();
                        self.settings.scrobbling.last_fm.session_key = session.clone();
                        self.settings.scrobbling.last_fm.enabled = true;
                        let _ = self.settings.save(&self.store);
                        sync_settings_to_ui(ui, &self.settings);
                        if let Some(manager) = self.scrobble.clone() {
                            let user = username.clone();
                            let key = session.clone();
                            self.runtime.spawn(async move {
                                let mut guard = manager.lock().await;
                                guard.set_lastfm_session(user, key);
                                guard.set_lastfm_enabled(true);
                            });
                        }
                    }
                    Err(e) => {
                        ui.set_status_text(format!("{}: {e}", self.tr("error_lastfm")).into());
                    }
                }
            }
            UiEvent::Announcements(result) => {
                self.announcements_in_flight = false;
                self.last_announcements_refresh = Some(Instant::now());
                match result {
                    Ok(items) => {
                        self.notifications.set_announcements(items, unix_now());
                        self.refresh_notifications_ui(ui);
                    }
                    Err(e) => {
                        // Offline or invalid feed: keep the cached announcements and stay quiet.
                        eprintln!("[notifications] announcements refresh failed: {e}");
                    }
                }
            }
            UiEvent::UpdateCheck(result) => match result {
                Ok(info) => {
                    if version_newer(&info.version, APP_VERSION) {
                        let title = self.tr("notif_update_title");
                        let body = self.trf("notif_update_body", &[&info.version]);
                        self.notify_local(
                            ui,
                            &format!("update:{}", info.version),
                            "update",
                            title,
                            body,
                            Some(info.url.clone()),
                        );
                        self.pending_update_url = info.url.clone();
                        self.update_status_key = "update_available".into();
                        self.update_status_arg = info.version.clone();
                        ui.set_update_status(self.trf("update_available", &[&info.version]).into());
                        let notes: String = if info.notes.trim().is_empty() {
                            self.tr("update_new_version_fallback")
                        } else {
                            info.notes.chars().take(1400).collect()
                        };
                        ui.set_dlg_kind("confirm".into());
                        ui.set_dlg_section("update-download".into());
                        ui.set_dlg_title(self.tr("dialog_update_title").into());
                        ui.set_dlg_message(
                            self.trf("dialog_update_message", &[&info.version, &notes]).into(),
                        );
                        ui.set_dlg_confirm_label(self.tr("confirm_download").into());
                        ui.set_dlg_dismiss_label(self.tr("later").into());
                        ui.set_dlg_visible(true);
                    } else {
                        self.update_status_key = "update_up_to_date".into();
                        self.update_status_arg.clear();
                        ui.set_update_status(self.tr("update_up_to_date").into());
                    }
                }
                Err(e) => {
                    self.update_status_key = "update_check_failed".into();
                    self.update_status_arg.clear();
                    ui.set_update_status(self.tr("update_check_failed").into());
                    ui.set_status_text(
                        format!("{}: {e}", self.tr("update_check_failed_detail")).into(),
                    );
                }
            },
            UiEvent::Platform(event) => self.handle_platform_event(ui, event),
            UiEvent::MediaSessionOpened(session) => {
                self.media_open_in_flight = false;
                match session {
                    Some(session) => {
                        self.media_session = Some(session);
                        self.media_publish_key = None;
                        self.media_last_publish = None;
                    }
                    None => self.media_open_failed = true,
                }
            }
            UiEvent::MediaCommand(command) => self.handle_media_command(ui, command),
        }
    }

    fn handle_image_event(&mut self, ui: &AppWindow, event: ImageEvent) {
        match event {
            ImageEvent::Loaded {
                key,
                buffer,
                bytes,
            } => {
                let image = Image::from_rgba8(buffer);
                self.image_cache.insert(key.clone(), image.clone(), bytes);
                for (idx, pin_key) in self.pinned_cover_keys.iter().enumerate() {
                    if pin_key.as_deref() == Some(key.as_str()) {
                        let pins = ui.get_pinned_items();
                        if let Some(mut item) = pins.row_data(idx) {
                            item.cover = image.clone();
                            pins.set_row_data(idx, item);
                        }
                    }
                }
                let limit_bytes = image_cache_byte_limit(self.settings.storage.max_song_cache_size_mb);
                // LRU-trim instead of dropping all decoded artwork at the 400-entry mark.
                self.evict_image_cache_lru(limit_bytes);
                // Cache labels are refreshed once per UI tick instead of querying SQLite
                // and rewriting labels for every decoded cover event.
                self.cache_ui_dirty = true;
                self.quick.apply_image(&key, &image);
                for row in &mut self.rows {
                    row.apply_image(&key, &image);
                }
                for row in &mut self.home_overlay_rows {
                    row.apply_image(&key, &image);
                }
                self.account_mixes.apply_image(&key, &image);
                self.search.apply_image(&key, &image);
                self.search_videos.apply_image(&key, &image);
                self.search_suggestions.apply_image(&key, &image);
                self.search_albums.apply_image(&key, &image);
                self.search_artists.apply_image(&key, &image);
                self.search_playlists.apply_image(&key, &image);
                self.liked.apply_image(&key, &image);
                self.disliked.apply_image(&key, &image);
                self.saved_albums.apply_image(&key, &image);
                self.saved_playlists.apply_image(&key, &image);
                self.saved_tracks.apply_image(&key, &image);
                self.local_mix.apply_image(&key, &image);
                self.more_albums.apply_image(&key, &image);
                self.recent.apply_image(&key, &image);
                self.followed_artists.apply_image(&key, &image);
                self.downloaded_tracks.apply_image(&key, &image);
                let queue_image_applied = self.queue_list.apply_image(&key, &image);
                if !queue_image_applied && self.queue_visible_range.is_some() {
                    // A cover for a visible queue row arrived after the queue model was
                    // rebuilt (its keys were dropped): let the next range sync bind it.
                    self.queue_covers_dirty = true;
                }
                self.local_playlists.apply_image(&key, &image);
                self.detail_tracks.apply_image(&key, &image);
                for cards in &mut self.detail_cards {
                    cards.apply_image(&key, &image);
                }
                self.stats_artists.apply_image(&key, &image);
                self.stats_albums.apply_image(&key, &image);
                self.stats_tracks.apply_image(&key, &image);
                if self.accounts.apply_image(&key, &image) {
                    ui.set_account_items(ModelRc::from(self.accounts.model.clone()));
                }
                if self.account_thumb_key.as_deref() == Some(key.as_str()) {
                    ui.set_account_thumb(image.clone());
                }
                if self.detail_cover_key.as_deref() == Some(key.as_str()) {
                    ui.set_detail_cover(image.clone());
                }
                if self.now_author_key.as_deref() == Some(key.as_str()) {
                    ui.set_now_author_thumbnail(image.clone());
                }
                if self.now_cover_key.as_deref() == Some(key.as_str()) {
                    ui.set_now_cover(image.clone());
                    self.sync_island();
                }
                if self.track_menu_cover_key.as_deref() == Some(key.as_str()) {
                    ui.set_track_menu_cover(image.clone());
                }
            }
            ImageEvent::Failed { key } => {
                // Allow a later sync/settings change to retry the same URL instead of
                // leaving it stuck in the requested set forever. Keep any previously shown
                // artwork/thumbnail in place rather than flashing a blank placeholder.
                self.requested_images.remove(&key);
                if self.account_thumb_key.as_deref() == Some(key.as_str()) {
                    self.account_thumb_key = None;
                }
            }
        }
    }

    fn refresh_notifications_ui(&mut self, ui: &AppWindow) {
        let locale = self.settings.content.language.clone();
        let items = self.notifications.view(&locale, unix_now());
        ui.set_notifications(model_rc(items));
        ui.set_notification_unread(self.notifications.unread_count().min(i32::MAX as usize) as i32);
    }

    fn request_announcements(&mut self) {
        if self.announcements_in_flight {
            return;
        }
        self.announcements_in_flight = true;
        self.last_announcements_refresh = Some(Instant::now());
        let tx = self.event_tx.clone();
        let network_settings = self.settings.network.clone();
        self.runtime.spawn(async move {
            let result = notifications::fetch_announcements(&network_settings).await;
            let _ = tx.send(UiEvent::Announcements(result));
        });
    }

    fn notify_local(
        &mut self,
        ui: &AppWindow,
        id: &str,
        kind: &str,
        title: String,
        body: String,
        action_url: Option<String>,
    ) {
        if self
            .notifications
            .add_local(id, kind, title, body, action_url, false, unix_now())
        {
            self.refresh_notifications_ui(ui);
        }
    }

    fn open_notification(&mut self, ui: &AppWindow, view_id: &str) {
        let Some((kind, url)) = self.notifications.open_target(view_id) else {
            return;
        };
        if !url.trim().is_empty() {
            open_external_url(&url);
            return;
        }
        if kind == "download" {
            self.current_page = "library".into();
            ui.set_active_page("library".into());
            ui.set_library_tab("downloaded".into());
            self.refresh_library(ui);
        }
    }

    fn check_for_updates(&mut self, ui: &AppWindow, manual: bool) {
        if self.settings.updates.channel != UpdateChannel::GitHubRelease {
            // F-Droid / nightly channels are Android-only in the old client; desktop updates
            // always come from GitHub Releases. Say so instead of pretending to check.
            ui.set_update_status("Unavailable on desktop".into());
            if manual {
                ui.set_status_text(
                    "F-Droid and Nightly update channels are Android-only; desktop uses GitHub Releases"
                        .into(),
                );
            }
            return;
        }
        self.update_status_key = "update_checking".into();
        self.update_status_arg.clear();
        ui.set_update_status(self.tr("update_checking").into());
        let tx = self.event_tx.clone();
        let network_settings = self.settings.network.clone();
        self.runtime.spawn(async move {
            let result = async {
                let client = network::client_builder(&network_settings)
                    .map_err(|e| e.to_string())?
                    .user_agent(concat!("AiraRust/", env!("CARGO_PKG_VERSION")))
                    .timeout(Duration::from_secs(15))
                    .build()
                    .map_err(|e| e.to_string())?;
                let resp = client
                    .get("https://api.github.com/repos/Nicoap/Aira/releases/latest")
                    .header("Accept", "application/vnd.github+json")
                    .send()
                    .await
                    .map_err(|e| e.to_string())?;
                if !resp.status().is_success() {
                    return Err(format!("HTTP {}", resp.status()));
                }
                let v: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
                let version = v
                    .get("tag_name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .trim_start_matches('v')
                    .to_string();
                if version.is_empty() {
                    return Err("no version in release".to_string());
                }
                let notes = v.get("body").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let url = v
                    .get("html_url")
                    .and_then(|x| x.as_str())
                    .unwrap_or("https://github.com/Nicoap/Aira/releases/latest")
                    .to_string();
                Ok(UpdateInfo { version, notes, url })
            }
            .await;
            let _ = tx.send(UiEvent::UpdateCheck(result));
        });
    }

    /// Keep decoded artwork only for the currently visible page/library tab/Now Playing overlay.
    /// Clamp the UI-reported visible queue window to the current queue length. Returns
    /// `None` while the queue tab is hidden or before Slint has reported a valid window.
    fn queue_cover_range(
        active: bool,
        signal: (i32, i32),
        queue_len: usize,
    ) -> Option<(usize, usize)> {
        if !active || queue_len == 0 {
            return None;
        }
        let (start, end) = signal;
        if start < 0 || end <= start {
            return None;
        }
        let start = (start as usize).min(queue_len);
        let end = (end as usize).min(queue_len);
        (start < end).then_some((start, end))
    }

    /// Hydrate covers only for the currently rendered queue window (viewport + overscan).
    fn tick_queue_cover_window(&mut self, ui: &AppWindow) {
        let active = ui.get_now_visible()
            && !ui.get_app_fullscreen()
            && !ui.get_np_description_tab()
            && ui.get_np_tab().as_str() != "lyrics"
            && (!ui.get_now_maximized() || !ui.get_np_side_collapsed());
        let view = ui.get_queue_results();
        let range = Self::queue_cover_range(active, self.queue_range_signal.get(), view.row_count());
        if range != self.queue_visible_range || view != self.queue_cover_view {
            self.queue_cover_view = view;
            self.queue_visible_range = range;
            self.queue_covers_dirty = true;
        }
        if !self.queue_covers_dirty {
            return;
        }
        self.queue_covers_dirty = false;
        if let Some((start, end)) = self.queue_visible_range {
            // A filtered viewport can span a sparse set of original rows. Hydrating the
            // enclosing range would also download every hidden cover between two matches.
            for row in start..end {
                if let Some(index) = aira_ui::local_search::source_index(&self.queue_cover_view, row) {
                    self.queue_list.hydrate_covers_range(
                        &mut self.image_cache,
                        &mut self.requested_images,
                        &self.image_tx,
                        index,
                        index + 1,
                        QUEUE_VISIBLE_COVER_PRIORITY,
                    );
                }
            }
        }
    }

    fn sync_active_page_covers(&mut self) {
        let page = self.last_ui_page.clone();
        let tab = self.last_ui_library_tab.clone();
        let now_visible = self.last_ui_now_visible;
        let cache = &mut self.image_cache;
        let requested = &mut self.requested_images;
        let queue = &self.image_tx;
        macro_rules! sync_one {
            ($which:expr, $list:expr) => {
                sync_card_list_covers(
                    &mut $list,
                    list_is_active_for($which, &page, &tab, now_visible),
                    cache,
                    requested,
                    queue,
                )
            };
        }
        sync_one!(ListRef::Quick, self.quick);
        for i in 0..self.rows.len() {
            sync_one!(ListRef::Row(i), self.rows[i]);
        }
        for i in 0..MAX_HOME_ROWS {
            sync_one!(ListRef::OverlayRow(i), self.home_overlay_rows[i]);
        }
        sync_one!(ListRef::AccountMixes, self.account_mixes);
        sync_one!(ListRef::Search, self.search);
        sync_one!(ListRef::SearchVideos, self.search_videos);
        sync_one!(ListRef::SearchSuggestions, self.search_suggestions);
        sync_one!(ListRef::SearchAlbums, self.search_albums);
        sync_one!(ListRef::SearchArtists, self.search_artists);
        sync_one!(ListRef::SearchPlaylists, self.search_playlists);
        sync_one!(ListRef::Liked, self.liked);
        sync_one!(ListRef::Disliked, self.disliked);
        sync_one!(ListRef::Recent, self.recent);
        sync_one!(ListRef::FollowedArtists, self.followed_artists);
        sync_one!(ListRef::SavedAlbums, self.saved_albums);
        sync_one!(ListRef::SavedPlaylists, self.saved_playlists);
        sync_one!(ListRef::SavedTracks, self.saved_tracks);
        sync_one!(ListRef::DownloadedTracks, self.downloaded_tracks);
        // Queue rows are virtualized: never hydrate all 600+ rows from the generic pass.
        // Hidden Now Playing drops decoded queue artwork; becoming visible arms the
        // viewport-range hydration in tick_queue_cover_window().
        if !now_visible {
            for key in self.queue_list.release_covers() {
                requested.remove(&key);
            }
            self.queue_visible_range = None;
            self.queue_covers_dirty = false;
        } else {
            self.queue_covers_dirty = true;
        }
        sync_one!(ListRef::LocalPlaylists, self.local_playlists);
        sync_one!(ListRef::LocalMix, self.local_mix);
        sync_one!(ListRef::MoreAlbums, self.more_albums);
        sync_one!(ListRef::DetailTracks, self.detail_tracks);
        for i in 0..self.detail_cards.len() {
            sync_one!(ListRef::DetailCards(i), self.detail_cards[i]);
        }
        sync_one!(ListRef::StatsArtists, self.stats_artists);
        sync_one!(ListRef::StatsAlbums, self.stats_albums);
        sync_one!(ListRef::StatsTracks, self.stats_tracks);
    }

    fn tick_integrations(&mut self, ui: &AppWindow) {
        // Release/rehydrate decoded artwork when the visible page, library tab or Now Playing
        // overlay changes so inactive models do not pin covers for the whole session.
        let active_page = ui.get_active_page();
        let library_tab = ui.get_library_tab();
        let now_visible = ui.get_now_visible();
        if active_page != self.last_ui_page
            || library_tab != self.last_ui_library_tab
            || now_visible != self.last_ui_now_visible
        {
            self.last_ui_page = active_page.to_string();
            self.last_ui_library_tab = library_tab.to_string();
            self.last_ui_now_visible = now_visible;
            self.sync_active_page_covers();
        }
        self.tick_queue_cover_window(ui);
        // Debounced persistence for Settings panel-opacity + island sensitivity slider drags.
        if let Some(at) = self.panel_opacity_save_at {
            if Instant::now() >= at {
                self.panel_opacity_save_at = None;
                let _ = self.settings.save(&self.store);
            }
        }
        if let Some(at) = self.island_sensitivity_save_at {
            if Instant::now() >= at {
                self.island_sensitivity_save_at = None;
                let _ = self.settings.save(&self.store);
            }
        }
        // debounced background brightness/blur reprocessing requested by settings sliders
        if let Some(at) = self.background_dirty_at {
            if Instant::now() >= at {
                self.background_dirty_at = None;
                self.reload_background(ui);
            }
        }
        // Windows/winit may reset DWM caption colors during first activation,
        // monitor changes or Explorer restarts. Re-apply the theme surface colour
        // periodically so the native titlebar always matches the selected theme,
        // but don't poke DWM/Win32 while the window is hidden or minimised.
        if self.last_titlebar_apply.elapsed() >= Duration::from_secs(3) {
            self.last_titlebar_apply = Instant::now();
            if main_window_native_visible(ui) && !ui.window().is_minimized() {
                apply_dark_titlebar(ui, &self.settings);
                // Guard against any shell/toolkit step leaving the main window topmost.
                self.ensure_main_window_normal(ui);
            }
        }
        self.sync_video_surface(ui);
        self.maybe_run_auto_backup(ui);
        if !self.outbox_flushing && self.account_has_cookie() {
            let now = Instant::now();
            let due_check = self
                .last_outbox_check
                .map(|at| now.duration_since(at) >= Duration::from_secs(1))
                .unwrap_or(true);
            if due_check {
                self.last_outbox_check = Some(now);
                if let Some(due) = self.store.next_remote_write_due_at() {
                    if due <= unix_now() {
                        // After a scheduled outbox flush, refresh the remote library
                        // snapshot so acknowledged writes reconcile with YouTube Music.
                        self.spawn_outbox_flush(true);
                    }
                }
                if !self.playlist_sync_flushing {
                    if let Some(due) = self.store.next_playlist_sync_due_at() {
                        if due <= unix_now() {
                            self.spawn_playlist_sync_flush();
                        }
                    }
                }
            }
            let periodic_due = self
                .last_library_sync_at
                .map(|at| at.elapsed() >= Duration::from_secs(300))
                .unwrap_or(true);
            if periodic_due && !self.remote_sync_in_flight && !self.outbox_flushing {
                self.spawn_library_sync();
            }
        }
        if self.notifications.needs_announcements_refresh(unix_now()) {
            let due = self
                .last_announcements_refresh
                .map(|at| at.elapsed() >= Duration::from_secs(60))
                .unwrap_or(true);
            if due {
                self.request_announcements();
            }
        }
        self.tick_offline_playlists(ui);
        if let Some(at) = self.library_refresh_at {
            if at.elapsed() >= Duration::from_millis(700) {
                self.library_refresh_at = None;
                ui.set_library_refreshing(false);
            }
        }
        let playback_loading = self.playback_attempt.resolving
            || self.video_recovery.is_some()
            || self.last_player_loading;
        self.sync_playback_loading(ui, playback_loading);
        self.sync_island_visibility();
        if self.island.is_some()
            && self.island_open
            && !self.island_suppressed
            && self.last_island_periodic_sync.elapsed() >= Duration::from_millis(250)
        {
            self.last_island_periodic_sync = Instant::now();
            self.sync_island();
        }
        self.sync_island_wave_timer();
        self.sync_background_timer(ui);
        if self.cache_ui_dirty {
            self.cache_ui_dirty = false;
            self.sync_cache_ui(ui);
        }
        let detail_playing = self.last_is_playing
            && self
                .current_track
                .as_ref()
                .map(|cur| {
                    self.detail_tracks.entries.iter().any(|c| {
                        c.track
                            .as_ref()
                            .map(|t| t.id == cur.id)
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false);
        if ui.get_detail_is_playing() != detail_playing {
            ui.set_detail_is_playing(detail_playing);
        }
        let now = Instant::now();
        self.tick_tray_popup(ui);
        if let Some(at) = self.island_shrink_at {
            if now >= at {
                self.island_shrink_at = None;
                if !self.island_expanded {
                    if let Some(island) = self.island.clone() {
                        reposition_island(&island, false);
                    }
                }
            }
        }
        self.maybe_autosave_window_state(ui);
        if self.pending_search_focus {
            self.pending_search_focus = false;
            let tick = ui.get_search_focus_tick().wrapping_add(1);
            ui.set_search_focus_tick(tick);
        }
        if let Some(deadline) = self.sleep_deadline {
            if now >= deadline {
                if self.video_recovery.is_some() || self.playback_attempt.resolving {
                    self.cancel_playback_recovery(ui);
                }
                if let Some(player) = &self.player {
                    let _ = player.set_paused(true);
                }
                self.sleep_deadline = None;
                self.sleep_end_of_track = false;
                self.settings.playback.sleep_timer_minutes = 0;
                self.settings.playback.sleep_timer_deadline_epoch = None;
                self.settings.playback.sleep_timer_end_of_track = false;
                let _ = self.settings.save(&self.store);
                self.last_is_playing = false;
                ui.set_is_playing(false);
                self.sleep_done_dialog(ui);
            }
        }
        if self.last_is_playing
            && now.duration_since(self.last_queue_save) >= Duration::from_secs(10)
        {
            self.last_queue_save = now;
            self.persist_queue_state();
        }
        let should_attempt = self
            .discord_last_attempt
            .map(|t| now.duration_since(t) >= Duration::from_secs(15))
            .unwrap_or(true);
        if should_attempt {
            self.discord_last_attempt = Some(now);
            self.update_discord_presence(ui, !self.last_is_playing);
        }
        self.sync_media_session(ui);

        if self.last_is_playing
            && self.scrobbled_seq != self.play_seq
            && self.duration >= 30.0
            && self.current_track.is_some()
        {
            let duration = self.duration.round() as u64;
            let listened = self.current_time.max(0.0).round() as u64;
            if is_scrobble_eligible(duration, listened) {
                self.scrobbled_seq = self.play_seq;
                if let (Some(manager), Some(track)) = (self.scrobble.clone(), self.current_track.clone()) {
                    let scrobble_track = ScrobbleTrack::from_track(&track);
                    let now_epoch = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    self.runtime.spawn(async move {
                        let mut guard = manager.lock().await;
                        let _ = guard
                            .maybe_scrobble_at(&scrobble_track, duration, listened, now_epoch)
                            .await;
                    });
                }
            }
        }
    }

    fn update_discord_presence(&mut self, ui: &AppWindow, paused: bool) {
        if !self.settings.discord.rich_presence_enabled {
            if self.discord.is_some() || !self.discord_key.is_empty() {
                if let Some(mut rpc) = self.discord.take() {
                    let _ = rpc.clear_activity();
                    rpc.close();
                }
                self.discord_key.clear();
            }
            return;
        }
        // Old player closes RPC while paused and reconnects on resume. Keeping
        // a paused activity alive leaves the presence hanging indefinitely in
        // Discord, so clear the activity and drop the IPC connection instead.
        let Some(track) = self.current_track.clone().filter(|_| !paused) else {
            if self.discord.is_some() || !self.discord_key.is_empty() {
                if let Some(mut rpc) = self.discord.take() {
                    let _ = rpc.clear_activity();
                    rpc.close();
                }
                self.discord_key.clear();
            }
            return;
        };
        let key = format!(
            "{}|{}|{}|{}",
            track.id,
            paused,
            self.duration.round() as i64,
            self.settings.discord.rich_presence_enabled
        );
        if self.discord_key == key && self.discord.is_some() {
            return;
        }
        if self.discord.is_none() {
            match DiscordRpc::connect(DEFAULT_APPLICATION_ID) {
                Ok(rpc) => self.discord = Some(rpc),
                Err(_) => return,
            }
        }
        let d = &self.settings.discord;
        let rpc_settings = DiscordRpcSettings {
            button_one_label: d.button_one_label.clone(),
            button_one_url: d.button_one_url.clone(),
            button_one_enabled: d.button_one_enabled,
            button_two_label: d.button_two_label.clone(),
            button_two_url: d.button_two_url.clone(),
            button_two_enabled: d.button_two_enabled,
            small_image_url: d.small_image_url.clone(),
            paused_small_image_url: d.paused_small_image_url.clone(),
            language: self.settings.content.language.clone(),
        };
        let mut builder = DiscordActivity::builder()
            .title(track.title.clone())
            .artist(track.artists.clone())
            .large_image_opt(track.thumbnail.clone())
            .large_text(track.album.clone().unwrap_or_else(|| track.title.clone()))
            .playback(
                (self.current_time * 1000.0).max(0.0) as i64,
                (self.duration * 1000.0).max(0.0) as i64,
                self.settings.playback.playback_speed,
            )
            .paused(paused);
        if let Some(album) = track.album.clone() {
            builder = builder.album(album);
        }
        let activity = builder.settings(&rpc_settings, &track.id).build();
        if let Some(rpc) = &mut self.discord {
            if rpc.set_activity(&activity).is_ok() {
                self.discord_key = key;
            }
        } else {
            let _ = ui;
        }
    }

    fn handle_platform_event(&mut self, ui: &AppWindow, event: platform_win::WindowEvent) {
        match event {
            platform_win::WindowEvent::Hotkey(action) => self.handle_hotkey(ui, action),
            platform_win::WindowEvent::Tray(callback) => {
                use platform_win::TrayNotification;
                match callback.event {
                    TrayNotification::Select
                    | TrayNotification::KeySelect
                    | TrayNotification::DoubleClick => {
                        // A left click dismisses an open tray popup first. If the popup was open,
                        // don't also toggle the main window (matches native menu behaviour).
                        if self.tray_popup_open {
                            self.hide_tray_popup();
                            return;
                        }
                        // Old tray primaryAction: visible & not minimized -> hide to tray;
                        // hidden or minimized -> show, unminimize and bring to foreground.
                        self.toggle_main_window_from_tray(ui);
                    }
                    TrayNotification::ContextMenu => {
                        let cursor = if callback.x != 0 || callback.y != 0 {
                            (callback.x, callback.y)
                        } else {
                            platform_win::cursor_position().unwrap_or((0, 0))
                        };
                        // Right-click toggles the custom Slint tray popup (replaces the blocking
                        // native TrackPopupMenuEx menu, which also risked RefCell re-entrancy).
                        if self.tray_popup_open {
                            // Ignore duplicate context callbacks from the same physical
                            // click (some shell/tray versions send both mouse-up and
                            // context-menu notifications); a later right click closes it.
                            if self.tray_popup_opened_at.elapsed() < Duration::from_millis(350) {
                                return;
                            }
                            self.hide_tray_popup();
                        } else {
                            self.open_tray_popup(ui, cursor);
                        }
                    }
                    TrayNotification::BalloonUserClick => {
                        self.restore_main_window(ui);
                    }
                    _ => {}
                }
            }
            platform_win::WindowEvent::MouseNav(direction) => match direction {
                platform_win::MouseNavDirection::Back => {
                    self.go_back(ui);
                }
                platform_win::MouseNavDirection::Forward => {
                    self.go_forward(ui);
                }
            },
            platform_win::WindowEvent::CopyData(payload) => {
                self.handle_forwarded_payload(ui, &payload)
            }
            platform_win::WindowEvent::FilesDropped(files) => {
                self.handle_wallpaper_files_dropped(ui, files)
            }
            platform_win::WindowEvent::Destroyed => {}
        }
    }

    fn handle_tray_action(&mut self, ui: &AppWindow, action: platform_win::TrayMenuAction) {
        use platform_win::TrayMenuAction;
        match action {
            TrayMenuAction::OpenApp => {
                self.restore_main_window(ui);
            }
            TrayMenuAction::PlayPause => self.toggle_playback(ui),
            TrayMenuAction::Previous => {
                let _ = self.step_track(ui, -1);
            }
            TrayMenuAction::Next => {
                let _ = self.step_track(ui, 1);
            }
            TrayMenuAction::Like => self.toggle_like_current(ui),
            TrayMenuAction::Shuffle => self.toggle_shuffle_state(ui),
            TrayMenuAction::Repeat => self.cycle_repeat_state(ui),
            TrayMenuAction::ToggleMiniPlayer => {
                self.toggle_island(ui);
            }
            TrayMenuAction::Quit => {
                self.persist_queue_state();
                self.save_window_state_now(ui);
                let _ = slint::quit_event_loop();
            }
        }
    }

    fn handle_hotkey(&mut self, ui: &AppWindow, action: platform_win::HotkeyAction) {
        use platform_win::HotkeyAction;
        match action {
            HotkeyAction::PlayPause => self.toggle_playback(ui),
            HotkeyAction::Next => {
                let _ = self.step_track(ui, 1);
            }
            HotkeyAction::Previous => {
                let _ = self.step_track(ui, -1);
            }
            HotkeyAction::VolumeUp => self.adjust_volume(ui, 0.05),
            HotkeyAction::VolumeDown => self.adjust_volume(ui, -0.05),
            HotkeyAction::Mute => {
                self.muted = !self.muted;
                if self.muted {
                    self.saved_volume = self.volume;
                } else {
                    let v = self.saved_volume.clamp(0.0, 1.0);
                    self.volume = v;
                    ui.set_volume(v);
                }
                self.apply_playback_processing();
            }
            HotkeyAction::Like => self.toggle_like_current(ui),
            HotkeyAction::Search => self.open_home_search(ui),
            HotkeyAction::Fullscreen => {
                let fs = ui.window().is_fullscreen();
                ui.window().set_fullscreen(!fs);
                ui.set_app_fullscreen(!fs);
            }
            HotkeyAction::SeekBackward => self.seek_relative(ui, -5.0),
            HotkeyAction::SeekForward => self.seek_relative(ui, 5.0),
            HotkeyAction::Shuffle => self.toggle_shuffle_state(ui),
            HotkeyAction::Repeat => self.cycle_repeat_state(ui),
        }
    }

    fn toggle_playback(&mut self, ui: &AppWindow) {
        self.toggle_play_pause(ui);
    }

    fn toggle_play_pause(&mut self, ui: &AppWindow) {
        if self.video_recovery.is_some() || self.playback_attempt.resolving {
            self.cancel_playback_recovery(ui);
            return;
        }
        if let Some(player) = &self.player {
            let ps = player.state();
            // `core-idle` is also true while mpv is paused, so a paused player
            // must still be toggled instead of being recreated.
            if !ps.eof && (!ps.idle || ps.paused || ps.buffering) {
                let _ = player.toggle_pause();
                // Let the wave bars start their pause fade / resume immediately instead of
                // waiting for the next 100 ms poll (the poll still feeds the authoritative time).
                let now = Instant::now();
                let after = player.state();
                let playing_now = !after.paused && !after.idle && !after.eof;
                self.wave_clock.sync(
                    self.current_time,
                    playing_now,
                    playback_effects::effective_speed(&self.settings.playback),
                    self.duration,
                    now,
                );
                self.update_wave(ui);
                return;
            }
            // A click during the brief idle window before the stall detector fires
            // must not turn a recoverable interruption into a restart from zero.
            if self.playback_started && !self.ended
                && !idle_at_track_end(ps.time, self.last_playing_pos, self.duration)
                && (!ps.eof || self.duration > 0.5)
            {
                let position = interrupted_position(ps.time, self.last_playing_pos);
                self.begin_video_recovery(ui, position, "resume_interruption");
                return;
            }
            self.player = None;
            self.player_video_mode = false;
            self.player_video_embedded = false;
        }
        // A resolve is already in flight for this track: ignore extra play/pause
        // clicks instead of spawning duplicate resolves/orphan error events.
        if self.playback_attempt.ignores_toggle() {
            return;
        }
        if let Some(track) = self.current_track.clone() {
            let queue = if self.queue.is_empty() { vec![track.clone()] } else { self.queue.clone() };
            let idx = self.queue_index.unwrap_or(0).min(queue.len().saturating_sub(1));
            self.play_track(ui, track, queue, idx);
        } else if let Some(track) = self.queue.first().cloned() {
            let queue = self.queue.clone();
            self.play_track(ui, track, queue, 0);
        }
    }

    fn cancel_playback_recovery(&mut self, ui: &AppWindow) {
        playback_log::log("recovery.cancelled_by_user", &format!(
            "track_id={} position_ms={}",
            self.current_track.as_ref().map(|track| track.id.as_str()).unwrap_or(""),
            (self.current_time.max(0.0) * 1000.0) as u64,
        ));
        self.play_seq = self.play_seq.wrapping_add(1);
        self.video_recovery = None;
        self.resolve_started_at = None;
        self.playback_attempt.reset();
        self.failed_playback_tracks.clear();
        self.pending_queue_advance = false;
        self.radio_seq = self.radio_seq.wrapping_add(1);
        self.resume_candidate = self.current_track.as_ref()
            .map(|track| (track.id.clone(), self.current_time.max(0.0)));
        if let Some(player) = &self.player {
            let _ = player.stop();
        }
        self.player = None;
        self.player_video_mode = false;
        self.player_video_embedded = false;
        self.ended = true;
        self.loaded_at = None;
        self.stalled_since = None;
        self.last_is_playing = false;
        ui.set_is_playing(false);
        ui.set_is_loading(false);
    }

    fn toggle_like_current(&mut self, ui: &AppWindow) {
        let Some(track) = self.current_track.clone() else {
            return;
        };
        let target = self.store.rating_of(&track.id).toggled_with(LikeStatus::Like);
        self.apply_track_rating(ui, &track, target);
    }

    fn toggle_dislike_current(&mut self, ui: &AppWindow) {
        let Some(track) = self.current_track.clone() else {
            return;
        };
        let target = self
            .store
            .rating_of(&track.id)
            .toggled_with(LikeStatus::Dislike);
        self.apply_track_rating(ui, &track, target);
    }

    fn adjust_volume(&mut self, ui: &AppWindow, delta: f32) {
        let v = (self.volume + delta).clamp(0.0, 1.0);
        if (v - self.volume).abs() < 0.002 {
            return;
        }
        self.set_volume_level(ui, v);
    }

    fn set_volume_level(&mut self, ui: &AppWindow, v: f32) {
        let v = v.clamp(0.0, 1.0);
        self.volume = v;
        // Keep the last audible level across mute (0.0) so M / right-click can restore it.
        if v > 0.001 {
            self.saved_volume = v;
        }
        if self.muted && v > 0.0 {
            self.muted = false;
        }
        ui.set_volume(v);
        self.apply_playback_processing();
        self.settings.playback.player_volume = v;
        let _ = self.settings.save(&self.store);
    }

    fn toggle_shuffle_state(&mut self, ui: &AppWindow) {
        self.shuffle_on = !self.shuffle_on;
        if self.shuffle_on {
            if !self.queue.is_empty() {
                let cur = self
                    .queue_index
                    .unwrap_or(0)
                    .min(self.queue.len().saturating_sub(1));
                self.rebuild_shuffle_order(cur);
            } else {
                self.shuffle_order.clear();
                self.shuffle_cursor = 0;
            }
        } else {
            self.shuffle_order.clear();
            self.shuffle_cursor = 0;
        }
        if self.settings.playback.save_state_of_playback {
            self.settings.playback.shuffle = self.shuffle_on;
            let _ = self.store.set_setting("shuffle", if self.shuffle_on { "1" } else { "0" });
            let _ = self.settings.save(&self.store);
        }
        ui.set_shuffle_on(self.shuffle_on);
        self.persist_queue_state();
    }

    fn cycle_repeat_state(&mut self, ui: &AppWindow) {
        let next = match self.repeat_mode.as_str() {
            "off" => SettingsRepeatMode::All,
            "all" => SettingsRepeatMode::One,
            _ => SettingsRepeatMode::Off,
        };
        self.apply_repeat_mode(ui, next);
    }

    /// Sets an absolute repeat mode (SMTC `RepeatRequested` sends the mode, not a cycle).
    fn apply_repeat_mode(&mut self, ui: &AppWindow, next: SettingsRepeatMode) {
        self.repeat_mode = next.as_str().to_string();
        if self.settings.playback.save_state_of_playback {
            self.settings.playback.repeat_mode = next;
            let _ = self.store.set_setting("repeat_mode", next.as_str());
            let _ = self.settings.save(&self.store);
        }
        ui.set_repeat_mode(self.repeat_mode.clone().into());
        self.media_last_publish = None;
    }

    fn seek_relative(&mut self, ui: &AppWindow, delta: f64) {
        if self.duration <= 0.5 {
            return;
        }
        self.seek_absolute_seconds(ui, self.current_time + delta);
    }

    /// Seeks to an absolute position in seconds (shared by the ±5 s shortcut and SMTC seek).
    fn seek_absolute_seconds(&mut self, ui: &AppWindow, target: f64) {
        if self.duration <= 0.5 {
            return;
        }
        let target = target.clamp(0.0, self.duration);
        self.note_playback_seek(target);
        if let Some(player) = &self.player {
            let _ = player.seek_absolute(target);
        }
        self.seek_hold_until = Instant::now() + Duration::from_millis(1200);
        self.current_time = target;
        let frac = (target / self.duration).clamp(0.0, 1.0) as f32;
        self.position_frac = frac;
        ui.set_position(frac);
        let text = format_duration(target as u32);
        self.last_position_text = text.clone();
        ui.set_position_text(text.into());
        self.wave_clock.seek(target, Instant::now());
        self.media_last_publish = None;
    }

    fn note_playback_seek(&mut self, target: f64) {
        self.last_playing_pos = target;
        self.stalled_since = None;
        if let Some(rec) = self.video_recovery.as_mut() {
            rec.position_secs = target;
            rec.progress_from = None;
            rec.corrective_seek_sent = false;
            self.pending_seek_secs = Some(target);
        }
    }

    /// Lazily opens the Windows media session once the main window has a native handle. The
    /// WinRT initialization runs on a helper thread so a slow/failed SMTC never blocks the UI.
    fn ensure_media_session(&mut self, ui: &AppWindow) {
        if self.media_session.is_some() || self.media_open_in_flight || self.media_open_failed {
            return;
        }
        let now = Instant::now();
        if let Some(at) = self.media_last_open_attempt {
            if now.duration_since(at) < Duration::from_millis(500) {
                return;
            }
        }
        let Some(hwnd) = main_window_hwnd(ui) else {
            return;
        };
        self.media_last_open_attempt = Some(now);
        let proxy = self.image_proxy.lock().ok().and_then(|guard| guard.clone());
        let command_tx = std::sync::Mutex::new(self.event_tx.clone());
        let result_tx = self.event_tx.clone();
        let spawned = std::thread::Builder::new()
            .name("Aira-Media-Open".to_string())
            .spawn(move || {
                let session = media_session::MediaSession::open(hwnd, proxy, move |command| {
                    if let Ok(tx) = command_tx.lock() {
                        let _ = tx.send(UiEvent::MediaCommand(command));
                    }
                });
                let _ = result_tx.send(UiEvent::MediaSessionOpened(session));
            });
        match spawned {
            Ok(_) => self.media_open_in_flight = true,
            Err(error) => {
                eprintln!("[smtc] could not spawn media-session opener: {error}");
                self.media_open_failed = true;
            }
        }
    }

    fn media_navigation_availability(&self) -> (bool, bool) {
        let len = self.queue.len();
        let has_track = self.current_track.is_some();
        let shuffle_active = self.shuffle_on && len > 0 && self.shuffle_order.len() == len;
        let effective_index = if shuffle_active {
            self.shuffle_cursor
        } else {
            self.queue_index.unwrap_or(0)
        };
        media_session::navigation_availability(
            media_session::MediaRepeat::from_app_str(&self.repeat_mode),
            len,
            effective_index,
            has_track,
        )
    }

    /// Mirrors Kotlin DesktopApp's `combine(nowPlaying, controlState, timelineRefresh)`:
    /// publish immediately on any visible/control change and otherwise every 5 seconds.
    fn sync_media_session(&mut self, ui: &AppWindow) {
        self.ensure_media_session(ui);
        if self.media_session.is_none() {
            return;
        }
        let (can_go_next, can_go_previous) = self.media_navigation_availability();
        let repeat = media_session::MediaRepeat::from_app_str(&self.repeat_mode);
        // A loadfile command and the optimistic UI state do not imply decoded playback.
        // Keep the confirmed load through pause, invalidate it on retry or track change.
        let ready = media_load_ready(self.media_ready_load, self.play_seq, self.loaded_at,
            self.ended || self.video_recovery.is_some() || self.player.is_none());
        let track = self.current_track.as_ref().filter(|_| ready);
        if track.is_none() && self.media_publish_key.as_ref().is_some_and(|k| k.track_id.is_none()) {
            return;
        }
        let title = track.map(|t| t.title.clone());
        let artist = track.map(|t| t.artists.clone());
        let album = track.and_then(|t| t.album.clone());
        let artwork_uri = track.and_then(|t| t.thumbnail.clone());
        let duration_ms = (self.duration.max(0.0) * 1000.0).round() as i64;
        let position_ms = (self.current_time.max(0.0) * 1000.0).round() as i64;
        let is_playing = ready && self.last_is_playing;
        let key = MediaPublishKey {
            track_id: track.map(|t| t.id.clone()),
            title: title.clone().unwrap_or_default(),
            artist: artist.clone().unwrap_or_default(),
            album: album.clone(),
            artwork_uri: artwork_uri.clone(),
            is_playing,
            can_go_next,
            can_go_previous,
            duration_ms,
            shuffle_enabled: self.shuffle_on,
            repeat_mode: repeat,
        };
        let now = Instant::now();
        let due = self.media_publish_key.as_ref() != Some(&key)
            || (is_playing
                && self
                    .media_last_publish
                    .map(|at| {
                        now.duration_since(at)
                            >= Duration::from_millis(media_session::TIMELINE_REFRESH_INTERVAL_MS)
                    })
                    .unwrap_or(true));
        if !due {
            return;
        }
        self.media_publish_key = Some(key);
        self.media_last_publish = Some(now);
        let snapshot = media_session::MediaSnapshot {
            title,
            artist,
            album,
            artwork_uri,
            is_playing,
            can_go_next,
            can_go_previous,
            duration_ms,
            position_ms,
            shuffle_enabled: self.shuffle_on,
            repeat_mode: repeat,
        };
        if let Some(session) = self.media_session.as_ref() {
            session.update(snapshot);
        }
    }

    /// Handles a Windows media flyout / hardware media-key request on the UI thread.
    fn handle_media_command(&mut self, ui: &AppWindow, command: media_session::MediaCommand) {
        use media_session::{MediaCommand, MediaRepeat};
        match command {
            MediaCommand::Play => {
                if !self.last_is_playing {
                    self.toggle_play_pause(ui);
                }
            }
            MediaCommand::Pause => {
                if self.last_is_playing || self.playback_attempt.resolving || self.video_recovery.is_some() {
                    self.toggle_play_pause(ui);
                }
            }
            MediaCommand::Stop => self.stop_from_media_session(ui),
            MediaCommand::Next => {
                let _ = self.step_track(ui, 1);
            }
            MediaCommand::Previous => {
                let _ = self.step_track(ui, -1);
            }
            MediaCommand::SeekTo(position_ms) => {
                let duration_ms = (self.duration.max(0.0) * 1000.0).round() as i64;
                if duration_ms > 0 {
                    let target = position_ms.clamp(0, duration_ms) as f64 / 1000.0;
                    self.seek_absolute_seconds(ui, target);
                }
            }
            MediaCommand::SetShuffle(enabled) => {
                if self.shuffle_on != enabled {
                    self.toggle_shuffle_state(ui);
                    self.media_last_publish = None;
                }
            }
            MediaCommand::SetRepeat(mode) => {
                let next = match mode {
                    MediaRepeat::Off => SettingsRepeatMode::Off,
                    MediaRepeat::All => SettingsRepeatMode::All,
                    MediaRepeat::One => SettingsRepeatMode::One,
                };
                if self.repeat_mode != mode.as_app_str() {
                    self.apply_repeat_mode(ui, next);
                }
            }
        }
    }

    /// Kotlin `PlayerEvent.Stop`: stops playback and clears the current track/now-playing
    /// state, which makes the media session disable and clear its display.
    fn stop_from_media_session(&mut self, ui: &AppWindow) {
        self.finish_watch_session(true, None);
        self.now_cover_key = None;
        self.media_ready_load = None;
        self.play_seq = self.play_seq.wrapping_add(1);
        self.failed_playback_tracks.clear();
        self.pending_queue_advance = false;
        self.radio_seq = self.radio_seq.wrapping_add(1);
        self.resume_candidate = None;
        if let Some(player) = &self.player {
            let _ = player.stop();
        }
        self.player = None;
        self.player_video_mode = false;
        self.player_video_embedded = false;
        self.last_is_playing = false;
        self.ended = true;
        self.loaded_at = None;
        self.current_track = None;
        self.current_time = 0.0;
        self.duration = 0.0;
        self.position_frac = 0.0;
        self.pending_seek_secs = None;
        self.video_recovery = None;
        self.current_stream_video_mode = false;
        self.last_playing_pos = 0.0;
        self.resolve_started_at = None;
        playback_log::log("stop", "reason=media_session_stop");
        self.playback_attempt.reset();
        self.fade_stage = playback_effects::FadeStage::None;
        self.fade_in_started = None;
        self.wave_clock.sync(
            0.0,
            false,
            playback_effects::effective_speed(&self.settings.playback),
            0.0,
            Instant::now(),
        );
        ui.set_is_playing(false);
        ui.set_is_loading(false);
        ui.set_position(0.0);
        ui.set_position_text("0:00".into());
        ui.set_duration_text("0:00".into());
        ui.set_now_title(self.tr("select_a_track").into());
        ui.set_now_track_id("".into());
        clear_now_metadata(ui);
        ui.set_liked(false);
        ui.set_disliked(false);
        ui.set_now_cover(Image::default());
        self.media_publish_key = None;
        self.media_last_publish = None;
        self.restore_default_theme(ui);
        self.sync_island();
    }

    fn handle_forwarded_payload(&mut self, ui: &AppWindow, payload: &str) {
        self.restore_main_window(ui);
        if payload.trim().is_empty() {
            return;
        }
        let Ok(link) = platform_win::parse_deep_link(payload) else {
            return;
        };
        self.handle_deep_link(ui, link);
    }

    fn handle_deep_link(&mut self, ui: &AppWindow, link: platform_win::DeepLink) {
        use platform_win::DeepLinkRoute;
        self.restore_main_window(ui);
        match link.route {
            DeepLinkRoute::Restore => {}
            DeepLinkRoute::Open { url } | DeepLinkRoute::External { url } => {
                // Old open-app/https://aira.app/app/... links forwarded the inner URL to the same
                // router; only follow it when it resolves to a real in-app route (never recurse
                // into another External).
                if url.starts_with("aira://")
                    || url.starts_with("wavora://")
                    || url.starts_with("http://")
                    || url.starts_with("https://")
                {
                    if let Ok(inner) = platform_win::parse_deep_link(&url) {
                        if !matches!(inner.route, DeepLinkRoute::External { .. }) {
                            self.handle_deep_link(ui, inner);
                        }
                    }
                }
            }
            DeepLinkRoute::Notification { .. } => {}
            DeepLinkRoute::Search { query } => {
                ui.set_active_page("home".into());
                ui.set_home_scroll_y(0.0);
                ui.set_search_field_active(false);
                ui.set_search_tab("all".into());
                ui.set_search_text(query.clone().into());
                self.current_page = "home".into();
                self.run_search(ui, &query);
            }
            DeepLinkRoute::Album { id } => self.open_detail(ui, CardKind::Album, id),
            DeepLinkRoute::Playlist { id } => {
                // Old App.kt: OLAK5uy_* is an album browse id, playlists are VL-prefixed.
                if id.starts_with("OLAK5uy_") {
                    self.open_detail(ui, CardKind::Album, id);
                } else if id.starts_with("VL") {
                    self.open_detail(ui, CardKind::Playlist, id);
                } else {
                    self.open_detail(ui, CardKind::Playlist, format!("VL{id}"));
                }
            }
            DeepLinkRoute::Artist { id } => self.open_detail(ui, CardKind::Artist, id),
            DeepLinkRoute::Channel { id } => {
                if id.starts_with("UC") {
                    self.open_detail(ui, CardKind::Artist, id);
                } else {
                    ui.set_status_text(self.tr("link_unsupported").into());
                }
            }
            DeepLinkRoute::Track { id } | DeepLinkRoute::Watch { video_id: id } => {
                // Old loadSharedMediaItem: fetch full metadata by video id and play it as a
                // single shared track queue instead of synthesizing title = id.
                let catalog = self.catalog.clone();
                let tx = self.event_tx.clone();
                let video_id = id.clone();
                self.runtime.spawn(async move {
                    let result = catalog
                        .shared_track(&video_id)
                        .await
                        .map_err(|e| format!("{e:#}"));
                    let _ = tx.send(UiEvent::SharedTrack(result));
                });
            }
            DeepLinkRoute::Unknown { .. } => {
                ui.set_status_text(self.tr("link_unsupported").into());
            }
        }
    }

    fn run_search(&mut self, ui: &AppWindow, query: &str) {
        let q = query.trim();
        if q.is_empty() {
            return;
        }
        let _ = self.store.add_search_history(q);
        self.refresh_search_history(ui);
        self.suggest_seq += 1;
        let seq = next_request_seq(&mut self.search_seq);
        self.set_card_list(ListRef::SearchSuggestions, &[], 80);
        ui.set_search_suggestion_terms(model_rc(Vec::<slint::SharedString>::new()));
        ui.set_is_loading(true);
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        let query_owned = q.to_string();
        self.runtime.spawn(async move {
            let result = catalog
                .search_all(&query_owned)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::Search { seq, result });
        });
    }

    fn rebuild_shuffle_order(&mut self, current: usize) {
        let len = self.queue.len();
        self.shuffle_order = (0..len).collect();
        self.shuffle_cursor = 0;
        if len == 0 {
            return;
        }
        if let Some(pos) = self.shuffle_order.iter().position(|&i| i == current) {
            self.shuffle_order.swap(0, pos);
        }
        let mut seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            | 1;
        for i in (1..len).rev() {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let j = 1 + ((seed >> 33) as usize % i);
            self.shuffle_order.swap(i, j);
        }
    }

    fn detail_tracks_vec(&self) -> Vec<Track> {
        self.detail_tracks
            .entries
            .iter()
            .filter_map(|c| c.track.clone())
            .collect()
    }

    fn detail_first_track(&self) -> Option<Track> {
        self.detail_tracks_vec().into_iter().next()
    }

    fn clear_queue_source(&mut self) {
        self.queue_context.clear();
        self.queue_playlist_id = None;
        self.queue_continuation = None;
        self.queue_local_source = false;
        self.queue_access = QueueAccess::Auto;
        self.queue_loading_more = false;
        self.pending_queue_advance = false;
        self.queue_more_seq = self.queue_more_seq.wrapping_add(1);
    }

    fn apply_queue_source(&mut self, source: QueueSource) {
        self.queue_access = source.access();
        self.queue_playlist_id = None;
        self.queue_continuation = None;
        self.queue_local_source = false;
        self.queue_loading_more = false;
        self.pending_queue_advance = false;
        self.queue_more_seq = self.queue_more_seq.wrapping_add(1);
        match source {
            QueueSource::RemotePlaylist {
                playlist_id,
                continuation,
                ..
            } => {
                if !playlist_id.trim().is_empty() {
                    self.queue_playlist_id = Some(playlist_id);
                    self.queue_continuation =
                        continuation.filter(|token| !token.trim().is_empty());
                }
            }
            QueueSource::LocalPlaylist { .. } => self.queue_local_source = true,
            QueueSource::Album { .. } | QueueSource::SingleTrack | QueueSource::Other => {}
        }
    }

    /// Automatically built queues must never contain disliked tracks. Keeps the currently
    /// playing entry and remaps `queue_index`/shuffle state; explicit playlist and single-track
    /// queues are left untouched. Refreshes the queue UI and persisted snapshot when pruned.
    fn prune_disliked_queue_if_auto(&mut self, ui: &AppWindow) -> bool {
        if self.queue.is_empty() || !should_prune_disliked_queue(self.queue_access) {
            return false;
        }
        let store = &self.store;
        let removed = prune_disliked_from_auto_queue(
            &mut self.queue,
            &mut self.queue_index,
            &mut self.shuffle_order,
            &mut self.shuffle_cursor,
            |id| store.is_disliked(id),
        );
        if removed {
            self.refresh_queue(ui);
            self.persist_queue_state();
        }
        removed
    }

    fn queue_has_pending_continuation(&self) -> bool {
        self.queue_playlist_id.is_some()
            && self
                .queue_continuation
                .as_deref()
                .map(|token| !token.trim().is_empty())
                .unwrap_or(false)
    }

    fn spawn_queue_continuation_load(&mut self) {
        if self.queue_loading_more {
            return;
        }
        let Some(playlist_id) = self.queue_playlist_id.clone() else {
            return;
        };
        let Some(continuation) = self
            .queue_continuation
            .clone()
            .filter(|token| !token.trim().is_empty())
        else {
            return;
        };
        self.queue_loading_more = true;
        self.queue_more_seq = self.queue_more_seq.wrapping_add(1);
        let seq = self.queue_more_seq;
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            let result = catalog
                .playlist_continuation(&playlist_id, &continuation)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::QueueContinuation {
                seq,
                playlist_id,
                continuation,
                result,
            });
        });
    }

    fn maybe_load_queue_continuation(&mut self, _ui: &AppWindow) -> bool {
        if !self.queue_has_pending_continuation() {
            return false;
        }
        if self.queue_loading_more {
            return true;
        }
        let len = self.queue.len();
        if len == 0 {
            return false;
        }
        let cur = self.queue_index.unwrap_or(0).min(len - 1);
        if !should_preload_queue_continuation(len, cur) {
            return false;
        }
        self.spawn_queue_continuation_load();
        true
    }

    fn play_track(&mut self, ui: &AppWindow, track: Track, queue: Vec<Track>, index: usize) {
        self.play_track_with_source(ui, track, queue, index, None, String::new());
    }

    fn play_track_with_source(
        &mut self,
        ui: &AppWindow,
        track: Track,
        queue: Vec<Track>,
        index: usize,
        source: Option<QueueSource>,
        context: String,
    ) {
        self.play_seq = self.play_seq.wrapping_add(1);
        self.video_recovery = None;
        self.pending_queue_advance = false;
        self.radio_seq = self.radio_seq.wrapping_add(1);
        self.failed_playback_tracks.clear();
        // "Play explicit content" off: skip tracks whose title/album carries explicit markers,
        // wrapping forward to the next allowed queue entry instead of starting playback.
        if explicit_track_blocked(&self.settings, &track) {
            let len = queue.len();
            let mut replacement = None;
            if len > 1 {
                for step in 1..len {
                    let idx = (index + step) % len;
                    if !explicit_track_blocked(&self.settings, &queue[idx]) {
                        replacement = Some(idx);
                        break;
                    }
                }
            }
            if let Some(idx) = replacement {
                let next = queue[idx].clone();
                return self.play_track_with_source(ui, next, queue, idx, source, context);
            }
            if let Some(player) = &self.player {
                let _ = player.stop();
            }
            self.finish_watch_session(false, None);
            self.player = None;
            self.player_video_mode = false;
            self.player_video_embedded = false;
            self.ended = true;
            self.loaded_at = None;
            self.last_is_playing = false;
            self.playback_attempt.reset();
            self.fade_stage = playback_effects::FadeStage::None;
            self.fade_in_started = None;
            ui.set_is_playing(false);
            ui.set_is_loading(false);
            self.restore_default_theme(ui);
            ui.set_status_text(self.tr("explicit_skipped").into());
            return;
        }
        if let Some(player) = &self.player {
            let _ = player.stop();
        }
        self.finish_watch_session(true, None);
        self.fade_stage = playback_effects::FadeStage::None;
        self.fade_in_started = None;
        self.stream_retry_count = 1;
        self.playback_start_recorded = false;
        self.video_recovery = None;
        self.current_stream_video_mode = false;
        self.last_playing_pos = 0.0;
        self.resolve_started_at = None;
        self.last_position_log_at = None;
        self.last_player_state_log.clear();
        let queue_changed = self.queue.len() != queue.len()
            || self.queue.iter().zip(&queue).any(|(a, b)| a.id != b.id);
        let effective_access = match source.as_ref() {
            Some(source) => source.access(),
            None if queue_changed => QueueAccess::Auto,
            None => self.queue_access,
        };
        // Automatic/recommendation queues exclude disliked tracks, except the explicitly
        // clicked current entry (a deliberate single-track play is always allowed).
        let (queue, index) = if effective_access == QueueAccess::Auto {
            let store = &self.store;
            filter_auto_queue_tracks(queue, index, |id| store.is_disliked(id))
        } else {
            (queue, index)
        };
        // Entering a specific album/playlist applies its bound theme preset; entering an
        // auto/radio/mix/single/unrelated source restores the user's default theme. When the
        // same queue continues (next/previous step, no explicit source, queue unchanged) the
        // current binding state stays untouched.
        let theme_entry: Option<Option<String>> = match &source {
            Some(src) => Some(src.binding_key()),
            None if queue_changed => Some(None),
            None if self.theme_binding_active_source.is_none() => self
                .queue_playlist_id
                .as_ref()
                .filter(|id| !id.trim().is_empty())
                .map(|id| Some(format!("playlist:{id}"))),
            None => None,
        };
        if queue_changed {
            self.clear_queue_source();
        }
        if source.is_some() {
            self.queue_context = context;
        } else if queue_changed && queue.len() > 1 {
            self.queue_context = self.tr("context_queue");
        }
        ui.set_now_context(self.queue_context.clone().into());
        self.queue = queue;
        self.queue_index = Some(index);
        if let Some(source) = source {
            self.apply_queue_source(source);
        }
        if let Some(binding_key) = theme_entry {
            self.enter_playback_theme_source(ui, binding_key.as_deref());
        }
        if self.shuffle_on {
            if queue_changed || self.shuffle_order.len() != self.queue.len() {
                self.rebuild_shuffle_order(index);
            } else if let Some(pos) = self.shuffle_order.iter().position(|&i| i == index) {
                self.shuffle_cursor = pos;
            }
        } else {
            self.shuffle_order.clear();
            self.shuffle_cursor = 0;
        }
        self.current_track = Some(track.clone());
        playback_log::log(
            "play",
            &format!(
                "track_id={} title={:?} artists={:?} duration_secs={:?} quality={} video_quality={} include_video={} direct_stream={} queue_index={}/{} access={:?}",
                track.id,
                playback_log::sanitize_text(&track.title),
                playback_log::sanitize_text(&track.artists),
                track.duration_secs,
                self.audio_quality,
                self.settings.playback.video_quality.as_str(),
                self.settings.playback.watch_video_instead_of_playing_audio,
                self.settings.network.direct_stream_enabled,
                index,
                self.queue.len(),
                effective_access
            ),
        );
        self.playback_attempt.begin_resolve();
        let seq = self.play_seq;
        ui.set_now_title(track.title.clone().into());
        ui.set_now_track_id(now_track_id_for(&track.id).into());
        apply_now_metadata(ui, &track, &self.settings.content.language);
        self.request_song_info(ui, &track);
        let liked = self.store.is_liked(&track.id);
        ui.set_liked(liked);
        ui.set_disliked(self.store.is_disliked(&track.id));
        self.request_remote_rating(&track);
        let dur_secs = track.duration_secs.unwrap_or(0);
        let dur_text = format_duration(dur_secs);
        let resume_pos = self
            .resume_candidate
            .take()
            .filter(|(id, pos)| id == &track.id && *pos > 0.5)
            .map(|(_, pos)| pos)
            .map(|pos| if dur_secs > 0 { pos.clamp(0.0, dur_secs as f64) } else { pos });
        self.pending_seek_secs = resume_pos;
        let start_time = resume_pos.unwrap_or(0.0);
        let start_frac = if dur_secs > 0 { (start_time / dur_secs as f64).clamp(0.0, 1.0) as f32 } else { 0.0 };
        let start_text = format_duration(start_time as u32);
        ui.set_is_loading(true);
        ui.set_is_playing(false);
        ui.set_position(start_frac);
        ui.set_position_text(start_text.clone().into());
        ui.set_duration_text(dur_text.clone().into());
        self.position_frac = start_frac;
        self.current_time = start_time;
        self.duration = dur_secs as f64;
        // Restart the wave clock for the new track: phase resets, amplitude envelope grows
        // from zero as soon as mpv reports playback; resume-in-track stays anchored at its
        // start offset while loading.
        let wave_now = Instant::now();
        self.wave_clock.reset_for_track(wave_now, dur_secs as f64);
        self.wave_last_pos_sec = u64::MAX;
        self.wave_island_sec = u64::MAX;
        self.wave_last_frac = -1.0;
        self.wave_clock.sync(
            start_time,
            false,
            playback_effects::effective_speed(&self.settings.playback),
            dur_secs as f64,
            wave_now,
        );
        if resume_pos.is_some() {
            self.seek_hold_until = Instant::now() + Duration::from_millis(1400);
        }
        self.loaded_at = None;
        self.playback_started = false;
        self.ended = false;
        self.stalled_since = None;
        self.lyrics_synced = false;
        self.lyrics_lines.clear();
        self.lyrics_active = -1;
        self.lyrics_time_ms = 0;
        self.last_position_text = start_text;
        self.last_duration_text = dur_text;
        self.lyrics_seq += 1;
        self.skip_segments.clear();
        self.skip_tracker.reset();
        self.sponsor_seq += 1;
        ui.set_lyrics_loading(false);
        ui.set_lyrics_text("".into());
        ui.set_lyrics_meta("".into());
        ui.set_lyrics_lines(model_rc(Vec::<LyricLineItem>::new()));
        ui.set_lyrics_active(-1);
        ui.set_lyrics_time_ms(0);
        if lyrics_visible(ui) {
            self.request_lyrics(ui, track.clone());
        }
        self.request_now_images(ui);
        self.refresh_queue(ui);
        self.persist_queue_state();
        let _ = self.maybe_load_queue_continuation(ui);
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        let quality = self.audio_quality.clone();
        let video_quality = self.settings.playback.video_quality.as_str().to_string();
        let include_video = self.settings.playback.watch_video_instead_of_playing_audio;
        let track_id = track.id.clone();
        if self.settings.sponsor_block.enabled {
            let categories: Vec<String> = self
                .settings
                .sponsorblock_enabled_categories()
                .into_iter()
                .map(str::to_string)
                .collect();
            if !categories.is_empty() {
                let sponsor_seq = self.sponsor_seq;
                let sb_tx = self.event_tx.clone();
                let sb_id = track_id.clone();
                let network_settings = self.settings.network.clone();
                self.runtime.spawn(async move {
                    let result = async {
                        let builder = network::client_builder(&network_settings)?;
                        let client = builder.build()?;
                        fetch_skip_segments(&client, &sb_id, &categories).await
                    }
                    .await
                    .map_err(|e| format!("{e:#}"));
                    let _ = sb_tx.send(UiEvent::SkipSegments {
                        seq: sponsor_seq,
                        result,
                    });
                });
            }
        }
        if let Some(record) = self
            .store
            .download_record(&track.id)
            .ok()
            .flatten()
            .filter(|r| Path::new(&r.file_path).exists())
        {
            let media = downloaded_playback_media(&record.track.id, record.file_path);
            let _ = self.event_tx.send(UiEvent::StreamResolved {
                seq,
                track,
                result: Ok(media),
            });
            return;
        }
        // "Tracks to preload": use a resolved media entry prepared for the next queue entry.
        let preload_key = format!(
            "{}:{}:{}:{}:{}",
            track.id,
            quality,
            video_quality,
            include_video,
            self.settings.network.direct_stream_enabled
        );
        let preloaded = self
            .preloaded_streams
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&preload_key))
            .filter(|(at, _)| at.elapsed() <= PRELOADED_STREAM_MAX_AGE);
        if let Some((_, media)) = preloaded {
            playback_log::log(
                "preload.hit",
                &format!(
                    "track_id={} source={} audio_host={} video_host={}",
                    media.video_id,
                    media.source,
                    playback_log::url_host(&media.audio_url),
                    media.video_url.as_deref().map(playback_log::url_host).unwrap_or_default()
                ),
            );
            let _ = self.event_tx.send(UiEvent::StreamResolved {
                seq,
                track,
                result: Ok(media),
            });
            return;
        }
        // Kick off prefetch of the requested number of upcoming tracks in playback order.
        let preload_count = self.settings.playback.effective_media_preload_count() as usize;
        if preload_count > 0 && self.queue.len() > 1 {
            let len = self.queue.len();
            let cur = index.min(len - 1);
            let shuffle_order = if self.shuffle_on && self.shuffle_order.len() == len {
                Some(self.shuffle_order.as_slice())
            } else {
                None
            };
            let upcoming = upcoming_queue_indices(
                len,
                cur,
                shuffle_order,
                self.repeat_mode == "all",
                preload_count,
            );
            for next_idx in upcoming {
                let candidate = &self.queue[next_idx];
                let blocked = explicit_track_blocked(&self.settings, candidate);
                let downloaded = self
                    .store
                    .download_record(&candidate.id)
                    .ok()
                    .flatten()
                    .map(|r| Path::new(&r.file_path).exists())
                    .unwrap_or(false);
                if blocked || downloaded || candidate.id == track_id {
                    continue;
                }
                let key = format!(
                    "{}:{}:{}:{}:{}",
                    candidate.id,
                    quality,
                    video_quality,
                    include_video,
                    self.settings.network.direct_stream_enabled
                );
                let already = self
                    .preloaded_streams
                    .lock()
                    .map(|m| {
                        m.get(&key)
                            .map(|(at, _)| at.elapsed() <= PRELOADED_STREAM_MAX_AGE)
                            .unwrap_or(false)
                    })
                    .unwrap_or(false);
                if already {
                    continue;
                }
                let pcatalog = self.catalog.clone();
                let pquality = quality.clone();
                let pvideo_quality = video_quality.clone();
                let pid = candidate.id.clone();
                let pmap = self.preloaded_streams.clone();
                self.runtime.spawn(async move {
                    let started = Instant::now();
                    playback_log::log(
                        "prefetch.start",
                        &format!("track_id={} include_video={}", pid, include_video),
                    );
                    match pcatalog
                        .resolve_media(&pid, &pquality, &pvideo_quality, include_video)
                        .await
                    {
                        Ok(media) => {
                            playback_log::log(
                                "prefetch.done",
                                &format!(
                                    "track_id={} source={} audio_host={} video_host={} elapsed_ms={}",
                                    pid,
                                    media.source,
                                    playback_log::url_host(&media.audio_url),
                                    media.video_url.as_deref().map(playback_log::url_host).unwrap_or_default(),
                                    started.elapsed().as_millis() as u64
                                ),
                            );
                            if let Ok(mut map) = pmap.lock() {
                                map.retain(|_, (at, _)| at.elapsed() <= PRELOADED_STREAM_MAX_AGE);
                                if map.len() > 8 {
                                    map.clear();
                                }
                                map.insert(key, (Instant::now(), media));
                            }
                        }
                        Err(e) => {
                            playback_log::log(
                                "prefetch.error",
                                &format!(
                                    "track_id={} elapsed_ms={} error={}",
                                    pid,
                                    started.elapsed().as_millis() as u64,
                                    playback_log::sanitize_text(&format!("{e:#}"))
                                ),
                            );
                        }
                    }
                });
            }
        }
        self.resolve_started_at = Some(Instant::now());
        playback_log::log(
            "resolve.start",
            &format!(
                "track_id={} title={:?} quality={} video_quality={} include_video={} direct_stream={}",
                track_id,
                playback_log::sanitize_text(&track.title),
                quality,
                video_quality,
                include_video,
                self.settings.network.direct_stream_enabled
            ),
        );
        self.runtime.spawn(async move {
            let result = match tokio::time::timeout(
                Duration::from_secs(VIDEO_RECOVERY_RESOLVE_TIMEOUT_SECS),
                catalog.resolve_media(&track_id, &quality, &video_quality, include_video),
            ).await {
                Ok(result) => result.map_err(|e| format!("{e:#}")),
                Err(_) => Err(format!("resolve timed out after {VIDEO_RECOVERY_RESOLVE_TIMEOUT_SECS}s")),
            };
            let _ = tx.send(UiEvent::StreamResolved { seq, track, result });
        });
    }

    fn refresh_statistics(&mut self, ui: &AppWindow) {
        let days = self.stats_range_days.max(1);
        let analytics = aira_core::listening_analytics(&self.store, days, 10);
        let entries = self.store.play_history_entries(5000).unwrap_or_default();
        let now_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let cutoff = now_epoch - days as i64 * 86_400;
        let mut songs = 0i64;
        let mut total_ms = 0i64;
        let mut artists_set: HashSet<String> = HashSet::new();
        let mut per_track: HashMap<String, (i64, i64)> = HashMap::new();
        let mut day_counts: Vec<i64> = vec![0; days as usize];
        for (track, played_at, played_ms) in &entries {
            if *played_at < cutoff {
                continue;
            }
            songs += 1;
            let ms = if *played_ms > 0 {
                *played_ms
            } else {
                track.duration_secs.unwrap_or(0) as i64 * 1000
            };
            total_ms += ms;
            if !track.artists.trim().is_empty() {
                artists_set.insert(track.artists.clone());
            }
            let e = per_track.entry(track.id.clone()).or_insert((0, 0));
            e.0 += ms;
            e.1 += 1;
            let days_ago = ((now_epoch - *played_at).max(0) / 86_400) as i64;
            if days_ago >= 0 && (days_ago as usize) < day_counts.len() {
                let idx = days as usize - 1 - days_ago as usize;
                day_counts[idx] += 1;
            }
        }
        let max_plays = day_counts.iter().copied().max().unwrap_or(0).max(1);
        let levels: Vec<i32> = day_counts
            .iter()
            .map(|c| {
                if *c == 0 {
                    0
                } else {
                    let r = *c as f32 / max_plays as f32;
                    if r <= 0.25 {
                        1
                    } else if r <= 0.5 {
                        2
                    } else if r <= 0.75 {
                        3
                    } else {
                        4
                    }
                }
            })
            .collect();
        ui.set_stats_heatmap(ModelRc::from(Rc::new(VecModel::from(levels))));
        ui.set_stats_heatmap_summary(self.trf("stats_plays", &[&songs.to_string()]).into());
        ui.set_stats_songs_played(songs.to_string().into());
        ui.set_stats_artists_count(artists_set.len().to_string().into());
        ui.set_stats_total_time(
            format_listening_time(total_ms / 1000, self.settings.content.language.starts_with("ru"))
                .into(),
        );

        if let Some((track, _plays)) = analytics.top_tracks.first() {
            let secs = per_track
                .get(&track.id)
                .map(|(ms, _)| *ms / 1000)
                .unwrap_or(track.duration_secs.unwrap_or(0) as i64);
            ui.set_stats_top_title(track.title.clone().into());
            ui.set_stats_top_artist(track.artists.clone().into());
            ui.set_stats_top_time(
                format_listening_time(secs, self.settings.content.language.starts_with("ru")).into(),
            );
        } else {
            ui.set_stats_top_title(self.tr("stats_no_data").into());
            ui.set_stats_top_artist("".into());
            ui.set_stats_top_time(
                format_listening_time(0, self.settings.content.language.starts_with("ru")).into(),
            );
        }

        let mut local_artist_thumbs: HashMap<String, String> = HashMap::new();
        for (track, _, _) in &entries {
            let Some(thumb) = track
                .thumbnail
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
            else {
                continue;
            };
            for credit in track.artists.split(',') {
                let credit = credit.trim();
                if !credit.is_empty() {
                    local_artist_thumbs
                        .entry(credit.to_string())
                        .or_insert_with(|| thumb.to_string());
                }
            }
        }
        let artist_cards: Vec<Card> = analytics
            .top_artists
            .iter()
            .take(5)
            .map(|a| Card {
                key: format!("stats-artist:{}", a.name),
                kind: CardKind::Artist,
                id: a.name.clone(),
                title: a.name.clone(),
                subtitle: self.trf("stats_plays", &[&a.plays.to_string()]).into(),
                thumbnail: self
                    .stats_artist_thumbs
                    .get(&a.name)
                    .cloned()
                    .flatten()
                    .or_else(|| local_artist_thumbs.get(&a.name).cloned()),
                round: true,
                track: None,
                playlist_id: None,
            })
            .collect();
        let missing_artists: Vec<String> = if self.current_page == "statistics" {
            analytics
                .top_artists
                .iter()
                .take(5)
                .map(|a| a.name.clone())
                .filter(|name| {
                    !name.trim().is_empty()
                        && !self.stats_artist_thumbs.contains_key(name)
                        && !self.stats_artist_fetching.contains(name)
                })
                .collect()
        } else {
            Vec::new()
        };
        self.set_card_list(ListRef::StatsArtists, &artist_cards, COVER_SIZE);
        if !missing_artists.is_empty() {
            for name in &missing_artists {
                self.stats_artist_fetching.insert(name.clone());
            }
            let catalog = self.catalog.clone();
            let tx = self.event_tx.clone();
            self.runtime.spawn(async move {
                let mut resolved = Vec::with_capacity(missing_artists.len());
                for name in missing_artists {
                    let thumbnail = match catalog.find_artist(&name).await {
                        Ok(Some(card)) => card.thumbnail,
                        _ => None,
                    };
                    resolved.push((name, thumbnail));
                }
                let _ = tx.send(UiEvent::StatsArtistThumbs(resolved));
            });
        }

        let album_cards: Vec<Card> = analytics
            .top_albums
            .iter()
            .take(5)
            .map(|a| Card {
                key: format!("stats-album:{}", a.title),
                kind: CardKind::Album,
                id: a.title.clone(),
                title: a.title.clone(),
                subtitle: a.artists.clone(),
                thumbnail: a.thumbnail.clone(),
                round: false,
                track: None,
                playlist_id: None,
            })
            .collect();
        self.set_card_list(ListRef::StatsAlbums, &album_cards, COVER_SIZE);

        let track_cards: Vec<Card> = analytics
            .top_tracks
            .iter()
            .take(10)
            .map(|(track, plays)| {
                let secs = per_track
                    .get(&track.id)
                    .map(|(ms, _)| *ms / 1000)
                    .unwrap_or(track.duration_secs.unwrap_or(0) as i64);
                Card {
                    key: format!("stats-track:{}", track.id),
                    kind: CardKind::Track,
                    id: track.id.clone(),
                    title: track.title.clone(),
                    subtitle: format!(
                        "{} · {} · {}",
                        track.artists,
                        self.trf("stats_seconds", &[&secs.to_string()]),
                        self.trf("stats_plays", &[&plays.to_string()])
                    )
                    .into(),
                    thumbnail: track.thumbnail.clone(),
                    round: false,
                    track: Some(track.clone()),
                    playlist_id: None,
                }
            })
            .collect();
        self.set_card_list(ListRef::StatsTracks, &track_cards, DETAIL_COVER_SIZE);
    }

    fn persist_queue_state(&mut self) {
        // Keep the local track->album map current so restored/legacy rows keep albums.
        // New/changed album mappings are written in one transaction and remembered, instead
        // of issuing hundreds of autocommit upserts on the UI thread every 10 seconds.
        let mut new_album_rows: Vec<Track> = Vec::new();
        for track in self.queue.iter().chain(self.current_track.iter()) {
            let album = track
                .album
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let album_id = track
                .album_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if album.is_none() && album_id.is_none() {
                continue;
            }
            let key = format!(
                "{}|{}|{}",
                track.id.trim(),
                album.unwrap_or(""),
                album_id.unwrap_or("")
            );
            if self.recorded_queue_albums.insert(key) {
                new_album_rows.push(track.clone());
            }
        }
        if !new_album_rows.is_empty() {
            let _ = self.store.remember_track_albums(&new_album_rows);
        }
        if !self.settings.playback.save_recent_song_and_queue || self.queue.is_empty() {
            return;
        }
        let state = PlaybackQueueState {
            queue: self.queue.clone(),
            index: self.queue_index,
            position_secs: self.current_time,
            shuffle: self.shuffle_on,
            repeat_mode: self.repeat_mode.clone(),
            playlist_id: self.queue_playlist_id.clone(),
            continuation: self.queue_continuation.clone(),
            context_title: self.queue_context.clone(),
            allow_disliked: self.queue_access.allows_disliked(),
        };
        if let Ok(json) = serde_json::to_string(&state) {
            let _ = self.store.set_setting("saved_playback_queue_json", &json);
        }
    }

    fn apply_playback_processing(&mut self) {
        // Pushing current settings now already includes any pending EQ/preamp edits, so the
        // coalesced follow-up would be a duplicate `af` rewrite.
        self.live_audio_gate.cancel();
        if let Some(player) = &self.player {
            apply_player_audio(
                player,
                &self.settings,
                self.volume,
                self.muted,
                self.fade_stage,
                &mut self.last_filter_signature,
            );
        }
    }

    /// Record an in-memory EQ/preamp change from a fader callback. Applies are coalesced to one
    /// latest-wins audio rewrite per `LIVE_AUDIO_APPLY_COALESCE_MS` window, and persistence waits
    /// for a short quiet period after the last pointer move.
    fn schedule_live_eq_apply(&mut self, now: Instant) {
        let armed = self.live_audio_gate.mark(now);
        self.eq_save_at =
            Some(now + Duration::from_millis(playback_effects::LIVE_EQ_SAVE_DEBOUNCE_MS));
        if armed {
            if let Some(timer) = &self.live_audio_timer {
                if !timer.running() {
                    timer.restart();
                }
            }
        }
    }

    /// Timer tick (20 ms while pending): apply the latest coalesced values once due and save
    /// settings after the debounce elapses, then stop the timer when both are done.
    fn tick_live_eq_apply(&mut self) {
        let now = Instant::now();
        if self.live_audio_gate.take_due(now) {
            self.apply_playback_processing();
        }
        if let Some(at) = self.eq_save_at {
            if now >= at {
                self.eq_save_at = None;
                let _ = self.settings.save(&self.store);
            }
        }
        if !self.live_audio_gate.is_pending() && self.eq_save_at.is_none() {
            if let Some(timer) = &self.live_audio_timer {
                if timer.running() {
                    timer.stop();
                }
            }
        }
    }

    /// Flush any pending coalesced EQ apply/save (used on app exit so the last drag value is
    /// applied and persisted even if the app closes inside the coalescing/debounce window).
    fn flush_live_eq_apply(&mut self) {
        if self.live_audio_gate.is_pending() {
            self.apply_playback_processing();
        }
        if self.eq_save_at.take().is_some() {
            let _ = self.settings.save(&self.store);
        }
        if let Some(timer) = &self.live_audio_timer {
            if timer.running() {
                timer.stop();
            }
        }
    }

    fn apply_locale_change_to_ui(&mut self, ui: &AppWindow) {
        let lang = self.settings.content.language.clone();
        if self.current_track.is_none() {
            ui.set_now_title(localization::host_text(&lang, "select_a_track").into());
        }
        let unknown_artist_track = self
            .current_track
            .as_ref()
            .map(|t| t.artists.trim().is_empty())
            .unwrap_or(false);
        if unknown_artist_track {
            let unknown = localization::host_text(&lang, "unknown_artist");
            let album = self
                .current_track
                .as_ref()
                .and_then(|t| t.album.clone())
                .unwrap_or_default();
            let desc = if album.trim().is_empty() {
                unknown.clone()
            } else {
                format!("{unknown}    {album}")
            };
            ui.set_now_subtitle(unknown.clone().into());
            ui.set_now_artist(unknown.into());
            ui.set_now_description(desc.into());
        }
        if !self.update_status_key.is_empty() {
            let text = if self.update_status_arg.is_empty() {
                localization::host_text(&lang, &self.update_status_key)
            } else {
                localization::host_format(&lang, &self.update_status_key, &[&self.update_status_arg])
            };
            ui.set_update_status(text.into());
        }
        if self.sleep_end_of_track {
            ui.set_status_text(localization::host_text(&lang, "sleep_timer_end_of_track").into());
        } else if let Some(deadline) = self.sleep_deadline {
            let secs = deadline.saturating_duration_since(Instant::now()).as_secs();
            let mins = (secs / 60).max(1).to_string();
            ui.set_status_text(localization::host_format(&lang, "sleep_timer_set_min", &[&mins]).into());
        }
        self.refresh_library(ui);
        self.refresh_local_playlists(ui);
        self.begin_refresh_home(ui);
        if self.current_page == "detail" {
            if let Some(id) = self.detail_local_id {
                self.apply_local_detail(ui, id);
            } else if let Some((kind, id)) = self.detail_request.clone() {
                self.refresh_detail(ui, kind, id);
            }
        }
        self.sync_island();
    }

    fn sync_sleep_timer_ui(&self, ui: &AppWindow) {
        ui.set_sleep_timer_on(self.sleep_end_of_track || self.sleep_deadline.is_some());
        ui.set_sleep_timer_end_of_song(self.sleep_end_of_track);
        let value = self
            .sleep_deadline
            .map(|deadline| {
                let secs = deadline.saturating_duration_since(Instant::now()).as_secs();
                (secs / 60).max(1).to_string()
            })
            .unwrap_or_default();
        ui.set_sleep_timer_value(value.into());
    }

    fn sleep_done_dialog(&mut self, ui: &AppWindow) {
        self.sleep_deadline = None;
        self.sleep_end_of_track = false;
        self.settings.playback.sleep_timer_minutes = 0;
        self.settings.playback.sleep_timer_deadline_epoch = None;
        self.settings.playback.sleep_timer_end_of_track = false;
        let _ = self.settings.save(&self.store);
        self.sync_sleep_timer_ui(ui);
        ui.set_dlg_kind("info".into());
        ui.set_dlg_section("sleep-done".into());
        ui.set_dlg_title(self.tr("dialog_good_night_title").into());
        ui.set_dlg_message(self.tr("dialog_good_night_message").into());
        ui.set_dlg_confirm_label(self.tr("confirm_ok").into());
        ui.set_dlg_dismiss_label("".into());
        ui.set_dlg_visible(true);
    }

    fn set_sleep_timer(&mut self, ui: &AppWindow, minutes: u32) {
        if minutes == 0 {
            self.sleep_deadline = None;
            self.sleep_end_of_track = false;
            self.settings.playback.sleep_timer_minutes = 0;
            self.settings.playback.sleep_timer_deadline_epoch = None;
            self.settings.playback.sleep_timer_end_of_track = false;
            let _ = self.settings.save(&self.store);
            self.sync_sleep_timer_ui(ui);
            ui.set_status_text(self.tr("sleep_timer_off").into());
            return;
        }
        let seconds = minutes as u64 * 60;
        self.sleep_deadline = Some(Instant::now() + Duration::from_secs(seconds));
        self.sleep_end_of_track = false;
        self.settings.playback.sleep_timer_minutes = minutes;
        self.settings.playback.sleep_timer_deadline_epoch = Some(unix_now_secs() + seconds);
        self.settings.playback.sleep_timer_end_of_track = false;
        let _ = self.settings.save(&self.store);
        self.sync_sleep_timer_ui(ui);
        ui.set_status_text(
            self.trf("sleep_timer_set_min", &[&minutes.to_string()]).into(),
        );
    }

    fn set_sleep_timer_value(&mut self, ui: &AppWindow, value: &str) {
        let v = value.trim();
        if v.is_empty() {
            ui.set_status_text(self.tr("sleep_timer_invalid").into());
            return;
        }
        if v.eq_ignore_ascii_case("off") {
            self.set_sleep_timer(ui, 0);
            ui.set_show_sleep_sheet(false);
            return;
        }
        if v.eq_ignore_ascii_case("end") {
            self.sleep_deadline = None;
            self.sleep_end_of_track = true;
            self.settings.playback.sleep_timer_minutes = 0;
            self.settings.playback.sleep_timer_deadline_epoch = None;
            self.settings.playback.sleep_timer_end_of_track = true;
            let _ = self.settings.save(&self.store);
            self.sync_sleep_timer_ui(ui);
            ui.set_status_text(self.tr("sleep_timer_end_of_track").into());
            ui.set_show_sleep_sheet(false);
            return;
        }
        match v.parse::<u32>() {
            Ok(minutes) if minutes > 0 && minutes <= 24 * 60 => {
                self.set_sleep_timer(ui, minutes);
                ui.set_show_sleep_sheet(false);
            }
            _ => {
                ui.set_status_text(self.tr("sleep_timer_invalid").into());
            }
        }
    }

    fn reset_fade_state(&mut self) {
        self.fade_stage = playback_effects::FadeStage::None;
        self.fade_in_started = None;
    }

    fn update_offline_playlist_status(&mut self, ui: &AppWindow) {
        let enabled = self.settings.content.keep_youtube_playlist_offline;
        let text = if !enabled {
            String::new()
        } else if self.offline_sync_in_progress {
            localization::host_format(
                &self.settings.content.language,
                "offline_playlist_preparing",
                &[
                    &self.offline_sync_done.to_string(),
                    &self.offline_sync_total.to_string(),
                ],
            )
        } else {
            match self.store.offline_playlist_progress() {
                Ok(progress) if progress.total > 0 => {
                    let lang = &self.settings.content.language;
                    if progress.done >= progress.total {
                        localization::host_format(
                            lang,
                            "offline_playlist_done",
                            &[&progress.total.to_string()],
                        )
                    } else if let Some(title) = progress
                        .active_playlist
                        .as_deref()
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                    {
                        localization::host_format(
                            lang,
                            "offline_playlist_progress_title",
                            &[
                                &progress.done.to_string(),
                                &progress.total.to_string(),
                                title,
                            ],
                        )
                    } else {
                        localization::host_format(
                            lang,
                            "offline_playlist_progress",
                            &[&progress.done.to_string(), &progress.total.to_string()],
                        )
                    }
                }
                _ => String::new(),
            }
        };
        if text != self.offline_status_text {
            self.offline_status_text = text.clone();
            ui.set_offline_playlist_status(text.into());
        }
    }

    fn download_file_present(&self, video_id: &str) -> bool {
        self.store
            .download_record(video_id)
            .ok()
            .flatten()
            .map(|record| Path::new(&record.file_path).exists())
            .unwrap_or(false)
    }

    /// Refresh the persisted track list of every saved YouTube playlist and
    /// enqueue missing tracks for automatic offline downloading.
    fn request_offline_playlist_sync(&mut self, ui: &AppWindow) {
        if !self.settings.content.keep_youtube_playlist_offline {
            return;
        }
        let saved = self.store.saved_playlists(i64::MAX).unwrap_or_default();
        let keep: HashSet<String> = saved
            .iter()
            .map(|card| normalize_playlist_target(&card.id))
            .collect();
        if let Err(e) = self.store.prune_offline_playlists(&keep) {
            eprintln!("[offline] prune queue: {e:#}");
        }
        let playlists: Vec<(String, String)> = saved
            .into_iter()
            .filter(|card| !aira_core::ratings::is_radio_playlist_id(&card.id))
            .map(|card| (normalize_playlist_target(&card.id), card.title))
            .collect();
        if playlists.is_empty() {
            self.offline_sync_in_progress = false;
            self.offline_sync_pending = false;
            self.offline_sync_total = 0;
            self.offline_sync_done = 0;
            self.update_offline_playlist_status(ui);
            return;
        }
        if self.offline_sync_in_progress {
            self.offline_sync_pending = true;
            return;
        }
        self.offline_sync_in_progress = true;
        self.offline_sync_pending = false;
        self.offline_sync_total = playlists.len();
        self.offline_sync_done = 0;
        self.update_offline_playlist_status(ui);
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            for (id, title) in playlists {
                let result = catalog
                    .playlist_all_tracks(&id)
                    .await
                    .map_err(|e| format!("{e:#}"));
                let _ = tx.send(UiEvent::OfflinePlaylistFetched {
                    playlist_id: id,
                    title,
                    result,
                });
            }
            let _ = tx.send(UiEvent::OfflinePlaylistScanDone);
        });
    }

    fn tick_offline_playlists(&mut self, ui: &AppWindow) {
        if !self.settings.content.keep_youtube_playlist_offline {
            return;
        }
        if self.offline_active_track.is_some() || self.offline_sync_in_progress {
            return;
        }
        let now = unix_now();
        let candidates = match self.store.due_offline_playlist_tracks(now, 8) {
            Ok(candidates) => candidates,
            Err(e) => {
                eprintln!("[offline] queue read failed: {e:#}");
                return;
            }
        };
        for candidate in candidates {
            let id = candidate.track.id.clone();
            if self.downloading.contains(&id) {
                continue;
            }
            if self.store.is_downloaded(&id) {
                if self.download_file_present(&id) {
                    let _ = self.store.mark_offline_track_done(&id);
                    continue;
                }
                // The file vanished from disk: drop the stale download row and
                // queue the track again.
                let _ = self.store.remove_download(&id);
                let _ = self.store.reset_offline_track_pending(&id, now);
            }
            self.download_track_inner(ui, candidate.track, true);
            break;
        }
        self.update_offline_playlist_status(ui);
    }

    fn download_track(&mut self, ui: &AppWindow, track: Track) {
        self.download_track_inner(ui, track, false);
    }

    fn download_track_inner(&mut self, ui: &AppWindow, track: Track, auto_offline: bool) {
        if self.downloading.contains(&track.id) {
            if auto_offline {
                return;
            }
            if let Some(flag) = self.download_cancels.get(&track.id) {
                flag.store(true, Ordering::Relaxed);
                ui.set_status_text(self.tr("download_cancelling").into());
            } else {
                ui.set_status_text(self.tr("download_already_downloading").into());
            }
            return;
        }
        if self.store.is_downloaded(&track.id) {
            if auto_offline {
                let _ = self.store.mark_offline_track_done(&track.id);
                self.update_offline_playlist_status(ui);
            } else {
                ui.set_status_text(self.tr("download_already_downloaded").into());
            }
            return;
        }
        let folder = {
            let configured = self.settings.downloads.download_folder.trim();
            if configured.is_empty() {
                app_data_dir().join("downloads")
            } else {
                PathBuf::from(configured)
            }
        };
        if let Err(e) = std::fs::create_dir_all(&folder) {
            if auto_offline {
                let _ = self
                    .store
                    .fail_offline_track(&track.id, &format!("create download folder: {e}"), unix_now());
                self.update_offline_playlist_status(ui);
            } else {
                ui.set_status_text(format!("{}: {e}", self.tr("error_create_download_folder")).into());
            }
            let title = self.tr("notif_download_error_title");
            let body = self.trf("notif_download_error_body", &[&track.title, &format!("{e}")]);
            self.notify_local(
                ui,
                &format!("download-error:{}", track.id),
                "download-error",
                title,
                body,
                None,
            );
            return;
        }
        let safe_id: String = track
            .id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        self.downloading.insert(track.id.clone());
        if auto_offline {
            self.offline_active_track = Some(track.id.clone());
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.download_cancels.insert(track.id.clone(), cancel.clone());
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        let quality = self.settings.downloads.audio_quality.as_str().to_string();
        let video_quality = self.settings.downloads.video_quality.as_str().to_string();
        let include_video = self.settings.downloads.download_video_enabled;
        let network_settings = self.settings.network.clone();
        let track_for_task = track.clone();
        ui.set_status_text(self.trf("download_preparing", &[&track.title]).into());
        self.runtime.spawn(async move {
            let outcome: (Result<u64, String>, String, String) = async {
                let media = match catalog
                    .resolve_media(
                        &track_for_task.id,
                        &quality,
                        &video_quality,
                        include_video,
                    )
                    .await
                {
                    Ok(media) => media,
                    Err(e) => return (Err(format!("{e:#}")), String::new(), quality.clone()),
                };
                let source = select_download_source(&media, include_video);
                if include_video
                    && media.is_video_track
                    && !source.is_video
                    && media.video_url.is_some()
                {
                    eprintln!(
                        "[download] {}: adaptive video stream cannot be muxed; saving audio only",
                        track_for_task.id
                    );
                }
                let record_quality = if source.is_video {
                    format!("video:{video_quality}")
                } else {
                    quality.clone()
                };
                let dest_for_task = folder.join(format!("{}.{}", safe_id, source.extension));
                let builder = match network::client_builder(&network_settings) {
                    Ok(builder) => builder,
                    Err(e) => {
                        return (
                            Err(format!("{e:#}")),
                            dest_for_task.to_string_lossy().into_owned(),
                            record_quality,
                        )
                    }
                };
                let client = match builder.build() {
                    Ok(client) => client,
                    Err(e) => {
                        return (
                            Err(format!("{e:#}")),
                            dest_for_task.to_string_lossy().into_owned(),
                            record_quality,
                        )
                    }
                };
                let track_id = track_for_task.id.clone();
                let title = track_for_task.title.clone();
                let tx_progress = tx.clone();
                let mut last_emit: Option<Instant> = None;
                let mut last_pct: i64 = -2;
                let result = download_to_file_cancellable(
                    &client,
                    &source.url,
                    &dest_for_task,
                    |progress| {
                        let now = Instant::now();
                        let pct = progress
                            .total
                            .filter(|t| *t > 0)
                            .map(|t| ((progress.downloaded.min(t) as f64 / t as f64) * 100.0) as i64)
                            .unwrap_or(-1);
                        let due = last_emit
                            .map(|t| now.duration_since(t) >= Duration::from_millis(300))
                            .unwrap_or(true);
                        if due || pct != last_pct {
                            last_emit = Some(now);
                            last_pct = pct;
                            let _ = tx_progress.send(UiEvent::DownloadProgress {
                                track_id: track_id.clone(),
                                title: title.clone(),
                                downloaded: progress.downloaded,
                                total: progress.total,
                            });
                        }
                    },
                    Some(cancel.as_ref()),
                )
                .await
                .map_err(|e| format!("{e:#}"));
                (
                    result,
                    dest_for_task.to_string_lossy().into_owned(),
                    record_quality,
                )
            }
            .await;
            let _ = tx.send(UiEvent::DownloadDone {
                track: track_for_task,
                file_path: outcome.1,
                quality: outcome.2,
                result: outcome.0,
            });
        });
    }

    fn backup_to_path(&mut self, ui: &AppWindow, path: &str) {
        let queue = self.queue_snapshot();
        match create_backup_with_queue_and_downloads(
            &self.store,
            Path::new(path),
            queue.as_ref(),
            self.settings.backup.backup_downloaded,
        ) {
            Ok(summary) => {
                ui.set_status_text(
                    self.trf("backup_saved", &[&summary.bytes.to_string()]).into(),
                );
            }
            Err(e) => {
                ui.set_status_text(format!("{}: {e:#}", self.tr("error_backup")).into());
            }
        }
    }

    fn restore_from_path(&mut self, ui: &AppWindow, path: &str) {
        match restore_backup(&mut self.store, Path::new(path)) {
            Ok(summary) => {
                // Old desktop restore replaced the DataStore + DB and restarted the app.
                // This client applies the restored state in-process, so every persisted setting
                // and the restored queue must be re-applied to the live UI/catalog/playback.
                self.reset_watch_account();
                self.settings = AppSettings::load(&self.store);
                self.theme_binding_active_source = None;
                self.theme_binding_manual = false;
                if self.settings.restore_theme_binding_default_if_any() {
                    let _ = self.settings.save(&self.store);
                }
                if let Some(player) = &self.player {
                    let _ = player.stop();
                }
                self.player = None;
                self.player_video_mode = false;
                self.player_video_embedded = false;
                self.loaded_at = None;
                self.ended = false;
                self.last_is_playing = false;
                self.playback_attempt.reset();
                self.muted = false;
                self.volume = self.settings.playback.player_volume.clamp(0.0, 1.0);
                self.audio_quality = self.settings.playback.audio_quality.as_str().to_string();
                self.repeat_mode = self.settings.playback.repeat_mode.as_str().to_string();
                self.shuffle_on = self.settings.playback.shuffle;

                apply_theme_to_ui(ui, &self.settings);
                self.sync_island();
                localization::apply_slint_language(&self.settings.content.language);
                sync_settings_to_ui(ui, &self.settings);
                self.reload_background(ui);
                self.sync_cache_ui(ui);
                self.sync_account_ui(ui);
                if self.settings.account.logged_in {
                    self.profile_seq = self.profile_seq.wrapping_add(1);
                }
                apply_dark_titlebar(ui, &self.settings);
                if shell_integration_allowed() {
                    let _ = platform_win::sync_autostart(
                        self.settings.desktop.launch_at_startup,
                        self.settings.desktop.silent_startup,
                    );
                    let _ = platform_win::register_aira_protocol();
                }
                if let Err(e) = self.rebuild_catalog() {
                    ui.set_status_text(format!("{}: {e}", self.tr("error_catalog_after_restore")).into());
                }
                if self.settings.account.logged_in {
                    self.spawn_account_profile_refresh(false);
                }
                self.refresh_search_history(ui);
                self.refresh_library(ui);
                self.refresh_local_playlists(ui);
                self.refresh_statistics(ui);
                self.fetch_home(ui);
                self.fetch_genres(ui);

                ui.set_is_playing(false);
                ui.set_is_loading(false);
                ui.set_lyrics_loading(false);
                ui.set_lyrics_text("".into());
                ui.set_lyrics_meta("".into());
                ui.set_lyrics_lines(model_rc(Vec::<LyricLineItem>::new()));
                ui.set_lyrics_active(-1);
                ui.set_lyrics_time_ms(0);
                self.lyrics_lines.clear();
                self.lyrics_active = -1;
                self.lyrics_time_ms = 0;
                self.lyrics_seq += 1;
                self.skip_segments.clear();
                self.skip_tracker.reset();

                if let Some(queue) = summary.queue {
                    let restored_access = saved_queue_access(&queue);
                    self.queue_context = queue.context_title;
                    ui.set_now_context(self.queue_context.clone().into());
                    self.queue = queue.queue;
                    self.queue_index = queue
                        .index
                        .filter(|&i| i < self.queue.len())
                        .or_else(|| if self.queue.is_empty() { None } else { Some(0) });
                    self.queue_playlist_id = queue.playlist_id.clone();
                    self.queue_continuation = queue
                        .continuation
                        .clone()
                        .filter(|token| !token.trim().is_empty());
                    self.queue_local_source = false;
                    self.queue_access = restored_access;
                    if restored_access == QueueAccess::Auto {
                        let store = &self.store;
                        let mut restore_shuffle = Vec::new();
                        let mut restore_cursor = 0usize;
                        prune_disliked_from_auto_queue(
                            &mut self.queue,
                            &mut self.queue_index,
                            &mut restore_shuffle,
                            &mut restore_cursor,
                            |id| store.is_disliked(id),
                        );
                    }
                    self.queue_loading_more = false;
                    self.pending_queue_advance = false;
                    self.queue_more_seq = self.queue_more_seq.wrapping_add(1);
                    self.shuffle_on = queue.shuffle;
                    self.repeat_mode = queue.repeat_mode;
                    if self.settings.playback.save_state_of_playback {
                        self.settings.playback.shuffle = queue.shuffle;
                        self.settings.playback.repeat_mode =
                            SettingsRepeatMode::from_str_lossy(&self.repeat_mode);
                    } else {
                        self.shuffle_on = false;
                        self.repeat_mode = "off".into();
                        self.settings.playback.shuffle = false;
                        self.settings.playback.repeat_mode = SettingsRepeatMode::Off;
                    }
                    if self.shuffle_on {
                        if let Some(i) = self.queue_index {
                            self.rebuild_shuffle_order(i);
                        } else {
                            self.shuffle_order.clear();
                            self.shuffle_cursor = 0;
                        }
                    } else {
                        self.shuffle_order.clear();
                        self.shuffle_cursor = 0;
                    }
                    let _ = self.settings.save(&self.store);
                    ui.set_shuffle_on(self.shuffle_on);
                    ui.set_repeat_mode(self.repeat_mode.clone().into());
                    self.current_track =
                        self.queue_index.and_then(|i| self.queue.get(i).cloned());
                    let dur = self
                        .current_track
                        .as_ref()
                        .and_then(|t| t.duration_secs)
                        .unwrap_or(0) as f64;
                    self.duration = dur;
                    self.current_time = if dur > 0.5 {
                        queue.position_secs.clamp(0.0, dur)
                    } else {
                        0.0
                    };
                    self.position_frac = if dur > 0.5 {
                        (self.current_time / dur).clamp(0.0, 1.0) as f32
                    } else {
                        0.0
                    };
                    let pos_text = format_duration(self.current_time.max(0.0) as u32);
                    let dur_text = format_duration(dur as u32);
                    self.last_position_text = pos_text.clone();
                    self.last_duration_text = dur_text.clone();
                    ui.set_position(self.position_frac);
                    ui.set_position_text(pos_text.into());
                    ui.set_duration_text(dur_text.into());
                    if let Some(track) = self.current_track.clone() {
                        ui.set_now_title(track.title.clone().into());
                        ui.set_now_track_id(now_track_id_for(&track.id).into());
                        apply_now_metadata(ui, &track, &self.settings.content.language);
                        ui.set_liked(self.store.is_liked(&track.id));
                        ui.set_disliked(self.store.is_disliked(&track.id));
                        self.request_now_images(ui);
                        self.request_remote_rating(&track);
                        self.request_song_info(ui, &track);
                    } else {
                        ui.set_now_title(self.tr("select_a_track").into());
                        ui.set_now_track_id("".into());
                        clear_now_metadata(ui);
                        ui.set_liked(false);
                        ui.set_disliked(false);
                        ui.set_now_cover(Image::default());
                    }
                    self.persist_queue_state();
                } else {
                    self.queue.clear();
                    self.queue_index = None;
                    self.current_track = None;
                    self.current_time = 0.0;
                    self.duration = 0.0;
                    self.position_frac = 0.0;
                    self.shuffle_order.clear();
                    self.shuffle_cursor = 0;
                    self.clear_queue_source();
                    let _ = self.store.set_setting("saved_playback_queue_json", "");
                    ui.set_position(0.0);
                    ui.set_position_text("0:00".into());
                    ui.set_duration_text("0:00".into());
                    ui.set_now_title(self.tr("select_a_track").into());
                    ui.set_now_track_id("".into());
                    clear_now_metadata(&ui);
                    ui.set_liked(false);
                    ui.set_disliked(false);
                    ui.set_now_cover(Image::default());
                }
                self.refresh_queue(ui);
                self.sync_island();
                self.discord_key.clear();
                self.discord_last_attempt = None;
                if let Some(manager) = self.scrobble.clone() {
                    let sc = &self.settings.scrobbling;
                    let restored = ScrobbleSettings {
                        lastfm_enabled: sc.last_fm.enabled,
                        lastfm_username: sc.last_fm.username.clone(),
                        lastfm_session_key: sc.last_fm.session_key.clone(),
                        listenbrainz_enabled: sc.listen_brainz.enabled,
                        listenbrainz_token: sc.listen_brainz.token.clone(),
                    };
                    self.runtime.spawn(async move {
                        manager.lock().await.set_settings(restored);
                    });
                }
                let extra: Vec<&String> = summary
                    .warnings
                    .iter()
                    .filter(|w| !w.contains("queue snapshot"))
                    .collect();
                if extra.is_empty() {
                    ui.set_status_text(self.tr("restore_ok").into());
                } else {
                    ui.set_status_text(
                        self.trf("restored_with_warnings", &[&extra.len().to_string()]).into(),
                    );
                }
            }
            Err(e) => {
                ui.set_status_text(format!("{}: {e:#}", self.tr("error_restore")).into());
            }
        }
    }

    fn try_endless_radio(&mut self, _ui: &AppWindow) -> bool {
        if !self.settings.playback.endless_queue || self.queue_local_source {
            return false;
        }
        let Some(track) = self.current_track.clone() else {
            return false;
        };
        self.radio_seq += 1;
        let seq = self.radio_seq;
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            let result = catalog
                .radio_tracks(&track.id)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::Radio { seq, result });
        });
        true
    }

    fn stop_queue_end(&mut self, ui: &AppWindow) {
        self.play_seq = self.play_seq.wrapping_add(1);
        self.video_recovery = None;
        self.playback_attempt.reset();
        self.pending_queue_advance = false;
        self.ended = true;
        self.stalled_since = None;
        self.finish_watch_session(true, None);
        if let Some(player) = &self.player {
            let _ = player.stop();
        }
        self.last_is_playing = false;
        self.restore_default_theme(ui);
        ui.set_is_playing(false);
        ui.set_is_loading(false);
    }

    fn step_track(&mut self, ui: &AppWindow, delta: i32) -> bool {
        if self.queue.is_empty() {
            return false;
        }
        let len = self.queue.len();
        let cur = self.queue_index.unwrap_or(0).min(len - 1);
        let next = if delta > 0 {
            let shuffle_active = self.shuffle_on && self.shuffle_order.len() == len;
            let at_playback_end = if shuffle_active {
                self.shuffle_cursor + 1 >= len
            } else {
                cur + 1 >= len
            };
            // A paginated playlist still has tracks on the server: wait for the next
            // page instead of wrapping early, stopping, or jumping to radio.
            if at_playback_end && self.queue_has_pending_continuation() {
                self.pending_queue_advance = true;
                self.spawn_queue_continuation_load();
                return true;
            }
            if shuffle_active {
                if self.shuffle_cursor + 1 < len {
                    self.shuffle_cursor += 1;
                    self.shuffle_order[self.shuffle_cursor]
                } else if self.repeat_mode == "all" {
                    self.shuffle_cursor = 0;
                    self.shuffle_order[0]
                } else {
                    if self.try_endless_radio(ui) {
                        return true;
                    }
                    self.stop_queue_end(ui);
                    return false;
                }
            } else if cur + 1 < len {
                cur + 1
            } else if self.repeat_mode == "all" {
                0
            } else {
                if self.try_endless_radio(ui) {
                    return true;
                }
                self.stop_queue_end(ui);
                return false;
            }
        } else if self.shuffle_on && self.shuffle_order.len() == len {
            if self.shuffle_cursor > 0 {
                self.shuffle_cursor -= 1;
                self.shuffle_order[self.shuffle_cursor]
            } else if self.repeat_mode == "all" {
                self.shuffle_cursor = len - 1;
                self.shuffle_order[len - 1]
            } else {
                0
            }
        } else if cur > 0 {
            cur - 1
        } else {
            0
        };
        let track = self.queue[next].clone();
        let queue = self.queue.clone();
        self.play_track(ui, track, queue, next);
        true
    }

    fn reset_watch_account(&self) {
        let previous = self.current_playback_tracking.borrow_mut().take();
        self.finish_watch_session(false, None);
        // Never carry another account's tracking URLs, nonce or elapsed time forward.
        *self.current_playback_tracking.borrow_mut() = previous.map(|(_, itag)| (Default::default(), itag));
    }

    fn watch_tracking_active(&self) -> bool {
        self.settings.privacy.send_back_to_google_enabled() && self.account_has_cookie()
    }

    /// Spawn one non-blocking telemetry GET (capped in-flight, never awaited by playback).
    fn send_watch_ping_bg(
        &self,
        ping: Option<aira_core::watch_tracking::WatchPing>,
        inflight: &Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let Some(ping) = ping else { return };
        if !self.watch_tracking_active() {
            return;
        }
        let cookie = self.settings.account.cookie.trim().to_string();
        if cookie.is_empty() {
            return;
        }
        if inflight.fetch_add(1, Ordering::Relaxed) >= WATCH_MAX_INFLIGHT {
            inflight.fetch_sub(1, Ordering::Relaxed);
            return;
        }
        let catalog = self.catalog.clone();
        let inflight = inflight.clone();
        self.runtime.spawn(async move {
            let result = catalog.send_watch_ping(&ping.url, &cookie).await;
            let status = result.map(|code| code.to_string()).unwrap_or_else(|_| "failed".into());
            if ping.kind != "watchtime" || !status.starts_with('2') {
                playback_log::log("ytm.history", &format!("kind={} status={status}", ping.kind));
            }
            if std::env::var_os("AIRA_WATCH_DEBUG").is_some() {
                eprintln!("[watch] {} -> {status}", ping.kind);
            }
            inflight.fetch_sub(1, Ordering::Relaxed);
        });
    }

    fn start_watch_session(
        &self,
        tracking: aira_core::watch_tracking::PlaybackTracking,
        format_itag: u32,
        start_ms: i64,
    ) {
        use aira_core::watch_tracking;
        if !self.watch_tracking_active() {
            return;
        }
        if !watch_tracking::is_valid_tracking(&tracking) {
            let Some(track) = self.current_track.as_ref() else { return };
            let video_id = track.id.clone();
            let generation = self.watch_generation.get();
            let catalog = self.catalog.clone();
            let cookie = self.settings.account.cookie.trim().to_owned();
            let tx = self.event_tx.clone();
            self.runtime.spawn(async move {
                if let Ok(tracking) = catalog.music_tracking(&video_id, &cookie).await {
                    if watch_tracking::is_valid_tracking(&tracking) {
                        let _ = tx.send(UiEvent::MusicTracking { generation, tracking, itag: format_itag });
                        return;
                    }
                }
                playback_log::log("ytm.history", "kind=lookup status=failed");
            });
            return;
        }
        *self.current_playback_tracking.borrow_mut() = Some((tracking.clone(), format_itag));
        let cpn = watch_tracking::new_cpn();
        let start_ms = start_ms.max(0);
        let inflight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ping = watch_tracking::playback_ping(&tracking, &cpn, start_ms, format_itag);
        self.send_watch_ping_bg(ping, &inflight);
        *self.watch_session.borrow_mut() = Some(WatchTelemetrySession {
            cpn,
            tracking,
            period_start_ms: start_ms,
            last_position_ms: start_ms,
            last_emit_position_ms: start_ms,
            playing: true,
            inflight,
        });
    }

    /// Close the current telemetry session. With `final_ping` and an eligible session a final
    /// `videostatsWatchtimeUrl` request (`final=1`) is queued before releasing it.
    fn finish_watch_session(&self, final_ping: bool, position_override_ms: Option<i64>) {
        use aira_core::watch_tracking;
        self.watch_generation.set(self.watch_generation.get().wrapping_add(1));
        *self.current_playback_tracking.borrow_mut() = None;
        let Some(session) = self.watch_session.borrow_mut().take() else {
            return;
        };
        if !final_ping || !self.watch_tracking_active() {
            return;
        }
        let position_ms = position_override_ms
            .unwrap_or(session.last_position_ms)
            .max(session.last_position_ms);
        let ping = watch_tracking::watchtime_ping(
            &session.tracking,
            &session.cpn,
            session.period_start_ms,
            position_ms,
            true,
        );
        self.send_watch_ping_bg(ping, &session.inflight);
    }

    /// Per-tick playback telemetry: start/seek/pause/resume detection and 20 s watch-time
    /// heartbeats while the position advances. Never blocks the UI thread.
    fn update_watch_telemetry(&self, playing: bool, time: f64, duration: f64) {
        use aira_core::watch_tracking;
        if self.watch_session.borrow().is_none() {
            if playing && self.watch_tracking_active() {
                let pending = self.current_playback_tracking.borrow_mut().take();
                if let Some((tracking, itag)) = pending {
                    self.start_watch_session(tracking, itag, (time.max(0.0) * 1000.0).round() as i64);
                }
            }
            return;
        }
        if !self.watch_tracking_active() {
            *self.watch_session.borrow_mut() = None;
            return;
        }
        let pos_ms = (time.max(0.0) * 1000.0).round() as i64;
        let dur_ms = (duration.max(0.0) * 1000.0).round() as i64;
        let mut ping = None;
        let mut inflight = None;
        {
            let mut guard = self.watch_session.borrow_mut();
            let Some(session) = guard.as_mut() else {
                return;
            };
            let last = session.last_position_ms;
            let jumped = (pos_ms - last).abs() > 2500 && !(last == 0 && pos_ms < 2500);
            if jumped {
                // Seek/scrub: flush what was played before the jump, then start a new range.
                let end_ms = last.min(dur_ms.max(last));
                ping = watch_tracking::watchtime_ping(
                    &session.tracking,
                    &session.cpn,
                    session.period_start_ms,
                    end_ms,
                    false,
                );
                session.period_start_ms = pos_ms;
                session.last_position_ms = pos_ms;
                session.last_emit_position_ms = pos_ms;
            } else if session.playing && !playing {
                // Pause: flush the played range up to the current position (not final).
                let end_ms = pos_ms.max(last);
                ping = watch_tracking::watchtime_ping(
                    &session.tracking,
                    &session.cpn,
                    session.period_start_ms,
                    end_ms,
                    false,
                );
                session.period_start_ms = end_ms;
                session.last_position_ms = end_ms;
                session.last_emit_position_ms = end_ms;
                session.playing = false;
            } else if !session.playing && playing {
                // Resume: a new contiguous watched range starts at the current position.
                session.playing = true;
                session.period_start_ms = pos_ms;
                session.last_position_ms = pos_ms;
                session.last_emit_position_ms = pos_ms;
            } else if playing {
                if pos_ms > last {
                    session.last_position_ms = pos_ms;
                }
                let current = session.last_position_ms;
                let interval = if session.last_emit_position_ms < WATCH_FIRST_REPORT_MS {
                    WATCH_FIRST_REPORT_MS
                } else {
                    WATCH_HEARTBEAT_MS
                };
                if current - session.last_emit_position_ms >= interval
                    && current - session.period_start_ms >= 1000
                {
                    ping = watch_tracking::watchtime_ping(
                        &session.tracking,
                        &session.cpn,
                        session.period_start_ms,
                        current,
                        false,
                    );
                    session.last_emit_position_ms = current;
                }
            }
            if ping.is_some() {
                inflight = Some(session.inflight.clone());
            }
        }
        if let Some(inflight) = inflight {
            self.send_watch_ping_bg(ping, &inflight);
        }
    }

    fn poll_player(&mut self, ui: &AppWindow) {
        if self.loaded_at.is_none() || self.video_recovery.is_some() || self.player.is_none() {
            self.media_ready_load = None;
        }
        let Some(ps) = self.player.as_ref().map(|p| p.state()) else {
            self.last_player_loading = false;
            if self.video_recovery.is_some() {
                self.tick_video_recovery(ui, &aira_player::PlaybackState {
                    idle: true,
                    ..Default::default()
                });
                return;
            }
            if self.last_is_playing {
                self.last_is_playing = false;
                ui.set_is_playing(false);
            }
            // Keep the wave clock in sync with a stopped/absent player so bars fade flat.
            if self.wave_clock.playing() {
                self.wave_clock.sync(
                    self.current_time,
                    false,
                    playback_effects::effective_speed(&self.settings.playback),
                    self.duration,
                    Instant::now(),
                );
            }
            return;
        };
        if std::env::var_os("AIRA_PLAYER_DEBUG").is_some() {
            eprintln!(
                "[player] time={:.2} dur={:.2} paused={} idle={} eof={} vol={:.1}",
                ps.time, ps.duration, ps.paused, ps.idle, ps.eof, ps.volume
            );
        }
        if ps.duration > 0.5 {
            self.duration = ps.duration;
        }
        let playing = !ps.paused && !ps.idle && !ps.eof;
        // Buffering (cache stall) or the initial post-load wait before the first frame is
        // reported as loading so the play/pause controls animate an in-place spinner.
        self.last_player_loading = !ps.paused
            && !self.ended
            && !ps.eof
            && (ps.buffering
                || (ps.idle && self.loaded_at.is_some() && !self.playback_started));
        let recovery_active = self.video_recovery.is_some();
        if playing && !recovery_active && ps.time > 0.0 && ps.time.is_finite() {
            self.media_ready_load = self.loaded_at.map(|at| (self.play_seq, at));
        }
        // While recovering mid-track keep the UI in the playing state instead of flipping to
        // paused/loading between the interruption and the resumed playback.
        let ui_playing = playing || ((recovery_active || ps.buffering) && !ps.paused && !self.ended);
        if ui_playing != self.last_is_playing {
            self.last_is_playing = ui_playing;
            ui.set_is_playing(ui_playing);
        }
        let state_key = format!(
            "playing={} paused={} idle={} eof={} recovering={}",
            playing, ps.paused, ps.idle, ps.eof, recovery_active
        );
        if state_key != self.last_player_state_log {
            self.last_player_state_log = state_key.clone();
            playback_log::log(
                "mpv.state",
                &format!(
                    "track_id={} {} time_ms={} duration_ms={} video_mode={}",
                    self.current_track.as_ref().map(|t| t.id.as_str()).unwrap_or(""),
                    state_key,
                    (ps.time.max(0.0) * 1000.0) as u64,
                    (ps.duration.max(0.0) * 1000.0) as u64,
                    self.player_video_mode
                ),
            );
        }
        if playing {
            self.ended = false;
            if !self.playback_started {
                self.playback_started = true;
            }
        }
        let previous_time = self.current_time;
        let mut time = if ps.idle && !ps.paused && self.playback_started {
            interrupted_position(ps.time, self.last_playing_pos)
        } else {
            ps.time.max(0.0)
        };
        if let Some(rec) = &self.video_recovery {
            // Never send a pending seek to the expired stream or publish a transient
            // zero to lyrics, progress and telemetry while resolving its replacement.
            time = rec.position_secs;
        } else if let Some(target) = self.pending_seek_secs {
            let ready = self.loaded_at.map(|t| t.elapsed() >= Duration::from_millis(120)).unwrap_or(false);
            if ready && (ps.duration > 0.5 || playing) {
                if let Some(player) = &self.player {
                    let _ = player.seek_absolute(target);
                }
                self.pending_seek_secs = None;
                self.seek_hold_until = Instant::now() + Duration::from_millis(1400);
                time = target;
            } else {
                time = self.current_time;
            }
        }
        if playing && !recovery_active
            && Instant::now() >= self.seek_hold_until && !self.wave_clock.scrubbing()
        {
            self.last_playing_pos = time;
        }
        self.current_time = time;
        if playing {
            let should_log = self
                .last_position_log_at
                .map(|t| t.elapsed() >= Duration::from_secs(2))
                .unwrap_or(true);
            if should_log {
                self.last_position_log_at = Some(Instant::now());
                playback_log::log(
                    "mpv.position",
                    &format!(
                        "track_id={} position_ms={} duration_ms={} video_mode={} recovering={}",
                        self.current_track.as_ref().map(|t| t.id.as_str()).unwrap_or(""),
                        (time.max(0.0) * 1000.0) as u64,
                        (self.duration.max(0.0) * 1000.0) as u64,
                        self.player_video_mode,
                        recovery_active
                    ),
                );
            }
        }
        self.update_watch_telemetry(playing, time, self.duration);
        // Wave progress clock: mpv time is authoritative; between these 100 ms polls the clock
        // interpolates using the effective playback rate (manual speed + active remix presets).
        let wave_now = Instant::now();
        self.wave_clock.sync(
            time,
            ui_playing,
            playback_effects::effective_speed(&self.settings.playback),
            self.duration,
            wave_now,
        );
        if self.lyrics_synced && !self.lyrics_lines.is_empty() {
            let ms = (time.max(0.0) * 1000.0) as u64;
            if ms != self.lyrics_time_ms {
                self.lyrics_time_ms = ms;
                ui.set_lyrics_time_ms(ms.min(i32::MAX as u64) as i32);
            }
            let active = Self::active_lyric_line(&self.lyrics_lines, ms);
            if active != self.lyrics_active {
                self.lyrics_active = active;
                ui.set_lyrics_active(active);
            }
        }
        let dur = self.duration;
        // ---- Crossfade / AutoMix / DJ fade envelope ----
        let xf_ms = playback_effects::effective_crossfade_ms(&self.settings.playback);
        if playing && xf_ms > 0 {
            let fade_in = self.fade_in_started.and_then(|started| {
                let progress =
                    started.elapsed().as_secs_f32() * 1000.0 / playback_effects::CROSSFADE_FADE_IN_MS as f32;
                (progress < 1.0).then_some(progress)
            });
            if fade_in.is_none() {
                self.fade_in_started = None;
            }
            let stage = playback_effects::fade_stage(time, dur, xf_ms, fade_in);
            if stage != self.fade_stage {
                self.fade_stage = stage;
                if let Some(player) = self.player.as_ref() {
                    apply_player_audio(
                        player,
                        &self.settings,
                        self.volume,
                        self.muted,
                        stage,
                        &mut self.last_filter_signature,
                    );
                }
            }
        } else if self.fade_stage != playback_effects::FadeStage::None || self.fade_in_started.is_some() {
            self.fade_stage = playback_effects::FadeStage::None;
            self.fade_in_started = None;
            if let Some(player) = self.player.as_ref() {
                apply_player_audio(
                    player,
                    &self.settings,
                    self.volume,
                    self.muted,
                    playback_effects::FadeStage::None,
                    &mut self.last_filter_signature,
                );
            }
        }
        let frac = if dur > 0.5 {
            (time / dur).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        if Instant::now() >= self.seek_hold_until {
            // While scrubbing, or while the 60 Hz wave tick is driving smooth interpolated
            // playback, the poll must not fight the preview / animation.
            let wave_owns_position = self.wave_animating && playing;
            if !self.wave_clock.scrubbing() && !wave_owns_position {
                if (frac - self.position_frac).abs() >= 0.0005 {
                    self.position_frac = frac;
                    ui.set_position(frac);
                }
            }
        }
        let pos_text = format_duration(time as u32);
        if pos_text != self.last_position_text
            && !self.wave_clock.scrubbing()
            && !(self.wave_animating && playing)
        {
            self.last_position_text = pos_text.clone();
            ui.set_position_text(pos_text.into());
        }
        let dur_text = format_duration(dur as u32);
        if dur_text != self.last_duration_text {
            self.last_duration_text = dur_text.clone();
            ui.set_duration_text(dur_text.into());
        }

        if playing
            && dur > 0.5
            && self.settings.sponsor_block.enabled
            && !self.skip_segments.is_empty()
        {
            let categories = self.settings.sponsorblock_enabled_categories();
            if let Some(action) = self.skip_tracker.active_segment(
                time,
                dur,
                &self.skip_segments,
                &categories,
            ) {
                match action {
                    SkipAction::Seek(target) => {
                        self.note_playback_seek(target);
                        if let Some(player) = &self.player {
                            let _ = player.seek_absolute(target);
                        }
                        self.seek_hold_until = Instant::now() + Duration::from_millis(1200);
                        self.current_time = target;
                        self.position_frac = (target / dur).clamp(0.0, 1.0) as f32;
                        ui.set_position(self.position_frac);
                        self.wave_clock.seek(target, Instant::now());
                    }
                    SkipAction::NextTrack => {
                        self.step_track(ui, 1);
                    }
                }
                return;
            }
        }

        let load_elapsed = self
            .loaded_at
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        // Mid-track recovery owns the player state until it resumes or exhausts attempts.
        if self.video_recovery.is_some() {
            self.tick_video_recovery(ui, &ps);
            return;
        }
        let video_playback = self.player_video_mode || self.current_stream_video_mode;
        if (self.playback_started && self.pending_seek_secs.is_some()) || self.wave_clock.scrubbing()
            || Instant::now() < self.seek_hold_until
        {
            return;
        }
        if !self.ended && ps.eof {
            if let Some(pos) = video_playback_ended_prematurely(
                video_playback,
                self.playback_started,
                ps.paused,
                ps.eof,
                self.last_playing_pos,
                time,
                self.duration,
            ) {
                playback_log::log(
                    "mpv.eof",
                    &format!(
                        "track_id={} position_ms={} duration_ms={} mpv_time_ms={} classification=premature resuming_at_ms={}",
                        self.current_track.as_ref().map(|t| t.id.as_str()).unwrap_or(""),
                        (self.last_playing_pos.max(0.0) * 1000.0) as u64,
                        (self.duration.max(0.0) * 1000.0) as u64,
                        (time.max(0.0) * 1000.0) as u64,
                        (pos * 1000.0) as u64
                    ),
                );
                self.begin_video_recovery(ui, pos, "premature_eof");
                self.tick_video_recovery(ui, &ps);
                return;
            }
            if video_playback {
                playback_log::log(
                    "mpv.eof",
                    &format!(
                        "track_id={} position_ms={} duration_ms={} classification=true_end",
                        self.current_track.as_ref().map(|t| t.id.as_str()).unwrap_or(""),
                        (time.max(0.0) * 1000.0) as u64,
                        (self.duration.max(0.0) * 1000.0) as u64
                    ),
                );
            }
        }
        if !self.ended
            && should_retry_initial_load_stall(
                self.playback_started,
                load_elapsed,
                ps.idle || ps.eof,
                ps.paused,
            )
        {
            playback_log::log(
                "mpv.load_stall",
                &format!(
                    "track_id={} elapsed_ms={} attempt={}",
                    self.current_track.as_ref().map(|t| t.id.as_str()).unwrap_or(""),
                    (load_elapsed * 1000.0) as u64,
                    self.stream_retry_count + 1
                ),
            );
            self.begin_video_recovery(ui, self.last_playing_pos, "initial_load_stall");
            return;
        }

        let loaded_long_enough = load_elapsed >= 1.5;
        let dur = self.duration;
        let stalled_mid_stream = loaded_long_enough && playback_stall_candidate(
            self.playback_started, ps.paused, ps.eof, self.ended,
            self.pending_seek_secs.is_some() || self.wave_clock.scrubbing()
                || Instant::now() < self.seek_hold_until,
            time, previous_time, self.last_playing_pos,
            // Only a genuinely idle player may use the near-end heuristic. A frozen
            // active clock or a cache wait can also happen in the final seconds.
            if ps.idle && !ps.buffering { dur } else { 0.0 },
        );
        if stalled_mid_stream {
            let since = *self.stalled_since.get_or_insert_with(Instant::now);
            let grace = if ps.idle && !ps.buffering { 1.2 } else { VIDEO_RECOVERY_LOAD_GRACE_SECS };
            if since.elapsed().as_secs_f64() >= grace {
                self.stalled_since = None;
                let resume_pos = interrupted_position(time, self.last_playing_pos);
                playback_log::log(
                    "mpv.stalled",
                    &format!(
                        "track_id={} classification=mid_stream_interruption mpv_time_ms={} last_position_ms={} duration_ms={} resuming_at_ms={}",
                        self.current_track.as_ref().map(|t| t.id.as_str()).unwrap_or(""),
                        (time.max(0.0) * 1000.0) as u64,
                        (self.last_playing_pos.max(0.0) * 1000.0) as u64,
                        (dur.max(0.0) * 1000.0) as u64,
                        (resume_pos.max(0.0) * 1000.0) as u64
                    ),
                );
                self.begin_video_recovery(ui, resume_pos, "stalled_mid_stream");
                self.tick_video_recovery(ui, &ps);
                return;
            }
        } else {
            self.stalled_since = None;
        }
        // `core-idle` is true when playback is merely paused; only treat idle
        // as end-of-track when the player is not paused and playback reached the end.
        let reached_end = !ps.paused && self.playback_started
            && (ps.eof || (ps.idle && !ps.buffering
                && idle_at_track_end(time, self.last_playing_pos, dur)));
        if !self.ended && loaded_long_enough && reached_end {
            self.ended = true;
            self.finish_watch_session(true, Some((dur.max(0.0) * 1000.0).round() as i64));
            // Sleep timer "end of current track": stop here instead of advancing the queue.
            if self.sleep_end_of_track {
                self.sleep_end_of_track = false;
                self.sleep_deadline = None;
                self.settings.playback.sleep_timer_minutes = 0;
                self.settings.playback.sleep_timer_deadline_epoch = None;
                self.settings.playback.sleep_timer_end_of_track = false;
                let _ = self.settings.save(&self.store);
                if let Some(player) = &self.player {
                    let _ = player.set_paused(true);
                }
                self.fade_stage = playback_effects::FadeStage::None;
                self.fade_in_started = None;
                self.last_is_playing = false;
                ui.set_is_playing(false);
                ui.set_status_text(self.tr("sleep_timer_finished").into());
                self.sleep_done_dialog(ui);
                return;
            }
            self.fade_stage = playback_effects::FadeStage::None;
            self.fade_in_started = None;
            if self.repeat_mode == "one" {
                if let (Some(track), Some(idx)) = (self.current_track.clone(), self.queue_index) {
                    let queue = self.queue.clone();
                    self.play_track(ui, track, queue, idx);
                }
            } else if !self.queue.is_empty() {
                let _ = self.step_track(ui, 1);
            } else if !self.try_endless_radio(ui) {
                self.stop_queue_end(ui);
            }
        }
    }
}


struct LibraryTrackLists {
    liked: Vec<Track>,
    disliked: Vec<Track>,
    recent: Vec<Track>,
    downloaded: Vec<Track>,
    saved_tracks: Vec<Track>,
}

/// Load every local library track list without the old 100/200 item caps.
/// Local SQLite queries are cheap enough to return the complete lists (matching Kotlin's
/// full-library SongFullWidthItems screens instead of silently hiding rows past the cap).
fn load_library_track_lists(store: &Store) -> LibraryTrackLists {
    const ALL_ROWS: i64 = i64::MAX;
    LibraryTrackLists {
        liked: store.liked_tracks(ALL_ROWS).unwrap_or_default(),
        disliked: store.disliked_tracks(ALL_ROWS).unwrap_or_default(),
        recent: store.recent_tracks(ALL_ROWS).unwrap_or_default(),
        downloaded: store
            .downloaded_tracks(ALL_ROWS)
            .unwrap_or_default()
            .into_iter()
            .map(|record| record.track)
            .collect(),
        saved_tracks: store.saved_tracks(ALL_ROWS).unwrap_or_default(),
    }
}

#[derive(Clone, Copy)]
enum ListRef {
    Quick,
    Row(usize),
    OverlayRow(usize),
    AccountMixes,
    Search,
    SearchVideos,
    SearchSuggestions,
    SearchAlbums,
    SearchArtists,
    SearchPlaylists,
    Liked,
    Disliked,
    Recent,
    FollowedArtists,
    SavedAlbums,
    SavedPlaylists,
    SavedTracks,
    DownloadedTracks,
    Queue,
    LocalPlaylists,
    LocalMix,
    MoreAlbums,
    DetailTracks,
    DetailCards(usize),
    StatsArtists,
    StatsAlbums,
    StatsTracks,
}


fn document_text(doc: &LyricsDocument) -> String {
    doc.lines
        .iter()
        .map(|line| {
            if doc.sync_type == "RICH_SYNCED" {
                let mut out = String::new();
                let mut in_tag = false;
                for ch in line.words.chars() {
                    if ch == '<' {
                        in_tag = true;
                    } else if ch == '>' {
                        in_tag = false;
                    } else if !in_tag {
                        out.push(ch);
                    }
                }
                out.trim().to_string()
            } else {
                line.words.trim().to_string()
            }
        })
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn clean_lyric_words(words: &str, rich: bool) -> String {
    if !rich {
        return words.trim().to_string();
    }
    let mut out = String::new();
    let mut in_tag = false;
    for ch in words.chars() {
        if ch == '<' {
            in_tag = true;
        } else if ch == '>' {
            in_tag = false;
        } else if !in_tag {
            out.push(ch);
        }
    }
    out.trim().to_string()
}

fn lyrics_meta(doc: &LyricsDocument, provider: LyricsProviderId, locale: &str) -> String {
    let sync = match doc.sync_type.as_str() {
        "LINE_SYNCED" => localization::host_text(locale, "lyrics_synced"),
        "RICH_SYNCED" => localization::host_text(locale, "lyrics_rich_synced"),
        "UNSYNCED" => localization::host_text(locale, "lyrics_unsynced"),
        _ => localization::host_text(locale, "lyrics_label"),
    };
    let prov = match provider {
        LyricsProviderId::Lrclib => "LRCLIB",
        LyricsProviderId::BetterLyrics => "BetterLyrics",
        LyricsProviderId::Youtube => "YouTube",
    };
    format!("{sync} · {prov}")
}

#[derive(Debug)]
struct FetchedLyrics {
    doc: LyricsDocument,
    raw: String,
    provider: LyricsProviderId,
}

async fn fetch_lyrics_document(
    catalog: &Catalog,
    track: &Track,
    preferred: LyricsProviderId,
    subtitle_lang: &str,
    translation_lang: &str,
) -> anyhow::Result<FetchedLyrics> {
    let service = LyricsService::new()?;
    let mut order = vec![preferred];
    for alt in [
        LyricsProviderId::Lrclib,
        LyricsProviderId::BetterLyrics,
        LyricsProviderId::Youtube,
    ] {
        if !order.contains(&alt) {
            order.push(alt);
        }
    }
    let mut last_err: Option<anyhow::Error> = None;
    let mut plain_fallback: Option<FetchedLyrics> = None;
    for provider in order {
        let attempt: anyhow::Result<Option<(LyricsDocument, String)>> = match provider {
            LyricsProviderId::Youtube => match catalog.caption_url(&track.id, subtitle_lang).await {
                Ok(Some(url)) => {
                    let url = if translation_lang.trim().is_empty() {
                        url
                    } else {
                        translated_caption_url(&url, translation_lang)
                    };
                    match service.fetch_youtube_captions_from_url(&url).await {
                        Ok(doc) if !doc.is_empty() => {
                            let raw = serde_json::to_string(&doc).unwrap_or_default();
                            Ok(Some((doc, raw)))
                        }
                        Ok(_) => Ok(None),
                        Err(e) => Err(e),
                    }
                }
                Ok(None) => Ok(None),
                Err(e) => Err(e),
            },
            _ => match service.fetch_raw(track, provider).await {
                Ok(Some(raw)) => {
                    let doc = parse_for_provider(&raw, provider);
                    if doc.is_empty() {
                        Ok(None)
                    } else {
                        Ok(Some((doc, raw)))
                    }
                }
                Ok(None) => Ok(None),
                Err(e) => Err(e),
            },
        };
        match attempt {
            Ok(Some((doc, raw))) => {
                let fetched = FetchedLyrics { doc, raw, provider };
                if is_timed_document(&fetched.doc) {
                    return Ok(fetched);
                }
                // A plain-only source is only a fallback: keep trying the remaining
                // providers so a timed source wins whenever one exists.
                if plain_fallback.is_none() {
                    plain_fallback = Some(fetched);
                }
            }
            Ok(None) => {}
            Err(e) => last_err = Some(e),
        }
    }
    plain_fallback.ok_or_else(|| last_err.unwrap_or_else(|| anyhow::anyhow!("Lyrics not found")))
}

fn now_artist_line(track: &Track, locale: &str) -> String {
    let artists = track.artists.trim();
    if artists.is_empty() {
        localization::host_text(locale, "unknown_artist")
    } else {
        artists.to_string()
    }
}

/// Old MiniPlayer/NowPlaying metadata: title + artist only (duration lives in the timecode,
/// album is a separate link). Also resets extended Description-tab metadata until the host
/// knows the song-info fields.
fn apply_now_metadata(ui: &AppWindow, track: &Track, locale: &str) {
    let unknown_artist = localization::host_text(locale, "unknown_artist");
    let artist = now_artist_line(track, locale);
    let album = track
        .album
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_default()
        .to_string();
    let album_id = track
        .album_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_default()
        .to_string();
    let author = if artist == unknown_artist {
        String::new()
    } else {
        artist.clone()
    };
    ui.set_now_subtitle(artist.clone().into());
    ui.set_now_artist(artist.clone().into());
    ui.set_now_album(album.clone().into());
    ui.set_now_album_id(album_id.into());
    ui.set_now_author(author.into());
    ui.set_now_author_subs("".into());
    ui.set_now_upload_date("".into());
    ui.set_now_view_count("".into());
    ui.set_now_like_count("".into());
    ui.set_now_dislike_count("".into());
    ui.set_now_info_description("".into());
    ui.set_now_author_thumbnail(Image::default());
    let desc = if album.trim().is_empty() {
        artist
    } else {
        format!("{artist}    {album}")
    };
    ui.set_now_description(desc.into());
}

/// A song-info response is applied only when it belongs to the latest request
/// and its track is still the current one (stale responses are dropped).
fn song_info_event_is_current(
    seq: u64,
    current_seq: u64,
    current_track_id: Option<&str>,
    response_track_id: &str,
) -> bool {
    seq == current_seq && current_track_id == Some(response_track_id)
}

/// Apply real YouTube song metadata to the Now Playing Description / Song info
/// properties. Unknown fields stay empty (hidden by the UI) instead of fake
/// placeholders; the track-derived author fallback is only replaced when the
/// metadata carries an author.
fn apply_song_info_metadata(
    ui: &AppWindow,
    info: &SongInfo,
    author_thumbnail: Image,
    track_artist_unknown: bool,
) {
    let fields = info.ui_fields();
    if !fields.author.is_empty() {
        if track_artist_unknown {
            ui.set_now_artist(fields.author.clone().into());
            ui.set_now_subtitle(fields.author.clone().into());
        }
        ui.set_now_author(fields.author.into());
    }
    ui.set_now_author_subs(fields.author_subs.into());
    ui.set_now_upload_date(fields.upload_date.into());
    ui.set_now_view_count(fields.view_count.into());
    ui.set_now_like_count(fields.like_count.into());
    ui.set_now_dislike_count(fields.dislike_count.into());
    ui.set_now_info_description(fields.description.into());
    ui.set_now_author_thumbnail(author_thumbnail);
}

fn clear_now_metadata(ui: &AppWindow) {
    ui.set_now_credits(ModelRc::default());
    ui.set_now_subtitle("Aira".into());
    ui.set_now_artist("".into());
    ui.set_now_album("".into());
    ui.set_now_album_id("".into());
    ui.set_now_author("".into());
    ui.set_now_author_subs("".into());
    ui.set_now_upload_date("".into());
    ui.set_now_view_count("".into());
    ui.set_now_like_count("".into());
    ui.set_now_dislike_count("".into());
    ui.set_now_info_description("".into());
    ui.set_now_author_thumbnail(Image::default());
    ui.set_now_description("".into());
}

/// Human-readable listening duration for the Statistics screen. The old UI
/// leaked raw seconds ("7413 seconds"); show hours/minutes/seconds instead.
fn format_listening_time(total_seconds: i64, russian: bool) -> String {
    let secs = total_seconds.max(0);
    let hours = secs / 3600;
    let minutes = (secs % 3600) / 60;
    let seconds = secs % 60;
    if russian {
        if hours > 0 {
            if minutes > 0 {
                format!("{hours} ч {minutes} мин")
            } else {
                format!("{hours} ч")
            }
        } else if minutes > 0 {
            if seconds > 0 {
                format!("{minutes} мин {seconds} с")
            } else {
                format!("{minutes} мин")
            }
        } else {
            format!("{seconds} с")
        }
    } else if hours > 0 {
        if minutes > 0 {
            format!("{hours} h {minutes} min")
        } else {
            format!("{hours} h")
        }
    } else if minutes > 0 {
        if seconds > 0 {
            format!("{minutes} min {seconds} s")
        } else {
            format!("{minutes} min")
        }
    } else {
        format!("{seconds} s")
    }
}

/// Kotlin `formatDuration`: zero-padded minutes ("03:45"), used by mini-player and
/// now-playing timeline readouts. The floating Dynamic Island uses unpadded minutes.
fn format_duration(secs: u32) -> String {
    let m = secs / 60;
    let s = secs % 60;
    format!("{m:02}:{s:02}")
}

fn format_duration_short(secs: u32) -> String {
    let m = secs / 60;
    let s = secs % 60;
    format!("{m}:{s:02}")
}

/// Rewrite YouTube video stills to compact thumbnail renditions for small targets.
/// Full signed `hq720/sddefault` stills are 10-100x larger and noticeably slower for
/// 96-320 px cards; `mqdefault.jpg` (320x180) is served quickly from the thumbnail CDN.
fn ytimg_sized_url(url: &str, size: u32) -> Option<String> {
    let lower = url.to_ascii_lowercase();
    let host_ok = lower.starts_with("https://i.ytimg.com/")
        || lower.starts_with("https://img.youtube.com/")
        || lower.starts_with("https://i9.ytimg.com/")
        || lower.starts_with("https://i3.ytimg.com/");
    if !host_ok {
        return None;
    }
    let (host, path) = url.split_once("://")?.1.split_once('/')?;
    let path = format!("/{path}");
    let id = if let Some(rest) = path
        .strip_prefix("/vi/")
        .or_else(|| path.strip_prefix("/vi_webp/"))
    {
        rest.split('/').next()?.split('?').next()?
    } else {
        return None;
    };
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    let quality = if size <= 320 { "mqdefault.jpg" } else { "hq720.jpg" };
    Some(format!("https://{host}/vi/{id}/{quality}"))
}

fn sized_url(url: &str, size: u32) -> String {
    if url.contains("googleusercontent.com") || url.contains("ggpht.com") {
        let (base, query) = match url.split_once('?') {
            Some((b, q)) => (b, Some(q)),
            None => (url, None),
        };
        let base = base.split('=').next().unwrap_or(base);
        let mut out = format!("{base}=w{size}-h{size}-l90-rj");
        if let Some(q) = query {
            out.push('?');
            out.push_str(q);
        }
        out
    } else if let Some(optimized) = ytimg_sized_url(url, size) {
        optimized
    } else {
        url.to_string()
    }
}

/// Reconcile the signed-in account's remote liked list with local ratings.
///
/// * Remote likes are applied unless the track has a pending outbox write or
///   was rated locally while the sync request was in flight.
/// * When the remote snapshot is complete and "combine local and YouTube likes"
///   is off (an explicit user choice in Settings), stale local LIKE rows are removed;
///   local DISLIKE rows are kept (the remote liked list carries no dislike information),
///   pending writes and fresh local changes are preserved.
/// * A remote LIKE replaces a stale local DISLIKE once no local write is pending.
fn reconcile_remote_likes(
    store: &Store,
    remote: &[Track],
    complete: bool,
    started_at: i64,
    combine_local: bool,
) {
    let pending = store
        .pending_remote_targets(RemoteTargetKind::Video)
        .unwrap_or_default();
    let remote_ids: HashSet<String> = remote.iter().map(|track| track.id.clone()).collect();
    for track in remote {
        if pending.contains(&track.id) {
            continue;
        }
        let locally_changed = store
            .rating_at(&track.id)
            .map(|ts| ts >= started_at)
            .unwrap_or(false);
        if locally_changed {
            continue;
        }
        if store.rating_of(&track.id) != LikeStatus::Like {
            let _ = store.set_rating(track, LikeStatus::Like);
        }
    }
    if !complete || combine_local {
        return;
    }
    for local in store.liked_tracks(i64::MAX).unwrap_or_default() {
        if remote_ids.contains(&local.id) || pending.contains(&local.id) {
            continue;
        }
        let locally_changed = store
            .rating_at(&local.id)
            .map(|ts| ts >= started_at)
            .unwrap_or(false);
        if locally_changed {
            continue;
        }
        let _ = store.set_rating(&local, LikeStatus::None);
    }
}

/// Reconcile remote history (newest-first, may contain duplicates across pages)
/// without dropping local recent tracks or overwriting plays newer than the sync.
fn reconcile_remote_history(store: &Store, remote: &[Track], started_at: i64) {
    let mut seen: HashSet<String> = HashSet::new();
    let mut offset = 0i64;
    for track in remote {
        if track.id.trim().is_empty() || !seen.insert(track.id.clone()) {
            continue;
        }
        // Remote rows are placed just before the sync start so any local play made
        // during the sync (played_at >= started_at) stays strictly newer.
        let played_at = started_at - 1 - offset;
        offset += 1;
        let locally_newer = store
            .recent_played_at(&track.id)
            .map(|ts| ts >= started_at)
            .unwrap_or(false);
        if locally_newer {
            continue;
        }
        let _ = store.add_recent_at(track, played_at);
    }
}

/// Reconcile followed artists with YouTube Music subscriptions. Local follows
/// made during the sync and pending subscribe/unsubscribe writes are preserved;
/// stale remote-derived follows are removed only for a complete snapshot.
fn reconcile_remote_artists(
    store: &Store,
    remote: &[Card],
    complete: bool,
    started_at: i64,
) {
    let pending = store
        .pending_remote_targets(RemoteTargetKind::Artist)
        .unwrap_or_default();
    let remote_ids: HashSet<String> = remote.iter().map(|card| card.id.clone()).collect();
    for card in remote {
        if pending.contains(&card.id) {
            continue;
        }
        let locally_changed = store
            .followed_at(&card.id)
            .map(|ts| ts >= started_at)
            .unwrap_or(false);
        if locally_changed {
            continue;
        }
        let artist = FollowedArtist {
            id: card.id.clone(),
            name: card.title.clone(),
            thumbnail: card.thumbnail.clone(),
        };
        let _ = store.set_followed_artist(&artist, true);
    }
    if !complete {
        return;
    }
    for local in store.followed_artists(i64::MAX).unwrap_or_default() {
        if remote_ids.contains(&local.id) || pending.contains(&local.id) {
            continue;
        }
        let locally_changed = store
            .followed_at(&local.id)
            .map(|ts| ts >= started_at)
            .unwrap_or(false);
        if locally_changed {
            continue;
        }
        let _ = store.set_followed_artist(&local, false);
    }
}

/// Normalize a playlist/album target id the same way the store outbox does
/// (`VL` browse prefix stripped), used when matching pending album writes.
fn normalize_playlist_target(id: &str) -> String {
    let trimmed = id.trim();
    trimmed.strip_prefix("VL").unwrap_or(trimmed).to_string()
}

/// Reconcile saved albums with YouTube Music's library albums. Album remote
/// writes are addressed by the album's `audioPlaylistId`, so pending playlist
/// targets matching either the album id or its stored `playlist_id` protect it.
fn reconcile_remote_saved_albums(
    store: &Store,
    remote: &[Card],
    complete: bool,
    started_at: i64,
) {
    let pending = store
        .pending_remote_targets(RemoteTargetKind::Playlist)
        .unwrap_or_default();
    let remote_ids: HashSet<String> = remote.iter().map(|card| card.id.clone()).collect();
    let is_pending_album = |id: &str, card_playlist_id: Option<&str>| {
        pending.contains(id)
            || card_playlist_id
                .map(|pid| pending.contains(&normalize_playlist_target(pid)))
                .unwrap_or(false)
            || store
                .saved_album_playlist_id(id)
                .map(|pid| pending.contains(&pid))
                .unwrap_or(false)
            || store
                .album_playlist_id(id)
                .map(|pid| pending.contains(&pid))
                .unwrap_or(false)
    };
    for (index, card) in remote.iter().enumerate() {
        if is_pending_album(&card.id, card.playlist_id.as_deref()) {
            continue;
        }
        let locally_changed = store
            .saved_album_saved_at(&card.id)
            .map(|ts| ts >= started_at)
            .unwrap_or(false);
        if locally_changed {
            continue;
        }
        let playlist_id = card
            .playlist_id
            .clone()
            .or_else(|| store.saved_album_playlist_id(&card.id))
            .or_else(|| store.album_playlist_id(&card.id));
        let _ = store.upsert_saved_album_remote(
            card,
            playlist_id.as_deref(),
            index as i64,
            started_at - index as i64,
        );
    }
    if !complete {
        return;
    }
    for local in store.saved_albums(i64::MAX).unwrap_or_default() {
        if remote_ids.contains(&local.id)
            || is_pending_album(&local.id, local.playlist_id.as_deref())
        {
            continue;
        }
        let locally_changed = store
            .saved_album_saved_at(&local.id)
            .map(|ts| ts >= started_at)
            .unwrap_or(false);
        if locally_changed {
            continue;
        }
        let _ = store.set_saved_album(&local, None, false);
    }
}

/// Reconcile saved playlists with YouTube Music's library playlists.
fn reconcile_remote_saved_playlists(
    store: &Store,
    remote: &[Card],
    complete: bool,
    started_at: i64,
) {
    let pending = store
        .pending_remote_targets(RemoteTargetKind::Playlist)
        .unwrap_or_default();
    let remote_ids: HashSet<String> = remote.iter().map(|card| card.id.clone()).collect();
    for (index, card) in remote.iter().enumerate() {
        if pending.contains(&card.id) {
            continue;
        }
        let locally_changed = store
            .saved_playlist_saved_at(&card.id)
            .map(|ts| ts >= started_at)
            .unwrap_or(false);
        if locally_changed {
            continue;
        }
        let _ = store.upsert_saved_playlist_remote(
            card,
            index as i64,
            started_at - index as i64,
        );
    }
    if !complete {
        return;
    }
    for local in store.saved_playlists(i64::MAX).unwrap_or_default() {
        if remote_ids.contains(&local.id) || pending.contains(&local.id) {
            continue;
        }
        let locally_changed = store
            .saved_playlist_saved_at(&local.id)
            .map(|ts| ts >= started_at)
            .unwrap_or(false);
        if locally_changed {
            continue;
        }
        let _ = store.set_saved_playlist(&local, false);
    }
}

/// Reconcile remote saved/library tracks while preserving pending likes/dislikes
/// and local changes made during the sync.
fn reconcile_remote_saved_tracks(
    store: &Store,
    remote: &[Track],
    complete: bool,
    started_at: i64,
) {
    let pending = store
        .pending_remote_targets(RemoteTargetKind::Video)
        .unwrap_or_default();
    let remote_ids: HashSet<String> = remote.iter().map(|track| track.id.clone()).collect();
    for (index, track) in remote.iter().enumerate() {
        if matches!(
            store.pending_remote_action(RemoteTargetKind::Video, &track.id),
            Some(RemoteAction::None | RemoteAction::Dislike)
        ) {
            continue;
        }
        let locally_changed = store
            .saved_track_saved_at(&track.id)
            .map(|ts| ts >= started_at)
            .unwrap_or(false);
        if locally_changed {
            continue;
        }
        let _ = store.upsert_saved_track_remote(
            track,
            index as i64,
            started_at - index as i64,
        );
    }
    if !complete {
        return;
    }
    for local in store.saved_tracks(i64::MAX).unwrap_or_default() {
        if remote_ids.contains(&local.id) || pending.contains(&local.id) {
            continue;
        }
        let locally_changed = store
            .saved_track_saved_at(&local.id)
            .map(|ts| ts >= started_at)
            .unwrap_or(false);
        if locally_changed {
            continue;
        }
        let _ = store.set_saved_track(&local, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smtc_requires_confirmation_for_each_stream_and_track() {
        let now = Instant::now();
        let confirmed = Some((7, now));
        assert!(!media_load_ready(None, 7, Some(now), false));
        assert!(media_load_ready(confirmed, 7, Some(now), false));
        assert!(!media_load_ready(confirmed, 8, Some(now), false));
        assert!(!media_load_ready(confirmed, 7, Some(now + Duration::from_secs(1)), false));
        assert!(!media_load_ready(confirmed, 7, Some(now), true));
        assert!(!media_load_ready(confirmed, 7, None, false));
    }

    #[test]
    fn queue_drop_reorders_existing_card_list_in_place() {
        let mut list = CardList::new();
        let cards: Vec<Card> = (0..3)
            .map(|i| Card {
                key: format!("card-{i}"),
                kind: CardKind::Track,
                id: format!("track-{i}"),
                title: format!("Track {i}"),
                subtitle: format!("Artist {i}"),
                thumbnail: None,
                round: false,
                track: None,
                playlist_id: None,
            })
            .collect();
        let items: Vec<CardItem> = (0..3)
            .map(|i| CardItem {
                id: format!("card-{i}").into(),
                title: format!("Track {i}").into(),
                subtitle: format!("Artist {i}").into(),
                artists: format!("Artist {i}").into(),
                cover: Image::default(),
                is_round: false,
                liked: i == 0,
                disliked: false,
            })
            .collect();
        let keys = vec![
            Some("cover-0".to_string()),
            Some("cover-1".to_string()),
            Some("cover-2".to_string()),
        ];
        list.set_cards(cards, items, keys, 96);
        assert!(list.reorder(0, 2));
        assert_eq!(
            list.entries.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            vec!["track-1", "track-2", "track-0"]
        );
        assert_eq!(
            list.keys,
            vec![
                Some("cover-1".to_string()),
                Some("cover-2".to_string()),
                Some("cover-0".to_string())
            ]
        );
        assert_eq!(
            (0..3)
                .map(|i| list.model.row_data(i).unwrap().id.to_string())
                .collect::<Vec<_>>(),
            vec!["card-1", "card-2", "card-0"]
        );
        assert!(list.model.row_data(2).unwrap().liked);
        assert!(!list.reorder(1, 1));
        assert!(!list.reorder(0, 9));
        assert_eq!(list.entries.len(), 3);
    }

    #[test]
    fn numbered_home_and_overlay_row_keys_parse_with_bounds() {
        assert_eq!(parse_numbered_row_key("home-row1", "home-row", MAX_HOME_ROWS), Some(0));
        assert_eq!(parse_numbered_row_key("home-row16", "home-row", MAX_HOME_ROWS), Some(15));
        assert_eq!(parse_numbered_row_key("home-row30", "home-row", MAX_HOME_ROWS), Some(29));
        assert_eq!(parse_numbered_row_key("home-row31", "home-row", MAX_HOME_ROWS), None);
        assert_eq!(parse_numbered_row_key("home-row0", "home-row", MAX_HOME_ROWS), None);
        assert_eq!(
            parse_numbered_row_key("home-overlay-row3", "home-overlay-row", MAX_HOME_ROWS),
            Some(2)
        );
        assert_eq!(
            parse_numbered_row_key("home-overlay-row31", "home-overlay-row", MAX_HOME_ROWS),
            None
        );
        assert_eq!(parse_numbered_row_key("search", "home-row", MAX_HOME_ROWS), None);
    }

    fn temp_store(tag: &str) -> (Store, PathBuf) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "aira-desktop-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = Store::open(&dir.join("test.sqlite")).expect("open temp store");
        (store, dir)
    }

    fn track(id: &str) -> Track {
        Track {
            id: id.into(),
            title: format!("Title {id}"),
            artists: "Artist".into(),
            album: None,
            album_id: None,
            duration_secs: Some(180),
            thumbnail: None,
        }
    }

    #[test]
    fn card_artist_text_covers_tracks_albums_and_generic_labels() {
        let mut first_track = track("t1");
        first_track.artists = "Artist A, Artist B".into();
        let track_card = Card {
            key: "track:t1".into(),
            kind: CardKind::Track,
            id: "t1".into(),
            title: "Song".into(),
            subtitle: first_track.subtitle(),
            thumbnail: None,
            round: false,
            track: Some(first_track),
            playlist_id: None,
        };
        assert_eq!(AppState::card_artist_text(&track_card), "Artist A, Artist B");

        let mut suffixed_track = track("t2");
        suffixed_track.artists = "Artist One • 111K views".into();
        let suffixed_card = Card {
            key: "track:t2".into(),
            kind: CardKind::Track,
            id: "t2".into(),
            title: "Home Song".into(),
            subtitle: "Artist One • 111K views".into(),
            thumbnail: None,
            round: false,
            track: Some(suffixed_track),
            playlist_id: None,
        };
        assert_eq!(AppState::card_artist_text(&suffixed_card), "Artist One");

        let album_card = Card {
            key: "album:a1".into(),
            kind: CardKind::Album,
            id: "a1".into(),
            title: "Record".into(),
            subtitle: "Artist A • 2024".into(),
            thumbnail: None,
            round: false,
            track: None,
            playlist_id: None,
        };
        assert_eq!(AppState::card_artist_text(&album_card), "Artist A");

        for subtitle in ["Album", "Альбом", "• 2024"] {
            let generic = Card {
                subtitle: subtitle.into(),
                ..album_card.clone()
            };
            assert_eq!(AppState::card_artist_text(&generic), "", "subtitle={subtitle}");
        }

        let playlist_card = Card {
            key: "playlist:p1".into(),
            kind: CardKind::Playlist,
            id: "p1".into(),
            title: "Mix".into(),
            subtitle: "Artist A • 12 tracks".into(),
            thumbnail: None,
            round: false,
            track: None,
            playlist_id: None,
        };
        assert_eq!(AppState::card_artist_text(&playlist_card), "");
    }

    #[test]
    fn search_sequence_rejects_stale_responses() {
        let mut counter = 0u64;
        let first = next_request_seq(&mut counter);
        let second = next_request_seq(&mut counter);
        let third = next_request_seq(&mut counter);
        assert_eq!((first, second, third), (1, 2, 3));
        assert!(is_current_request(counter, third));
        assert!(!is_current_request(counter, second));
        assert!(!is_current_request(counter, first));
        // Older responses arriving after the newest query are ignored; newer ones apply.
        assert!(!is_current_request(second, first));
        assert!(is_current_request(second, second));
        assert!(!is_current_request(second, third));
    }

    #[test]
    fn song_info_events_require_current_sequence_and_track() {
        assert!(song_info_event_is_current(2, 2, Some("v1"), "v1"));
        // Older response after a newer request/track change.
        assert!(!song_info_event_is_current(1, 2, Some("v1"), "v1"));
        // Same sequence but track changed / playback stopped.
        assert!(!song_info_event_is_current(2, 2, Some("v2"), "v1"));
        assert!(!song_info_event_is_current(2, 2, None, "v1"));
    }

    #[test]
    fn song_info_ui_fields_format_real_values_only() {
        let mut info = SongInfo::new("v1");
        let empty = info.ui_fields();
        assert!(empty.view_count.is_empty());
        assert!(empty.like_count.is_empty());
        assert!(empty.dislike_count.is_empty());
        assert!(empty.author.is_empty());
        info.author = Some("Rick Astley".into());
        info.subscribers = Some("4.57M subscribers".into());
        info.upload_date = Some("Oct 24, 2009".into());
        info.description = Some("Official video".into());
        info.view_count = Some(1_848_531_444);
        info.likes = Some(19_594_515);
        info.dislikes = Some(524_304);
        let ui = info.ui_fields();
        assert_eq!(ui.author, "Rick Astley");
        assert_eq!(ui.author_subs, "4.57M subscribers");
        assert_eq!(ui.upload_date, "Oct 24, 2009");
        assert_eq!(ui.view_count, "1,848,531,444");
        assert_eq!(ui.like_count, "19,594,515");
        assert_eq!(ui.dislike_count, "524,304");
        assert_eq!(ui.description, "Official video");
    }

    #[test]
    fn failed_stream_resolve_retains_current_track_and_mini_player_bar() {
        let t = track("v1");
        let title = t.title.clone();
        let now_id = retained_now_track_id(Some(&t));
        let mut attempt = PlaybackAttemptState::default();

        attempt.begin_resolve();
        assert!(attempt.ignores_toggle(), "rapid clicks while resolving must be ignored");
        attempt.failed("stream_resolve_failed");

        // Failure keeps current metadata: the mini bar guard (title + track id) stays true.
        assert!(!attempt.ignores_toggle());
        assert_eq!(attempt.error_key.as_deref(), Some("stream_resolve_failed"));
        assert_eq!(now_id, now_track_id_for(&t.id));
        assert!(!now_id.is_empty());
        assert!(!title.is_empty());
        let mini_bar_visible = !title.is_empty() && !now_id.is_empty();
        assert!(mini_bar_visible);

        // Second toggle after the failure starts a fresh resolve (retry) and ignores
        // duplicate clicks while that resolve is in flight.
        attempt.begin_resolve();
        assert_eq!(attempt.error_key, None);
        assert!(attempt.ignores_toggle());
        attempt.resolved_playing();
        assert!(!attempt.ignores_toggle());
        assert_eq!(attempt.error_key, None);

        // A repeat failure stays in the same visible/retryable state.
        attempt.begin_resolve();
        attempt.failed("stream_resolve_failed");
        assert!(!attempt.ignores_toggle());
        assert_eq!(attempt.error_key.as_deref(), Some("stream_resolve_failed"));
        assert!(mini_bar_visible);
        assert_eq!(retained_now_track_id(Some(&t)), now_id);

        // No current track (stop/close) still yields an empty id.
        assert!(retained_now_track_id(None).is_empty());
        attempt.reset();
        assert_eq!(attempt, PlaybackAttemptState::default());
    }

    #[test]
    fn now_track_id_matches_only_current_queue_row_and_rating_flags_track_all_states() {
        let (store, dir) = temp_store("now-playing");
        let t1 = track("v1");
        let t2 = track("v2");
        let now_id = now_track_id_for(&t1.id);
        assert_eq!(now_id, "track:v1");
        assert!(now_track_id_matches(&now_id, "v1"));
        assert!(!now_track_id_matches(&now_id, "v2"));
        // Empty id clears current-row selection (stop/close paths).
        assert!(!now_track_id_matches("", "v1"));

        assert_eq!(track_rating_flags(&store, "v1"), (false, false));
        store.set_rating(&t1, LikeStatus::Like).unwrap();
        assert_eq!(track_rating_flags(&store, "v1"), (true, false));
        assert_eq!(track_rating_flags(&store, "v2"), (false, false));
        store.set_rating(&t1, LikeStatus::Dislike).unwrap();
        assert_eq!(track_rating_flags(&store, "v1"), (false, true));
        store.set_rating(&t2, LikeStatus::Like).unwrap();
        assert_eq!(track_rating_flags(&store, "v2"), (true, false));
        store.set_rating(&t1, LikeStatus::None).unwrap();
        assert_eq!(track_rating_flags(&store, "v1"), (false, false));

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rating_snapshot_flags_cover_like_dislike_none_and_missing() {
        let mut ratings = HashMap::new();
        ratings.insert("liked".to_string(), LikeStatus::Like);
        ratings.insert("disliked".to_string(), LikeStatus::Dislike);
        ratings.insert("none".to_string(), LikeStatus::None);
        assert_eq!(rating_flags_from_map(&ratings, "liked"), (true, false));
        assert_eq!(rating_flags_from_map(&ratings, "disliked"), (false, true));
        assert_eq!(rating_flags_from_map(&ratings, "none"), (false, false));
        assert_eq!(rating_flags_from_map(&ratings, "missing"), (false, false));
    }

    #[test]
    fn card_list_apply_image_matches_indexed_rows_and_preserves_row_text() {
        let mut list = CardList::new();
        let mut card = Card {
            key: "track:t1".into(),
            kind: CardKind::Track,
            id: "t1".into(),
            title: "First title".into(),
            subtitle: "First subtitle".into(),
            thumbnail: Some("https://example/one.jpg".into()),
            round: false,
            track: None,
            playlist_id: None,
        };
        let mut card2 = card.clone();
        card2.key = "track:t2".into();
        card2.id = "t2".into();
        card2.title = "Second title".into();
        card.thumbnail = Some("https://example/dup.jpg".into());
        card2.thumbnail = Some("https://example/dup.jpg".into());
        let item = CardItem {
            id: "track:t1".into(),
            title: "First title".into(),
            subtitle: "First subtitle".into(),
            artists: "Artist One".into(),
            cover: Image::default(),
            is_round: false,
            liked: true,
            disliked: false,
        };
        let item2 = CardItem {
            id: "track:t2".into(),
            title: "Second title".into(),
            subtitle: "Second subtitle".into(),
            artists: "Artist Two".into(),
            cover: Image::default(),
            is_round: false,
            liked: false,
            disliked: true,
        };
        let keys = vec![
            Some("96:false:https://example/dup.jpg".to_string()),
            Some("96:false:https://example/dup.jpg".to_string()),
        ];
        list.set_cards(vec![card, card2], vec![item, item2], keys, 96);
        let buffer = SharedPixelBuffer::<Rgba8Pixel>::new(3, 2);
        let image = Image::from_rgba8(buffer);
        assert!(list.apply_image("96:false:https://example/dup.jpg", &image));
        for i in 0..2 {
            let row = list.model.row_data(i).unwrap();
            assert_eq!(row.cover.size().width, 3);
            assert_eq!(row.liked, i == 0);
            assert_eq!(row.disliked, i == 1);
        }
        assert_eq!(list.model.row_data(0).unwrap().title, "First title");
        assert_eq!(list.model.row_data(1).unwrap().artists, "Artist Two");
        assert!(!list.apply_image("missing-key", &image));
    }

    #[test]
    fn library_track_lists_include_more_than_old_100_and_200_caps() {
        let (store, dir) = temp_store("library-full-lists");
        let total = 230usize;
        for i in 0..total {
            let id = format!("lib-{i:03}");
            let mut t = track(&id);
            t.artists = format!("Artist {i}");
            match i % 3 {
                0 => store.set_rating(&t, LikeStatus::Like).unwrap(),
                1 => store.set_rating(&t, LikeStatus::Dislike).unwrap(),
                _ => {}
            }
            store.add_recent_at(&t, 1_000 + i as i64).unwrap();
            store.set_saved_track(&t, true).unwrap();
            store
                .save_download(&DownloadRecord {
                    track: t.clone(),
                    file_path: format!("C:/downloads/{id}.webm"),
                    quality: "High".into(),
                    downloaded_at: 2_000 + i as i64,
                })
                .unwrap();
        }
        let lists = load_library_track_lists(&store);
        let liked_count = (0..total).filter(|i| i % 3 == 0).count();
        let disliked_count = (0..total).filter(|i| i % 3 == 1).count();
        assert_eq!(lists.liked.len(), liked_count);
        assert_eq!(lists.disliked.len(), disliked_count);
        assert!(lists.liked.len() > 0 && lists.disliked.len() > 0);
        assert_eq!(lists.recent.len(), total);
        assert_eq!(lists.downloaded.len(), total);
        assert_eq!(lists.saved_tracks.len(), total);
        assert!(lists.recent.len() > 100);
        assert!(lists.downloaded.len() > 100);
        assert!(lists.saved_tracks.len() > 200);

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_playlist_reorder_helper_only_swaps_valid_tracks() {
        let tracks = vec![track("a"), track("b"), track("c")];
        assert_eq!(
            reordered_playlist_ids(&tracks, 0, 1),
            Some(vec!["b".to_string(), "a".to_string(), "c".to_string()])
        );
        assert_eq!(
            reordered_playlist_ids(&tracks, 1, 2),
            Some(vec!["a".to_string(), "c".to_string(), "b".to_string()])
        );
        assert_eq!(reordered_playlist_ids(&tracks, 1, 1), None);
        assert_eq!(reordered_playlist_ids(&tracks, 0, 3), None);
        assert_eq!(reordered_playlist_ids(&[], 0, 1), None);
    }

    #[test]
    fn local_playlist_management_and_suggestions_use_store_apis() {
        let (store, dir) = temp_store("local-playlists");
        assert!(store.create_playlist("   ").is_err());
        let id = store.create_playlist("Road trip").unwrap();
        let p1 = track("p1");
        let p2 = track("p2");
        let p3 = track("p3");
        assert!(store.add_track_to_playlist(id, &p1).unwrap());
        assert!(store.add_track_to_playlist(id, &p2).unwrap());
        assert!(!store.add_track_to_playlist(id, &p1).unwrap());
        store.set_rating(&p3, LikeStatus::Like).unwrap();

        let tracks = store.local_playlist_tracks(id).unwrap();
        let ids: Vec<String> = tracks.iter().map(|t| t.id.clone()).collect();
        assert_eq!(ids, vec!["p1".to_string(), "p2".to_string()]);
        let reordered = reordered_playlist_ids(&tracks, 0, 1).unwrap();
        store.reorder_playlist(id, &reordered).unwrap();
        let ids_after: Vec<String> = store
            .local_playlist_tracks(id)
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids_after, vec!["p2".to_string(), "p1".to_string()]);

        let existing: HashSet<String> = tracks.iter().map(|t| t.id.clone()).collect();
        let suggestions = suggested_tracks_for_playlist(&store, &existing, 42, 5);
        assert!(suggestions.iter().any(|t| t.id == "p3"));
        assert!(suggestions.iter().all(|t| !existing.contains(&t.id)));
        let unique: HashSet<&str> = suggestions.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(unique.len(), suggestions.len());
        let mut added = 0usize;
        for suggestion in &suggestions {
            if store.add_track_to_playlist(id, suggestion).unwrap() {
                added += 1;
            }
        }
        assert!(added >= 1);
        assert!(store
            .local_playlist_tracks(id)
            .unwrap()
            .iter()
            .any(|t| t.id == "p3"));

        store.remove_track_from_playlist(id, "p2").unwrap();
        let remaining: Vec<String> = store
            .local_playlist_tracks(id)
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert!(!remaining.contains(&"p2".to_string()));
        assert!(store.rename_playlist(id, "   ").is_err());
        store.rename_playlist(id, "Renamed").unwrap();
        assert_eq!(store.local_playlists().unwrap()[0].name, "Renamed");
        store.delete_playlist(id).unwrap();
        assert!(store.local_playlists().unwrap().is_empty());
        assert!(store.local_playlist_tracks(id).unwrap().is_empty());

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_filter_and_download_source_policy() {
        let mut settings = AppSettings::default();
        let explicit = Track {
            title: "Song (Explicit)".into(),
            ..track("explicit")
        };
        let clean = track("clean");
        assert!(settings.content.explicit_content_enabled);
        assert!(!explicit_track_blocked(&settings, &explicit));
        settings.content.explicit_content_enabled = false;
        assert!(explicit_track_blocked(&settings, &explicit));
        assert!(!explicit_track_blocked(&settings, &clean));

        let audio_only = ResolvedMedia {
            audio_url: "https://x/audio".into(),
            audio_mime: "audio/webm".into(),
            ..Default::default()
        };
        let selected = select_download_source(&audio_only, true);
        assert_eq!(selected.url, "https://x/audio");
        assert_eq!(selected.extension, "webm");
        assert!(!selected.is_video);

        let muxed = ResolvedMedia {
            audio_url: "https://x/audio".into(),
            audio_mime: "audio/webm".into(),
            video_url: Some("https://x/video".into()),
            video_mime: Some("video/mp4".into()),
            video_muxed: true,
            is_video_track: true,
            ..Default::default()
        };
        let selected = select_download_source(&muxed, true);
        assert_eq!(selected.url, "https://x/video");
        assert_eq!(selected.extension, "mp4");
        assert!(selected.is_video);
        // Setting off keeps audio even for a video track.
        let selected = select_download_source(&muxed, false);
        assert_eq!(selected.url, "https://x/audio");
        assert!(!selected.is_video);

        // Adaptive-only video cannot be muxed by the desktop downloader -> honest audio fallback.
        let adaptive = ResolvedMedia {
            audio_url: "https://x/audio".into(),
            audio_mime: "audio/mp4".into(),
            video_url: Some("https://x/video-only".into()),
            video_mime: Some("video/mp4".into()),
            video_muxed: false,
            is_video_track: true,
            ..Default::default()
        };
        let selected = select_download_source(&adaptive, true);
        assert_eq!(selected.url, "https://x/audio");
        assert_eq!(selected.extension, "m4a");
        assert!(!selected.is_video);
    }

    #[test]
    fn settings_labels_and_helpers_roundtrip() {
        assert_eq!(format_cache_bytes(0), "0 B");
        assert_eq!(format_cache_bytes(1536), "1.5 KB");
        assert_eq!(format_cache_bytes(2 * 1024 * 1024), "2.0 MB");
        assert_eq!(format_epoch_ms_utc(0), "1970-01-01 00:00");
        assert_eq!(format_epoch_ms_utc(1_700_000_000_000), "2023-11-14 22:13");
        assert_eq!(auto_backup_last_label(0), "Never");
        assert_eq!(auto_backup_last_label(1_700_000_000_000), "2023-11-14 22:13");

        assert_eq!(update_channel_from_label("F-Droid (Android only)"), UpdateChannel::Fdroid);
        assert_eq!(update_channel_from_label("Nightly (Android only)"), UpdateChannel::GitHubFossNightly);
        assert_eq!(update_channel_from_label("GitHub Releases"), UpdateChannel::GitHubRelease);
        assert_eq!(update_channel_label(UpdateChannel::GitHubRelease), "GitHub Releases");

        assert_eq!(backup_frequency_from_label("Weekly"), AutoBackupFrequency::Weekly);
        assert_eq!(backup_frequency_from_label("Monthly"), AutoBackupFrequency::Monthly);
        assert_eq!(backup_frequency_from_label("Daily"), AutoBackupFrequency::Daily);

        assert_eq!(cache_limit_from_label("Unlimited"), -1);
        assert_eq!(cache_limit_from_label("256 MB"), 256);
        assert_eq!(cache_limit_label(256), "256 MB");
        assert_eq!(cache_limit_label(-1), "Unlimited");

        assert_eq!(local_playlist_filter_from_label("Title"), LocalPlaylistFilter::Title);
        assert_eq!(local_playlist_filter_from_label("Newer first"), LocalPlaylistFilter::NewerFirst);
        assert_eq!(local_playlist_filter_label(LocalPlaylistFilter::CustomOrder), "Custom order");
    }

    #[test]
    fn color_dialog_initial_draft_resolves_theme_auto_and_mini_sections() {
        let mut settings = AppSettings::default();
        assert_eq!(
            color_dialog_initial_state(&settings, "primary"),
            ("#FDC5E2".to_string(), false)
        );
        assert_eq!(
            color_dialog_initial_state(&settings, "background"),
            ("#0F0E27".to_string(), false)
        );
        assert_eq!(
            color_dialog_initial_state(&settings, "surface"),
            ("#06050F".to_string(), false)
        );
        assert_eq!(
            color_dialog_initial_state(&settings, "text"),
            ("#F2F2F2".to_string(), false)
        );
        // Auto secondary text opens as the special "auto" draft; the preview uses the derived
        // onSurfaceVariant colour with its alpha removed.
        assert_eq!(
            color_dialog_initial_state(&settings, "secondary-text"),
            ("auto".to_string(), true)
        );
        let auto = color_dialog_auto_rgb(&settings);
        let derived = theme_from_settings(&settings).colors.on_surface_variant;
        assert_eq!((auto.r, auto.g, auto.b), (derived.r, derived.g, derived.b));

        settings.appearance.secondary_text_color = "#123456".into();
        assert_eq!(
            color_dialog_initial_state(&settings, "secondary-text"),
            ("#123456".to_string(), false)
        );
        settings.appearance.secondary_text_color = "auto".into();

        // Custom colours round-trip through the picker draft.
        settings.appearance.background_color = "#101112".into();
        settings.appearance.surface_color = "#202122".into();
        settings.appearance.text_color = "#F0F0F0".into();
        assert_eq!(
            color_dialog_initial_state(&settings, "background"),
            ("#101112".to_string(), false)
        );
        assert_eq!(
            color_dialog_initial_state(&settings, "surface"),
            ("#202122".to_string(), false)
        );

        // Mini-player rows edit the effective displayed colour: custom while the mini theme is
        // enabled, otherwise the main theme surface/accent.
        settings.desktop.mini_player.theme_enabled = true;
        settings.desktop.mini_player.background_color = "#112233".into();
        settings.desktop.mini_player.accent_color = "#445566".into();
        assert_eq!(
            color_dialog_initial_state(&settings, "mini-background"),
            ("#112233".to_string(), false)
        );
        assert_eq!(
            color_dialog_initial_state(&settings, "mini-accent"),
            ("#445566".to_string(), false)
        );
        settings.desktop.mini_player.theme_enabled = false;
        let theme = theme_from_settings(&settings);
        assert_eq!(
            color_dialog_initial_state(&settings, "mini-background"),
            (theme.colors.surface.hex(), false)
        );
        assert_eq!(
            color_dialog_initial_state(&settings, "mini-accent"),
            (theme.colors.primary.hex(), false)
        );
    }

    #[test]
    fn finished_track_idle_is_not_retried_as_initial_load_stall() {
        // Long track reached EOF: mpv is idle at time 0, but playback did start earlier, so this
        // must fall through to end-of-track queue handling instead of replaying the same track.
        assert!(!should_retry_initial_load_stall(true, 180.0, true, false));
        // A stream that never started playing is still retried after 8 seconds.
        assert!(should_retry_initial_load_stall(false, 8.5, true, false));
        // Paused idle or not enough elapsed time is not a load stall.
        assert!(!should_retry_initial_load_stall(false, 8.5, true, true));
        assert!(!should_retry_initial_load_stall(false, 7.9, true, false));
    }

    #[test]
    fn premature_video_eof_is_detected_far_from_known_end() {
        // Video track interrupted at 42s of a 180s track: resume from 42s.
        assert_eq!(
            video_playback_ended_prematurely(true, true, false, true, 42.0, 42.0, 180.0),
            Some(42.0)
        );
        // Network/load error resets mpv time-pos to 0 and goes idle: resume from last playing pos.
        assert_eq!(
            video_playback_ended_prematurely(true, true, false, true, 42.0, 0.0, 180.0),
            Some(42.0)
        );
        // Real track end (EOF at/near duration) is not premature.
        assert_eq!(
            video_playback_ended_prematurely(true, true, false, true, 180.0, 180.0, 180.0),
            None
        );
        assert_eq!(
            video_playback_ended_prematurely(true, true, false, true, 178.5, 178.5, 180.0),
            None
        );
        // Last 3 seconds are allowed to finish normally.
        assert_eq!(
            video_playback_ended_prematurely(true, true, false, true, 177.2, 177.2, 180.0),
            None
        );
        // Audio-only streams use the same position-preserving recovery.
        assert_eq!(
            video_playback_ended_prematurely(false, true, false, true, 42.0, 0.0, 180.0),
            Some(42.0)
        );
        assert_eq!(
            video_playback_ended_prematurely(true, true, true, true, 42.0, 0.0, 180.0),
            None
        );
        assert_eq!(
            video_playback_ended_prematurely(true, false, false, true, 42.0, 0.0, 180.0),
            None
        );
        assert_eq!(
            video_playback_ended_prematurely(true, true, false, true, 42.0, 0.0, 0.0),
            None
        );
        // Not idle/eof yet: nothing to recover.
        assert_eq!(
            video_playback_ended_prematurely(true, true, false, false, 42.0, 42.0, 180.0),
            None
        );
        // A stream that dies immediately after starting still gets the bounded retry budget.
        assert_eq!(
            video_playback_ended_prematurely(true, true, false, true, 0.2, 0.0, 180.0),
            Some(0.2)
        );
    }

    #[test]
    fn video_recovery_backoff_is_bounded_and_falls_back_to_audio() {
        assert_eq!(video_recovery_backoff_ms(0), 250);
        assert_eq!(video_recovery_backoff_ms(1), 800);
        assert_eq!(video_recovery_backoff_ms(2), 2_000);
        assert_eq!(VIDEO_RECOVERY_MAX_ATTEMPTS, 3);
        assert!(VIDEO_RECOVERY_MAX_ATTEMPTS <= 5, "retries must stay bounded");
        // First attempt keeps video; later attempts use audio-only fallback.
        assert!(video_recovery_include_video(0, true));
        assert!(!video_recovery_include_video(1, true));
        assert!(!video_recovery_include_video(2, true));
        assert!(!video_recovery_include_video(0, false));
    }

    fn playback_recovery_fixture(position_secs: f64) -> VideoRecoveryState {
        VideoRecoveryState {
            track_id: "fixture".into(),
            title: "Fixture".into(),
            position_secs,
            attempt: 1,
            phase: VideoRecoveryPhase::Reloading,
            next_action_at: Instant::now(),
            reloaded_at: None,
            audio_only_fallback: false,
            video_requested: true,
            progress_from: None,
            corrective_seek_sent: false,
        }
    }

    #[test]
    fn playback_recovery_reload_trace_requires_progress_and_bounds_frozen_players() {
        let mut recovery = playback_recovery_fixture(42.0);
        assert_eq!(recovery.reload_action(0.1, false, 0.0), RecoveryReloadAction::Wait);
        assert_eq!(recovery.reload_action(1.0, true, 0.0), RecoveryReloadAction::Seek);
        recovery.corrective_seek_sent = true;
        assert_eq!(recovery.reload_action(1.05, true, 0.0), RecoveryReloadAction::Wait);
        assert_eq!(recovery.reload_action(1.1, true, 42.0), RecoveryReloadAction::Observe(42.0));
        recovery.progress_from = Some(42.0);
        assert_eq!(recovery.reload_action(1.2, true, 42.0), RecoveryReloadAction::Wait);
        assert_eq!(recovery.reload_action(1.3, true, 42.1), RecoveryReloadAction::Resumed);
        // Frozen mpv may report playing or idle, at zero OR a nonzero resume position.
        for (playing, time) in [(true, 42.0), (false, 42.0), (true, 0.0), (false, 0.0)] {
            assert_eq!(recovery.reload_action(8.0, playing, time), RecoveryReloadAction::Retry);
        }
        // Initial retry starts at zero but still requires actual progress before success.
        let mut initial = playback_recovery_fixture(0.0);
        assert_eq!(initial.reload_action(0.1, true, 0.0), RecoveryReloadAction::Observe(0.0));
        initial.progress_from = Some(0.0);
        assert_eq!(initial.reload_action(0.2, true, 0.2), RecoveryReloadAction::Resumed);
    }

    #[test]
    fn playback_recovery_attempt_budget_covers_initial_error_and_repeated_interruptions() {
        // Attempt zero is the initial resolve/load; failures/timeouts consume the same budget.
        let mut attempt = 0;
        let mut attempts = vec![attempt];
        while let Some(next) = next_recovery_attempt(attempt) {
            attempt = next;
            attempts.push(attempt);
        }
        assert_eq!(attempts, vec![0, 1, 2]);
        assert_eq!(next_recovery_attempt(u32::MAX), None);
        // The first fresh resolve preserves video; only the last falls back to audio.
        assert!(video_recovery_include_video(1_u32.saturating_sub(1), true));
        assert!(!video_recovery_include_video(2_u32.saturating_sub(1), true));
    }

    #[test]
    fn playback_recovery_ignores_cancelled_switched_and_superseded_results() {
        assert!(playback_result_is_current(7, 7, Some("fixture"), "fixture"));
        // Pause/stop increments the generation, including when there is no mpv instance.
        assert!(!playback_result_is_current(8, 7, Some("fixture"), "fixture"));
        assert!(!playback_result_is_current(7, 7, Some("other"), "fixture"));
        assert!(!playback_result_is_current(7, 7, None, "fixture"));
        let mut recovery = playback_recovery_fixture(42.0);
        recovery.phase = VideoRecoveryPhase::Resolving;
        assert!(recovery.matches_result("fixture", 1));
        assert!(!recovery.matches_result("fixture", 0));
        assert!(!recovery.matches_result("other", 1));
        recovery.phase = VideoRecoveryPhase::WaitingToResolve;
        assert!(!recovery.matches_result("fixture", 1));
    }

    #[test]
    fn recovery_idle_tail_and_stall_have_no_gap_after_clock_reset() {
        for (last, end) in [(42.0, false), (177.0, false), (177.5, true), (179.9, true)] {
            assert_eq!(interrupted_position(0.0, last), last);
            assert_eq!(idle_at_track_end(0.0, last, 180.0), end);
            assert_eq!(playback_stall_candidate(
                true, false, false, false, false, 0.0, 0.0, last, 180.0,
            ), !end);
        }
        assert!(!idle_at_track_end(0.0, 0.0, 2.0));
        assert!(!idle_at_track_end(0.0, 42.0, 0.0));
    }

    #[test]
    fn playback_recovery_stall_traces_respect_pause_seek_progress_and_unknown_duration() {
        let stall = |paused, eof, seeking, time, previous, duration| playback_stall_candidate(
            true, paused, eof, false, seeking, time, previous, 42.0, duration,
        );
        assert!(stall(false, false, false, 42.0, 42.0, 180.0));
        assert!(stall(false, false, false, 0.0, 0.0, 180.0));
        assert!(stall(false, false, false, 42.0, 42.0, 0.0));
        assert!(!stall(true, false, false, 42.0, 42.0, 180.0));
        assert!(!stall(false, true, false, 42.0, 42.0, 180.0));
        assert!(!stall(false, false, true, 42.0, 42.0, 180.0));
        assert!(!stall(false, false, false, 42.025, 42.0, 180.0));
        assert!(!playback_stall_candidate(true, false, false, false, false,
            179.0, 179.0, 179.0, 180.0));
    }

    #[test]
    fn playback_recovery_failure_traversal_is_finite_with_shuffle_repeat_and_duplicates() {
        let ids = ["a", "b", "a", "c"];
        let order = [2, 0, 3, 1];
        let mut failures = PlaybackFailureTraversal::default();
        failures.record_failure("a", ids.iter().map(|id| id.to_string()));
        let mut current = 0;
        let mut visited = Vec::new();
        while let Some(next) = next_failed_playback_index(4, current, Some(&order), true,
            |index| failures.eligible(ids[index]))
        {
            visited.push(next);
            failures.record_failure(ids[next], ids.iter().map(|id| id.to_string()));
            current = next;
        }
        assert_eq!(visited, vec![3, 1]);
        // A newly prefetched page cannot extend this exhausted traversal.
        failures.record_failure("c", ["a", "b", "c", "new-page-track"].into_iter().map(str::to_string));
        assert!(!failures.eligible("new-page-track"));
        failures.clear(); // manual selection starts a new traversal
        failures.record_failure("a", ["a", "new-page-track"].into_iter().map(str::to_string));
        assert!(failures.eligible("new-page-track"));
        // Repeat-one behaves like repeat-off for failure skipping, not a replay of the failure.
        assert_eq!(next_failed_playback_index(3, 0, None, false, |_| true), Some(1));
        assert_eq!(next_failed_playback_index(3, 2, None, false, |_| true), None);
        for repeat_all in [false, true] {
            assert_eq!(next_failed_playback_index(1, 0, None, repeat_all, |_| true), None);
            let mut inspected = 0;
            assert_eq!(next_failed_playback_index(4, 0, Some(&order), repeat_all, |_| {
                inspected += 1; false // explicit/disliked or previously failed
            }), None);
            assert!(inspected <= 3);
        }
    }

    #[test]
    fn playback_recovery_download_fixture_uses_local_source_without_network() {
        let media = downloaded_playback_media("offline", "fixture.M4A".into());
        assert_eq!(media.video_id, "offline");
        assert_eq!(media.audio_url, "fixture.M4A");
        assert_eq!(media.audio_mime, "audio/mp4");
        assert_eq!(media.source, "download");
        assert!(!media.is_video_track);
        assert!(media.playback_tracking.is_none());
    }

    #[test]
    fn synced_lyrics_highlight_follows_timestamps_and_plain_fallback_has_no_lines() {
        let line = |start_ms: u64, end_ms: u64, text: &str| LyricDisplayLine {
            start_ms,
            end_ms,
            text: text.to_string(),
            words: Vec::new(),
        };
        let lines = vec![
            line(1_000, 2_000, "one"),
            line(3_000, 4_000, "two"),
            line(5_000, 6_000, "three"),
        ];
        assert_eq!(AppState::active_lyric_line(&lines, 0), -1);
        assert_eq!(AppState::active_lyric_line(&lines, 999), -1);
        assert_eq!(AppState::active_lyric_line(&lines, 1_000), 0);
        assert_eq!(AppState::active_lyric_line(&lines, 2_999), 0);
        assert_eq!(AppState::active_lyric_line(&lines, 3_000), 1);
        assert_eq!(AppState::active_lyric_line(&lines, 99_999), 2);

        let plain = aira_core::lyrics::parse_unsynced_lyrics("Plain line one\nPlain line two");
        let (synced, ui_lines) = AppState::apply_lyrics_document_internal(&plain);
        assert!(!synced);
        assert!(ui_lines.is_empty());
        let timed = aira_core::lyrics::parse_synced_lyrics("[00:01.00] Hello\n[00:03.00] World");
        let (synced, ui_lines) = AppState::apply_lyrics_document_internal(&timed);
        assert!(synced);
        assert_eq!(ui_lines, vec![
            line(1_000, 0, "Hello"),
            line(3_000, 0, "World")
        ]);
    }

    #[test]
    fn lyrics_requests_refresh_in_sidebar_or_open_fullscreen_overlay() {
        assert!(lyrics_requested_for("lyrics", false));
        assert!(lyrics_requested_for("queue", true));
        assert!(lyrics_requested_for("description", true));
        assert!(!lyrics_requested_for("queue", false));
        assert!(!lyrics_requested_for("description", false));
        assert_eq!(lyrics_seek_target_secs(0), Some(0.0));
        assert_eq!(lyrics_seek_target_secs(1_250), Some(1.25));
        assert_eq!(lyrics_seek_target_secs(-1), None);
    }

    #[test]
    fn rich_sync_words_preserve_word_timings() {
        let timed = aira_core::lyrics::parse_ttml_lyrics(
            r#"<p begin="00:01.500" end="00:03.000"><span begin="00:01.500" end="00:02.000">Hello</span><span begin="00:02.000" end="00:03.000">big</span><span begin="00:02.500" end="00:03.000">world</span></p>"#,
        );
        assert_eq!(timed.sync_type, "RICH_SYNCED");
        let (synced, ui_lines) = AppState::apply_lyrics_document_internal(&timed);
        assert!(synced);
        assert_eq!(ui_lines[0].text, "Hello big world");
        assert_eq!(ui_lines[0].words, vec![
            (1_500, "Hello".to_string()),
            (2_000, "big".to_string()),
            (2_500, "world".to_string()),
        ]);

        let parsed = AppState::parse_rich_sync_words("untimed intro <00:01.25> one  <1:02.345>two");
        assert_eq!(parsed, vec![
            (1_250, "one".to_string()),
            (62_345, "two".to_string()),
        ]);
        assert!(AppState::parse_rich_sync_words("no timestamps").is_empty());
        // Fractional seconds are decimal digits, not an integer: leading zeroes must count.
        let ms = AppState::parse_rich_sync_words("<00:01.010>ten <00:02.050>fifty <00:03.005>five");
        assert_eq!(ms, vec![
            (1_010, "ten".to_string()),
            (2_050, "fifty".to_string()),
            (3_005, "five".to_string()),
        ]);
    }

    #[test]
    fn lyrics_meta_reports_synced_rich_and_unsynced_in_both_locales() {
        let line = aira_core::lyrics::parse_synced_lyrics("[00:01.00]Hello");
        let rich = aira_core::lyrics::parse_synced_lyrics("[00:01.00]<00:01.00>Hello <00:02.00>world");
        let plain = aira_core::lyrics::parse_unsynced_lyrics("Hello\nworld");
        assert_eq!(lyrics_meta(&line, LyricsProviderId::Lrclib, "ru-RU"), "Синхронизировано · LRCLIB");
        assert_eq!(lyrics_meta(&rich, LyricsProviderId::Lrclib, "ru-RU"), "Подробная синхронизация · LRCLIB");
        assert_eq!(lyrics_meta(&plain, LyricsProviderId::Lrclib, "ru-RU"), "Без синхронизации · LRCLIB");
        assert_eq!(lyrics_meta(&line, LyricsProviderId::Lrclib, "en-US"), "Synced · LRCLIB");
        assert_eq!(lyrics_meta(&rich, LyricsProviderId::Lrclib, "en-US"), "Rich synced · LRCLIB");
        assert_eq!(lyrics_meta(&plain, LyricsProviderId::Lrclib, "en-US"), "Unsynced · LRCLIB");
        assert!(is_timed_document(&line));
        assert!(is_timed_document(&rich));
        assert!(!is_timed_document(&plain));
    }

    #[test]
    fn lyric_line_items_assign_word_end_timings_for_rich_sync_wipes() {
        let lines = vec![
            LyricDisplayLine {
                start_ms: 1_000,
                end_ms: 3_000,
                text: "one two".into(),
                words: vec![(1_000, "one".into()), (1_500, "two".into())],
            },
            LyricDisplayLine {
                start_ms: 4_000,
                end_ms: 0,
                text: "solo".into(),
                words: vec![(4_000, "solo".into())],
            },
        ];
        let items = AppState::lyric_line_items(&lines);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].time_ms, 1_000);
        assert_eq!(items[0].end_ms, 3_000);
        assert_eq!(items[0].text, "one two");
        let words = items[0].words.clone();
        assert_eq!(words.row_count(), 2);
        let w0 = words.row_data(0).unwrap();
        let w1 = words.row_data(1).unwrap();
        assert_eq!((w0.start_ms, w0.end_ms, w0.text.as_str()), (1_000, 1_500, "one"));
        // Last word without a valid line end falls back to line end (w1 -> 3000).
        assert_eq!((w1.start_ms, w1.end_ms, w1.text.as_str()), (1_500, 3_000, "two"));
        // Invalid line end (0) falls back to start + 500 ms.
        let solo = items[1].words.row_data(0).unwrap();
        assert_eq!((solo.start_ms, solo.end_ms), (4_000, 4_500));
    }

    #[test]
    fn queue_reorder_keeps_current_track_and_updates_sequential_playback() {
        let mut queue = vec!["a", "b", "c", "d"];
        let mut current = Some(1usize); // b
        let mut shuffle = Vec::new();
        let mut cursor = 0usize;
        assert!(reorder_queue_state(&mut queue, &mut current, &mut shuffle, &mut cursor, 3, 0));
        assert_eq!(queue, vec!["d", "a", "b", "c"]);
        assert_eq!(current, Some(2), "current track b moved from index 1 to 2");
        assert_eq!(queue[current.unwrap()], "b");
        // Moving the current row itself updates its index.
        assert!(reorder_queue_state(&mut queue, &mut current, &mut shuffle, &mut cursor, 2, 0));
        assert_eq!(queue, vec!["b", "d", "a", "c"]);
        assert_eq!(current, Some(0));
        // Moving a row across the current one shifts the current index.
        assert!(reorder_queue_state(&mut queue, &mut current, &mut shuffle, &mut cursor, 3, 1));
        assert_eq!(queue, vec!["b", "c", "d", "a"]);
        assert_eq!(current, Some(0));
        // Out of range / no-op moves are rejected.
        assert!(!reorder_queue_state(&mut queue, &mut current, &mut shuffle, &mut cursor, 0, 0));
        assert!(!reorder_queue_state(&mut queue, &mut current, &mut shuffle, &mut cursor, 0, 9));
        // Next-track semantic: after current b at 0, sequential order plays c, d, a.
        assert_eq!(&queue[current.unwrap() + 1..], &["c", "d", "a"]);
    }

    #[test]
    fn queue_reorder_remaps_shuffle_order_and_keeps_current_cursor() {
        // Shuffle playback order is [c, a, d, b] (source indices), current is a at source 0.
        let mut queue = vec!["a", "b", "c", "d"];
        let mut current = Some(0usize);
        let mut shuffle = vec![2usize, 0, 3, 1];
        let mut cursor = 1usize;
        // Drag source index 2 ("c") to index 0 -> source [c, a, b, d]; shuffle maps to [0, 1, 3, 2].
        assert!(reorder_queue_state(&mut queue, &mut current, &mut shuffle, &mut cursor, 2, 0));
        assert_eq!(queue, vec!["c", "a", "b", "d"]);
        assert_eq!(current, Some(1), "current a stays selected at new source index 1");
        let mut sorted = shuffle.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3], "shuffle order stays a permutation");
        assert_eq!(shuffle, vec![0, 1, 3, 2]);
        // Same shuffled track sequence and cursor still points at the current entry.
        assert_eq!(cursor, 1);
        assert_eq!(shuffle[cursor], current.unwrap());
        assert_eq!(queue[shuffle[cursor]], "a");

        // Move the current entry in source order: index 1 -> 3 => [c, b, d, a].
        assert!(reorder_queue_state(&mut queue, &mut current, &mut shuffle, &mut cursor, 1, 3));
        assert_eq!(queue, vec!["c", "b", "d", "a"]);
        assert_eq!(current, Some(3));
        assert_eq!(shuffle, vec![0, 3, 2, 1]);
        assert_eq!(cursor, 1);
        assert_eq!(shuffle[cursor], 3);
        assert_eq!(queue[shuffle[cursor]], "a");
        let mut sorted = shuffle.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3]);
    }

    #[test]
    fn disliked_tracks_are_excluded_from_auto_queues_but_playlist_and_single_are_allowed() {
        let (store, dir) = temp_store("disliked-auto-queue");
        let a = track("auto-a");
        let b = track("auto-b");
        let c = track("auto-c");
        let d = track("auto-d");
        for t in [&a, &b, &c, &d] {
            store.set_rating(t, LikeStatus::None).unwrap();
        }
        store.set_rating(&b, LikeStatus::Dislike).unwrap();
        store.set_rating(&d, LikeStatus::Dislike).unwrap();
        let is_disliked = |id: &str| store.is_disliked(id);

        // Auto queue built around clicked c drops disliked b/d and remaps the current index.
        let queue = vec![a.clone(), b.clone(), c.clone(), d.clone()];
        let (filtered, index) = filter_auto_queue_tracks(queue.clone(), 2, is_disliked);
        assert_eq!(
            filtered.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["auto-a", "auto-c"]
        );
        assert_eq!(index, 1);
        assert_eq!(filtered[index].id, "auto-c");

        // Explicitly clicking a disliked track keeps just that clicked entry in an auto queue;
        // every other disliked track is still excluded.
        let (clicked, index) = filter_auto_queue_tracks(queue.clone(), 1, is_disliked);
        assert_eq!(
            clicked.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["auto-a", "auto-b", "auto-c"]
        );
        assert_eq!(index, 1);
        assert_eq!(clicked[index].id, "auto-b");

        // Radio/mix style source filtering drops every disliked track.
        let radio = filter_disliked_tracks(queue.clone(), is_disliked);
        assert_eq!(
            radio.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["auto-a", "auto-c"]
        );

        // Source classification: only explicit remote/local playlists and single-track plays
        // are allowed to keep disliked tracks; autoplay/recommendation queues are not.
        assert!(!QueueAccess::Auto.allows_disliked());
        assert!(QueueAccess::SingleTrack.allows_disliked());
        assert!(QueueAccess::Playlist.allows_disliked());
        let remote = QueueSource::RemotePlaylist {
            playlist_id: "PL1".into(),
            continuation: None,
            binding_key: Some("playlist:PL1".into()),
        };
        assert_eq!(remote.access(), QueueAccess::Playlist);
        assert_eq!(remote.binding_key().as_deref(), Some("playlist:PL1"));
        assert_eq!(
            QueueSource::LocalPlaylist { id: Some(7) }.access(),
            QueueAccess::Playlist
        );
        assert_eq!(
            QueueSource::LocalPlaylist { id: Some(7) }.binding_key().as_deref(),
            Some("local:7")
        );
        assert_eq!(
            QueueSource::Album { album_id: "MPRE1".into() }.binding_key().as_deref(),
            Some("album:MPRE1")
        );
        assert_eq!(
            QueueSource::Album { album_id: "MPRE1".into() }.access(),
            QueueAccess::Auto
        );
        assert_eq!(QueueSource::SingleTrack.access(), QueueAccess::SingleTrack);
        assert_eq!(QueueSource::SingleTrack.binding_key(), None);
        assert_eq!(QueueSource::Other.access(), QueueAccess::Auto);
        assert_eq!(QueueSource::Other.binding_key(), None);
        assert!(should_prune_disliked_queue(QueueAccess::Auto));
        assert!(!should_prune_disliked_queue(QueueAccess::Playlist));
        assert!(!should_prune_disliked_queue(QueueAccess::SingleTrack));

        // Persisted snapshot keeps the explicit-queue bit; older JSON defaults to auto.
        let saved = PlaybackQueueState {
            queue: queue.clone(),
            index: Some(2),
            playlist_id: None,
            allow_disliked: true,
            ..Default::default()
        };
        assert_eq!(saved_queue_access(&saved), QueueAccess::SingleTrack);
        let legacy = PlaybackQueueState {
            queue,
            index: Some(2),
            ..Default::default()
        };
        assert_eq!(saved_queue_access(&legacy), QueueAccess::Auto);
        let round: PlaybackQueueState =
            serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        assert!(round.allow_disliked);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dislike_action_prunes_noncurrent_disliked_items_and_remaps_queue_shuffle_indices() {
        let (store, dir) = temp_store("disliked-prune");
        let tracks: Vec<Track> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|id| track(id))
            .collect();
        for t in &tracks {
            store.set_rating(t, LikeStatus::None).unwrap();
        }
        // b and d are disliked; c is currently playing.
        store.set_rating(&tracks[1], LikeStatus::Dislike).unwrap();
        store.set_rating(&tracks[3], LikeStatus::Dislike).unwrap();
        let mut queue = tracks.clone();
        let mut current = Some(2usize);
        let mut shuffle = vec![4usize, 1, 2, 0, 3];
        let mut cursor = 2usize;
        assert_eq!(shuffle[cursor], 2);
        let removed = prune_disliked_from_auto_queue(
            &mut queue,
            &mut current,
            &mut shuffle,
            &mut cursor,
            |id| store.is_disliked(id),
        );
        assert!(removed);
        assert_eq!(
            queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["a", "c", "e"]
        );
        assert_eq!(current, Some(1));
        assert_eq!(queue[current.unwrap()].id, "c");
        // Shuffle source indices are remapped: [e(4), c(2), a(0)] -> [2, 1, 0].
        assert_eq!(shuffle, vec![2, 1, 0]);
        assert_eq!(cursor, 1);
        assert_eq!(shuffle[cursor], current.unwrap());
        assert_eq!(queue[shuffle[cursor]].id, "c");

        // Disliking the playing track keeps it in the queue until playback moves on, while
        // other disliked tracks are still pruned.
        store.set_rating(&tracks[0], LikeStatus::Dislike).unwrap();
        store.set_rating(&tracks[4], LikeStatus::Dislike).unwrap();
        let mut queue = tracks.clone();
        let mut current = Some(2usize); // c, not disliked
        let mut shuffle = vec![2usize, 0, 1, 3, 4];
        let mut cursor = 0usize;
        let removed = prune_disliked_from_auto_queue(
            &mut queue,
            &mut current,
            &mut shuffle,
            &mut cursor,
            |id| store.is_disliked(id),
        );
        assert!(removed);
        assert_eq!(
            queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["c"]
        );
        assert_eq!(current, Some(0));
        assert_eq!(shuffle, vec![0]);
        assert_eq!(cursor, 0);

        // Even when the current playing track is itself disliked it remains selected.
        let mut queue = tracks.clone();
        let mut current = Some(1usize); // b is disliked and playing
        let mut shuffle = vec![1usize, 0, 2, 3, 4];
        let mut cursor = 0usize;
        let removed = prune_disliked_from_auto_queue(
            &mut queue,
            &mut current,
            &mut shuffle,
            &mut cursor,
            |id| store.is_disliked(id),
        );
        assert!(removed);
        assert_eq!(
            queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["b", "c"]
        );
        assert_eq!(current, Some(0));
        assert_eq!(queue[current.unwrap()].id, "b");
        assert_eq!(shuffle, vec![0, 1]);
        assert_eq!(cursor, 0);

        // A queue with no disliked tracks is untouched (no spurious UI refresh).
        let mut clean = vec![tracks[2].clone()];
        let mut clean_current = Some(0usize);
        let mut clean_shuffle = vec![0usize];
        let mut clean_cursor = 0usize;
        assert!(!prune_disliked_from_auto_queue(
            &mut clean,
            &mut clean_current,
            &mut clean_shuffle,
            &mut clean_cursor,
            |id| store.is_disliked(id),
        ));
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restored_playback_state_respects_save_playback_state() {
        assert_eq!(
            restored_playback_state(true, true, SettingsRepeatMode::All),
            (true, SettingsRepeatMode::All)
        );
        assert_eq!(
            restored_playback_state(false, true, SettingsRepeatMode::All),
            (false, SettingsRepeatMode::Off)
        );
        assert_eq!(
            restored_playback_state(false, false, SettingsRepeatMode::One),
            (false, SettingsRepeatMode::Off)
        );
    }

    #[test]
    fn account_key_helpers_prefer_email_then_page_id_then_name() {
        let mut info = AccountProfileInfo {
            name: "Alice".into(),
            email: "alice@example.com".into(),
            page_id: Some("page-a".into()),
            thumb: None,
        };
        assert_eq!(google_account_key(&info), "alice@example.com");
        info.email.clear();
        assert_eq!(google_account_key(&info), "page-a");
        info.page_id = Some("  ".into());
        assert_eq!(google_account_key(&info), "Alice");
        info.name = "   ".into();
        assert_eq!(google_account_key(&info), "current");

        let mut settings = AppSettings::default();
        assert_eq!(account_key_from_settings(&settings), "current");
        settings.account.account_name = "Legacy User".into();
        assert_eq!(account_key_from_settings(&settings), "Legacy User");
        settings.account.page_id = "page-legacy".into();
        assert_eq!(account_key_from_settings(&settings), "page-legacy");
    }

    #[test]
    fn account_initials_fallbacks_use_name_or_email() {
        assert_eq!(account_initials("Alice Smith", "alice@example.com"), "AS");
        assert_eq!(account_initials("alice", "alice@example.com"), "A");
        assert_eq!(account_initials("", "alice@example.com"), "A");
        assert_eq!(account_initials("  ", "  "), "");
        assert_eq!(account_initials("YouTube Music account", ""), "YM");
        assert_eq!(account_initials("Иван Петров", ""), "ИП");
    }

    fn test_image(width: u32) -> Image {
        let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            &vec![200u8; (width * width * 4) as usize],
            width,
            width,
        );
        Image::from_rgba8(buffer)
    }

    fn test_job(key: &str, priority: u8) -> ImageJob {
        ImageJob {
            key: key.into(),
            url: format!("https://example.invalid/{key}.jpg"),
            fallback_url: None,
            size: 96,
            avatar: false,
            cookie: None,
            priority,
        }
    }

    #[test]
    fn image_cache_lru_keeps_recent_covers_and_evicts_oldest() {
        let mut cache = ImageCache::new();
        cache.insert("a".into(), test_image(4), 64);
        cache.insert("b".into(), test_image(4), 64);
        cache.insert("c".into(), test_image(4), 64);
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.bytes(), 192);
        // Touch "a" so "b" becomes the least-recently-used entry.
        assert!(cache.get("a").is_some());
        let evicted = cache.evict_to_limits(2, usize::MAX);
        assert_eq!(evicted, vec!["b".to_string()]);
        assert!(cache.get("a").is_some());
        assert!(cache.get("c").is_some());
        assert!(cache.get("b").is_none());
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.bytes(), 128);
    }

    #[test]
    fn image_cache_byte_budget_evicts_lru_and_reports_bytes() {
        let mut cache = ImageCache::new();
        cache.insert("a".into(), test_image(4), 64);
        cache.insert("b".into(), test_image(4), 64);
        cache.insert("c".into(), test_image(4), 64);
        let evicted = cache.evict_to_limits(10, 128);
        assert_eq!(evicted, vec!["a".to_string()]);
        assert_eq!(cache.bytes(), 128);
        assert_eq!(cache.len(), 2);
        // Replacing an existing key updates byte accounting instead of double-counting.
        cache.insert("c".into(), test_image(4), 64);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.bytes(), 128);
        let removed = cache.remove("b");
        assert!(removed.is_some());
        assert_eq!(cache.bytes(), 64);
    }

    #[test]
    fn image_cache_byte_limit_uses_default_for_unlimited_setting() {
        assert_eq!(image_cache_byte_limit(-1), DEFAULT_IMAGE_CACHE_BYTES);
        assert_eq!(image_cache_byte_limit(0), DEFAULT_IMAGE_CACHE_BYTES);
        assert_eq!(image_cache_byte_limit(12), 12 * 1024 * 1024);
    }

    #[test]
    fn shell_registration_is_skipped_for_test_builds_and_env_guard() {
        assert!(!shell_integration_allowed_for(Some("1"), None));
        assert!(!shell_integration_allowed_for(Some("true"), None));
        assert!(shell_integration_allowed_for(None, None));
        assert!(shell_integration_allowed_for(
            None,
            Some(r"C:\dev\Aira\rust\target\release\aira-desktop.exe")
        ));
        assert!(!shell_integration_allowed_for(
            None,
            Some(r"G:\aira-target-ci\release\aira-desktop.exe")
        ));
        assert!(!shell_integration_allowed_for(
            None,
            Some(r"C:\repo\rust\target\debug\aira-desktop.exe")
        ));
        assert!(shell_integration_allowed_for(
            None,
            Some(r"C:\Program Files\Aira\aira-desktop.exe")
        ));
    }

    #[test]
    fn animated_background_timer_runs_only_when_visible_and_foreground() {
        assert!(background_animation_should_run(true, true, false, true));
        assert!(!background_animation_should_run(false, true, false, true));
        assert!(!background_animation_should_run(true, false, false, true));
        assert!(!background_animation_should_run(true, true, true, true));
        assert!(!background_animation_should_run(true, true, false, false));
    }

    #[test]
    fn wave_surfaces_include_only_actually_visible_bars() {
        let home = wave_surfaces_for(true, true, false, false, false, false, true, false, false);
        assert_eq!(
            home,
            WaveSurfaces {
                mini: true,
                ..WaveSurfaces::default()
            }
        );
        let now = wave_surfaces_for(true, true, false, true, true, false, true, false, false);
        assert!(now.mini && now.np && !now.zen && !now.fs && !now.island);
        let zen = wave_surfaces_for(true, true, true, false, false, false, true, false, false);
        assert!(zen.zen && !zen.mini && !zen.np && !zen.fs);
        let zen_hidden = wave_surfaces_for(true, true, true, false, false, false, false, false, false);
        assert!(!zen_hidden.any());
        let fs = wave_surfaces_for(true, true, false, false, false, true, true, false, false);
        assert!(fs.fs && !fs.mini && !fs.zen);
        let island = wave_surfaces_for(false, true, false, false, false, false, true, true, true);
        assert!(island.island && !island.any_main() && island.any());
        let island_compact = wave_surfaces_for(false, true, false, false, false, false, true, true, false);
        assert!(!island_compact.any());
    }

    #[test]
    fn list_activity_tracks_page_library_tab_and_now_playing_overlay() {
        assert!(list_is_active_for(ListRef::Quick, "home", "your", false));
        assert!(list_is_active_for(ListRef::Row(3), "home", "your", false));
        assert!(!list_is_active_for(ListRef::Liked, "home", "liked", false));
        assert!(list_is_active_for(ListRef::Liked, "library", "liked", false));
        assert!(!list_is_active_for(ListRef::Liked, "library", "your", false));
        assert!(list_is_active_for(ListRef::Recent, "library", "your", false));
        assert!(list_is_active_for(ListRef::SavedTracks, "library", "favorite", false));
        assert!(list_is_active_for(ListRef::StatsTracks, "library", "most", false));
        assert!(list_is_active_for(ListRef::Queue, "home", "your", true));
        assert!(!list_is_active_for(ListRef::Queue, "home", "your", false));
        assert!(list_is_active_for(ListRef::DetailTracks, "detail", "your", false));
        assert!(list_is_active_for(ListRef::LocalPlaylists, "home", "your", false));
        // Search lives inline on Home, so its result and suggestion covers must stay active.
        for list in [
            ListRef::Search,
            ListRef::SearchVideos,
            ListRef::SearchSuggestions,
            ListRef::SearchAlbums,
            ListRef::SearchArtists,
            ListRef::SearchPlaylists,
        ] {
            assert!(list_is_active_for(list, "home", "your", false));
        }
        assert!(!list_is_active_for(ListRef::Search, "settings", "your", false));
    }

    #[test]
    fn card_list_release_drops_covers_and_hydrate_restores_them() {
        let queue = Arc::new(ImageQueue::default());
        let mut cache = ImageCache::new();
        let mut requested = HashSet::new();
        let url = "https://example/hydrate.jpg";
        let key = format!("{ROW_COVER_SIZE}:false:{url}");
        let image = test_image(4);
        cache.insert(key.clone(), image.clone(), 64);
        let card = Card {
            key: "track:t1".into(),
            kind: CardKind::Track,
            id: "t1".into(),
            title: "Title".into(),
            subtitle: "Artist".into(),
            thumbnail: Some(url.into()),
            round: false,
            track: None,
            playlist_id: None,
        };
        let make_item = || CardItem {
            id: "track:t1".into(),
            title: "Title".into(),
            subtitle: "Artist".into(),
            artists: "Artist".into(),
            cover: Image::default(),
            is_round: false,
            liked: false,
            disliked: false,
        };
        let mut list = CardList::new();
        list.set_cards(
            vec![card],
            vec![make_item()],
            vec![Some(key.clone())],
            ROW_COVER_SIZE,
        );
        assert!(list.apply_image(&key, &image));
        assert_eq!(list.model.row_data(0).unwrap().cover.size().width, 4);
        let released = list.release_covers();
        assert_eq!(released, vec![key.clone()]);
        assert_eq!(list.model.row_data(0).unwrap().cover.size().width, 0);
        assert!(list.keys.iter().all(Option::is_none));
        assert!(list.hydrate_covers(&mut cache, &mut requested, &queue));
        assert_eq!(list.model.row_data(0).unwrap().cover.size().width, 4);
        assert_eq!(queue.pending_len(), 0);
        let _ = list.release_covers();
        cache.clear();
        let _ = list.hydrate_covers(&mut cache, &mut requested, &queue);
        assert_eq!(queue.pending_len(), 1);
        // Already requested/in-flight: hydrating again does not enqueue a duplicate.
        let _ = list.hydrate_covers(&mut cache, &mut requested, &queue);
        assert_eq!(queue.pending_len(), 1);
        assert_eq!(queue.pop().key, key);
    }

    #[test]
    fn cover_requests_dedup_and_use_fast_ytimg_thumbnail_url() {
        let queue = Arc::new(ImageQueue::default());
        let mut cache = ImageCache::new();
        let mut requested = HashSet::new();
        let source = "https://i.ytimg.com/vi/dQw4w9WgXcQ/hq720.jpg?sqp=abc&rs=def";
        let (_img, key) = AppState::cover_for(
            &mut cache,
            &mut requested,
            &queue,
            Some(source),
            96,
        );
        assert_eq!(key.as_deref(), Some("96:false:https://i.ytimg.com/vi/dQw4w9WgXcQ/hq720.jpg?sqp=abc&rs=def"));
        assert_eq!(queue.pending_len(), 1);
        let job = queue.pop();
        assert_eq!(job.url, "https://i.ytimg.com/vi/dQw4w9WgXcQ/mqdefault.jpg");
        assert_eq!(job.fallback_url.as_deref(), Some(source));
        assert_eq!(job.priority, 2);

        // Same key requested again while in-flight: no duplicate job is queued.
        let (_img, key2) = AppState::cover_for(
            &mut cache,
            &mut requested,
            &queue,
            Some(source),
            96,
        );
        assert_eq!(key2, key);
        assert_eq!(queue.pending_len(), 0);

        // 320 px detail art and smaller list covers use the compact 320x180 rendition;
        // 360 px now-playing art gets the 720p rendition (still much smaller than signed originals).
        let (_img, _key) = AppState::cover_for_priority(
            &mut cache,
            &mut requested,
            &queue,
            Some("https://i.ytimg.com/vi/abcDEF12345/sddefault.jpg"),
            320,
            0,
        );
        let job = queue.pop();
        assert_eq!(job.url, "https://i.ytimg.com/vi/abcDEF12345/mqdefault.jpg");
        assert_eq!(job.priority, 0);

        let (_img, _key) = AppState::cover_for_priority(
            &mut cache,
            &mut requested,
            &queue,
            Some("https://i.ytimg.com/vi/abcDEF12345/sddefault.jpg"),
            360,
            0,
        );
        let job = queue.pop();
        assert_eq!(job.url, "https://i.ytimg.com/vi/abcDEF12345/hq720.jpg");
    }

    #[test]
    fn image_queue_serves_high_priority_jobs_first() {
        let queue = ImageQueue::default();
        queue.push(test_job("normal-1", 2));
        queue.push(test_job("normal-2", 2));
        queue.push(test_job("cover", 0));
        queue.push(test_job("backdrop", 1));
        let order: Vec<String> = (0..4).map(|_| queue.pop().key).collect();
        assert_eq!(order, vec!["cover", "backdrop", "normal-1", "normal-2"]);
    }

    #[test]
    fn image_retry_classifies_decode_errors_as_permanent_and_network_as_transient() {
        let decode_err = decode_image_job(b"not an image", 96).unwrap_err();
        assert!(!is_retryable_image_error(&decode_err));
        let network_err = anyhow::anyhow!("connection reset by peer");
        assert!(is_retryable_image_error(&network_err));
        assert!(image_retry_backoff(0) < image_retry_backoff(1));
        assert!(image_retry_backoff(4) >= Duration::from_millis(2000));
    }

    #[test]
    fn avatar_requests_only_send_cookies_to_google_media_hosts() {
        assert!(is_trusted_avatar_host(
            "https://lh3.googleusercontent.com/a/x=s96-c"
        ));
        assert!(is_trusted_avatar_host(
            "https://yt3.ggpht.com/avatar=s176-c-k"
        ));
        assert!(is_trusted_avatar_host("https://music.youtube.com/"));
        assert!(!is_trusted_avatar_host(
            "https://evilgoogleusercontent.com.example/x"
        ));
        assert!(!is_trusted_avatar_host("not a url"));

        let queue = Arc::new(ImageQueue::default());
        let mut cache = ImageCache::new();
        let mut requested = HashSet::new();
        let (_image, key) = AppState::cover_for_avatar(
            &mut cache,
            &mut requested,
            &queue,
            Some("//lh3.googleusercontent.com/a/x=s96-c"),
            96,
            Some("SAPISID=secret"),
        );
        let key = key.expect("avatar key");
        assert_eq!(key, "avatar:96:https://lh3.googleusercontent.com/a/x=s96-c");
        let job = queue.pop();
        assert!(job.avatar);
        assert_eq!(job.url, "https://lh3.googleusercontent.com/a/x=w96-h96-l90-rj");
        assert_eq!(
            job.fallback_url.as_deref(),
            Some("https://lh3.googleusercontent.com/a/x=s96-c")
        );
        assert_eq!(job.cookie.as_deref(), Some("SAPISID=secret"));
    }

    #[test]
    fn local_playlist_sort_honors_filter_setting() {
        let lists = vec![
            LocalPlaylistSummary { id: 2, name: "beta".into(), track_count: 1, thumbnail: None },
            LocalPlaylistSummary { id: 1, name: "Alpha".into(), track_count: 2, thumbnail: None },
            LocalPlaylistSummary { id: 3, name: "gamma".into(), track_count: 0, thumbnail: None },
        ];
        let ids = |filter| -> Vec<i64> {
            sort_local_playlists(lists.clone(), filter)
                .into_iter()
                .map(|p| p.id)
                .collect()
        };
        assert_eq!(ids(LocalPlaylistFilter::OlderFirst), vec![1, 2, 3]);
        assert_eq!(ids(LocalPlaylistFilter::NewerFirst), vec![3, 2, 1]);
        assert_eq!(ids(LocalPlaylistFilter::Title), vec![1, 2, 3]);
        assert_eq!(ids(LocalPlaylistFilter::CustomOrder), vec![1, 2, 3]);
    }

    #[test]
        fn language_label_and_code_roundtrip_for_every_supported_locale() {
        use aira_core::settings::SUPPORTED_LANGUAGE_CODES;
        let slint_source = include_str!("../../../crates/ui/ui/app.slint");
        for code in SUPPORTED_LANGUAGE_CODES {
            let label = language_label_from_code(code);
            assert_eq!(
                language_code_from_label(label),
                *code,
                "label {label:?} must map back to {code}"
            );
            assert!(
                slint_source.contains(&format!("\"{label}\"")),
                "label {label:?} for {code} must appear in app.slint language lists"
            );
        }
    }

    #[test]
    fn legacy_language_labels_still_map_to_supported_codes() {
        assert_eq!(language_code_from_label("English"), "en-US");
        assert_eq!(language_code_from_label("Русский"), "ru-RU");
        assert_eq!(language_code_from_label("简体中文 (Simplified Chinese)"), "zh-CN");
        assert_eq!(language_code_from_label("中文 (Simplified Chinese)"), "zh-CN");
        assert_eq!(language_code_from_label("中文"), "zh-CN");
        assert_eq!(language_code_from_label("繁體中文 (Traditional Chinese)"), "zh-Hant-TW");
        assert_eq!(language_code_from_label("中文 (Traditional Chinese)"), "zh-Hant-TW");
        assert_eq!(language_code_from_label("繁體中文"), "zh-Hant-TW");
        assert_eq!(language_code_from_label("اللغة العربية"), "ar-SA");
        assert_eq!(language_code_from_label("العربية"), "ar-SA");
        assert_eq!(language_code_from_label("Azerbaijani"), "az-AZ");
        assert_eq!(language_code_from_label("Azərbaycanca"), "az-AZ");
        assert_eq!(language_code_from_label("български"), "bg-BG");
        assert_eq!(language_code_from_label("Български"), "bg-BG");
        assert_eq!(language_code_from_label("Tieng Viet"), "vi-VN");
        assert_eq!(language_code_from_label("Unknown"), "en-US");
        assert_eq!(language_code_from_label("ru-RU"), "ru-RU");
    }

    #[test]
    fn remote_like_reconciliation_applies_remote_removes_stale_and_preserves_local_changes() {
        let (store, dir) = temp_store("reconcile-likes");
        let started = 1_000i64;
        let remote_track = track("remote");
        let stale_track = track("stale");
        let dislike_track = track("disliked");
        let pending_like = track("pending-like");
        let pending_dislike = track("pending-dislike");
        let inflight_track = track("inflight");
        let conflict_track = track("conflict");

        store
            .set_rating_at(&stale_track, LikeStatus::Like, started - 10)
            .unwrap();
        store
            .set_rating_at(&dislike_track, LikeStatus::Dislike, started - 10)
            .unwrap();
        store
            .set_rating_at(&pending_like, LikeStatus::Like, started - 10)
            .unwrap();
        store
            .enqueue_remote_write_at(
                RemoteTargetKind::Video,
                "pending-like",
                RemoteAction::Like,
                started - 10,
            )
            .unwrap();
        store
            .set_rating_at(&pending_dislike, LikeStatus::Dislike, started - 10)
            .unwrap();
        store
            .enqueue_remote_write_at(
                RemoteTargetKind::Video,
                "pending-dislike",
                RemoteAction::Dislike,
                started - 10,
            )
            .unwrap();
        store
            .set_rating_at(&inflight_track, LikeStatus::Like, started)
            .unwrap();
        store
            .set_rating_at(&conflict_track, LikeStatus::Dislike, started - 10)
            .unwrap();
        store
            .set_rating_at(&remote_track, LikeStatus::Dislike, started - 10)
            .unwrap();

        // Incomplete snapshot must not remove stale local likes.
        let remote = vec![
            remote_track.clone(),
            conflict_track.clone(),
            pending_dislike.clone(),
        ];
        reconcile_remote_likes(&store, &remote, false, started, false);
        assert!(store.is_liked("stale"));
        assert_eq!(store.rating_of("remote"), LikeStatus::Like);
        assert_eq!(store.rating_of("conflict"), LikeStatus::Like);
        assert_eq!(store.rating_of("pending-dislike"), LikeStatus::Dislike);
        assert!(store.is_liked("pending-like"));
        assert!(store.is_liked("inflight"));
        assert!(store.is_disliked("disliked"));

        // Explicitly turning off "Combine local and YouTube likes" allows a complete
        // remote snapshot to remove stale local likes (with pending/fresh rows preserved).
        let remote2 = vec![
            remote_track,
            conflict_track,
            pending_dislike,
            inflight_track,
        ];
        reconcile_remote_likes(&store, &remote2, true, started, true);
        assert!(store.is_liked("stale"));
        reconcile_remote_likes(&store, &remote2, true, started, false);
        assert!(!store.is_liked("stale"));
        assert_eq!(store.rating_of("stale"), LikeStatus::None);
        assert!(store.is_liked("pending-like"));
        assert!(store.is_liked("inflight"));
        assert!(store.is_disliked("disliked"));
        assert!(store.is_liked("remote"));
        assert!(store.has_pending_remote_write(RemoteTargetKind::Video, "pending-like"));

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_likes_sync_mode_preserves_local_likes_until_explicitly_disabled() {
        let (store, dir) = temp_store("reconcile-likes-default");
        let started = 5_000i64;
        let local = track("local-only");
        let remote = track("remote");
        store
            .set_rating_at(&local, LikeStatus::Like, started - 10)
            .unwrap();
        let mut settings = AppSettings::default();
        assert!(settings.content.combine_local_and_youtube_liked);

        // Fresh/legacy-migrated settings preserve local-only likes on a complete snapshot.
        reconcile_remote_likes(
            &store,
            std::slice::from_ref(&remote),
            true,
            started,
            settings.content.combine_local_and_youtube_liked,
        );
        assert!(store.is_liked("local-only"));
        assert!(store.is_liked("remote"));

        // Only an explicit choice to replace local likes with YouTube liked songs removes them.
        settings.content.set_combine_local_and_youtube_liked(false);
        assert!(settings.content.combine_local_and_youtube_liked_configured);
        reconcile_remote_likes(
            &store,
            std::slice::from_ref(&remote),
            true,
            started,
            settings.content.combine_local_and_youtube_liked,
        );
        assert!(!store.is_liked("local-only"));
        assert!(store.is_liked("remote"));

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_history_reconciliation_dedupes_and_preserves_local_plays() {
        let (store, dir) = temp_store("reconcile-history");
        let started = 2_000i64;
        let local_only = track("local");
        store.add_recent_at(&local_only, started - 50).unwrap();
        let inflight = track("inflight");
        store.add_recent_at(&inflight, started).unwrap();
        let remote = vec![
            track("a"),
            track("b"),
            track("a"),
            inflight.clone(),
            track("c"),
        ];
        reconcile_remote_history(&store, &remote, started);
        let recent: Vec<String> = store
            .recent_tracks(10)
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(recent[0], "inflight");
        assert!(recent.contains(&"local".to_string()));
        assert_eq!(recent.iter().filter(|id| *id == "a").count(), 1);
        assert_eq!(store.recent_played_at("inflight"), Some(started));
        let a_ts = store.recent_played_at("a").unwrap();
        let b_ts = store.recent_played_at("b").unwrap();
        let c_ts = store.recent_played_at("c").unwrap();
        assert!(a_ts > b_ts && b_ts > c_ts);

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_artists_reconcile_with_pending_and_fresh_local_changes() {
        let (store, dir) = temp_store("reconcile-artists");
        let started = 3_000i64;
        let stale = FollowedArtist {
            id: "UCstale".into(),
            name: "Stale".into(),
            thumbnail: None,
        };
        store.set_followed_artist_at(&stale, true, started - 10).unwrap();
        let pending = FollowedArtist {
            id: "UCpending".into(),
            name: "Pending".into(),
            thumbnail: None,
        };
        store
            .set_followed_artist_at(&pending, true, started - 10)
            .unwrap();
        store
            .enqueue_remote_write_at(
                RemoteTargetKind::Artist,
                "UCpending",
                RemoteAction::Unsubscribe,
                started - 10,
            )
            .unwrap();
        let fresh = FollowedArtist {
            id: "UCfresh".into(),
            name: "Fresh".into(),
            thumbnail: None,
        };
        store.set_followed_artist_at(&fresh, true, started).unwrap();
        let card = |id: &str, name: &str| Card {
            key: format!("artist:{id}"),
            kind: CardKind::Artist,
            id: id.into(),
            title: name.into(),
            subtitle: "Artist".into(),
            thumbnail: Some("https://example/thumb.jpg".into()),
            round: true,
            track: None,
            playlist_id: None,
        };
        reconcile_remote_artists(
            &store,
            &[card("UCremote", "Remote"), card("UCpending", "Pending Remote")],
            false,
            started,
        );
        assert!(store.is_followed_artist("UCremote"));
        assert!(store.is_followed_artist("UCstale"));
        assert!(store.is_followed_artist("UCpending"));
        assert!(store.is_followed_artist("UCfresh"));

        reconcile_remote_artists(
            &store,
            &[card("UCremote", "Remote"), card("UCpending", "Pending Remote")],
            true,
            started,
        );
        assert!(!store.is_followed_artist("UCstale"));
        assert!(store.is_followed_artist("UCfresh"));
        assert!(store.is_followed_artist("UCpending"));
        assert!(store.is_followed_artist("UCremote"));
        let followed = store.followed_artists(10).unwrap();
        assert_eq!(
            followed
                .iter()
                .find(|artist| artist.id == "UCpending")
                .unwrap()
                .name,
            "Pending"
        );

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_saved_library_reconciliation_replaces_only_complete_snapshots() {
        let (store, dir) = temp_store("reconcile-saved");
        // Future sync start so rows created by set_saved_* (wall-clock now) are older
        // than the sync, while the "fresh" row is explicitly stamped at/after start.
        let started = unix_now() + 100;
        let album = |id: &str| Card {
            key: format!("album:{id}"),
            kind: CardKind::Album,
            id: id.into(),
            title: format!("Album {id}"),
            subtitle: "Artist".into(),
            thumbnail: None,
            round: false,
            track: None,
            playlist_id: None,
        };
        let playlist = |id: &str| Card {
            key: format!("playlist:{id}"),
            kind: CardKind::Playlist,
            id: id.into(),
            title: format!("Playlist {id}"),
            subtitle: "Playlist".into(),
            thumbnail: None,
            round: false,
            track: None,
            playlist_id: None,
        };
        store
            .set_saved_album(&album("stale"), Some("OLAK5uy_stale"), true)
            .unwrap();
        store.set_saved_playlist(&playlist("stale"), true).unwrap();
        store.set_saved_track(&track("stale"), true).unwrap();
        store
            .set_saved_album(&album("pending"), Some("OLAK5uy_pending"), true)
            .unwrap();
        store
            .enqueue_remote_write_at(
                RemoteTargetKind::Playlist,
                "OLAK5uy_pending",
                RemoteAction::Like,
                started - 10,
            )
            .unwrap();
        store
            .upsert_saved_playlist_remote(&playlist("fresh"), 0, started)
            .unwrap();

        reconcile_remote_saved_albums(&store, &[album("remote")], false, started);
        reconcile_remote_saved_playlists(&store, &[playlist("remote")], false, started);
        reconcile_remote_saved_tracks(&store, &[track("remote")], false, started);
        assert!(store.is_saved_album("stale"));
        assert!(store.is_saved_album("remote"));
        assert!(store.is_saved_album("pending"));
        assert!(store.is_saved_playlist("stale"));
        assert!(store.is_saved_playlist("remote"));
        assert!(store.is_saved_playlist("fresh"));
        assert!(store.is_saved_track("stale"));
        assert!(store.is_saved_track("remote"));

        reconcile_remote_saved_albums(&store, &[album("remote")], true, started);
        reconcile_remote_saved_playlists(&store, &[playlist("remote")], true, started);
        reconcile_remote_saved_tracks(&store, &[track("remote")], true, started);
        assert!(!store.is_saved_album("stale"));
        assert!(store.is_saved_album("remote"));
        assert!(store.is_saved_album("pending"));
        // Pending local album removal (queued by audioPlaylistId) is not re-added by sync.
        store
            .remember_album_playlist_id("remote", "OLAK5uy_remote")
            .unwrap();
        store.set_saved_album(&album("remote"), None, false).unwrap();
        store
            .enqueue_remote_write_at(
                RemoteTargetKind::Playlist,
                "OLAK5uy_remote",
                RemoteAction::None,
                started - 5,
            )
            .unwrap();
        reconcile_remote_saved_albums(&store, &[album("remote")], true, started);
        assert!(!store.is_saved_album("remote"));
        assert!(!store.is_saved_playlist("stale"));
        assert!(store.is_saved_playlist("remote"));
        assert!(store.is_saved_playlist("fresh"));
        assert!(!store.is_saved_track("stale"));
        assert!(store.is_saved_track("remote"));

        // A remote album tile carrying its audioPlaylistId stores the mapping so
        // later unsave writes can address the right playlist target.
        let mut with_playlist = album("remote-pid");
        with_playlist.playlist_id = Some("OLAK5uy_remote_pid".into());
        reconcile_remote_saved_albums(&store, &[with_playlist.clone()], false, started);
        assert!(store.is_saved_album("remote-pid"));
        assert_eq!(
            store.saved_album_playlist_id("remote-pid").as_deref(),
            Some("OLAK5uy_remote_pid")
        );
        // A pending playlist write matched through the card's playlist_id also
        // prevents an older remote snapshot from resurrecting the album.
        store
            .enqueue_remote_write_at(
                RemoteTargetKind::Playlist,
                "OLAK5uy_pending_card",
                RemoteAction::Like,
                started - 3,
            )
            .unwrap();
        let mut pending_card = album("pending-card");
        pending_card.playlist_id = Some("OLAK5uy_pending_card".into());
        reconcile_remote_saved_albums(&store, &[pending_card], false, started);
        assert!(!store.is_saved_album("pending-card"));

        // Pending local removal wins over a remote snapshot that still contains the track.
        store.set_saved_track(&track("remote"), false).unwrap();
        store
            .enqueue_remote_write_at(
                RemoteTargetKind::Video,
                "remote",
                RemoteAction::None,
                started - 5,
            )
            .unwrap();
        reconcile_remote_saved_tracks(&store, &[track("remote")], true, started);
        assert!(!store.is_saved_track("remote"));

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn playback_speed_and_pitch_controls_clamp_and_format() {
        assert_eq!(adjusted_playback_speed(1.0, 0.1), 1.1);
        assert_eq!(playback_speed_label(adjusted_playback_speed(1.0, 0.1)), "x1.1");
        assert_eq!(playback_speed_label(adjusted_playback_speed(1.0, -0.1)), "x0.9");
        assert_eq!(playback_speed_label(adjusted_playback_speed(0.2, -0.1)), "x0.2");
        assert_eq!(playback_speed_label(adjusted_playback_speed(2.0, 0.1)), "x2.0");
        assert_eq!(playback_speed_label(adjusted_playback_speed(1.0, 5.0)), "x2.0");
        assert_eq!(playback_speed_label(f32::NAN), "x1.0");
        assert_eq!(playback_speed_label(10.0), "x2.0");

        assert_eq!(adjusted_pitch_semitones(0, 1), 1);
        assert_eq!(adjusted_pitch_semitones(-12, -1), -12);
        assert_eq!(adjusted_pitch_semitones(12, 1), 12);
        assert_eq!(adjusted_pitch_semitones(3, -5), -2);

        // Slider mapping (normalized 0..1 -> 0.2x..2.0x in 0.05 steps).
        assert_eq!(playback_speed_from_unit(-1.0), 0.2);
        assert_eq!(playback_speed_from_unit(0.0), 0.2);
        assert_eq!(playback_speed_from_unit(0.5), 1.1);
        assert_eq!(playback_speed_from_unit(1.0), 2.0);
        assert_eq!(playback_speed_from_unit(9.0), 2.0);
        assert_eq!(playback_speed_from_unit(f32::NAN), 1.1);
        assert_eq!(playback_speed_from_unit(0.25), 0.65);
        assert_eq!(playback_speed_from_unit(0.1), 0.4);
        // Every slider position lands on a 0.05x grid inside the base range.
        for step in 0..=100 {
            let speed = playback_speed_from_unit(step as f32 / 100.0);
            assert!((MIN_PLAYBACK_SPEED..=MAX_PLAYBACK_SPEED).contains(&speed));
            assert!(((speed * 20.0).round() - speed * 20.0).abs() < 1e-4);
        }
    }

    #[test]
    fn language_labels_cover_slint_dialog_and_onboarding_lists() {
        assert_eq!(language_label_from_code("zh-Hant-TW"), "繁體中文");
        assert_eq!(language_label_from_code("zh-TW"), "繁體中文");
        assert_eq!(language_label_from_code("zh-CN"), "中文");
        assert_eq!(language_label_from_code("ar-SA"), "العربية");
        assert_eq!(language_label_from_code("az-AZ"), "Azərbaycanca");
        assert_eq!(language_label_from_code("bg-BG"), "Български");
        assert_eq!(language_label_from_code("he-IL"), "עברית");
        assert_eq!(language_label_from_code("unknown"), "English");
    }

    #[test]
    fn browser_navigation_history_back_forward_steps_are_symmetric() {
        let mut back = vec!["home".to_string(), "library".to_string()];
        let mut fwd: Vec<String> = Vec::new();
        let target = history_back_step(&mut back, &mut fwd, "detail", "home");
        assert_eq!(target.as_deref(), Some("library"));
        assert_eq!(fwd, vec!["detail".to_string()]);
        let target = history_back_step(&mut back, &mut fwd, "library", "home");
        assert_eq!(target.as_deref(), Some("home"));
        assert_eq!(fwd, vec!["detail".to_string(), "library".to_string()]);
        // Forward undoes Back in reverse order and restores the back stack.
        let target = history_forward_step(&mut back, &mut fwd, "home");
        assert_eq!(target.as_deref(), Some("library"));
        assert_eq!(back, vec!["home".to_string()]);
        let target = history_forward_step(&mut back, &mut fwd, "library");
        assert_eq!(target.as_deref(), Some("detail"));
        assert_eq!(back, vec!["home".to_string(), "library".to_string()]);
        assert!(history_forward_step(&mut back, &mut fwd, "detail").is_none());
        // Empty back stack falls back to back_page once, then stops.
        let mut back = Vec::new();
        let mut fwd = Vec::new();
        assert_eq!(
            history_back_step(&mut back, &mut fwd, "detail", "home").as_deref(),
            Some("home")
        );
        assert!(history_back_step(&mut back, &mut fwd, "home", "home").is_none());
        assert_eq!(fwd, vec!["detail".to_string()]);
    }

    #[test]
    fn browser_history_shortcuts_and_mouse_nav_are_wired() {
        let src = include_str!("../../../crates/ui/ui/app.slint");
        assert!(src.contains("callback nav-forward();"));
        assert!(src.contains("root.nav-forward();"));
        assert!(src.contains("root.nav-back();"));
        assert!(src.contains("event.modifiers.alt && !event.modifiers.control && !event.modifiers.meta"));
        assert!(src.contains("event.text == Key.LeftArrow"));
        assert!(src.contains("event.text == Key.RightArrow"));
        // Settings no longer duplicates playback speed / pitch / equalizer sub-page; the quick
        // Sound & remix popover still owns all controls.
        assert!(!src.contains("root.settings-page == \"equalizer\""));
        assert!(!src.contains("title: @tr(\"Playback speed\")"));
        assert!(!src.contains("title: @tr(\"Pitch shift\")"));
        assert!(src.contains("component RemixChip inherits Rectangle"));
        assert!(src.contains("component EqFader inherits Rectangle"));
        let main = include_str!("main.rs");
        assert!(main.contains("on_nav_forward"));
        assert!(main.contains("install_mouse_navigation_hook"));
    }

    #[test]
    fn island_window_geometry_matches_kotlin_sizes_top_center_and_shrink_delay() {
        assert_eq!(island_logical_size(false), (264.0, 60.0));
        assert_eq!(island_logical_size(true), (424.0, 202.0));
        // Kotlin MiniPlayerWindow: IslandAnimationMs (320) + 80 ms grace before shrinking.
        assert_eq!(ISLAND_SHRINK_DELAY_MS, 400);

        let p = island_placement(false, 1.0, 1920);
        assert_eq!((p.x, p.y, p.width, p.height), (828, 0, 264, 60));
        let p = island_placement(true, 1.0, 1920);
        assert_eq!((p.x, p.y, p.width, p.height), (748, 0, 424, 202));

        let p = island_placement(false, 1.5, 2560);
        assert_eq!((p.x, p.y, p.width, p.height), (1082, 0, 396, 90));
        let p = island_placement(true, 2.0, 1280);
        assert_eq!((p.x, p.y, p.width, p.height), (216, 0, 848, 404));

        // Narrow monitor: keep the window intact and pin it at the left edge.
        let p = island_placement(true, 1.0, 300);
        assert_eq!((p.x, p.y, p.width, p.height), (0, 0, 424, 202));
        // Invalid scale factors fall back to 1.0 instead of collapsing the window.
        let p = island_placement(false, 0.0, 1920);
        assert_eq!((p.x, p.y, p.width, p.height), (828, 0, 264, 60));
        // Pinned flush with the top screen edge (y == 0) at every scale.
        for expanded in [false, true] {
            for scale in [1.0f32, 1.25, 1.5, 2.0] {
                let p = island_placement(expanded, scale, 3840);
                assert_eq!(p.y, 0);
                let (lw, lh) = island_logical_size(expanded);
                assert_eq!(p.width, (lw * scale).round() as i32);
                assert_eq!(p.height, (lh * scale).round() as i32);
            }
        }
    }

    #[test]
    fn island_plays_and_spins_only_for_real_track_playback() {
        assert!(island_playing(true, true));
        assert!(!island_playing(true, false));
        assert!(!island_playing(false, true));
        assert!(!island_playing(false, false));
    }

    #[test]
    fn island_wave_timer_and_capture_gate_follows_visible_playing_reactive_state() {
        for style in VisualizerStyle::ALL {
            // Visible (host open flag and/or the island window's own shown property), real
            // track playing -> capture + 30 fps timer run. Compact and expanded/pinned layouts
            // share this gate, so both animate.
            assert!(island_wave_should_run(true, true, true, true, style));
            assert!(
                island_wave_should_run(true, false, true, true, style),
                "open host flag alone keeps the visualizer alive"
            );
            assert!(
                island_wave_should_run(false, true, true, true, style),
                "shown window property alone keeps the visualizer alive"
            );
            // Hidden island: no capture/timer.
            assert!(!island_wave_should_run(false, false, true, true, style));
            // Paused/stopped, no track, or not actually playing: stop.
            assert!(!island_wave_should_run(true, true, false, true, style));
            assert!(!island_wave_should_run(true, true, true, false, style));
            assert!(!island_wave_should_run(true, true, false, false, style));
        }
        // The host starts capture with the persisted sensitivity and refreshes a dead worker.
        let main = include_str!("main.rs");
        assert!(main.contains("capture.is_alive()"));
        assert!(main.contains("capture.set_sensitivity(sensitivity)"));
        assert!(main.contains("start_with_sensitivity("));
        assert!(main.contains("island.get_shown()"));
        // Slint keeps both compact + expanded viewboxes updating from the same props with no
        // extra visibility gate on expanded/pinned island state.
        let src = include_str!("../../../crates/ui/ui/app.slint");
        assert_eq!(
            src.matches("commands: root.silhouette-path-compact;").count(),
            1
        );
        assert_eq!(
            src.matches("commands: root.silhouette-path-expanded;").count(),
            1
        );
        assert_eq!(src.matches("commands: root.edge-path-compact;").count(), 2);
        assert_eq!(src.matches("commands: root.edge-path-expanded;").count(), 2);
    }

    #[test]
    fn island_visualizer_sensitivity_controls_are_wired() {
        let src = include_str!("../../../crates/ui/ui/app.slint");
        let main = include_str!("main.rs");
        // Master + five independent band sliders all shown at once in Theme -> Player & Island,
        // default 1.0x range 0.2x..3.0x, each with a numeric field; the old dropdown is gone.
        assert!(src.contains("in-out property <float> island-visualizer-sensitivity: 1.0;"));
        assert!(!src.contains("in-out property <string> island-sensitivity-band"));
        assert!(!src.contains("island-sensitivity-selected"));
        for prop in [
            "in-out property <float> island-sensitivity-bass: 1.0;",
            "in-out property <float> island-sensitivity-low-mid: 1.0;",
            "in-out property <float> island-sensitivity-mid: 1.0;",
            "in-out property <float> island-sensitivity-high-mid: 1.0;",
            "in-out property <float> island-sensitivity-treble: 1.0;",
        ] {
            assert!(src.contains(prop), "missing sensitivity property: {prop}");
        }
        assert!(src.contains("callback island-sensitivity-changed(string, float);"));
        assert!(src.contains("text: @tr(\"Island visualizer sensitivity\");"));
        assert!(src.contains("label: @tr(\"Overall sensitivity\");"));
        assert!(!src.contains("title: @tr(\"Frequency band\");"));
        for band in ["master", "bass", "low_mid", "mid", "high_mid", "treble"] {
            assert!(
                src.contains(&format!("root.island-sensitivity-changed(\"{band}\", v);")),
                "missing sensitivity callback for {band}"
            );
        }
        assert!(src.contains("root.setting-changed(\"island-visualizer-sensitivity-reset\", \"yes\");"));
        assert!(src.contains("min-value: 0.2; max-value: 3.0; decimals: 2; suffix: \"x\";"));
        // Host callback persists to settings and live-updates capture/geometry.
        assert!(main.contains("ui.on_island_sensitivity_changed(move |band, value| {"));
        assert!(!main.contains("\"island-sensitivity-band\" =>"));
        assert!(main.contains("\"island-visualizer-sensitivity-reset\" =>"));
        assert!(main.contains("sync_island_sensitivity_to_ui(ui, &settings.desktop.mini_player);"));
        assert!(main.contains("start_with_sensitivity("));
        let viz = include_str!("../../../crates/ui/src/visualizer.rs");
        assert!(viz.contains("pub fn set_sensitivity(&mut self, sensitivity: VisualizerSensitivity)"));
        assert!(main.contains("flush_island_sensitivity_save"));
        // RU catalog carries translations for every control label.
        let po = include_str!("../../../crates/ui/ui/translations/ru/LC_MESSAGES/aira-ui.po");
        for key in [
            "Island visualizer sensitivity",
            "Overall sensitivity",
            "Bass 20–120 Hz",
            "Low-mid 120–400 Hz",
            "Mid 400–1200 Hz",
            "High-mid 1.2–4 kHz",
            "Treble 4–16 kHz",
            "Reset sensitivity",
        ] {
            assert!(po.contains(&format!("msgid \"{key}\"")), "missing RU msgid {key}");
        }
    }

    #[test]
    fn island_visualizer_is_real_audio_and_style_selectable() {
        let src = include_str!("../../../crates/ui/ui/app.slint");
        let main = include_str!("main.rs");
        // Persisted style selector in Settings -> Theme -> Mini player: the six bottom-edge
        // methods, default Liquid (first menu entry; reference-like spectral equalizer edge).
        assert!(src.contains("in-out property <string> island-visualizer-style: \"liquid\";"));
        assert!(src.contains("title: @tr(\"Island visualizer\");"));
        assert!(src.contains("root.dlg-section = \"island-visualizer-style\";"));
        assert!(src.contains(
            "root.dlg-options = [{ label: @tr(\"Liquid\"), value: \"liquid\" }, { label: @tr(\"Stereo\"), value: \"channels\" }, { label: @tr(\"Mountain\"), value: \"mountain\" }, { label: @tr(\"Mirror\"), value: \"mirror\" }, { label: @tr(\"Wave\"), value: \"wave\" }, { label: @tr(\"Breathe\"), value: \"breathe\" }];"
        ));
        assert!(src.contains(
            "Liquid: the bottom edge ripples like an equalizer, low frequencies left, high right"
        ));
        let po = include_str!("../../../crates/ui/ui/translations/ru/LC_MESSAGES/aira-ui.po");
        assert!(po.contains("msgid \"Liquid\""));
        assert!(po.contains(
            "msgid \"Liquid: the bottom edge ripples like an equalizer, low frequencies left, high right\""
        ));
        // Removed methods: no separate bars overlay, no pulse halo around the vinyl, no Off.
        for removed in [
            "bars-path-compact",
            "bars-path-expanded",
            "pulse-level",
            "pulse-bass",
            "Spectrum bars",
            "Pulse halo",
            "dlg-options = [{ label: @tr(\"Off\")",
        ] {
            assert!(!src.contains(removed), "removed visualizer UI still present: {removed}");
        }
        // Only the silhouette + accent edge props feed the island window.
        assert!(src.contains("in property <string> silhouette-path-compact: \"\";"));
        assert!(src.contains("in property <string> silhouette-path-expanded: \"\";"));
        assert!(src.contains("commands: root.silhouette-path-compact;"));
        assert!(src.contains("commands: root.silhouette-path-expanded;"));
        assert!(src.contains("in property <string> edge-path-compact: \"\";"));
        assert!(src.contains("in property <string> edge-path-expanded: \"\";"));
        assert!(src.contains("commands: root.edge-path-compact;"));
        assert!(src.contains("commands: root.edge-path-expanded;"));
        // Host wiring: real WASAPI process-loopback capture + style dispatch, no synthetic phase.
        assert!(main.contains("audio_visualizer::AudioCapture::start_with_sensitivity("));
        assert!(main.contains("visualizer::island_visual_props("));
        assert!(main.contains("\"island-visualizer-style\" =>"));
        assert!(main.contains("self.island_visualizer.blend(&raw, dt)"));
        assert!(main.contains("let should_run = island_wave_should_run("));
        let legacy_bars_setter = format!("set_{}_path", "bars");
        let legacy_pulse_setter = format!("set_{}_", "pulse");
        assert!(!main.contains(&legacy_bars_setter));
        assert!(!main.contains(&legacy_pulse_setter));
        let synthetic_phase = format!("island_wave_{}", "phase");
        assert!(!main.contains(&synthetic_phase), "synthetic island phase must be gone");
        let legacy_silhouette = format!("island_silhouette_{}", "path(");
        assert!(!main.contains(&legacy_silhouette), "synthetic silhouette call must be gone");
    }

    #[test]
    fn panel_opacity_and_pane_collapse_controls_are_wired() {
        let src = include_str!("../../../crates/ui/ui/app.slint");
        // Granular panel opacity: persisted root properties, live slider callback and semantic
        // Theme colour alpha on the three panel backgrounds only.
        assert!(src.contains("in-out property <float> navigation-rail-opacity: 1.0;"));
        assert!(src.contains("in-out property <float> mini-player-bar-opacity: 1.0;"));
        assert!(src.contains("in-out property <float> now-playing-pane-opacity: 1.0;"));
        assert!(src.contains("callback panel-opacity-changed(string, float);"));
        assert!(src.contains(
            "background: Theme.surface.with-alpha(clamp(root.navigation-rail-opacity, 0.0, 1.0));"
        ));
        assert!(src.contains(
            "background: root.bar-bg.with-alpha(clamp(root.bar-opacity, 0.0, 1.0));"
        ));
        assert!(src.contains(
            "background: Theme.player-panel.with-alpha(clamp(root.pane-opacity, 0.0, 1.0));"
        ));
        // Element opacity sliders moved into the Theme Studio editor's Opacity group.
        assert!(src.contains("component StudioSliderRow inherits Rectangle"));
        assert!(src.contains("label: @tr(\"Left panel opacity\");"));
        assert!(src.contains("label: @tr(\"Bottom player bar opacity\");"));
        assert!(src.contains("label: @tr(\"Player panel and navigation opacity\");"));
        assert!(src.contains("label: @tr(\"Chips opacity\");"));
        assert!(src.contains("label: @tr(\"Cards opacity\");"));
        assert!(src.contains("label: @tr(\"Dialogs opacity\");"));
        assert!(src.contains("label: @tr(\"Panels opacity\");"));
        assert!(src.contains("in-out property <float> chips-opacity: 1.0;"));
        assert!(src.contains("in-out property <float> cards-opacity: 1.0;"));
        assert!(src.contains("in-out property <float> dialogs-opacity: 1.0;"));
        assert!(src.contains("in-out property <float> panels-opacity: 1.0;"));
        assert!(src.contains("Theme.chips-opacity = root.chips-opacity;"));
        assert!(src.contains("Theme.cards-opacity = root.cards-opacity;"));
        assert!(src.contains("Theme.dialogs-opacity = root.dialogs-opacity;"));
        assert!(src.contains("Theme.panels-opacity = root.panels-opacity;"));
        // Settings stays a simple entry: the Theme row opens the dedicated Theme Studio page.
        assert!(src.contains("root.settings-page = \"theme\";"));
        // Persistent arrow-only collapse/expand control at the right edge with accessible names.
        assert!(src.contains("component PaneCollapsePill inherits Rectangle"));
        assert!(src.contains("glyph: root.side-collapsed ? \"chevron-left\" : \"chevron-right\";"));
        assert!(src.contains("accessible-name: root.side-collapsed ? @tr(\"Expand side panel\") : @tr(\"Collapse side panel\");"));
        assert!(src.contains("show-collapse-control: root.panel-active && !root.pane-collapsed;"));
        let main = include_str!("main.rs");
        assert!(main.contains("ui.on_panel_opacity_changed(move |panel, value| {"));
        assert!(main.contains("apply_panel_opacity_slider(panel, value)"));
        assert!(main.contains("ui.set_navigation_rail_opacity(appearance.navigation_rail_opacity);"));
        assert!(main.contains("ui.set_mini_player_bar_opacity(appearance.mini_player_bar_opacity);"));
        assert!(main.contains("ui.set_now_playing_pane_opacity(appearance.now_playing_pane_opacity);"));
        assert!(main.contains("flush_panel_opacity_save"));
    }

    #[test]
    fn hidden_now_playing_panels_do_not_build_duplicate_queue_rows() {
        let src = include_str!("../../../crates/ui/ui/app.slint");
        // Only the visible compact/maximized panel may build the SidePane tab body.
        assert!(src.contains("in property <bool> panel-active: true;"));
        assert!(src.contains("panel-active: root.compact-panel;"));
        assert!(src.contains("panel-active: root.now-visible && root.now-maximized;"));
        assert!(src.contains("active: root.panel-active;"));
        assert!(src.contains("active: root.panel-active && !root.pane-collapsed;"));
        assert!(src.contains("if root.active && root.tab == \"queue\" : VerticalLayout {"));
        assert!(src.contains("if root.active && root.tab == \"lyrics\" : VerticalLayout {"));
        assert!(src.contains("if root.active && root.tab == \"description\" : ScrollView {"));
        // Drag ghost is one conditional row, not a second full copy of the queue model.
        assert!(!src.contains("for item2[jdx] in root.queue-items"));
        assert!(src.contains("if root.queue-drag-index >= 0 && root.queue-drag-index < root.queue-items.length : QueueDragGhost {"));
        assert!(src.contains("item: root.queue-items[root.queue-drag-index];"));
    }

    #[test]
    fn island_slint_uses_spinning_vinyl_instead_of_bars_or_waveform() {
        let src = include_str!("../../../crates/ui/ui/app.slint");
        let vinyl_start = src
            .find("component VinylDisc inherits Rectangle")
            .expect("VinylDisc component");
        let island_start = src
            .find("export component IslandWindow inherits Window")
            .expect("IslandWindow component");
        let island_end = src[island_start..]
            .find("// Custom tray popup")
            .map(|i| island_start + i)
            .unwrap_or(src.len());
        let vinyl = &src[vinyl_start..island_start];
        let island = &src[island_start..island_end];

        // Vinyl component: disc-sized circle, spinning timer gated by playing, album cover label.
        assert!(vinyl.contains("Timer {"));
        assert!(vinyl.contains("interval: 16ms;"));
        assert!(vinyl.contains("running: root.playing;"));
        assert!(vinyl.contains("Math.mod(root.spin + 3.2, 360.0)"));
        assert!(vinyl.contains("transform-rotation: root.spin * 1deg;"));
        assert!(vinyl.contains("source: root.cover;"));
        assert!(vinyl.contains("image-fit: ImageFit.cover;"));
        assert!(vinyl.contains("name: \"note\";"));

        // Only the compact island spins. The expanded player shows square artwork.
        assert_eq!(island.matches("VinylDisc {").count(), 1);
        assert!(island.contains("disc-size: 24px;"));
        assert!(!island.contains("disc-size: 64px;"));
        assert!(island.contains("Image { source: root.cover;"));
        assert!(island.contains("volume-wheel: true;"));
        assert!(island.contains("playing: root.is-playing && root.has-track && !root.loading && root.shown;"));
        // The lower silhouette edge itself is the filled waveform; there is no separate
        // stroked wave/bar component anymore (user-approved downward-bending contour).
        assert!(!src.contains("component IslandWave inherits Rectangle"));
        assert!(island.contains("in property <string> silhouette-path-compact: \"\";"));
        assert!(island.contains("in property <string> silhouette-path-expanded: \"\";"));
        assert!(island.contains("commands: root.silhouette-path-compact;"));
        assert!(island.contains("commands: root.silhouette-path-expanded;"));
        assert!(island.contains("fill: root.bg-color;"));
        assert!(island.contains("viewbox-width: 264.0; viewbox-height: 60.0;"));
        assert!(island.contains("viewbox-width: 424.0; viewbox-height: 202.0;"));
        assert!(!island.contains("IslandWave {"));
        // Explicit metadata/header layout: title and artist use the full width next to the
        // 64 px cover (the old header action column was moved to the transport row).
        assert!(!island.contains("VerticalLayout"));
        assert!(island.contains("x: 76px; y: 11px;"));
        assert!(island.contains("width: parent.width - 76px; height: 22px;"));
        assert!(island.contains("x: 76px; y: 35px;"));
        assert!(island.contains("width: parent.width - 76px; height: 18px;"));
        assert!(!island.contains("x: 318px; y: 0;"));
        assert!(island.contains("x: 50px; y: 0;"));
        assert!(island.contains("width: 160px; height: 36px;"));
        assert!(island.contains("x: 219px; y: 6px;"));
        // User batch: close X removed, Click/Hover moved to Settings, volume moved to the left
        // slot and ratings flank the progress bar.
        assert!(!island.contains("close-island"));
        assert!(!island.contains("mode-changed"));
        assert!(!island.contains("mode-label"));
        assert!(!island.contains("name: \"close\""));
        assert!(island.contains("changed hover-mode =>"));
        assert!(island.contains("// Volume control (moved into the former mode-pill slot)."));
        assert!(island.contains("width: parent.width - 46px; height: 28px;"));
        assert!(island.contains("x: 23px; y: 13px;"));
        assert!(island.contains("width: 82px; height: 20px;"));
        // Localized empty state retained (Kotlin island_nothing_playing).
        assert!(island.contains("out property <string> empty-label:"));
        assert!(island.contains("text: root.empty-label;"));
        assert!(island.contains("property <bool> shown: false;"));
        assert!(!island.contains("root.phase"));
        assert!(!island.contains("width: 18px; height: 16px"));
        assert!(!island.contains("Live waveform"));
        assert!(!island.contains("Math.mod(root.phase"));
        // Expanded artwork, progress and transport rows.
        assert!(island.contains("x: 23px; y: 6px;"));
        assert!(island.contains("width: parent.width - 46px; height: 64px;"));
        assert!(island.contains("width: 64px; height: 64px;"));
        assert!(island.contains("x: 23px; y: 72px;"));
        assert!(island.contains("x: 0; y: 104px; width: 100%; height: 46px;"));
        // App Settings owns the hover/click preference and persists/localizes it.
        let app_src = include_str!("../../../crates/ui/ui/app.slint");
        assert!(app_src.contains("in-out property <bool> island-expand-on-hover: true;"));
        assert!(app_src.contains("root.setting-changed(\"island-expand-on-hover\""));
        assert!(app_src.contains("title: @tr(\"Expand Dynamic Island on hover\");"));

        // 320 ms FastOutSlowIn morph, flush top edge, 24 dp bottom corners, fades.
        assert!(island.contains("duration: 320ms;"));
        assert!(island.contains("easing: cubic-bezier(0.4, 0.0, 0.2, 1.0);"));
        assert!(island.contains("height: root.window-expanded ? 202px : 60px;"));
        assert!(island.contains("property <length> island-height: 60px + 142px * root.morph;"));
        assert!(island.contains("clip: true;"));
        assert!(island.contains("opacity: root.compact-alpha;"));
        assert!(island.contains("property <bool> window-expanded: false;"));
        assert!(island.contains("1.0 - root.morph * 2.2"));
        assert!(island.contains("(root.morph - 0.45) / 0.55"));
        // Hover/click state machine timings from MiniPlayerWindow.kt.
        assert!(island.contains("interval: 90ms;"));
        assert!(island.contains("interval: 380ms;"));
        assert!(island.contains("interval: 1600ms;"));
        // Hover marquee for title/artist.
        assert_eq!(island.matches("MarqueeText {").count(), 2);
        assert!(island.contains("text: root.track-title;"));
        assert!(island.contains("text: root.track-subtitle;"));
    }

    #[test]
    fn theme_preset_apply_by_id_ignores_legacy_override_and_applies_custom_preset() {
        let mut settings = AppSettings::default();
        settings.appearance.theme_builtin_overrides.push(ThemeOverride {
            base: "nord".into(),
            primary_color: "#FFAA00".into(),
            ..ThemeOverride::default()
        });
        // Built-in presets ignore legacy overrides and always load pristine values.
        assert!(apply_theme_preset_by_id(&mut settings, "builtin:nord"));
        assert_eq!(settings.appearance.theme_active_preset, "builtin:nord");
        assert_eq!(
            settings.appearance.primary_color,
            builtin_preset_input("nord").unwrap().primary
        );
        assert_ne!(settings.appearance.primary_color, "#FFAA00");
        // A built-in without override resets overrides/opacities to the preset defaults.
        settings
            .appearance
            .theme_overrides
            .insert("surface_container_high".into(), "#112233".into());
        settings.appearance.chips_opacity = 0.2;
        assert!(apply_theme_preset_by_id(&mut settings, "builtin:paper"));
        assert_eq!(settings.appearance.theme_active_preset, "builtin:paper");
        assert_eq!(
            settings.appearance.theme_mode,
            aira_core::settings::ThemeMode::Light
        );
        assert!(settings.appearance.theme_overrides.is_empty());
        assert!((settings.appearance.chips_opacity - 1.0).abs() < 1e-6);
        // Custom preset applies palette/overrides/opacities and stays referenced by id.
        let mut preset = CustomThemePreset {
            id: "c1".into(),
            name: "Mine".into(),
            primary_color: "#00AAFF".into(),
            ..CustomThemePreset::default()
        };
        preset.opacities.chips_opacity = 0.5;
        preset.sanitize();
        settings.appearance.theme_presets.push(preset);
        assert!(apply_theme_preset_by_id(&mut settings, "custom:c1"));
        assert_eq!(settings.appearance.theme_active_preset, "custom:c1");
        assert_eq!(settings.appearance.primary_color, "#00AAFF");
        assert!((settings.appearance.chips_opacity - 0.5).abs() < 1e-6);
        // Editing the referenced preset shows up on next apply (binding stores the id only).
        settings.appearance.theme_presets[0].primary_color = "#00FF11".into();
        assert!(apply_theme_preset_by_id(&mut settings, "custom:c1"));
        assert_eq!(settings.appearance.primary_color, "#00FF11");
        // Deleted/unknown preset ids are ignored gracefully.
        assert!(!apply_theme_preset_by_id(&mut settings, "custom:deleted"));
        assert!(!apply_theme_preset_by_id(&mut settings, "builtin:nope"));
        assert!(!apply_theme_preset_by_id(&mut settings, "bogus"));
    }

    #[test]
    fn play_next_shuffle_insert_places_inserted_track_next_and_keeps_permutation() {
        // Current source index 2, shuffle order has it at position 0.
        let mut order = vec![2, 0, 3, 1];
        let cursor = insert_play_next_shuffle_index(&mut order, 4, 2, 3);
        assert_eq!(cursor, 0);
        assert_eq!(order.len(), 5);
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3, 4]);
        // Inserted source index 3 is immediately after current in playback order.
        assert_eq!(order[0], 2);
        assert_eq!(order[1], 3);
        // Remaining old order is preserved (old 3 shifted to 4).
        assert_eq!(order[2], 0);
        assert_eq!(order[3], 4);
        assert_eq!(order[4], 1);

        // Current in the middle of shuffle order: insert directly after it.
        let mut order = vec![4, 1, 0, 2, 3];
        let cursor = insert_play_next_shuffle_index(&mut order, 5, 0, 1);
        assert_eq!(cursor, 2);
        assert_eq!(order[2], 0);
        assert_eq!(order[3], 1);
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3, 4, 5]);

        // Stale/invalid shuffle order is rebuilt deterministically around current.
        let mut order = vec![3, 1];
        let cursor = insert_play_next_shuffle_index(&mut order, 4, 2, 3);
        assert_eq!(cursor, 0);
        assert_eq!(order[0], 2);
        assert_eq!(order[1], 3);
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3, 4]);

        // Empty queue case.
        let mut empty = Vec::new();
        let cursor = insert_play_next_shuffle_index(&mut empty, 0, 0, 0);
        assert_eq!(cursor, 0);
        assert_eq!(empty, vec![0]);
    }

    #[test]
    fn append_shuffle_index_extends_only_valid_permutations() {
        let mut order = vec![2, 0, 1];
        assert!(append_shuffle_index(&mut order, 3, 3));
        assert_eq!(order, vec![2, 0, 1, 3]);
        assert!(!append_shuffle_index(&mut order, 2, 4));
        assert_eq!(order, vec![2, 0, 1, 3]);
    }

    #[test]
    fn queue_continuation_prefetches_near_end_of_playlist() {
        assert!(should_preload_queue_continuation(100, 97));
        assert!(should_preload_queue_continuation(100, 98));
        assert!(should_preload_queue_continuation(100, 99));
        assert!(!should_preload_queue_continuation(100, 96));
        assert!(should_preload_queue_continuation(2, 0));
        assert!(should_preload_queue_continuation(1, 0));
        assert!(!should_preload_queue_continuation(0, 0));
    }

    #[test]
    fn upcoming_preload_indices_follow_playback_order_and_repeat_mode() {
        assert_eq!(
            upcoming_queue_indices(5, 0, None, false, 3),
            vec![1, 2, 3]
        );
        assert_eq!(upcoming_queue_indices(5, 3, None, false, 4), vec![4]);
        assert!(upcoming_queue_indices(5, 4, None, false, 3).is_empty());
        assert_eq!(
            upcoming_queue_indices(5, 4, None, true, 3),
            vec![0, 1, 2]
        );
        assert_eq!(
            upcoming_queue_indices(3, 2, None, true, 5),
            vec![0, 1]
        );
        let shuffle = [2, 0, 4, 1, 3];
        assert_eq!(
            upcoming_queue_indices(5, 2, Some(&shuffle), false, 2),
            vec![0, 4]
        );
        assert!(upcoming_queue_indices(5, 3, Some(&shuffle), false, 2).is_empty());
        assert_eq!(
            upcoming_queue_indices(5, 3, Some(&shuffle), true, 2),
            vec![2, 0]
        );
        // Invalid shuffle order falls back to sequential source order.
        assert_eq!(
            upcoming_queue_indices(4, 0, Some(&[0, 1]), false, 2),
            vec![1, 2]
        );
    }

    #[test]
    fn sleep_timer_restore_uses_remaining_deadline_seconds() {
        assert_eq!(sleep_timer_remaining_secs(1_060, 1_000), Some(60));
        assert_eq!(sleep_timer_remaining_secs(1_000, 1_000), None);
        assert_eq!(sleep_timer_remaining_secs(900, 1_000), None);
        assert_eq!(sleep_timer_remaining_secs(0, 10), None);
    }

    #[test]
    fn listening_time_formats_hours_minutes_and_seconds_in_ru_and_en() {
        assert_eq!(format_listening_time(0, true), "0 с");
        assert_eq!(format_listening_time(42, true), "42 с");
        assert_eq!(format_listening_time(185, true), "3 мин 5 с");
        assert_eq!(format_listening_time(7_380, true), "2 ч 3 мин");
        assert_eq!(format_listening_time(3_600, true), "1 ч");
        assert_eq!(format_listening_time(0, false), "0 s");
        assert_eq!(format_listening_time(185, false), "3 min 5 s");
        assert_eq!(format_listening_time(7_380, false), "2 h 3 min");
        assert_eq!(format_listening_time(3_600, false), "1 h");
        assert_eq!(format_listening_time(-5, false), "0 s");
    }

    #[test]
    fn theme_studio_draft_helpers_save_apply_restore_and_export() {
        let mut settings = AppSettings::default();
        // Core key colour edit updates colours; advanced tokens go to the override map.
        assert!(apply_draft_token_color(&mut settings, "primary", "#4c8dff"));
        assert_eq!(settings.appearance.primary_color, "#4C8DFF");
        assert!(settings.appearance.theme_overrides.is_empty());
        assert!(apply_draft_token_color(
            &mut settings,
            "surface_container_high",
            "#112233"
        ));
        assert_eq!(
            settings
                .appearance
                .theme_overrides
                .get("surface_container_high")
                .map(String::as_str),
            Some("#112233")
        );
        assert!(!apply_draft_token_color(
            &mut settings,
            "surface_container_high",
            "garbage"
        ));
        assert!(!apply_draft_token_color(&mut settings, "not_a_token", "#112233"));
        let theme = theme_from_settings(&settings);
        assert_eq!(theme.colors.primary.hex(), "#4C8DFF");
        assert_eq!(theme.colors.surface_container_high.hex(), "#112233");
        settings.appearance.apply_panel_opacity_slider("chips", 0.5);

        // "Save as Preset": draft snapshot carries colours, overrides and per-element opacity.
        let preset = custom_preset_from_draft(&settings, "p1".into(), "  My Theme  ".into());
        assert_eq!(preset.name, "My Theme");
        assert_eq!(preset.primary_color, "#4C8DFF");
        assert_eq!(
            preset.overrides.get("surface_container_high").map(String::as_str),
            Some("#112233")
        );
        assert!((preset.opacities.chips_opacity - 0.5).abs() < 1e-6);
        // Export -> import round-trip through the versioned JSON format.
        let json = export_theme_preset_json(&preset).unwrap();
        let imported = import_theme_preset_json(&json).unwrap();
        assert_eq!(imported.name, "My Theme");
        assert_eq!(imported.primary_color, "#4C8DFF");
        assert!((imported.opacities.chips_opacity - 0.5).abs() < 1e-6);
        assert!(import_theme_preset_json(&json.replace("\"version\": 1", "\"version\": 2")).is_err());

        // Apply builtin -> apply custom round-trip restores colours, overrides and opacities.
        settings.appearance.theme_presets.push(preset.clone());
        settings.appearance.theme_active_preset = "custom:p1".into();
        load_builtin_preset_into_draft(&mut settings, "nord");
        assert_eq!(settings.appearance.theme_active_preset, "builtin:nord");
        assert_eq!(settings.appearance.primary_color, "#88C0D0");
        assert!(settings.appearance.theme_overrides.is_empty());
        assert!((settings.appearance.chips_opacity - 1.0).abs() < 1e-6);
        assert!(load_custom_preset_into_draft(&mut settings, "p1"));
        assert_eq!(settings.appearance.theme_active_preset, "custom:p1");
        assert_eq!(settings.appearance.primary_color, "#4C8DFF");
        assert!((settings.appearance.chips_opacity - 0.5).abs() < 1e-6);

        // Per-token Restore returns to the last saved value of the active custom preset (not
        // the built-in Graphite default).
        apply_draft_token_color(&mut settings, "surface_container_high", "#000000");
        apply_draft_token_color(&mut settings, "primary", "#000000");
        assert!(restore_draft_token(&mut settings, "surface_container_high"));
        assert_eq!(
            settings
                .appearance
                .theme_overrides
                .get("surface_container_high")
                .map(String::as_str),
            Some("#112233")
        );
        assert!(restore_draft_token(&mut settings, "primary"));
        assert_eq!(settings.appearance.primary_color, "#4C8DFF");

        // Built-in presets are immutable: draft edits and legacy overrides are discarded on
        // reload, so only a separate custom preset can keep changes.
        load_builtin_preset_into_draft(&mut settings, "nord");
        apply_draft_token_color(&mut settings, "background", "#101010");
        apply_draft_token_color(&mut settings, "outline", "#AA0000");
        settings.appearance.apply_panel_opacity_slider("cards", 0.0);
        let nord = builtin_preset_input("nord").unwrap();
        // Re-selecting the same built-in resets the edited draft.
        load_builtin_preset_into_draft(&mut settings, "nord");
        assert_eq!(settings.appearance.background_color, nord.background);
        assert!(settings.appearance.theme_overrides.is_empty());
        assert!((settings.appearance.cards_opacity - 1.0).abs() < 1e-6);
        // A legacy built-in override stored by an older build is ignored as well.
        settings.appearance.theme_builtin_overrides.push(ThemeOverride {
            base: "nord".into(),
            background_color: "#101010".into(),
            ..ThemeOverride::default()
        });
        load_builtin_preset_into_draft(&mut settings, "graphite");
        assert_eq!(settings.appearance.background_color, "#0F0E27");
        load_builtin_preset_into_draft(&mut settings, "nord");
        assert_eq!(settings.appearance.background_color, nord.background);
        assert!((settings.appearance.cards_opacity - 1.0).abs() < 1e-6);

        // Startup normalization resets an active built-in's saved draft but leaves custom
        // presets untouched.
        apply_draft_token_color(&mut settings, "background", "#101010");
        settings.appearance.apply_panel_opacity_slider("cards", 0.0);
        normalize_builtin_active_theme(&mut settings);
        assert_eq!(settings.appearance.background_color, nord.background);
        assert!((settings.appearance.cards_opacity - 1.0).abs() < 1e-6);
        settings.appearance.theme_active_preset = "custom:p1".into();
        apply_draft_token_color(&mut settings, "background", "#101010");
        normalize_builtin_active_theme(&mut settings);
        assert_eq!(settings.appearance.background_color, "#101010");

        // Recent colours: dedupe through the helper.
        remember_recent_color(&mut settings, "#4c8dff");
        remember_recent_color(&mut settings, "#4C8DFF");
        assert_eq!(settings.appearance.theme_recent_colors, vec!["#4C8DFF".to_string()]);

        // Opacity sliders for the seven elements map 0..1 -> 0%..100%.
        settings.appearance.apply_panel_opacity_slider("dialogs", 0.5);
        assert!((settings.appearance.dialogs_opacity - 0.5).abs() < 1e-6);
        settings.appearance.apply_panel_opacity_slider("panels", 0.0);
        assert!((settings.appearance.panels_opacity - 0.0).abs() < 1e-6);

        // Contrast validation surfaces an override that makes text unreadable.
        apply_draft_token_color(&mut settings, "on_background", "#262626");
        let bad = theme_from_settings(&settings);
        assert!(!theme_contrast_warnings(&bad).is_empty());
    }
}
