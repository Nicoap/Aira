//! Media stream resolution (audio + video) for YouTube InnerTube.
//!
//! Resolution order used by [`crate::Catalog::resolve_media`]:
//! 1. `VISIONOS` player: returns already-signed direct adaptive audio/video URLs and HLS
//!    (no OAuth / cipher needed). This is the old Kotlin client's primary path.
//! 2. `WEB_REMIX` player with `signatureCipher` solved by the bundled EJS solver. Bot-gated
//!    videos still return playable m4a (itag 140) / muxed (itag 18) after solving `sig`/`n`.
//! 3. `TVHTML5` + OAuth token (existing path, format 18).
//! 4. Legacy rustypipe player (preserved as last-resort fallback).
//!
//! Every candidate is probed with a small finite Range request before it is returned so a
//! rejected/403 URL falls through to the next source instead of surfacing a dead stream.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use reqwest::header::{ACCEPT_LANGUAGE, COOKIE, ORIGIN, RANGE, REFERER, USER_AGENT};
use serde_json::{json, Value};

use crate::watch_tracking::PlaybackTracking;
use crate::yt_tv::{self, TvPlayerJs};

const CHROME_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const VISIONOS_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
const VISIONOS_CLIENT_VERSION: &str = "1.02";
const WEB_REMIX_CLIENT_VERSION: &str = "1.20260304.03.00";
const YOUTUBE_PLAYER_URL: &str = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
pub(crate) const MUSIC_PLAYER_URL: &str = "https://music.youtube.com/youtubei/v1/player?prettyPrint=false";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptionTrack {
    pub lang: String,
    pub name: String,
    pub url: String,
    pub auto_generated: bool,
}

#[derive(Clone, Debug)]
pub struct FormatEntry {
    pub itag: u32,
    pub mime_type: String,
    pub bitrate: u32,
    pub url: Option<String>,
    pub signature_cipher: Option<String>,
    pub content_length: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub audio_sample_rate: Option<u32>,
    pub is_audio: bool,
    pub is_video: bool,
}

impl FormatEntry {
    pub fn has_direct_url(&self) -> bool {
        self.url.as_deref().map(|u| !u.is_empty()).unwrap_or(false)
    }

    pub fn has_cipher(&self) -> bool {
        self.signature_cipher
            .as_deref()
            .map(|c| !c.is_empty())
            .unwrap_or(false)
    }

    pub fn playable(&self) -> bool {
        self.has_direct_url() || self.has_cipher()
    }

    pub fn is_muxed(&self) -> bool {
        self.is_audio && self.is_video
    }
}

#[derive(Clone, Debug, Default)]
pub struct PlayerPayload {
    pub formats: Vec<FormatEntry>,
    pub captions: Vec<CaptionTrack>,
    pub is_video_track: bool,
    pub hls_url: Option<String>,
    pub expires_in_seconds: Option<u64>,
    /// `playbackTracking` base URLs for watch-time/history beacons.
    pub playback_tracking: Option<PlaybackTracking>,
}

#[derive(Clone, Debug, Default)]
pub struct ResolvedMedia {
    pub video_id: String,
    /// Playable audio stream URL (adaptive audio or muxed container).
    pub audio_url: String,
    pub audio_mime: String,
    pub audio_content_length: Option<u64>,
    pub audio_itag: u32,
    pub audio_bitrate: u32,
    /// Separate video-only URL, muxed URL, or HLS manifest URL for video playback.
    pub video_url: Option<String>,
    pub video_mime: Option<String>,
    pub video_content_length: Option<u64>,
    /// True when `video_url` already contains audio (muxed progressive/HLS).
    pub video_muxed: bool,
    pub video_itag: Option<u32>,
    pub video_height: Option<u32>,
    pub hls_url: Option<String>,
    /// Old Kotlin MediaType detection: non-square videoDetails thumbnail => Video.
    pub is_video_track: bool,
    pub source: String,
    pub captions: Vec<CaptionTrack>,
    /// YouTube `playbackTracking` URLs from the player response used to resolve this stream.
    pub playback_tracking: Option<PlaybackTracking>,
}

