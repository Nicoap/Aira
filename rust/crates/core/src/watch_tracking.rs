//! YouTube playback telemetry (`videostatsPlaybackUrl` / `videostatsWatchtimeUrl`).
//!
//! The InnerTube `player` response carries a `playbackTracking` block whose base URLs
//! already include the stream-binding parameters (`docid`, `ei`, `ns`, `plid`, `of`, `vm`,
//! `len`, ...). YouTube's official player appends a per-playback `cpn` (content playback
//! nonce) plus `ver=2`, `cmt`, `st`, `et`, `final` and requests those URLs with the signed-in
//! browser cookies; the server then records watch time / history for the account.
//!
//! The desktop client resolves a fresh tracking block from the signed-in Music player
//! when playback starts, then sends those URLs with the signed-in browser cookies; the
//! server then records watch time / history for the account. Stream resolvers use
//! anonymous or unsigned player responses, so their tracking blocks are not trusted.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

/// Seed pending telemetry for a YouTube video ID. The tracking block stays empty until
/// the signed-in Music player lookup fills it in; local paths or app-specific row IDs
/// must never be submitted to the player API.
pub fn playback_seed(video_id: &str, itag: u32) -> Option<(PlaybackTracking, u32)> {
    (video_id.len() == 11
        && video_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
    .then(|| (PlaybackTracking::default(), itag))
}

/// Base URLs from a player response's `playbackTracking` object.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlaybackTracking {
    pub playback_url: Option<String>,
    pub watchtime_url: Option<String>,
    pub delayplay_url: Option<String>,
    pub atr_url: Option<String>,
    pub qoe_url: Option<String>,
    pub ptracking_url: Option<String>,
}

impl PlaybackTracking {
    /// Extract `playbackTracking.*Url.baseUrl` from an InnerTube player response.
    pub fn from_player_response(root: &Value) -> Self {
        let read = |name: &str| {
            root.pointer(&format!("/playbackTracking/{name}/baseUrl"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        Self {
            playback_url: read("videostatsPlaybackUrl"),
            watchtime_url: read("videostatsWatchtimeUrl"),
            delayplay_url: read("videostatsDelayplayUrl"),
            atr_url: read("atrUrl"),
            qoe_url: read("qoeUrl"),
            ptracking_url: read("ptrackingUrl"),
        }
    }

    /// True when at least one of the two main videostats beacons is present.
    pub fn is_usable(&self) -> bool {
        self.playback_url
            .as_deref()
            .is_some_and(is_trusted_stats_url)
            || self
                .watchtime_url
                .as_deref()
                .is_some_and(is_trusted_stats_url)
    }
}

/// A single telemetry GET to issue in the background.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchPing {
    pub kind: &'static str,
    pub url: String,
}

/// Per-playback CPN (16 chars from YouTube's base64url-style alphabet).
pub fn new_cpn() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u64;
    cpn_from_seed(nanos ^ (seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)) ^ (pid << 32))
}

/// Deterministic CPN generator for tests (SplitMix64 over the 64-char alphabet).
pub fn cpn_from_seed(seed: u64) -> String {
    const ALPHABET: &[u8; 64] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_";
    let mut state = seed;
    let mut out = String::with_capacity(16);
    for _ in 0..16 {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        out.push(ALPHABET[(z & 63) as usize] as char);
    }
    out
}

/// `cpn` must be 16 alphabet characters (same rule as YouTube's player).
pub fn is_valid_cpn(cpn: &str) -> bool {
    cpn.len() == 16
        && cpn
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Only send the user's cookie to HTTPS YouTube-owned telemetry hosts.
pub fn is_trusted_stats_url(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return false;
    }
    let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    let path = url.path();
    match host.as_str() {
        "s.youtube.com" => path.starts_with("/api/stats/"),
        "www.youtube.com" => path.starts_with("/api/stats/") || path.starts_with("/ptracking"),
        "music.youtube.com" => path.starts_with("/api/stats/") || path.starts_with("/ptracking"),
        _ => false,
    }
}

fn seconds(ms: i64) -> String {
    format!("{:.3}", ms.max(0) as f64 / 1000.0)
}

fn set_query(base: &str, params: &[(&str, String)]) -> Option<String> {
    let mut url = reqwest::Url::parse(base).ok()?;
    for (key, value) in params {
        let existing: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| k != key)
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        url.query_pairs_mut().clear().extend_pairs(existing);
        url.query_pairs_mut().append_pair(key, value);
    }
    Some(url.into())
}

fn music_stats_url(base: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(base).ok()?;
    url.set_host(Some("music.youtube.com")).ok()?;
    let mut params = vec![("c", "WEB_REMIX".to_owned())];
    if !url.query_pairs().any(|(k, _)| k == "el") {
        params.push(("el", "detailpage".to_owned()));
    }
    set_query(url.as_str(), &params)
}

