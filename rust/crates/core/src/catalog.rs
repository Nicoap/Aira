use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use rustypipe::client::{ClientType, RustyPipe};
use rustypipe::model::richtext::ToPlaintext;
use rustypipe::model::{
    AlbumItem, AlbumType, ArtistItem, AudioFormat, MusicItem, MusicPlaylistItem, Thumbnail,
    TrackItem,
};
use rustypipe::param::{Country, Language, StreamFilter};

pub use rustypipe::client::OauthDeviceCode;
use crate::models::{
    Card, CardKind, DetailPage, ExploreFeed, ExploreShortcut, GenreItem, GenrePage, GenreSection,
    HomeFeed, HomeSection, LikeStatus, LyricsData, MoreAlbumsPage, PlaylistPage, RemoteCollection,
    SearchResults, SearchSuggestion, Track,
};
use crate::ratings::{self, SessionScope};
use crate::song_info;
use crate::yt_media::{self, CaptionTrack, ResolvedMedia};
use crate::yt_tv::{self, TvPlayerJs};

/// Safety cap for one category of a full remote library sync. If a paginator
/// still has a continuation token (or more items than this cap) after paging,
/// the collection is returned as incomplete so reconciliation skips deletions.
pub const LIBRARY_SYNC_ITEM_LIMIT: usize = 1000;
const LIBRARY_SYNC_MAX_PAGES: usize = 60;

/// How long a fetched Home feed / search result / genre list can be reused before
/// hitting the network again. Manual refresh invalidates the Home cache explicitly.
const HOME_CACHE_TTL: Duration = Duration::from_secs(90);
const SEARCH_CACHE_TTL: Duration = Duration::from_secs(120);
const SEARCH_CACHE_MAX_ENTRIES: usize = 32;
const GENRES_CACHE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// Per-section network deadline for Home/Search categories so one stalled YouTube
/// Music shelf cannot hold the whole screen hostage; already-successful sections
/// are still returned as partial results.
const SECTION_TIMEOUT: Duration = Duration::from_secs(8);

/// Append a shelf unless it is empty or another shelf with the same normalized title was
/// already merged (YouTube Music Home and Explore share several shelf names).
fn append_unique_home_section(
    sections: &mut Vec<HomeSection>,
    seen_titles: &mut HashSet<String>,
    section: HomeSection,
) {
    if section.cards.is_empty() {
        return;
    }
    let key = section.title.trim().to_lowercase();
    if !key.is_empty() && !seen_titles.insert(key) {
        return;
    }
    sections.push(section);
}

#[derive(Clone)]
struct CachedHome {
    key: String,
    at: Instant,
    feed: HomeFeed,
}

#[derive(Clone)]
struct CachedSearch {
    query: String,
    at: Instant,
    results: SearchResults,
}

#[derive(Clone)]
struct CachedGenres {
    at: Instant,
    items: Vec<GenreItem>,
}

async fn timed_section<F, T, E>(future: F) -> std::result::Result<T, String>
where
    F: std::future::Future<Output = std::result::Result<T, E>>,
    E: std::fmt::Display,
{
    match tokio::time::timeout(SECTION_TIMEOUT, future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err("timeout".to_string()),
    }
}

fn dedupe_preserving_order<T, K: Eq + std::hash::Hash>(
    items: Vec<T>,
    key: impl Fn(&T) -> K,
) -> Vec<T> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(key(item)))
        .collect()
}

fn finalize_remote_collection<T, K: Eq + std::hash::Hash>(
    items: Vec<T>,
    has_more: bool,
    item_limit: usize,
    key: impl Fn(&T) -> K,
) -> RemoteCollection<T> {
    let mut items = dedupe_preserving_order(items, key);
    let truncated = items.len() > item_limit;
    if truncated {
        items.truncate(item_limit);
    }
    RemoteCollection {
        items,
        complete: !has_more && !truncated,
    }
}

pub struct Catalog {
    rp: RustyPipe,
    _language: Language,
    country: Country,
    chart_key: String,
    home_limit: u32,
    hl: String,
    gl: String,
    storage_dir: PathBuf,
    http: reqwest::Client,
    tv_player: Mutex<Option<TvPlayerJs>>,
    web_player: Mutex<Option<TvPlayerJs>>,
    auth_cookie: Mutex<Option<String>>,
    artist_targets: Mutex<std::collections::BTreeMap<String, ArtistTargets>>,
    session_scope: Mutex<Option<(String, SessionScope)>>,
    /// Active Google account page id (`settings.account.page_id` / saved account row) applied
    /// as `X-Goog-PageId` on WEB_REMIX user-data requests so switching accounts uses the right
    /// delegated identity even when accounts share one browser cookie.
    page_id_override: Mutex<Option<String>>,
    stream_proxy: tokio::sync::Mutex<Option<crate::stream_proxy::StreamProxy>>,
    /// `network.direct_stream_enabled`: when true, resolved googlevideo URLs are handed to the
    /// player directly instead of being rewritten through the local chunk/range proxy.
    direct_stream: AtomicBool,
    force_direct_stream: AtomicBool,
    home_cache: Mutex<Option<CachedHome>>,
    search_cache: Mutex<Vec<CachedSearch>>,
    genres_cache: Mutex<Option<CachedGenres>>,
}

/// Map a persisted Aira locale code (e.g. `zh-Hant-TW`, `iw-IL`, `ru-RU`) to rustypipe's
/// [`Language`]. rustypipe cannot parse `zh-Hant-TW` directly (it only knows `zh-TW`), and its
/// `FromStr` strips subtags from the right, so explicit aliases are needed for the old app's
/// BCP-47 tags. Unknown locales fall back to English instead of Russian.
fn parse_content_language(language_code: &str) -> Language {
    let raw = language_code.trim().replace('_', "-");
    let lower = raw.to_ascii_lowercase();
    match lower.as_str() {
        "zh-hant-tw" | "zh-tw" | "zh-hant" | "zh-hk" | "zh-mo" => Language::ZhTw,
        "zh-cn" | "zh-hans" | "zh-sg" | "zh" => Language::ZhCn,
        "he-il" | "he" => Language::Iw,
        "in-id" | "in" => Language::Id,
        "pt-pt" => Language::PtPt,
        _ => raw.parse::<Language>().unwrap_or(Language::En),
    }
}

/// Map a persisted content-country code (`gl`) to rustypipe's [`Country`]. Falls back to the
/// legacy default region `VN` only when the value is empty or unknown.
fn parse_content_country(country_code: &str) -> Country {
    let normalized = country_code.trim().to_ascii_uppercase();
    if normalized.is_empty() {
        return Country::Vn;
    }
    normalized.parse::<Country>().unwrap_or(Country::Vn)
}

/// Compute YouTube Music's `hl` (content language) and `gl` (content region) codes for the
/// persisted locale/region pair, matching the old Kotlin `YouTubeLocale(location, language[0..2])`.
pub fn locale_hl_gl(language_code: &str, country_code: &str) -> (String, String) {
    let hl = language_code
        .trim()
        .replace('_', "-")
        .split('-')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let hl = if hl.is_empty() { "en".to_string() } else { hl };
    let gl = country_code.trim().to_ascii_uppercase();
    let gl = if gl.is_empty() { "VN".to_string() } else { gl };
    (hl, gl)
}

impl Catalog {
    pub fn new(storage_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(storage_dir)?;
        let language = Language::Ru;
        let country = Country::Ru;
        let rp = RustyPipe::builder()
            .storage_dir(storage_dir)
            .lang(language)
            .no_botguard()
            .no_reporter()
            .build()
            .map_err(|e| anyhow!("Не удалось инициализировать YouTube Music клиент: {e}"))?;
        Ok(Self {
            rp,
            _language: language,
            country,
            chart_key: "ZZ".to_string(),
            home_limit: 5,
            hl: "ru".to_string(),
            gl: "RU".to_string(),
            storage_dir: storage_dir.to_path_buf(),
            http: reqwest::Client::new(),
            tv_player: Mutex::new(None),
            web_player: Mutex::new(None),
            auth_cookie: Mutex::new(None),
            artist_targets: Mutex::default(),
            session_scope: Mutex::new(None),
            page_id_override: Mutex::new(None),
            stream_proxy: tokio::sync::Mutex::new(None),
            direct_stream: AtomicBool::new(false),
            force_direct_stream: AtomicBool::new(false),
            home_cache: Mutex::new(None),
            search_cache: Mutex::new(Vec::new()),
            genres_cache: Mutex::new(None),
        })
    }

    pub fn new_with_client_builder(storage_dir: &Path, client_builder: reqwest::ClientBuilder) -> Result<Self> {
        Self::new_with_client_builder_locale(storage_dir, client_builder, "ru", "RU")
    }

    /// Build the catalog with explicit content language and country codes (e.g. "en-US", "US").
    pub fn new_with_client_builder_locale(
        storage_dir: &Path,
        client_builder: reqwest::ClientBuilder,
        language_code: &str,
        country_code: &str,
    ) -> Result<Self> {
        std::fs::create_dir_all(storage_dir)?;
        let (hl, gl) = locale_hl_gl(language_code, country_code);
        let language = parse_content_language(language_code);
        let country = parse_content_country(country_code);
        let rp = RustyPipe::builder()
            .storage_dir(storage_dir)
            .lang(language)
            .no_botguard()
            .no_reporter()
            .build_with_client(client_builder)
            .map_err(|e| anyhow!("Не удалось инициализировать YouTube Music клиент: {e}"))?;
        Ok(Self {
            rp,
            _language: language,
            country,
            chart_key: "ZZ".to_string(),
            home_limit: 5,
            hl,
            gl,
            storage_dir: storage_dir.to_path_buf(),
            http: reqwest::Client::new(),
            tv_player: Mutex::new(None),
            web_player: Mutex::new(None),
            auth_cookie: Mutex::new(None),
            artist_targets: Mutex::default(),
            session_scope: Mutex::new(None),
            page_id_override: Mutex::new(None),
            stream_proxy: tokio::sync::Mutex::new(None),
            direct_stream: AtomicBool::new(false),
            force_direct_stream: AtomicBool::new(false),
            home_cache: Mutex::new(None),
            search_cache: Mutex::new(Vec::new()),
            genres_cache: Mutex::new(None),
        })
    }

    /// Applies persisted `content.chart_key` / `content.home_limit` preferences.
    pub fn with_content_preferences(mut self, chart_key: impl Into<String>, home_limit: u32) -> Self {
        self.set_content_preferences(chart_key, home_limit);
        self
    }

    pub fn set_content_preferences(&mut self, chart_key: impl Into<String>, home_limit: u32) {
        let chart_key = chart_key.into();
        self.chart_key = if chart_key.trim().is_empty() {
            "ZZ".to_string()
        } else {
            chart_key.trim().to_ascii_uppercase()
        };
        self.home_limit = normalize_home_limit(home_limit);
    }

    /// Drop the cached Home feed (used by explicit pull-to-refresh / refresh button).
    pub fn invalidate_home_cache(&self) {
        if let Ok(mut guard) = self.home_cache.lock() {
            *guard = None;
        }
    }

    pub fn invalidate_search_cache(&self) {
        if let Ok(mut guard) = self.search_cache.lock() {
            guard.clear();
        }
    }

    /// Session-sensitive cache key: logging in, switching accounts or overriding the
    /// delegated page id must never reuse another user's personalized Home shelves.
    fn session_cache_fingerprint(&self) -> String {
        let cookie = self.current_auth_cookie().unwrap_or_default();
        let page_id = self
            .page_id_override
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_default();
        let mut hasher = DefaultHasher::new();
        cookie.hash(&mut hasher);
        page_id.hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    }

    fn home_cache_key(&self, chart_key: &str, home_limit: u32) -> String {
        format!(
            "{}:{}:{}:{}:{}",
            chart_key.trim().to_ascii_uppercase(),
            normalize_home_limit(home_limit),
            self.hl,
            self.gl,
            self.session_cache_fingerprint()
        )
    }

    fn cached_home(&self, key: &str) -> Option<HomeFeed> {
        let guard = self.home_cache.lock().ok()?;
        let cached = guard.as_ref()?;
        if cached.key == key && cached.at.elapsed() < HOME_CACHE_TTL {
            Some(cached.feed.clone())
        } else {
            None
        }
    }

    fn store_home_cache(&self, key: String, feed: &HomeFeed) {
        if let Ok(mut guard) = self.home_cache.lock() {
            *guard = Some(CachedHome {
                key,
                at: Instant::now(),
                feed: feed.clone(),
            });
        }
    }

    fn cached_search(&self, query: &str) -> Option<SearchResults> {
        let guard = self.search_cache.lock().ok()?;
        guard
            .iter()
            .find(|entry| entry.query == query && entry.at.elapsed() < SEARCH_CACHE_TTL)
            .map(|entry| entry.results.clone())
    }

    fn store_search_cache(&self, query: &str, results: &SearchResults) {
        if let Ok(mut guard) = self.search_cache.lock() {
            guard.retain(|entry| entry.query != query);
            guard.push(CachedSearch {
                query: query.to_string(),
                at: Instant::now(),
                results: results.clone(),
            });
            while guard.len() > SEARCH_CACHE_MAX_ENTRIES {
                guard.remove(0);
            }
        }
    }

    fn cached_genres(&self) -> Option<Vec<GenreItem>> {
        let guard = self.genres_cache.lock().ok()?;
        let cached = guard.as_ref()?;
        if cached.at.elapsed() < GENRES_CACHE_TTL {
            Some(cached.items.clone())
        } else {
            None
        }
    }

    fn store_genres_cache(&self, items: &[GenreItem]) {
        if let Ok(mut guard) = self.genres_cache.lock() {
            *guard = Some(CachedGenres {
                at: Instant::now(),
                items: items.to_vec(),
            });
        }
    }

    /// Use the app's configured HTTP client (proxy settings) for YouTube TV playback requests.
    pub fn set_http_client(&mut self, client: reqwest::Client) {
        self.http = client;
    }

    /// Applies persisted `network.direct_stream_enabled`. When enabled, resolved stream URLs
    /// bypass the local range/chunk proxy (googlevideo serves them directly to mpv).
    pub fn set_direct_stream(&self, enabled: bool) {
        self.direct_stream.store(enabled, Ordering::Relaxed);
    }

    pub fn direct_stream_enabled(&self) -> bool {
        self.direct_stream.load(Ordering::Relaxed)
    }

    /// Android MediaPlayer cannot use the local range proxy reliably; bypass it for all
    /// containers when the mobile host resolves a stream for direct playback.
    pub fn set_force_direct_stream(&self, enabled: bool) {
        self.force_direct_stream.store(enabled, Ordering::Relaxed);
    }

    /// Override the delegated Google account page id sent with cookie-authenticated requests.
    /// Pass an empty string to clear it (logout/guest).
    pub fn set_page_id_override(&self, page_id: &str) {
        if let Ok(mut guard) = self.page_id_override.lock() {
            let trimmed = page_id.trim();
            *guard = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
    }

    fn apply_page_id_override(&self, mut scope: SessionScope) -> SessionScope {
        if let Ok(guard) = self.page_id_override.lock() {
            if let Some(page_id) = guard.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                scope.page_id = Some(page_id.to_string());
            }
        }
        scope
    }

    /// Route a resolved stream URL through the local proxy unless direct streaming is enabled.
    async fn route_stream_url(&self, url: &str, content_length: Option<u64>, mime: &str) -> Result<String> {
        if self.force_direct_stream.load(Ordering::Relaxed) || self.direct_stream_enabled() {
            return Ok(url.to_string());
        }
        Ok(self.stream_proxy().await?.register(url, content_length, mime))
    }

    async fn tv_player(&self) -> Result<TvPlayerJs> {
        if let Ok(guard) = self.tv_player.lock() {
            if let Some(player) = guard.as_ref() {
                return Ok(player.clone());
            }
        }
        let player = yt_tv::fetch_player_js(&self.http).await?;
        if let Ok(mut guard) = self.tv_player.lock() {
            *guard = Some(player.clone());
        }
        Ok(player)
    }

    async fn web_player(&self, video_id: &str) -> Result<TvPlayerJs> {
        if let Ok(guard) = self.web_player.lock() {
            if let Some(player) = guard.as_ref() {
                return Ok(player.clone());
            }
        }
        let player = yt_tv::fetch_web_player_js(&self.http, video_id).await?;
        if let Ok(mut guard) = self.web_player.lock() {
            *guard = Some(player.clone());
        }
        Ok(player)
    }

    async fn stream_proxy(&self) -> Result<crate::stream_proxy::StreamProxy> {
        let mut guard = self.stream_proxy.lock().await;
        if let Some(proxy) = guard.as_ref() {
            return Ok(proxy.clone());
        }
        let proxy = crate::stream_proxy::StreamProxy::start(self.http.clone()).await?;
        *guard = Some(proxy.clone());
        Ok(proxy)
    }

    async fn resolve_stream_tv_info(&self, video_id: &str) -> Result<(String, Option<u64>)> {
        let token = self
            .rp
            .user_auth_access_token()
            .await
            .map_err(|e| anyhow!("YouTube login token unavailable: {e}"))?;
        let player = self.tv_player().await?;
        yt_tv::resolve_stream_with_len(
            &self.http,
            &self.storage_dir,
            &token,
            video_id,
            &self.hl,
            &self.gl,
            &player,
        )
        .await
    }

    pub fn chart_key(&self) -> &str {
        &self.chart_key
    }

    pub fn home_limit(&self) -> u32 {
        self.home_limit
    }

    pub async fn caption_url(&self, video_id: &str, preferred_lang: &str) -> Result<Option<String>> {
        let cookie = self.current_auth_cookie().unwrap_or_default();
        let mut captions: Vec<CaptionTrack> = Vec::new();
        let mut direct_ok = false;
        if let Ok(root) =
            yt_media::web_remix_response(&self.http, video_id, &self.hl, &self.gl, &cookie, None)
                .await
        {
            if let Ok(payload) = yt_media::parse_player_payload(&root) {
                direct_ok = true;
                captions = payload.captions;
            }
        }
        if captions.is_empty() && !direct_ok {
            if let Ok(root) =
                yt_media::visionos_response(&self.http, video_id, &self.hl, &self.gl).await
            {
                if let Ok(payload) = yt_media::parse_player_payload(&root) {
                    direct_ok = true;
                    captions = payload.captions;
                }
            }
        }
        if captions.is_empty() && !direct_ok {
            let player = self
                .rp
                .query()
                .player(video_id)
                .await
                .map_err(|e| anyhow!("Не удалось получить субтитры: {e}"))?;
            captions = player
                .subtitles
                .iter()
                .map(|s| CaptionTrack {
                    lang: s.lang.clone(),
                    name: s.lang_name.clone(),
                    url: s.url.clone(),
                    auto_generated: s.auto_generated,
                })
                .collect();
        }
        Ok(yt_media::select_caption_url(&captions, preferred_lang).map(str::to_string))
    }