impl ResolvedMedia {
    pub fn audio_extension(&self) -> &'static str {
        let mime = self.audio_mime.to_ascii_lowercase();
        if mime.starts_with("audio/mp4") {
            "m4a"
        } else if mime.starts_with("video/mp4") || mime == "audio/mp4" {
            "mp4"
        } else if mime.contains("webm") {
            "webm"
        } else {
            "bin"
        }
    }

    /// File extension for the downloaded video container (muxed or video-only).
    pub fn video_extension(&self) -> &'static str {
        let mime = self
            .video_mime
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        if mime.starts_with("video/mp4") || mime.starts_with("audio/mp4") {
            "mp4"
        } else if mime.contains("webm") {
            "webm"
        } else {
            self.audio_extension()
        }
    }
}

fn value_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().filter(|v| *v >= 0).map(|v| v as u64))
        .or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
}

fn value_u32(value: &Value) -> Option<u32> {
    value_u64(value).and_then(|v| u32::try_from(v).ok())
}

fn value_string(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_format(value: &Value) -> Option<FormatEntry> {
    let itag = value.get("itag").and_then(value_u32)?;
    let mime_type = value
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let bitrate = value.get("bitrate").and_then(value_u32).unwrap_or(0);
    let url = value.get("url").and_then(value_string);
    let signature_cipher = value.get("signatureCipher").and_then(value_string);
    let content_length = value.get("contentLength").and_then(value_u64);
    let width = value.get("width").and_then(value_u32);
    let height = value.get("height").and_then(value_u32);
    let audio_sample_rate = value.get("audioSampleRate").and_then(value_u32);
    let mime_lower = mime_type.to_ascii_lowercase();
    let is_audio = mime_lower.starts_with("audio/")
        || audio_sample_rate.is_some()
        || value.get("audioQuality").is_some();
    let is_video = mime_lower.starts_with("video/") && height.is_some();
    if !is_audio && !is_video {
        return None;
    }
    Some(FormatEntry {
        itag,
        mime_type,
        bitrate,
        url,
        signature_cipher,
        content_length,
        width,
        height,
        audio_sample_rate,
        is_audio,
        is_video,
    })
}

fn parse_formats(root: &Value) -> Vec<FormatEntry> {
    let mut out = Vec::new();
    for pointer in ["/streamingData/formats", "/streamingData/adaptiveFormats"] {
        if let Some(items) = root.pointer(pointer).and_then(Value::as_array) {
            for item in items {
                if let Some(format) = parse_format(item) {
                    out.push(format);
                }
            }
        }
    }
    out
}

fn caption_text(value: &Value) -> String {
    if let Some(text) = value.get("simpleText").and_then(Value::as_str) {
        return text.trim().to_string();
    }
    if let Some(runs) = value.get("runs").and_then(Value::as_array) {
        return runs
            .iter()
            .filter_map(|run| run.get("text").and_then(Value::as_str))
            .collect::<String>()
            .trim()
            .to_string();
    }
    value
        .as_str()
        .map(str::trim)
        .unwrap_or("")
        .to_string()
}

fn parse_captions(root: &Value) -> Vec<CaptionTrack> {
    let Some(tracks) = root
        .pointer("/captions/playerCaptionsTracklistRenderer/captionTracks")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for track in tracks {
        let Some(url) = track.get("baseUrl").and_then(value_string) else {
            continue;
        };
        let lang = track
            .get("languageCode")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let name = track
            .get("name")
            .map(caption_text)
            .unwrap_or_default();
        let kind = track.get("kind").and_then(Value::as_str).unwrap_or("");
        let auto_generated =
            kind.eq_ignore_ascii_case("asr") || name.to_ascii_lowercase().contains("auto-generated");
        out.push(CaptionTrack {
            lang,
            name,
            url,
            auto_generated,
        });
    }
    out
}

fn is_video_track_from(root: &Value) -> bool {
    let first = root
        .pointer("/videoDetails/thumbnail/thumbnails")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first());
    let square = first
        .and_then(|thumb| {
            let w = thumb.get("width").and_then(value_u64)?;
            let h = thumb.get("height").and_then(value_u64)?;
            Some(w > 0 && w == h)
        })
        .unwrap_or(false);
    // Old Kotlin: square first thumbnail => MediaType.Song, else MediaType.Video.
    !square
}