/// Watchtime beacons require both URLs and a valid CPN.
pub fn is_valid_tracking(tracking: &PlaybackTracking) -> bool {
    tracking
        .playback_url
        .as_deref()
        .is_some_and(is_trusted_stats_url)
        && tracking
            .watchtime_url
            .as_deref()
            .is_some_and(is_trusted_stats_url)
}

/// Playback-start beacon (`videostatsPlaybackUrl`, marks the play and binds the CPN).
pub fn playback_ping(
    tracking: &PlaybackTracking,
    cpn: &str,
    position_ms: i64,
    format_itag: u32,
) -> Option<WatchPing> {
    if !is_valid_cpn(cpn) {
        return None;
    }
    let base = tracking.playback_url.as_deref()?;
    if !is_trusted_stats_url(base) {
        return None;
    }
    let base = music_stats_url(base)?;
    let mut params = vec![
        ("cpn", cpn.to_string()),
        ("ver", "2".to_string()),
        ("cmt", seconds(position_ms)),
        ("rt", "0".to_string()),
        ("rtn", "0".to_string()),
    ];
    if format_itag != 0 {
        params.push(("fmt", format_itag.to_string()));
    }
    let url = set_query(&base, &params)?;
    Some(WatchPing {
        kind: "playback",
        url,
    })
}