    pub async fn home(&self) -> Result<HomeFeed> {
        self.home_with_preferences(&self.chart_key, self.home_limit).await
    }

    /// POST a raw WEB_REMIX `/browse` request. Signed-in cookies (with
    /// `SAPISIDHASH` + delegated page id) are used when available; feeds that
    /// also exist logged out (`FEmusic_home`, `FEmusic_explore`) fall back to an
    /// anonymous request when the cookie session cannot be used.
    async fn fetch_web_browse(
        &self,
        browse_id: Option<&str>,
        params: Option<&str>,
        continuation: Option<&str>,
        require_auth: bool,
    ) -> Result<serde_json::Value> {
        let url = crate::ytmusic_account::browse_url();
        if let Some(cookie) = self.current_auth_cookie() {
            match self.ensure_session_scope(&cookie).await {
                Ok(scope) if scope.logged_in => {
                    let body = crate::ytmusic_account::build_authenticated_browse_body(
                        &self.hl,
                        &self.gl,
                        &scope,
                        browse_id,
                        params,
                        continuation,
                    );
                    let request = self.music_web_request(&url, &cookie, &scope, &body)?;
                    match request.send().await {
                        Ok(response) => {
                            let status = response.status();
                            let text = response.text().await.unwrap_or_default();
                            match parse_web_browse_text(status, &text) {
                                Ok(value) => {
                                    if require_auth
                                        && crate::ytmusic_account::is_sign_in_required(&value)
                                    {
                                        return Err(anyhow!(
                                            "YouTube Music session is not signed in (cookie may have expired)"
                                        ));
                                    }
                                    return Ok(value);
                                }
                                Err(e) if require_auth => return Err(e),
                                Err(_) => {}
                            }
                        }
                        Err(e) => {
                            let err = anyhow!("YouTube Music browse request failed: {e}");
                            if require_auth {
                                return Err(err);
                            }
                        }
                    }
                }
                Ok(_) if require_auth => {
                    return Err(anyhow!(
                        "YouTube Music session is not signed in (cookie may have expired)"
                    ));
                }
                Err(e) if require_auth => return Err(e),
                _ => {}
            }
        } else if require_auth {
            return Err(anyhow!("Sign in to YouTube Music to load account data"));
        }

        let visitor_data = self.session_scope.lock().ok().and_then(|guard| {
            guard
                .as_ref()
                .and_then(|(_, scope)| scope.visitor_data.clone())
        });
        let body = crate::ytmusic_account::build_anonymous_browse_body(
            &self.hl,
            &self.gl,
            visitor_data.as_deref(),
            browse_id,
            params,
            continuation,
        );
        let request = self
            .http
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Origin", ratings::MUSIC_ORIGIN)
            .header("Referer", format!("{}/", ratings::MUSIC_ORIGIN))
            .header("User-Agent", ratings::WEB_USER_AGENT)
            .header("Accept-Language", "en-US,en;q=0.8")
            .header("X-YouTube-Client-Name", ratings::WEB_REMIX_CLIENT_ID)
            .header("X-YouTube-Client-Version", ratings::WEB_REMIX_CLIENT_VERSION)
            .header("X-Goog-Api-Format-Version", "1");
        let response = request
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow!("YouTube Music browse request failed: {e}"))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| anyhow!("YouTube Music browse response read failed: {e}"))?;
        parse_web_browse_text(status, &text)
    }

    /// POST a raw WEB_REMIX `/next` request (radio/mix queue generation and
    /// continuation). Uses the signed-in browser session when available and
    /// falls back to an anonymous WEB_REMIX request for public radio mixes.
    async fn fetch_web_next(
        &self,
        body_for_scope: impl Fn(&ratings::SessionScope) -> serde_json::Value,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/next?prettyPrint=false", ratings::MUSIC_API_BASE);
        if let Some(cookie) = self.current_auth_cookie() {
            if let Ok(scope) = self.ensure_session_scope(&cookie).await {
                if scope.logged_in {
                    let body = body_for_scope(&scope);
                    if let Ok(request) = self.music_web_request(&url, &cookie, &scope, &body) {
                        let outcome = match request.send().await {
                            Ok(response) => {
                                let status = response.status();
                                let text = response.text().await.unwrap_or_default();
                                parse_web_browse_text(status, &text)
                            }
                            Err(e) => Err(anyhow!("YouTube Music next request failed: {e}")),
                        };
                        if let Ok(value) = outcome {
                            if !crate::ytmusic_account::is_sign_in_required(&value) {
                                return Ok(value);
                            }
                        }
                    }
                }
            }
        }
        let scope = ratings::SessionScope::default();
        let body = body_for_scope(&scope);
        let request = self
            .http
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Origin", ratings::MUSIC_ORIGIN)
            .header("Referer", format!("{}/", ratings::MUSIC_ORIGIN))
            .header("User-Agent", ratings::WEB_USER_AGENT)
            .header("Accept-Language", "en-US,en;q=0.8")
            .header("X-YouTube-Client-Name", ratings::WEB_REMIX_CLIENT_ID)
            .header("X-YouTube-Client-Version", ratings::WEB_REMIX_CLIENT_VERSION)
            .header("X-Goog-Api-Format-Version", "1");
        let response = request
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow!("YouTube Music next request failed: {e}"))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| anyhow!("YouTube Music next response read failed: {e}"))?;
        parse_web_browse_text(status, &text)
    }

    /// Signed-in YouTube Music "Mixed for you" shelves (`FEmusic_mixed_for_you`,
    /// old Kotlin `getMixedForYou`). Personalized mixes are real playlist ids
    /// (`RDCLAK...`), playable through the normal playlist detail screen.
    pub async fn account_mixes(&self) -> Result<Vec<Card>> {
        let value = self
            .fetch_web_browse(
                Some(crate::ytmusic_account::MIXED_FOR_YOU_BROWSE_ID),
                None,
                None,
                true,
            )
            .await?;
        Ok(crate::ytmusic_account::parse_playlist_grid(&value).cards)
    }

    /// YouTube Music Explore feed (`FEmusic_explore`): new albums/singles,
    /// trending, new music videos, plus category shortcuts.
    pub async fn explore(&self) -> Result<ExploreFeed> {
        self.explore_browse(crate::ytmusic_account::EXPLORE_BROWSE_ID, None)
            .await
    }

    /// Load one of the Explore category feeds (New releases, Charts, Moods &
    /// genres, or a mood/genre grid) through the same raw WEB_REMIX parser.
    pub async fn explore_browse(
        &self,
        browse_id: &str,
        params: Option<&str>,
    ) -> Result<ExploreFeed> {
        let value = self
            .fetch_web_browse(Some(browse_id), params, None, false)
            .await?;
        let feed = crate::ytmusic_account::parse_explore(&value);
        if feed.is_empty() {
            return Err(anyhow!("YouTube Music returned no shelves for {browse_id}"));
        }
        Ok(feed)
    }

    /// Loads the home feed using explicit `chart_key` (`"ZZ"` = Global) and
    /// section `home_limit` values without mutating the catalog.
    pub async fn home_with_preferences(&self, chart_key: &str, home_limit: u32) -> Result<HomeFeed> {
        let cache_key = self.home_cache_key(chart_key, home_limit);
        if let Some(cached) = self.cached_home(&cache_key) {
            return Ok(cached);
        }
        let rp = &self.rp;
        // Signed-in Home: pull the user's own YouTube Music data (history, likes, saved
        // albums/artists/playlists) so recommendations/listen-again reflect the actual account.
        let auth_query = self.rp.query();
        // YouTube Music user data (history/liked/saved) is a WEB_REMIX endpoint that
        // requires browser cookie auth. TV OAuth tokens are only valid for TV/account APIs.
        let authenticated = auth_query.auth_enabled(ClientType::Desktop)
            || auth_query.auth_enabled(ClientType::DesktopMusic);
        let chart_country = chart_country_for_key(chart_key, self.country);

        // Start personalized user-data calls and public discovery shelves together instead of
        // awaiting the personal group before issuing charts/new-releases/new-videos.
        let personal_fut = async {
            let mut personal_sections: Vec<HomeSection> = Vec::new();
            let mut personal_picks: Vec<Card> = Vec::new();
            if authenticated {
                let qh = self.rp.query().authenticated();
                let ql = self.rp.query().authenticated();
                let qr = self.rp.query().authenticated();
                let qp = self.rp.query().authenticated();
                let saved_albums_fut = async {
                    match timed_section(self.fetch_web_browse(
                        Some(crate::ytmusic_account::LIBRARY_ALBUMS_BROWSE_ID),
                        Some(crate::ytmusic_account::LIBRARY_ALBUMS_PARAMS),
                        None,
                        true,
                    ))
                    .await
                    {
                        Ok(value) => crate::ytmusic_account::parse_library_albums(&value)
                            .cards
                            .into_iter()
                            .take(18)
                            .collect::<Vec<Card>>(),
                        Err(_) => Vec::new(),
                    }
                };
                let (hist_res, liked_res, albums_cards, artists_res, playlists_res) = tokio::join!(
                    timed_section(qh.music_history()),
                    timed_section(ql.music_liked_tracks()),
                    saved_albums_fut,
                    timed_section(qr.music_saved_artists()),
                    timed_section(qp.music_saved_playlists())
                );
                let mut history_tracks: Vec<Track> = Vec::new();
                if let Ok(p) = hist_res {
                    for h in p.items {
                        history_tracks.push(track_from_item(&h.item));
                    }
                }
                let mut liked_tracks: Vec<Track> = Vec::new();
                if let Ok(p) = liked_res {
                    liked_tracks = p.tracks.items.iter().map(track_from_item).collect();
                }
                if !history_tracks.is_empty() {
                    personal_picks = history_tracks.iter().take(12).cloned().map(card_from_track).collect();
                    personal_sections.push(HomeSection {
                        title: "Listen again".into(),
                        cards: history_tracks.iter().take(18).cloned().map(card_from_track).collect(),
                    });
                }
                if !liked_tracks.is_empty() {
                    if personal_picks.is_empty() {
                        personal_picks = liked_tracks.iter().take(12).cloned().map(card_from_track).collect();
                    }
                    personal_sections.push(HomeSection {
                        title: "Liked songs".into(),
                        cards: liked_tracks.iter().take(18).cloned().map(card_from_track).collect(),
                    });
                }
                if !albums_cards.is_empty() {
                    personal_sections.push(HomeSection {
                        title: "Your albums".into(),
                        cards: albums_cards,
                    });
                }
                if let Ok(p) = artists_res {
                    let cards: Vec<Card> = p.items.iter().take(18).map(artist_card).collect();
                    if !cards.is_empty() {
                        personal_sections.push(HomeSection { title: "Your artists".into(), cards });
                    }
                }
                if let Ok(p) = playlists_res {
                    let cards: Vec<Card> = p.items.iter().take(18).map(playlist_card).collect();
                    if !cards.is_empty() {
                        personal_sections.push(HomeSection { title: "Your playlists".into(), cards });
                    }
                }
            }
            (personal_sections, personal_picks)
        };
        let public_fut = async {
            let charts_fut = async {
                match timed_section(rp.query().music_charts(Some(chart_country))).await {
                    Ok(c) => Ok(c),
                    Err(_) => timed_section(rp.query().music_charts(None)).await,
                }
            };
            let q_albums = rp.query();
            let q_videos = rp.query();
            tokio::join!(
                timed_section(self.fetch_web_browse(
                    Some(crate::ytmusic_account::HOME_BROWSE_ID),
                    None,
                    None,
                    false
                )),
                timed_section(self.fetch_web_browse(
                    Some(crate::ytmusic_account::EXPLORE_BROWSE_ID),
                    None,
                    None,
                    false
                )),
                charts_fut,
                timed_section(q_albums.music_new_albums()),
                timed_section(q_videos.music_new_videos())
            )
        };

        let (
            (personal_sections, personal_picks),
            (raw_home_res, raw_explore_res, charts_res, albums_res, videos_res),
        ) = tokio::join!(personal_fut, public_fut);

        let mut errors: Vec<String> = Vec::new();
        let charts = match charts_res {
            Ok(c) => Some(c),
            Err(e) => {
                errors.push(format!("Чарты: {e}"));
                None
            }
        };
        let albums = match albums_res {
            Ok(a) => Some(a),
            Err(e) => {
                errors.push(format!("Новые релизы: {e}"));
                None
            }
        };
        let videos = match videos_res {
            Ok(v) => Some(v),
            Err(e) => {
                errors.push(format!("Новые клипы: {e}"));
                None
            }
        };

        let mut quick_picks: Vec<Card> = Vec::new();
        let mut quick_title: String = String::new();
        let mut sections: Vec<HomeSection> = Vec::new();
        let mut seen_titles: HashSet<String> = HashSet::new();
        let mut push_section = |sections: &mut Vec<HomeSection>, section: HomeSection| {
            append_unique_home_section(sections, &mut seen_titles, section);
        };
        let mut home_continuation: Option<String> = None;
        let mut explore_shortcuts: Vec<ExploreShortcut> = Vec::new();

        // Personal account shelves lead the feed so recommendations are not buried under
        // generic charts/new-release shelves.
        for section in personal_sections {
            push_section(&mut sections, section);
        }

        // Raw YouTube Music Home shelves first (signed-in account mixes,
        // Quick picks, Listen again, moods, etc.; logged-out home shelves too).
        if let Ok(value) = raw_home_res {
            let parsed = crate::ytmusic_account::parse_home(&value);
            if !parsed.quick_picks.is_empty() {
                quick_picks = parsed.quick_picks;
                quick_title = parsed.quick_title;
            }
            home_continuation = parsed
                .continuation
                .filter(|token| !token.trim().is_empty());
            for section in parsed.sections {
                push_section(&mut sections, section);
            }
        }

        // YouTube Music Explore (FEmusic_explore): category shortcuts and its shelves
        // (New albums & singles, Trending, New music videos, ...) live directly in Home
        // next to the personal shelves instead of behind a separate page.
        if let Ok(value) = raw_explore_res {
            let explore = crate::ytmusic_account::parse_explore(&value);
            explore_shortcuts = explore.shortcuts;
            for section in explore.sections {
                push_section(&mut sections, section);
            }
        }

        if quick_picks.is_empty() && !personal_picks.is_empty() {
            quick_picks = personal_picks;
            quick_title = "Made for you".into();
        }

        if let Some(charts) = &charts {
            let picks = if charts.trending_tracks.is_empty() {
                &charts.top_tracks
            } else {
                &charts.trending_tracks
            };
            if quick_picks.is_empty() {
                quick_picks = picks.iter().take(8).map(|t| card_from_track(track_from_item(t))).collect();
            }

            if !charts.top_tracks.is_empty() {
                push_section(&mut sections, HomeSection {
                    title: "Top tracks".into(),
                    cards: charts.top_tracks.iter().take(18).map(track_card).collect(),
                });
            }
            if !charts.artists.is_empty() {
                push_section(&mut sections, HomeSection {
                    title: "Popular artists".into(),
                    cards: charts.artists.iter().take(16).map(artist_card).collect(),
                });
            }
            if !charts.playlists.is_empty() {
                push_section(&mut sections, HomeSection {
                    title: "Top playlists".into(),
                    cards: charts.playlists.iter().take(16).map(playlist_card).collect(),
                });
            }
        }

        if let Some(albums) = &albums {
            if !albums.is_empty() {
                push_section(&mut sections, HomeSection {
                    title: "New releases".into(),
                    cards: albums.iter().take(18).map(album_card).collect(),
                });
            }
        }

        if let Some(videos) = &videos {
            if !videos.is_empty() {
                if quick_picks.is_empty() {
                    quick_picks = videos.iter().take(8).map(track_card).collect();
                }
                push_section(&mut sections, HomeSection {
                    title: "New videos".into(),
                    cards: videos.iter().take(18).map(track_card).collect(),
                });
            }
        }

        if sections.is_empty() {
            return Err(anyhow!("Не удалось загрузить главную страницу: {}", errors.join("; ")));
        }
        // Show every shelf YouTube Music returned (signed-in Home regularly has
        // more than the legacy home_limit of 5), capped only as a sanity guard.
        let _ = home_limit;
        sections.truncate(30);

        let feed = HomeFeed {
            quick_picks,
            quick_title,
            sections,
            explore_shortcuts,
            continuation: home_continuation,
        };
        self.store_home_cache(cache_key, &feed);
        Ok(feed)
    }

    /// Fetch the next page of YouTube Music Home shelves using the continuation token returned
    /// with the first home page. Explore shelves are already embedded in the first page.
    pub async fn home_continuation(&self, continuation: &str) -> Result<HomeFeed> {
        let token = continuation.trim();
        if token.is_empty() {
            return Err(anyhow!("empty home continuation token"));
        }
        let value = self
            .fetch_web_browse(
                Some(crate::ytmusic_account::HOME_BROWSE_ID),
                None,
                Some(token),
                false,
            )
            .await?;
        let parsed = crate::ytmusic_account::parse_home(&value);
        if parsed.quick_picks.is_empty() && parsed.sections.is_empty() {
            return Err(anyhow!("YouTube Music returned no more Home shelves"));
        }
        Ok(HomeFeed {
            quick_picks: parsed.quick_picks,
            quick_title: parsed.quick_title,
            sections: parsed.sections,
            explore_shortcuts: Vec::new(),
            continuation: parsed.continuation,
        })
    }

    pub async fn search(&self, query: &str) -> Result<Vec<Card>> {
        let res = self.rp.query().music_search_tracks(query).await.map_err(|e| anyhow!("{e}"))?;
        Ok(res.items.items.iter().take(24).map(track_card).collect())
    }

    pub async fn search_all(&self, query: &str) -> Result<SearchResults> {
        if let Some(cached) = self.cached_search(query) {
            return Ok(cached);
        }
        let q_tracks = self.rp.query();
        let q_albums = self.rp.query();
        let q_artists = self.rp.query();
        let q_playlists = self.rp.query();
        let q_videos = self.rp.query();
        let (tracks_res, albums_res, artists_res, playlists_res, videos_res) = tokio::join!(
            timed_section(q_tracks.music_search_tracks(query)),
            timed_section(q_albums.music_search_albums(query)),
            timed_section(q_artists.music_search_artists(query)),
            timed_section(q_playlists.music_search_playlists(query, false)),
            timed_section(q_videos.music_search_videos(query)),
        );
        let mut errors = Vec::new();
        let mut succeeded = 0usize;
        let mut out = SearchResults::default();

        match tracks_res {
            Ok(r) => {
                succeeded += 1;
                out.tracks = r.items.items.iter().take(24).map(track_card).collect();
            }
            Err(e) => errors.push(format!("Треки: {e}")),
        }
        match albums_res {
            Ok(r) => {
                succeeded += 1;
                out.albums = r.items.items.iter().take(24).map(album_card).collect();
            }
            Err(e) => errors.push(format!("Альбомы: {e}")),
        }
        match artists_res {
            Ok(r) => {
                succeeded += 1;
                out.artists = r.items.items.iter().take(24).map(artist_card).collect();
            }
            Err(e) => errors.push(format!("Исполнители: {e}")),
        }
        match playlists_res {
            Ok(r) => {
                succeeded += 1;
                out.playlists = r.items.items.iter().take(24).map(playlist_card).collect();
            }
            Err(e) => errors.push(format!("Плейлисты: {e}")),
        }
        match videos_res {
            Ok(r) => {
                succeeded += 1;
                out.videos = r.items.items.iter().take(24).map(track_card).collect();
            }
            Err(e) => errors.push(format!("Видео: {e}")),
        }

        if succeeded == 0 && !errors.is_empty() {
            return Err(anyhow!("Поиск не удался: {}", errors.join("; ")));
        }
        // Only cache complete responses; partial timeout/error results stay retryable.
        if succeeded == 5 && errors.is_empty() {
            self.store_search_cache(query, &out);
        }
        Ok(out)
    }

    /// Look up a single chosen artist without splitting punctuation inside the name.
    pub async fn find_credit(&self, name: &str) -> Result<Option<String>> {
        let name = name.trim();
        if name.is_empty() {
            return Ok(None);
        }
        let result = self.rp.query().music_search_artists(name).await.map_err(|e| anyhow!("{e}"))?;
        let artists = &result.items.items;
        let needle = name.to_lowercase();
        Ok(artists.iter().find(|artist| artist.name.trim().to_lowercase() == needle)
            .or_else(|| artists.first()).map(|artist| artist.id.clone()))
    }

    /// Resolve a free-form artist credit (from a track/card row) to an artist card via search.
    /// Track substrings are joined as "A, B" and videos may use "A feat. B"; split those credits'
    /// search candidates first so the first credited artist is opened instead of an unrelated first
    /// search hit for the whole combined string.
    pub async fn find_artist(&self, name: &str) -> Result<Option<Card>> {
        let query = name.trim();
        if query.is_empty() {
            return Ok(None);
        }
        let candidates = artist_credit_candidates(query);
        if candidates.is_empty() {
            return Ok(None);
        }
        for (index, candidate) in candidates.iter().enumerate() {
            let r = self
                .rp
                .query()
                .music_search_artists(candidate)
                .await
                .map_err(|e| anyhow!("{e}"))?;
            let cards: Vec<Card> = r.items.items.iter().map(artist_card).collect();
            let needle = candidate.to_lowercase();
            if let Some(exact) = cards.iter().find(|c| c.title.trim().to_lowercase() == needle) {
                return Ok(Some(exact.clone()));
            }
            // Preserve the legacy single-name fallback for slightly different display names, but
            // only for the first clean credit candidate (never for the raw combined string).
            if index == 0 {
                if let Some(first) = cards.first() {
                    return Ok(Some(first.clone()));
                }
            }
        }
        Ok(None)
    }

    /// Resolve an album by exact (normalized) title + artist through YouTube Music album
    /// search. Used to turn legacy album-name-only rows into a navigable `MPREb_...` id.
    pub async fn find_album(&self, title: &str, artist: &str) -> Result<Option<Card>> {
        let title = title.trim();
        if title.is_empty() {
            return Ok(None);
        }
        let primary_artist = artist.split(',').next().unwrap_or(artist).trim();
        let query = format!("{} {}", title, primary_artist);
        let r = self
            .rp
            .query()
            .music_search_albums(query.trim())
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let cards: Vec<Card> = r.items.items.iter().map(album_card).collect();
        let needle = normalize_track_match(title, None);
        let artist_norm = normalize_track_match(primary_artist, None);
        Ok(cards.into_iter().find(|card| {
            if normalize_track_match(&card.title, None) != needle {
                return false;
            }
            artist_norm.is_empty()
                || normalize_track_match(&card.subtitle, None).contains(&artist_norm)
        }))
    }

    pub async fn suggestions(&self, query: &str) -> Result<SearchSuggestion> {
        let res = self
            .rp
            .query()
            .music_search_suggestion(query)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        Ok(SearchSuggestion {
            terms: res.terms,
            cards: res.items.iter().filter_map(music_item_card).collect(),
        })
    }

    pub async fn genres(&self) -> Result<Vec<GenreItem>> {
        if let Some(items) = self.cached_genres() {
            return Ok(items);
        }
        let items = self.rp.query().music_genres().await.map_err(|e| anyhow!("{e}"))?;
        let mapped: Vec<GenreItem> = items
            .into_iter()
            .map(|g| GenreItem {
                id: g.id,
                name: g.name,
                is_mood: g.is_mood,
                color: g.color,
            })
            .collect();
        self.store_genres_cache(&mapped);
        Ok(mapped)
    }

    pub async fn genre_page(&self, genre_id: &str) -> Result<GenrePage> {
        let genre = self
            .rp
            .query()
            .music_genre(genre_id)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        Ok(GenrePage {
            id: genre.id,
            title: genre.name,
            sections: genre
                .sections
                .iter()
                .map(|s| GenreSection {
                    title: s.name.clone(),
                    subgenre_id: s.subgenre_id.clone(),
                    cards: s.playlists.iter().map(playlist_card).collect(),
                })
                .collect(),
        })
    }

    pub async fn auth_get_code(&self) -> Result<OauthDeviceCode> {
        self.rp.user_auth_get_code().await.map_err(|e| anyhow!("{e}"))
    }

    pub async fn auth_login(&self, code: &OauthDeviceCode) -> Result<bool> {
        self.rp.user_auth_login(code).await.map_err(|e| anyhow!("{e}"))
    }

    pub async fn auth_wait_login(&self, code: &OauthDeviceCode) -> Result<()> {
        // rustypipe 0.11.4 calls `error_for_status()` before decoding the token
        // response. Google answers a still-pending device login with HTTP 400
        // `authorization_pending`, which made `user_auth_wait_for_login` fail on
        // its very first poll. Poll here, treating HTTP 400 as "still pending"
        // until the device code expires; a completed login still returns 200
        // with the token and is cached by rustypipe.
        let deadline = std::time::Instant::now()
            + Duration::from_secs(u64::from(code.expires_in.max(1)));
        loop {
            match self.rp.user_auth_login(code).await {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(e) => {
                    let err = anyhow!("{e}");
                    let pending = err.chain().any(|cause| {
                        cause
                            .downcast_ref::<reqwest::Error>()
                            .and_then(|r| r.status())
                            .map(|s| s.as_u16() == 400)
                            .unwrap_or(false)
                    });
                    if !pending {
                        return Err(err);
                    }
                }
            }
            if std::time::Instant::now() >= deadline {
                return Err(anyhow!("Sign-in code expired; request a new code"));
            }
            let interval = u64::from(code.interval.max(2));
            tokio::time::sleep(Duration::from_secs(interval)).await;
        }
    }

    pub async fn auth_check_login(&self) -> Result<()> {
        self.rp.user_auth_check_login().await.map_err(|e| anyhow!("{e}"))
    }

    /// Resolve the signed-in YouTube channel name and avatar through the InnerTube
    /// accounts list endpoint using the OAuth bearer token.
    pub async fn account_profile(&self) -> Result<(String, Option<String>)> {
        let token = self
            .rp
            .user_auth_access_token()
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let body = serde_json::json!({
            "context": { "client": {
                "clientName": "TVHTML5_SIMPLY_EMBEDDED_PLAYER",
                "clientVersion": "2.0", "hl": "en", "gl": "US"
            }}
        });
        let value: serde_json::Value = self
            .http
            .post("https://www.youtube.com/youtubei/v1/account/accounts_list?prettyPrint=false")
            .bearer_auth(token)
            .header("X-Goog-Api-Format-Version", "2")
            .header("Origin", "https://www.youtube.com")
            .header("User-Agent", "Mozilla/5.0 (SMART-TV; Linux; Tizen 5.0) AppleWebKit/538.1 (KHTML, like Gecko) Version/5.0 NativeTVAds Safari/538.1")
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow!("{e}"))?
            .error_for_status()
            .map_err(|e| anyhow!("{e}"))?
            .json()
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let mut accounts = ratings::parse_accounts_list_accounts(&value);
        if accounts.is_empty() {
            if let Some(info) = ratings::parse_account_menu_info(&value) {
                accounts.push(info);
            }
        }
        let account = accounts
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("account profile missing in response"))?;
        if account.name.trim().is_empty() {
            return Err(anyhow!("account name missing in response"));
        }
        Ok((account.name, account.thumb))
    }

    /// Read the signed-in account header using web cookies (used by browser login,
    /// where TV OAuth profile API is unavailable). Tries WEB_REMIX `account_menu`
    /// first, then the youtube.com account switcher endpoint and the signed-in
    /// home header as fallbacks; a missing avatar is enriched from those sources.
    pub async fn account_profile_cookie(&self, cookie: &str) -> Result<(String, Option<String>)> {
        self.account_profile_cookie_info(cookie)
            .await
            .map(|info| (info.name, info.thumb))
    }

    /// Full cookie profile including email/handle and page id when the response exposes them.
    pub async fn account_profile_cookie_info(
        &self,
        cookie: &str,
    ) -> Result<ratings::AccountProfileInfo> {
        let cookie = cookie.trim();
        if cookie.is_empty() {
            return Err(anyhow!("no browser cookie"));
        }
        if ratings::sapisid_from_cookie(cookie).is_none() {
            return Err(anyhow!("cookie has no SAPISID/__Secure-3PAPISID/__Secure-1PAPISID"));
        }
        let scope = self
            .ensure_session_scope(cookie)
            .await
            .unwrap_or_else(|_| SessionScope {
                logged_in: true,
                auth_user: "0".to_string(),
                ..SessionScope::default()
            });
        let auth = ratings::sapisid_hash_header(
            cookie,
            ratings::MUSIC_ORIGIN,
            ratings::now_unix_secs(),
        )
        .ok_or_else(|| anyhow!("cookie has no SAPISID family value"))?;

        let body = serde_json::json!({
            "context": ratings::build_context(&self.hl, &self.gl, &scope),
        });
        let mut req = self
            .http
            .post(ratings::account_menu_url())
            .header("Cookie", cookie)
            .header("Authorization", &auth)
            .header("X-Origin", ratings::MUSIC_ORIGIN)
            .header("Origin", ratings::MUSIC_ORIGIN)
            .header("Referer", format!("{}/", ratings::MUSIC_ORIGIN))
            .header("User-Agent", ratings::WEB_USER_AGENT)
            .header("X-YouTube-Client-Name", ratings::WEB_REMIX_CLIENT_ID)
            .header("X-YouTube-Client-Version", scope.client_version())
            .header("X-Goog-Api-Format-Version", "1")
            .header("X-Goog-AuthUser", scope.auth_user());
        if let Some(page_id) = scope.page_id.as_deref().filter(|s| !s.trim().is_empty()) {
            req = req.header("X-Goog-PageId", page_id);
        }
        let menu_error: Option<String> = match req.json(&body).send().await {
            Ok(resp) => {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                if status.is_success() {
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                        if let Some(mut profile) = ratings::parse_account_menu_info(&value) {
                            if profile.page_id.is_none() {
                                profile.page_id = scope.page_id.clone();
                            }
                            if profile
                                .thumb
                                .as_deref()
                                .map(str::trim)
                                .unwrap_or("")
                                .is_empty()
                            {
                                let mut accounts = self
                                    .fetch_account_switcher_accounts(cookie, &scope)
                                    .await
                                    .unwrap_or_default();
                                let home = self
                                    .account_profile_home_with_scope(cookie, &scope)
                                    .await
                                    .ok();
                                ratings::resolve_account_profiles(
                                    &mut profile,
                                    &mut accounts,
                                    home.as_ref(),
                                );
                            }
                            return Ok(profile);
                        }
                        Some("account name missing in cookie account response".into())
                    } else {
                        Some("account menu response was not JSON".into())
                    }
                } else {
                    Some(format!("account menu status: HTTP {status}"))
                }
            }
            Err(e) => Some(format!("account menu request: {e}")),
        };

        // Fallback: the youtube.com account switcher endpoint (plain signed GET
        // behind Google's XSSI guard), used by the old Kotlin client.
        if let Some(mut accounts) = self.fetch_account_switcher_accounts(cookie, &scope).await {
            if !accounts.is_empty() {
                let mut primary = accounts[0].clone();
                let home = if primary
                    .thumb
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                {
                    self.account_profile_home_with_scope(cookie, &scope)
                        .await
                        .ok()
                } else {
                    None
                };
                ratings::resolve_account_profiles(&mut primary, &mut accounts, home.as_ref());
                return Ok(primary);
            }
        }

        // Fallback: the signed-in home response embeds the active account strapline
        // and avatar in its first carousel header (old `HomeRepositoryImpl`).
        if let Ok(profile) = self.account_profile_home_with_scope(cookie, &scope).await {
            if !profile.name.trim().is_empty() {
                return Ok(profile);
            }
        }
        Err(anyhow!(
            "{}; account switcher and home header fallbacks failed",
            menu_error.unwrap_or_else(|| "account profile unavailable".into())
        ))
    }

    async fn fetch_account_switcher_accounts(
        &self,
        cookie: &str,
        scope: &SessionScope,
    ) -> Option<Vec<ratings::AccountProfileInfo>> {
        let auth = ratings::sapisid_hash_header(
            cookie,
            ratings::MUSIC_ORIGIN,
            ratings::now_unix_secs(),
        )?;
        let mut req = self
            .http
            .get(ratings::account_switcher_url())
            .header("Cookie", cookie)
            .header("Authorization", &auth)
            .header("X-Origin", ratings::MUSIC_ORIGIN)
            .header("Origin", ratings::MUSIC_ORIGIN)
            .header("Referer", format!("{}/", ratings::MUSIC_ORIGIN))
            .header("User-Agent", ratings::WEB_USER_AGENT)
            .header("X-Goog-AuthUser", scope.auth_user());
        if let Some(page_id) = scope.page_id.as_deref().filter(|s| !s.trim().is_empty()) {
            req = req.header("X-Goog-PageId", page_id);
        }
        match req.send().await {
            Ok(resp) if resp.status().is_success() => {
                let text = resp.text().await.unwrap_or_default();
                let accounts = ratings::parse_account_switcher_accounts(&text);
                if accounts.is_empty() {
                    None
                } else {
                    Some(accounts)
                }
            }
            _ => None,
        }
    }

    async fn account_profile_home_with_scope(
        &self,
        cookie: &str,
        scope: &SessionScope,
    ) -> Result<ratings::AccountProfileInfo> {
        let body = serde_json::json!({
            "context": ratings::build_context(&self.hl, &self.gl, scope),
            "browseId": "FEmusic_home",
        });
        let url = format!("{}/browse?prettyPrint=false", ratings::MUSIC_API_BASE);
        let response = self
            .music_web_request(&url, cookie, scope, &body)?
            .send()
            .await
            .map_err(|e| anyhow!("home account header request: {e}"))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(anyhow!("home account header status: HTTP {status}"));
        }
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| anyhow!("home account header response was not JSON: {e}"))?;
        if let Some(message) = ratings::parse_error_message(&value) {
            return Err(anyhow!("home account header error: {message}"));
        }
        ratings::parse_home_account_profile(&value)
            .ok_or_else(|| anyhow!("account header missing in home response"))
    }

    /// Read the active account header from the signed-in home feed using a cookie.
    pub async fn account_profile_home_cookie(
        &self,
        cookie: &str,
    ) -> Result<ratings::AccountProfileInfo> {
        let cookie = cookie.trim();
        if cookie.is_empty() {
            return Err(anyhow!("no browser cookie"));
        }
        let scope = self.ensure_session_scope(cookie).await?;
        self.account_profile_home_with_scope(cookie, &scope).await
    }

    /// Read the active account header from the signed-in home feed using the live session.
    pub async fn account_profile_home(&self) -> Result<ratings::AccountProfileInfo> {
        let cookie = self
            .current_auth_cookie()
            .ok_or_else(|| anyhow!("no browser cookie"))?;
        self.account_profile_home_cookie(&cookie).await
    }

    /// List every Google account available to the cookie session (old
    /// `getAccountListWithPageId`). Used to seed the multi-account manager after login.
    pub async fn accounts_list_cookie(
        &self,
        cookie: &str,
    ) -> Result<Vec<ratings::AccountProfileInfo>> {
        let cookie = cookie.trim();
        if cookie.is_empty() {
            return Err(anyhow!("no browser cookie"));
        }
        if ratings::sapisid_from_cookie(cookie).is_none() {
            return Err(anyhow!("cookie has no SAPISID/__Secure-3PAPISID/__Secure-1PAPISID"));
        }
        let scope = self
            .ensure_session_scope(cookie)
            .await
            .unwrap_or_else(|_| SessionScope {
                logged_in: true,
                auth_user: "0".to_string(),
                ..SessionScope::default()
            });
        if let Some(accounts) = self.fetch_account_switcher_accounts(cookie, &scope).await {
            if !accounts.is_empty() {
                return Ok(accounts);
            }
        }
        if let Ok(home) = self.account_profile_home_with_scope(cookie, &scope).await {
            if !home.name.trim().is_empty() {
                return Ok(vec![home]);
            }
        }
        Err(anyhow!("account switcher returned no accounts"))
    }

    pub async fn auth_logout(&self) -> Result<()> {
        // Clear both auth mechanisms: TV OAuth token and browser cookie cached by
        // rustypipe. `user_auth_logout` only knows about the OAuth token and returns
        // NoLogin for browser-cookie sessions, which used to leave the old cookie
        // authenticated in the live catalog after logout.
        let _ = self.rp.user_auth_logout().await;
        let _ = self.rp.user_auth_remove_cookie().await;
        self.prime_auth_cookie("");
        Ok(())
    }

    /// Apply a manually pasted YouTube Music cookie header to the live catalog client.
    pub async fn set_auth_cookie(&self, cookie: &str) -> Result<()> {
        let cookie = cookie.trim();
        if ratings::sapisid_from_cookie(cookie).is_none() {
            return Err(anyhow!(
                "YouTube cookie is missing SAPISID/__Secure-3PAPISID/__Secure-1PAPISID"
            ));
        }
        self.rp
            .user_auth_set_cookie(cookie.to_string())
            .await
            .map_err(|e| anyhow!("{e}"))?;
        self.prime_auth_cookie(cookie);
        Ok(())
    }

    /// Store the cookie for rating/profile requests without re-running rustypipe's
    /// session validation (used after rebuilding the catalog from saved settings;
    /// rustypipe reloads its own cached cookie from the shared storage dir).
    pub fn prime_auth_cookie(&self, cookie: &str) {
        let trimmed = cookie.trim();
        if let Ok(mut guard) = self.auth_cookie.lock() {
            *guard = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        if let Ok(mut guard) = self.session_scope.lock() {
            *guard = None;
        }
    }

    fn current_auth_cookie(&self) -> Option<String> {
        if let Ok(guard) = self.auth_cookie.lock() {
            if let Some(cookie) = guard.as_ref().map(|c| c.trim()).filter(|c| !c.is_empty()) {
                return Some(cookie.to_string());
            }
        }
        // Fallback when the catalog was rebuilt in-process: rustypipe persists
        // `auth_cookie` in its cache file in the same storage directory.
        let raw = std::fs::read_to_string(self.storage_dir.join("rustypipe_cache.json")).ok()?;
        let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
        value
            .pointer("/auth_cookie/cookie")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_string)
    }

    /// TV and legacy stream resolvers do not return tracking metadata.
    pub async fn music_tracking(&self, video_id: &str, cookie: &str) -> Result<crate::watch_tracking::PlaybackTracking> {
        let scope = self.ensure_session_scope(cookie).await?;
        if !scope.logged_in {
            return Err(anyhow!("Music session expired"));
        }
        let body = serde_json::json!({
            "context": ratings::build_context(&self.hl, &self.gl, &scope),
            "videoId": video_id,
            "contentCheckOk": true,
            "racyCheckOk": true
        });
        let root: serde_json::Value = self.music_web_request(yt_media::MUSIC_PLAYER_URL, cookie, &scope, &body)?
            .timeout(Duration::from_secs(10)).send().await?.error_for_status()?.json().await?;
        if root.pointer("/videoDetails/videoId").and_then(|v| v.as_str()) != Some(video_id) {
            return Err(anyhow!("Music player returned no matching video"));
        }
        Ok(crate::watch_tracking::PlaybackTracking::from_player_response(&root))
    }

    /// Send one YouTube playback-telemetry (`videostatsPlaybackUrl` /
    /// `videostatsWatchtimeUrl`) GET with the signed-in browser cookie. The URL
    /// host is validated first so the cookie is never sent to a non-YouTube host.
    pub async fn send_watch_ping(&self, url: &str, cookie: &str) -> Result<u16> {
        if !crate::watch_tracking::is_trusted_stats_url(url)
            || !url.starts_with("https://music.youtube.com/api/stats/") {
            return Err(anyhow!("untrusted playback-tracking URL"));
        }
        let cookie = cookie.trim();
        if cookie.is_empty() {
            return Err(anyhow!("no browser cookie"));
        }
        let scope = self.ensure_session_scope(cookie).await?;
        if !scope.logged_in {
            return Err(anyhow!("Music session expired"));
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default().as_millis().to_string();
        let response = Self::signed_music_request(self.http.get(url), cookie, &scope)?
            .header("X-Goog-Event-Time", &now)
            .header("X-Goog-Request-Time", now)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| anyhow!("playback tracking request failed: {}", e.without_url()))?;
        Ok(response.status().as_u16())
    }

    async fn ensure_session_scope(&self, cookie: &str) -> Result<SessionScope> {
        if let Ok(guard) = self.session_scope.lock() {
            if let Some((cached_cookie, scope)) = guard.as_ref() {
                if cached_cookie == cookie {
                    return Ok(self.apply_page_id_override(scope.clone()));
                }
            }
        }
        let auth = ratings::sapisid_hash_header(
            cookie,
            ratings::MUSIC_ORIGIN,
            ratings::now_unix_secs(),
        )
        .ok_or_else(|| anyhow!("YouTube cookie has no SAPISID family value"))?;
        let response = self
            .http
            .get(format!("{}/", ratings::MUSIC_ORIGIN))
            .header("Cookie", cookie)
            .header("Authorization", auth)
            .header("User-Agent", ratings::WEB_USER_AGENT)
            .header("Accept-Language", "en-US,en;q=0.8")
            .header("X-Origin", ratings::MUSIC_ORIGIN)
            .send()
            .await
            .map_err(|e| anyhow!("YouTube Music session check failed: {e}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(anyhow!("YouTube Music session check returned HTTP {status}"));
        }
        let html = response
            .text()
            .await
            .map_err(|e| anyhow!("YouTube Music session page read failed: {e}"))?;
        let scope = ratings::parse_session_scope(&html);
        if let Ok(mut guard) = self.session_scope.lock() {
            *guard = Some((cookie.to_string(), scope.clone()));
        }
        Ok(self.apply_page_id_override(scope))
    }

    fn music_web_request(
        &self,
        url: &str,
        cookie: &str,
        scope: &SessionScope,
        body: &serde_json::Value,
    ) -> Result<reqwest::RequestBuilder> {
        Ok(Self::signed_music_request(self.http.post(url), cookie, scope)?.json(body))
    }

    fn signed_music_request(
        request: reqwest::RequestBuilder,
        cookie: &str,
        scope: &SessionScope,
    ) -> Result<reqwest::RequestBuilder> {
        let auth = ratings::sapisid_hash_header(
            cookie,
            ratings::MUSIC_ORIGIN,
            ratings::now_unix_secs(),
        )
        .ok_or_else(|| anyhow!("YouTube cookie has no SAPISID family value"))?;
        let mut req = request
            .header("Cookie", cookie)
            .header("Authorization", auth)
            .header("X-Origin", ratings::MUSIC_ORIGIN)
            .header("Origin", ratings::MUSIC_ORIGIN)
            .header("Referer", format!("{}/", ratings::MUSIC_ORIGIN))
            .header("User-Agent", ratings::WEB_USER_AGENT)
            .header("Accept-Language", "en-US,en;q=0.8")
            .header("X-YouTube-Client-Name", ratings::WEB_REMIX_CLIENT_ID)
            .header("X-YouTube-Client-Version", scope.client_version())
            .header("X-Goog-Api-Format-Version", "1")
            .header("X-Goog-AuthUser", scope.auth_user());
        if let Some(page_id) = scope.page_id.as_deref().filter(|s| !s.trim().is_empty()) {
            req = req.header("X-Goog-PageId", page_id);
        }
        if let Some(visitor) = scope
            .visitor_data
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            req = req.header("X-Goog-Visitor-Id", visitor);
        }
        Ok(req)
    }

    async fn ensure_write_scope(&self, sign_in_message: &str) -> Result<(String, SessionScope)> {
        let cookie = self
            .current_auth_cookie()
            .ok_or_else(|| anyhow!("{sign_in_message}"))?;
        let scope = self.ensure_session_scope(&cookie).await?;
        if !scope.logged_in {
            return Err(anyhow!(
                "YouTube Music session is not signed in (cookie may have expired)"
            ));
        }
        Ok((cookie, scope))
    }

    async fn send_music_web_write(
        &self,
        url: &str,
        cookie: &str,
        scope: &SessionScope,
        body: &serde_json::Value,
        label: &str,
    ) -> Result<()> {
        let response = self
            .music_web_request(url, cookie, scope, body)?
            .send()
            .await
            .map_err(|e| anyhow!("YouTube Music {label} request failed: {e}"))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        let parsed: Option<serde_json::Value> = serde_json::from_str(&text).ok();
        if let Some(value) = &parsed {
            if let Some(message) = ratings::parse_error_message(value) {
                return Err(anyhow!("YouTube Music refused the {label}: {message}"));
            }
        }
        if !status.is_success() {
            let preview: String = text.chars().take(180).collect();
            return Err(anyhow!(
                "YouTube Music {label} request returned HTTP {status}: {preview}"
            ));
        }
        if parsed.is_none() {
            return Err(anyhow!("YouTube Music {label} response was not JSON"));
        }
        Ok(())
    }

    /// Like, dislike or remove the rating of a video on the signed-in YouTube
    /// Music account. The active session cookie is used for auth; TV OAuth tokens
    /// are not valid for WEB_REMIX writes.
    pub async fn set_rating(&self, video_id: &str, rating: LikeStatus) -> Result<()> {
        let video_id = video_id.trim();
        if video_id.is_empty() {
            return Err(anyhow!("Cannot rate an empty video id"));
        }
        let (cookie, scope) = self
            .ensure_write_scope("Sign in to YouTube Music to rate tracks")
            .await?;
        let body = ratings::build_rating_body(&self.hl, &self.gl, &scope, video_id, rating);
        self.send_music_web_write(
            &ratings::rating_url(rating),
            &cookie,
            &scope,
            &body,
            "rating",
        )
        .await
    }

    /// Save or remove an album (`audioPlaylistId`) or playlist in the signed-in
    /// YouTube Music library via `like/like` / `like/removelike` with
    /// `target.playlistId`. Radio/mix playlists (`RD*`) are skipped like the old
    /// Kotlin client because YouTube Music does not allow saving them.
    pub async fn set_playlist_rating(&self, playlist_id: &str, rating: LikeStatus) -> Result<()> {
        let playlist_id = ratings::normalize_playlist_id(playlist_id);
        if playlist_id.is_empty() {
            return Err(anyhow!("Cannot rate an empty playlist id"));
        }
        if ratings::is_radio_playlist_id(&playlist_id) {
            return Ok(());
        }
        let (cookie, scope) = self
            .ensure_write_scope("Sign in to YouTube Music to save albums and playlists")
            .await?;
        let endpoint_rating = if rating == LikeStatus::Like {
            LikeStatus::Like
        } else {
            LikeStatus::None
        };
        let body =
            ratings::build_playlist_rating_body(&self.hl, &self.gl, &scope, &playlist_id, endpoint_rating);
        self.send_music_web_write(
            &ratings::playlist_rating_url(endpoint_rating),
            &cookie,
            &scope,
            &body,
            "playlist rating",
        )
        .await
    }

    /// Save/remove a track in the library. In YouTube Music saving a track is
    /// the same `like/like` / `like/removelike` video rating used by `set_rating`.
    pub async fn set_track_saved(&self, video_id: &str, saved: bool) -> Result<()> {
        self.set_rating(
            video_id,
            if saved {
                LikeStatus::Like
            } else {
                LikeStatus::None
            },
        )
        .await
    }

    /// Subscribe or unsubscribe an artist channel via `subscription/subscribe`
    /// and `subscription/unsubscribe` (`channelIds: [channelId]`, WEB_REMIX context).
    pub async fn set_artist_subscription(&self, channel_id: &str, subscribed: bool) -> Result<()> {
        let channel_id = channel_id.trim();
        if channel_id.is_empty() {
            return Err(anyhow!("Cannot update subscription for an empty channel id"));
        }
        let (cookie, scope) = self
            .ensure_write_scope("Sign in to YouTube Music to follow artists")
            .await?;
        let body =
            ratings::build_subscribe_body(&self.hl, &self.gl, &scope, channel_id, subscribed);
        self.send_music_web_write(
            &ratings::subscription_url(subscribed),
            &cookie,
            &scope,
            &body,
            "artist subscription",
        )
        .await
    }

    async fn send_music_web_json(
        &self,
        url: &str,
        cookie: &str,
        scope: &SessionScope,
        body: &serde_json::Value,
        label: &str,
    ) -> Result<serde_json::Value> {
        let response = self
            .music_web_request(url, cookie, scope, body)?
            .send()
            .await
            .map_err(|e| anyhow!("YouTube Music {label} request failed: {e}"))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        let parsed: Option<serde_json::Value> = serde_json::from_str(&text).ok();
        if let Some(value) = &parsed {
            if let Some(message) = ratings::parse_error_message(value) {
                return Err(anyhow!(
                    "YouTube Music refused the {label} (HTTP {status}): {message}"
                ));
            }
        }
        if !status.is_success() {
            let preview: String = text.chars().take(180).collect();
            return Err(anyhow!(
                "YouTube Music {label} request returned HTTP {status}: {preview}"
            ));
        }
        parsed.ok_or_else(|| anyhow!("YouTube Music {label} response was not JSON"))
    }

    /// Create a private playlist owned by the signed-in YouTube Music account.
    /// Returns the canonical remote playlist id (`VL` prefix stripped).
    pub async fn create_remote_playlist(
        &self,
        title: &str,
        description: Option<&str>,
    ) -> Result<String> {
        let title = title.trim();
        if title.is_empty() {
            return Err(anyhow!("Cannot create a YouTube playlist without a title"));
        }
        let (cookie, scope) = self
            .ensure_write_scope("Sign in to YouTube Music to save playlists")
            .await?;
        let body = crate::ytmusic_playlists::build_create_playlist_body(
            &self.hl,
            &self.gl,
            &scope,
            title,
            description,
        );
        let value = self
            .send_music_web_json(
                &crate::ytmusic_playlists::create_playlist_url(),
                &cookie,
                &scope,
                &body,
                "playlist create",
            )
            .await?;
        crate::ytmusic_playlists::parse_created_playlist_id(&value)
            .ok_or_else(|| anyhow!("YouTube Music playlist create response had no playlistId"))
    }

    /// Apply `browse/edit_playlist` actions (rename, description, add/remove/move).
    pub async fn edit_remote_playlist(
        &self,
        playlist_id: &str,
        actions: &[crate::ytmusic_playlists::PlaylistEditAction],
    ) -> Result<()> {
        let playlist_id = ratings::normalize_playlist_id(playlist_id);
        if playlist_id.is_empty() {
            return Err(anyhow!("Cannot edit an empty playlist id"));
        }
        if actions.is_empty() {
            return Ok(());
        }
        crate::ytmusic_playlists::validate_set_video_ids(actions)
            .map_err(|e| anyhow!("YouTube Music playlist edit: {e}"))?;
        let (cookie, scope) = self
            .ensure_write_scope("Sign in to YouTube Music to edit playlists")
            .await?;
        let body = crate::ytmusic_playlists::build_edit_playlist_body(
            &self.hl,
            &self.gl,
            &scope,
            &playlist_id,
            actions,
        );
        self.send_music_web_json(
            &crate::ytmusic_playlists::edit_playlist_url(),
            &cookie,
            &scope,
            &body,
            "playlist edit",
        )
        .await?;
        Ok(())
    }

    /// Delete a playlist owned by the signed-in account (`playlist/delete`).
    /// A playlist that is already gone (HTTP 404) counts as deleted.
    pub async fn delete_remote_playlist(&self, playlist_id: &str) -> Result<()> {
        let playlist_id = ratings::normalize_playlist_id(playlist_id);
        if playlist_id.is_empty() {
            return Err(anyhow!("Cannot delete an empty playlist id"));
        }
        let (cookie, scope) = self
            .ensure_write_scope("Sign in to YouTube Music to delete playlists")
            .await?;
        let body = crate::ytmusic_playlists::build_delete_playlist_body(
            &self.hl,
            &self.gl,
            &scope,
            &playlist_id,
        );
        match self
            .send_music_web_json(
                &crate::ytmusic_playlists::delete_playlist_url(),
                &cookie,
                &scope,
                &body,
                "playlist delete",
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(e) if format!("{e:#}").contains("HTTP 404") => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Read the complete remote track order (video ids + `setVideoId`s) of a
    /// playlist owned by the signed-in account, following continuations.
    pub async fn remote_playlist_tracks(
        &self,
        playlist_id: &str,
    ) -> Result<Vec<crate::ytmusic_playlists::RemotePlaylistTrack>> {
        use crate::ytmusic_playlists as yp;
        let playlist_id = ratings::normalize_playlist_id(playlist_id);
        if playlist_id.is_empty() {
            return Err(anyhow!("Cannot read an empty playlist id"));
        }
        let (cookie, scope) = self
            .ensure_write_scope("Sign in to YouTube Music to read your playlist")
            .await?;
        let url = yp::browse_playlist_url();
        let mut tracks = Vec::new();
        let mut continuation: Option<String> = None;
        for page in 0..yp::REMOTE_PLAYLIST_MAX_PAGES {
            let body = match continuation.as_deref() {
                Some(token) => yp::build_browse_playlist_continuation_body(
                    &self.hl, &self.gl, &scope, token,
                ),
                None => yp::build_browse_playlist_body(&self.hl, &self.gl, &scope, &playlist_id),
            };
            let value = self
                .send_music_web_json(&url, &cookie, &scope, &body, "playlist browse")
                .await?;
            let (page_tracks, next) = yp::parse_remote_playlist_tracks_page(&value);
            tracks.extend(page_tracks);
            if page + 1 >= yp::REMOTE_PLAYLIST_MAX_PAGES {
                if next.is_some() {
                    return Err(anyhow!(
                        "YouTube Music playlist {playlist_id} exceeded {} pages",
                        yp::REMOTE_PLAYLIST_MAX_PAGES
                    ));
                }
                break;
            }
            match next {
                Some(token) if !token.is_empty() => continuation = Some(token),
                _ => break,
            }
        }
        Ok(tracks)
    }

    /// Synchronize an existing remote playlist to the desired local state:
    /// optional rename/description, add/remove phase, then move phase.
    /// Idempotent: a remote playlist already matching the desired tracks,
    /// title and description produces no write request.
    pub async fn sync_remote_playlist(
        &self,
        playlist_id: &str,
        title: Option<&str>,
        description: Option<&str>,
        desired_video_ids: &[String],
    ) -> Result<crate::ytmusic_playlists::RemotePlaylistSyncReport> {
        use crate::ytmusic_playlists as yp;
        let playlist_id = ratings::normalize_playlist_id(playlist_id);
        if playlist_id.is_empty() {
            return Err(anyhow!("Cannot sync an empty playlist id"));
        }
        let desired = yp::normalize_desired_video_ids(desired_video_ids);
        let mut report = yp::RemotePlaylistSyncReport::default();
        let remote = self.remote_playlist_tracks(&playlist_id).await?;
        let mut actions: Vec<yp::PlaylistEditAction> = Vec::new();
        if let Some(title) = title.map(str::trim).filter(|t| !t.is_empty()) {
            actions.push(yp::PlaylistEditAction::SetTitle(title.to_string()));
            report.title_updated = true;
        }
        if let Some(description) = description {
            actions.push(yp::PlaylistEditAction::SetDescription(
                description.to_string(),
            ));
            report.description_updated = true;
        }
        let membership = yp::plan_add_remove(&remote, &desired);
        yp::validate_set_video_ids(&membership)
            .map_err(|e| anyhow!("YouTube Music playlist sync: {e}"))?;
        for action in &membership {
            match action {
                yp::PlaylistEditAction::AddVideo { .. } => report.added += 1,
                yp::PlaylistEditAction::RemoveVideo { .. } => report.removed += 1,
                _ => {}
            }
        }
        let membership_changed = !membership.is_empty();
        actions.extend(membership);
        if !actions.is_empty() {
            self.edit_remote_playlist(&playlist_id, &actions).await?;
        }
        let remote_after = if membership_changed {
            self.remote_playlist_tracks(&playlist_id).await?
        } else {
            remote
        };
        let moves = yp::plan_moves(&remote_after, &desired)
            .map_err(|e| anyhow!("YouTube Music playlist sync: {e}"))?;
        yp::validate_set_video_ids(&moves)
            .map_err(|e| anyhow!("YouTube Music playlist sync: {e}"))?;
        report.moved = moves.len();
        if !moves.is_empty() {
            self.edit_remote_playlist(&playlist_id, &moves).await?;
        }
        Ok(report)
    }

    /// Read the signed-in account's current rating for a video through `/next`.
    pub async fn rating_status(&self, video_id: &str) -> Result<LikeStatus> {
        let video_id = video_id.trim();
        if video_id.is_empty() {
            return Err(anyhow!("Cannot read rating for an empty video id"));
        }
        let cookie = self
            .current_auth_cookie()
            .ok_or_else(|| anyhow!("Sign in to YouTube Music to read ratings"))?;
        let scope = self.ensure_session_scope(&cookie).await?;
        if !scope.logged_in {
            return Err(anyhow!(
                "YouTube Music session is not signed in (cookie may have expired)"
            ));
        }
        let body = ratings::build_next_body(&self.hl, &self.gl, &scope, video_id);
        let response = self
            .music_web_request(&ratings::next_url(), &cookie, &scope, &body)?
            .send()
            .await
            .map_err(|e| anyhow!("YouTube Music rating status request failed: {e}"))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        let value: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
            anyhow!("YouTube Music rating status response was not JSON (HTTP {status}): {e}")
        })?;
        if let Some(message) = ratings::parse_error_message(&value) {
            return Err(anyhow!("YouTube Music rating status error: {message}"));
        }
        if !status.is_success() {
            return Err(anyhow!(
                "YouTube Music rating status request returned HTTP {status}"
            ));
        }
        ratings::parse_like_status(&value)
            .ok_or_else(|| anyhow!("YouTube Music rating status missing in response"))
    }

    /// Fetch song info (owner card, subscribers, upload date, view count,
    /// description and optional Return YouTube Dislike counts) for the Now
    /// Playing Description tab.
    ///
    /// Primary source: regular YouTube WEB `next` (the same endpoint the old
    /// Kotlin `getSongInfo` used). Fallback: anonymous VISIONOS `player`
    /// metadata via the existing media-resolve path when `next` fails or is
    /// incomplete. RYD counts are best-effort; their failure never fails the
    /// whole lookup and unknown values stay `None`.
    pub async fn song_info(&self, video_id: &str) -> Result<song_info::SongInfo> {
        let video_id = video_id.trim();
        if video_id.is_empty() {
            return Err(anyhow!("Cannot fetch song info for an empty video id"));
        }
        let mut info = song_info::SongInfo::new(video_id);
        let mut errors: Vec<String> = Vec::new();

        let (next_result, ytm_album_result, ryd_result) = tokio::join!(
            self.fetch_web_next_song_info(video_id),
            self.track_byline(video_id),
            self.fetch_ryd_counts(video_id)
        );
        match next_result {
            Ok(next) => info.merge_missing(next),
            Err(e) => errors.push(format!("next: {e}")),
        }
        match ytm_album_result {
            Ok(byline) => info.merge_missing(byline),
            Err(e) => errors.push(format!("ytm album: {e}")),
        }
        match ryd_result {
            Ok(Some(counts)) => info.apply_ryd(counts),
            Ok(None) => {}
            Err(e) => errors.push(format!("ryd: {e}")),
        }

        let needs_player = info.author.is_none()
            || info.description.is_none()
            || info.view_count.is_none()
            || info.title.is_none();
        if needs_player {
            match yt_media::visionos_response(&self.http, video_id, &self.hl, &self.gl).await {
                Ok(root) => {
                    let player_info = song_info::parse_player_song_info(&root);
                    if player_info.is_empty() {
                        errors.push("player: no videoDetails in response".into());
                    } else {
                        info.merge_missing(player_info);
                    }
                }
                Err(e) => errors.push(format!("player: {e}")),
            }
        }

        // Music videos / legacy rows have no album on the watch-next byline. Match the
        // track against YouTube Music's song catalog (same normalized title + artist) to
        // attach the studio album and its `MPREb_...` id.
        if info.album.is_none() && info.album_id.is_none() {
            let title = info.title.clone();
            let author = info.author.clone();
            if let (Some(title), Some(author)) = (title, author) {
                match self.resolve_track_album(&title, &author).await {
                    Ok((album, album_id)) => {
                        if album.is_some() {
                            info.album = album;
                        }
                        if album_id.is_some() {
                            info.album_id = album_id;
                        }
                    }
                    Err(e) => errors.push(format!("album match: {e}")),
                }
            }
        }

        if info.is_empty() {
            return Err(anyhow!(
                "Song info unavailable for {video_id}: {}",
                if errors.is_empty() {
                    "no metadata returned".to_string()
                } else {
                    errors.join("; ")
                }
            ));
        }
        Ok(info)
    }

    async fn fetch_web_next_song_info(&self, video_id: &str) -> Result<song_info::SongInfo> {
        let body = song_info::build_web_next_body(&self.hl, &self.gl, video_id);
        let mut req = self
            .http
            .post(song_info::web_next_url())
            .header("User-Agent", ratings::WEB_USER_AGENT)
            .header("Origin", song_info::YOUTUBE_ORIGIN)
            .header(
                "Referer",
                format!("{}/watch?v={video_id}", song_info::YOUTUBE_ORIGIN),
            )
            .header("Accept-Language", "en-US,en;q=0.8")
            .header("X-YouTube-Client-Name", song_info::WEB_CLIENT_ID)
            .header("X-YouTube-Client-Version", song_info::WEB_CLIENT_VERSION)
            .header("X-Goog-Api-Format-Version", "1")
            .timeout(Duration::from_secs(15));
        if let Some(cookie) = self.current_auth_cookie() {
            if let Some(auth) = ratings::sapisid_hash_header(
                &cookie,
                song_info::YOUTUBE_ORIGIN,
                ratings::now_unix_secs(),
            ) {
                req = req
                    .header("Cookie", cookie)
                    .header("Authorization", auth)
                    .header("X-Goog-AuthUser", "0");
            }
        }
        let response = req
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow!("WEB next request failed: {e}"))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| anyhow!("WEB next response read failed: {e}"))?;
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| anyhow!("WEB next response was not JSON (HTTP {status}): {e}"))?;
        if let Some(message) = ratings::parse_error_message(&value) {
            return Err(anyhow!("WEB next error: {message}"));
        }
        if !status.is_success() {
            return Err(anyhow!("WEB next returned HTTP {status}"));
        }
        let parsed = song_info::parse_web_next(&value);
        if parsed.is_empty() {
            return Err(anyhow!("WEB next response contained no song metadata"));
        }
        Ok(parsed)
    }

    /// Resolve a track's album by matching its title + primary artist against YouTube
    /// Music song search results (used for music videos whose watch-next byline has no
    /// album link). Requires normalized exact title and artist match so covers/remixes
    /// with different titles are not associated with the wrong album.
    pub async fn resolve_track_album(
        &self,
        title: &str,
        artist: &str,
    ) -> Result<(Option<String>, Option<String>)> {
        let artist = artist
            .split([',', '&'])
            .next()
            .unwrap_or(artist)
            .trim();
        let target_title = normalize_track_match(title, Some(artist));
        if target_title.is_empty() {
            return Ok((None, None));
        }
        let search_title = clean_track_title(title, Some(artist));
        let query = format!("{} {}", search_title.trim(), artist.trim());
        let query = query.trim();
        if query.is_empty() {
            return Ok((None, None));
        }
        let res = self
            .rp
            .query()
            .music_search_tracks(query)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let candidates: Vec<TrackAlbumCandidate> = res
            .items
            .items
            .iter()
            .map(|item| TrackAlbumCandidate {
                title: item.name.clone(),
                artists: item
                    .artists
                    .iter()
                    .map(|a| a.name.clone())
                    .collect::<Vec<_>>()
                    .join(", "),
                album: item.album.as_ref().map(|a| (a.name.clone(), a.id.clone())),
            })
            .collect();
        Ok(pick_track_album(&target_title, artist, &candidates))
    }

    /// Track sheets avoid fetching counters, descriptions or streaming data.
    /// A video without music credits can still name its uploader in the web byline.
    pub async fn menu_byline(&self, video_id: &str, artist_missing: bool) -> song_info::SongInfo {
        let mut info = self.track_byline(video_id).await.unwrap_or_else(|_| song_info::SongInfo::new(video_id));
        if artist_missing && info.artists.is_empty() {
            if let Ok(web) = self.fetch_web_next_song_info(video_id).await {
                info.author = web.author;
                info.author_id = web.author_id;
            }
        }
        info
    }

    /// Read the album name/id of `video_id` from the YouTube Music WEB_REMIX `next`
    /// watch-next byline. This fills the album for tracks that entered the app from
    /// video search / radio / old persisted rows where the list parser had no album.
    async fn track_byline(&self, video_id: &str) -> Result<song_info::SongInfo> {
        let body = song_info::build_ytm_next_body(&self.hl, &self.gl, video_id);
        let mut req = self
            .http
            .post(format!("{}/next?prettyPrint=false", ratings::MUSIC_API_BASE))
            .header("User-Agent", ratings::WEB_USER_AGENT)
            .header("Origin", ratings::MUSIC_ORIGIN)
            .header("Referer", format!("https://music.youtube.com/watch?v={video_id}"))
            .header("Accept-Language", "en-US,en;q=0.8")
            .header("X-YouTube-Client-Name", ratings::WEB_REMIX_CLIENT_ID)
            .header("X-YouTube-Client-Version", ratings::WEB_REMIX_CLIENT_VERSION)
            .header("X-Goog-Api-Format-Version", "1")
            .timeout(Duration::from_secs(15));
        if let Some(cookie) = self.current_auth_cookie() {
            req = req.header("Cookie", cookie);
        }
        let response = req
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow!("YouTube Music next request failed: {e}"))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| anyhow!("YouTube Music next response read failed: {e}"))?;
        if !status.is_success() {
            return Err(anyhow!("YouTube Music next returned HTTP {status}"));
        }
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| anyhow!("YouTube Music next response was not JSON: {e}"))?;
        Ok(song_info::parse_ytm_byline(&value, video_id))
    }

    async fn fetch_ryd_counts(&self, video_id: &str) -> Result<Option<song_info::RydCounts>> {
        let response = self
            .http
            .get(song_info::ryd_url(video_id))
            .header("User-Agent", ratings::WEB_USER_AGENT)
            .header("Accept", "application/json")
            .timeout(Duration::from_secs(8))
            .send()
            .await
            .map_err(|e| anyhow!("RYD request failed: {e}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(anyhow!("RYD returned HTTP {status}"));
        }
        let text = response
            .text()
            .await
            .map_err(|e| anyhow!("RYD response read failed: {e}"))?;
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| anyhow!("RYD response was not JSON: {e}"))?;
        let counts = song_info::parse_ryd_counts(&value);
        if counts.is_empty() {
            Ok(None)
        } else {
            Ok(Some(counts))
        }
    }

    /// Full liked-songs list, following rustypipe continuation pages up to the
    /// safety cap. Returns `complete=false` if pagination stopped early.
    pub async fn liked_remote_full(&self) -> Result<RemoteCollection<Track>> {
        let mut playlist = self
            .rp
            .query()
            .authenticated()
            .music_liked_tracks()
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let mut pages = 0usize;
        while playlist.tracks.ctoken.is_some()
            && playlist.tracks.items.len() < LIBRARY_SYNC_ITEM_LIMIT
            && pages < LIBRARY_SYNC_MAX_PAGES
        {
            let before = playlist.tracks.items.len();
            playlist
                .tracks
                .extend(&self.rp.query().authenticated())
                .await
                .map_err(|e| anyhow!("{e}"))?;
            pages += 1;
            if playlist.tracks.items.len() == before {
                break;
            }
        }
        let has_more = playlist.tracks.ctoken.is_some();
        let items: Vec<Track> = playlist.tracks.items.iter().map(track_from_item).collect();
        Ok(finalize_remote_collection(
            items,
            has_more,
            LIBRARY_SYNC_ITEM_LIMIT,
            |track| track.id.clone(),
        ))
    }

    pub async fn liked_remote(&self) -> Result<Vec<Track>> {
        Ok(self.liked_remote_full().await?.items)
    }

    pub async fn saved_tracks_full(&self) -> Result<RemoteCollection<Track>> {
        let mut p = self
            .rp
            .query()
            .authenticated()
            .music_saved_tracks()
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let mut pages = 0usize;
        while p.ctoken.is_some()
            && p.items.len() < LIBRARY_SYNC_ITEM_LIMIT
            && pages < LIBRARY_SYNC_MAX_PAGES
        {
            let before = p.items.len();
            p.extend(&self.rp.query().authenticated())
                .await
                .map_err(|e| anyhow!("{e}"))?;
            pages += 1;
            if p.items.len() == before {
                break;
            }
        }
        let has_more = p.ctoken.is_some();
        let items: Vec<Track> = p.items.iter().map(track_from_item).collect();
        Ok(finalize_remote_collection(
            items,
            has_more,
            LIBRARY_SYNC_ITEM_LIMIT,
            |track| track.id.clone(),
        ))
    }

    pub async fn saved_tracks(&self) -> Result<Vec<Track>> {
        Ok(self.saved_tracks_full().await?.items)
    }

    pub async fn saved_albums_full(&self) -> Result<RemoteCollection<Card>> {
        let mut cards: Vec<Card> = Vec::new();
        let mut continuation: Option<String> = None;
        let mut pages = 0usize;
        let mut incomplete = false;
        loop {
            let value = self
                .fetch_web_browse(
                    if pages == 0 {
                        Some(crate::ytmusic_account::LIBRARY_ALBUMS_BROWSE_ID)
                    } else {
                        None
                    },
                    if pages == 0 {
                        Some(crate::ytmusic_account::LIBRARY_ALBUMS_PARAMS)
                    } else {
                        None
                    },
                    continuation.as_deref(),
                    true,
                )
                .await?;
            if crate::ytmusic_account::is_sign_in_required(&value) {
                return Err(anyhow!(
                    "YouTube Music session is not signed in (cookie may have expired)"
                ));
            }
            let parsed = crate::ytmusic_account::parse_library_albums(&value);
            let before = cards.len();
            cards.extend(parsed.cards);
            pages += 1;
            let next = parsed
                .continuation
                .map(|token| token.trim().to_string())
                .filter(|token| !token.is_empty());
            let Some(next) = next else { break };
            if cards.len() >= LIBRARY_SYNC_ITEM_LIMIT || pages >= LIBRARY_SYNC_MAX_PAGES {
                incomplete = true;
                break;
            }
            if cards.len() == before || continuation.as_deref() == Some(next.as_str()) {
                // A continuation that yields no new albums (or repeats its token)
                // must stop, but the snapshot stays incomplete so stale rows are kept.
                incomplete = true;
                break;
            }
            continuation = Some(next);
        }
        Ok(finalize_remote_collection(
            cards,
            incomplete,
            LIBRARY_SYNC_ITEM_LIMIT,
            |card| card.id.clone(),
        ))
    }

    pub async fn saved_albums(&self) -> Result<Vec<Card>> {
        Ok(self.saved_albums_full().await?.items)
    }

    pub async fn saved_artists_full(&self) -> Result<RemoteCollection<Card>> {
        let mut p = self
            .rp
            .query()
            .authenticated()
            .music_saved_artists()
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let mut pages = 0usize;
        while p.ctoken.is_some()
            && p.items.len() < LIBRARY_SYNC_ITEM_LIMIT
            && pages < LIBRARY_SYNC_MAX_PAGES
        {
            let before = p.items.len();
            p.extend(&self.rp.query().authenticated())
                .await
                .map_err(|e| anyhow!("{e}"))?;
            pages += 1;
            if p.items.len() == before {
                break;
            }
        }
        let has_more = p.ctoken.is_some();
        let items: Vec<Card> = p.items.iter().map(artist_card).collect();
        Ok(finalize_remote_collection(
            items,
            has_more,
            LIBRARY_SYNC_ITEM_LIMIT,
            |card| card.id.clone(),
        ))
    }

    pub async fn saved_artists(&self) -> Result<Vec<Card>> {
        Ok(self.saved_artists_full().await?.items)
    }

    pub async fn saved_playlists_full(&self) -> Result<RemoteCollection<Card>> {
        let mut p = self
            .rp
            .query()
            .authenticated()
            .music_saved_playlists()
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let mut pages = 0usize;
        while p.ctoken.is_some()
            && p.items.len() < LIBRARY_SYNC_ITEM_LIMIT
            && pages < LIBRARY_SYNC_MAX_PAGES
        {
            let before = p.items.len();
            p.extend(&self.rp.query().authenticated())
                .await
                .map_err(|e| anyhow!("{e}"))?;
            pages += 1;
            if p.items.len() == before {
                break;
            }
        }
        let has_more = p.ctoken.is_some();
        let items: Vec<Card> = p.items.iter().map(playlist_card).collect();
        Ok(finalize_remote_collection(
            items,
            has_more,
            LIBRARY_SYNC_ITEM_LIMIT,
            |card| card.id.clone(),
        ))
    }

    pub async fn saved_playlists(&self) -> Result<Vec<Card>> {
        Ok(self.saved_playlists_full().await?.items)
    }

    pub async fn history_tracks_full(&self) -> Result<RemoteCollection<Track>> {
        let mut p = self
            .rp
            .query()
            .authenticated()
            .music_history()
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let mut pages = 0usize;
        while p.ctoken.is_some()
            && p.items.len() < LIBRARY_SYNC_ITEM_LIMIT
            && pages < LIBRARY_SYNC_MAX_PAGES
        {
            let before = p.items.len();
            p.extend(&self.rp.query().authenticated())
                .await
                .map_err(|e| anyhow!("{e}"))?;
            pages += 1;
            if p.items.len() == before {
                break;
            }
        }
        let has_more = p.ctoken.is_some();
        let items: Vec<Track> = p
            .items
            .iter()
            .map(|history| track_from_item(&history.item))
            .collect();
        Ok(finalize_remote_collection(
            items,
            has_more,
            LIBRARY_SYNC_ITEM_LIMIT,
            |track| track.id.clone(),
        ))
    }

    pub async fn history_tracks(&self) -> Result<Vec<Track>> {
        Ok(self.history_tracks_full().await?.items)
    }

    /// Resolve a shared YouTube/YouTube Music video id into a playable track (old
    /// `loadSharedMediaItem`), using one player metadata request.
    pub async fn shared_track(&self, video_id: &str) -> Result<Track> {
        let player = self
            .rp
            .query()
            .player(video_id)
            .await
            .map_err(|e| anyhow!("Не удалось получить данные трека: {e}"))?;
        let d = &player.details;
        let title = d
            .name
            .clone()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| video_id.to_string());
        let artists = d.channel_name.clone().unwrap_or_default();
        let duration_secs = if d.duration > 0 { Some(d.duration) } else { None };
        Ok(Track {
            id: if d.id.trim().is_empty() { video_id.to_string() } else { d.id.clone() },
            title,
            artists,
            album: None,
            album_id: None,
            duration_secs,
            thumbnail: pick_thumbnail(&d.thumbnail),
        })
    }

    /// Resolve the playable audio URL for `video_id` at `quality` ("low"/"medium"/"high").
    pub async fn resolve_stream(&self, video_id: &str, quality: &str) -> Result<String> {
        Ok(self
            .resolve_media(video_id, quality, "720p", false)
            .await?
            .audio_url)
    }

    /// Resolve audio (and optionally video) for `video_id` using the client cascade:
    /// VISIONOS direct adaptive -> WEB_REMIX + EJS cipher -> TVHTML5 OAuth -> legacy.
    pub async fn resolve_media(
        &self,
        video_id: &str,
        audio_quality: &str,
        video_quality: &str,
        include_video: bool,
    ) -> Result<ResolvedMedia> {
        let mut errors: Vec<String> = Vec::new();

        match yt_media::resolve_visionos_media(
            &self.http,
            video_id,
            &self.hl,
            &self.gl,
            audio_quality,
            video_quality,
            include_video,
        )
        .await
        {
            Ok(mut media) => {
                // VISIONOS returns unsigned direct adaptive URLs; probe both streams like the
                // old Kotlin client (`isProgressiveUsable`) so a dead/truncated video URL falls
                // through to WEB_REMIX/TV muxed (itag 18) instead of showing a black video frame.
                // Probe audio and video URLs concurrently: both are independent network
                // round trips, and serializing them doubled video-track startup latency.
                let wants_video_probe = include_video && media.is_video_track;
                let video_to_probe = if wants_video_probe {
                    media.video_url.clone()
                } else {
                    None
                };
                let video_len = media.video_content_length;
                let (audio_probe, video_probe) = match video_to_probe.as_deref() {
                    Some(video_url) => {
                        let (audio, video) = tokio::join!(
                            yt_media::probe_media_url(&self.http, &media.audio_url),
                            yt_media::probe_media_url_full(&self.http, video_url, video_len)
                        );
                        (audio, Some(video))
                    }
                    None => (
                        yt_media::probe_media_url(&self.http, &media.audio_url).await,
                        None,
                    ),
                };
                let audio_ok = match audio_probe {
                    Ok(()) => true,
                    Err(e) => {
                        errors.push(format!("VISIONOS URL rejected: {e}"));
                        false
                    }
                };
                if audio_ok {
                    let mut video_ok = true;
                    if wants_video_probe {
                        match (video_to_probe, video_probe) {
                            (Some(_), Some(Ok(()))) => {}
                            (Some(_), Some(Err(e))) => {
                                errors.push(format!("VISIONOS video URL rejected: {e}"));
                                media.video_url = None;
                                video_ok = false;
                            }
                            _ => video_ok = false,
                        }
                    }
                    if video_ok {
                        return Ok(media);
                    }
                    // Audio works but video is missing: keep the cascade going so WEB_REMIX or
                    // TVHTML5 can supply a muxed video stream for this video track.
                }
            }
            Err(e) => errors.push(format!("VISIONOS: {e}")),
        }

        let cookie = self.current_auth_cookie().unwrap_or_default();
        match self.web_player(video_id).await {
            Ok(player) => match yt_media::resolve_web_remix_media(
                &self.http,
                &self.storage_dir,
                &player,
                video_id,
                &self.hl,
                &self.gl,
                &cookie,
                audio_quality,
                video_quality,
                include_video,
            )
            .await
            {
                Ok(mut media) => {
                    // WEB_REMIX adaptive video URLs are often 403 on non-cookie sessions;
                    // when video playback is requested, fall back to the muxed TV HTML5
                    // 360p stream (itag 18, OAuth) for video tracks.
                    if include_video && media.is_video_track && media.video_url.is_none() {
                        if let Ok((url, len)) = self.resolve_stream_tv_info(video_id).await {
                            if yt_media::probe_media_url_full(&self.http, &url, len)
                                .await
                                .is_ok()
                            {
                                media.video_url = Some(
                                    self.route_stream_url(&url, len, "video/mp4").await?,
                                );
                                media.video_content_length = len;
                                media.video_muxed = true;
                                media.video_itag = Some(18);
                                media.video_height = Some(360);
                                media.video_mime = Some("video/mp4".into());
                            }
                        }
                    }
                    // WEB_REMIX googlevideo URLs only serve bounded Range chunks without a
                    // browser session; route them through the local chunking proxy so mpv
                    // gets a normal seekable HTTP stream, unless the user enabled direct stream.
                    let routed_audio = self
                        .route_stream_url(
                            &media.audio_url,
                            media.audio_content_length,
                            &media.audio_mime,
                        )
                        .await?;
                    media.audio_url = routed_audio;
                    // A muxed progressive fallback (itag 18) also carries the 360p video
                    // track; reuse it as the video stream for video-mode playback.
                    if include_video
                        && media.is_video_track
                        && media.video_url.is_none()
                        && media.audio_mime.to_ascii_lowercase().starts_with("video/")
                    {
                        media.video_url = Some(media.audio_url.clone());
                        media.video_muxed = true;
                        media.video_itag = Some(media.audio_itag);
                        media.video_height = Some(360);
                        media.video_mime = Some(media.audio_mime.clone());
                    }
                    if !media.video_muxed {
                        if let Some(video) = media.video_url.clone() {
                            let mime = media
                                .video_mime
                                .clone()
                                .unwrap_or_else(|| "video/mp4".into());
                            media.video_url = Some(
                                self.route_stream_url(&video, media.video_content_length, &mime)
                                    .await?,
                            );
                        }
                    }
                    return Ok(media);
                }
                Err(e) => errors.push(format!("WEB_REMIX: {e}")),
            },
            Err(e) => errors.push(format!("WEB_REMIX player JS: {e}")),
        }

        match self.resolve_stream_tv_info(video_id).await {
            Ok((url, content_length)) => match yt_media::probe_media_url_full(&self.http, &url, content_length).await {
                Ok(()) => {
                    let proxy_url = match self.route_stream_url(&url, content_length, "video/mp4").await {
                        Ok(proxy_url) => proxy_url,
                        Err(_) => url,
                    };
                    return Ok(ResolvedMedia {
                        video_id: video_id.to_string(),
                        audio_url: proxy_url.clone(),
                        audio_mime: "video/mp4".into(),
                        audio_content_length: content_length,
                        audio_itag: 18,
                        audio_bitrate: 0,
                        video_url: if include_video {
                            Some(proxy_url)
                        } else {
                            None
                        },
                        video_mime: Some("video/mp4".into()),
                        video_content_length: content_length,
                        video_muxed: true,
                        video_itag: Some(18),
                        video_height: Some(360),
                        hls_url: None,
                        is_video_track: include_video,
                        source: "tv".into(),
                        captions: Vec::new(),
                        playback_tracking: None,
                    })
                }
                Err(e) => errors.push(format!("TV URL rejected: {e}")),
            },
            Err(e) => errors.push(format!("TV: {e}")),
        }

        match self.resolve_stream_legacy(video_id, audio_quality).await {
            Ok(mut media) => {
                if let Ok(routed) = self
                    .route_stream_url(
                        &media.audio_url,
                        media.audio_content_length,
                        &media.audio_mime,
                    )
                    .await
                {
                    media.audio_url = routed;
                }
                return Ok(media);
            }
            Err(e) => errors.push(format!("legacy: {e}")),
        }

        Err(anyhow!("Не удалось получить поток: {}", errors.join("; ")))
    }

    async fn resolve_stream_legacy(&self, video_id: &str, quality: &str) -> Result<ResolvedMedia> {
        let preferred = if quality == "high" {
            StreamFilter::new().audio_max_bitrate(320_000)
        } else if quality == "low" {
            StreamFilter::new()
                .audio_max_bitrate(128_000)
                .audio_formats(vec![AudioFormat::M4a])
        } else {
            StreamFilter::new()
                .audio_max_bitrate(192_000)
                .audio_formats(vec![AudioFormat::M4a])
        };
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 0..3u64 {
            match self.rp.query().player(video_id).await {
                Ok(player) => {
                    let m4a = StreamFilter::new()
                        .audio_max_bitrate(192_000)
                        .audio_formats(vec![AudioFormat::M4a]);
                    let any = StreamFilter::new()
                        .audio_max_bitrate(256_000)
                        .audio_formats(vec![AudioFormat::M4a, AudioFormat::Webm]);
                    let selected = player
                        .select_audio_stream(&preferred)
                        .or_else(|| player.select_audio_stream(&m4a))
                        .or_else(|| player.select_audio_stream(&any))
                        .or_else(|| player.audio_streams.iter().max_by_key(|s| s.bitrate));
                    if let Some(stream) = selected {
                        return Ok(ResolvedMedia {
                            video_id: video_id.to_string(),
                            audio_url: stream.url.clone(),
                            audio_mime: stream.mime.clone(),
                            audio_content_length: Some(stream.size),
                            audio_itag: stream.itag,
                            audio_bitrate: stream.bitrate,
                            video_url: None,
                            video_mime: None,
                            video_content_length: None,
                            video_muxed: false,
                            video_itag: None,
                            video_height: None,
                            hls_url: None,
                            is_video_track: false,
                            source: "legacy".into(),
                            captions: Vec::new(),
                            playback_tracking: None,
                        });
                    }
                    last_err = Some(anyhow!("В треке нет доступного аудиопотока"));
                }
                Err(e) => {
                    last_err = Some(anyhow!("{e}"));
                }
            }
            if attempt < 2 {
                tokio::time::sleep(Duration::from_millis(350 * (attempt + 1))).await;
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("legacy player failed")))
    }

    pub async fn album_details(&self, album_id: &str) -> Result<DetailPage> {
        let album = self.rp.query().music_album(album_id).await.map_err(|e| anyhow!("{e}"))?;
        let mut tracks: Vec<Track> = album.tracks.iter().map(track_from_item).collect();
        // Old AlbumParser always attaches the album page's own id/name to every track in
        // the list, even when the row renderer omitted the album column.
        let album_name = album.name.trim();
        let album_browse_id = album.id.trim();
        for track in &mut tracks {
            if !album_name.is_empty() {
                track.album = Some(album_name.to_string());
            }
            if !album_browse_id.is_empty() {
                track.album_id = Some(album_browse_id.to_string());
            }
        }
        let artists = album_artist_names(&album.artists);
        let mut meta = album_type_label(album.album_type).to_string();
        if let Some(y) = album.year {
            meta = format!("{y} • {meta}");
        }
        if !tracks.is_empty() {
            meta.push_str(&format!(" • {} tracks", tracks.len()));
        }
        let mut sections = Vec::new();
        let variants: Vec<Card> = album.variants.iter().filter(|a| a.id != album.id).take(18).map(album_card).collect();
        if !variants.is_empty() {
            sections.push(HomeSection { title: "Other versions".into(), cards: variants });
        }
        // Extend existing detail metadata with the album description when
        // rustypipe provides one (same source the old album detail screen used).
        let mut description_parts = vec![meta];
        if let Some(description) = &album.description {
            let text = description.to_plaintext();
            let text = text.trim();
            if !text.is_empty() {
                description_parts.push(text.to_string());
            }
        }
        Ok(DetailPage {
            kind: CardKind::Album,
            id: album.id.clone(),
            title: album.name.clone(),
            subtitle: if artists.is_empty() { "Album".into() } else { artists },
            description: description_parts.join("\n"),
            cover: pick_thumbnail(&album.cover),
            tracks,
            sections,
            playlist_id: album.playlist_id.clone(),
            continuation: None,
        })
    }

    pub async fn playlist_details(&self, playlist_id: &str) -> Result<DetailPage> {
        let normalized = ratings::normalize_playlist_id(playlist_id);
        if normalized.is_empty() {
            return Err(anyhow!("Cannot load an empty playlist id"));
        }
        let radio_first =
            normalized.starts_with("RDAMVM") || normalized.starts_with("RDAMPL");
        let mut errors: Vec<String> = Vec::new();

        // Song/playlist radio (`RDAMVM<videoId>`, `RDAMPL<playlistId>`) is generated by
        // WEB_REMIX `/next`; `VL` browse has no playlist content for those ids.
        if radio_first {
            if let Some(detail) = self
                .try_web_radio_details(&normalized, &mut errors)
                .await
            {
                return Ok(detail);
            }
        } else {
            // Current YouTube Music web layout: playlist, mixes (RDCLAK/RDTMAK/RDEM...),
            // auto-generated album playlists (OLAK...) and user playlists all resolve
            // through `VL<id>` browse with `musicResponsiveHeaderRenderer` +
            // `musicPlaylistShelfRenderer`.
            let browse_id = format!("VL{normalized}");
            match self
                .fetch_web_browse(Some(&browse_id), None, None, false)
                .await
            {
                Ok(value) => {
                    let parsed = crate::playlist_web::parse_playlist_page(&value);
                    if !parsed.tracks.is_empty() {
                        return Ok(Self::detail_from_parsed_playlist(&normalized, parsed));
                    }
                    if parsed.unavailable {
                        errors.push(
                            "YouTube Music playlist is unavailable or requires sign-in".into(),
                        );
                    } else {
                        errors.push("YouTube Music playlist returned no tracks".into());
                    }
                }
                Err(e) => errors.push(format!("web playlist: {e}")),
            }
            // Some RD* mixes only answer the `/next` generator endpoint.
            if normalized.starts_with("RD") {
                if let Some(detail) = self
                    .try_web_radio_details(&normalized, &mut errors)
                    .await
                {
                    return Ok(detail);
                }
            }
        }

        // Legacy rustypipe playlist fallback: older layouts / accounts where the raw
        // web response was refused or empty but the desktop client still resolves it.
        match self.rp.query().music_playlist(&normalized).await {
            Ok(playlist) => {
                let tracks: Vec<Track> = playlist.tracks.items.iter().map(track_from_item).collect();
                if !tracks.is_empty() {
                    let mut sections = Vec::new();
                    let related: Vec<Card> = playlist
                        .related_playlists
                        .items
                        .iter()
                        .filter(|p| p.id != playlist.id)
                        .take(18)
                        .map(playlist_card)
                        .collect();
                    if !related.is_empty() {
                        sections.push(HomeSection {
                            title: "Related playlists".into(),
                            cards: related,
                        });
                    }
                    let channel_name = playlist
                        .channel
                        .as_ref()
                        .map(|channel| channel.name.trim())
                        .filter(|name| !name.is_empty());
                    let subtitle = playlist_subtitle(channel_name);
                    let mut description_parts = Vec::new();
                    if let Some(channel_name) = channel_name {
                        description_parts.push(format!("By {channel_name}"));
                    }
                    if let Some(description) = &playlist.description {
                        let text = description.to_plaintext();
                        let text = text.trim();
                        if !text.is_empty() {
                            description_parts.push(text.to_string());
                        }
                    }
                    let total_tracks = playlist
                        .track_count
                        .map(|count| count.max(tracks.len() as u64))
                        .unwrap_or(tracks.len() as u64);
                    description_parts.push(format!("{total_tracks} tracks"));
                    return Ok(DetailPage {
                        kind: CardKind::Playlist,
                        id: playlist.id.clone(),
                        title: playlist.name.clone(),
                        subtitle,
                        description: description_parts.join("\n"),
                        cover: pick_thumbnail(&playlist.thumbnail),
                        tracks,
                        sections,
                        playlist_id: Some(playlist.id.clone()),
                        continuation: playlist
                            .tracks
                            .ctoken
                            .filter(|token| !token.trim().is_empty()),
                    });
                }
                errors.push("legacy playlist returned no tracks".into());
            }
            Err(e) => errors.push(format!("legacy playlist: {e}")),
        }

        // Radio fallback through rustypipe for RD* ids (includes radio_first).
        if normalized.starts_with("RD") {
            match self.rp.query().music_radio(&normalized).await {
                Ok(playlist) => {
                    let tracks: Vec<Track> =
                        playlist.items.iter().map(track_from_item).collect();
                    if !tracks.is_empty() {
                        return Ok(Self::detail_from_radio(&normalized, tracks, playlist.ctoken));
                    }
                    errors.push("radio returned no tracks".into());
                }
                Err(e) => errors.push(format!("radio: {e}")),
            }
        }

        Err(anyhow!("{}", errors.join("; ")))
    }

    fn detail_from_parsed_playlist(
        normalized: &str,
        parsed: crate::playlist_web::ParsedPlaylistPage,
    ) -> DetailPage {
        // YouTube's own auto-generated mixes/playlists use "YouTube Music" as the
        // owner facepile; rustypipe omitted that pseudo-channel, so keep the
        // subtitle "Playlist" in that case instead of "By YouTube Music".
        let channel_name = parsed
            .author
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty() && !name.starts_with("YouTube"));
        let subtitle = playlist_subtitle(channel_name);
        let mut description_parts = Vec::new();
        if let Some(channel_name) = channel_name {
            description_parts.push(format!("By {channel_name}"));
        }
        let description = parsed.description.trim();
        if !description.is_empty() {
            description_parts.push(description.to_string());
        }
        let total_tracks = parsed
            .track_count
            .map(|count| count.max(parsed.tracks.len() as u64))
            .unwrap_or(parsed.tracks.len() as u64);
        description_parts.push(format!("{total_tracks} tracks"));
        let cover = parsed
            .cover
            .or_else(|| parsed.tracks.first().and_then(|t| t.thumbnail.clone()));
        let title = {
            let trimmed = parsed.title.trim();
            if trimmed.is_empty() {
                "Playlist".to_string()
            } else {
                trimmed.to_string()
            }
        };
        DetailPage {
            kind: CardKind::Playlist,
            id: normalized.to_string(),
            title,
            subtitle,
            description: description_parts.join("\n"),
            cover,
            tracks: parsed.tracks,
            sections: Vec::new(),
            playlist_id: Some(normalized.to_string()),
            continuation: parsed
                .continuation
                .filter(|token| !token.trim().is_empty()),
        }
    }

    fn detail_from_radio(
        normalized: &str,
        tracks: Vec<Track>,
        continuation: Option<String>,
    ) -> DetailPage {
        let cover = tracks.first().and_then(|t| t.thumbnail.clone());
        DetailPage {
            kind: CardKind::Playlist,
            id: normalized.to_string(),
            title: "Radio".into(),
            subtitle: "YouTube Music".into(),
            description: format!("{} tracks", tracks.len()),
            cover,
            tracks,
            sections: Vec::new(),
            playlist_id: Some(normalized.to_string()),
            continuation: continuation.filter(|token| !token.trim().is_empty()),
        }
    }

    async fn try_web_radio_details(
        &self,
        normalized: &str,
        errors: &mut Vec<String>,
    ) -> Option<DetailPage> {
        let value = match self
            .fetch_web_next(|scope| {
                crate::playlist_web::build_radio_body(&self.hl, &self.gl, scope, normalized)
            })
            .await
        {
            Ok(value) => value,
            Err(e) => {
                errors.push(format!("web radio: {e}"));
                return None;
            }
        };
        let parsed = crate::playlist_web::parse_radio_page(&value);
        if parsed.tracks.is_empty() {
            errors.push("web radio returned no tracks".into());
            return None;
        }
        Some(Self::detail_from_radio(
            normalized,
            parsed.tracks,
            parsed.continuation,
        ))
    }

    /// Fetch the next page of a remote playlist using a continuation token
    /// preserved from `playlist_details` or a previous page.
    pub async fn playlist_continuation(
        &self,
        playlist_id: &str,
        continuation: &str,
    ) -> Result<PlaylistPage> {
        let token = continuation.trim();
        if token.is_empty() {
            return Err(anyhow!("empty playlist continuation token"));
        }
        let normalized = ratings::normalize_playlist_id(playlist_id);
        let radio_first =
            normalized.starts_with("RDAMVM") || normalized.starts_with("RDAMPL");
        let mut errors: Vec<String> = Vec::new();

        let try_radio_next = || async {
            let value = self
                .fetch_web_next(|scope| {
                    crate::playlist_web::build_radio_continuation_body(
                        &self.hl,
                        &self.gl,
                        scope,
                        token,
                    )
                })
                .await?;
            let parsed = crate::playlist_web::parse_radio_page(&value);
            if parsed.tracks.is_empty() && parsed.continuation.is_none() {
                return Err(anyhow!("radio continuation returned no items"));
            }
            Ok::<PlaylistPage, anyhow::Error>(PlaylistPage {
                tracks: parsed.tracks,
                continuation: parsed.continuation,
            })
        };
        let try_browse_next = || async {
            let value = self
                .fetch_web_browse(None, None, Some(token), false)
                .await?;
            let page = crate::playlist_web::parse_playlist_continuation(&value);
            if page.tracks.is_empty() && page.continuation.is_none() {
                return Err(anyhow!("playlist continuation returned no items"));
            }
            Ok::<PlaylistPage, anyhow::Error>(page)
        };

        if radio_first {
            match try_radio_next().await {
                Ok(page) => return Ok(page),
                Err(e) => errors.push(format!("web radio continuation: {e}")),
            }
            match try_browse_next().await {
                Ok(page) => return Ok(page),
                Err(e) => errors.push(format!("web playlist continuation: {e}")),
            }
        } else {
            match try_browse_next().await {
                Ok(page) => return Ok(page),
                Err(e) => errors.push(format!("web playlist continuation: {e}")),
            }
            if normalized.starts_with("RD") {
                match try_radio_next().await {
                    Ok(page) => return Ok(page),
                    Err(e) => errors.push(format!("web radio continuation: {e}")),
                }
            }
        }

        let endpoint = if radio_first {
            rustypipe::model::paginator::ContinuationEndpoint::MusicNext
        } else {
            rustypipe::model::paginator::ContinuationEndpoint::MusicBrowse
        };
        let page = self
            .rp
            .query()
            .continuation::<TrackItem, _>(token, endpoint, None)
            .await
            .map_err(|e| {
                let fallback_err = e.to_string();
                if errors.is_empty() {
                    anyhow!("{fallback_err}")
                } else {
                    anyhow!("{}; legacy continuation: {fallback_err}", errors.join("; "))
                }
            })?;
        let tracks: Vec<Track> = page.items.iter().map(track_from_item).collect();
        Ok(PlaylistPage {
            tracks,
            continuation: page.ctoken,
        })
    }

    pub async fn artist_details(&self, artist_id: &str) -> Result<DetailPage> {
        let artist = self.rp.query().music_artist(artist_id, false).await.map_err(|e| anyhow!("{e}"))?;
        use rustypipe::model::{AlbumType, MusicItemType, TrackType};
        let single = |ty: AlbumType| matches!(ty, AlbumType::Single | AlbumType::Ep);
        let mut targets = ArtistTargets::new();
        for (ty, release, id, params) in &artist.more_sections {
            let key = match ty {
                MusicItemType::Album if single(*release) => "single",
                MusicItemType::Album => "album",
                MusicItemType::Playlist => "playlist",
                MusicItemType::Artist => "artist",
                MusicItemType::Track => "video",
                _ => continue,
            };
            if !id.is_empty() {
                if matches!(key, "album" | "single") && id.starts_with("MPAD") {
                    // The discography endpoint supports both filters even when
                    // only one release shelf has an overflow button.
                    targets.insert("album", (id.clone(), params.clone()));
                    targets.insert("single", (id.clone(), params.clone()));
                }
                targets.insert(key, (id.clone(), params.clone()));
            }
        }
        for (key, playlist) in [("track", &artist.tracks_playlist_id), ("video", &artist.videos_playlist_id)] {
            if let Some(id) = playlist.as_ref().filter(|id| !id.is_empty()) {
                targets.entry(key).or_insert_with(|| (id.clone(), String::new()));
            }
        }
        if let Ok(mut cache) = self.artist_targets.lock() {
            if cache.len() >= 128 { cache.pop_first(); }
            cache.insert(artist.id.clone(), targets);
        }
        let tracks = artist.tracks.iter().filter(|t| t.track_type != TrackType::Video).map(track_from_item).collect();
        let subtitle = match artist.subscriber_count {
            Some(n) if n > 0 => format!("{} subscribers", compact_number(n)),
            _ => "Artist".into(),
        };
        let mut sections = Vec::new();
        let mut push = |title: &str, cards: Vec<Card>| {
            if !cards.is_empty() {
                sections.push(HomeSection { title: title.into(), cards });
            }
        };
        push("Albums", artist.albums.iter().filter(|a| !single(a.album_type)).map(album_card).collect());
        push("Singles", artist.albums.iter().filter(|a| single(a.album_type)).map(album_card).collect());
        push("Videos", artist.tracks.iter().filter(|t| t.track_type == TrackType::Video).map(track_card).collect());
        push("Playlists", artist.playlists.iter().map(playlist_card).collect());
        push("Similar artists", artist.similar_artists.iter().filter(|a| a.id != artist.id).map(artist_card).collect());
        Ok(DetailPage {
            kind: CardKind::Artist,
            id: artist.id.clone(),
            title: artist.name.clone(),
            subtitle,
            description: artist.description.unwrap_or_default(),
            cover: pick_thumbnail(&artist.header_image),
            tracks,
            sections,
            playlist_id: None,
            continuation: None,
        })
    }

    pub async fn lyrics(&self, video_id: &str) -> Result<LyricsData> {
        let details = self.rp.query().music_details(video_id).await.map_err(|e| anyhow!("{e}"))?;
        let Some(lyrics_id) = details.lyrics_id else {
            return Err(anyhow!("Для этого трека текст не найден"));
        };
        let lyrics = self.rp.query().music_lyrics(&lyrics_id).await.map_err(|e| anyhow!("{e}"))?;
        Ok(LyricsData { body: lyrics.body, footer: lyrics.footer })
    }

    pub async fn radio_tracks(&self, video_id: &str) -> Result<Vec<Track>> {
        let playlist = self.rp.query().music_radio_track(video_id).await.map_err(|e| anyhow!("{e}"))?;
        Ok(playlist.items.iter().map(track_from_item).collect())
    }

    pub async fn album_tracks(&self, album_id: &str) -> Result<Vec<Track>> {
        Ok(self.album_details(album_id).await?.tracks)
    }

    pub async fn playlist_tracks(&self, playlist_id: &str) -> Result<Vec<Track>> {
        Ok(self.playlist_details(playlist_id).await?.tracks)
    }

    /// Fetch every track page of a saved YouTube playlist for automatic offline
    /// downloads. Radio/mix playlists cannot be saved and are rejected. Returns
    /// the playlist title and all collected tracks (bounded by the same safety
    /// caps as library sync).
    pub async fn playlist_all_tracks(&self, playlist_id: &str) -> Result<(String, Vec<Track>)> {
        let normalized = ratings::normalize_playlist_id(playlist_id);
        if normalized.is_empty() {
            return Err(anyhow!("Cannot load an empty playlist id"));
        }
        if ratings::is_radio_playlist_id(&normalized) {
            return Err(anyhow!("Radio playlists cannot be saved offline"));
        }
        let mut page = self.playlist_details(&normalized).await?;
        let title = page.title.clone();
        let mut tracks = std::mem::take(&mut page.tracks);
        let mut continuation = page.continuation.take();
        let mut pages = 0usize;
        while let Some(token) = continuation.take() {
            if tracks.len() >= LIBRARY_SYNC_ITEM_LIMIT || pages >= LIBRARY_SYNC_MAX_PAGES {
                break;
            }
            let next = self.playlist_continuation(&normalized, &token).await?;
            let before = tracks.len();
            tracks.extend(next.tracks);
            pages += 1;
            if tracks.len() == before {
                break;
            }
            continuation = next.continuation;
        }
        Ok((title, tracks))
    }

    pub async fn artist_tracks(&self, artist_id: &str) -> Result<Vec<Track>> {
        Ok(self.artist_details(artist_id).await?.tracks)
    }

    pub fn artist_has_more(&self, artist_id: &str, kind: &str) -> bool {
        self.artist_targets.lock().ok()
            .and_then(|cache| cache.get(artist_id).map(|row| row.contains_key(kind)))
            .unwrap_or(false)
    }

    pub async fn album_more(&self, artist_id: &str, kind: &str) -> Result<MoreAlbumsPage> {
        let (id, params) = self.artist_targets.lock().ok()
            .and_then(|cache| cache.get(artist_id)?.get(kind).cloned())
            .ok_or_else(|| anyhow!("Artist section unavailable"))?;
        if matches!(kind, "album" | "single") && id.starts_with("MPAD") {
            use rustypipe::param::AlbumFilter;
            let filter = if kind == "single" { AlbumFilter::Singles } else { AlbumFilter::Albums };
            let items = self.rp.query().music_artist_albums(artist_id, Some(filter), None).await
                .map_err(|e| anyhow!("{e}"))?;
            return Ok(MoreAlbumsPage { title: String::new(), cards: items.iter().map(album_card).collect() });
        }
        if matches!(kind, "track" | "video") && (id.starts_with("VL") || id.starts_with("OLAK") || id.starts_with("PL")) {
            let (title, tracks) = self.playlist_all_tracks(&id).await?;
            return Ok(MoreAlbumsPage { title, cards: tracks.into_iter().map(card_from_track).collect() });
        }
        let value = self.fetch_web_browse(Some(&id), (!params.is_empty()).then_some(params.as_str()), None, false).await?;
        let mut page = crate::browse::parse_album_more(&value);
        let mut next = crate::browse::artist_continuation(&value).map(str::to_owned);
        let mut visited = std::collections::HashSet::new();
        let mut seen: std::collections::HashSet<_> = page.cards.iter().map(|c| c.key.clone()).collect();
        while let Some(token) = next.take() {
            if visited.len() >= LIBRARY_SYNC_MAX_PAGES || seen.len() >= LIBRARY_SYNC_ITEM_LIMIT
                || !visited.insert(token.clone()) {
                break;
            }
            let response = self.fetch_web_browse(None, None, Some(&token), false).await?;
            next = crate::browse::artist_continuation(&response).map(str::to_owned);
            let more = crate::browse::parse_album_more(&response);
            page.cards.extend(more.cards.into_iter().filter(|c| seen.insert(c.key.clone())));
        }
        let expected = match kind {
            "album" | "single" => CardKind::Album,
            "playlist" => CardKind::Playlist,
            "artist" => CardKind::Artist,
            _ => CardKind::Track,
        };
        page.cards.retain(|card| card.kind == expected);
        if page.cards.is_empty() {
            return Err(anyhow!("Empty artist section"));
        }
        Ok(page)
    }
}