/// Parse a raw InnerTube `player` JSON response.
pub fn parse_player_payload(root: &Value) -> Result<PlayerPayload> {
    let status = root
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if status != "OK" {
        let reason = root
            .pointer("/playabilityStatus/reason")
            .and_then(Value::as_str)
            .unwrap_or("no reason");
        return Err(anyhow!("player unavailable: {status} ({reason})"));
    }
    let hls_url = root
        .pointer("/streamingData/hlsManifestUrl")
        .and_then(value_string);
    let expires_in_seconds = root
        .pointer("/streamingData/expiresInSeconds")
        .and_then(value_u64);
    Ok(PlayerPayload {
        formats: parse_formats(root),
        captions: parse_captions(root),
        is_video_track: is_video_track_from(root),
        hls_url,
        expires_in_seconds,
        playback_tracking: {
            let tracking = PlaybackTracking::from_player_response(root);
            tracking.is_usable().then_some(tracking)
        },
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioTier {
    Low,
    Medium,
    High,
}

fn normalize_audio_tier(quality: &str) -> AudioTier {
    let q = quality.trim().to_ascii_lowercase();
    if q.contains("low") || q.contains("66") {
        AudioTier::Low
    } else if q.contains("high") || q.contains("256") || q.contains("premium") {
        AudioTier::High
    } else {
        AudioTier::Medium
    }
}

fn preferred_audio_itags(tier: AudioTier) -> &'static [u32] {
    match tier {
        // Old QUALITY.itags = [250, 251, 774]; High falls back to AAC 141.
        AudioTier::Low => &[250, 249, 139],
        AudioTier::Medium => &[251, 140, 250, 249, 139],
        AudioTier::High => &[774, 141, 251, 140, 250, 249, 139],
    }
}

/// Ordered audio format candidates for the requested quality tier.
///
/// When `direct_only` is true only formats with a ready `url` are considered (VISIONOS).
/// Otherwise `signatureCipher` formats are included too (WEB_REMIX, solved lazily).
pub fn audio_candidates<'a>(
    formats: &'a [FormatEntry],
    quality: &str,
    direct_only: bool,
) -> Vec<&'a FormatEntry> {
    let tier = normalize_audio_tier(quality);
    let playable = |f: &&FormatEntry| {
        f.is_audio && (if direct_only { f.has_direct_url() } else { f.playable() })
    };
    let mut out: Vec<&FormatEntry> = Vec::new();
    let mut seen_itags: Vec<u32> = Vec::new();
    for itag in preferred_audio_itags(tier) {
        if let Some(format) = formats
            .iter()
            .find(|f| f.itag == *itag && playable(f) && !seen_itags.contains(&f.itag))
        {
            out.push(format);
            seen_itags.push(format.itag);
        }
    }
    let mut rest: Vec<&FormatEntry> = formats
        .iter()
        .filter(|f| playable(f) && !seen_itags.contains(&f.itag))
        .collect();
    rest.sort_by_key(|f| f.bitrate);
    if tier != AudioTier::Low {
        rest.reverse();
    }
    out.extend(rest);
    out
}

fn normalize_video_height(quality: &str) -> u32 {
    let q = quality.trim().to_ascii_lowercase();
    if q.contains("1080") {
        1080
    } else if q.contains("360") {
        360
    } else {
        720
    }
}

/// Select the video-only adaptive format for the requested quality ("1080p"/"720p"/"360p").
pub fn select_video_format<'a>(
    formats: &'a [FormatEntry],
    quality: &str,
    direct_only: bool,
) -> Option<&'a FormatEntry> {
    let target = normalize_video_height(quality);
    let preferred_itag = match target {
        1080 => 137,
        360 => 134,
        _ => 136,
    };
    let playable = |f: &&FormatEntry| {
        f.is_video
            && !f.is_audio
            && (if direct_only { f.has_direct_url() } else { f.playable() })
    };
    if let Some(format) = formats
        .iter()
        .find(|f| f.itag == preferred_itag && playable(f))
    {
        return Some(format);
    }
    if let Some(format) = formats
        .iter()
        .filter(|f| playable(f) && f.height == Some(target))
        .max_by_key(|f| (f.mime_type.to_ascii_lowercase().contains("avc1"), f.bitrate))
    {
        return Some(format);
    }
    for itag in [136u32, 134] {
        if itag != preferred_itag {
            if let Some(format) = formats.iter().find(|f| f.itag == itag && playable(f)) {
                return Some(format);
            }
        }
    }
    formats
        .iter()
        .filter(|f| playable(f))
        .min_by_key(|f| {
            let diff = (f.height.unwrap_or(0) as i64 - target as i64).abs();
            let non_avc = !f.mime_type.to_ascii_lowercase().contains("avc1");
            (diff, non_avc, std::cmp::Reverse(f.bitrate))
        })
}

