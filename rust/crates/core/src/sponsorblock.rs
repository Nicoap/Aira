//! SponsorBlock segment fetching and playback skip logic.
//!
//! Mirrors the old Kotlin backend:
//! - `Ytmusic.getSkipSegments` (`Ytmusic.kt:686-700`) requests
//!   `https://sponsor.ajay.app/api/skipSegments/` with `videoID`, all nine `category`
//!   parameters and `service=YouTube`.
//! - `StreamRepositoryImpl.getSkipSegments` (`StreamRepositoryImpl.kt:400-415`) treats
//!   HTTP 404 as an empty list and every other failure as an error.
//! - `JvmMediaPlayerHandlerImpl.kt:430-467` scales the `[start, end]` fractions by the
//!   playback duration, seeks to `end + 150 ms`, jumps to the next track when the segment
//!   reaches the end of the track (`end >= duration - 500 ms`), and remembers the last
//!   skipped segment until playback leaves it by more than 1 second.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use reqwest::header::{ACCEPT, USER_AGENT};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};

/// Base endpoint used by the old Kotlin client (trailing slash included).
pub const SKIP_SEGMENTS_ENDPOINT: &str = "https://sponsor.ajay.app/api/skipSegments/";

/// All nine categories from `SponsorBlockType.toList()` (`Config.kt:265-314`), in the
/// exact order used by `Ytmusic.getSkipSegments`.
pub const SPONSORBLOCK_CATEGORIES: [&str; 9] = [
    "sponsor",
    "selfpromo",
    "interaction",
    "intro",
    "outro",
    "preview",
    "music_offtopic",
    "poi_highlight",
    "filler",
];

/// Alias with the old constant-style name.
pub const ALL_CATEGORIES: [&str; 9] = SPONSORBLOCK_CATEGORIES;

/// Post-segment padding from the old skip loop (`endMs + 150L`).
pub const SKIP_PADDING_MS: i64 = 150;

/// A segment ending this close to the track end triggers "next track" in the old code
/// (`endMs >= duration - 500L`).
pub const END_OF_TRACK_THRESHOLD_MS: i64 = 500;

/// Cooldown distance around the last skipped segment (`±1_000 ms`).
pub const RESKIP_COOLDOWN_MS: i64 = 1_000;

/// Maximum requests per fetch (initial attempt + two retries).
pub const MAX_FETCH_ATTEMPTS: u32 = 3;
/// Initial backoff for retryable failures; doubles per attempt.
pub const INITIAL_BACKOFF_MS: u64 = 300;
/// Upper bound for a single backoff delay.
pub const MAX_BACKOFF_MS: u64 = 3_000;

const USER_AGENT_VALUE: &str = "Aira/1.0";

/// Returns the nine old categories as owned strings (handy for settings/requests).
pub fn all_categories() -> Vec<String> {
    SPONSORBLOCK_CATEGORIES
        .iter()
        .map(|category| (*category).to_string())
        .collect()
}

/// Returns `true` when `category` is one of the nine known SponsorBlock categories.
pub fn is_known_category(category: &str) -> bool {
    SPONSORBLOCK_CATEGORIES.contains(&category)
}

/// One skip segment, normalized to `[start, end]` fractions of the track duration.
///
/// The old model (`SponsorSkipSegments`) carried `actionType`, `description`, `locked`,
/// `videoDuration`, `votes` and a raw `segment: List<Double>`; only the fields needed for
/// skipping are kept here. `uuid` corresponds to `UUID` and is empty when the server
/// omitted it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SkipSegment {
    pub category: String,
    pub start: f64,
    pub end: f64,
    pub uuid: String,
}

impl SkipSegment {
    /// Fraction of the track where the segment starts, clamped to `[0, 1]` when finite.
    pub fn start_fraction(&self) -> Option<f64> {
        finite_unit_fraction(self.start)
    }

    /// Fraction of the track where the segment ends, clamped to `[0, 1]` when finite.
    pub fn end_fraction(&self) -> Option<f64> {
        finite_unit_fraction(self.end)
    }

