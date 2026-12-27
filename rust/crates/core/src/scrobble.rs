//! Scrobbling parity module for the legacy Kotlin/JVM backend.
//!
//! Implements:
//! - Last.fm REST client (`auth.getMobileSession`, `track.updateNowPlaying`,
//!   `track.scrobble`) with MD5 request signing.
//! - ListenBrainz client (`playing_now` and `single` submits).
//! - The legacy scrobble eligibility rule (duration >= 30s and listened >= 50%
//!   of duration or >= 4 minutes).
//! - A `ScrobbleManager` with per-session now-playing / scrobble dispatch,
//!   invalid-session handling and a persistent-capable offline queue for
//!   transient failures.
//!
//! Secrets (API secret, password, session key, user token) are never included
//! in error messages or `Debug` output.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use crate::models::LikeStatus;

/// Default Last.fm REST root (same endpoint as the Kotlin client).
pub const LASTFM_API_ROOT: &str = "https://ws.audioscrobbler.com/2.0/";
/// Default ListenBrainz submit-listens endpoint.
pub const LISTENBRAINZ_SUBMIT_URL: &str = "https://api.listenbrainz.org/1/submit-listens";

/// Tracks shorter than this are never scrobbled.
pub const MIN_SCROBBLE_DURATION_SECS: u64 = 30;
/// Fallback listening threshold (4 minutes).
pub const SCROBBLE_FALLBACK_SECS: u64 = 240;

// ---------------------------------------------------------------------------
// Eligibility
// ---------------------------------------------------------------------------

/// Legacy eligibility rule from `JvmMediaPlayerHandlerImpl`:
/// `duration >= 30 && (listened >= duration / 2 || listened >= 240)`.
///
/// Integer division on `duration / 2` matches the Kotlin behavior.
pub fn is_scrobble_eligible(duration_seconds: u64, listened_seconds: u64) -> bool {
    if duration_seconds < MIN_SCROBBLE_DURATION_SECS {
        return false;
    }
    let half = duration_seconds / 2;
    listened_seconds >= half || listened_seconds >= SCROBBLE_FALLBACK_SECS
}

/// Legacy timestamp rule: the scrobble timestamp is when playback started
/// (`now - listenedSeconds`), not when it ended.
pub fn started_at_epoch_seconds(now_epoch_seconds: i64, listened_seconds: u64) -> i64 {
    let listened = i64::try_from(listened_seconds).unwrap_or(i64::MAX);
    now_epoch_seconds.saturating_sub(listened)
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrobbleErrorKind {
    /// Network failure, timeout, HTTP 5xx/429 or a retryable service error.
    Transient,
    /// Invalid request, missing configuration or non-retryable API error.
    Permanent,
    /// Last.fm rejected the session key (API error 9); the session must be
    /// cleared and the user must log in again.
    InvalidSession,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScrobbleError {
    kind: ScrobbleErrorKind,
    message: String,
}

impl ScrobbleError {
    pub fn transient(message: impl Into<String>) -> Self {
        Self {
            kind: ScrobbleErrorKind::Transient,
            message: message.into(),
        }
    }

    pub fn permanent(message: impl Into<String>) -> Self {
        Self {
            kind: ScrobbleErrorKind::Permanent,
            message: message.into(),
        }
    }

    pub fn invalid_session(message: impl Into<String>) -> Self {
        Self {
            kind: ScrobbleErrorKind::InvalidSession,
            message: message.into(),
        }
    }

    pub fn kind(&self) -> ScrobbleErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    /// Whether a client call may be retried (network/server errors).
    pub fn is_retryable(&self) -> bool {
        matches!(self.kind, ScrobbleErrorKind::Transient)
    }

    pub fn is_invalid_session(&self) -> bool {
        matches!(self.kind, ScrobbleErrorKind::InvalidSession)
    }
}

impl fmt::Display for ScrobbleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ScrobbleError {}

/// Legacy `ScrobbleManager.handleLastFmFailure` check. Kept public for callers
/// that still handle raw error strings.
pub fn is_invalid_lastfm_session_message(message: &str) -> bool {
    message.contains("Invalid session key")
        || message.contains("\"error\":9")
        || message.contains("error 9")
}

// ---------------------------------------------------------------------------
// Retry configuration and HTTP helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryConfig {
    /// Number of retries after the initial attempt. Legacy clients used 2.
    pub max_retries: u32,
    /// Base delay for exponential backoff (`base * 2^attempt`).
    pub base_delay: Duration,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_retries: 2,
            base_delay: Duration::from_millis(1000),
        }
    }
}

impl RetryConfig {
    pub const fn none() -> Self {
        Self {
            max_retries: 0,
            base_delay: Duration::ZERO,
        }
    }

    pub fn delay_for_attempt(&self, attempt: u32) -> Duration {
        let factor = 1u32 << attempt.min(16);
        self.base_delay.saturating_mul(factor)
    }
}

fn classify_http_status(service: &str, method: &str, status: reqwest::StatusCode) -> ScrobbleError {
    let code = status.as_u16();
    let message = format!("{service} {method} HTTP {code}");
    if status.is_server_error() || code == 429 || code == 408 {
        ScrobbleError::transient(message)
    } else {
        ScrobbleError::permanent(message)
    }
}

fn sanitize_reqwest_error(error: reqwest::Error) -> String {
    // `without_url` strips the URL; request bodies/headers (secrets) are never
    // part of reqwest's Display output.
    error.without_url().to_string()
}

fn blank(value: &str) -> bool {
    value.trim().is_empty()
}

fn optional_album(album: Option<&str>) -> Option<&str> {
    album.filter(|value| !blank(value))
}

fn build_scrobble_http_client(
    service: &str,
    proxy_url: Option<&str>,
    connect_timeout: Duration,
    request_timeout: Duration,
) -> anyhow::Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(request_timeout);
    if let Some(url) = proxy_url.map(str::trim).filter(|url| !url.is_empty()) {
        let proxy = reqwest::Proxy::all(url)
            .map_err(|_| anyhow::anyhow!("invalid {service} proxy URL"))?;
        builder = builder.proxy(proxy);
    }
    builder.build().map_err(|error| {
        anyhow::anyhow!(
            "failed to build {service} HTTP client: {}",
            sanitize_reqwest_error(error)
        )
    })
}

// ---------------------------------------------------------------------------
// Self-contained MD5 (RFC 1321) for Last.fm `api_sig`
// ---------------------------------------------------------------------------

fn md5_hex(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut message = Vec::with_capacity(input.len() + 72);
    message.extend_from_slice(input);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_le_bytes());

    for chunk in message.chunks_exact(64) {
        let mut words = [0u32; 16];
        for (index, word) in chunk.chunks_exact(4).enumerate() {
            words[index] = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
        }

        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let x = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(words[g]);
            b = b.wrapping_add(x.rotate_left(S[i]));
            a = temp;
        }

        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = String::with_capacity(32);
    for word in [a0, b0, c0, d0] {
        for byte in word.to_le_bytes() {
            out.push_str(&format!("{byte:02x}"));
        }
    }
    out
}

/// Last.fm signing: all params except `format`, sorted by key, concatenated
/// as `key1value1key2value2...` plus the application secret, then MD5 hex.
fn sign_params(api_secret: &str, params: &BTreeMap<String, String>) -> String {
    let mut base = String::new();
    for (key, value) in params {
        if key == "format" {
            continue;
        }
        base.push_str(key);
        base.push_str(value);
    }
    base.push_str(api_secret);
    md5_hex(base.as_bytes())
}

// ---------------------------------------------------------------------------
// Last.fm client
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct LastFmConfig {
    pub api_key: String,
    pub api_secret: String,
    pub base_url: String,
    pub retry: RetryConfig,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    /// Optional reqwest-compatible proxy URL (see `crate::network::proxy_url`).
    pub proxy_url: Option<String>,
}

impl LastFmConfig {
    pub fn new(api_key: impl Into<String>, api_secret: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            api_secret: api_secret.into(),
            base_url: LASTFM_API_ROOT.to_string(),
            retry: RetryConfig::default(),
            connect_timeout: Duration::from_secs(8),
            request_timeout: Duration::from_secs(15),
            proxy_url: None,
        }
    }

    pub fn with_proxy_url(mut self, proxy_url: impl Into<String>) -> Self {
        let proxy_url = proxy_url.into();
        self.proxy_url = if blank(&proxy_url) {
            None
        } else {
            Some(proxy_url)
        };
        self
    }
}

impl fmt::Debug for LastFmConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LastFmConfig")
            .field("api_key", &"<redacted>")
            .field("api_secret", &"<redacted>")
            .field("base_url", &self.base_url)
            .field("retry", &self.retry)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .field(
                "proxy_url",
                &self.proxy_url.as_ref().map(|_| "<configured>"),
            )
            .finish()
    }
}

#[derive(Clone)]
pub struct LastFmClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    api_secret: String,
    retry: RetryConfig,
}

impl fmt::Debug for LastFmClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LastFmClient")
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("api_secret", &"<redacted>")
            .field("retry", &self.retry)
            .finish_non_exhaustive()
    }
}

