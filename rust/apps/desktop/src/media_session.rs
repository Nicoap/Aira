//! Windows System Media Transport Controls (SMTC) media session.
//!
//! 1:1 Rust port of the old Kotlin `WindowsSystemMediaSession.jvm.kt`: a direct WinRT/COM ABI
//! client (no third-party media-session crate) running on a dedicated MTA worker thread. It
//! publishes the current track metadata, playback status, timeline, shuffle/repeat state and
//! cover artwork to the Windows media flyout / lock screen / hardware media keys, and routes
//! Play/Pause/Stop/Next/Previous, seek, shuffle and repeat requests back to the desktop host.
//!
//! The pure state/command mapping lives at the top of this module and is unit-tested on every
//! platform. The WinRT implementation is compiled on Windows only; other targets get a no-op
//! [`MediaSession`] stub.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// How often the host re-publishes the position to correct drift (same as Kotlin DesktopApp).
pub const TIMELINE_REFRESH_INTERVAL_MS: u64 = 5_000;

/// App repeat mode mapped onto Windows `MediaPlaybackAutoRepeatMode` values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MediaRepeat {
    #[default]
    Off,
    All,
    One,
}

impl MediaRepeat {
    pub const fn abi_value(self) -> i32 {
        match self {
            MediaRepeat::Off => ABI_REPEAT_NONE,
            MediaRepeat::All => ABI_REPEAT_ALL,
            MediaRepeat::One => ABI_REPEAT_TRACK,
        }
    }

    pub fn from_abi(value: i32) -> Self {
        match value {
            ABI_REPEAT_TRACK => MediaRepeat::One,
            ABI_REPEAT_ALL => MediaRepeat::All,
            _ => MediaRepeat::Off,
        }
    }

    /// Host repeat mode string (`AppState::repeat_mode`).
    pub fn from_app_str(value: &str) -> Self {
        match value {
            "all" => MediaRepeat::All,
            "one" => MediaRepeat::One,
            _ => MediaRepeat::Off,
        }
    }

    pub const fn as_app_str(self) -> &'static str {
        match self {
            MediaRepeat::Off => "off",
            MediaRepeat::All => "all",
            MediaRepeat::One => "one",
        }
    }
}

/// A request coming from the Windows media controls / hardware media keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaCommand {
    Play,
    Pause,
    Stop,
    Next,
    Previous,
    /// The user dragged the seek bar in the Windows media flyout (milliseconds).
    SeekTo(i64),
    /// Absolute shuffle value from the flyout, not a toggle.
    SetShuffle(bool),
    /// Absolute repeat mode from the flyout, not a cycle.
    SetRepeat(MediaRepeat),
}

/// Everything the Windows media session displays, sampled from the host player state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaSnapshot {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub artwork_uri: Option<String>,
    pub is_playing: bool,
    pub can_go_next: bool,
    pub can_go_previous: bool,
    /// Total length in milliseconds, 0 when the stream has no known duration (radio, live).
    pub duration_ms: i64,
    /// Current playback position in milliseconds.
    pub position_ms: i64,
    pub shuffle_enabled: bool,
    pub repeat_mode: MediaRepeat,
}

/// Cleaned, visible metadata. A change here triggers the shell metadata/button rewrite.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetadataState {
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub is_playing: bool,
    pub can_go_next: bool,
    pub can_go_previous: bool,
}

/// Last timeline published to `ISystemMediaTransportControls2`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineState {
    pub duration_ms: i64,
    pub position_ms: i64,
}

/// What the last successful publish pushed to Windows. Used to skip redundant shell calls.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PublishedState {
    pub metadata: Option<MetadataState>,
    pub shuffle: Option<bool>,
    pub repeat: Option<MediaRepeat>,
    pub timeline: Option<TimelineState>,
}

/// Concrete WinRT calls needed for one snapshot (derived from [`PublishedState::plan`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PublishPlan {
    /// No track: disable controls, mark playback closed, clear the display updater.
    pub clear_display: bool,
    pub metadata: Option<MetadataState>,
    pub shuffle: Option<bool>,
    pub repeat: Option<MediaRepeat>,
    pub timeline: Option<TimelineState>,
}

impl PublishedState {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Mirrors Kotlin `WindowsSystemMediaSession.publish`: cleans the snapshot, clears the
    /// session when there is no title, and otherwise emits only the fields that changed.
    pub fn plan(&mut self, raw: &MediaSnapshot) -> PublishPlan {
        let snapshot = with_clean_fields(raw.clone());
        let Some(title) = snapshot.title.clone().filter(|t| !t.is_empty()) else {
            self.reset();
            return PublishPlan {
                clear_display: true,
                ..PublishPlan::default()
            };
        };

        let mut plan = PublishPlan::default();
        let metadata = MetadataState {
            title,
            artist: snapshot.artist.clone(),
            album: snapshot.album.clone(),
            is_playing: snapshot.is_playing,
            can_go_next: snapshot.can_go_next,
            can_go_previous: snapshot.can_go_previous,
        };
        if self.metadata.as_ref() != Some(&metadata) {
            self.metadata = Some(metadata.clone());
            plan.metadata = Some(metadata);
        }

        if self.shuffle != Some(snapshot.shuffle_enabled) {
            self.shuffle = Some(snapshot.shuffle_enabled);
            plan.shuffle = Some(snapshot.shuffle_enabled);
        }
        if self.repeat != Some(snapshot.repeat_mode) {
            self.repeat = Some(snapshot.repeat_mode);
            plan.repeat = Some(snapshot.repeat_mode);
        }

        let duration = snapshot.duration_ms;
        if duration <= 0 {
            // Live streams have no known length: leave the seek bar disabled instead of
            // showing 0:00 / 0:00.
            self.timeline = None;
        } else {
            let position = snapshot.position_ms.clamp(0, duration);
            let state = TimelineState {
                duration_ms: duration,
                position_ms: position,
            };
            if self.timeline.as_ref() != Some(&state) {
                self.timeline = Some(state.clone());
                plan.timeline = Some(state);
            }
        }
        plan
    }
}

/// Next/previous availability matching Kotlin `VlcPlayerAdapter.hasNextMediaItem` /
/// `hasPreviousMediaItem`: repeat one/all always enables both, otherwise availability follows
/// the effective playback position (shuffle order when active).
pub fn navigation_availability(
    repeat: MediaRepeat,
    queue_len: usize,
    effective_index: usize,
    has_track: bool,
) -> (bool, bool) {
    if !has_track || queue_len == 0 {
        return (false, false);
    }
    if repeat != MediaRepeat::Off {
        return (true, true);
    }
    let index = effective_index.min(queue_len - 1);
    (index + 1 < queue_len, index > 0)
}

/// Maps `SystemMediaTransportControlsButton` ABI values to host commands.
pub fn media_command_for_button(button: i32) -> Option<MediaCommand> {
    match button {
        BUTTON_PLAY => Some(MediaCommand::Play),
        BUTTON_PAUSE => Some(MediaCommand::Pause),
        BUTTON_STOP => Some(MediaCommand::Stop),
        BUTTON_NEXT => Some(MediaCommand::Next),
        BUTTON_PREVIOUS => Some(MediaCommand::Previous),
        _ => None,
    }
}

/// Converts the `PlaybackPositionRequestedEventArgs.RequestedValue` TimeSpan (100 ns ticks)
/// into a seek command. Negative positions are ignored, matching Kotlin.
pub fn seek_command_from_ticks(ticks: i64) -> Option<MediaCommand> {
    let position_ms = ticks / TICKS_PER_MILLISECOND;
    if position_ms >= 0 {
        Some(MediaCommand::SeekTo(position_ms))
    } else {
        None
    }
}