/// Append `range=0-<clen>` like the old Kotlin client did for direct googlevideo URLs.
pub fn append_range(url: &str, content_length: Option<u64>) -> String {
    if url.contains("range=") {
        return url.to_string();
    }
    let end = content_length.filter(|v| *v > 0).unwrap_or(10_000_000);
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}range=0-{end}")
}

/// Probe a resolved stream URL with a finite Range request; drops the body immediately.
pub async fn probe_media_url(http: &reqwest::Client, url: &str) -> Result<()> {
    probe_media_url_range(http, url, 0, 2047).await
}

async fn probe_media_url_range(
    http: &reqwest::Client,
    url: &str,
    start: u64,
    end: u64,
) -> Result<()> {
    let response = http
        .get(url)
        .header(USER_AGENT, CHROME_UA)
        .header(RANGE, format!("bytes={start}-{end}"))
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .context("stream probe request failed")?;
    let status = response.status();
    if status.as_u16() == 206 || status.is_success() {
        Ok(())
    } else {
        Err(anyhow!("stream probe HTTP {status} at byte {start}"))
    }
}

/// Probe both the start and (for files > 4 KiB) the tail byte range. This detects the
/// ~1 MiB googlevideo web-client truncation reported by the old Kotlin client: such URLs
/// answer 206 near byte 0 but 403 for offsets beyond ~1 MiB or for the tail.
pub async fn probe_media_url_full(
    http: &reqwest::Client,
    url: &str,
    content_length: Option<u64>,
) -> Result<()> {
    // Start and tail range probes are independent; issue them concurrently so video
    // startup does not pay two sequential network round trips.
    let tail = async {
        if let Some(total) = content_length.filter(|t| *t > 4096) {
            let start = total.saturating_sub(2048);
            let end = total - 1;
            probe_media_url_range(http, url, start, end)
                .await
                .context("stream is truncated before the end of the file")?;
        }
        Ok::<(), anyhow::Error>(())
    };
    let (head, tail) = tokio::join!(probe_media_url(http, url), tail);
    head?;
    tail?;
    Ok(())
}

fn days_since_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(20_073)
}

/// Raw VISIONOS InnerTube player request (anonymous, direct adaptive URLs).
pub async fn visionos_response(
    http: &reqwest::Client,
    video_id: &str,
    hl: &str,
    gl: &str,
) -> Result<Value> {
    let body = json!({
        "context": {
            "client": {
                "clientName": "VISIONOS",
                "clientVersion": VISIONOS_CLIENT_VERSION,
                "hl": hl,
                "gl": gl,
                "osName": "visionOS",
                "osVersion": "26.5.23O471",
                "deviceMake": "Apple",
                "deviceModel": "RealityDevice17,1",
            }
        },
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "playbackContext": {
            "contentPlaybackContext": {
                "signatureTimestamp": days_since_epoch(),
            }
        }
    });
    let response = http
        .post(YOUTUBE_PLAYER_URL)
        .header(USER_AGENT, VISIONOS_UA)
        .header(ORIGIN, "https://www.youtube.com")
        .header(REFERER, "https://www.youtube.com/")
        .header(ACCEPT_LANGUAGE, "en-US,en;q=0.9")
        .header("X-YouTube-Client-Name", "101")
        .header("X-YouTube-Client-Version", VISIONOS_CLIENT_VERSION)
        .timeout(Duration::from_secs(20))
        .json(&body)
        .send()
        .await
        .context("VISIONOS player request failed")?;
    let status = response.status();
    let text = response.text().await.context("failed to read VISIONOS player response")?;
    if !status.is_success() {
        return Err(anyhow!("VISIONOS player HTTP {status}"));
    }
    serde_json::from_str(&text).context("invalid VISIONOS player JSON")
}