/// Watch-time beacon (`videostatsWatchtimeUrl`) for the played range `[start_ms, position_ms]`.
pub fn watchtime_ping(
    tracking: &PlaybackTracking,
    cpn: &str,
    start_ms: i64,
    position_ms: i64,
    final_ping: bool,
) -> Option<WatchPing> {
    if !is_valid_cpn(cpn) {
        return None;
    }
    let base = tracking.watchtime_url.as_deref()?;
    if !is_trusted_stats_url(base) {
        return None;
    }
    let base = music_stats_url(base)?;
    let position_ms = position_ms.max(0);
    let start_ms = start_ms.max(0).min(position_ms);
    let mut params = vec![
        ("cpn", cpn.to_string()),
        ("ver", "2".to_string()),
        ("cmt", seconds(position_ms)),
        ("st", seconds(start_ms)),
        ("et", seconds(position_ms)),
    ];
    if final_ping {
        params.push(("final", "1".to_string()));
    }
    let url = set_query(&base, &params)?;
    Some(WatchPing {
        kind: if final_ping {
            "watchtime_final"
        } else {
            "watchtime"
        },
        url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_tracking() -> PlaybackTracking {
        PlaybackTracking {
            playback_url: Some(
                "https://s.youtube.com/api/stats/playback?docid=dQw4w9WgXcQ&ei=abc123&ns=yt&plid=PLID&el=detailpage&len=214&of=OFF&vm=VMTOKEN"
                    .into(),
            ),
            watchtime_url: Some(
                "https://s.youtube.com/api/stats/watchtime?docid=dQw4w9WgXcQ&ei=abc123&ns=yt&plid=PLID&el=detailpage&len=214&of=OFF&vm=VMTOKEN"
                    .into(),
            ),
            ..PlaybackTracking::default()
        }
    }

    #[test]
    fn cpn_shape_and_determinism() {
        let a = cpn_from_seed(42);
        let b = cpn_from_seed(42);
        let c = new_cpn();
        assert_eq!(a, b);
        assert!(is_valid_cpn(&a));
        assert!(is_valid_cpn(&c));
        assert_ne!(a, c);
        assert!(!is_valid_cpn("short"));
        assert!(!is_valid_cpn("0123456789abcdef!"));
    }

    #[test]
    fn parses_playback_tracking_and_ignores_missing() {
        let root = json!({
            "playbackTracking": {
                "videostatsPlaybackUrl": {"baseUrl": "https://s.youtube.com/api/stats/playback?docid=x&vm=1"},
                "videostatsWatchtimeUrl": {"baseUrl": "https://s.youtube.com/api/stats/watchtime?docid=x&vm=1"},
                "videostatsDelayplayUrl": {"baseUrl": "https://s.youtube.com/api/stats/delayplay?docid=x"},
                "atrUrl": {"baseUrl": "https://s.youtube.com/api/stats/atr?docid=x", "elapsedMediaTimeSeconds": 5}
            }
        });
        let t = PlaybackTracking::from_player_response(&root);
        assert!(t.is_usable());
        assert!(is_valid_tracking(&t));
        assert_eq!(
            t.playback_url.as_deref(),
            Some("https://s.youtube.com/api/stats/playback?docid=x&vm=1")
        );
        assert!(t.delayplay_url.is_some());
        assert!(t.atr_url.is_some());
        assert!(t.qoe_url.is_none());
        assert!(!PlaybackTracking::from_player_response(&json!({})).is_usable());
    }

    #[test]
    fn playback_ping_appends_required_params_and_keeps_binding() {
        let t = sample_tracking();
        let cpn = cpn_from_seed(7);
        let ping = playback_ping(&t, &cpn, 1234, 251).unwrap();
        let url = reqwest::Url::parse(&ping.url).unwrap();
        let pairs: std::collections::HashMap<_, _> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(pairs.get("cpn").map(String::as_str), Some(cpn.as_str()));
        assert_eq!(pairs.get("ver").map(String::as_str), Some("2"));
        assert_eq!(pairs.get("cmt").map(String::as_str), Some("1.234"));
        assert_eq!(pairs.get("fmt").map(String::as_str), Some("251"));
        assert_eq!(pairs.get("docid").map(String::as_str), Some("dQw4w9WgXcQ"));
        assert_eq!(pairs.get("vm").map(String::as_str), Some("VMTOKEN"));
        assert_eq!(
            url.query_pairs().filter(|(k, _)| k == "el").count(),
            1,
            "existing el must not be duplicated"
        );
    }

    #[test]
    fn playback_seed_only_accepts_youtube_ids_and_never_reuses_stream_tracking() {
        let (seed, itag) = playback_seed("Abc_123-xyZ", 0).unwrap();
        assert!(
            !is_valid_tracking(&seed),
            "signed-in lookup must supply account-bound URLs"
        );
        assert!(seed.playback_url.is_none());
        assert_eq!(itag, 0);
        assert!(playback_seed("C:/song.mp3", 0).is_none());
        assert!(playback_seed("ambiguous", 0).is_none());
        let ping = playback_ping(&sample_tracking(), &cpn_from_seed(1), 0, itag).unwrap();
        assert!(!ping.url.contains("fmt="));
    }

    #[test]
    fn both_beacons_target_music_with_one_client_and_one_nonce() {
        let mut tracking = sample_tracking();
        tracking
            .playback_url
            .as_mut()
            .unwrap()
            .push_str("&c=VISIONOS");
        let cpn = cpn_from_seed(42);
        for ping in [
            playback_ping(&tracking, &cpn, 0, 251).unwrap(),
            watchtime_ping(&tracking, &cpn, 0, 5500, false).unwrap(),
        ] {
            let url = reqwest::Url::parse(&ping.url).unwrap();
            assert_eq!(url.host_str(), Some("music.youtube.com"));
            for (key, value) in [("c", "WEB_REMIX"), ("cpn", cpn.as_str())] {
                let values: Vec<_> = url
                    .query_pairs()
                    .filter(|(k, _)| k == key)
                    .map(|(_, v)| v.into_owned())
                    .collect();
                assert_eq!(values, [value]);
            }
        }
        assert!(!is_trusted_stats_url(
            "https://music.youtube.com:8443/api/stats/playback"
        ));
    }

    #[test]
    fn watchtime_ping_includes_range_and_final_flag() {
        let t = sample_tracking();
        let cpn = cpn_from_seed(9);
        let heartbeat = watchtime_ping(&t, &cpn, 20_000, 41_500, false).unwrap();
        let url = reqwest::Url::parse(&heartbeat.url).unwrap();
        let pairs: std::collections::HashMap<_, _> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(pairs.get("st").map(String::as_str), Some("20.000"));
        assert_eq!(pairs.get("et").map(String::as_str), Some("41.500"));
        assert_eq!(pairs.get("cmt").map(String::as_str), Some("41.500"));
        assert!(!pairs.contains_key("final"));
        assert_eq!(heartbeat.kind, "watchtime");

        let end = watchtime_ping(&t, &cpn, 20_000, 213_500, true).unwrap();
        let url = reqwest::Url::parse(&end.url).unwrap();
        let final_param = url
            .query_pairs()
            .find(|(k, _)| k == "final")
            .map(|(_, v)| v.into_owned());
        assert_eq!(final_param.as_deref(), Some("1"));
        assert_eq!(end.kind, "watchtime_final");
    }

    #[test]
    fn rejects_untrusted_or_insecure_urls_and_bad_cpn() {
        let cpn = cpn_from_seed(1);
        let mut bad = sample_tracking();
        bad.playback_url = Some("https://evil.example/api/stats/playback?docid=x".into());
        bad.watchtime_url = None;
        assert!(!bad.is_usable());
        assert!(!is_valid_tracking(&bad));
        assert!(playback_ping(&bad, &cpn, 0, 251).is_none());

        let mut http = sample_tracking();
        http.watchtime_url = Some("http://s.youtube.com/api/stats/watchtime?docid=x".into());
        assert!(!is_valid_tracking(&http));
        assert!(watchtime_ping(&http, &cpn, 0, 1000, true).is_none());

        let good = sample_tracking();
        assert!(playback_ping(&good, "bad-cpn", 0, 251).is_none());
        assert!(watchtime_ping(&good, "bad-cpn", 0, 1000, false).is_none());
        assert!(is_trusted_stats_url(
            "https://www.youtube.com/ptracking?video_id=x"
        ));
        assert!(!is_trusted_stats_url("https://www.youtube.com/watch?v=x"));
        assert!(!is_trusted_stats_url(
            "https://s.youtube.com.evil.example/api/stats/watchtime"
        ));
    }
}