impl LastFmClient {
    pub fn new(api_key: impl Into<String>, api_secret: impl Into<String>) -> anyhow::Result<Self> {
        Self::with_config(LastFmConfig::new(api_key, api_secret))
    }

    pub fn with_base_url(
        api_key: impl Into<String>,
        api_secret: impl Into<String>,
        base_url: impl Into<String>,
    ) -> anyhow::Result<Self> {
        let mut config = LastFmConfig::new(api_key, api_secret);
        config.base_url = base_url.into();
        Self::with_config(config)
    }

    /// Builds a client using the app's persisted proxy settings.
    pub fn with_network_config(
        api_key: impl Into<String>,
        api_secret: impl Into<String>,
        network: &crate::settings::NetworkSettings,
    ) -> anyhow::Result<Self> {
        let mut config = LastFmConfig::new(api_key, api_secret);
        config.proxy_url = crate::network::proxy_url(network)?;
        Self::with_config(config)
    }

    pub fn with_network(
        api_key: impl Into<String>,
        api_secret: impl Into<String>,
        network: &crate::settings::NetworkSettings,
    ) -> anyhow::Result<Self> {
        Self::with_network_config(api_key, api_secret, network)
    }

    pub fn with_config(config: LastFmConfig) -> anyhow::Result<Self> {
        let http = build_scrobble_http_client(
            "Last.fm",
            config.proxy_url.as_deref(),
            config.connect_timeout,
            config.request_timeout,
        )?;
        Ok(Self {
            http,
            base_url: config.base_url,
            api_key: config.api_key,
            api_secret: config.api_secret,
            retry: config.retry,
        })
    }

    /// Same semantics as Kotlin `LastFmApi.isConfigured`.
    pub fn is_configured(&self) -> bool {
        !blank(&self.api_key) && !blank(&self.api_secret)
    }

    pub fn set_credentials(&mut self, api_key: impl Into<String>, api_secret: impl Into<String>) {
        self.api_key = api_key.into();
        self.api_secret = api_secret.into();
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Exchange username/password once for a permanent session key.
    /// The password is only used for this request and is never persisted.
    pub async fn get_mobile_session(
        &self,
        username: &str,
        password: &str,
    ) -> Result<String, ScrobbleError> {
        if !self.is_configured() {
            return Err(ScrobbleError::permanent(
                "Last.fm not configured (missing API key/secret)",
            ));
        }
        let mut params = BTreeMap::new();
        params.insert("method".into(), "auth.getMobileSession".into());
        params.insert("api_key".into(), self.api_key.clone());
        params.insert("username".into(), username.to_string());
        params.insert("password".into(), password.to_string());

        let value = self.post_signed("auth.getMobileSession", params).await?;
        value
            .get("session")
            .and_then(|session| session.get("key"))
            .and_then(Value::as_str)
            .filter(|key| !blank(key))
            .map(str::to_owned)
            .ok_or_else(|| {
                ScrobbleError::permanent(
                    "Last.fm auth.getMobileSession response missing session.key",
                )
            })
    }

    pub async fn update_now_playing(
        &self,
        session_key: &str,
        artist: &str,
        track: &str,
        album: Option<&str>,
    ) -> Result<(), ScrobbleError> {
        if !self.is_configured() {
            return Err(ScrobbleError::permanent(
                "Last.fm not configured (missing API key/secret)",
            ));
        }
        if blank(session_key) {
            return Err(ScrobbleError::permanent("Last.fm session key is empty"));
        }
        let mut params = BTreeMap::new();
        params.insert("method".into(), "track.updateNowPlaying".into());
        params.insert("api_key".into(), self.api_key.clone());
        params.insert("sk".into(), session_key.to_string());
        params.insert("artist".into(), artist.to_string());
        params.insert("track".into(), track.to_string());
        if let Some(album) = optional_album(album) {
            params.insert("album".into(), album.to_string());
        }
        self.post_signed("track.updateNowPlaying", params)
            .await
            .map(|_| ())
    }

    pub async fn set_loved(
        &self,
        session_key: &str,
        track: &ScrobbleTrack,
        loved: bool,
    ) -> Result<(), ScrobbleError> {
        if !self.is_configured() || blank(session_key) || !track.is_valid() {
            return Err(ScrobbleError::permanent("Missing Last.fm credentials or track"));
        }
        let method = if loved { "track.love" } else { "track.unlove" };
        let params = BTreeMap::from([
            ("method".into(), method.into()),
            ("api_key".into(), self.api_key.clone()),
            ("sk".into(), session_key.into()),
            ("artist".into(), track.artist.clone()),
            ("track".into(), track.title.clone()),
        ]);
        self.post_signed(method, params).await.map(|_| ())
    }

    /// `timestamp_seconds` is when the track started playing (epoch UTC).
    pub async fn scrobble(
        &self,
        session_key: &str,
        artist: &str,
        track: &str,
        album: Option<&str>,
        timestamp_seconds: i64,
    ) -> Result<(), ScrobbleError> {
        if !self.is_configured() {
            return Err(ScrobbleError::permanent(
                "Last.fm not configured (missing API key/secret)",
            ));
        }
        if blank(session_key) {
            return Err(ScrobbleError::permanent("Last.fm session key is empty"));
        }
        let mut params = BTreeMap::new();
        params.insert("method".into(), "track.scrobble".into());
        params.insert("api_key".into(), self.api_key.clone());
        params.insert("sk".into(), session_key.to_string());
        params.insert("artist".into(), artist.to_string());
        params.insert("track".into(), track.to_string());
        params.insert("timestamp".into(), timestamp_seconds.to_string());
        if let Some(album) = optional_album(album) {
            params.insert("album".into(), album.to_string());
        }
        self.post_signed("track.scrobble", params).await.map(|_| ())
    }

    async fn post_signed(
        &self,
        method: &str,
        mut params: BTreeMap<String, String>,
    ) -> Result<Value, ScrobbleError> {
        let signature = sign_params(&self.api_secret, &params);
        params.insert("api_sig".into(), signature);
        params.insert("format".into(), "json".into());
        self.post_form_with_retry(method, &params).await
    }

    async fn post_form_with_retry(
        &self,
        method: &str,
        params: &BTreeMap<String, String>,
    ) -> Result<Value, ScrobbleError> {
        let mut attempt: u32 = 0;
        loop {
            match self.post_form_once(method, params).await {
                Ok(value) => return Ok(value),
                Err(error) if error.is_retryable() && attempt < self.retry.max_retries => {
                    let delay = self.retry.delay_for_attempt(attempt);
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn post_form_once(
        &self,
        method: &str,
        params: &BTreeMap<String, String>,
    ) -> Result<Value, ScrobbleError> {
        let response = self
            .http
            .post(&self.base_url)
            .form(params)
            .send()
            .await
            .map_err(|error| {
                ScrobbleError::transient(format!(
                    "Last.fm {method} request failed: {}",
                    sanitize_reqwest_error(error)
                ))
            })?;
        let status = response.status();
        let body = response.text().await.map_err(|error| {
            ScrobbleError::transient(format!(
                "Last.fm {method} response read failed: {}",
                sanitize_reqwest_error(error)
            ))
        })?;
        let parsed: Option<Value> = if body.trim().is_empty() {
            None
        } else {
            serde_json::from_str(&body).ok()
        };

        if let Some(value) = parsed.as_ref() {
            if let Some(error) = parse_lastfm_api_error(method, value) {
                return Err(error);
            }
        }
        if !status.is_success() {
            return Err(classify_http_status("Last.fm", method, status));
        }
        Ok(parsed.unwrap_or(Value::Null))
    }
}

fn parse_lastfm_api_error(method: &str, value: &Value) -> Option<ScrobbleError> {
    let code_value = value.get("error")?;
    let code = code_value
        .as_i64()
        .or_else(|| code_value.as_str().and_then(|text| text.parse().ok()))?;
    let api_message = value
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let message = if api_message.is_empty() {
        format!("Last.fm {method} error {code}")
    } else {
        format!("Last.fm {method} error {code}: {api_message}")
    };
    Some(match code {
        9 => ScrobbleError::invalid_session(message),
        8 | 11 | 16 | 29 => ScrobbleError::transient(message),
        _ => ScrobbleError::permanent(message),
    })
}

// ---------------------------------------------------------------------------
// ListenBrainz client
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct ListenBrainzConfig {
    pub submit_url: String,
    pub retry: RetryConfig,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    /// Optional reqwest-compatible proxy URL (see `crate::network::proxy_url`).
    pub proxy_url: Option<String>,
}

impl Default for ListenBrainzConfig {
    fn default() -> Self {
        Self {
            submit_url: LISTENBRAINZ_SUBMIT_URL.to_string(),
            retry: RetryConfig::default(),
            connect_timeout: Duration::from_secs(8),
            request_timeout: Duration::from_secs(15),
            proxy_url: None,
        }
    }
}

impl ListenBrainzConfig {
    pub fn with_proxy_url(mut self, proxy_url: impl Into<String>) -> Self {
        let proxy_url = proxy_url.into();
        self.proxy_url = if blank(&proxy_url) {
            None
        } else {
            Some(proxy_url)
        };
        self
    }
}

impl fmt::Debug for ListenBrainzConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListenBrainzConfig")
            .field("submit_url", &self.submit_url)
            .field("retry", &self.retry)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .field(
                "proxy_url",
                &self.proxy_url.as_ref().map(|_| "<configured>"),
            )
            .finish()
    }
}

#[derive(Clone)]
pub struct ListenBrainzClient {
    http: reqwest::Client,
    submit_url: String,
    retry: RetryConfig,
}

impl fmt::Debug for ListenBrainzClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListenBrainzClient")
            .field("submit_url", &self.submit_url)
            .field("retry", &self.retry)
            .finish_non_exhaustive()
    }
}

impl ListenBrainzClient {
    pub fn new() -> anyhow::Result<Self> {
        Self::with_config(ListenBrainzConfig::default())
    }