    /// Builds a normalized segment from the wire model. Returns `None` for segments that
    /// cannot be skipped (missing/non-finite values or fewer than two coordinates).
    pub fn from_raw(raw: RawSkipSegment) -> Option<Self> {
        let coords = raw.segment?;
        if coords.len() < 2 {
            return None;
        }
        let start = coords[0];
        let end = coords[1];
        if !start.is_finite() || !end.is_finite() {
            return None;
        }
        Some(Self {
            category: raw.category.unwrap_or_default(),
            start,
            end,
            uuid: raw.uuid.unwrap_or_default(),
        })
    }
}

fn finite_unit_fraction(value: f64) -> Option<f64> {
    if value.is_finite() {
        Some(value.clamp(0.0, 1.0))
    } else {
        None
    }
}

/// Wire representation of the SponsorBlock JSON response.
///
/// Every field is optional/defaulted so partial or newer server payloads still parse:
/// old Kotlin model field names are `actionType`, `category`, `description`, `locked`,
/// `segment`, `UUID`, `videoDuration`, `votes`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct RawSkipSegment {
    #[serde(rename = "actionType", default)]
    pub action_type: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub locked: Option<i64>,
    /// `[start_fraction, end_fraction]` (fractions of the video duration, as in the old
    /// `SponsorSkipSegments.segment`).
    #[serde(default)]
    pub segment: Option<Vec<f64>>,
    #[serde(rename = "UUID", default)]
    pub uuid: Option<String>,
    #[serde(rename = "videoDuration", default)]
    pub video_duration: Option<f64>,
    #[serde(default)]
    pub votes: Option<i64>,
}

/// Parses a SponsorBlock JSON array of segments.
///
/// Malformed entries (fewer than two coordinates, non-finite numbers) are ignored, matching
/// the old `skip.segment.size < 2` guard in the skip loop. A top-level non-array or invalid
/// JSON is an error.
pub fn parse_skip_segments_json(body: &[u8]) -> Result<Vec<SkipSegment>> {
    let raw: Vec<RawSkipSegment> =
        serde_json::from_slice(body).context("invalid SponsorBlock JSON response")?;
    Ok(raw.into_iter().filter_map(SkipSegment::from_raw).collect())
}

/// Decodes an HTTP status + body using the old repository contract:
/// `404` => `Ok(empty)`, `2xx` => parsed list, anything else => `Err`.
pub fn decode_skip_segments_response(status: u16, body: &[u8]) -> Result<Vec<SkipSegment>> {
    if status == StatusCode::NOT_FOUND.as_u16() {
        return Ok(Vec::new());
    }
    if (200..300).contains(&status) {
        return parse_skip_segments_json(body);
    }
    Err(anyhow!(
        "SponsorBlock request failed with HTTP {status}: {}",
        body_excerpt(body)
    ))
}

fn body_excerpt(body: &[u8]) -> String {
    const LIMIT: usize = 200;
    let text = String::from_utf8_lossy(body);
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(LIMIT)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "<empty body>".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Builds the exact old request URL.
///
/// `https://sponsor.ajay.app/api/skipSegments/?videoID=<id>&category=sponsor&category=...&service=YouTube`
pub fn skip_segments_url(video_id: &str) -> String {
    let mut url = reqwest::Url::parse(SKIP_SEGMENTS_ENDPOINT)
        .expect("static SponsorBlock endpoint must be a valid URL");
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("videoID", video_id);
        // The old client always requested all nine categories and filtered locally.
        for category in SPONSORBLOCK_CATEGORIES {
            query.append_pair("category", category);
        }
        query.append_pair("service", "YouTube");
    }
    url.to_string()
}

/// Builds the default HTTP client with bounded connect/total timeouts.
pub fn default_http_client() -> Result<Client> {
    Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(12))
        .user_agent(USER_AGENT_VALUE)
        .build()
        .context("failed to build SponsorBlock HTTP client")
}

/// Convenience client wrapper around `reqwest::Client`.
#[derive(Clone, Debug)]
pub struct SponsorBlockClient {
    client: Client,
}