/// Raw WEB_REMIX InnerTube player request (browser cookie optional).
pub async fn web_remix_response(
    http: &reqwest::Client,
    video_id: &str,
    hl: &str,
    gl: &str,
    cookie: &str,
    signature_timestamp: Option<u64>,
) -> Result<Value> {
    let body = json!({
        "context": {
            "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": WEB_REMIX_CLIENT_VERSION,
                "hl": hl,
                "gl": gl,
            }
        },
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "playbackContext": {
            "contentPlaybackContext": {
                "signatureTimestamp": signature_timestamp.unwrap_or_else(days_since_epoch),
            }
        }
    });
    let mut request = http
        .post(MUSIC_PLAYER_URL)
        .header(USER_AGENT, CHROME_UA)
        .header(ORIGIN, "https://music.youtube.com")
        .header(REFERER, "https://music.youtube.com/")
        .header(ACCEPT_LANGUAGE, "en-US,en;q=0.9")
        .header("X-YouTube-Client-Name", "67")
        .header("X-YouTube-Client-Version", WEB_REMIX_CLIENT_VERSION)
        .timeout(Duration::from_secs(20));
    if !cookie.trim().is_empty() {
        request = request.header(COOKIE, cookie.trim());
    }
    let response = request
        .json(&body)
        .send()
        .await
        .context("WEB_REMIX player request failed")?;
    let status = response.status();
    let text = response.text().await.context("failed to read WEB_REMIX player response")?;
    if !status.is_success() {
        return Err(anyhow!("WEB_REMIX player HTTP {status}"));
    }
    serde_json::from_str(&text).context("invalid WEB_REMIX player JSON")
}

/// Resolve audio + optional adaptive video from VISIONOS direct URLs.
pub async fn resolve_visionos_media(
    http: &reqwest::Client,
    video_id: &str,
    hl: &str,
    gl: &str,
    audio_quality: &str,
    video_quality: &str,
    include_video: bool,
) -> Result<ResolvedMedia> {
    let root = visionos_response(http, video_id, hl, gl).await?;
    let payload = parse_player_payload(&root)?;
    let direct: Vec<FormatEntry> = payload
        .formats
        .iter()
        .filter(|f| f.has_direct_url())
        .cloned()
        .collect();
    let audio = audio_candidates(&direct, audio_quality, true)
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("VISIONOS returned no direct audio format"))?
        .clone();
    let audio_url = append_range(
        audio.url.as_deref().unwrap_or_default(),
        audio.content_length,
    );
    // Old Kotlin: `shouldFindVideo = isVideo && watchVideoSetting`; never waste a video
    // selection/probe on an audio-only (square-thumbnail) track.
    let selected_video = if include_video && payload.is_video_track {
        select_video_format(&direct, video_quality, true).cloned()
    } else {
        None
    };
    let video_url = selected_video.as_ref().map(|v| {
        append_range(
            v.url.as_deref().unwrap_or_default(),
            v.content_length,
        )
    });
    let video_muxed = false;
    Ok(ResolvedMedia {
        video_id: video_id.to_string(),
        audio_url,
        audio_mime: audio.mime_type.clone(),
        audio_content_length: audio.content_length,
        audio_itag: audio.itag,
        audio_bitrate: audio.bitrate,
        video_url,
        video_mime: selected_video.as_ref().map(|v| v.mime_type.clone()),
        video_content_length: selected_video.as_ref().and_then(|v| v.content_length),
        video_muxed,
        video_itag: selected_video.as_ref().map(|v| v.itag),
        video_height: selected_video.as_ref().and_then(|v| v.height),
        hls_url: payload.hls_url.clone(),
        is_video_track: payload.is_video_track,
        source: "visionos".into(),
        captions: payload.captions,
        playback_tracking: payload.playback_tracking,
    })
}

