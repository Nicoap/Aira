//! Native desktop Discord Rich Presence over the local Discord IPC socket/pipe.
//!
//! This is the Rust counterpart of the old Aira desktop `LocalDiscordRPC` +
//! `buildDiscordActivityData` implementation:
//!
//! * Windows: named pipes `\\.\pipe\discord-ipc-0` .. `\\.\pipe\discord-ipc-9`.
//! * Unix: `$XDG_RUNTIME_DIR/discord-ipc-N`, `/run/user/<uid>/discord-ipc-N`,
//!   `/tmp/discord-ipc-N` and the usual Flatpak/Snap/TMP fallbacks.
//! * Framing: `u32` little-endian opcode + `u32` little-endian payload length +
//!   UTF-8 JSON payload.
//! * Handshake `{"v":1,"client_id":"..."}` followed by `SET_ACTIVITY` frames
//!   with a random nonce.
//!
//! The transport is intentionally synchronous: one request frame is written and
//! its response frame is read under the same call. The old Kotlin client notes
//! that concurrent reads/writes on a Windows named-pipe handle can deadlock, so
//! keeping the exchange sequential avoids that whole class of problems.
//!
//! No user token is required; the running Discord desktop client authorizes the
//! local application by its [`DEFAULT_APPLICATION_ID`].
//!
//! # Example
//!
//! ```no_run
//! use aira_core::discord::{DiscordActivity, DiscordRpc};
//!
//! let mut rpc = DiscordRpc::connect("1584959540867239958")?;
//! let activity = DiscordActivity::builder()
//!     .title("Song title")
//!     .artists(["Artist One", "Artist Two"])
//!     .album("Album")
//!     .playback(30_000, 180_000, 1.0)
//!     .large_image("mp:external/abc/https/example.com/art.jpg")
//!     .build();
//! rpc.set_activity(&activity)?;
//! // Later:
//! rpc.clear_activity()?;
//! rpc.close();
//! # Ok::<(), anyhow::Error>(())
//! ```

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Discord defaults / constants (parity with the old Aira client)
// ---------------------------------------------------------------------------

/// Discord application id used by Aira's Rich Presence.
pub const DEFAULT_APPLICATION_ID: &str = "1584959540867239958";

/// Default small image shown while playing (old Aira default).
pub const DEFAULT_PLAYING_IMAGE: &str =
    "https://raw.githubusercontent.com/FozerG/WinYandexMusicRPC/main/assets/Playing.png";

/// Default small image shown while paused (old Aira default).
pub const DEFAULT_PAUSED_IMAGE: &str =
    "https://raw.githubusercontent.com/FozerG/WinYandexMusicRPC/main/assets/Paused.png";

pub const DEFAULT_BUTTON_ONE_LABEL: &str = "Listen on Aira";
pub const DEFAULT_BUTTON_ONE_URL: &str = "https://music.youtube.com/watch?v={videoId}";
pub const DEFAULT_BUTTON_TWO_LABEL: &str = "Visit Aira";
pub const DEFAULT_BUTTON_TWO_URL: &str = "https://github.com/Nicoap/Aira";

/// Maximum length of Discord activity text fields (`name`, `details`, `state`).
pub const RPC_FIELD_MAX: usize = 128;
/// Maximum length of a Discord activity button label.
pub const RPC_BUTTON_LABEL_MAX: usize = 32;
/// Discord allows at most two buttons on an activity.
pub const MAX_BUTTONS: usize = 2;
/// Hard cap for a single IPC frame payload (matches old `MAX_FRAME_BYTES`).
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
/// Default timeout for Unix IPC socket operations and handshake exchanges.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

pub const ACTIVITY_TYPE_PLAYING: u8 = 0;
pub const ACTIVITY_TYPE_STREAMING: u8 = 1;
pub const ACTIVITY_TYPE_LISTENING: u8 = 2;
pub const ACTIVITY_TYPE_WATCHING: u8 = 3;
pub const ACTIVITY_TYPE_COMPETING: u8 = 5;

// ---------------------------------------------------------------------------
// IPC framing
// ---------------------------------------------------------------------------

/// Discord local IPC opcodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum Opcode {
    Handshake = 0,
    Frame = 1,
    Close = 2,
    Ping = 3,
    Pong = 4,
}

impl Opcode {
    pub const fn as_u32(self) -> u32 {
        self as u32
    }

    pub const fn from_u32(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Handshake),
            1 => Some(Self::Frame),
            2 => Some(Self::Close),
            3 => Some(Self::Ping),
            4 => Some(Self::Pong),
            _ => None,
        }
    }
}

/// A decoded Discord IPC frame. Unknown opcodes are preserved as raw `u32`
/// values so a future Discord addition cannot make the decoder fail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IpcFrame {
    pub opcode: u32,
    pub payload: Vec<u8>,
}

impl IpcFrame {
    /// Lossy UTF-8 view of the payload, useful for error messages.
    pub fn payload_text(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.payload)
    }

    /// Parses the payload as JSON.
    pub fn json(&self) -> Result<Value> {
        serde_json::from_slice(&self.payload).context("invalid JSON in Discord IPC frame")
    }
}

fn frame_header(opcode: u32, length: usize) -> [u8; 8] {
    let mut header = [0u8; 8];
    header[..4].copy_from_slice(&opcode.to_le_bytes());
    header[4..].copy_from_slice(&(length as u32).to_le_bytes());
    header
}

/// Encodes a frame with a raw numeric opcode.
pub fn encode_frame_raw(opcode: u32, payload: &[u8]) -> Result<Vec<u8>> {
    if payload.len() > MAX_FRAME_BYTES {
        bail!(
            "Discord IPC frame payload too large: {} bytes (max {})",
            payload.len(),
            MAX_FRAME_BYTES
        );
    }
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&frame_header(opcode, payload.len()));
    out.extend_from_slice(payload);
    Ok(out)
}

/// Encodes an IPC frame: 4-byte LE opcode, 4-byte LE payload length, payload.
pub fn encode_frame(opcode: Opcode, payload: &[u8]) -> Result<Vec<u8>> {
    encode_frame_raw(opcode.as_u32(), payload)
}

/// Serializes `value` as JSON and wraps it in an IPC frame.
pub fn encode_json_frame(opcode: Opcode, value: &Value) -> Result<Vec<u8>> {
    let payload =
        serde_json::to_vec(value).context("failed to serialize Discord IPC JSON payload")?;
    encode_frame(opcode, &payload)
}

/// Decodes the first complete frame from `bytes`; trailing bytes are ignored.
pub fn decode_frame(bytes: &[u8]) -> Result<IpcFrame> {
    if bytes.len() < 8 {
        bail!(
            "truncated Discord IPC frame header: need 8 bytes, got {}",
            bytes.len()
        );
    }
    let opcode = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let length = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    if length > MAX_FRAME_BYTES {
        bail!(
            "invalid Discord IPC frame length: {} (max {})",
            length,
            MAX_FRAME_BYTES
        );
    }
    let end = 8usize
        .checked_add(length)
        .ok_or_else(|| anyhow!("invalid Discord IPC frame length: {}", length))?;
    if bytes.len() < end {
        bail!(
            "truncated Discord IPC frame payload: expected {} bytes, got {}",
            length,
            bytes.len() - 8
        );
    }
    Ok(IpcFrame {
        opcode,
        payload: bytes[8..end].to_vec(),
    })
}