    pub fn with_submit_url(submit_url: impl Into<String>) -> anyhow::Result<Self> {
        let mut config = ListenBrainzConfig::default();
        config.submit_url = submit_url.into();
        Self::with_config(config)
    }

    pub fn with_network(network: &crate::settings::NetworkSettings) -> anyhow::Result<Self> {
        let mut config = ListenBrainzConfig::default();
        config.proxy_url = crate::network::proxy_url(network)?;
        Self::with_config(config)
    }

    pub fn with_config(config: ListenBrainzConfig) -> anyhow::Result<Self> {
        let http = build_scrobble_http_client(
            "ListenBrainz",
            config.proxy_url.as_deref(),
            config.connect_timeout,
            config.request_timeout,
        )?;
        Ok(Self {
            http,
            submit_url: config.submit_url,
            retry: config.retry,
        })
    }

    pub fn submit_url(&self) -> &str {
        &self.submit_url
    }

    pub async fn submit_now_playing(
        &self,
        user_token: &str,
        artist: &str,
        track: &str,
        album: Option<&str>,
    ) -> Result<(), ScrobbleError> {
        let body = json!({
            "listen_type": "playing_now",
            "payload": [{
                "track_metadata": listenbrainz_metadata(artist, track, album),
            }],
        });
        self.submit(&self.submit_url, user_token, &body, "playing_now").await
    }

    pub async fn submit_listen(
        &self,
        user_token: &str,
        artist: &str,
        track: &str,
        album: Option<&str>,
        listened_at_seconds: i64,
    ) -> Result<(), ScrobbleError> {
        let body = json!({
            "listen_type": "single",
            "payload": [{
                "listened_at": listened_at_seconds,
                "track_metadata": listenbrainz_metadata(artist, track, album),
            }],
        });
        self.submit(&self.submit_url, user_token, &body, "submit-listens").await
    }

    pub async fn submit_feedback(
        &self,
        user_token: &str,
        track: &ScrobbleTrack,
        rating: LikeStatus,
    ) -> Result<(), ScrobbleError> {
        if blank(user_token) || !track.is_valid() {
            return Err(ScrobbleError::permanent("Missing ListenBrainz token or track"));
        }
        let root = self.submit_url.trim_end_matches('/').strip_suffix("/submit-listens")
            .ok_or_else(|| ScrobbleError::permanent("Invalid ListenBrainz submit URL"))?;
        let response = self.http.get(format!("{root}/metadata/lookup/"))
            .query(&[("artist_name", &track.artist), ("recording_name", &track.title)])
            .send().await
            .map_err(|_| ScrobbleError::transient("ListenBrainz lookup failed"))?;
        if !response.status().is_success() {
            return Err(classify_http_status("ListenBrainz", "lookup", response.status()));
        }
        let metadata: Value = response.json().await
            .map_err(|_| ScrobbleError::permanent("Invalid ListenBrainz lookup response"))?;
        let mbid = metadata["recording_mbid"].as_str().filter(|id| !blank(id))
            .ok_or_else(|| ScrobbleError::permanent("No matching ListenBrainz recording"))?;
        let score = match rating {
            LikeStatus::Like => 1,
            LikeStatus::Dislike => -1,
            LikeStatus::None => 0,
        };
        let body = json!({"recording_mbid": mbid, "score": score});
        self.submit(&format!("{root}/feedback/recording-feedback"), user_token, &body, "feedback").await
    }