/// Collapses whitespace runs and trims (Kotlin `cleanMediaText`).
pub fn clean_media_text(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Kotlin `mediaCounterRegex`: view/play/listener/subscriber counters that YouTube Music mixes
/// into artist lines ("Artist • 1.2M views" style fragments) must never reach the media flyout.
pub fn contains_media_counter(value: &str) -> bool {
    let lowered = value.to_lowercase();
    let chars: Vec<char> = lowered.chars().collect();
    let n = chars.len();
    let mut i = 0;
    while i < n {
        if !chars[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let mut j = i;
        // \d[\d\s.,]*
        while j < n
            && (chars[j].is_ascii_digit()
                || chars[j].is_whitespace()
                || chars[j] == '.'
                || chars[j] == ',')
        {
            j += 1;
        }
        // (k|m|b|тыс|млн|млрд|к)? (longest first so "млн"/"млрд"/"тыс" win over single letters)
        for suffix in ["млрд", "тыс", "млн", "k", "m", "b", "к"] {
            let s: Vec<char> = suffix.chars().collect();
            if j + s.len() <= n && chars[j..j + s.len()] == s[..] {
                j += s.len();
                break;
            }
        }
        // \.?
        if j < n && chars[j] == '.' {
            j += 1;
        }
        // \s*
        while j < n && chars[j].is_whitespace() {
            j += 1;
        }
        // (views?|plays?|listens?|просмотр\p{L}*|прослушива\p{L}*|подписчик\p{L}*|subscribers?)
        for keyword in [
            "view",
            "play",
            "listen",
            "просмотр",
            "прослушива",
            "подписчик",
            "subscriber",
        ] {
            let k: Vec<char> = keyword.chars().collect();
            if j + k.len() <= n && chars[j..j + k.len()] == k[..] {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Kotlin `WindowsMediaSnapshot.withCleanFields`: title/artist/album must be independent,
/// non-repeating fields without play/view counters.
pub fn with_clean_fields(snapshot: MediaSnapshot) -> MediaSnapshot {
    let clean_title = clean_media_text(snapshot.title.as_deref().unwrap_or(""));
    let clean_artist = clean_media_text(snapshot.artist.as_deref().unwrap_or(""))
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty() && !contains_media_counter(part))
        .fold(Vec::<String>::new(), |mut acc, part| {
            let lowered = part.to_lowercase();
            if !acc
                .iter()
                .any(|existing: &String| existing.to_lowercase() == lowered)
            {
                acc.push(part.to_string());
            }
            acc
        })
        .join(", ");
    let clean_album = {
        let album = clean_media_text(snapshot.album.as_deref().unwrap_or(""));
        let blank = album.is_empty();
        let equals_album_word = album.eq_ignore_ascii_case("Album");
        let equals_title =
            !clean_title.is_empty() && album.to_lowercase() == clean_title.to_lowercase();
        let equals_artist =
            !clean_artist.is_empty() && album.to_lowercase() == clean_artist.to_lowercase();
        if blank || equals_album_word || equals_title || equals_artist {
            None
        } else {
            Some(album)
        }
    };
    MediaSnapshot {
        title: (!clean_title.is_empty()).then_some(clean_title),
        artist: (!clean_artist.is_empty()).then_some(clean_artist),
        album: clean_album,
        ..snapshot
    }
}

const ABI_REPEAT_NONE: i32 = 0;
const ABI_REPEAT_TRACK: i32 = 1;
const ABI_REPEAT_ALL: i32 = 2;
const BUTTON_PLAY: i32 = 0;
const BUTTON_PAUSE: i32 = 1;
const BUTTON_STOP: i32 = 2;
const BUTTON_NEXT: i32 = 6;
const BUTTON_PREVIOUS: i32 = 7;
const TICKS_PER_MILLISECOND: i64 = 10_000;

const MAX_ARTWORK_BYTES: u64 = 8 * 1024 * 1024;
const ARTWORK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const SMTC_CLASS_NAME: &str = "Windows.Media.SystemMediaTransportControls";
const TIMELINE_PROPERTIES_CLASS: &str =
    "Windows.Media.SystemMediaTransportControlsTimelineProperties";
const RANDOM_ACCESS_STREAM_REFERENCE_CLASS: &str =
    "Windows.Storage.Streams.RandomAccessStreamReference";
/// Application identifier for the Windows media panel (not the process AppUserModelID; the
/// old Kotlin app intentionally does not call SetCurrentProcessExplicitAppUserModelID so the
/// taskbar keeps Aira.exe's embedded icon).
const SMTC_APP_MEDIA_ID: &str = "Aira";

/// Explicit AppUserModelID used by Windows to map the unpackaged process and its media
/// session to an application name/icon instead of showing "Unknown app" in the media flyout.
pub const APP_USER_MODEL_ID: &str = "Aira.Desktop.Music";

/// Register the per-user AppUserModelId metadata and set it as the process identity.
/// Must be called before creating the main window. Failures are harmless: SMTC still works,
/// Windows may just fall back to its generic application label.
pub fn initialize_windows_app_identity() {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(str::to_string))
            .unwrap_or_default();
        let key = format!("HKCU\\Software\\Classes\\AppUserModelId\\{APP_USER_MODEL_ID}");
        let _ = std::process::Command::new("reg.exe")
            .args([
                "add",
                &key,
                "/v",
                "DisplayName",
                "/t",
                "REG_SZ",
                "/d",
                "Aira",
                "/f",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        if !exe.is_empty() {
            let _ = std::process::Command::new("reg.exe")
                .args([
                    "add", &key, "/v", "IconUri", "/t", "REG_SZ", "/d", &exe, "/f",
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .status();
        }
        #[link(name = "shell32")]
        extern "system" {
            fn SetCurrentProcessExplicitAppUserModelID(app_id: *const u16) -> i32;
        }
        let mut wide: Vec<u16> = APP_USER_MODEL_ID.encode_utf16().collect();
        wide.push(0);
        unsafe {
            let _ = SetCurrentProcessExplicitAppUserModelID(wide.as_ptr());
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Cross-platform session shell / artwork worker (only spawned on Windows)
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
enum Job {
    Publish(MediaSnapshot),
    ThumbnailReady {
        request_id: u64,
        path: std::path::PathBuf,
    },
    ClearThumbnail {
        request_id: u64,
    },
    Close(std::sync::mpsc::SyncSender<()>),
}

#[derive(Debug)]
enum ArtworkJob {
    Load { request_id: u64, uri: String },
    Shutdown,
}

struct Shared {
    closed: AtomicBool,
    artwork_request: AtomicU64,
    requested_artwork_uri: Mutex<Option<String>>,
    artwork_files: Mutex<Vec<std::path::PathBuf>>,
    artwork_tx: Mutex<Option<std::sync::mpsc::Sender<ArtworkJob>>>,
    worker_tx: std::sync::mpsc::Sender<Job>,
}

/// Handle to the Windows media session worker thread. Dropping or closing it detaches all
/// event handlers, disables SMTC, clears the display and removes temporary artwork files.
pub struct MediaSession {
    shared: Arc<Shared>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl fmt::Debug for MediaSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaSession")
            .field("closed", &self.shared.closed.load(Ordering::Acquire))
            .finish()
    }
}

impl MediaSession {
    /// Opens a session bound to the main window handle. Returns `None` (never panics) when
    /// WinRT/SMTC initialization fails, so playback keeps working without media controls.
    #[cfg(windows)]
    pub fn open(
        hwnd: isize,
        proxy: Option<String>,
        on_command: impl Fn(MediaCommand) + Send + Sync + 'static,
    ) -> Option<MediaSession> {
        use std::sync::mpsc;

        if hwnd == 0 {
            eprintln!("[smtc] Windows media controls could not be initialized: main window has no native handle");
            return None;
        }
        let callback: win::CommandCallback = Arc::new(on_command);
        let (tx, rx) = mpsc::channel::<Job>();
        let shared = Arc::new(Shared {
            closed: AtomicBool::new(false),
            artwork_request: AtomicU64::new(0),
            requested_artwork_uri: Mutex::new(None),
            artwork_files: Mutex::new(Vec::new()),
            artwork_tx: Mutex::new(None),
            worker_tx: tx.clone(),
        });
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let worker_shared = shared.clone();
        let worker = match std::thread::Builder::new()
            .name("Aira-WinRT".to_string())
            .spawn(move || worker_main(hwnd, callback, rx, init_tx, worker_shared))
        {
            Ok(handle) => handle,
            Err(error) => {
                eprintln!("[smtc] Windows media controls could not be initialized: {error}");
                return None;
            }
        };

        match init_rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                eprintln!("[smtc] Windows media controls could not be initialized: {error}");
                shared.closed.store(true, Ordering::Release);
                let _ = worker.join();
                return None;
            }
            Err(error) => {
                eprintln!("[smtc] Windows media controls could not be initialized: {error}");
                shared.closed.store(true, Ordering::Release);
                let (ack_tx, _ack_rx) = mpsc::sync_channel::<()>(1);
                let _ = tx.send(Job::Close(ack_tx));
                return None;
            }
        }

        let (art_tx, art_rx) = mpsc::channel::<ArtworkJob>();
        if let Ok(mut guard) = shared.artwork_tx.lock() {
            *guard = Some(art_tx);
        }
        let artwork_worker_tx = tx.clone();
        let artwork_shared = shared.clone();
        let _ = std::thread::Builder::new()
            .name("Aira-Media-Artwork".to_string())
            .spawn(move || artwork_worker(art_rx, artwork_worker_tx, artwork_shared, proxy));

        Some(MediaSession {
            shared,
            worker: Some(worker),
        })
    }

    #[cfg(not(windows))]
    pub fn open(
        _hwnd: isize,
        _proxy: Option<String>,
        _on_command: impl Fn(MediaCommand) + Send + Sync + 'static,
    ) -> Option<MediaSession> {
        None
    }

    /// Queues a snapshot for publication. Cheap and non-blocking; safe to call every tick.
    pub fn update(&self, snapshot: MediaSnapshot) {
        if self.shared.closed.load(Ordering::Acquire) {
            return;
        }
        self.update_artwork(snapshot.artwork_uri.as_deref());
        let _ = self.shared.worker_tx.send(Job::Publish(snapshot));
    }

    fn update_artwork(&self, uri: Option<&str>) {
        let normalized = uri
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        {
            let Ok(mut guard) = self.shared.requested_artwork_uri.lock() else {
                return;
            };
            if *guard == normalized {
                return;
            }
            *guard = normalized.clone();
        }
        let request_id = self.shared.artwork_request.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self
            .shared
            .worker_tx
            .send(Job::ClearThumbnail { request_id });
        if let Some(uri) = normalized {
            if let Ok(guard) = self.shared.artwork_tx.lock() {
                if let Some(tx) = guard.as_ref() {
                    let _ = tx.send(ArtworkJob::Load { request_id, uri });
                }
            }
        }
    }

    /// Removes event handlers, disables SMTC, clears the display and deletes artwork files.
    /// Waits up to 10 seconds for the WinRT worker to finish (same bound as Kotlin).
    pub fn close(&mut self) {
        if self.shared.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        if self.worker.is_some() {
            let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel::<()>(1);
            if self.shared.worker_tx.send(Job::Close(ack_tx)).is_ok() {
                if let Err(error) = ack_rx.recv_timeout(std::time::Duration::from_secs(10)) {
                    eprintln!("[smtc] Could not stop the Windows Runtime apartment: {error}");
                }
            }
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
        if let Ok(mut guard) = self.shared.artwork_tx.lock() {
            if let Some(tx) = guard.take() {
                let _ = tx.send(ArtworkJob::Shutdown);
            }
        }
        if let Ok(mut files) = self.shared.artwork_files.lock() {
            for path in files.drain(..) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        self.close();
    }
}

static ARTWORK_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_artwork_path() -> std::path::PathBuf {
    let seq = ARTWORK_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    std::env::temp_dir().join(format!("aira-media-art-{pid}-{seq}.img"))
}

/// Downloads cover art with the same validation rules as Kotlin `downloadArtwork`: HTTP(S)
/// only, `image/*` content type, 5 s timeouts, at most 8 MiB, written to a temp file.
fn download_artwork(uri: &str, proxy: Option<&str>) -> Result<std::path::PathBuf, String> {
    let parsed =
        reqwest::Url::parse(uri).map_err(|error| format!("invalid artwork URL: {error}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => return Err(format!("Artwork URL must use HTTP or HTTPS (got {other})")),
    }
    let mut builder = reqwest::blocking::Client::builder()
        .connect_timeout(ARTWORK_TIMEOUT)
        .timeout(ARTWORK_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(10));
    if let Some(proxy) = proxy {
        if let Ok(proxy) = reqwest::Proxy::all(proxy) {
            builder = builder.proxy(proxy);
        }
    }
    let client = builder
        .build()
        .map_err(|error| format!("artwork HTTP client: {error}"))?;
    let mut response = client
        .get(parsed)
        .send()
        .map_err(|error| format!("artwork request failed: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("Artwork server returned HTTP {}", status.as_u16()));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !content_type.to_ascii_lowercase().starts_with("image/") {
        return Err("Artwork response is not an image".to_string());
    }
    if let Some(length) = response.content_length() {
        if length > MAX_ARTWORK_BYTES {
            return Err("Artwork image is too large".to_string());
        }
    }
    let path = unique_artwork_path();
    let result = (|| -> Result<(), String> {
        use std::io::{Read, Write};
        let mut file = std::fs::File::create(&path)
            .map_err(|error| format!("create artwork temp file: {error}"))?;
        let mut total: u64 = 0;
        let mut buffer = [0u8; 8192];
        loop {
            let read = response
                .read(&mut buffer)
                .map_err(|error| format!("read artwork: {error}"))?;
            if read == 0 {
                break;
            }
            total += read as u64;
            if total > MAX_ARTWORK_BYTES {
                return Err("Artwork image is too large".to_string());
            }
            file.write_all(&buffer[..read])
                .map_err(|error| format!("write artwork: {error}"))?;
        }
        Ok(())
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

fn artwork_worker(
    rx: std::sync::mpsc::Receiver<ArtworkJob>,
    worker_tx: std::sync::mpsc::Sender<Job>,
    shared: Arc<Shared>,
    proxy: Option<String>,
) {
    while let Ok(job) = rx.recv() {
        match job {
            ArtworkJob::Shutdown => break,
            ArtworkJob::Load { request_id, uri } => {
                if shared.closed.load(Ordering::Acquire)
                    || request_id != shared.artwork_request.load(Ordering::Acquire)
                {
                    continue;
                }
                match download_artwork(&uri, proxy.as_deref()) {
                    Ok(path) => {
                        let Ok(mut files) = shared.artwork_files.lock() else {
                            let _ = std::fs::remove_file(&path);
                            continue;
                        };
                        if shared.closed.load(Ordering::Acquire)
                            || request_id != shared.artwork_request.load(Ordering::Acquire)
                        {
                            drop(files);
                            let _ = std::fs::remove_file(&path);
                            continue;
                        }
                        files.push(path.clone());
                        drop(files);
                        let _ = worker_tx.send(Job::ThumbnailReady { request_id, path });
                    }
                    Err(error) => {
                        eprintln!("[smtc] Could not load media-session artwork: {error}");
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Windows WinRT / COM ABI implementation
// ---------------------------------------------------------------------------------------------

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::atomic::AtomicI32;

    pub type Hresult = i32;
    pub type CommandCallback = Arc<dyn Fn(MediaCommand) + Send + Sync>;

    const S_OK: Hresult = 0;
    const E_NOINTERFACE: Hresult = 0x8000_4002u32 as i32;
    const E_POINTER: Hresult = 0x8000_4003u32 as i32;

    // ISystemMediaTransportControls vtable slots (same numbering as Kotlin).
    const SMTC_SET_PLAYBACK_STATUS: usize = 7;
    const SMTC_GET_DISPLAY_UPDATER: usize = 8;
    const SMTC_SET_IS_ENABLED: usize = 11;
    const SMTC_SET_IS_PLAY_ENABLED: usize = 13;
    const SMTC_SET_IS_STOP_ENABLED: usize = 15;
    const SMTC_SET_IS_PAUSE_ENABLED: usize = 17;
    const SMTC_SET_IS_PREVIOUS_ENABLED: usize = 25;
    const SMTC_SET_IS_NEXT_ENABLED: usize = 27;
    const SMTC_ADD_BUTTON_PRESSED: usize = 32;
    const SMTC_REMOVE_BUTTON_PRESSED: usize = 33;
    // ISystemMediaTransportControls2
    const SMTC2_SET_AUTO_REPEAT_MODE: usize = 7;
    const SMTC2_SET_SHUFFLE_ENABLED: usize = 9;
    const SMTC2_UPDATE_TIMELINE_PROPERTIES: usize = 12;
    const SMTC2_ADD_POSITION_REQUESTED: usize = 13;
    const SMTC2_REMOVE_POSITION_REQUESTED: usize = 14;
    const SMTC2_ADD_SHUFFLE_REQUESTED: usize = 17;
    const SMTC2_REMOVE_SHUFFLE_REQUESTED: usize = 18;
    const SMTC2_ADD_REPEAT_REQUESTED: usize = 19;
    const SMTC2_REMOVE_REPEAT_REQUESTED: usize = 20;
    // SystemMediaTransportControlsTimelineProperties
    const TIMELINE_SET_START_TIME: usize = 7;
    const TIMELINE_SET_END_TIME: usize = 9;
    const TIMELINE_SET_MIN_SEEK_TIME: usize = 11;
    const TIMELINE_SET_MAX_SEEK_TIME: usize = 13;
    const TIMELINE_SET_POSITION: usize = 15;
    // SystemMediaTransportControlsDisplayUpdater
    const DISPLAY_SET_TYPE: usize = 7;
    const DISPLAY_SET_APP_MEDIA_ID: usize = 9;
    const DISPLAY_SET_THUMBNAIL: usize = 11;
    const DISPLAY_GET_MUSIC_PROPERTIES: usize = 12;
    const DISPLAY_CLEAR_ALL: usize = 16;
    const DISPLAY_UPDATE: usize = 17;
    // MusicDisplayProperties. NOTE: the old Kotlin port used slots 9/11 for artist/album, but
    // IMusicDisplayProperties puts AlbumArtist at 9 and Artist at 11; AlbumTitle is only on
    // IMusicDisplayProperties2 (slot 13). Corrected here so the flyout shows real artist/album.
    const MUSIC_SET_TITLE: usize = 7;
    const MUSIC_SET_ARTIST: usize = 11;
    // IMusicDisplayProperties2 is a separate interface (own vtable after IInspectable):
    // get_AlbumTitle = 6, put_AlbumTitle = 7.
    const MUSIC2_SET_ALBUM_TITLE: usize = 7;
    // Event args / interop / stream reference
    const EVENT_ARGS_GET_REQUESTED_VALUE: usize = 6;
    const INTEROP_GET_FOR_WINDOW: usize = 6;
    const STREAM_REFERENCE_CREATE_FROM_STREAM: usize = 8;
    const COM_QUERY_INTERFACE: usize = 0;
    const COM_RELEASE: usize = 2;

    const RO_INIT_MULTITHREADED: i32 = 1;
    const MEDIA_TYPE_MUSIC: i32 = 1;
    const PLAYBACK_CLOSED: i32 = 0;
    const PLAYBACK_PLAYING: i32 = 3;
    const PLAYBACK_PAUSED: i32 = 4;
    const STGM_READ: i32 = 0;
    const TICKS_PER_MILLISECOND: i64 = 10_000;

    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Guid {
        pub data1: u32,
        pub data2: u16,
        pub data3: u16,
        pub data4: [u8; 8],
    }

    const fn guid(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Guid {
        Guid {
            data1,
            data2,
            data3,
            data4,
        }
    }

    pub const IID_SMTC_INTEROP: Guid = guid(
        0xddb0472d,
        0xc911,
        0x4a1f,
        [0x86, 0xd9, 0xdc, 0x3d, 0x71, 0xa9, 0x5f, 0x5a],
    );
    pub const IID_SMTC: Guid = guid(
        0x99fa3ff4,
        0x1742,
        0x42a6,
        [0x90, 0x2e, 0x08, 0x7d, 0x41, 0xf9, 0x65, 0xec],
    );
    pub const IID_SMTC2: Guid = guid(
        0xea98d2f6,
        0x7f3c,
        0x4af2,
        [0xa5, 0x86, 0x72, 0x88, 0x98, 0x08, 0xef, 0xb1],
    );
    pub(super) const IID_BUTTON_HANDLER: Guid = guid(
        0x0557e996,
        0x7b23,
        0x5bae,
        [0xaa, 0x81, 0xea, 0x0d, 0x67, 0x11, 0x43, 0xa4],
    );
    pub(super) const IID_IUNKNOWN: Guid = guid(
        0x00000000,
        0x0000,
        0x0000,
        [0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    );
    pub(super) const IID_IAGILE_OBJECT: Guid = guid(
        0x94ea2b94,
        0xe9cc,
        0x49e0,
        [0xc0, 0xff, 0xee, 0x64, 0xca, 0x8f, 0x5b, 0x90],
    );
    pub const IID_RANDOM_ACCESS_STREAM: Guid = guid(
        0x905a0fe1,
        0xbc53,
        0x11df,
        [0x8c, 0x49, 0x00, 0x1e, 0x4f, 0xc6, 0x86, 0xda],
    );
    pub const IID_RANDOM_ACCESS_STREAM_REFERENCE_STATICS: Guid = guid(
        0x857309dc,
        0x3fbf,
        0x4e7d,
        [0x98, 0x6f, 0xef, 0x3b, 0x1a, 0x07, 0xa9, 0x64],
    );
    pub(super) const IID_PLAYBACK_POSITION_REQUESTED_HANDLER: Guid = guid(
        0x44e34f15,
        0xbdc0,
        0x50a7,
        [0xac, 0xe4, 0x39, 0xe9, 0x1f, 0xb7, 0x53, 0xf1],
    );
    pub(super) const IID_SHUFFLE_ENABLED_REQUESTED_HANDLER: Guid = guid(
        0x17ecea80,
        0x27e4,
        0x5dae,
        [0xab, 0xb4, 0xc8, 0x58, 0xad, 0x1c, 0x53, 0x07],
    );
    pub(super) const IID_AUTO_REPEAT_MODE_REQUESTED_HANDLER: Guid = guid(
        0xa6214bde,
        0x02d5,
        0x55b3,
        [0xab, 0x0d, 0xc6, 0x03, 0x1b, 0xe7, 0x0d, 0xa1],
    );
    const IID_MUSIC_DISPLAY_PROPERTIES2: Guid = guid(
        0x00368462,
        0x97d3,
        0x44b9,
        [0xb0, 0x0f, 0x00, 0x8a, 0xfc, 0xef, 0xaf, 0x18],
    );

    // WinRT activation/string APIs live in combase.dll; the Windows SDK import library for them
    // is runtimeobject.lib (there is no combase.lib in the SDK).
    #[link(name = "runtimeobject")]
    extern "system" {
        fn RoInitialize(init_type: i32) -> Hresult;
        fn RoUninitialize();
        fn RoGetActivationFactory(
            activatable_class_id: *mut c_void,
            iid: *const Guid,
            factory: *mut *mut c_void,
        ) -> Hresult;
        fn RoActivateInstance(
            activatable_class_id: *mut c_void,
            instance: *mut *mut c_void,
        ) -> Hresult;
        fn WindowsCreateString(source: *const u16, length: u32, value: *mut *mut c_void)
            -> Hresult;
        fn WindowsDeleteString(value: *mut c_void) -> Hresult;
    }

    #[link(name = "shcore")]
    extern "system" {
        fn CreateRandomAccessStreamOnFile(
            file_path: *const u16,
            access_mode: i32,
            iid: *const Guid,
            stream: *mut *mut c_void,
        ) -> Hresult;
    }

    fn hresult_error(what: &str, hr: Hresult) -> String {
        format!("{what} failed with HRESULT 0x{:08x}", hr as u32)
    }

    fn check_hr(hr: Hresult, what: &str) -> Result<(), String> {
        if hr >= 0 {
            Ok(())
        } else {
            Err(hresult_error(what, hr))
        }
    }

    struct HStringGuard(*mut c_void);

    impl Drop for HStringGuard {
        fn drop(&mut self) {
            unsafe {
                WindowsDeleteString(self.0);
            }
        }
    }

    fn create_hstring(value: &str) -> Result<HStringGuard, String> {
        let wide: Vec<u16> = value.encode_utf16().collect();
        let empty = [0u16];
        let source = if wide.is_empty() {
            empty.as_ptr()
        } else {
            wide.as_ptr()
        };
        let mut out: *mut c_void = std::ptr::null_mut();
        let hr = unsafe { WindowsCreateString(source, wide.len() as u32, &mut out) };
        check_hr(hr, "WindowsCreateString")?;
        Ok(HStringGuard(out))
    }

    fn activation_factory(class: &str, iid: &Guid) -> Result<*mut c_void, String> {
        let hstring = create_hstring(class)?;
        let mut out: *mut c_void = std::ptr::null_mut();
        let hr = unsafe { RoGetActivationFactory(hstring.0, iid, &mut out) };
        check_hr(hr, "RoGetActivationFactory")?;
        if out.is_null() {
            return Err(format!(
                "RoGetActivationFactory returned an empty factory for {class}"
            ));
        }
        Ok(out)
    }

    fn activate_instance(class: &str) -> Result<*mut c_void, String> {
        let hstring = create_hstring(class)?;
        let mut out: *mut c_void = std::ptr::null_mut();
        let hr = unsafe { RoActivateInstance(hstring.0, &mut out) };
        check_hr(hr, "RoActivateInstance")?;
        if out.is_null() {
            return Err(format!(
                "RoActivateInstance returned an empty instance for {class}"
            ));
        }
        Ok(out)
    }

    // ---- raw COM vtable calls ----

    unsafe fn vtable(obj: *mut c_void) -> *const usize {
        *(obj as *mut *const usize)
    }

    unsafe fn com_call0(obj: *mut c_void, slot: usize) -> Hresult {
        let f: unsafe extern "system" fn(*mut c_void) -> Hresult =
            std::mem::transmute(*vtable(obj).add(slot));
        f(obj)
    }

    unsafe fn com_call_i32(obj: *mut c_void, slot: usize, arg: i32) -> Hresult {
        let f: unsafe extern "system" fn(*mut c_void, i32) -> Hresult =
            std::mem::transmute(*vtable(obj).add(slot));
        f(obj, arg)
    }

    unsafe fn com_call_i64(obj: *mut c_void, slot: usize, arg: i64) -> Hresult {
        let f: unsafe extern "system" fn(*mut c_void, i64) -> Hresult =
            std::mem::transmute(*vtable(obj).add(slot));
        f(obj, arg)
    }

    unsafe fn com_call_ptr(obj: *mut c_void, slot: usize, arg: *mut c_void) -> Hresult {
        let f: unsafe extern "system" fn(*mut c_void, *mut c_void) -> Hresult =
            std::mem::transmute(*vtable(obj).add(slot));
        f(obj, arg)
    }

    unsafe fn com_call_out_ptr(obj: *mut c_void, slot: usize, out: *mut *mut c_void) -> Hresult {
        let f: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hresult =
            std::mem::transmute(*vtable(obj).add(slot));
        f(obj, out)
    }

    pub unsafe fn release(obj: *mut c_void) {
        if !obj.is_null() {
            let _ = com_call0(obj, COM_RELEASE);
        }
    }

    unsafe fn com_call_qi(obj: *mut c_void, riid: *const Guid, out: *mut *mut c_void) -> Hresult {
        let f: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> Hresult =
            std::mem::transmute(*vtable(obj).add(COM_QUERY_INTERFACE));
        f(obj, riid, out)
    }

    unsafe fn query_interface(obj: *mut c_void, iid: &Guid) -> *mut c_void {
        let mut out: *mut c_void = std::ptr::null_mut();
        let hr = com_call_qi(obj, iid as *const Guid, &mut out);
        if hr >= 0 {
            out
        } else {
            std::ptr::null_mut()
        }
    }

    unsafe fn get_interface(obj: *mut c_void, slot: usize) -> Result<*mut c_void, String> {
        let mut out: *mut c_void = std::ptr::null_mut();
        let hr = com_call_out_ptr(obj, slot, &mut out);
        check_hr(hr, &format!("COM method {slot}"))?;
        if out.is_null() {
            return Err(format!("COM method {slot} returned a null interface"));
        }
        Ok(out)
    }

    unsafe fn add_event(
        obj: *mut c_void,
        slot: usize,
        handler: *mut c_void,
    ) -> Result<i64, Hresult> {
        let mut token: i64 = 0;
        let f: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut i64) -> Hresult =
            std::mem::transmute(*vtable(obj).add(slot));
        let hr = f(obj, handler, &mut token);
        if hr >= 0 {
            Ok(token)
        } else {
            Err(hr)
        }
    }

    unsafe fn remove_event(obj: *mut c_void, slot: usize, token: i64) -> Hresult {
        let f: unsafe extern "system" fn(*mut c_void, i64) -> Hresult =
            std::mem::transmute(*vtable(obj).add(slot));
        f(obj, token)
    }

    unsafe fn get_for_window(
        factory: *mut c_void,
        hwnd: *mut c_void,
        iid: *const Guid,
        out: *mut *mut c_void,
    ) -> Hresult {
        let f: unsafe extern "system" fn(
            *mut c_void,
            *mut c_void,
            *const Guid,
            *mut *mut c_void,
        ) -> Hresult = std::mem::transmute(*vtable(factory).add(INTEROP_GET_FOR_WINDOW));
        f(factory, hwnd, iid, out)
    }

    unsafe fn create_stream_reference(
        factory: *mut c_void,
        stream: *mut c_void,
    ) -> Result<*mut c_void, String> {
        let mut out: *mut c_void = std::ptr::null_mut();
        let f: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> Hresult =
            std::mem::transmute(*vtable(factory).add(STREAM_REFERENCE_CREATE_FROM_STREAM));
        let hr = f(factory, stream, &mut out);
        check_hr(hr, "RandomAccessStreamReference.CreateFromStream")?;
        if out.is_null() {
            return Err("Could not create the artwork stream reference".to_string());
        }
        Ok(out)
    }

    // ---- event delegate COM objects ----

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum DelegateKind {
        Button,
        Position,
        Shuffle,
        Repeat,
    }

    #[repr(C)]
    struct DelegateVtable {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> Hresult,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        invoke: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> Hresult,
    }

    #[repr(C)]
    struct ComDelegate {
        vtable: *const DelegateVtable,
        refs: AtomicI32,
        alive: AtomicBool,
        kind: DelegateKind,
        own_iid: Guid,
        callback: CommandCallback,
    }

    static BUTTON_VTABLE: DelegateVtable = DelegateVtable {
        query_interface: delegate_query_interface,
        add_ref: delegate_add_ref,
        release: delegate_release,
        invoke: delegate_invoke,
    };
    static POSITION_VTABLE: DelegateVtable = DelegateVtable {
        query_interface: delegate_query_interface,
        add_ref: delegate_add_ref,
        release: delegate_release,
        invoke: delegate_invoke,
    };
    static SHUFFLE_VTABLE: DelegateVtable = DelegateVtable {
        query_interface: delegate_query_interface,
        add_ref: delegate_add_ref,
        release: delegate_release,
        invoke: delegate_invoke,
    };
    static REPEAT_VTABLE: DelegateVtable = DelegateVtable {
        query_interface: delegate_query_interface,
        add_ref: delegate_add_ref,
        release: delegate_release,
        invoke: delegate_invoke,
    };

    pub(super) unsafe extern "system" fn delegate_query_interface(
        this: *mut c_void,
        requested: *const Guid,
        result: *mut *mut c_void,
    ) -> Hresult {
        if this.is_null() || requested.is_null() || result.is_null() {
            return E_POINTER;
        }
        let delegate = &*(this as *const ComDelegate);
        let iid = *requested;
        // Answer IUnknown, IAgileObject and the exact handler interface. Marker interfaces this
        // handler does not implement (INoMarshal, IMarshal, ...) must be refused, otherwise the
        // WinRT event registration fails.
        if iid == delegate.own_iid || iid == IID_IUNKNOWN || iid == IID_IAGILE_OBJECT {
            *result = this;
            delegate.refs.fetch_add(1, Ordering::AcqRel);
            S_OK
        } else {
            *result = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }

    pub(super) unsafe extern "system" fn delegate_add_ref(this: *mut c_void) -> u32 {
        if this.is_null() {
            return 0;
        }
        let delegate = &*(this as *const ComDelegate);
        (delegate.refs.fetch_add(1, Ordering::AcqRel) + 1) as u32
    }

    pub(super) unsafe extern "system" fn delegate_release(this: *mut c_void) -> u32 {
        if this.is_null() {
            return 0;
        }
        let delegate = &*(this as *const ComDelegate);
        // Never free: delegates are small, live for the whole process and are detached via the
        // `alive` flag (mirrors Kotlin WinRtDelegate's coerceAtLeast(1) + ACTIVE_HANDLERS).
        let remaining = delegate.refs.fetch_sub(1, Ordering::AcqRel) - 1;
        remaining.max(1) as u32
    }

    unsafe fn get_requested_i32(args: *mut c_void) -> Option<i32> {
        let f: unsafe extern "system" fn(*mut c_void, *mut i32) -> Hresult =
            std::mem::transmute(*vtable(args).add(EVENT_ARGS_GET_REQUESTED_VALUE));
        let mut value: i32 = 0;
        if f(args, &mut value) >= 0 {
            Some(value)
        } else {
            None
        }
    }

    unsafe fn get_requested_i64(args: *mut c_void) -> Option<i64> {
        let f: unsafe extern "system" fn(*mut c_void, *mut i64) -> Hresult =
            std::mem::transmute(*vtable(args).add(EVENT_ARGS_GET_REQUESTED_VALUE));
        let mut value: i64 = 0;
        if f(args, &mut value) >= 0 {
            Some(value)
        } else {
            None
        }
    }

    pub(super) unsafe extern "system" fn delegate_invoke(
        this: *mut c_void,
        _sender: *mut c_void,
        args: *mut c_void,
    ) -> Hresult {
        if this.is_null() || args.is_null() {
            return S_OK;
        }
        let delegate = &*(this as *const ComDelegate);
        if !delegate.alive.load(Ordering::Acquire) {
            return S_OK;
        }
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let command = match delegate.kind {
                DelegateKind::Button => get_requested_i32(args).and_then(media_command_for_button),
                DelegateKind::Position => get_requested_i64(args).and_then(seek_command_from_ticks),
                DelegateKind::Shuffle => {
                    get_requested_i32(args).map(|value| MediaCommand::SetShuffle(value != 0))
                }
                DelegateKind::Repeat => get_requested_i32(args)
                    .map(|value| MediaCommand::SetRepeat(MediaRepeat::from_abi(value))),
            };
            if let Some(command) = command {
                (delegate.callback)(command);
            }
        }));
        if outcome.is_err() {
            // A Rust panic must never cross into the Windows Runtime callback.
            eprintln!("[smtc] Windows media event handler panicked");
        }
        S_OK
    }

    pub(super) fn create_delegate(
        kind: DelegateKind,
        own_iid: Guid,
        callback: CommandCallback,
    ) -> *mut c_void {
        let vtable = match kind {
            DelegateKind::Button => &BUTTON_VTABLE,
            DelegateKind::Position => &POSITION_VTABLE,
            DelegateKind::Shuffle => &SHUFFLE_VTABLE,
            DelegateKind::Repeat => &REPEAT_VTABLE,
        };
        let delegate = Box::new(ComDelegate {
            vtable,
            refs: AtomicI32::new(1),
            alive: AtomicBool::new(true),
            kind,
            own_iid,
            callback,
        });
        Box::into_raw(delegate) as *mut c_void
    }

    pub(super) unsafe fn detach_delegate(handler: *mut c_void) {
        if !handler.is_null() {
            (*(handler as *const ComDelegate))
                .alive
                .store(false, Ordering::Release);
        }
    }

    // ---- SMTC session ----

    struct EventRegistration {
        remove_slot: usize,
        token: i64,
        handler: *mut c_void,
    }

    pub struct WinRtSession {
        controls: *mut c_void,
        controls2: *mut c_void,
        display: *mut c_void,
        music: *mut c_void,
        music2: *mut c_void,
        button_handler: *mut c_void,
        button_token: i64,
        events: Vec<EventRegistration>,
        timeline: *mut c_void,
        thumbnail_stream: *mut c_void,
        thumbnail_reference: *mut c_void,
        published: PublishedState,
        shut_down: bool,
    }

    impl WinRtSession {
        pub fn create(hwnd: isize, callback: CommandCallback) -> Result<Self, String> {
            let factory = activation_factory(SMTC_CLASS_NAME, &IID_SMTC_INTEROP)?;
            let mut controls: *mut c_void = std::ptr::null_mut();
            let hr =
                unsafe { get_for_window(factory, hwnd as *mut c_void, &IID_SMTC, &mut controls) };
            unsafe { release(factory) };
            check_hr(hr, "ISystemMediaTransportControlsInterop.GetForWindow")?;
            if controls.is_null() {
                return Err("Windows returned an empty transport-controls interface".to_string());
            }
            let mut session = WinRtSession {
                controls,
                controls2: std::ptr::null_mut(),
                display: std::ptr::null_mut(),
                music: std::ptr::null_mut(),
                music2: std::ptr::null_mut(),
                button_handler: std::ptr::null_mut(),
                button_token: 0,
                events: Vec::new(),
                timeline: std::ptr::null_mut(),
                thumbnail_stream: std::ptr::null_mut(),
                thumbnail_reference: std::ptr::null_mut(),
                published: PublishedState::default(),
                shut_down: false,
            };
            if let Err(error) = session.initialize(callback) {
                session.shutdown();
                return Err(error);
            }
            Ok(session)
        }

        fn initialize(&mut self, callback: CommandCallback) -> Result<(), String> {
            unsafe {
                self.display = get_interface(self.controls, SMTC_GET_DISPLAY_UPDATER)?;
                check_hr(
                    com_call_i32(self.display, DISPLAY_SET_TYPE, MEDIA_TYPE_MUSIC),
                    "put_Type",
                )?;
                self.set_display_string(DISPLAY_SET_APP_MEDIA_ID, SMTC_APP_MEDIA_ID)?;
                self.music = get_interface(self.display, DISPLAY_GET_MUSIC_PROPERTIES)?;
                self.music2 = query_interface(self.music, &IID_MUSIC_DISPLAY_PROPERTIES2);
                if self.music2.is_null() {
                    eprintln!("[smtc] Windows music properties do not expose album title support");
                }
                check_hr(
                    com_call_i32(self.controls, SMTC_SET_IS_PLAY_ENABLED, 1),
                    "put_IsPlayEnabled",
                )?;
                check_hr(
                    com_call_i32(self.controls, SMTC_SET_IS_PAUSE_ENABLED, 1),
                    "put_IsPauseEnabled",
                )?;

                self.button_handler =
                    create_delegate(DelegateKind::Button, IID_BUTTON_HANDLER, callback.clone());
                match add_event(self.controls, SMTC_ADD_BUTTON_PRESSED, self.button_handler) {
                    Ok(token) => self.button_token = token,
                    Err(hr) => {
                        detach_delegate(self.button_handler);
                        return Err(hresult_error("add_ButtonPressed", hr));
                    }
                }

                self.controls2 = query_interface(self.controls, &IID_SMTC2);
                if self.controls2.is_null() {
                    eprintln!("[smtc] Windows media controls do not expose timeline, shuffle or repeat support");
                } else {
                    let extended = [
                        (
                            SMTC2_ADD_POSITION_REQUESTED,
                            SMTC2_REMOVE_POSITION_REQUESTED,
                            DelegateKind::Position,
                            IID_PLAYBACK_POSITION_REQUESTED_HANDLER,
                        ),
                        (
                            SMTC2_ADD_SHUFFLE_REQUESTED,
                            SMTC2_REMOVE_SHUFFLE_REQUESTED,
                            DelegateKind::Shuffle,
                            IID_SHUFFLE_ENABLED_REQUESTED_HANDLER,
                        ),
                        (
                            SMTC2_ADD_REPEAT_REQUESTED,
                            SMTC2_REMOVE_REPEAT_REQUESTED,
                            DelegateKind::Repeat,
                            IID_AUTO_REPEAT_MODE_REQUESTED_HANDLER,
                        ),
                    ];
                    for (add_slot, remove_slot, kind, iid) in extended {
                        let handler = create_delegate(kind, iid, callback.clone());
                        match add_event(self.controls2, add_slot, handler) {
                            Ok(token) => self.events.push(EventRegistration {
                                remove_slot,
                                token,
                                handler,
                            }),
                            Err(hr) => {
                                detach_delegate(handler);
                                eprintln!(
                                    "[smtc] Could not subscribe to a Windows media event: 0x{:08x}",
                                    hr as u32
                                );
                            }
                        }
                    }
                }
            }
            Ok(())
        }

        fn set_display_string(&self, slot: usize, value: &str) -> Result<(), String> {
            let hstring = create_hstring(value)?;
            let hr = unsafe { com_call_ptr(self.display, slot, hstring.0) };
            check_hr(hr, "DisplayUpdater string property")
        }

        fn set_music_string(&self, slot: usize, value: &str) -> Result<(), String> {
            let hstring = create_hstring(value)?;
            let hr = unsafe { com_call_ptr(self.music, slot, hstring.0) };
            check_hr(hr, "MusicDisplayProperties string property")
        }

        pub fn publish(&mut self, raw: &MediaSnapshot) {
            let before = self.published.clone();
            let plan = self.published.plan(raw);
            if let Err(error) = self.apply_plan(&plan) {
                eprintln!("[smtc] Windows media-session update failed: {error}");
                self.published = before;
            }
        }

        fn apply_plan(&mut self, plan: &PublishPlan) -> Result<(), String> {
            unsafe {
                if plan.clear_display {
                    check_hr(
                        com_call_i32(self.controls, SMTC_SET_IS_ENABLED, 0),
                        "put_IsEnabled(0)",
                    )?;
                    check_hr(
                        com_call_i32(self.controls, SMTC_SET_PLAYBACK_STATUS, PLAYBACK_CLOSED),
                        "put_PlaybackStatus",
                    )?;
                    check_hr(com_call0(self.display, DISPLAY_CLEAR_ALL), "ClearAll")?;
                    check_hr(com_call0(self.display, DISPLAY_UPDATE), "Update")?;
                    self.release_thumbnail_objects();
                    return Ok(());
                }
                if let Some(metadata) = &plan.metadata {
                    check_hr(
                        com_call_i32(self.controls, SMTC_SET_IS_ENABLED, 1),
                        "put_IsEnabled(1)",
                    )?;
                    check_hr(
                        com_call_i32(self.controls, SMTC_SET_IS_PLAY_ENABLED, 1),
                        "put_IsPlayEnabled",
                    )?;
                    check_hr(
                        com_call_i32(self.controls, SMTC_SET_IS_PAUSE_ENABLED, 1),
                        "put_IsPauseEnabled",
                    )?;
                    check_hr(
                        com_call_i32(self.controls, SMTC_SET_IS_STOP_ENABLED, 0),
                        "put_IsStopEnabled",
                    )?;
                    check_hr(
                        com_call_i32(
                            self.controls,
                            SMTC_SET_IS_NEXT_ENABLED,
                            i32::from(metadata.can_go_next),
                        ),
                        "put_IsNextEnabled",
                    )?;
                    check_hr(
                        com_call_i32(
                            self.controls,
                            SMTC_SET_IS_PREVIOUS_ENABLED,
                            i32::from(metadata.can_go_previous),
                        ),
                        "put_IsPreviousEnabled",
                    )?;
                    check_hr(
                        com_call_i32(
                            self.controls,
                            SMTC_SET_PLAYBACK_STATUS,
                            if metadata.is_playing {
                                PLAYBACK_PLAYING
                            } else {
                                PLAYBACK_PAUSED
                            },
                        ),
                        "put_PlaybackStatus",
                    )?;
                    self.set_music_string(MUSIC_SET_TITLE, &metadata.title)?;
                    self.set_music_string(
                        MUSIC_SET_ARTIST,
                        metadata.artist.as_deref().unwrap_or(""),
                    )?;
                    if !self.music2.is_null() {
                        let hstring = create_hstring(metadata.album.as_deref().unwrap_or(""))?;
                        let hr = com_call_ptr(self.music2, MUSIC2_SET_ALBUM_TITLE, hstring.0);
                        check_hr(hr, "put_AlbumTitle")?;
                    }
                    check_hr(com_call0(self.display, DISPLAY_UPDATE), "Update")?;
                }

                if !self.controls2.is_null() {
                    if let Some(shuffle) = plan.shuffle {
                        let hr = com_call_i32(
                            self.controls2,
                            SMTC2_SET_SHUFFLE_ENABLED,
                            i32::from(shuffle),
                        );
                        if hr < 0 {
                            eprintln!(
                                "[smtc] Could not publish the shuffle state: 0x{:08x}",
                                hr as u32
                            );
                            self.published.shuffle = None;
                        }
                    }
                    if let Some(repeat) = plan.repeat {
                        let hr = com_call_i32(
                            self.controls2,
                            SMTC2_SET_AUTO_REPEAT_MODE,
                            repeat.abi_value(),
                        );
                        if hr < 0 {
                            eprintln!(
                                "[smtc] Could not publish the repeat mode: 0x{:08x}",
                                hr as u32
                            );
                            self.published.repeat = None;
                        }
                    }
                    if let Some(timeline) = &plan.timeline {
                        let properties = self.timeline_properties()?;
                        self.set_time_span(properties, TIMELINE_SET_START_TIME, 0)?;
                        self.set_time_span(
                            properties,
                            TIMELINE_SET_END_TIME,
                            timeline.duration_ms,
                        )?;
                        self.set_time_span(properties, TIMELINE_SET_MIN_SEEK_TIME, 0)?;
                        self.set_time_span(
                            properties,
                            TIMELINE_SET_MAX_SEEK_TIME,
                            timeline.duration_ms,
                        )?;
                        self.set_time_span(
                            properties,
                            TIMELINE_SET_POSITION,
                            timeline.position_ms,
                        )?;
                        check_hr(
                            com_call_ptr(
                                self.controls2,
                                SMTC2_UPDATE_TIMELINE_PROPERTIES,
                                properties,
                            ),
                            "UpdateTimelineProperties",
                        )?;
                    }
                }
            }
            Ok(())
        }

        fn timeline_properties(&mut self) -> Result<*mut c_void, String> {
            if !self.timeline.is_null() {
                return Ok(self.timeline);
            }
            let created = activate_instance(TIMELINE_PROPERTIES_CLASS)?;
            self.timeline = created;
            Ok(created)
        }

        unsafe fn set_time_span(
            &self,
            properties: *mut c_void,
            slot: usize,
            milliseconds: i64,
        ) -> Result<(), String> {
            let ticks = milliseconds.saturating_mul(TICKS_PER_MILLISECOND);
            check_hr(
                com_call_i64(properties, slot, ticks),
                "TimelineProperties TimeSpan",
            )
        }

        pub fn set_thumbnail(&mut self, path: &Path) -> Result<(), String> {
            let wide: Vec<u16> = path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let mut stream: *mut c_void = std::ptr::null_mut();
            let hr = unsafe {
                CreateRandomAccessStreamOnFile(
                    wide.as_ptr(),
                    STGM_READ,
                    &IID_RANDOM_ACCESS_STREAM,
                    &mut stream,
                )
            };
            check_hr(hr, "CreateRandomAccessStreamOnFile")?;
            if stream.is_null() {
                return Err("Could not open artwork stream".to_string());
            }
            let reference = (|| -> Result<*mut c_void, String> {
                let factory = activation_factory(
                    RANDOM_ACCESS_STREAM_REFERENCE_CLASS,
                    &IID_RANDOM_ACCESS_STREAM_REFERENCE_STATICS,
                )?;
                let result = unsafe { create_stream_reference(factory, stream) };
                unsafe { release(factory) };
                result
            })();
            let reference = match reference {
                Ok(reference) => reference,
                Err(error) => {
                    unsafe { release(stream) };
                    return Err(error);
                }
            };
            let applied = (|| -> Result<(), String> {
                unsafe {
                    check_hr(
                        com_call_ptr(self.display, DISPLAY_SET_THUMBNAIL, reference),
                        "put_Thumbnail",
                    )?;
                    check_hr(com_call0(self.display, DISPLAY_UPDATE), "Update")?;
                }
                Ok(())
            })();
            if let Err(error) = applied {
                unsafe {
                    release(reference);
                    release(stream);
                }
                return Err(error);
            }
            self.release_thumbnail_objects();
            self.thumbnail_stream = stream;
            self.thumbnail_reference = reference;
            Ok(())
        }

        pub fn clear_thumbnail(&mut self) -> Result<(), String> {
            let result = (|| -> Result<(), String> {
                unsafe {
                    check_hr(
                        com_call_ptr(self.display, DISPLAY_SET_THUMBNAIL, std::ptr::null_mut()),
                        "put_Thumbnail(null)",
                    )?;
                    check_hr(com_call0(self.display, DISPLAY_UPDATE), "Update")?;
                }
                Ok(())
            })();
            self.release_thumbnail_objects();
            result
        }

        fn release_thumbnail_objects(&mut self) {
            unsafe {
                release(self.thumbnail_reference);
                release(self.thumbnail_stream);
            }
            self.thumbnail_reference = std::ptr::null_mut();
            self.thumbnail_stream = std::ptr::null_mut();
        }

        pub fn shutdown(&mut self) {
            if self.shut_down {
                return;
            }
            self.shut_down = true;
            unsafe {
                for event in self.events.drain(..) {
                    if !self.controls2.is_null() {
                        let hr = remove_event(self.controls2, event.remove_slot, event.token);
                        if hr < 0 {
                            eprintln!(
                                "[smtc] Could not detach a Windows media event: 0x{:08x}",
                                hr as u32
                            );
                        }
                    }
                    detach_delegate(event.handler);
                }
                if !self.button_handler.is_null() {
                    let hr =
                        remove_event(self.controls, SMTC_REMOVE_BUTTON_PRESSED, self.button_token);
                    if hr < 0 {
                        eprintln!(
                            "[smtc] Could not detach the Windows media button handler: 0x{:08x}",
                            hr as u32
                        );
                    }
                    detach_delegate(self.button_handler);
                }
                if !self.controls.is_null() {
                    let hr = com_call_i32(self.controls, SMTC_SET_IS_ENABLED, 0);
                    if hr < 0 {
                        eprintln!(
                            "[smtc] Windows media-session shutdown failed: 0x{:08x}",
                            hr as u32
                        );
                    }
                    let _ = com_call_i32(self.controls, SMTC_SET_PLAYBACK_STATUS, PLAYBACK_CLOSED);
                }
                if !self.display.is_null() {
                    let _ = com_call0(self.display, DISPLAY_CLEAR_ALL);
                    let _ = com_call0(self.display, DISPLAY_UPDATE);
                }
                self.release_thumbnail_objects();
                release(self.timeline);
                self.timeline = std::ptr::null_mut();
                release(self.music2);
                self.music2 = std::ptr::null_mut();
                release(self.music);
                self.music = std::ptr::null_mut();
                release(self.display);
                self.display = std::ptr::null_mut();
                release(self.controls2);
                self.controls2 = std::ptr::null_mut();
                release(self.controls);
                self.controls = std::ptr::null_mut();
            }
        }
    }

    impl Drop for WinRtSession {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    pub fn ro_initialize() -> Result<(), String> {
        let hr = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
        check_hr(hr, "RoInitialize")
    }

    pub fn ro_uninitialize() {
        unsafe { RoUninitialize() };
    }
}

#[cfg(windows)]
fn worker_main(
    hwnd: isize,
    callback: win::CommandCallback,
    rx: std::sync::mpsc::Receiver<Job>,
    init_tx: std::sync::mpsc::SyncSender<Result<(), String>>,
    shared: Arc<Shared>,
) {
    if let Err(error) = win::ro_initialize() {
        let _ = init_tx.send(Err(error));
        return;
    }
    let mut session = match win::WinRtSession::create(hwnd, callback) {
        Ok(session) => session,
        Err(error) => {
            let _ = init_tx.send(Err(error));
            win::ro_uninitialize();
            return;
        }
    };
    let _ = init_tx.send(Ok(()));
    loop {
        match rx.recv() {
            Ok(Job::Publish(snapshot)) => session.publish(&snapshot),
            Ok(Job::ThumbnailReady { request_id, path }) => {
                if !shared.closed.load(Ordering::Acquire)
                    && request_id == shared.artwork_request.load(Ordering::Acquire)
                {
                    if let Err(error) = session.set_thumbnail(&path) {
                        eprintln!("[smtc] Could not set media-session artwork: {error}");
                    }
                }
            }
            Ok(Job::ClearThumbnail { request_id }) => {
                if !shared.closed.load(Ordering::Acquire)
                    && request_id == shared.artwork_request.load(Ordering::Acquire)
                {
                    if let Err(error) = session.clear_thumbnail() {
                        eprintln!("[smtc] Could not clear media-session artwork: {error}");
                    }
                }
            }
            Ok(Job::Close(ack)) => {
                session.shutdown();
                let _ = ack.send(());
                break;
            }
            Err(_) => break,
        }
    }
    session.shutdown();
    win::ro_uninitialize();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(title: &str, artist: &str) -> MediaSnapshot {
        MediaSnapshot {
            title: Some(title.to_string()),
            artist: Some(artist.to_string()),
            album: Some("Some Album".to_string()),
            artwork_uri: None,
            is_playing: true,
            can_go_next: true,
            can_go_previous: true,
            duration_ms: 200_000,
            position_ms: 1_000,
            shuffle_enabled: false,
            repeat_mode: MediaRepeat::Off,
        }
    }

    #[test]
    fn clean_fields_strip_counters_duplicates_and_redundant_album() {
        let raw = MediaSnapshot {
            title: Some("  Song   Title \n".to_string()),
            artist: Some(
                "Artist A, artist a, Artist B, 1.2M views, 5 млн просмотров, 10K subscribers"
                    .to_string(),
            ),
            album: Some("  Song Title ".to_string()),
            ..snapshot("", "")
        };
        let clean = with_clean_fields(raw);
        assert_eq!(clean.title.as_deref(), Some("Song Title"));
        assert_eq!(clean.artist.as_deref(), Some("Artist A, Artist B"));
        assert_eq!(clean.album, None);
    }

    #[test]
    fn clean_fields_filter_artist_fragments_and_album_rules() {
        let raw = MediaSnapshot {
            title: Some("Track".to_string()),
            artist: Some("Alpha, Beta, alpha, 3 plays, 123 просмотра, Gamma".to_string()),
            album: Some("album".to_string()),
            ..snapshot("", "")
        };
        let clean = with_clean_fields(raw);
        assert_eq!(clean.artist.as_deref(), Some("Alpha, Beta, Gamma"));
        assert_eq!(clean.album, None);

        let by_artist = with_clean_fields(MediaSnapshot {
            title: Some("Track".to_string()),
            artist: Some("Solo".to_string()),
            album: Some("SOLO".to_string()),
            ..snapshot("", "")
        });
        assert_eq!(by_artist.album, None);

        let kept = with_clean_fields(MediaSnapshot {
            title: Some("Track".to_string()),
            artist: Some("Solo".to_string()),
            album: Some("Real Album".to_string()),
            ..snapshot("", "")
        });
        assert_eq!(kept.album.as_deref(), Some("Real Album"));
    }

    #[test]
    fn clean_fields_blank_title_becomes_none() {
        let clean = with_clean_fields(MediaSnapshot {
            title: Some("   ".to_string()),
            artist: Some("  ".to_string()),
            album: Some("".to_string()),
            ..MediaSnapshot::default()
        });
        assert_eq!(clean.title, None);
        assert_eq!(clean.artist, None);
        assert_eq!(clean.album, None);
    }

    #[test]
    fn media_counter_matcher_covers_kotlin_regex_cases() {
        for value in [
            "1.2M views",
            "123 views",
            "4 plays",
            "2 listens",
            "10k views",
            "1 тыс. просмотров",
            "5,6 млн прослушиваний",
            "2 млрд просмотров",
            "100 подписчиков",
            "5 subscribers",
            "1 subscriber",
            "7 просмотр",
            "3 прослушива",
            "9 подписчик",
            "12.5K. views",
        ] {
            assert!(contains_media_counter(value), "expected counter: {value}");
        }
        for value in [
            "Artist A",
            "Alpha, Beta",
            "Song 2024",
            "Track 42 (Live)",
            "100%",
        ] {
            assert!(
                !contains_media_counter(value),
                "unexpected counter: {value}"
            );
        }
    }

    #[test]
    fn no_track_clears_display_and_resets_published_state() {
        let mut state = PublishedState::default();
        let plan = state.plan(&MediaSnapshot::default());
        assert!(plan.clear_display);
        assert_eq!(plan.metadata, None);
        assert_eq!(plan.shuffle, None);
        assert_eq!(plan.repeat, None);
        assert_eq!(plan.timeline, None);
        assert_eq!(state, PublishedState::default());
    }

    #[test]
    fn first_publish_sends_metadata_extended_and_timeline() {
        let mut state = PublishedState::default();
        let mut snap = snapshot("Song", "Artist");
        snap.shuffle_enabled = true;
        snap.repeat_mode = MediaRepeat::All;
        snap.position_ms = 12_000;
        let plan = state.plan(&snap);
        assert!(!plan.clear_display);
        let metadata = plan.metadata.expect("metadata");
        assert_eq!(metadata.title, "Song");
        assert_eq!(metadata.artist.as_deref(), Some("Artist"));
        assert_eq!(metadata.album.as_deref(), Some("Some Album"));
        assert!(metadata.is_playing);
        assert_eq!(plan.shuffle, Some(true));
        assert_eq!(plan.repeat, Some(MediaRepeat::All));
        assert_eq!(
            plan.timeline,
            Some(TimelineState {
                duration_ms: 200_000,
                position_ms: 12_000
            })
        );
    }

    #[test]
    fn republish_with_same_position_is_a_noop() {
        let mut state = PublishedState::default();
        let snap = snapshot("Song", "Artist");
        let _ = state.plan(&snap);
        let plan = state.plan(&snap);
        assert_eq!(plan, PublishPlan::default());
    }

    #[test]
    fn position_only_change_updates_timeline_only() {
        let mut state = PublishedState::default();
        let mut snap = snapshot("Song", "Artist");
        let _ = state.plan(&snap);
        snap.position_ms = 15_000;
        let plan = state.plan(&snap);
        assert_eq!(plan.metadata, None);
        assert_eq!(plan.shuffle, None);
        assert_eq!(plan.repeat, None);
        assert_eq!(
            plan.timeline,
            Some(TimelineState {
                duration_ms: 200_000,
                position_ms: 15_000
            })
        );
    }

    #[test]
    fn timeline_clamps_position_and_hides_for_live_streams() {
        let mut state = PublishedState::default();
        let mut snap = snapshot("Live", "Radio");
        snap.duration_ms = 0;
        snap.position_ms = 9_000;
        let plan = state.plan(&snap);
        assert_eq!(plan.timeline, None);
        assert!(plan.metadata.is_some());

        snap.duration_ms = 60_000;
        snap.position_ms = 90_000;
        let plan = state.plan(&snap);
        assert_eq!(
            plan.timeline,
            Some(TimelineState {
                duration_ms: 60_000,
                position_ms: 60_000
            })
        );

        snap.duration_ms = 0;
        let plan = state.plan(&snap);
        assert_eq!(plan.timeline, None);
        // Back to a known duration: position is published again from scratch.
        snap.duration_ms = 60_000;
        snap.position_ms = 1_000;
        let plan = state.plan(&snap);
        assert!(plan.timeline.is_some());
    }

    #[test]
    fn playback_and_button_state_change_rewrites_metadata_only() {
        let mut state = PublishedState::default();
        let mut snap = snapshot("Song", "Artist");
        let _ = state.plan(&snap);
        snap.is_playing = false;
        let plan = state.plan(&snap);
        let metadata = plan.metadata.expect("metadata rewrite for pause");
        assert!(!metadata.is_playing);
        assert_eq!(plan.timeline, None);
        assert_eq!(plan.shuffle, None);

        snap.can_go_next = false;
        snap.can_go_previous = false;
        let plan = state.plan(&snap);
        let metadata = plan.metadata.expect("metadata rewrite for buttons");
        assert!(!metadata.can_go_next);
        assert!(!metadata.can_go_previous);
    }

    #[test]
    fn shuffle_and_repeat_are_published_absolutely() {
        let mut state = PublishedState::default();
        let mut snap = snapshot("Song", "Artist");
        let _ = state.plan(&snap);
        snap.shuffle_enabled = true;
        snap.repeat_mode = MediaRepeat::One;
        let plan = state.plan(&snap);
        assert_eq!(plan.metadata, None);
        assert_eq!(plan.shuffle, Some(true));
        assert_eq!(plan.repeat, Some(MediaRepeat::One));
        let plan = state.plan(&snap);
        assert_eq!(plan.shuffle, None);
        assert_eq!(plan.repeat, None);
    }

    #[test]
    fn no_track_after_playback_clears_and_next_track_republishes_everything() {
        let mut state = PublishedState::default();
        let mut snap = snapshot("Song", "Artist");
        snap.shuffle_enabled = true;
        snap.repeat_mode = MediaRepeat::All;
        let _ = state.plan(&snap);

        let plan = state.plan(&MediaSnapshot::default());
        assert!(plan.clear_display);
        assert_eq!(state, PublishedState::default());

        let plan = state.plan(&snap);
        assert!(plan.metadata.is_some());
        assert_eq!(plan.shuffle, Some(true));
        assert_eq!(plan.repeat, Some(MediaRepeat::All));
        assert!(plan.timeline.is_some());
    }

    #[test]
    fn command_for_button_matches_kotlin_mapping() {
        assert_eq!(media_command_for_button(0), Some(MediaCommand::Play));
        assert_eq!(media_command_for_button(1), Some(MediaCommand::Pause));
        assert_eq!(media_command_for_button(2), Some(MediaCommand::Stop));
        assert_eq!(media_command_for_button(6), Some(MediaCommand::Next));
        assert_eq!(media_command_for_button(7), Some(MediaCommand::Previous));
        for ignored in [-1, 3, 4, 5, 8, 9, 100] {
            assert_eq!(media_command_for_button(ignored), None);
        }
    }

    #[test]
    fn seek_ticks_convert_to_milliseconds_and_ignore_negative() {
        assert_eq!(seek_command_from_ticks(0), Some(MediaCommand::SeekTo(0)));
        assert_eq!(
            seek_command_from_ticks(123_456_789),
            Some(MediaCommand::SeekTo(12_345))
        );
        assert_eq!(seek_command_from_ticks(-10_000), None);
        assert_eq!(seek_command_from_ticks(-1), Some(MediaCommand::SeekTo(0)));
    }

    #[test]
    fn repeat_mode_abi_and_app_mapping() {
        assert_eq!(MediaRepeat::Off.abi_value(), 0);
        assert_eq!(MediaRepeat::One.abi_value(), 1);
        assert_eq!(MediaRepeat::All.abi_value(), 2);
        assert_eq!(MediaRepeat::from_abi(0), MediaRepeat::Off);
        assert_eq!(MediaRepeat::from_abi(1), MediaRepeat::One);
        assert_eq!(MediaRepeat::from_abi(2), MediaRepeat::All);
        assert_eq!(MediaRepeat::from_abi(77), MediaRepeat::Off);
        for mode in [MediaRepeat::Off, MediaRepeat::All, MediaRepeat::One] {
            assert_eq!(MediaRepeat::from_app_str(mode.as_app_str()), mode);
        }
        assert_eq!(MediaRepeat::from_app_str("bogus"), MediaRepeat::Off);
    }

    #[test]
    fn navigation_availability_follows_repeat_and_effective_index() {
        assert_eq!(
            navigation_availability(MediaRepeat::Off, 0, 0, false),
            (false, false)
        );
        assert_eq!(
            navigation_availability(MediaRepeat::Off, 3, 0, false),
            (false, false)
        );
        assert_eq!(
            navigation_availability(MediaRepeat::Off, 3, 0, true),
            (true, false)
        );
        assert_eq!(
            navigation_availability(MediaRepeat::Off, 3, 1, true),
            (true, true)
        );
        assert_eq!(
            navigation_availability(MediaRepeat::Off, 3, 2, true),
            (false, true)
        );
        assert_eq!(
            navigation_availability(MediaRepeat::All, 3, 2, true),
            (true, true)
        );
        assert_eq!(
            navigation_availability(MediaRepeat::One, 1, 0, true),
            (true, true)
        );
        assert_eq!(
            navigation_availability(MediaRepeat::One, 0, 0, true),
            (false, false)
        );
    }

    #[test]
    fn artwork_download_rejects_non_http_schemes() {
        let error = download_artwork("file:///C:/secret.png", None).unwrap_err();
        assert!(error.contains("HTTP or HTTPS"), "{error}");
        let error = download_artwork("not a url", None).unwrap_err();
        assert!(error.contains("invalid artwork URL"), "{error}");
    }

    #[test]
    fn closed_session_updates_are_ignored() {
        // The non-Windows stub cannot open; `update` on a manually closed handle must not panic.
        let result = MediaSession::open(0, None, |_| {});
        #[cfg(not(windows))]
        assert!(result.is_none());
        #[cfg(windows)]
        assert!(result.is_none(), "hwnd 0 must fail gracefully");
        let mut snapshot = MediaSnapshot::default();
        snapshot.title = Some("x".to_string());
        if let Some(mut session) = result {
            session.close();
            session.update(snapshot);
        }
    }

    #[cfg(windows)]
    mod delegate_tests {
        use super::super::win::*;
        use super::super::*;
        use std::ffi::c_void;
        use std::sync::Mutex;

        #[repr(C)]
        struct FakeArgs {
            vtable: *const usize,
            value_i64: i64,
        }

        unsafe extern "system" fn fake_get_i32(_this: *mut c_void, out: *mut i32) -> i32 {
            // Simulates a WinRT bool/enum written through an out pointer.
            *out = 2;
            0
        }

        unsafe extern "system" fn fake_get_i64(_this: *mut c_void, out: *mut i64) -> i32 {
            *out = 45_678_900; // 4567.89 ms
            0
        }

        fn fake_vtable(get: *const ()) -> [usize; 7] {
            [0, 0, 0, 0, 0, 0, get as usize]
        }

        #[test]
        fn delegate_query_interface_addref_release_and_detach() {
            let seen: Arc<Mutex<Vec<MediaCommand>>> = Arc::new(Mutex::new(Vec::new()));
            let sink = seen.clone();
            let callback: CommandCallback = Arc::new(move |command| {
                sink.lock().unwrap().push(command);
            });
            let handler = create_delegate(DelegateKind::Button, IID_BUTTON_HANDLER, callback);
            unsafe {
                let mut out: *mut c_void = 1 as *mut c_void;
                assert_eq!(
                    delegate_query_interface(handler, &IID_BUTTON_HANDLER, &mut out),
                    0
                );
                assert_eq!(out, handler);
                assert_eq!(
                    delegate_query_interface(handler, &IID_IUNKNOWN, &mut out),
                    0
                );
                assert_eq!(out, handler);
                assert_eq!(
                    delegate_query_interface(handler, &IID_IAGILE_OBJECT, &mut out),
                    0
                );
                assert_eq!(out, handler);

                let mut rejected: *mut c_void = 1 as *mut c_void;
                let bogus = Guid {
                    data1: 0x1234,
                    data2: 0,
                    data3: 0,
                    data4: [0; 8],
                };
                assert_eq!(
                    delegate_query_interface(handler, &bogus, &mut rejected),
                    0x8000_4002u32 as i32
                );
                assert!(rejected.is_null());

                assert!(delegate_add_ref(handler) >= 2);
                assert!(delegate_release(handler) >= 1);
                assert!(delegate_release(handler) >= 1);

                // Invoke a Button delegate: FakeArgs reports button 2 -> Stop.
                let vtable_i32 = fake_vtable(fake_get_i32 as *const ());
                let mut args = FakeArgs {
                    vtable: vtable_i32.as_ptr(),
                    value_i64: 0,
                };
                let args_ptr = &mut args as *mut FakeArgs as *mut c_void;
                assert_eq!(delegate_invoke(handler, std::ptr::null_mut(), args_ptr), 0);
                assert_eq!(*seen.lock().unwrap(), vec![MediaCommand::Stop]);

                // Detached handlers ignore further events.
                detach_delegate(handler);
                assert_eq!(delegate_invoke(handler, std::ptr::null_mut(), args_ptr), 0);
                assert_eq!(seen.lock().unwrap().len(), 1);
            }
        }

        #[test]
        fn position_shuffle_repeat_delegates_decode_requested_values() {
            let seen: Arc<Mutex<Vec<MediaCommand>>> = Arc::new(Mutex::new(Vec::new()));
            let callback: CommandCallback = Arc::new({
                let sink = seen.clone();
                move |command| sink.lock().unwrap().push(command)
            });
            let position = create_delegate(
                DelegateKind::Position,
                IID_PLAYBACK_POSITION_REQUESTED_HANDLER,
                callback.clone(),
            );
            let shuffle = create_delegate(
                DelegateKind::Shuffle,
                IID_SHUFFLE_ENABLED_REQUESTED_HANDLER,
                callback.clone(),
            );
            let repeat = create_delegate(
                DelegateKind::Repeat,
                IID_AUTO_REPEAT_MODE_REQUESTED_HANDLER,
                callback,
            );
            unsafe {
                let vtable_i32 = fake_vtable(fake_get_i32 as *const ());
                let vtable_i64 = fake_vtable(fake_get_i64 as *const ());
                let mut args_i32 = FakeArgs {
                    vtable: vtable_i32.as_ptr(),
                    value_i64: 0,
                };
                let ptr_i32 = &mut args_i32 as *mut FakeArgs as *mut c_void;
                let mut args_i64 = FakeArgs {
                    vtable: vtable_i64.as_ptr(),
                    value_i64: 0,
                };
                let ptr_i64 = &mut args_i64 as *mut FakeArgs as *mut c_void;
                assert_eq!(delegate_invoke(position, std::ptr::null_mut(), ptr_i64), 0);
                assert_eq!(delegate_invoke(shuffle, std::ptr::null_mut(), ptr_i32), 0);
                assert_eq!(delegate_invoke(repeat, std::ptr::null_mut(), ptr_i32), 0);
                assert_eq!(
                    *seen.lock().unwrap(),
                    vec![
                        MediaCommand::SeekTo(4_567),
                        MediaCommand::SetShuffle(true),
                        MediaCommand::SetRepeat(MediaRepeat::All),
                    ]
                );
                detach_delegate(position);
                detach_delegate(shuffle);
                detach_delegate(repeat);
            }
        }
    }
}