fn read_frame(stream: &mut IpcStream) -> io::Result<IpcFrame> {
    let mut header = [0u8; 8];
    stream.read_exact_with_timeout(&mut header)?;
    let opcode = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let length = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if length > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "invalid Discord IPC frame length: {} (max {})",
                length, MAX_FRAME_BYTES
            ),
        ));
    }
    let mut payload = vec![0u8; length];
    stream.read_exact_with_timeout(&mut payload)?;
    Ok(IpcFrame { opcode, payload })
}

fn write_frame(stream: &mut IpcStream, opcode: Opcode, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Discord IPC frame payload too large: {} bytes",
                payload.len()
            ),
        ));
    }
    let header = frame_header(opcode.as_u32(), payload.len());
    stream.write_all(&header)?;
    stream.write_all(payload)?;
    stream.flush()
}

fn payload_preview(payload: &[u8]) -> String {
    let text = String::from_utf8_lossy(payload);
    if text.is_empty() {
        return "<empty>".to_string();
    }
    const PREVIEW_CHARS: usize = 512;
    if text.chars().count() <= PREVIEW_CHARS {
        text.into_owned()
    } else {
        let mut out: String = text.chars().take(PREVIEW_CHARS).collect();
        out.push_str("...");
        out
    }
}

fn check_response_error(frame: &IpcFrame, what: &str) -> Result<()> {
    if frame.opcode == Opcode::Close.as_u32() {
        bail!(
            "Discord IPC rejected {}: {}",
            what,
            payload_preview(&frame.payload)
        );
    }
    if let Ok(value) = serde_json::from_slice::<Value>(&frame.payload) {
        if value.get("evt").and_then(Value::as_str) == Some("ERROR") {
            bail!(
                "Discord IPC rejected {}: {}",
                what,
                payload_preview(&frame.payload)
            );
        }
    }
    Ok(())
}

/// Writes a request frame and reads frames until a non-ping/pong response
/// arrives. Discord PING frames are answered with a PONG echoing the payload.
fn send_and_wait(stream: &mut IpcStream, opcode: Opcode, payload: &[u8]) -> Result<IpcFrame> {
    write_frame(stream, opcode, payload).context("failed to write Discord IPC frame")?;
    loop {
        let frame = read_frame(stream).context("failed to read Discord IPC frame")?;
        match Opcode::from_u32(frame.opcode) {
            Some(Opcode::Ping) => {
                write_frame(stream, Opcode::Pong, &frame.payload)
                    .context("failed to write Discord IPC pong frame")?;
            }
            Some(Opcode::Pong) => continue,
            Some(Opcode::Close) => {
                bail!(
                    "Discord IPC closed the connection: {}",
                    payload_preview(&frame.payload)
                );
            }
            _ => return Ok(frame),
        }
    }
}

// ---------------------------------------------------------------------------
// Handshake / SET_ACTIVITY payloads
// ---------------------------------------------------------------------------

/// Builds the IPC handshake payload: `{"v":1,"client_id":"..."}`.
pub fn build_handshake_payload(client_id: &str) -> Value {
    json!({
        "v": 1,
        "client_id": client_id,
    })
}

/// Builds a `SET_ACTIVITY` command. When `activity` is `None`, the payload
/// contains `"activity": null`, which clears the current presence.
pub fn build_set_activity_payload(
    pid: u32,
    activity: Option<&DiscordActivity>,
    nonce: &str,
) -> Result<Value> {
    let activity_value = match activity {
        Some(activity) => {
            serde_json::to_value(activity).context("failed to serialize Discord activity")?
        }
        None => Value::Null,
    };
    Ok(json!({
        "cmd": "SET_ACTIVITY",
        "args": {
            "pid": pid,
            "activity": activity_value,
        },
        "nonce": nonce,
    }))
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Generates a UUID-v4-shaped nonce using only `std` (time, pid and a counter).
pub fn new_nonce() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = u64::from(std::process::id());
    let a = splitmix64(nanos ^ pid.rotate_left(17) ^ count.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let b = splitmix64(a ^ count.wrapping_add(0xBF58_476D_1CE4_E5B9));
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&a.to_le_bytes());
    bytes[8..].copy_from_slice(&b.to_le_bytes());
    bytes[6] = (bytes[6] & 0x0F) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3F) | 0x80; // RFC 4122 variant
    let hex: String = bytes.iter().map(|byte| format!("{:02x}", byte)).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