/// Resolve audio + optional video from WEB_REMIX formats, solving `signatureCipher` with EJS.
pub async fn resolve_web_remix_media(
    http: &reqwest::Client,
    storage_dir: &std::path::Path,
    web_player: &TvPlayerJs,
    video_id: &str,
    hl: &str,
    gl: &str,
    cookie: &str,
    audio_quality: &str,
    video_quality: &str,
    include_video: bool,
) -> Result<ResolvedMedia> {
    let root = web_remix_response(
        http,
        video_id,
        hl,
        gl,
        cookie,
        Some(web_player.signature_timestamp),
    )
    .await?;
    let payload = parse_player_payload(&root)?;
    let candidates = audio_candidates(&payload.formats, audio_quality, false);
    if candidates.is_empty() {
        return Err(anyhow!("WEB_REMIX returned no usable audio formats"));
    }
    let mut failures: Vec<String> = Vec::new();
    let mut selected: Option<(FormatEntry, String)> = None;
    for candidate in candidates {
        let candidate = candidate.clone();
        let built = if let Some(url) = candidate.url.as_deref().filter(|u| !u.is_empty()) {
            Ok(append_range(url, candidate.content_length))
        } else if let Some(cipher) = candidate.signature_cipher.as_deref() {
            match yt_tv::resolve_signature_cipher(storage_dir, web_player, cipher).await {
                Ok(url) => Ok(append_range(&url, candidate.content_length)),
                Err(e) => Err(anyhow!("cipher solve failed: {e}")),
            }
        } else {
            continue;
        };
        match built {
            Ok(url) => match probe_media_url_full(http, &url, candidate.content_length).await {
                Ok(()) => {
                    selected = Some((candidate, url));
                    break;
                }
                Err(e) => failures.push(format!("itag {} {e}", candidate.itag)),
            },
            Err(e) => failures.push(format!("itag {} {e}", candidate.itag)),
        }
    }
    let (audio, audio_url) = selected.ok_or_else(|| {
        anyhow!(
            "WEB_REMIX formats rejected: {}",
            if failures.is_empty() {
                "no candidate".to_string()
            } else {
                failures.join(", ")
            }
        )
    })?;

    let mut video_url = None;
    let mut video_itag = None;
    let mut video_height = None;
    let mut video_mime = None;
    let mut video_content_length = None;
    if include_video && payload.is_video_track {
        if let Some(candidate) = select_video_format(&payload.formats, video_quality, false) {
            let candidate = candidate.clone();
            let built = if let Some(url) = candidate.url.as_deref().filter(|u| !u.is_empty()) {
                Some(append_range(url, candidate.content_length))
            } else if let Some(cipher) = candidate.signature_cipher.as_deref() {
                match yt_tv::resolve_signature_cipher(storage_dir, web_player, cipher).await {
                    Ok(url) => Some(append_range(&url, candidate.content_length)),
                    Err(_) => None,
                }
            } else {
                None
            };
            if let Some(url) = built {
                if probe_media_url_full(http, &url, candidate.content_length)
                    .await
                    .is_ok()
                {
                    video_url = Some(url);
                    video_itag = Some(candidate.itag);
                    video_height = candidate.height;
                    video_mime = Some(candidate.mime_type.clone());
                    video_content_length = candidate.content_length;
                }
            }
        }
    }

    Ok(ResolvedMedia {
        video_id: video_id.to_string(),
        audio_url,
        audio_mime: audio.mime_type.clone(),
        audio_content_length: audio.content_length,
        audio_itag: audio.itag,
        audio_bitrate: audio.bitrate,
        video_url,
        video_mime,
        video_content_length,
        video_muxed: false,
        video_itag,
        video_height,
        hls_url: payload.hls_url.clone(),
        is_video_track: payload.is_video_track,
        source: "web_remix".into(),
        captions: payload.captions,
        playback_tracking: payload.playback_tracking,
    })
}