impl SponsorBlockClient {
    /// Creates a wrapper with the default timeout-configured client.
    pub fn new() -> Result<Self> {
        Ok(Self {
            client: default_http_client()?,
        })
    }

    /// Wraps an existing client (for tests or shared connection pools).
    pub fn from_client(client: Client) -> Self {
        Self { client }
    }

    /// Borrows the underlying `reqwest::Client`.
    pub fn inner(&self) -> &Client {
        &self.client
    }

    /// Fetches skip segments for `video_id`, filtering to `enabled_categories`.
    pub async fn fetch_skip_segments<S: AsRef<str>>(
        &self,
        video_id: &str,
        enabled_categories: &[S],
    ) -> Result<Vec<SkipSegment>> {
        fetch_skip_segments(&self.client, video_id, enabled_categories).await
    }

    /// Alias for [`Self::fetch_skip_segments`].
    pub async fn fetch<S: AsRef<str>>(
        &self,
        video_id: &str,
        enabled_categories: &[S],
    ) -> Result<Vec<SkipSegment>> {
        self.fetch_skip_segments(video_id, enabled_categories).await
    }
}

fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 429) || (500..=599).contains(&status)
}

fn backoff_delay(attempt: u32) -> Duration {
    // attempt is 1-based: 300ms, 600ms, 1200ms, ...
    let shift = attempt.saturating_sub(1).min(16);
    let millis = INITIAL_BACKOFF_MS
        .saturating_mul(1u64 << shift)
        .min(MAX_BACKOFF_MS);
    Duration::from_millis(millis)
}

/// Fetches skip segments for `video_id`.
///
/// The request always asks for all nine old categories plus `service=YouTube` (as the old
/// Kotlin client did); `enabled_categories` filters the returned segments, matching the
/// old skip loop's `listCategory.contains(skip.category)` check. If no categories are
/// enabled the function returns an empty list without making a request.
///
/// HTTP 404 is `Ok(empty)`, matching `StreamRepositoryImpl.getSkipSegments`. HTTP 408, 429,
/// 5xx and transport/timeouts are retried up to [`MAX_FETCH_ATTEMPTS`] with exponential
/// backoff; other non-success statuses and malformed 2xx JSON fail immediately.
pub async fn fetch_skip_segments<S: AsRef<str>>(
    client: &Client,
    video_id: &str,
    enabled_categories: &[S],
) -> Result<Vec<SkipSegment>> {
    let video_id = video_id.trim();
    if video_id.is_empty() {
        return Err(anyhow!("SponsorBlock video_id must not be empty"));
    }

    let enabled: HashSet<&str> = enabled_categories
        .iter()
        .map(|category| category.as_ref())
        .collect();
    if enabled.is_empty() {
        return Ok(Vec::new());
    }

    let url = skip_segments_url(video_id);
    let mut attempt = 0u32;

    loop {
        attempt += 1;
        let result = client
            .get(&url)
            .header(ACCEPT, "application/json")
            .header(USER_AGENT, USER_AGENT_VALUE)
            .send()
            .await;

        match result {
            Ok(response) => {
                let status = response.status().as_u16();
                if status == StatusCode::NOT_FOUND.as_u16() {
                    return Ok(Vec::new());
                }
                if (200..300).contains(&status) {
                    let body = response.bytes().await.with_context(|| {
                        format!("failed to read SponsorBlock response for {video_id}")
                    })?;
                    let segments = parse_skip_segments_json(&body).with_context(|| {
                        format!("failed to parse SponsorBlock response for {video_id}")
                    })?;
                    return Ok(segments
                        .into_iter()
                        .filter(|segment| enabled.contains(segment.category.as_str()))
                        .collect());
                }

                let body = response.bytes().await.unwrap_or_default();
                if is_retryable_status(status) && attempt < MAX_FETCH_ATTEMPTS {
                    tokio::time::sleep(backoff_delay(attempt)).await;
                    continue;
                }
                return Err(anyhow!(
                    "SponsorBlock request for {video_id} failed with HTTP {status}: {}",
                    body_excerpt(&body)
                ));
            }
            Err(error) => {
                if attempt < MAX_FETCH_ATTEMPTS {
                    tokio::time::sleep(backoff_delay(attempt)).await;
                    continue;
                }
                return Err(anyhow::Error::new(error)
                    .context(format!("SponsorBlock request for {video_id} failed")));
            }
        }
    }
}