// ---------------------------------------------------------------------------
// Activity model + parity builder
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscordButton {
    pub label: String,
    pub url: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscordTimestamps {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<i64>,
}

impl DiscordTimestamps {
    pub fn new(start: Option<i64>, end: Option<i64>) -> Self {
        Self { start, end }
    }

    pub fn is_empty(&self) -> bool {
        self.start.is_none() && self.end.is_none()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscordAssets {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub large_image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub large_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub small_image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub small_text: Option<String>,
}

impl DiscordAssets {
    pub fn is_empty(&self) -> bool {
        self.large_image.is_none()
            && self.large_text.is_none()
            && self.small_image.is_none()
            && self.small_text.is_none()
    }
}

fn timestamps_absent(value: &Option<DiscordTimestamps>) -> bool {
    match value {
        None => true,
        Some(timestamps) => timestamps.is_empty(),
    }
}

fn assets_absent(value: &Option<DiscordAssets>) -> bool {
    match value {
        None => true,
        Some(assets) => assets.is_empty(),
    }
}

fn default_activity_type() -> u8 {
    ACTIVITY_TYPE_LISTENING
}

/// Discord Rich Presence activity payload.
///
/// `large_image` / `small_image` are plain strings: pass a Discord asset key,
/// an `mp:...` asset, or a full URL / `mp:external/...` string already prepared
/// by the caller. The payload shape matches the old
/// `LocalDiscordRPC.updateSong` JSON:
///
/// ```json
/// {
///   "name": "Title - Artists",
///   "details": "Title",
///   "state": "Artists",
///   "type": 2,
///   "instance": false,
///   "timestamps": { "start": 0, "end": 0 },
///   "assets": { "large_image": "...", "large_text": "...", "small_image": "...", "small_text": "..." },
///   "buttons": [{ "label": "...", "url": "..." }]
/// }
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscordActivity {
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(rename = "type", default = "default_activity_type")]
    pub activity_type: u8,
    #[serde(default)]
    pub instance: bool,
    #[serde(default, skip_serializing_if = "timestamps_absent")]
    pub timestamps: Option<DiscordTimestamps>,
    #[serde(default, skip_serializing_if = "assets_absent")]
    pub assets: Option<DiscordAssets>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buttons: Vec<DiscordButton>,
    /// Client-side playback state. Discord has no `paused` field on activities;
    /// this only affects how the builder produces timestamps/text. It is never
    /// serialized to Discord.
    #[serde(skip)]
    pub paused: bool,
}

impl Default for DiscordActivity {
    fn default() -> Self {
        Self {
            name: String::new(),
            details: None,
            state: None,
            activity_type: ACTIVITY_TYPE_LISTENING,
            instance: false,
            timestamps: None,
            assets: None,
            buttons: Vec::new(),
            paused: false,
        }
    }
}

impl DiscordActivity {
    /// Starts an ergonomic activity builder.
    pub fn builder() -> DiscordActivityBuilder {
        DiscordActivityBuilder::default()
    }

    pub fn to_json_value(&self) -> Result<Value> {
        serde_json::to_value(self).context("failed to serialize Discord activity")
    }
}

/// Settings mirrored from the old Aira DataStore keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscordRpcSettings {
    pub button_one_label: String,
    pub button_one_url: String,
    pub button_one_enabled: bool,
    pub button_two_label: String,
    pub button_two_url: String,
    pub button_two_enabled: bool,
    pub small_image_url: String,
    pub paused_small_image_url: String,
    pub language: String,
}

impl Default for DiscordRpcSettings {
    fn default() -> Self {
        Self {
            button_one_label: DEFAULT_BUTTON_ONE_LABEL.to_string(),
            button_one_url: DEFAULT_BUTTON_ONE_URL.to_string(),
            button_one_enabled: true,
            button_two_label: DEFAULT_BUTTON_TWO_LABEL.to_string(),
            button_two_url: DEFAULT_BUTTON_TWO_URL.to_string(),
            button_two_enabled: true,
            small_image_url: String::new(),
            paused_small_image_url: String::new(),
            language: "en".to_string(),
        }
    }
}

#[derive(Clone, Debug)]
struct PlaybackState {
    position_ms: i64,
    duration_ms: i64,
    playback_speed: f32,
}

/// Builder that applies the old Aira formatting rules (whitespace collapsing,
/// field truncation, album filtering, localized labels, pause text, buttons,
/// playback-speed-adjusted timestamps) and produces a [`DiscordActivity`].
#[derive(Clone, Debug)]
pub struct DiscordActivityBuilder {
    title: String,
    artists: Vec<String>,
    album: Option<String>,
    large_image: Option<String>,
    small_image: Option<String>,
    large_text: Option<String>,
    small_text: Option<String>,
    name_override: Option<String>,
    details_override: Option<String>,
    state_override: Option<String>,
    buttons: Vec<DiscordButton>,
    start_time: Option<i64>,
    end_time: Option<i64>,
    paused: bool,
    instance: bool,
    activity_type: u8,
    language: String,
    now_ms: Option<i64>,
    playback: Option<PlaybackState>,
    playing_small_image: Option<String>,
    paused_small_image: Option<String>,
}

impl Default for DiscordActivityBuilder {
    fn default() -> Self {
        Self {
            title: String::new(),
            artists: Vec::new(),
            album: None,
            large_image: None,
            small_image: None,
            large_text: None,
            small_text: None,
            name_override: None,
            details_override: None,
            state_override: None,
            buttons: Vec::new(),
            start_time: None,
            end_time: None,
            paused: false,
            instance: false,
            activity_type: ACTIVITY_TYPE_LISTENING,
            language: "en".to_string(),
            now_ms: None,
            playback: None,
            playing_small_image: None,
            paused_small_image: None,
        }
    }
}

impl DiscordActivityBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    /// Adds one artist name. Names are cleaned, deduplicated and joined with
    /// `", "` in the final activity.
    pub fn artist(mut self, artist: impl Into<String>) -> Self {
        self.artists.push(artist.into());
        self
    }

    /// Replaces the artist list.
    pub fn artists<I, S>(mut self, artists: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.artists = artists
            .into_iter()
            .map(|artist| artist.as_ref().to_string())
            .collect();
        self
    }

    pub fn album(mut self, album: impl Into<String>) -> Self {
        self.album = Some(album.into());
        self
    }

    pub fn large_image(mut self, image: impl Into<String>) -> Self {
        self.large_image = Some(image.into());
        self
    }

    pub fn large_image_opt(mut self, image: Option<impl Into<String>>) -> Self {
        self.large_image = image.map(Into::into);
        self
    }

    pub fn small_image(mut self, image: impl Into<String>) -> Self {
        self.small_image = Some(image.into());
        self
    }

    pub fn small_image_opt(mut self, image: Option<impl Into<String>>) -> Self {
        self.small_image = image.map(Into::into);
        self
    }

    pub fn large_text(mut self, text: impl Into<String>) -> Self {
        self.large_text = Some(text.into());
        self
    }

    pub fn large_text_opt(mut self, text: Option<impl Into<String>>) -> Self {
        self.large_text = text.map(Into::into);
        self
    }

    pub fn small_text(mut self, text: impl Into<String>) -> Self {
        self.small_text = Some(text.into());
        self
    }

    pub fn small_text_opt(mut self, text: Option<impl Into<String>>) -> Self {
        self.small_text = text.map(Into::into);
        self
    }

    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name_override = Some(name.into());
        self
    }

    pub fn details(mut self, details: impl Into<String>) -> Self {
        self.details_override = Some(details.into());
        self
    }

    pub fn state(mut self, state: impl Into<String>) -> Self {
        self.state_override = Some(state.into());
        self
    }

    pub fn button(mut self, label: impl Into<String>, url: impl Into<String>) -> Self {
        self.buttons.push(DiscordButton {
            label: label.into(),
            url: url.into(),
        });
        self
    }

    pub fn buttons<I>(mut self, buttons: I) -> Self
    where
        I: IntoIterator<Item = DiscordButton>,
    {
        self.buttons.extend(buttons);
        self
    }

    pub fn start_timestamp(mut self, start: i64) -> Self {
        self.start_time = Some(start);
        self
    }

    pub fn end_timestamp(mut self, end: i64) -> Self {
        self.end_time = Some(end);
        self
    }

    /// Sets explicit start/end Unix timestamps in milliseconds. When
    /// [`Self::paused`] is `true`, timestamps are omitted from the payload.
    pub fn timestamps(mut self, start: i64, end: i64) -> Self {
        self.start_time = Some(start);
        self.end_time = Some(end);
        self
    }

    pub fn timestamps_opt(mut self, start: Option<i64>, end: Option<i64>) -> Self {
        self.start_time = start;
        self.end_time = end;
        self
    }

    /// Marks the presence as paused. Paused activities omit timestamps and use
    /// the paused label/image; when playback info is present they also show the
    /// localized pause time (`On pause 1:05 / 3:00`).
    pub fn paused(mut self, paused: bool) -> Self {
        self.paused = paused;
        self
    }

    /// Sets Discord's `instance` flag (default `false`).
    pub fn instance(mut self, instance: bool) -> Self {
        self.instance = instance;
        self
    }

    /// Sets the Discord activity type (default [`ACTIVITY_TYPE_LISTENING`] = 2).
    pub fn activity_type(mut self, activity_type: u8) -> Self {
        self.activity_type = activity_type;
        self
    }

    pub fn language(mut self, language: impl Into<String>) -> Self {
        self.language = language.into();
        self
    }

    /// Overrides "now" for deterministic timestamp calculation (Unix ms).
    pub fn now_ms(mut self, now_ms: i64) -> Self {
        self.now_ms = Some(now_ms);
        self
    }

    /// Supplies playback progress so the builder can compute Discord
    /// timestamps (`start = now - position / speed`,
    /// `end = now + remaining / speed`) and the old pause label text.
    ///
    /// Combine with [`Self::paused`] to represent a paused player. Without this
    /// method only explicit timestamps/images/texts are used (apart from the
    /// localized small status label).
    pub fn playback(mut self, position_ms: i64, duration_ms: i64, playback_speed: f32) -> Self {
        self.playback = Some(PlaybackState {
            position_ms,
            duration_ms,
            playback_speed,
        });
        self
    }

    /// Applies old Aira button/language settings. `{videoId}` placeholders in
    /// button URLs are replaced with `video_id`. Non-empty small-image settings
    /// override the default playing/paused images used by the playback helper.
    pub fn settings(mut self, settings: &DiscordRpcSettings, video_id: &str) -> Self {
        self.language = settings.language.clone();
        let playing_small = settings.small_image_url.trim();
        if !playing_small.is_empty() {
            self.playing_small_image = Some(playing_small.to_string());
        }
        let paused_small = settings.paused_small_image_url.trim();
        if !paused_small.is_empty() {
            self.paused_small_image = Some(paused_small.to_string());
        }
        if settings.button_one_enabled {
            self.buttons.push(DiscordButton {
                label: settings.button_one_label.clone(),
                url: settings.button_one_url.replace("{videoId}", video_id),
            });
        }
        if settings.button_two_enabled {
            self.buttons.push(DiscordButton {
                label: settings.button_two_label.clone(),
                url: settings.button_two_url.replace("{videoId}", video_id),
            });
        }
        self
    }

    /// Builds the final activity with old-Aira formatting rules applied.
    pub fn build(self) -> DiscordActivity {
        let title = rpc_clean(&self.title);
        let artists = rpc_artists(self.artists.iter().map(String::as_str));
        let album = self
            .album
            .as_deref()
            .and_then(|album| clean_album(album, &title, &artists));

        let track_and_artists = match (title.is_empty(), artists.is_empty()) {
            (false, false) => format!("{} - {}", title, artists),
            (false, true) => title.clone(),
            (true, false) => artists.clone(),
            (true, true) => String::new(),
        };
        let name = self.name_override.unwrap_or_else(|| {
            rpc_field(if track_and_artists.is_empty() {
                "Aira"
            } else {
                &track_and_artists
            })
        });
        let details = self.details_override.or_else(|| {
            if title.is_empty() {
                None
            } else {
                Some(rpc_field(&single_char(&trim_chars(&title, 40))))
            }
        });
        let state = self.state_override.or_else(|| {
            if artists.is_empty() {
                None
            } else {
                Some(rpc_field(&single_char(&trim_chars(&artists, 40))))
            }
        });

        let ru = self.language.to_lowercase().starts_with("ru");
        let playing_label = if ru {
            "Проигрывается"
        } else {
            "Playing"
        };
        let paused_label = if ru { "На паузе" } else { "On pause" };

        let now_ms = self.now_ms.unwrap_or_else(now_unix_ms);
        let mut computed_start = None;
        let mut computed_end = None;
        let mut pause_text: Option<String> = None;
        let mut default_small_image: Option<String> = None;

        if let Some(playback) = &self.playback {
            let speed = if playback.playback_speed.is_finite() && playback.playback_speed > 0.0 {
                f64::from(playback.playback_speed)
            } else {
                1.0
            };
            let duration = playback.duration_ms.max(0);
            let raw_position = playback.position_ms.max(0);
            let safe_position = if duration > 0 {
                raw_position.min(duration)
            } else {
                raw_position
            };
            let adjusted_position = (safe_position as f64 / speed).trunc() as i64;
            let adjusted_remaining = ((duration - safe_position) as f64 / speed).trunc() as i64;
            if !self.paused && duration > 0 {
                computed_start = Some(now_ms - adjusted_position);
                computed_end = Some(now_ms + adjusted_remaining);
            }
            if self.paused && safe_position > 0 && duration > 0 {
                let text = format!(
                    "{} {} / {}",
                    paused_label,
                    format_duration_ms(safe_position),
                    format_duration_ms(duration)
                );
                pause_text = Some(text.chars().take(RPC_FIELD_MAX).collect());
            }
            default_small_image = Some(if self.paused {
                self.paused_small_image
                    .clone()
                    .unwrap_or_else(|| DEFAULT_PAUSED_IMAGE.to_string())
            } else {
                self.playing_small_image
                    .clone()
                    .unwrap_or_else(|| DEFAULT_PLAYING_IMAGE.to_string())
            });
        }

        let (start, end) = if self.paused {
            (None, None)
        } else {
            (
                self.start_time.or(computed_start),
                self.end_time.or(computed_end),
            )
        };
        let timestamps = if start.is_some() || end.is_some() {
            Some(DiscordTimestamps::new(start, end))
        } else {
            None
        };

        let album_line = album
            .as_deref()
            .map(|album| single_char(&trim_chars(album, 25)));
        let large_text = match self.large_text {
            Some(text) if !text.trim().is_empty() => Some(text),
            Some(_) => None,
            None => {
                if self.paused {
                    pause_text.clone().or(album_line)
                } else {
                    album_line
                }
            }
        };

        let default_small_text = if self.paused {
            pause_text
                .clone()
                .unwrap_or_else(|| paused_label.to_string())
        } else {
            playing_label.to_string()
        };
        let small_text = match self.small_text {
            Some(text) if !text.trim().is_empty() => Some(text),
            Some(_) => None,
            None => Some(default_small_text),
        };

        let large_image = self.large_image.filter(|image| !image.trim().is_empty());
        let small_image = self
            .small_image
            .filter(|image| !image.trim().is_empty())
            .or(default_small_image);

        let assets = DiscordAssets {
            large_image,
            large_text,
            small_image,
            small_text,
        };
        let assets = if assets.is_empty() {
            None
        } else {
            Some(assets)
        };

        let mut buttons = Vec::new();
        for button in self.buttons {
            if buttons.len() >= MAX_BUTTONS {
                break;
            }
            let label = take_chars(button.label.trim(), RPC_BUTTON_LABEL_MAX);
            let url = button.url.trim().to_string();
            if label.is_empty() || url.is_empty() {
                continue;
            }
            buttons.push(DiscordButton { label, url });
        }

        DiscordActivity {
            name,
            details,
            state,
            activity_type: self.activity_type,
            instance: self.instance,
            timestamps,
            assets,
            buttons,
            paused: self.paused,
        }
    }
}