/// Select a caption track by preferred language, preferring human captions over ASR.
pub fn select_caption_url<'a>(
    captions: &'a [CaptionTrack],
    preferred_lang: &str,
) -> Option<&'a str> {
    let lang = preferred_lang.trim().to_lowercase();
    let matches_lang = |candidate: &str| {
        if lang.is_empty() {
            return false;
        }
        let c = candidate.to_lowercase();
        c == lang || c.starts_with(&format!("{lang}-")) || c.starts_with(&format!("{lang}_"))
    };
    let selected = captions
        .iter()
        .find(|s| matches_lang(&s.lang) && !s.auto_generated)
        .or_else(|| captions.iter().find(|s| matches_lang(&s.lang)))
        .or_else(|| captions.iter().find(|s| !s.auto_generated))
        .or_else(|| captions.first());
    selected.map(|s| s.url.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(itag: u32, mime: &str, bitrate: u32, url: Option<&str>, cipher: Option<&str>) -> FormatEntry {
        let audio = mime.starts_with("audio/") || itag == 18;
        let video = mime.starts_with("video/");
        FormatEntry {
            itag,
            mime_type: mime.into(),
            bitrate,
            url: url.map(str::to_string),
            signature_cipher: cipher.map(str::to_string),
            content_length: Some(1_000_000),
            width: if video { Some(1280) } else { None },
            height: if video { Some(720) } else { None },
            audio_sample_rate: if audio { Some(44100) } else { None },
            is_audio: audio,
            is_video: video,
        }
    }

    #[test]
    fn audio_candidates_follow_old_quality_tiers() {
        let formats = vec![
            fmt(140, "audio/mp4", 130_677, Some("u140"), None),
            fmt(249, "audio/webm", 49_496, Some("u249"), None),
            fmt(250, "audio/webm", 65_508, Some("u250"), None),
            fmt(251, "audio/webm", 136_544, Some("u251"), None),
        ];
        let low = audio_candidates(&formats, "low", true);
        assert_eq!(low[0].itag, 250);
        let medium = audio_candidates(&formats, "medium", true);
        assert_eq!(medium[0].itag, 251);
        let high = audio_candidates(&formats, "high", true);
        assert_eq!(high[0].itag, 251, "774/141 absent -> 251 fallback");
        assert_eq!(high.len(), 4);
    }

    #[test]
    fn audio_candidates_include_cipher_when_not_direct_only() {
        let formats = vec![
            fmt(251, "audio/webm", 136_544, None, Some("s=x&url=u")),
            fmt(140, "audio/mp4", 130_677, None, Some("s=y&url=v")),
        ];
        assert!(audio_candidates(&formats, "medium", true).is_empty());
        let medium = audio_candidates(&formats, "medium", false);
        assert_eq!(medium[0].itag, 251);
        assert_eq!(medium.len(), 2);
    }

    #[test]
    fn selects_video_itag_and_falls_back_by_height() {
        let mut formats = vec![
            fmt(137, "video/mp4; codecs=\"avc1.640028\"", 4_000_000, Some("u137"), None),
            fmt(136, "video/mp4; codecs=\"avc1.4d401f\"", 1_000_000, Some("u136"), None),
            fmt(134, "video/mp4; codecs=\"avc1.4d401e\"", 400_000, Some("u134"), None),
            fmt(398, "video/mp4; codecs=\"av01\"", 900_000, Some("u398"), None),
        ];
        formats[3].height = Some(720);
        assert_eq!(select_video_format(&formats, "1080p", true).unwrap().itag, 137);
        assert_eq!(select_video_format(&formats, "720p", true).unwrap().itag, 136);
        assert_eq!(select_video_format(&formats, "360p", true).unwrap().itag, 134);
        // Without the exact 360p itag, nearest/lower fallback is chosen.
        let without_360: Vec<FormatEntry> = formats.into_iter().filter(|f| f.itag != 134).collect();
        assert_eq!(select_video_format(&without_360, "360p", true).unwrap().itag, 136);
    }

    #[test]
    fn parses_payload_captions_formats_and_video_kind() {
        let root: Value = serde_json::from_str(
            r#"{
              "playabilityStatus":{"status":"OK"},
              "streamingData":{
                "expiresInSeconds":"21600",
                "hlsManifestUrl":"https://manifest.googlevideo.com/m.m3u8",
                "formats":[{"itag":18,"mimeType":"video/mp4; codecs=\"avc1\"","bitrate":444226,"url":"https://rr1/x","audioSampleRate":"44100","width":640,"height":360}],
                "adaptiveFormats":[
                  {"itag":251,"mimeType":"audio/webm; codecs=\"opus\"","bitrate":"136544","url":"https://rr1/a","contentLength":"3433755","audioSampleRate":"48000"},
                  {"itag":137,"mimeType":"video/mp4; codecs=\"avc1\"","bitrate":4334157,"url":"https://rr1/v","width":1920,"height":1080}
                ]
              },
              "videoDetails":{"title":"Video","thumbnail":{"thumbnails":[{"url":"t","width":1280,"height":720}]}},
              "captions":{"playerCaptionsTracklistRenderer":{"captionTracks":[
                {"baseUrl":"https://www.youtube.com/api/timedtext?lang=en","name":{"simpleText":"English"},"languageCode":"en"},
                {"baseUrl":"https://www.youtube.com/api/timedtext?lang=en&kind=asr","name":{"runs":[{"text":"English (auto-generated)"}]},"languageCode":"en","kind":"asr"},
                {"baseUrl":"https://www.youtube.com/api/timedtext?lang=de","name":{"simpleText":"Deutsch"},"languageCode":"de"}
              ]}}
            }"#,
        )
        .unwrap();
        let payload = parse_player_payload(&root).unwrap();
        assert_eq!(payload.formats.len(), 3);
        assert_eq!(payload.expires_in_seconds, Some(21600));
        assert_eq!(payload.hls_url.as_deref(), Some("https://manifest.googlevideo.com/m.m3u8"));
        assert!(payload.is_video_track);
        assert_eq!(payload.captions.len(), 3);
        assert!(!payload.captions[0].auto_generated);
        assert!(payload.captions[1].auto_generated);
        assert_eq!(payload.captions[1].name, "English (auto-generated)");
        assert_eq!(
            select_caption_url(&payload.captions, "en").unwrap(),
            "https://www.youtube.com/api/timedtext?lang=en"
        );
        assert_eq!(
            select_caption_url(&payload.captions, "de").unwrap(),
            "https://www.youtube.com/api/timedtext?lang=de"
        );
    }

    #[test]
    fn square_thumbnail_is_song_and_http_error_is_reported() {
        let song: Value = serde_json::from_str(
            r#"{"playabilityStatus":{"status":"OK"},"videoDetails":{"thumbnail":{"thumbnails":[{"url":"t","width":544,"height":544}]}}}"#,
        )
        .unwrap();
        assert!(!parse_player_payload(&song).unwrap().is_video_track);
        let blocked: Value = serde_json::from_str(
            r#"{"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Sign in to confirm you're not a bot"}}"#,
        )
        .unwrap();
        let error = parse_player_payload(&blocked).unwrap_err().to_string();
        assert!(error.contains("LOGIN_REQUIRED"));
    }

    #[test]
    fn appends_range_and_picks_file_extension() {
        assert_eq!(append_range("https://x/v?a=1", Some(500)), "https://x/v?a=1&range=0-500");
        assert_eq!(append_range("https://x/v", None), "https://x/v?range=0-10000000");
        assert_eq!(append_range("https://x/v?range=0-1", Some(500)), "https://x/v?range=0-1");
        let media = ResolvedMedia {
            audio_mime: "audio/mp4; codecs=\"mp4a.40.2\"".into(),
            ..Default::default()
        };
        assert_eq!(media.audio_extension(), "m4a");
        let mux = ResolvedMedia {
            audio_mime: "video/mp4; codecs=\"avc1\"".into(),
            ..Default::default()
        };
        assert_eq!(mux.audio_extension(), "mp4");
        let webm = ResolvedMedia {
            audio_mime: "audio/webm; codecs=\"opus\"".into(),
            ..Default::default()
        };
        assert_eq!(webm.audio_extension(), "webm");
        let video_mp4 = ResolvedMedia {
            audio_mime: "audio/webm; codecs=\"opus\"".into(),
            video_mime: Some("video/mp4; codecs=\"avc1\"".into()),
            ..Default::default()
        };
        assert_eq!(video_mp4.video_extension(), "mp4");
        let video_webm = ResolvedMedia {
            audio_mime: "audio/webm".into(),
            video_mime: Some("video/webm; codecs=\"vp9\"".into()),
            ..Default::default()
        };
        assert_eq!(video_webm.video_extension(), "webm");
    }
}