type ArtistTargets = std::collections::BTreeMap<&'static str, (String, String)>;

fn parse_web_browse_text(status: reqwest::StatusCode, text: &str) -> Result<serde_json::Value> {
    let parsed: Option<serde_json::Value> = serde_json::from_str(text).ok();
    if let Some(value) = &parsed {
        if let Some(message) = ratings::parse_error_message(value) {
            return Err(anyhow!("YouTube Music browse error: {message}"));
        }
    }
    if !status.is_success() {
        let preview: String = text.chars().take(160).collect();
        return Err(anyhow!(
            "YouTube Music browse request returned HTTP {status}: {preview}"
        ));
    }
    parsed.ok_or_else(|| anyhow!("YouTube Music browse response was not JSON"))
}

fn album_artist_names(artists: &[rustypipe::model::ArtistId]) -> String {
    artists.iter().map(|a| a.name.as_str()).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", ")
}

fn pick_thumbnail(thumbs: &[Thumbnail]) -> Option<String> {
    if let Some(t) = thumbs.iter().filter(|t| t.width >= 300).min_by_key(|t| t.width) {
        return Some(t.url.clone());
    }
    thumbs.iter().max_by_key(|t| t.width).map(|t| t.url.clone())
}

struct TrackAlbumCandidate {
    title: String,
    artists: String,
    album: Option<(String, String)>,
}