// ---------------------------------------------------------------------------
// Old-Aira formatting helpers
// ---------------------------------------------------------------------------

fn rpc_clean(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn take_chars(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn trim_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        value.to_string()
    } else {
        let mut out = take_chars(value, max_chars);
        out.push_str("...");
        out
    }
}

fn single_char(value: &str) -> String {
    if value.chars().count() == 1 {
        format!("\"{}\"", value)
    } else {
        value.to_string()
    }
}

fn rpc_field(value: &str) -> String {
    let cleaned = rpc_clean(value);
    let limited = if cleaned.chars().count() > RPC_FIELD_MAX {
        let mut truncated = take_chars(&cleaned, RPC_FIELD_MAX - 1);
        let trimmed_len = truncated.trim_end().len();
        truncated.truncate(trimmed_len);
        truncated.push('\u{2026}');
        truncated
    } else {
        cleaned
    };
    if limited.chars().count() == 1 {
        format!("{}\u{2800}", limited)
    } else {
        limited
    }
}

fn looks_like_counter(value: &str) -> bool {
    let lower = value.to_lowercase();
    let Some(first_digit) = lower
        .char_indices()
        .find(|(_, ch)| ch.is_ascii_digit())
        .map(|(index, _)| index)
    else {
        return false;
    };
    let rest = &lower[first_digit..];
    const KEYWORDS: &[&str] = &[
        "view",
        "play",
        "listen",
        "subscriber",
        "просмотр",
        "прослушив",
        "подписчик",
    ];
    KEYWORDS.iter().any(|keyword| rest.contains(keyword))
}