/// What the player should do for the active segment.
#[derive(Clone, Debug, PartialEq)]
pub enum SkipAction {
    /// Seek to this absolute position (seconds) in the current track.
    Seek(f64),
    /// The segment reaches the track end (within 500 ms): advance to the next track.
    NextTrack,
}

/// Stateful skip tracker mirroring `lastSkippedSegmentKey` in the old JVM handler.
///
/// Feed it the current progress on every tick (the old code did so at 4 Hz). Once a
/// segment is skipped, the same segment key is ignored until playback is more than 1 s
/// outside the segment (`position < start - 1s || position > end + 1s`), matching
/// `JvmMediaPlayerHandlerImpl.kt:449-453`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkipTracker {
    last_skipped_key: Option<String>,
}

impl SkipTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears the remembered last-skipped segment (e.g. on track change / reset).
    pub fn reset(&mut self) {
        self.last_skipped_key = None;
    }

    /// Key of the last skipped segment, if any (mainly for debugging/tests).
    pub fn last_skipped_key(&self) -> Option<&str> {
        self.last_skipped_key.as_deref()
    }

    /// Evaluates `position_secs` against `segments` for the current `duration_secs`.
    ///
    /// Returns the first applicable action and remembers the skipped segment so the next
    /// tick does not re-skip it. `categories` are the currently enabled category names.
    pub fn active_segment<S: AsRef<str>>(
        &mut self,
        position_secs: f64,
        duration_secs: f64,
        segments: &[SkipSegment],
        categories: &[S],
    ) -> Option<SkipAction> {
        if !position_secs.is_finite() || !duration_secs.is_finite() || duration_secs <= 0.0 {
            return None;
        }
        if categories.is_empty() || segments.is_empty() {
            return None;
        }
        let duration_ms = (duration_secs * 1000.0) as i64;
        if duration_ms <= 0 {
            return None;
        }
        let position_ms = position_secs * 1000.0;

        for segment in segments {
            if !categories
                .iter()
                .any(|category| category.as_ref() == segment.category)
            {
                continue;
            }
            if !segment.start.is_finite() || !segment.end.is_finite() {
                continue;
            }
            // Old loop: startMs = ((seg[0] / videoDuration) * duration).toLong().coerceAtLeast(0);
            // seg[0]/seg[1] are already fractions of the duration (videoDuration cancels out).
            let start_ms = ((segment.start * duration_ms as f64) as i64).max(0);
            let end_ms = ((segment.end * duration_ms as f64) as i64).clamp(0, duration_ms);
            if end_ms <= start_ms {
                continue;
            }
            let key = format!(
                "{}:{}:{}:{}",
                segment.uuid, segment.category, start_ms, end_ms
            );

            if self.last_skipped_key.as_deref() == Some(key.as_str())
                && (position_ms < (start_ms - RESKIP_COOLDOWN_MS) as f64
                    || position_ms > (end_ms + RESKIP_COOLDOWN_MS) as f64)
            {
                self.last_skipped_key = None;
            }

            if position_ms >= start_ms as f64
                && position_ms < end_ms as f64
                && self.last_skipped_key.as_deref() != Some(key.as_str())
            {
                self.last_skipped_key = Some(key);
                let action = if end_ms >= duration_ms - END_OF_TRACK_THRESHOLD_MS {
                    SkipAction::NextTrack
                } else {
                    let target_ms = (end_ms + SKIP_PADDING_MS).min(duration_ms);
                    SkipAction::Seek(target_ms as f64 / 1000.0)
                };
                return Some(action);
            }
        }

        None
    }

    /// Alias for [`Self::active_segment`] using the old "find segment to skip" wording.
    pub fn find_segment_to_skip<S: AsRef<str>>(
        &mut self,
        position_secs: f64,
        duration_secs: f64,
        segments: &[SkipSegment],
        categories: &[S],
    ) -> Option<SkipAction> {
        self.active_segment(position_secs, duration_secs, segments, categories)
    }
}