    async fn submit(
        &self,
        url: &str,
        user_token: &str,
        body: &Value,
        method: &str,
    ) -> Result<(), ScrobbleError> {
        if blank(user_token) {
            return Err(ScrobbleError::permanent("ListenBrainz: token is empty"));
        }
        let mut attempt: u32 = 0;
        loop {
            match self.post_once(url, user_token, body, method).await {
                Ok(()) => return Ok(()),
                Err(error) if error.is_retryable() && attempt < self.retry.max_retries => {
                    let delay = self.retry.delay_for_attempt(attempt);
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn post_once(
        &self,
        url: &str,
        user_token: &str,
        body: &Value,
        method: &str,
    ) -> Result<(), ScrobbleError> {
        let response = self
            .http
            .post(url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Token {user_token}"),
            )
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|error| {
                ScrobbleError::transient(format!(
                    "ListenBrainz {method} request failed: {}",
                    sanitize_reqwest_error(error)
                ))
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(classify_http_status("ListenBrainz", method, status));
        }
        Ok(())
    }
}

fn listenbrainz_metadata(artist: &str, track: &str, album: Option<&str>) -> Value {
    let mut metadata = serde_json::Map::new();
    metadata.insert("artist_name".into(), json!(artist));
    metadata.insert("track_name".into(), json!(track));
    if let Some(album) = optional_album(album) {
        metadata.insert("release_name".into(), json!(album));
    }
    Value::Object(metadata)
}

// ---------------------------------------------------------------------------
// Scrobble manager
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrobbleTrack {
    pub artist: String,
    pub title: String,
    pub album: Option<String>,
}

impl ScrobbleTrack {
    pub fn new(artist: impl Into<String>, title: impl Into<String>, album: Option<String>) -> Self {
        Self {
            artist: artist.into(),
            title: title.into(),
            album,
        }
    }

    pub fn is_valid(&self) -> bool {
        !blank(&self.artist) && !blank(&self.title)
    }

    pub fn from_track(track: &crate::models::Track) -> Self {
        Self {
            artist: track.artists.clone(),
            title: track.title.clone(),
            album: track.album.clone(),
        }
    }
}

/// Mirrors the DataStore scrobble keys. Debug redacts secret fields.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ScrobbleSettings {
    pub lastfm_enabled: bool,
    pub lastfm_username: String,
    pub lastfm_session_key: String,
    pub listenbrainz_enabled: bool,
    pub listenbrainz_token: String,
}

impl ScrobbleSettings {
    pub fn clear_lastfm_session(&mut self) {
        self.lastfm_username.clear();
        self.lastfm_session_key.clear();
        self.lastfm_enabled = false;
    }
}

impl fmt::Debug for ScrobbleSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScrobbleSettings")
            .field("lastfm_enabled", &self.lastfm_enabled)
            .field("lastfm_username", &self.lastfm_username)
            .field(
                "lastfm_session_key",
                &redacted_presence(&self.lastfm_session_key),
            )
            .field("listenbrainz_enabled", &self.listenbrainz_enabled)
            .field(
                "listenbrainz_token",
                &redacted_presence(&self.listenbrainz_token),
            )
            .finish()
    }
}

fn redacted_presence(value: &str) -> &'static str {
    if blank(value) {
        "<empty>"
    } else {
        "<redacted>"
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ScrobbleService {
    LastFm,
    ListenBrainz,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingScrobble {
    pub service: ScrobbleService,
    pub artist: String,
    pub title: String,
    pub album: Option<String>,
    pub started_at_epoch_seconds: i64,
    pub attempts: u32,
    pub last_error: Option<String>,
}

impl PendingScrobble {
    fn from_track(
        service: ScrobbleService,
        track: &ScrobbleTrack,
        started_at: i64,
        error: &ScrobbleError,
    ) -> Self {
        Self {
            service,
            artist: track.artist.clone(),
            title: track.title.clone(),
            album: track.album.clone(),
            started_at_epoch_seconds: started_at,
            attempts: 1,
            last_error: Some(error.message().to_string()),
        }
    }
}

/// Serializable queue snapshot for wiring into the Rust store later.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrobbleQueueSnapshot {
    pub version: u32,
    pub pending: Vec<PendingScrobble>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// Service enabled but missing session/token; nothing was sent.
    Skipped,
    /// Request succeeded.
    Delivered,
    /// Transient failure; stored in the offline queue.
    Queued,
    /// Permanent failure (not queued). Last.fm invalid session clears state.
    Failed(ScrobbleError),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScrobbleReport {
    /// `None` when Last.fm is disabled or the call was not eligible.
    pub lastfm: Option<DeliveryOutcome>,
    /// `None` when ListenBrainz is disabled or the call was not eligible.
    pub listenbrainz: Option<DeliveryOutcome>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlushReport {
    pub delivered: usize,
    pub dropped: usize,
    pub remaining: usize,
}

const DEFAULT_MAX_PENDING: usize = 1000;

pub struct ScrobbleManager {
    lastfm: LastFmClient,
    listenbrainz: ListenBrainzClient,
    settings: ScrobbleSettings,
    pending: VecDeque<PendingScrobble>,
    max_pending: usize,
}

impl fmt::Debug for ScrobbleManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScrobbleManager")
            .field("lastfm", &self.lastfm)
            .field("listenbrainz", &self.listenbrainz)
            .field("settings", &self.settings)
            .field("pending_count", &self.pending.len())
            .field("max_pending", &self.max_pending)
            .finish()
    }
}

impl ScrobbleManager {
    pub fn new(lastfm: LastFmClient, listenbrainz: ListenBrainzClient) -> Self {
        Self {
            lastfm,
            listenbrainz,
            settings: ScrobbleSettings::default(),
            pending: VecDeque::new(),
            max_pending: DEFAULT_MAX_PENDING,
        }
    }

    pub fn lastfm(&self) -> &LastFmClient {
        &self.lastfm
    }

    pub fn lastfm_mut(&mut self) -> &mut LastFmClient {
        &mut self.lastfm
    }

    pub fn listenbrainz(&self) -> &ListenBrainzClient {
        &self.listenbrainz
    }

    pub fn listenbrainz_mut(&mut self) -> &mut ListenBrainzClient {
        &mut self.listenbrainz
    }

    pub fn settings(&self) -> &ScrobbleSettings {
        &self.settings
    }

    pub fn set_settings(&mut self, settings: ScrobbleSettings) {
        self.settings = settings;
    }

    pub fn set_lastfm_enabled(&mut self, enabled: bool) {
        self.settings.lastfm_enabled = enabled;
    }

    pub fn set_lastfm_session(
        &mut self,
        username: impl Into<String>,
        session_key: impl Into<String>,
    ) {
        self.settings.lastfm_username = username.into();
        self.settings.lastfm_session_key = session_key.into();
    }

    pub fn clear_lastfm_session(&mut self) {
        self.settings.clear_lastfm_session();
    }

    pub fn set_listenbrainz_enabled(&mut self, enabled: bool) {
        self.settings.listenbrainz_enabled = enabled;
    }

    pub fn set_listenbrainz_token(&mut self, token: impl Into<String>) {
        self.settings.listenbrainz_token = token.into();
    }

    pub fn set_max_pending(&mut self, max_pending: usize) {
        self.max_pending = max_pending.max(1);
        while self.pending.len() > self.max_pending {
            self.pending.pop_front();
        }
    }

    pub fn pending_scrobbles(&self) -> &VecDeque<PendingScrobble> {
        &self.pending
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn queue_snapshot(&self) -> ScrobbleQueueSnapshot {
        ScrobbleQueueSnapshot {
            version: 1,
            pending: self.pending.iter().cloned().collect(),
        }
    }

    pub fn restore_queue(&mut self, snapshot: ScrobbleQueueSnapshot) {
        self.pending = snapshot.pending.into_iter().collect();
        while self.pending.len() > self.max_pending {
            self.pending.pop_front();
        }
    }

    pub fn export_queue_json(&self) -> serde_json::Result<String> {
        serde_json::to_string(&self.queue_snapshot())
    }

    pub fn import_queue_json(&mut self, json: &str) -> serde_json::Result<usize> {
        let snapshot: ScrobbleQueueSnapshot = serde_json::from_str(json)?;
        self.restore_queue(snapshot);
        Ok(self.pending.len())
    }

    /// Legacy `ScrobbleManager.updateNowPlaying`: report the track to both
    /// enabled services immediately. Failures are returned in the report and
    /// never queued. Invalid Last.fm sessions clear the stored session.
    pub async fn update_now_playing(&mut self, track: &ScrobbleTrack) -> ScrobbleReport {
        if !track.is_valid() {
            return ScrobbleReport::default();
        }
        let mut report = ScrobbleReport::default();

        if self.settings.lastfm_enabled {
            let session_key = self.settings.lastfm_session_key.clone();
            let outcome = if blank(&session_key) {
                DeliveryOutcome::Skipped
            } else {
                match self
                    .lastfm
                    .update_now_playing(
                        &session_key,
                        &track.artist,
                        &track.title,
                        track.album.as_deref(),
                    )
                    .await
                {
                    Ok(()) => DeliveryOutcome::Delivered,
                    Err(error) => {
                        if error.is_invalid_session() {
                            self.settings.clear_lastfm_session();
                            self.pending
                                .retain(|entry| entry.service != ScrobbleService::LastFm);
                        }
                        DeliveryOutcome::Failed(error)
                    }
                }
            };
            report.lastfm = Some(outcome);
        }

        if self.settings.listenbrainz_enabled {
            let token = self.settings.listenbrainz_token.clone();
            let outcome = if blank(&token) {
                DeliveryOutcome::Skipped
            } else {
                match self
                    .listenbrainz
                    .submit_now_playing(&token, &track.artist, &track.title, track.album.as_deref())
                    .await
                {
                    Ok(()) => DeliveryOutcome::Delivered,
                    Err(error) => DeliveryOutcome::Failed(error),
                }
            };
            report.listenbrainz = Some(outcome);
        }

        report
    }

    /// Submit a scrobble to each enabled service. Transient failures are
    /// retained in the offline queue; permanent failures are reported.
    pub async fn scrobble(
        &mut self,
        track: &ScrobbleTrack,
        started_at_epoch_seconds: i64,
    ) -> ScrobbleReport {
        if !track.is_valid() {
            return ScrobbleReport::default();
        }
        let mut report = ScrobbleReport::default();

        if self.settings.lastfm_enabled {
            let outcome = self
                .deliver_lastfm_scrobble(track, started_at_epoch_seconds)
                .await;
            report.lastfm = Some(outcome);
        }
        if self.settings.listenbrainz_enabled {
            let outcome = self
                .deliver_listenbrainz_scrobble(track, started_at_epoch_seconds)
                .await;
            report.listenbrainz = Some(outcome);
        }

        report
    }

    /// Check the legacy eligibility thresholds before dispatching.
    /// Returns an empty report (`None` for both services) when not eligible.
    pub async fn maybe_scrobble(
        &mut self,
        track: &ScrobbleTrack,
        duration_seconds: u64,
        listened_seconds: u64,
        started_at_epoch_seconds: i64,
    ) -> ScrobbleReport {
        if !is_scrobble_eligible(duration_seconds, listened_seconds) {
            return ScrobbleReport::default();
        }
        self.scrobble(track, started_at_epoch_seconds).await
    }

    /// Convenience variant computing `started_at = now - listened` as the
    /// legacy handler does.
    pub async fn maybe_scrobble_at(
        &mut self,
        track: &ScrobbleTrack,
        duration_seconds: u64,
        listened_seconds: u64,
        now_epoch_seconds: i64,
    ) -> ScrobbleReport {
        if !is_scrobble_eligible(duration_seconds, listened_seconds) {
            return ScrobbleReport::default();
        }
        let started_at = started_at_epoch_seconds(now_epoch_seconds, listened_seconds);
        self.scrobble(track, started_at).await
    }

    async fn deliver_lastfm_scrobble(
        &mut self,
        track: &ScrobbleTrack,
        started_at: i64,
    ) -> DeliveryOutcome {
        let session_key = self.settings.lastfm_session_key.clone();
        if blank(&session_key) {
            return DeliveryOutcome::Skipped;
        }
        match self
            .lastfm
            .scrobble(
                &session_key,
                &track.artist,
                &track.title,
                track.album.as_deref(),
                started_at,
            )
            .await
        {
            Ok(()) => DeliveryOutcome::Delivered,
            Err(error) if error.is_invalid_session() => {
                self.settings.clear_lastfm_session();
                self.pending
                    .retain(|entry| entry.service != ScrobbleService::LastFm);
                DeliveryOutcome::Failed(error)
            }
            Err(error) if error.is_retryable() => {
                self.enqueue(PendingScrobble::from_track(
                    ScrobbleService::LastFm,
                    track,
                    started_at,
                    &error,
                ));
                DeliveryOutcome::Queued
            }
            Err(error) => DeliveryOutcome::Failed(error),
        }
    }

    async fn deliver_listenbrainz_scrobble(
        &mut self,
        track: &ScrobbleTrack,
        started_at: i64,
    ) -> DeliveryOutcome {
        let token = self.settings.listenbrainz_token.clone();
        if blank(&token) {
            return DeliveryOutcome::Skipped;
        }
        match self
            .listenbrainz
            .submit_listen(
                &token,
                &track.artist,
                &track.title,
                track.album.as_deref(),
                started_at,
            )
            .await
        {
            Ok(()) => DeliveryOutcome::Delivered,
            Err(error) if error.is_retryable() => {
                self.enqueue(PendingScrobble::from_track(
                    ScrobbleService::ListenBrainz,
                    track,
                    started_at,
                    &error,
                ));
                DeliveryOutcome::Queued
            }
            Err(error) => DeliveryOutcome::Failed(error),
        }
    }

    fn enqueue(&mut self, pending: PendingScrobble) {
        while self.pending.len() >= self.max_pending {
            self.pending.pop_front();
        }
        self.pending.push_back(pending);
    }

    /// Retry all queued scrobbles once (FIFO). Successful entries are removed,
    /// transient failures stay queued with incremented attempts, permanent
    /// failures are dropped, and entries whose service is disabled/missing
    /// credentials are left untouched.
    pub async fn flush(&mut self) -> FlushReport {
        let entries: Vec<PendingScrobble> = self.pending.drain(..).collect();
        let mut report = FlushReport::default();
        let mut lastfm_invalid = false;

        for mut entry in entries {
            if entry.service == ScrobbleService::LastFm && lastfm_invalid {
                report.dropped += 1;
                continue;
            }
            let track = ScrobbleTrack {
                artist: entry.artist.clone(),
                title: entry.title.clone(),
                album: entry.album.clone(),
            };
            match entry.service {
                ScrobbleService::LastFm => {
                    if !self.settings.lastfm_enabled {
                        self.pending.push_back(entry);
                        continue;
                    }
                    let session_key = self.settings.lastfm_session_key.clone();
                    if blank(&session_key) {
                        self.pending.push_back(entry);
                        continue;
                    }
                    match self
                        .lastfm
                        .scrobble(
                            &session_key,
                            &track.artist,
                            &track.title,
                            track.album.as_deref(),
                            entry.started_at_epoch_seconds,
                        )
                        .await
                    {
                        Ok(()) => report.delivered += 1,
                        Err(error) if error.is_invalid_session() => {
                            self.settings.clear_lastfm_session();
                            self.pending
                                .retain(|entry| entry.service != ScrobbleService::LastFm);
                            lastfm_invalid = true;
                            report.dropped += 1;
                        }
                        Err(error) if error.is_retryable() => {
                            entry.attempts = entry.attempts.saturating_add(1);
                            entry.last_error = Some(error.message().to_string());
                            self.pending.push_back(entry);
                        }
                        Err(_) => {
                            report.dropped += 1;
                        }
                    }
                }
                ScrobbleService::ListenBrainz => {
                    if !self.settings.listenbrainz_enabled {
                        self.pending.push_back(entry);
                        continue;
                    }
                    let token = self.settings.listenbrainz_token.clone();
                    if blank(&token) {
                        self.pending.push_back(entry);
                        continue;
                    }
                    match self
                        .listenbrainz
                        .submit_listen(
                            &token,
                            &track.artist,
                            &track.title,
                            track.album.as_deref(),
                            entry.started_at_epoch_seconds,
                        )
                        .await
                    {
                        Ok(()) => report.delivered += 1,
                        Err(error) if error.is_retryable() => {
                            entry.attempts = entry.attempts.saturating_add(1);
                            entry.last_error = Some(error.message().to_string());
                            self.pending.push_back(entry);
                        }
                        Err(_) => {
                            report.dropped += 1;
                        }
                    }
                }
            }
        }

        report.remaining = self.pending.len();
        report
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};

    // ----- tiny mock HTTP server -----------------------------------------

    #[derive(Clone)]
    struct MockResponse {
        status: u16,
        body: String,
    }

    #[derive(Clone, Debug)]
    struct RecordedRequest {
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: String,
    }

    struct MockInner {
        default: MockResponse,
        responses: VecDeque<MockResponse>,
        requests: Vec<RecordedRequest>,
    }

    struct MockServer {
        addr: SocketAddr,
        inner: Arc<Mutex<MockInner>>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl MockServer {
        fn start(default_status: u16, default_body: &str) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let inner = Arc::new(Mutex::new(MockInner {
                default: MockResponse {
                    status: default_status,
                    body: default_body.to_string(),
                },
                responses: VecDeque::new(),
                requests: Vec::new(),
            }));
            let stop = Arc::new(AtomicBool::new(false));
            let inner_clone = inner.clone();
            let stop_clone = stop.clone();
            let handle = thread::spawn(move || {
                while !stop_clone.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = handle_connection(stream, &inner_clone);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                addr,
                inner,
                stop,
                handle: Some(handle),
            }
        }

        fn url(&self, path: &str) -> String {
            format!("http://{}{}", self.addr, path)
        }

        fn push_response(&self, status: u16, body: &str) {
            self.inner
                .lock()
                .unwrap()
                .responses
                .push_back(MockResponse {
                    status,
                    body: body.to_string(),
                });
        }

        fn set_default(&self, status: u16, body: &str) {
            let mut guard = self.inner.lock().unwrap();
            guard.default = MockResponse {
                status,
                body: body.to_string(),
            };
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.inner.lock().unwrap().requests.clone()
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    fn handle_connection(
        mut stream: TcpStream,
        inner: &Arc<Mutex<MockInner>>,
    ) -> std::io::Result<()> {
        // Accepted sockets from a non-blocking listener can inherit
        // non-blocking mode on Windows; force blocking mode for this request.
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        let mut buffer = Vec::new();
        let mut temp = [0u8; 1024];
        let header_end = loop {
            if let Some(position) = find_subsequence(&buffer, b"\r\n\r\n") {
                break position + 4;
            }
            let read = stream.read(&mut temp)?;
            if read == 0 {
                return Ok(());
            }
            buffer.extend_from_slice(&temp[..read]);
            if buffer.len() > 1024 * 1024 {
                return Ok(());
            }
        };
        let header_text = String::from_utf8_lossy(&buffer[..header_end]).to_string();
        let mut lines = header_text.split("\r\n");
        let request_line = lines.next().unwrap_or_default();
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let path = parts.next().unwrap_or_default().to_string();
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((key, value)) = line.split_once(':') {
                headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
        let content_length = headers
            .get("content-length")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body_bytes = buffer[header_end..].to_vec();
        while body_bytes.len() < content_length {
            let read = stream.read(&mut temp)?;
            if read == 0 {
                break;
            }
            body_bytes.extend_from_slice(&temp[..read]);
        }
        body_bytes.truncate(content_length);
        let body = String::from_utf8_lossy(&body_bytes).to_string();

        let response = {
            let mut guard = inner.lock().unwrap();
            guard.requests.push(RecordedRequest {
                method,
                path,
                headers,
                body,
            });
            guard
                .responses
                .pop_front()
                .unwrap_or_else(|| guard.default.clone())
        };

        let reason = match response.status {
            200 => "OK",
            400 => "Bad Request",
            401 => "Unauthorized",
            429 => "Too Many Requests",
            500 => "Internal Server Error",
            503 => "Service Unavailable",
            _ => "Status",
        };
        let payload = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response.status,
            reason,
            response.body.len(),
            response.body
        );
        stream.write_all(payload.as_bytes())?;
        stream.flush()?;
        Ok(())
    }

    fn percent_decode(input: &str) -> String {
        let bytes = input.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'+' => {
                    out.push(b' ');
                    index += 1;
                }
                b'%' if index + 2 < bytes.len() => {
                    let hex = std::str::from_utf8(&bytes[index + 1..index + 3])
                        .ok()
                        .and_then(|text| u8::from_str_radix(text, 16).ok());
                    if let Some(byte) = hex {
                        out.push(byte);
                        index += 3;
                    } else {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
                byte => {
                    out.push(byte);
                    index += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).to_string()
    }

    fn parse_form(body: &str) -> HashMap<String, String> {
        body.split('&')
            .filter(|pair| !pair.is_empty())
            .filter_map(|pair| {
                pair.split_once('=')
                    .map(|(key, value)| (percent_decode(key), percent_decode(value)))
            })
            .collect()
    }

    fn lastfm_client(server: &MockServer) -> LastFmClient {
        let mut config = LastFmConfig::new("appkey", "appsecret");
        config.base_url = server.url("/2.0/");
        config.retry = RetryConfig::none();
        LastFmClient::with_config(config).unwrap()
    }

    fn listenbrainz_client(server: &MockServer) -> ListenBrainzClient {
        let mut config = ListenBrainzConfig::default();
        config.submit_url = server.url("/1/submit-listens");
        config.retry = RetryConfig::none();
        ListenBrainzClient::with_config(config).unwrap()
    }

    fn sample_track() -> ScrobbleTrack {
        ScrobbleTrack::new("Artist", "Title", Some("Album".to_string()))
    }

    // ----- MD5 / signing --------------------------------------------------

    #[test]
    fn md5_matches_known_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"a"), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        assert_eq!(
            md5_hex(b"abcdefghijklmnopqrstuvwxyz"),
            "c3fcd3d76192e4007dfb496cca67e13b"
        );
        assert_eq!(
            md5_hex(b"12345678901234567890"),
            "fd85e62d9beb45428771ec688418b271"
        );
        assert_eq!(
            md5_hex(
                b"12345678901234567890123456789012345678901234567890123456789012345678901234567890"
            ),
            "57edf4a22be3c955ac49da2e2107b67a"
        );
    }

    #[test]
    fn lastfm_signature_sorts_and_excludes_format() {
        let mut params = BTreeMap::new();
        params.insert("method".into(), "track.scrobble".into());
        params.insert("api_key".into(), "key".into());
        params.insert("artist".into(), "Artist".into());
        params.insert("track".into(), "Title".into());
        params.insert("timestamp".into(), "1700000000".into());
        params.insert("format".into(), "json".into());

        let expected_base =
            "api_keykeyartistArtistmethodtrack.scrobbletimestamp1700000000trackTitlesecret";
        let expected = md5_hex(expected_base.as_bytes());
        assert_eq!(sign_params("secret", &params), expected);

        let mut without_format = params.clone();
        without_format.remove("format");
        assert_eq!(sign_params("secret", &without_format), expected);
    }

    // ----- eligibility ----------------------------------------------------

    #[test]
    fn eligibility_thresholds_match_legacy_rule() {
        assert!(!is_scrobble_eligible(0, 0));
        assert!(!is_scrobble_eligible(29, 29));
        assert!(!is_scrobble_eligible(30, 14));
        assert!(is_scrobble_eligible(30, 15));
        assert!(!is_scrobble_eligible(300, 149));
        assert!(is_scrobble_eligible(300, 150));
        assert!(!is_scrobble_eligible(1000, 239));
        assert!(is_scrobble_eligible(1000, 240));
        assert!(is_scrobble_eligible(1000, 1000));
    }

    #[test]
    fn started_at_subtracts_listened_seconds() {
        assert_eq!(started_at_epoch_seconds(1_700_000_100, 100), 1_700_000_000);
        assert_eq!(started_at_epoch_seconds(10, 100), -90);
        assert_eq!(started_at_epoch_seconds(i64::MIN, 1), i64::MIN);
    }

    // ----- Last.fm client -------------------------------------------------

    #[tokio::test]
    async fn lastfm_feedback_is_signed() {
        let server = MockServer::start(200, "{}");
        let client = lastfm_client(&server);
        for loved in [true, false] {
            client.set_loved("session", &sample_track(), loved).await.unwrap();
        }
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        for (request, method) in requests.iter().zip(["track.love", "track.unlove"]) {
            assert_eq!(request.method, "POST");
            let mut params: BTreeMap<_, _> = parse_form(&request.body).into_iter().collect();
            assert_eq!(params["method"], method);
            assert_eq!(params["artist"], "Artist");
            assert_eq!(params["track"], "Title");
            assert_eq!(params["sk"], "session");
            assert_eq!(params.remove("api_sig").unwrap(), sign_params("appsecret", &params));
        }
    }

    #[tokio::test]
    async fn listenbrainz_feedback_resolves_recording_and_sends_all_scores() {
        let server = MockServer::start(200, "{}");
        let client = listenbrainz_client(&server);
        for rating in [LikeStatus::Like, LikeStatus::Dislike, LikeStatus::None] {
            server.push_response(200, r#"{"recording_mbid":"recording"}"#);
            server.push_response(200, "{}");
            client.submit_feedback("token", &sample_track(), rating).await.unwrap();
        }
        let requests = server.requests();
        assert_eq!(requests.len(), 6);
        for (pair, score) in requests.chunks_exact(2).zip([1, -1, 0]) {
            assert_eq!(pair[0].method, "GET");
            assert_eq!(pair[0].path, "/1/metadata/lookup/?artist_name=Artist&recording_name=Title");
            assert!(!pair[0].headers.contains_key("authorization"));
            assert_eq!(pair[1].method, "POST");
            assert_eq!(pair[1].path, "/1/feedback/recording-feedback");
            assert_eq!(pair[1].headers["authorization"], "Token token");
            assert_eq!(serde_json::from_str::<Value>(&pair[1].body).unwrap(),
                json!({"recording_mbid":"recording","score":score}));
        }
        assert!(client.submit_feedback("token", &sample_track(), LikeStatus::Like).await.is_err());
        assert_eq!(server.requests().len(), 7);
    }

    #[tokio::test]
    async fn lastfm_auth_now_playing_and_scrobble() {
        let server = MockServer::start(200, "{}");
        server.push_response(
            200,
            r#"{"session":{"name":"user","key":"SESSION_KEY_123","subscriber":0}}"#,
        );
        let client = lastfm_client(&server);

        let session = client.get_mobile_session("user", "pass").await.unwrap();
        assert_eq!(session, "SESSION_KEY_123");

        client
            .update_now_playing("SESSION_KEY_123", "Artist", "Title", Some("Album"))
            .await
            .unwrap();
        client
            .scrobble("SESSION_KEY_123", "Artist", "Title", None, 1_700_000_000)
            .await
            .unwrap();

        let requests = server.requests();
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|request| request.method == "POST"));
        assert!(requests.iter().all(|request| request.path == "/2.0/"));

        // auth
        let auth = parse_form(&requests[0].body);
        assert_eq!(
            auth.get("method").map(String::as_str),
            Some("auth.getMobileSession")
        );
        assert_eq!(auth.get("api_key").map(String::as_str), Some("appkey"));
        assert_eq!(auth.get("username").map(String::as_str), Some("user"));
        assert_eq!(auth.get("password").map(String::as_str), Some("pass"));
        assert_eq!(auth.get("format").map(String::as_str), Some("json"));
        let mut auth_params = BTreeMap::new();
        auth_params.insert("method".into(), "auth.getMobileSession".into());
        auth_params.insert("api_key".into(), "appkey".into());
        auth_params.insert("username".into(), "user".into());
        auth_params.insert("password".into(), "pass".into());
        assert_eq!(
            auth.get("api_sig").map(String::as_str),
            Some(sign_params("appsecret", &auth_params).as_str())
        );
        assert!(!requests[0].body.contains("appsecret"));

        // now playing
        let now_playing = parse_form(&requests[1].body);
        assert_eq!(
            now_playing.get("method").map(String::as_str),
            Some("track.updateNowPlaying")
        );
        assert_eq!(
            now_playing.get("sk").map(String::as_str),
            Some("SESSION_KEY_123")
        );
        assert_eq!(
            now_playing.get("artist").map(String::as_str),
            Some("Artist")
        );
        assert_eq!(now_playing.get("track").map(String::as_str), Some("Title"));
        assert_eq!(now_playing.get("album").map(String::as_str), Some("Album"));
        let mut np_params = BTreeMap::new();
        np_params.insert("method".into(), "track.updateNowPlaying".into());
        np_params.insert("api_key".into(), "appkey".into());
        np_params.insert("sk".into(), "SESSION_KEY_123".into());
        np_params.insert("artist".into(), "Artist".into());
        np_params.insert("track".into(), "Title".into());
        np_params.insert("album".into(), "Album".into());
        assert_eq!(
            now_playing.get("api_sig").map(String::as_str),
            Some(sign_params("appsecret", &np_params).as_str())
        );

        // scrobble
        let scrobble = parse_form(&requests[2].body);
        assert_eq!(
            scrobble.get("method").map(String::as_str),
            Some("track.scrobble")
        );
        assert_eq!(
            scrobble.get("timestamp").map(String::as_str),
            Some("1700000000")
        );
        assert!(!scrobble.contains_key("album"));
        let mut scrobble_params = BTreeMap::new();
        scrobble_params.insert("method".into(), "track.scrobble".into());
        scrobble_params.insert("api_key".into(), "appkey".into());
        scrobble_params.insert("sk".into(), "SESSION_KEY_123".into());
        scrobble_params.insert("artist".into(), "Artist".into());
        scrobble_params.insert("track".into(), "Title".into());
        scrobble_params.insert("timestamp".into(), "1700000000".into());
        assert_eq!(
            scrobble.get("api_sig").map(String::as_str),
            Some(sign_params("appsecret", &scrobble_params).as_str())
        );
    }

    #[tokio::test]
    async fn lastfm_invalid_session_error_is_classified_without_secrets() {
        let server = MockServer::start(
            200,
            r#"{"error":9,"message":"Invalid session key - Please re-authenticate"}"#,
        );
        let client = lastfm_client(&server);
        let error = client
            .update_now_playing("SUPER_SECRET_SESSION", "Artist", "Title", None)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ScrobbleErrorKind::InvalidSession);
        assert!(error.is_invalid_session());
        assert!(!error.is_retryable());
        assert!(error.message().contains("Invalid session key"));
        assert!(!error.message().contains("SUPER_SECRET_SESSION"));
        assert!(!error.message().contains("appsecret"));
        assert!(is_invalid_lastfm_session_message(error.message()));
    }

    #[tokio::test]
    async fn lastfm_retries_transient_server_errors() {
        let server = MockServer::start(200, "{}");
        server.push_response(500, "{}");
        server.push_response(500, "{}");
        let mut config = LastFmConfig::new("appkey", "appsecret");
        config.base_url = server.url("/2.0/");
        config.retry = RetryConfig {
            max_retries: 2,
            base_delay: Duration::ZERO,
        };
        let client = LastFmClient::with_config(config).unwrap();
        client
            .update_now_playing("sk", "Artist", "Title", None)
            .await
            .unwrap();
        assert_eq!(server.requests().len(), 3);
    }

    #[tokio::test]
    async fn lastfm_does_not_retry_permanent_api_errors() {
        let server = MockServer::start(400, r#"{"error":6,"message":"Invalid parameters"}"#);
        let client = lastfm_client(&server);
        let error = client
            .scrobble("sk", "Artist", "Title", None, 1_700_000_000)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ScrobbleErrorKind::Permanent);
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn lastfm_unconfigured_returns_error_without_request() {
        let server = MockServer::start(200, "{}");
        let client = LastFmClient::with_base_url("", "", server.url("/2.0/")).unwrap();
        assert!(!client.is_configured());
        let error = client
            .scrobble("sk", "Artist", "Title", None, 1_700_000_000)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ScrobbleErrorKind::Permanent);
        assert!(server.requests().is_empty());
    }

    // ----- ListenBrainz client -------------------------------------------

    #[tokio::test]
    async fn listenbrainz_payloads_and_auth_header() {
        let server = MockServer::start(200, "{}");
        let client = listenbrainz_client(&server);

        client
            .submit_now_playing("TOKEN_SECRET", "Artist", "Title", Some("Album"))
            .await
            .unwrap();
        client
            .submit_listen("TOKEN_SECRET", "Artist", "Title", None, 1_700_000_123)
            .await
            .unwrap();

        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(request.method, "POST");
            assert_eq!(request.path, "/1/submit-listens");
            assert_eq!(
                request.headers.get("authorization").map(String::as_str),
                Some("Token TOKEN_SECRET")
            );
            assert!(request
                .headers
                .get("content-type")
                .is_some_and(|value| value.starts_with("application/json")));
        }

        let now_playing: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(
            now_playing,
            json!({
                "listen_type": "playing_now",
                "payload": [{
                    "track_metadata": {
                        "artist_name": "Artist",
                        "track_name": "Title",
                        "release_name": "Album"
                    }
                }]
            })
        );

        let listen: Value = serde_json::from_str(&requests[1].body).unwrap();
        assert_eq!(
            listen,
            json!({
                "listen_type": "single",
                "payload": [{
                    "listened_at": 1_700_000_123_i64,
                    "track_metadata": {
                        "artist_name": "Artist",
                        "track_name": "Title"
                    }
                }]
            })
        );

        // Blank token fails locally and does not leak the token in errors.
        let error = client
            .submit_now_playing("", "Artist", "Title", None)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ScrobbleErrorKind::Permanent);
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn listenbrainz_retries_server_errors() {
        let server = MockServer::start(200, "{}");
        server.push_response(503, "{}");
        let mut config = ListenBrainzConfig::default();
        config.submit_url = server.url("/1/submit-listens");
        config.retry = RetryConfig {
            max_retries: 1,
            base_delay: Duration::ZERO,
        };
        let client = ListenBrainzClient::with_config(config).unwrap();
        client
            .submit_now_playing("TOKEN", "Artist", "Title", None)
            .await
            .unwrap();
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn listenbrainz_auth_error_is_permanent_without_token_leak() {
        let server = MockServer::start(401, r#"{"error":"invalid token"}"#);
        let client = listenbrainz_client(&server);
        let error = client
            .submit_now_playing("SECRET_TOKEN_XYZ", "Artist", "Title", None)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ScrobbleErrorKind::Permanent);
        assert!(!error.message().contains("SECRET_TOKEN_XYZ"));
        assert_eq!(server.requests().len(), 1);
    }

    // ----- manager --------------------------------------------------------

    #[tokio::test]
    async fn manager_now_playing_and_eligibility_gate() {
        let lastfm_server = MockServer::start(200, "{}");
        let lb_server = MockServer::start(200, "{}");
        let mut manager = ScrobbleManager::new(
            lastfm_client(&lastfm_server),
            listenbrainz_client(&lb_server),
        );
        manager.set_lastfm_enabled(true);
        manager.set_lastfm_session("user", "session");
        manager.set_listenbrainz_enabled(true);
        manager.set_listenbrainz_token("token");
        let track = sample_track();

        let report = manager.update_now_playing(&track).await;
        assert_eq!(report.lastfm, Some(DeliveryOutcome::Delivered));
        assert_eq!(report.listenbrainz, Some(DeliveryOutcome::Delivered));
        assert_eq!(lastfm_server.requests().len(), 1);
        assert_eq!(lb_server.requests().len(), 1);

        // 29s track is not eligible even if fully listened.
        let report = manager.maybe_scrobble(&track, 29, 29, 1_700_000_000).await;
        assert_eq!(report, ScrobbleReport::default());
        assert_eq!(lastfm_server.requests().len(), 1);
        assert_eq!(lb_server.requests().len(), 1);

        // 30s track at 15s listened is eligible.
        let report = manager.maybe_scrobble(&track, 30, 15, 1_700_000_000).await;
        assert_eq!(report.lastfm, Some(DeliveryOutcome::Delivered));
        assert_eq!(report.listenbrainz, Some(DeliveryOutcome::Delivered));
        assert_eq!(lastfm_server.requests().len(), 2);
        assert_eq!(lb_server.requests().len(), 2);
        assert_eq!(manager.pending_count(), 0);

        let lastfm_form = parse_form(&lastfm_server.requests()[1].body);
        assert_eq!(
            lastfm_form.get("timestamp").map(String::as_str),
            Some("1700000000")
        );
        let lb_body: Value = serde_json::from_str(&lb_server.requests()[1].body).unwrap();
        assert_eq!(
            lb_body["payload"][0]["listened_at"],
            json!(1_700_000_000_i64)
        );
    }

    #[tokio::test]
    async fn manager_queues_offline_scrobbles_and_flushes() {
        let lastfm_server = MockServer::start(503, "{}");
        let lb_server = MockServer::start(503, "{}");
        let mut manager = ScrobbleManager::new(
            lastfm_client(&lastfm_server),
            listenbrainz_client(&lb_server),
        );
        manager.set_lastfm_enabled(true);
        manager.set_lastfm_session("user", "session");
        manager.set_listenbrainz_enabled(true);
        manager.set_listenbrainz_token("token");
        let track = sample_track();

        let report = manager.scrobble(&track, 1_700_000_000).await;
        assert_eq!(report.lastfm, Some(DeliveryOutcome::Queued));
        assert_eq!(report.listenbrainz, Some(DeliveryOutcome::Queued));
        assert_eq!(manager.pending_count(), 2);
        {
            let pending = manager.pending_scrobbles();
            assert_eq!(pending[0].service, ScrobbleService::LastFm);
            assert_eq!(pending[0].attempts, 1);
            assert_eq!(pending[0].started_at_epoch_seconds, 1_700_000_000);
            assert!(pending[0].last_error.is_some());
            assert_eq!(pending[1].service, ScrobbleService::ListenBrainz);
            assert_eq!(pending[1].attempts, 1);
        }

        // Still offline on first flush: retained with incremented attempts.
        let flush = manager.flush().await;
        assert_eq!(flush.delivered, 0);
        assert_eq!(flush.dropped, 0);
        assert_eq!(flush.remaining, 2);
        assert_eq!(manager.pending_scrobbles()[0].attempts, 2);
        assert_eq!(manager.pending_scrobbles()[1].attempts, 2);

        // Network returns: next flush delivers both, preserving timestamps.
        lastfm_server.set_default(200, "{}");
        lb_server.set_default(200, "{}");
        let flush = manager.flush().await;
        assert_eq!(
            flush,
            FlushReport {
                delivered: 2,
                dropped: 0,
                remaining: 0
            }
        );
        assert_eq!(manager.pending_count(), 0);

        let lastfm_requests = lastfm_server.requests();
        let last_scrobble = parse_form(&lastfm_requests.last().unwrap().body);
        assert_eq!(
            last_scrobble.get("timestamp").map(String::as_str),
            Some("1700000000")
        );
        let lb_requests = lb_server.requests();
        let lb_body: Value = serde_json::from_str(&lb_requests.last().unwrap().body).unwrap();
        assert_eq!(
            lb_body["payload"][0]["listened_at"],
            json!(1_700_000_000_i64)
        );
    }

    #[tokio::test]
    async fn manager_queues_only_failed_service() {
        let lastfm_server = MockServer::start(200, "{}");
        let lb_server = MockServer::start(503, "{}");
        let mut manager = ScrobbleManager::new(
            lastfm_client(&lastfm_server),
            listenbrainz_client(&lb_server),
        );
        manager.set_lastfm_enabled(true);
        manager.set_lastfm_session("user", "session");
        manager.set_listenbrainz_enabled(true);
        manager.set_listenbrainz_token("token");

        let report = manager.scrobble(&sample_track(), 1_700_000_000).await;
        assert_eq!(report.lastfm, Some(DeliveryOutcome::Delivered));
        assert_eq!(report.listenbrainz, Some(DeliveryOutcome::Queued));
        assert_eq!(manager.pending_count(), 1);
        assert_eq!(
            manager.pending_scrobbles()[0].service,
            ScrobbleService::ListenBrainz
        );

        lb_server.set_default(200, "{}");
        let flush = manager.flush().await;
        assert_eq!(flush.delivered, 1);
        assert_eq!(flush.remaining, 0);
    }

    #[tokio::test]
    async fn manager_clears_lastfm_session_on_invalid_session() {
        let lastfm_server = MockServer::start(
            200,
            r#"{"error":9,"message":"Invalid session key - Please re-authenticate"}"#,
        );
        let lb_server = MockServer::start(200, "{}");
        let mut manager = ScrobbleManager::new(
            lastfm_client(&lastfm_server),
            listenbrainz_client(&lb_server),
        );
        manager.set_lastfm_enabled(true);
        manager.set_lastfm_session("user", "STALE_SESSION_KEY");
        manager.set_listenbrainz_enabled(true);
        manager.set_listenbrainz_token("token");

        let report = manager.scrobble(&sample_track(), 1_700_000_000).await;
        match &report.lastfm {
            Some(DeliveryOutcome::Failed(error)) => {
                assert!(error.is_invalid_session());
                assert!(!error.message().contains("STALE_SESSION_KEY"));
            }
            other => panic!("unexpected lastfm outcome: {other:?}"),
        }
        assert_eq!(report.listenbrainz, Some(DeliveryOutcome::Delivered));
        assert!(!manager.settings().lastfm_enabled);
        assert!(manager.settings().lastfm_username.is_empty());
        assert!(manager.settings().lastfm_session_key.is_empty());
        assert_eq!(manager.pending_count(), 0);

        // Subsequent now-playing does not call Last.fm anymore.
        let report = manager.update_now_playing(&sample_track()).await;
        assert_eq!(report.lastfm, None);
        assert_eq!(lastfm_server.requests().len(), 1);
    }

    #[tokio::test]
    async fn manager_drops_queued_lastfm_entries_when_session_becomes_invalid() {
        let lastfm_server = MockServer::start(503, "{}");
        let lb_server = MockServer::start(200, "{}");
        let mut manager = ScrobbleManager::new(
            lastfm_client(&lastfm_server),
            listenbrainz_client(&lb_server),
        );
        manager.set_lastfm_enabled(true);
        manager.set_lastfm_session("user", "session");

        let report = manager.scrobble(&sample_track(), 1_700_000_000).await;
        assert_eq!(report.lastfm, Some(DeliveryOutcome::Queued));
        assert_eq!(manager.pending_count(), 1);

        lastfm_server.set_default(200, r#"{"error":9,"message":"Invalid session key"}"#);
        let flush = manager.flush().await;
        assert_eq!(flush.delivered, 0);
        assert_eq!(flush.dropped, 1);
        assert_eq!(flush.remaining, 0);
        assert!(!manager.settings().lastfm_enabled);
        assert!(manager.settings().lastfm_session_key.is_empty());
    }

    #[tokio::test]
    async fn manager_skips_missing_credentials_without_requests() {
        let lastfm_server = MockServer::start(200, "{}");
        let lb_server = MockServer::start(200, "{}");
        let mut manager = ScrobbleManager::new(
            lastfm_client(&lastfm_server),
            listenbrainz_client(&lb_server),
        );
        manager.set_lastfm_enabled(true);
        manager.set_listenbrainz_enabled(true);

        let report = manager.update_now_playing(&sample_track()).await;
        assert_eq!(report.lastfm, Some(DeliveryOutcome::Skipped));
        assert_eq!(report.listenbrainz, Some(DeliveryOutcome::Skipped));
        let report = manager.scrobble(&sample_track(), 1_700_000_000).await;
        assert_eq!(report.lastfm, Some(DeliveryOutcome::Skipped));
        assert_eq!(report.listenbrainz, Some(DeliveryOutcome::Skipped));
        assert_eq!(manager.pending_count(), 0);
        assert!(lastfm_server.requests().is_empty());
        assert!(lb_server.requests().is_empty());
    }

    #[tokio::test]
    async fn manager_queue_json_roundtrip() {
        let lastfm_server = MockServer::start(503, "{}");
        let lb_server = MockServer::start(503, "{}");
        let mut manager = ScrobbleManager::new(
            lastfm_client(&lastfm_server),
            listenbrainz_client(&lb_server),
        );
        manager.set_lastfm_enabled(true);
        manager.set_lastfm_session("user", "session");
        manager.set_listenbrainz_enabled(true);
        manager.set_listenbrainz_token("token");
        manager.scrobble(&sample_track(), 1_700_000_000).await;

        let json = manager.export_queue_json().unwrap();
        assert!(!json.contains("session"));
        assert!(!json.contains("token"));
        assert!(!json.contains("appsecret"));

        let mut restored = ScrobbleManager::new(
            lastfm_client(&lastfm_server),
            listenbrainz_client(&lb_server),
        );
        let count = restored.import_queue_json(&json).unwrap();
        assert_eq!(count, 2);
        assert_eq!(restored.queue_snapshot(), manager.queue_snapshot());
    }

    #[tokio::test]
    async fn manager_update_now_playing_invalid_session_clears_session_and_pending() {
        let lastfm_server = MockServer::start(503, "{}");
        let lb_server = MockServer::start(200, "{}");
        let mut manager = ScrobbleManager::new(
            lastfm_client(&lastfm_server),
            listenbrainz_client(&lb_server),
        );
        manager.set_lastfm_enabled(true);
        manager.set_lastfm_session("user", "STALE_SESSION_KEY");

        let report = manager.scrobble(&sample_track(), 1_700_000_000).await;
        assert_eq!(report.lastfm, Some(DeliveryOutcome::Queued));
        assert_eq!(manager.pending_count(), 1);

        lastfm_server.set_default(200, r#"{"error":9,"message":"Invalid session key"}"#);
        let report = manager.update_now_playing(&sample_track()).await;
        match &report.lastfm {
            Some(DeliveryOutcome::Failed(error)) => assert!(error.is_invalid_session()),
            other => panic!("unexpected lastfm outcome: {other:?}"),
        }
        assert!(!manager.settings().lastfm_enabled);
        assert!(manager.settings().lastfm_username.is_empty());
        assert!(manager.settings().lastfm_session_key.is_empty());
        assert_eq!(manager.pending_count(), 0);
    }

    #[test]
    fn scrobble_clients_use_network_proxy_and_redact_proxy_secrets() {
        use crate::settings::{NetworkSettings, ProxyType};

        let mut network = NetworkSettings::default();
        network.using_proxy = true;
        network.proxy_type = ProxyType::Socks;
        network.proxy_host = "127.0.0.1".into();
        network.proxy_port = 1080;
        network.proxy_username = "user".into();
        network.proxy_password = "proxy-secret".into();

        let lastfm = LastFmClient::with_network_config("appkey", "appsecret", &network);
        assert!(lastfm.is_ok());
        let lb = ListenBrainzClient::with_network(&network);
        assert!(lb.is_ok());

        let mut lastfm_config = LastFmConfig::new("appkey", "appsecret");
        lastfm_config.proxy_url = Some("http://user:proxy-secret@127.0.0.1:8080".into());
        let debug = format!("{lastfm_config:?}");
        assert!(debug.contains("<configured>"));
        assert!(!debug.contains("proxy-secret"));
        let mut lb_config = ListenBrainzConfig::default();
        lb_config.proxy_url = Some("http://user:proxy-secret@127.0.0.1:8080".into());
        let debug = format!("{lb_config:?}");
        assert!(debug.contains("<configured>"));
        assert!(!debug.contains("proxy-secret"));

        lastfm_config.proxy_url = Some("://not a valid proxy".into());
        assert!(LastFmClient::with_config(lastfm_config).is_err());
        lb_config.proxy_url = Some("://not a valid proxy".into());
        assert!(ListenBrainzClient::with_config(lb_config).is_err());

        let mut disabled = NetworkSettings::default();
        disabled.using_proxy = false;
        assert!(LastFmClient::with_network_config("appkey", "appsecret", &disabled).is_ok());
        assert!(ListenBrainzClient::with_network(&disabled).is_ok());
    }

    #[tokio::test]
    async fn manager_debug_redacts_secrets() {
        let lastfm_server = MockServer::start(200, "{}");
        let lb_server = MockServer::start(200, "{}");
        let mut manager = ScrobbleManager::new(
            lastfm_client(&lastfm_server),
            listenbrainz_client(&lb_server),
        );
        manager.set_lastfm_enabled(true);
        manager.set_lastfm_session("user", "SESSION_SECRET");
        manager.set_listenbrainz_enabled(true);
        manager.set_listenbrainz_token("TOKEN_SECRET");
        let debug = format!("{manager:?}");
        assert!(!debug.contains("SESSION_SECRET"));
        assert!(!debug.contains("TOKEN_SECRET"));
        assert!(!debug.contains("appsecret"));
        assert!(!debug.contains("appkey"));
    }
}