fn rpc_artists<I, S>(artists: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut seen: Vec<String> = Vec::new();
    let mut result: Vec<String> = Vec::new();
    for artist in artists {
        let cleaned = rpc_clean(artist.as_ref());
        if cleaned.is_empty() || looks_like_counter(&cleaned) {
            continue;
        }
        let lower = cleaned.to_lowercase();
        if seen.iter().any(|existing| existing == &lower) {
            continue;
        }
        seen.push(lower);
        result.push(cleaned);
    }
    result.join(", ")
}

fn clean_album(album: &str, title: &str, artists: &str) -> Option<String> {
    let cleaned = rpc_clean(album);
    if cleaned.is_empty() {
        return None;
    }
    let lower = cleaned.to_lowercase();
    if lower == "album" || lower == title.to_lowercase() || lower == artists.to_lowercase() {
        return None;
    }
    Some(cleaned)
}

fn format_duration_ms(ms: i64) -> String {
    let total_seconds = ms.max(0) / 1000;
    let minutes = total_seconds / 60;
    let seconds = total_seconds % 60;
    format!("{}:{:02}", minutes, seconds)
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// IPC endpoints
// ---------------------------------------------------------------------------

#[cfg(windows)]
type IpcStreamInner = std::fs::File;
#[cfg(unix)]
type IpcStreamInner = std::os::unix::net::UnixStream;
#[cfg(not(any(windows, unix)))]
compile_error!("Discord IPC is supported only on Windows and Unix targets");

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn PeekNamedPipe(
        h_named_pipe: *mut std::ffi::c_void,
        lp_buffer: *mut std::ffi::c_void,
        n_buffer_size: u32,
        lp_bytes_read: *mut u32,
        lp_total_bytes_avail: *mut u32,
        lp_bytes_left_this_message: *mut u32,
    ) -> i32;
}

struct IpcStream {
    inner: IpcStreamInner,
    #[cfg_attr(not(windows), allow(dead_code))]
    timeout: Duration,
}

impl IpcStream {
    #[cfg(not(windows))]
    fn read_exact_with_timeout(&mut self, buf: &mut [u8]) -> io::Result<()> {
        self.inner.read_exact(buf)
    }

    /// Reads exactly `buf.len()` bytes while enforcing the IPC timeout.
    ///
    /// Windows named-pipe reads have no native timeout through `std::fs::File`;
    /// poll `PeekNamedPipe` before each read so a stale/hung Discord pipe cannot
    /// block the caller (usually the UI thread) indefinitely.
    #[cfg(windows)]
    fn read_exact_with_timeout(&mut self, mut buf: &mut [u8]) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use std::time::Instant;

        let handle = self.inner.as_raw_handle() as *mut std::ffi::c_void;
        let deadline = if self.timeout.is_zero() {
            None
        } else {
            Some(Instant::now() + self.timeout)
        };
        while !buf.is_empty() {
            let available = unsafe {
                let mut available: u32 = 0;
                let ok = PeekNamedPipe(
                    handle,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    &mut available,
                    std::ptr::null_mut(),
                );
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                available
            };
            if available == 0 {
                if let Some(deadline) = deadline {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "Discord IPC read timed out",
                        ));
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            let limit = buf.len().min(available as usize);
            let read = self.inner.read(&mut buf[..limit])?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Discord IPC pipe closed",
                ));
            }
            buf = &mut buf[read..];
        }
        Ok(())
    }
}

impl Read for IpcStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for IpcStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(unix)]
fn unix_uid() -> Option<u32> {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(first) = rest.split_whitespace().next() {
                    if let Ok(uid) = first.parse::<u32>() {
                        return Some(uid);
                    }
                }
            }
        }
    }
    if let Ok(uid) = std::env::var("UID") {
        if let Ok(parsed) = uid.parse::<u32>() {
            return Some(parsed);
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(metadata) = std::fs::metadata("/proc/self") {
            return Some(metadata.uid());
        }
    }
    None
}

/// Returns the ordered list of Discord IPC endpoints to try.
///
/// * Windows: `\\.\pipe\discord-ipc-0` through `\\.\pipe\discord-ipc-9`.
/// * Unix: sockets in `$XDG_RUNTIME_DIR`, `/run/user/<uid>`, `$TMPDIR`, `$TMP`,
///   `$TEMP` and `/tmp` (plus the Flatpak/Snap subdirectories used by the old
///   client).
pub fn ipc_candidate_paths() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        (0..10)
            .map(|index| PathBuf::from(format!(r"\\.\pipe\discord-ipc-{}", index)))
            .collect()
    }

    #[cfg(unix)]
    {
        let mut bases: Vec<PathBuf> = Vec::new();
        let mut push_base = |base: PathBuf| {
            if !base.as_os_str().is_empty() && !bases.contains(&base) {
                bases.push(base);
            }
        };
        if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
            push_base(PathBuf::from(dir));
        }
        if let Some(uid) = unix_uid() {
            push_base(PathBuf::from(format!("/run/user/{}", uid)));
        }
        for var in ["TMPDIR", "TMP", "TEMP"] {
            if let Ok(dir) = std::env::var(var) {
                push_base(PathBuf::from(dir));
            }
        }
        push_base(PathBuf::from("/tmp"));

        let mut paths: Vec<PathBuf> = Vec::new();
        let mut push_path = |path: PathBuf| {
            if !paths.contains(&path) {
                paths.push(path);
            }
        };

        // Primary endpoints first.
        for base in &bases {
            for index in 0..10 {
                push_path(base.join(format!("discord-ipc-{}", index)));
            }
        }
        // Flatpak / Snap nested runtime directories (old LocalDiscordRPC).
        for base in &bases {
            for sub in [
                Path::new("app").join("com.discordapp.Discord"),
                PathBuf::from("snap.discord"),
                Path::new(".flatpak")
                    .join("com.discordapp.Discord")
                    .join("xdg-run"),
            ] {
                for index in 0..10 {
                    push_path(base.join(&sub).join(format!("discord-ipc-{}", index)));
                }
            }
        }
        paths
    }
}

#[cfg(windows)]
fn open_stream(path: &Path, timeout: Duration) -> Result<IpcStream> {
    use std::fs::OpenOptions;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("failed to open Discord IPC pipe {}", path.display()))?;
    Ok(IpcStream {
        inner: file,
        timeout,
    })
}

#[cfg(unix)]
fn open_stream(path: &Path, timeout: Duration) -> Result<IpcStream> {
    use std::os::unix::net::UnixStream;
    let stream = UnixStream::connect(path)
        .with_context(|| format!("failed to connect to Discord IPC socket {}", path.display()))?;
    if !timeout.is_zero() {
        stream
            .set_read_timeout(Some(timeout))
            .context("failed to set Discord IPC read timeout")?;
        stream
            .set_write_timeout(Some(timeout))
            .context("failed to set Discord IPC write timeout")?;
    }
    Ok(IpcStream {
        inner: stream,
        timeout,
    })
}

fn perform_handshake(stream: &mut IpcStream, client_id: &str, path: &Path) -> Result<()> {
    let payload = serde_json::to_vec(&build_handshake_payload(client_id))
        .context("failed to serialize Discord IPC handshake")?;
    let response = send_and_wait(stream, Opcode::Handshake, &payload)
        .with_context(|| format!("Discord IPC handshake failed on {}", path.display()))?;
    check_response_error(&response, "handshake")
        .with_context(|| format!("Discord IPC handshake rejected on {}", path.display()))?;
    Ok(())
}