/// Lowercase, strip a leading "<artist> - " credit, drop parenthetical/bracket suffixes
/// (e.g. "(Official Video)", "(БАР-2, альбом 2026)") and keep alphanumeric words only.
fn normalize_track_match(raw: &str, strip_artist: Option<&str>) -> String {
    let stripped = strip_title_artist_prefix(raw, strip_artist);
    let no_brackets = strip_bracketed_segments(&stripped);
    let mut out = String::new();
    for ch in no_brackets.to_lowercase().replace('ё', "е").chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
        } else if !out.ends_with(' ') {
            out.push(' ');
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_track_title(raw: &str, strip_artist: Option<&str>) -> String {
    let stripped = strip_title_artist_prefix(raw.trim(), strip_artist);
    let no_brackets = strip_bracketed_segments(&stripped);
    no_brackets
        .trim_matches(|c: char| c.is_whitespace() || matches!(c, '-' | '–' | '—' | ':' | '|'))
        .trim()
        .to_string()
}

fn strip_title_artist_prefix(raw: &str, artist: Option<&str>) -> String {
    let raw = raw.trim();
    let Some(artist) = artist.map(str::trim).filter(|a| !a.is_empty()) else {
        return raw.to_string();
    };
    let raw_lower = raw.to_lowercase();
    let artist_lower = artist.to_lowercase();
    for sep in [" - ", " – ", " — ", ": ", " | "] {
        let prefix = format!("{artist_lower}{sep}");
        if raw_lower.starts_with(&prefix) {
            return raw[prefix.len()..].trim().to_string();
        }
    }
    raw.to_string()
}

fn strip_bracketed_segments(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut depth = 0usize;
    for ch in raw.chars() {
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                if depth > 0 {
                    depth -= 1;
                }
            }
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

fn pick_track_album(
    target_title: &str,
    target_artist: &str,
    candidates: &[TrackAlbumCandidate],
) -> (Option<String>, Option<String>) {
    let target_artist_norm = normalize_track_match(target_artist, None);
    for candidate in candidates {
        let Some((album_name, album_id)) = &candidate.album else {
            continue;
        };
        let album_name = album_name.trim();
        if album_name.is_empty() {
            continue;
        }
        let cand_title = normalize_track_match(&candidate.title, Some(target_artist));
        if cand_title != target_title {
            continue;
        }
        if !target_artist_norm.is_empty() {
            let cand_artist_norm = normalize_track_match(&candidate.artists, None);
            let first_candidate_artist = candidate
                .artists
                .split(',')
                .next()
                .map(|a| normalize_track_match(a, None))
                .unwrap_or_default();
            let artist_matches = cand_artist_norm.contains(&target_artist_norm)
                || target_artist_norm.contains(&cand_artist_norm)
                || first_candidate_artist == target_artist_norm;
            if !artist_matches {
                continue;
            }
        }
        let album_id = album_id.trim();
        return (
            Some(album_name.to_string()),
            if album_id.is_empty() {
                None
            } else {
                Some(album_id.to_string())
            },
        );
    }
    (None, None)
}

fn track_from_item(item: &TrackItem) -> Track {
    let artists = item.artists.iter().map(|a| a.name.as_str()).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", ");
    let album = item
        .album
        .as_ref()
        .map(|a| a.name.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let album_id = item
        .album
        .as_ref()
        .map(|a| a.id.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Track {
        id: item.id.clone(),
        title: item.name.clone(),
        artists,
        album,
        album_id,
        duration_secs: item.duration,
        thumbnail: pick_thumbnail(&item.cover),
    }
}

pub fn card_from_track(track: Track) -> Card {
    Card {
        key: format!("track:{}", track.id),
        kind: CardKind::Track,
        id: track.id.clone(),
        title: track.title.clone(),
        subtitle: track.subtitle(),
        thumbnail: track.thumbnail.clone(),
        round: false,
        track: Some(track),
        playlist_id: None,
    }
}

fn music_item_card(item: &MusicItem) -> Option<Card> {
    match item {
        MusicItem::Track(t) => Some(track_card(t)),
        MusicItem::Album(a) => Some(album_card(a)),
        MusicItem::Artist(a) => Some(artist_card(a)),
        MusicItem::Playlist(p) => Some(playlist_card(p)),
        _ => None,
    }
}

fn track_card(item: &TrackItem) -> Card {
    card_from_track(track_from_item(item))
}

fn artist_card(item: &ArtistItem) -> Card {
    let subtitle = match item.subscriber_count {
        Some(n) if n > 0 => format!("{} subscribers", compact_number(n)),
        _ => "Artist".into(),
    };
    Card {
        key: format!("artist:{}", item.id),
        kind: CardKind::Artist,
        id: item.id.clone(),
        title: item.name.clone(),
        subtitle,
        thumbnail: pick_thumbnail(&item.avatar),
        round: true,
        track: None,
        playlist_id: None,
    }
}

fn album_card(item: &AlbumItem) -> Card {
    let artists = album_artist_names(&item.artists);
    let mut subtitle = if artists.is_empty() { "Альбом".to_string() } else { artists };
    if let Some(y) = item.year {
        subtitle.push_str(&format!(" • {y}"));
    }
    Card {
        key: format!("album:{}", item.id),
        kind: CardKind::Album,
        id: item.id.clone(),
        title: item.name.clone(),
        subtitle,
        thumbnail: pick_thumbnail(&item.cover),
        round: false,
        track: None,
        playlist_id: None,
    }
}

fn playlist_card(item: &MusicPlaylistItem) -> Card {
    let subtitle = match item.track_count {
        Some(n) if n > 0 => format!("Playlist • {n} tracks"),
        _ => "Playlist".into(),
    };
    Card {
        key: format!("playlist:{}", item.id),
        kind: CardKind::Playlist,
        id: item.id.clone(),
        title: item.name.clone(),
        subtitle,
        thumbnail: pick_thumbnail(&item.thumbnail),
        round: false,
        track: None,
        playlist_id: None,
    }
}

/// Split an artist credit line into search candidates in priority order.
/// Handles comma/semicolon/ampersand/slash lists and common "feat." markers while preserving the
/// original spelling. Duplicates are removed case-insensitively.
fn artist_credit_candidates(name: &str) -> Vec<String> {
    fn ascii_lower(s: &str) -> String {
        s.chars()
            .map(|c| if c.is_ascii_uppercase() { c.to_ascii_lowercase() } else { c })
            .collect()
    }
    fn push_unique(out: &mut Vec<String>, raw: &str) {
        let value = raw.trim();
        if !value.is_empty() && !out.iter().any(|existing| existing.eq_ignore_ascii_case(value)) {
            out.push(value.to_string());
        }
    }
    const FEAT_MARKERS: [&str; 6] = [" featuring ", " feat. ", " feat ", " ft. ", " ft ", " with "];
    let mut out = Vec::new();
    for chunk in name.split([',', ';', '&', '/']) {
        let mut rest = chunk;
        loop {
            let lower = ascii_lower(rest);
            let marker = FEAT_MARKERS
                .iter()
                .filter_map(|m| lower.find(m).map(|idx| (idx, m.len())))
                .min_by_key(|(idx, _)| *idx);
            match marker {
                Some((idx, len)) => {
                    push_unique(&mut out, &rest[..idx]);
                    rest = &rest[idx + len..];
                }
                None => {
                    push_unique(&mut out, rest);
                    break;
                }
            }
        }
    }
    out
}

fn album_type_label(album_type: AlbumType) -> &'static str {
    match album_type {
        AlbumType::Single => "Single",
        AlbumType::Ep => "EP",
        AlbumType::Audiobook => "Audiobook",
        AlbumType::Show => "Show",
        AlbumType::Album => "Album",
        _ => "Album",
    }
}

fn playlist_subtitle(channel_name: Option<&str>) -> String {
    channel_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("Playlist")
        .to_string()
}

fn chart_country_for_key(chart_key: &str, fallback: Country) -> Country {
    let trimmed = chart_key.trim();
    if trimmed.is_empty() {
        return Country::Zz;
    }
    trimmed
        .to_ascii_uppercase()
        .parse::<Country>()
        .unwrap_or(fallback)
}

fn normalize_home_limit(limit: u32) -> u32 {
    if limit == 0 {
        5
    } else {
        limit
    }
}

fn compact_number(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn artist_credit_candidates_split_lists_and_feat_markers() {
        assert_eq!(
            artist_credit_candidates("Artist A, Artist B"),
            vec!["Artist A", "Artist B"]
        );
        assert_eq!(
            artist_credit_candidates("Artist A feat. Artist B & Artist C"),
            vec!["Artist A", "Artist B", "Artist C"]
        );
        assert_eq!(
            artist_credit_candidates("Artist A FT Artist B / Artist C; artist a"),
            vec!["Artist A", "Artist B", "Artist C"]
        );
        assert_eq!(artist_credit_candidates("Solo Artist"), vec!["Solo Artist"]);
        assert!(artist_credit_candidates("  , ;  ").is_empty());
    }

    #[test]
    fn track_subtitle_for_test() {
        let t = Track {
            id: "id".into(),
            title: "Title".into(),
            artists: "Artist".into(),
            album: None,
            album_id: None,
            duration_secs: Some(125),
            thumbnail: None,
        };
        assert_eq!(t.subtitle(), "Artist • 2:05");
    }

    #[test]
    fn video_only_search_results_are_not_empty() {
        let mut results = SearchResults::default();
        results.videos.push(Card {
            key: "track:v1".into(),
            kind: CardKind::Track,
            id: "v1".into(),
            title: "Video".into(),
            subtitle: "Artist".into(),
            thumbnail: None,
            round: false,
            track: None,
            playlist_id: None,
        });
        assert!(!results.is_empty());
    }

    #[test]
    fn chart_key_and_home_limit_helpers_are_sensible() {
        assert_eq!(chart_country_for_key("ZZ", Country::Ru), Country::Zz);
        assert_eq!(chart_country_for_key("us", Country::Ru), Country::Us);
        assert_eq!(chart_country_for_key("", Country::Ru), Country::Zz);
        assert_eq!(chart_country_for_key("not-a-country", Country::Ru), Country::Ru);
        assert_eq!(normalize_home_limit(0), 5);
        assert_eq!(normalize_home_limit(2), 2);
    }

    #[test]
    fn track_album_matching_normalizes_video_titles_and_artists() {
        assert_eq!(
            normalize_track_match("Backstreet Boys - I Want It That Way (Official HD Video)", Some("Backstreet Boys")),
            "i want it that way"
        );
        assert_eq!(
            normalize_track_match("MellSher - Закрываю счет (БАР-2, альбом 2026)", Some("MellSher")),
            "закрываю счет"
        );
        assert_eq!(
            normalize_track_match("Закрываю счёт", None),
            "закрываю счет"
        );
        assert_eq!(
            clean_track_title("Noize MC — Выход в город [Official Video]", Some("Noize MC")),
            "Выход в город"
        );
        let candidates = vec![
            TrackAlbumCandidate {
                title: "I Want It That Way".into(),
                artists: "Backstreet Boys".into(),
                album: Some(("Millennium".into(), "MPREb_8lq7jQrHjAy".into())),
            },
            TrackAlbumCandidate {
                title: "I Want It That Way (Cover)".into(),
                artists: "Someone Else".into(),
                album: Some(("Covers".into(), "MPREb_cover".into())),
            },
        ];
        let (album, id) = pick_track_album("i want it that way", "Backstreet Boys", &candidates);
        assert_eq!(album.as_deref(), Some("Millennium"));
        assert_eq!(id.as_deref(), Some("MPREb_8lq7jQrHjAy"));
        // Wrong artist must not pick an unrelated album.
        let (album, id) = pick_track_album("i want it that way", "Different Artist", &candidates);
        assert_eq!((album, id), (None, None));
        // Same title but no album in candidate is skipped.
        let no_album = vec![TrackAlbumCandidate {
            title: "I Want It That Way".into(),
            artists: "Backstreet Boys".into(),
            album: None,
        }];
        assert_eq!(pick_track_album("i want it that way", "Backstreet Boys", &no_album), (None, None));
        let (album, id) = pick_track_album("закрываю счет", "MellSher", &[TrackAlbumCandidate {
            title: "Закрываю счёт".into(),
            artists: "MellSher".into(),
            album: Some(("БАР-2".into(), "MPREb_4b8gL5m4Ebg".into())),
        }]);
        assert_eq!(album.as_deref(), Some("БАР-2"));
        assert_eq!(id.as_deref(), Some("MPREb_4b8gL5m4Ebg"));
        assert!(build_ytm_next_body_for_test_is_valid());
    }

    fn build_ytm_next_body_for_test_is_valid() -> bool {
        let body = song_info::build_ytm_next_body("ru", "RU", "lYBUbBu4W08");
        body["videoId"] == "lYBUbBu4W08" && body["context"]["client"]["clientName"] == "WEB_REMIX"
    }

    #[test]
    fn playlist_labels_never_call_a_playlist_an_album() {
        assert_eq!(playlist_subtitle(None), "Playlist");
        assert_eq!(playlist_subtitle(Some("  ")), "Playlist");
        assert_eq!(playlist_subtitle(Some("Channel Name")), "Channel Name");
        assert_ne!(playlist_subtitle(None), "Album");
        assert_eq!(album_type_label(AlbumType::Ep), "EP");
        assert_eq!(album_type_label(AlbumType::Single), "Single");
    }

    #[test]
    fn watch_tracking_get_uses_signed_music_account() {
        let scope = SessionScope {
            logged_in: true,
            auth_user: "2".into(),
            page_id: Some("selected-channel".into()),
            ..Default::default()
        };
        let request = Catalog::signed_music_request(
            reqwest::Client::new().get("https://music.youtube.com/api/stats/playback"),
            "SAPISID=test",
            &scope,
        ).unwrap().build().unwrap();
        assert_eq!(request.method(), reqwest::Method::GET);
        assert!(request.body().is_none());
        let headers = request.headers();
        assert!(headers.contains_key("authorization"));
        assert_eq!(headers["x-goog-authuser"], "2");
        assert_eq!(headers["x-goog-pageid"], "selected-channel");
        assert_eq!(headers["x-youtube-client-name"], "67");
    }

    #[test]
    fn direct_stream_setting_toggles_catalog_transport_policy() {
        let dir = std::env::temp_dir().join(format!(
            "aira-catalog-direct-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let catalog = Catalog::new(&dir).expect("catalog");
        assert!(!catalog.direct_stream_enabled());
        catalog.set_direct_stream(true);
        assert!(catalog.direct_stream_enabled());
        catalog.set_direct_stream(false);
        assert!(!catalog.direct_stream_enabled());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn content_locale_maps_supported_codes_without_falling_back_to_russian() {
        use crate::settings::SUPPORTED_LANGUAGE_CODES;
        for code in SUPPORTED_LANGUAGE_CODES {
            let language = parse_content_language(code);
            if *code != "ru-RU" {
                assert_ne!(language, Language::Ru, "{code} must not fall back to Russian");
            }
        }
        assert_eq!(parse_content_language("ru-RU"), Language::Ru);
        assert_eq!(parse_content_language("en-US"), Language::En);
        assert_eq!(parse_content_language("zh-Hant-TW"), Language::ZhTw);
        assert_eq!(parse_content_language("zh-TW"), Language::ZhTw);
        assert_eq!(parse_content_language("zh-CN"), Language::ZhCn);
        assert_eq!(parse_content_language("iw-IL"), Language::Iw);
        assert_eq!(parse_content_language("he-IL"), Language::Iw);
        assert_eq!(parse_content_language("id-ID"), Language::Id);
        assert_eq!(parse_content_language("pt-PT"), Language::PtPt);
        assert_eq!(parse_content_language("xx-YY"), Language::En);
        assert_eq!(parse_content_language(""), Language::En);
    }

    #[test]
    fn remote_collection_dedupes_preserves_order_and_marks_truncation_incomplete() {
        let deduped = finalize_remote_collection(
            vec![
                "a".to_string(),
                "b".to_string(),
                "a".to_string(),
                "c".to_string(),
            ],
            false,
            10,
            |value| value.clone(),
        );
        assert_eq!(deduped.items, vec!["a", "b", "c"]);
        assert!(deduped.complete);

        let capped = finalize_remote_collection(
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
            false,
            2,
            |value| value.clone(),
        );
        assert_eq!(capped.items, vec!["a", "b"]);
        assert!(!capped.complete);

        let has_more = finalize_remote_collection(
            vec!["a".to_string()],
            true,
            10,
            |value| value.clone(),
        );
        assert!(!has_more.complete);
    }

    #[test]
    fn playlist_and_artist_writes_validate_before_touching_network() {
        let dir = std::env::temp_dir().join(format!(
            "aira-catalog-writes-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let catalog = Catalog::new(&dir).expect("catalog");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            assert!(catalog.set_playlist_rating("  ", LikeStatus::Like).await.is_err());
            // Radio playlists are a no-op even without auth (old Kotlin behavior).
            assert!(catalog
                .set_playlist_rating("RDCLAK5uy_radio", LikeStatus::Like)
                .await
                .is_ok());
            assert!(catalog
                .set_playlist_rating("VLRDCLAK5uy_radio", LikeStatus::None)
                .await
                .is_ok());
            // Normal targets require a cookie and fail locally without one.
            assert!(catalog
                .set_playlist_rating("VLPLabc123", LikeStatus::Like)
                .await
                .is_err());
            assert!(catalog.set_track_saved("", true).await.is_err());
            assert!(catalog.set_artist_subscription("  ", true).await.is_err());
            assert!(catalog
                .set_artist_subscription("UCabc123", false)
                .await
                .is_err());
            // Saved albums are a signed-in-only raw WEB_REMIX feed; no cookie must
            // fail locally instead of sending an anonymous request.
            assert!(catalog.saved_albums_full().await.is_err());
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn content_locale_hl_gl_codes_match_old_youtube_locale() {
        assert_eq!(locale_hl_gl("ru-RU", "RU"), ("ru".into(), "RU".into()));
        assert_eq!(locale_hl_gl("en-US", "US"), ("en".into(), "US".into()));
        assert_eq!(locale_hl_gl("zh-Hant-TW", "TW"), ("zh".into(), "TW".into()));
        assert_eq!(locale_hl_gl("pt-PT", "PT"), ("pt".into(), "PT".into()));
        assert_eq!(locale_hl_gl("iw-IL", "IL"), ("iw".into(), "IL".into()));
        assert_eq!(locale_hl_gl("ru_RU", "ru"), ("ru".into(), "RU".into()));
        assert_eq!(locale_hl_gl("", ""), ("en".into(), "VN".into()));
        assert_eq!(parse_content_country("us"), Country::Us);
        assert_eq!(parse_content_country(""), Country::Vn);
        assert_eq!(parse_content_country("not-a-country"), Country::Vn);
    }

    #[test]
    fn home_section_merge_keeps_explore_shelves_and_drops_duplicate_titles() {
        let card = |id: &str| Card {
            key: format!("track:{id}"),
            kind: CardKind::Track,
            id: id.to_string(),
            title: id.to_string(),
            subtitle: String::new(),
            thumbnail: None,
            round: false,
            track: None,
            playlist_id: None,
        };
        let mut sections = Vec::new();
        let mut seen = HashSet::new();
        append_unique_home_section(
            &mut sections,
            &mut seen,
            HomeSection {
                title: "Quick picks".into(),
                cards: vec![card("a")],
            },
        );
        // Explore shelf with a new title is appended next to the YTM Home shelf.
        append_unique_home_section(
            &mut sections,
            &mut seen,
            HomeSection {
                title: "Trending".into(),
                cards: vec![card("b")],
            },
        );
        // Same shelf title (case/whitespace-insensitive) from another source is skipped.
        append_unique_home_section(
            &mut sections,
            &mut seen,
            HomeSection {
                title: " quick picks ".into(),
                cards: vec![card("c")],
            },
        );
        append_unique_home_section(
            &mut sections,
            &mut seen,
            HomeSection {
                title: "Empty".into(),
                cards: Vec::new(),
            },
        );
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].title, "Quick picks");
        assert_eq!(sections[1].title, "Trending");
        assert_eq!(sections[1].cards[0].id, "b");
    }

    #[test]
    fn home_cache_key_isolates_sessions_and_manual_refresh_invalidates() {
        let dir = std::env::temp_dir().join(format!(
            "aira-catalog-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let catalog = Catalog::new(&dir).expect("catalog");
        let guest_key = catalog.home_cache_key("zz", 5);
        assert_eq!(guest_key, catalog.home_cache_key("ZZ", 5));
        catalog.store_home_cache(guest_key.clone(), &HomeFeed::default());
        assert!(catalog.cached_home(&guest_key).is_some());

        catalog.prime_auth_cookie("SAPISID=one");
        let user_key = catalog.home_cache_key("ZZ", 5);
        assert_ne!(guest_key, user_key);
        assert!(catalog.cached_home(&user_key).is_none(), "auth session must not read guest cache");
        catalog.set_page_id_override("page-2");
        let delegated_key = catalog.home_cache_key("ZZ", 5);
        assert_ne!(user_key, delegated_key);

        catalog.invalidate_home_cache();
        assert!(catalog.cached_home(&guest_key).is_none());
        catalog.prime_auth_cookie("");
        catalog.set_page_id_override("");
        assert_eq!(catalog.home_cache_key("ZZ", 5), guest_key);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_cache_hits_dedupes_and_is_bounded_and_invalidated() {
        let dir = std::env::temp_dir().join(format!(
            "aira-catalog-search-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let catalog = Catalog::new(&dir).expect("catalog");
        let mut results = SearchResults::default();
        results.videos.push(Card {
            key: "track:v1".into(),
            kind: CardKind::Track,
            id: "v1".into(),
            title: "Video".into(),
            subtitle: "Artist".into(),
            thumbnail: None,
            round: false,
            track: None,
            playlist_id: None,
        });
        catalog.store_search_cache("alpha", &results);
        assert_eq!(catalog.cached_search("alpha").map(|r| r.videos.len()), Some(1));
        assert!(catalog.cached_search("beta").is_none());
        for i in 0..(SEARCH_CACHE_MAX_ENTRIES + 5) {
            catalog.store_search_cache(&format!("q{i}"), &SearchResults::default());
        }
        assert!(catalog.cached_search("q0").is_none(), "oldest search entry evicted");
        assert!(catalog.cached_search("alpha").is_none(), "cache remains bounded");
        assert!(catalog
            .cached_search(&format!("q{}", SEARCH_CACHE_MAX_ENTRIES + 4))
            .is_some());
        catalog.invalidate_search_cache();
        assert!(catalog
            .cached_search(&format!("q{}", SEARCH_CACHE_MAX_ENTRIES + 4))
            .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn web_playlist_detail_maps_title_cover_author_description_and_continuation() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/ytm_playlist/mix_rdclak.json");
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(fixture).expect("fixture")).unwrap();
        let parsed = crate::playlist_web::parse_playlist_page(&value);
        let page = Catalog::detail_from_parsed_playlist(
            "RDCLAK5uy_kIEEMKpM6yjpBI82J-4Ua3AAAwULUx7AE",
            parsed,
        );
        assert_eq!(page.kind, CardKind::Playlist);
        assert_eq!(page.title, "Погружение в инди-музыку");
        // "YouTube Music" facepile is treated as the auto-generated owner, like rustypipe.
        assert_eq!(page.subtitle, "Playlist");
        assert!(page.description.contains("66 tracks"));
        assert!(!page.description.contains("By YouTube Music"));
        assert!(page.cover.is_some());
        assert_eq!(page.tracks.len(), 3);
        assert_eq!(
            page.playlist_id.as_deref(),
            Some("RDCLAK5uy_kIEEMKpM6yjpBI82J-4Ua3AAAwULUx7AE")
        );

        // User-created playlists keep the owner subtitle and description text.
        let user = crate::playlist_web::ParsedPlaylistPage {
            title: "Невесомость".into(),
            author: Some("Лемиум".into()),
            description: "Мой микс".into(),
            cover: Some("https://example.com/cover.jpg".into()),
            track_count: Some(12),
            tracks: vec![Track {
                id: "v1".into(),
                title: "Song".into(),
                artists: "Лемиум".into(),
                album: None,
                album_id: None,
                duration_secs: Some(180),
                thumbnail: Some("https://example.com/track.jpg".into()),
            }],
            continuation: Some("TOKEN".into()),
            unavailable: false,
        };
        let page = Catalog::detail_from_parsed_playlist("RDTMAK5uy_example", user);
        assert_eq!(page.title, "Невесомость");
        assert_eq!(page.subtitle, "Лемиум");
        assert!(page.description.contains("By Лемиум"));
        assert!(page.description.contains("Мой микс"));
        assert!(page.description.contains("12 tracks"));
        assert_eq!(page.continuation.as_deref(), Some("TOKEN"));
        assert_eq!(page.tracks.len(), 1);

        let radio = Catalog::detail_from_radio(
            "RDAMVMv1",
            vec![page.tracks[0].clone()],
            Some("NEXT".into()),
        );
        assert_eq!(radio.title, "Radio");
        assert_eq!(radio.description, "1 tracks");
        assert_eq!(radio.continuation.as_deref(), Some("NEXT"));
        assert!(radio.cover.is_some());
    }
}