/// Free-function form of [`SkipTracker::active_segment`].
pub fn active_segment<S: AsRef<str>>(
    tracker: &mut SkipTracker,
    position_secs: f64,
    duration_secs: f64,
    segments: &[SkipSegment],
    categories: &[S],
) -> Option<SkipAction> {
    tracker.active_segment(position_secs, duration_secs, segments, categories)
}

/// Free-function alias for [`active_segment`].
pub fn find_segment_to_skip<S: AsRef<str>>(
    tracker: &mut SkipTracker,
    position_secs: f64,
    duration_secs: f64,
    segments: &[SkipSegment],
    categories: &[S],
) -> Option<SkipAction> {
    tracker.find_segment_to_skip(position_secs, duration_secs, segments, categories)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn categories(list: &[&str]) -> Vec<String> {
        list.iter().map(|c| (*c).to_string()).collect()
    }

    fn seg(category: &str, start: f64, end: f64, uuid: &str) -> SkipSegment {
        SkipSegment {
            category: category.to_string(),
            start,
            end,
            uuid: uuid.to_string(),
        }
    }

    #[test]
    fn category_list_matches_old_nine_categories_in_order() {
        assert_eq!(
            SPONSORBLOCK_CATEGORIES,
            [
                "sponsor",
                "selfpromo",
                "interaction",
                "intro",
                "outro",
                "preview",
                "music_offtopic",
                "poi_highlight",
                "filler"
            ]
        );
        assert_eq!(all_categories().len(), 9);
        assert!(is_known_category("music_offtopic"));
        assert!(!is_known_category("SPONSOR"));
    }

    #[test]
    fn url_matches_old_endpoint_with_all_categories() {
        let url = skip_segments_url("dQw4w9WgXcQ");
        assert_eq!(
            url,
            "https://sponsor.ajay.app/api/skipSegments/?videoID=dQw4w9WgXcQ\
&category=sponsor&category=selfpromo&category=interaction&category=intro\
&category=outro&category=preview&category=music_offtopic\
&category=poi_highlight&category=filler&service=YouTube"
        );
    }

    #[test]
    fn url_encodes_video_id() {
        let url = skip_segments_url("a b&c");
        assert!(url.contains("videoID=a+b%26c"));
        assert_eq!(url.matches("category=").count(), 9);
        assert!(url.ends_with("service=YouTube"));
    }

    #[test]
    fn parses_old_wire_model_with_optional_fields() {
        let body = br#"[
            {
                "actionType": "skip",
                "category": "sponsor",
                "description": "paid promo",
                "locked": 1,
                "segment": [0.1, 0.25],
                "UUID": "abc-123",
                "videoDuration": 213.0,
                "votes": 12
            },
            {
                "category": "intro",
                "segment": [0.0, 0.05]
            },
            {
                "category": "outro",
                "segment": [0.9],
                "UUID": "short"
            },
            {
                "category": "filler",
                "segment": [0.5]
            }
        ]"#;
        let segments = parse_skip_segments_json(body).unwrap();
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0], seg("sponsor", 0.1, 0.25, "abc-123"));
        assert_eq!(segments[1], seg("intro", 0.0, 0.05, ""));
    }

    #[test]
    fn parses_null_or_missing_fields_robustly() {
        let body = br#"[
            {"category": null, "segment": null, "UUID": null, "videoDuration": null},
            {"segment": [0.2, 0.4], "description": null, "locked": null, "votes": null},
            {"category": "preview", "segment": [0.3, 0.6], "UUID": "u", "videoDuration": "1.0"}
        ]"#;
        // The malformed videoDuration on the last entry makes the whole array invalid
        // (strong JSON typing), which is surfaced as an error.
        assert!(parse_skip_segments_json(body).is_err());

        let ok = br#"[
            {"category": null, "segment": null, "UUID": null, "videoDuration": null},
            {"segment": [0.2, 0.4], "description": null, "locked": null, "votes": null}
        ]"#;
        let segments = parse_skip_segments_json(ok).unwrap();
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0], seg("", 0.2, 0.4, ""));
    }

    #[test]
    fn rejects_non_array_and_malformed_json() {
        assert!(parse_skip_segments_json(b"{}").is_err());
        assert!(parse_skip_segments_json(b"not json").is_err());
        assert!(parse_skip_segments_json(b"").is_err());
    }

    #[test]
    fn http_404_is_empty_list_and_other_statuses_are_errors() {
        let empty = decode_skip_segments_response(404, b"Not Found").unwrap();
        assert!(empty.is_empty());
        assert!(decode_skip_segments_response(403, b"forbidden").is_err());
        assert!(decode_skip_segments_response(500, b"boom").is_err());
        assert!(decode_skip_segments_response(200, b"[]")
            .unwrap()
            .is_empty());
        assert!(decode_skip_segments_response(200, b"bad").is_err());
    }

    #[test]
    fn retryable_statuses_are_408_429_and_5xx_only() {
        assert!(is_retryable_status(408));
        assert!(is_retryable_status(429));
        assert!(is_retryable_status(500));
        assert!(is_retryable_status(503));
        assert!(!is_retryable_status(400));
        assert!(!is_retryable_status(403));
        assert!(!is_retryable_status(404));
        assert_eq!(backoff_delay(1), Duration::from_millis(300));
        assert_eq!(backoff_delay(2), Duration::from_millis(600));
        assert_eq!(backoff_delay(3), Duration::from_millis(1200));
        assert_eq!(backoff_delay(20), Duration::from_millis(3000));
    }

    #[test]
    fn skips_inside_segment_with_150ms_padding() {
        let segments = vec![seg("sponsor", 0.10, 0.20, "u1")];
        let cats = categories(&["sponsor"]);
        let mut tracker = SkipTracker::new();

        assert_eq!(
            tracker.active_segment(15.0, 100.0, &segments, &cats),
            Some(SkipAction::Seek(20.15))
        );
        // Inclusive start.
        tracker.reset();
        assert_eq!(
            tracker.active_segment(10.0, 100.0, &segments, &cats),
            Some(SkipAction::Seek(20.15))
        );
        // Exclusive end.
        tracker.reset();
        assert_eq!(tracker.active_segment(20.0, 100.0, &segments, &cats), None);
        assert_eq!(tracker.active_segment(9.99, 100.0, &segments, &cats), None);
    }

    #[test]
    fn end_of_track_segment_returns_next_track() {
        let cats = categories(&["outro"]);
        let mut tracker = SkipTracker::new();
        // 99.5s end on a 100s track: end >= duration - 500ms.
        let at_threshold = vec![seg("outro", 0.90, 0.995, "u1")];
        assert_eq!(
            tracker.active_segment(95.0, 100.0, &at_threshold, &cats),
            Some(SkipAction::NextTrack)
        );
        // Even a tiny end-of-track tail triggers NextTrack.
        let mut tracker = SkipTracker::new();
        let tiny_tail = vec![seg("outro", 0.0, 0.996, "u1")];
        assert_eq!(
            tracker.active_segment(1.0, 100.0, &tiny_tail, &cats),
            Some(SkipAction::NextTrack)
        );
    }

    #[test]
    fn skips_only_enabled_categories() {
        let segments = vec![
            seg("sponsor", 0.10, 0.20, "u1"),
            seg("intro", 0.10, 0.20, "u2"),
        ];
        let mut tracker = SkipTracker::new();
        let enabled = categories(&["intro"]);
        assert_eq!(
            tracker.active_segment(15.0, 100.0, &segments, &enabled),
            Some(SkipAction::Seek(20.15))
        );

        let none: Vec<String> = Vec::new();
        let mut tracker = SkipTracker::new();
        assert_eq!(tracker.active_segment(15.0, 100.0, &segments, &none), None);

        let disabled = categories(&["filler"]);
        let mut tracker = SkipTracker::new();
        assert_eq!(
            tracker.active_segment(15.0, 100.0, &segments, &disabled),
            None
        );
    }

    #[test]
    fn cooldown_prevents_reskip_until_outside_segment_by_one_second() {
        let segments = vec![seg("sponsor", 0.10, 0.20, "u1")];
        let cats = categories(&["sponsor"]);
        let mut tracker = SkipTracker::new();

        // Skip at 15s -> seek to 20.15s.
        assert_eq!(
            tracker.active_segment(15.0, 100.0, &segments, &cats),
            Some(SkipAction::Seek(20.15))
        );
        assert!(tracker.last_skipped_key().is_some());

        // Even if playback is still inside the segment next tick (seek not yet applied),
        // the same segment is not skipped again.
        assert_eq!(tracker.active_segment(15.1, 100.0, &segments, &cats), None);
        // Within end + 1s (20.0s..21.0s): still blocked, and outside the segment.
        assert_eq!(tracker.active_segment(20.15, 100.0, &segments, &cats), None);
        assert_eq!(tracker.active_segment(20.5, 100.0, &segments, &cats), None);

        // Leaving the segment by more than 1s clears the key.
        assert_eq!(tracker.active_segment(21.5, 100.0, &segments, &cats), None);
        assert!(tracker.last_skipped_key().is_none());

        // Now the segment can trigger again if playback seeks back into it.
        assert_eq!(
            tracker.active_segment(15.0, 100.0, &segments, &cats),
            Some(SkipAction::Seek(20.15))
        );
    }

    #[test]
    fn cooldown_resets_by_rewinding_before_start_minus_one_second() {
        let segments = vec![seg("sponsor", 0.10, 0.20, "u1")];
        let cats = categories(&["sponsor"]);
        let mut tracker = SkipTracker::new();
        assert_eq!(
            tracker.active_segment(15.0, 100.0, &segments, &cats),
            Some(SkipAction::Seek(20.15))
        );
        // position 8.5s < start(10s) - 1s clears the key.
        assert_eq!(tracker.active_segment(8.5, 100.0, &segments, &cats), None);
        assert!(tracker.last_skipped_key().is_none());
    }

    #[test]
    fn ignores_invalid_duration_and_non_finite_segments() {
        let segments = vec![
            seg("sponsor", f64::NAN, 0.2, "nan"),
            seg("sponsor", 0.1, f64::INFINITY, "inf"),
            seg("sponsor", 0.3, 0.3, "empty"),
            seg("sponsor", 0.5, 0.2, "reversed"),
        ];
        let cats = categories(&["sponsor"]);
        let mut tracker = SkipTracker::new();
        assert_eq!(tracker.active_segment(15.0, 0.0, &segments, &cats), None);
        assert_eq!(tracker.active_segment(15.0, -5.0, &segments, &cats), None);
        assert_eq!(
            tracker.active_segment(f64::NAN, 100.0, &segments, &cats),
            None
        );
        assert_eq!(tracker.active_segment(15.0, 100.0, &segments, &cats), None);
        // +150 ms padding is clamped to duration.
        let tail = vec![seg("outro", 0.0, 0.90, "u1")];
        let mut tracker = SkipTracker::new();
        let cats = categories(&["outro"]);
        assert_eq!(
            tracker.active_segment(10.0, 100.0, &tail, &cats),
            Some(SkipAction::Seek(90.15))
        );
    }

    #[test]
    fn free_functions_delegate_to_tracker() {
        let segments = vec![seg("filler", 0.25, 0.5, "u1")];
        let cats = categories(&["filler"]);
        let mut tracker = SkipTracker::new();
        assert_eq!(
            find_segment_to_skip(&mut tracker, 30.0, 100.0, &segments, &cats),
            Some(SkipAction::Seek(50.15))
        );
        assert_eq!(
            active_segment(&mut tracker, 30.0, 100.0, &segments, &cats),
            None
        );
    }
}