fn connect_stream(client_id: &str, timeout: Duration) -> Result<IpcStream> {
    let paths = ipc_candidate_paths();
    let mut last_error: Option<anyhow::Error> = None;
    for path in &paths {
        let attempt = open_stream(path, timeout).and_then(|mut stream| {
            perform_handshake(&mut stream, client_id, path)?;
            Ok(stream)
        });
        match attempt {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    match last_error {
        Some(error) => Err(error.context(format!(
            "Discord IPC is not available (is Discord desktop running?); tried {} endpoint(s)",
            paths.len()
        ))),
        None => Err(anyhow!(
            "Discord IPC is not available (is Discord desktop running?)"
        )),
    }
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Synchronous local Discord IPC client with single-retry auto reconnect.
///
/// Never panics when Discord is not running: [`DiscordRpc::connect`] returns an
/// error, and [`DiscordRpc::set_activity`] / [`DiscordRpc::clear_activity`]
/// return errors while leaving the client disconnected and ready for another
/// [`DiscordRpc::try_reconnect`] attempt.
pub struct DiscordRpc {
    client_id: String,
    timeout: Duration,
    stream: Option<IpcStream>,
}

impl DiscordRpc {
    /// Connects to the first available local Discord IPC endpoint and performs
    /// the v1 handshake.
    pub fn connect(client_id: impl Into<String>) -> Result<Self> {
        Self::connect_with_timeout(client_id, DEFAULT_REQUEST_TIMEOUT)
    }

    /// Same as [`Self::connect`] with an explicit socket operation timeout
    /// (enforced on Unix sockets; see module notes about Windows named pipes).
    pub fn connect_with_timeout(client_id: impl Into<String>, timeout: Duration) -> Result<Self> {
        let client_id = client_id.into();
        if client_id.trim().is_empty() {
            bail!("Discord client id must not be empty");
        }
        let stream = connect_stream(&client_id, timeout)?;
        Ok(Self {
            client_id,
            timeout,
            stream: Some(stream),
        })
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    pub fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    /// Drops any existing connection and attempts a fresh connect + handshake.
    pub fn try_reconnect(&mut self) -> Result<()> {
        self.stream = None;
        let stream = connect_stream(&self.client_id, self.timeout)?;
        self.stream = Some(stream);
        Ok(())
    }

    /// Sends a `SET_ACTIVITY` frame with the given activity.
    ///
    /// If the connection is missing or the request fails with an IO error, the
    /// client attempts one reconnect and retries, mirroring the old
    /// `LocalDiscordRPC.sendActivityWithReconnect`. On failure the broken
    /// connection is dropped and the error is returned.
    pub fn set_activity(&mut self, activity: &DiscordActivity) -> Result<()> {
        self.send_activity_with_reconnect(Some(activity))
    }

    /// Clears the activity by sending `SET_ACTIVITY` with `"activity": null`.
    ///
    /// If the client is not connected this is a no-op returning `Ok(())`,
    /// matching the old `LocalDiscordRPC.clearActivity` early return.
    pub fn clear_activity(&mut self) -> Result<()> {
        if self.stream.is_none() {
            return Ok(());
        }
        self.send_activity_with_reconnect(None)
    }

    /// Closes the IPC connection. Discord clears the presence for the closed
    /// pipe/socket; no network I/O is performed here.
    pub fn close(&mut self) {
        self.stream = None;
    }

    /// Best-effort clear + close, useful when disabling Rich Presence.
    pub fn shutdown(&mut self) {
        let _ = self.clear_activity();
        self.close();
    }

    fn send_activity_with_reconnect(&mut self, activity: Option<&DiscordActivity>) -> Result<()> {
        if self.stream.is_none() {
            self.try_reconnect()?;
        }
        let first_error = match self.send_activity_once(activity) {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        // Discord may have restarted between updates: reconnect once.
        self.stream = None;
        if let Err(reconnect_error) = self.try_reconnect() {
            return Err(reconnect_error.context(format!(
                "Discord IPC reconnect failed after update error: {:#}",
                first_error
            )));
        }
        match self.send_activity_once(activity) {
            Ok(()) => Ok(()),
            Err(second_error) => {
                self.stream = None;
                Err(second_error.context(format!(
                    "Discord IPC update failed after reconnect (first error: {:#})",
                    first_error
                )))
            }
        }
    }

    fn send_activity_once(&mut self, activity: Option<&DiscordActivity>) -> Result<()> {
        let nonce = new_nonce();
        let payload = build_set_activity_payload(std::process::id(), activity, &nonce)?;
        let bytes =
            serde_json::to_vec(&payload).context("failed to serialize SET_ACTIVITY payload")?;
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| anyhow!("Discord IPC is not connected"))?;
        let response = send_and_wait(stream, Opcode::Frame, &bytes)?;
        check_response_error(&response, "SET_ACTIVITY")
    }
}

impl Drop for DiscordRpc {
    fn drop(&mut self) {
        self.close();
    }
}

/// Simple exponential reconnect helper for hosts that poll Discord availability
/// on a timer. The host decides when to sleep and calls [`DiscordRpc::try_reconnect`].
#[derive(Clone, Debug)]
pub struct ReconnectBackoff {
    initial: Duration,
    max: Duration,
    next: Duration,
}

impl ReconnectBackoff {
    pub fn new(initial: Duration, max: Duration) -> Self {
        let initial = if initial.is_zero() {
            Duration::from_millis(1)
        } else {
            initial
        };
        let max = if max < initial { initial } else { max };
        Self {
            initial,
            max,
            next: initial,
        }
    }

    /// Returns the current delay and doubles it for the next call (capped).
    pub fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = self.next.saturating_mul(2).min(self.max);
        delay
    }

    pub fn peek(&self) -> Duration {
        self.next
    }

    pub fn reset(&mut self) {
        self.next = self.initial;
    }
}

impl Default for ReconnectBackoff {
    fn default() -> Self {
        Self::new(Duration::from_secs(1), Duration::from_secs(30))
    }
}

// ---------------------------------------------------------------------------
// Tests (no real Discord required)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opcode_roundtrip() {
        for opcode in [
            Opcode::Handshake,
            Opcode::Frame,
            Opcode::Close,
            Opcode::Ping,
            Opcode::Pong,
        ] {
            assert_eq!(Opcode::from_u32(opcode.as_u32()), Some(opcode));
        }
        assert_eq!(Opcode::from_u32(99), None);
        assert_eq!(Opcode::Handshake.as_u32(), 0);
        assert_eq!(Opcode::Frame.as_u32(), 1);
        assert_eq!(Opcode::Close.as_u32(), 2);
        assert_eq!(Opcode::Ping.as_u32(), 3);
        assert_eq!(Opcode::Pong.as_u32(), 4);
    }

    #[test]
    fn frame_encode_header_is_little_endian() {
        let payload = br#"{"cmd":"SET_ACTIVITY"}"#;
        let bytes = encode_frame(Opcode::Frame, payload).unwrap();
        assert_eq!(&bytes[..4], &[1, 0, 0, 0]);
        assert_eq!(&bytes[4..8], &(payload.len() as u32).to_le_bytes());
        assert_eq!(&bytes[8..], &payload[..]);
    }

    #[test]
    fn frame_encode_decode_roundtrip() {
        let payload = br#"{"v":1,"client_id":"1584959540867239958"}"#[..].to_vec();
        let encoded = encode_frame(Opcode::Handshake, &payload).unwrap();
        let decoded = decode_frame(&encoded).unwrap();
        assert_eq!(
            decoded,
            IpcFrame {
                opcode: Opcode::Handshake.as_u32(),
                payload,
            }
        );
        assert_eq!(decoded.json().unwrap()["v"], 1);
    }

    #[test]
    fn json_frame_roundtrip_and_ping_pong_zero_length() {
        let handshake = build_handshake_payload("123456");
        let encoded = encode_json_frame(Opcode::Handshake, &handshake).unwrap();
        let decoded = decode_frame(&encoded).unwrap();
        assert_eq!(decoded.opcode, 0);
        assert_eq!(decoded.json().unwrap(), handshake);

        let pong = encode_frame(Opcode::Pong, &[]).unwrap();
        assert_eq!(pong, vec![4, 0, 0, 0, 0, 0, 0, 0]);
        let decoded = decode_frame(&pong).unwrap();
        assert_eq!(decoded.opcode, 4);
        assert!(decoded.payload.is_empty());
    }

    #[test]
    fn decode_frame_rejects_truncated_and_oversized_frames() {
        assert!(decode_frame(&[]).is_err());
        assert!(decode_frame(&[1, 0, 0, 0, 2, 0, 0]).is_err()); // short header
        assert!(decode_frame(&[1, 0, 0, 0, 5, 0, 0, 0, b'a']).is_err()); // short payload
        let oversized_header = [1, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0x7F];
        assert!(decode_frame(&oversized_header).is_err());
        assert!(encode_frame(Opcode::Frame, &vec![0u8; MAX_FRAME_BYTES + 1]).is_err());
        assert!(encode_frame(Opcode::Frame, &vec![0u8; MAX_FRAME_BYTES]).is_ok());
    }

    #[test]
    fn handshake_payload_shape() {
        let payload = build_handshake_payload("1584959540867239958");
        assert_eq!(payload, json!({"v": 1, "client_id": "1584959540867239958"}));
    }

    #[test]
    fn set_activity_and_clear_payloads() {
        let activity = DiscordActivity::builder()
            .title("Song")
            .artists(["Artist"])
            .build();
        let set = build_set_activity_payload(4242, Some(&activity), "nonce-1").unwrap();
        assert_eq!(set["cmd"], "SET_ACTIVITY");
        assert_eq!(set["args"]["pid"], 4242);
        assert_eq!(set["args"]["activity"]["name"], "Song - Artist");
        assert_eq!(set["nonce"], "nonce-1");

        let clear = build_set_activity_payload(4242, None, "nonce-2").unwrap();
        assert_eq!(clear["cmd"], "SET_ACTIVITY");
        assert_eq!(clear["args"]["pid"], 4242);
        assert!(clear["args"].get("activity").is_some());
        assert!(clear["args"]["activity"].is_null());
        assert_eq!(clear["nonce"], "nonce-2");
    }

    #[test]
    fn activity_json_serialization_matches_old_payload() {
        let activity = DiscordActivity::builder()
            .title("  Song   Title ")
            .artists(["Artist One", "artist one", "Artist Two", "1.2M views"])
            .album("Album Name")
            .now_ms(1_700_000_000_000)
            .playback(30_000, 120_000, 1.0)
            .large_image("mp:external/abc/https/example.com/art.jpg")
            .large_text("Custom album")
            .small_image("mp:external/def/https/example.com/playing.png")
            .small_text("Playing custom")
            .button("Listen on Aira", "https://music.youtube.com/watch?v=abc")
            .button("Visit Aira", "https://github.com/Nicoap/Aira")
            .button("Third ignored", "https://example.com/third")
            .instance(false)
            .build();

        assert!(!activity.paused);
        let value = serde_json::to_value(&activity).unwrap();
        assert_eq!(value["name"], "Song Title - Artist One, Artist Two");
        assert_eq!(value["details"], "Song Title");
        assert_eq!(value["state"], "Artist One, Artist Two");
        assert_eq!(value["type"], 2);
        assert_eq!(value["instance"], false);
        assert_eq!(value["timestamps"]["start"], 1_699_999_970_000i64);
        assert_eq!(value["timestamps"]["end"], 1_700_000_090_000i64);
        assert_eq!(
            value["assets"]["large_image"],
            "mp:external/abc/https/example.com/art.jpg"
        );
        assert_eq!(value["assets"]["large_text"], "Custom album");
        assert_eq!(
            value["assets"]["small_image"],
            "mp:external/def/https/example.com/playing.png"
        );
        assert_eq!(value["assets"]["small_text"], "Playing custom");
        assert_eq!(value["buttons"].as_array().unwrap().len(), 2);
        assert_eq!(value["buttons"][0]["label"], "Listen on Aira");
        assert_eq!(
            value["buttons"][0]["url"],
            "https://music.youtube.com/watch?v=abc"
        );
        assert_eq!(value["buttons"][1]["label"], "Visit Aira");
        assert!(value.get("paused").is_none());
    }

    #[test]
    fn paused_activity_omits_timestamps_and_uses_pause_text() {
        let paused = DiscordActivity::builder()
            .title("Song")
            .artists(["Artist"])
            .album("Album")
            .now_ms(1_000)
            .playback(65_000, 180_000, 1.0)
            .paused(true)
            .build();

        assert!(paused.paused);
        let value = serde_json::to_value(&paused).unwrap();
        assert!(value.get("timestamps").is_none());
        assert!(value.get("paused").is_none());
        assert_eq!(value["assets"]["small_image"], DEFAULT_PAUSED_IMAGE);
        assert_eq!(value["assets"]["small_text"], "On pause 1:05 / 3:00");
        assert_eq!(value["assets"]["large_text"], "On pause 1:05 / 3:00");
    }

    #[test]
    fn paused_activity_localizes_labels_and_uses_album_text_without_progress() {
        let paused = DiscordActivity::builder()
            .title("Song")
            .artists(["Artist"])
            .album("Album Name")
            .language("ru-RU")
            .paused(true)
            .build();
        let value = serde_json::to_value(&paused).unwrap();
        assert!(value.get("timestamps").is_none());
        assert_eq!(value["assets"]["small_text"], "На паузе");
        assert_eq!(value["assets"]["large_text"], "Album Name");

        let paused_with_progress = DiscordActivity::builder()
            .title("Song")
            .artists(["Artist"])
            .language("ru")
            .now_ms(0)
            .playback(5_000, 10_000, 1.0)
            .paused(true)
            .build();
        let value = serde_json::to_value(&paused_with_progress).unwrap();
        assert_eq!(value["assets"]["small_text"], "На паузе 0:05 / 0:10");

        let playing_ru = DiscordActivity::builder()
            .title("Song")
            .artists(["Artist"])
            .language("ru")
            .paused(false)
            .build();
        let value = serde_json::to_value(&playing_ru).unwrap();
        assert_eq!(value["assets"]["small_text"], "Проигрывается");
    }

    #[test]
    fn playback_speed_adjusts_timestamps_and_invalid_speed_falls_back() {
        let activity = DiscordActivity::builder()
            .title("Song")
            .artists(["Artist"])
            .now_ms(1_000_000)
            .playback(10_000, 100_000, 2.0)
            .build();
        let value = serde_json::to_value(&activity).unwrap();
        assert_eq!(value["timestamps"]["start"], 995_000);
        assert_eq!(value["timestamps"]["end"], 1_045_000);
        assert_eq!(value["assets"]["small_image"], DEFAULT_PLAYING_IMAGE);
        assert_eq!(value["assets"]["small_text"], "Playing");

        let invalid_speed = DiscordActivity::builder()
            .title("Song")
            .artists(["Artist"])
            .now_ms(1_000_000)
            .playback(10_000, 100_000, 0.0)
            .build();
        let value = serde_json::to_value(&invalid_speed).unwrap();
        assert_eq!(value["timestamps"]["start"], 990_000);
        assert_eq!(value["timestamps"]["end"], 1_090_000);
    }

    #[test]
    fn formatting_rules_pad_short_fields_filter_album_and_truncate() {
        let activity = DiscordActivity::builder()
            .title("A")
            .artists(["B"])
            .album("Album")
            .build();
        let value = serde_json::to_value(&activity).unwrap();
        assert_eq!(value["name"], "A - B");
        assert_eq!(value["details"], "\"A\"");
        assert_eq!(value["state"], "\"B\"");
        assert!(value["assets"].get("large_text").is_none()); // "Album" is ignored

        let single = DiscordActivity::builder().title("A").build();
        let value = serde_json::to_value(&single).unwrap();
        assert_eq!(value["name"], "A\u{2800}");
        assert!(value.get("state").is_none());

        let empty = DiscordActivity::builder().build();
        let value = serde_json::to_value(&empty).unwrap();
        assert_eq!(value["name"], "Aira");

        let long_title = "x".repeat(200);
        let long = DiscordActivity::builder().title(&long_title).build();
        let value = serde_json::to_value(&long).unwrap();
        assert_eq!(
            value["name"].as_str().unwrap().chars().count(),
            RPC_FIELD_MAX
        );
        assert!(value["name"].as_str().unwrap().ends_with('\u{2026}'));
        assert_eq!(value["details"].as_str().unwrap().chars().count(), 43); // 40 + "..."

        let album_same_as_title = DiscordActivity::builder()
            .title("Same")
            .artists(["Artist"])
            .album("same")
            .build();
        let value = serde_json::to_value(&album_same_as_title).unwrap();
        assert!(value["assets"].get("large_text").is_none());
    }

    #[test]
    fn buttons_are_filtered_truncated_and_limited() {
        let activity = DiscordActivity::builder()
            .title("Song")
            .artists(["Artist"])
            .button("   ", "https://example.com/blank-label")
            .button("x".repeat(50), " https://example.com/one ")
            .button("Second", "https://example.com/two")
            .button("Third", "https://example.com/three")
            .build();
        let value = serde_json::to_value(&activity).unwrap();
        let buttons = value["buttons"].as_array().unwrap();
        assert_eq!(buttons.len(), 2);
        assert_eq!(buttons[0]["label"].as_str().unwrap().chars().count(), 32);
        assert_eq!(buttons[0]["url"], "https://example.com/one");
        assert_eq!(buttons[1]["label"], "Second");
    }

    #[test]
    fn settings_apply_default_buttons_and_video_id() {
        let settings = DiscordRpcSettings::default();
        let activity = DiscordActivity::builder()
            .title("Song")
            .artists(["Artist"])
            .now_ms(10_000)
            .playback(0, 1_000, 1.0)
            .settings(&settings, "dQw4w9WgXcQ")
            .build();
        let value = serde_json::to_value(&activity).unwrap();
        assert_eq!(value["buttons"][0]["label"], "Listen on Aira");
        assert_eq!(
            value["buttons"][0]["url"],
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ"
        );
        assert_eq!(value["buttons"][1]["label"], "Visit Aira");
        assert_eq!(value["buttons"][1]["url"], "https://github.com/Nicoap/Aira");
        assert_eq!(value["assets"]["small_image"], DEFAULT_PLAYING_IMAGE);

        let mut custom = DiscordRpcSettings::default();
        custom.button_two_enabled = false;
        custom.small_image_url = "mp:external/custom.png".to_string();
        let activity = DiscordActivity::builder()
            .title("Song")
            .artists(["Artist"])
            .playback(0, 1_000, 1.0)
            .settings(&custom, "abc")
            .build();
        let value = serde_json::to_value(&activity).unwrap();
        assert_eq!(value["buttons"].as_array().unwrap().len(), 1);
        assert_eq!(value["assets"]["small_image"], "mp:external/custom.png");
    }

    #[test]
    fn explicit_timestamps_and_instance_flag() {
        let activity = DiscordActivity::builder()
            .title("Song")
            .artists(["Artist"])
            .timestamps(100, 200)
            .instance(true)
            .activity_type(ACTIVITY_TYPE_WATCHING)
            .build();
        let value = serde_json::to_value(&activity).unwrap();
        assert_eq!(value["timestamps"]["start"], 100);
        assert_eq!(value["timestamps"]["end"], 200);
        assert_eq!(value["instance"], true);
        assert_eq!(value["type"], 3);

        let paused = activity.clone();
        let mut paused = paused;
        paused.paused = true; // direct struct field
        let value = serde_json::to_value(&paused).unwrap();
        // Direct struct mutation bypasses the builder, so explicit timestamps
        // remain; the builder is what suppresses them while paused.
        assert_eq!(value["timestamps"]["start"], 100);
    }

    #[test]
    fn nonce_format_is_uuid_v4_like_and_unique() {
        let first = new_nonce();
        let second = new_nonce();
        assert_eq!(first.len(), 36);
        assert_ne!(first, second);
        let parts: Vec<&str> = first.split('-').collect();
        assert_eq!(
            parts.iter().map(|part| part.len()).collect::<Vec<_>>(),
            vec![8, 4, 4, 4, 12]
        );
        assert_eq!(parts[2].chars().next(), Some('4'));
        assert!(matches!(
            parts[3].chars().next(),
            Some('8' | '9' | 'a' | 'b')
        ));
        assert!(first.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '-'));
    }

    #[test]
    fn reconnect_backoff_doubles_and_resets() {
        let mut backoff = ReconnectBackoff::new(Duration::from_millis(500), Duration::from_secs(2));
        assert_eq!(backoff.next_delay(), Duration::from_millis(500));
        assert_eq!(backoff.next_delay(), Duration::from_secs(1));
        assert_eq!(backoff.next_delay(), Duration::from_secs(2));
        assert_eq!(backoff.next_delay(), Duration::from_secs(2));
        backoff.reset();
        assert_eq!(backoff.peek(), Duration::from_millis(500));
    }

    #[test]
    fn connect_returns_error_without_panicking_when_discord_is_absent() {
        // Use an empty client id to avoid depending on whether a real Discord
        // client happens to be running in the test environment.
        let result = DiscordRpc::connect("   ");
        assert!(result.is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_ipc_paths_cover_named_pipes_zero_to_nine() {
        let paths = ipc_candidate_paths();
        assert_eq!(paths.len(), 10);
        for index in 0..10 {
            assert_eq!(
                paths[index],
                PathBuf::from(format!(r"\\.\pipe\discord-ipc-{}", index))
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_ipc_paths_include_standard_fallbacks() {
        let paths = ipc_candidate_paths();
        assert!(paths.contains(&PathBuf::from("/tmp/discord-ipc-0")));
        assert!(paths.contains(&PathBuf::from("/tmp/discord-ipc-9")));
        assert!(paths.iter().all(|path| path
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name.starts_with("discord-ipc-"))
            .unwrap_or(false)));
    }
}
