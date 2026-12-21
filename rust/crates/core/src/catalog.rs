use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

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
    Card, CardKind, DetailPage, GenreItem, GenrePage, GenreSection, HomeFeed, HomeSection, LyricsData, SearchResults, SearchSuggestion, Track,
};
use crate::yt_tv::{self, TvPlayerJs};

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
        let hl = language_code
            .split(['-', '_'])
            .next()
            .unwrap_or(language_code)
            .to_ascii_lowercase();
        let gl = country_code.to_ascii_uppercase();
        let language = language_code.parse::<Language>().unwrap_or(Language::Ru);
        let country = country_code.parse::<Country>().unwrap_or(Country::Ru);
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

    /// Use the app's configured HTTP client (proxy settings) for YouTube TV playback requests.
    pub fn set_http_client(&mut self, client: reqwest::Client) {
        self.http = client;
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

    async fn resolve_stream_tv(&self, video_id: &str) -> Result<String> {
        let token = self
            .rp
            .user_auth_access_token()
            .await
            .map_err(|e| anyhow!("YouTube login token unavailable: {e}"))?;
        let player = self.tv_player().await?;
        yt_tv::resolve_stream(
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
        let player = self
            .rp
            .query()
            .player(video_id)
            .await
            .map_err(|e| anyhow!("Не удалось получить субтитры: {e}"))?;
        let lang = preferred_lang.trim().to_lowercase();
        let matches_lang = |candidate: &str| {
            if lang.is_empty() {
                return false;
            }
            let c = candidate.to_lowercase();
            c == lang || c.starts_with(&format!("{lang}-")) || c.starts_with(&format!("{lang}_"))
        };
        let selected = player
            .subtitles
            .iter()
            .find(|s| matches_lang(&s.lang) && !s.auto_generated)
            .or_else(|| player.subtitles.iter().find(|s| matches_lang(&s.lang)))
            .or_else(|| player.subtitles.iter().find(|s| !s.auto_generated))
            .or_else(|| player.subtitles.first());
        Ok(selected.map(|s| s.url.clone()))
    }

    pub async fn home(&self) -> Result<HomeFeed> {
        self.home_with_preferences(&self.chart_key, self.home_limit).await
    }

    /// Loads the home feed using explicit `chart_key` (`"ZZ"` = Global) and
    /// section `home_limit` values without mutating the catalog.
    pub async fn home_with_preferences(&self, chart_key: &str, home_limit: u32) -> Result<HomeFeed> {
        let rp = &self.rp;
        // Signed-in Home: pull the user's own YouTube Music data (history, likes, saved
        // albums/artists/playlists) so recommendations/listen-again reflect the actual account.
        let auth_query = self.rp.query();
        // YouTube Music user data (history/liked/saved) is a WEB_REMIX endpoint that
        // requires browser cookie auth. TV OAuth tokens are only valid for TV/account APIs.
        let authenticated = auth_query.auth_enabled(ClientType::Desktop)
            || auth_query.auth_enabled(ClientType::DesktopMusic);
        if authenticated {
            // make sure every user-data call below uses the cookie session
        }
        let mut personal_sections: Vec<HomeSection> = Vec::new();
        let mut personal_picks: Vec<Card> = Vec::new();
        if authenticated {
            let qh = self.rp.query().authenticated();
            let ql = self.rp.query().authenticated();
            let qa = self.rp.query().authenticated();
            let qr = self.rp.query().authenticated();
            let qp = self.rp.query().authenticated();
            let (hist_res, liked_res, albums_res, artists_res, playlists_res) = tokio::join!(
                qh.music_history(),
                ql.music_liked_tracks(),
                qa.music_saved_albums(),
                qr.music_saved_artists(),
                qp.music_saved_playlists()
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
            if let Ok(p) = albums_res {
                let cards: Vec<Card> = p.items.iter().take(18).map(album_card).collect();
                if !cards.is_empty() {
                    personal_sections.push(HomeSection { title: "Your albums".into(), cards });
                }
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
        let chart_country = chart_country_for_key(chart_key, self.country);
        let charts_fut = async {
            match rp.query().music_charts(Some(chart_country)).await {
                Ok(c) => Ok(c),
                Err(_) => rp.query().music_charts(None).await,
            }
        };
        let q_albums = self.rp.query();
        let q_videos = self.rp.query();
        let (charts_res, albums_res, videos_res) = tokio::join!(
            charts_fut,
            q_albums.music_new_albums(),
            q_videos.music_new_videos()
        );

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
        let mut sections: Vec<HomeSection> = Vec::new();

        if let Some(charts) = &charts {
            let picks = if charts.trending_tracks.is_empty() {
                &charts.top_tracks
            } else {
                &charts.trending_tracks
            };
            quick_picks = picks.iter().take(8).map(|t| card_from_track(track_from_item(t))).collect();

            if !charts.top_tracks.is_empty() {
                sections.push(HomeSection {
                    title: "Top tracks".into(),
                    cards: charts.top_tracks.iter().take(18).map(track_card).collect(),
                });
            }
            if !charts.artists.is_empty() {
                sections.push(HomeSection {
                    title: "Popular artists".into(),
                    cards: charts.artists.iter().take(16).map(artist_card).collect(),
                });
            }
            if !charts.playlists.is_empty() {
                sections.push(HomeSection {
                    title: "Top playlists".into(),
                    cards: charts.playlists.iter().take(16).map(playlist_card).collect(),
                });
            }
        }

        if let Some(albums) = &albums {
            if !albums.is_empty() {
                sections.push(HomeSection {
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
                sections.push(HomeSection {
            title: "New videos".into(),
                    cards: videos.iter().take(18).map(track_card).collect(),
                });
            }
        }

        if !personal_sections.is_empty() {
            personal_sections.append(&mut sections);
            sections = personal_sections;
        }
        if !personal_picks.is_empty() {
            quick_picks = personal_picks;
        }
        if sections.is_empty() {
            return Err(anyhow!("Не удалось загрузить главную страницу: {}", errors.join("; ")));
        }
        sections.truncate(normalize_home_limit(home_limit) as usize);

        Ok(HomeFeed { quick_picks, sections })
    }

    pub async fn search(&self, query: &str) -> Result<Vec<Card>> {
        let res = self.rp.query().music_search_tracks(query).await.map_err(|e| anyhow!("{e}"))?;
        Ok(res.items.items.iter().take(24).map(track_card).collect())
    }

    pub async fn search_all(&self, query: &str) -> Result<SearchResults> {
        let q_tracks = self.rp.query();
        let q_albums = self.rp.query();
        let q_artists = self.rp.query();
        let q_playlists = self.rp.query();
        let q_videos = self.rp.query();
        let (tracks_res, albums_res, artists_res, playlists_res, videos_res) = tokio::join!(
            q_tracks.music_search_tracks(query),
            q_albums.music_search_albums(query),
            q_artists.music_search_artists(query),
            q_playlists.music_search_playlists(query, false),
            q_videos.music_search_videos(query),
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
        Ok(out)
    }

    /// Resolve a free-form artist name (from a track row) to an artist card via search.
    pub async fn find_artist(&self, name: &str) -> Result<Option<Card>> {
        let query = name.trim();
        if query.is_empty() {
            return Ok(None);
        }
        let r = self.rp.query().music_search_artists(query).await.map_err(|e| anyhow!("{e}"))?;
        let cards: Vec<Card> = r.items.items.iter().map(artist_card).collect();
        let needle = query.to_lowercase();
        Ok(cards
            .iter()
            .find(|c| c.title.to_lowercase() == needle)
            .or_else(|| cards.first())
            .cloned())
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
        let items = self.rp.query().music_genres().await.map_err(|e| anyhow!("{e}"))?;
        Ok(items
            .into_iter()
            .map(|g| GenreItem {
                id: g.id,
                name: g.name,
                is_mood: g.is_mood,
                color: g.color,
            })
            .collect())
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
        let client = reqwest::Client::builder()
            .user_agent("Mozilla/5.0 (SMART-TV; Linux; Tizen 5.0) AppleWebKit/538.1 (KHTML, like Gecko) Version/5.0 NativeTVAds Safari/538.1")
            .build()?;
        let body = serde_json::json!({
            "context": { "client": {
                "clientName": "TVHTML5_SIMPLY_EMBEDDED_PLAYER",
                "clientVersion": "2.0", "hl": "en", "gl": "US"
            }}
        });
        let value: serde_json::Value = client
            .post("https://www.youtube.com/youtubei/v1/account/accounts_list?prettyPrint=false")
            .bearer_auth(token)
            .header("X-Goog-Api-Format-Version", "2")
            .header("Origin", "https://www.youtube.com")
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow!("{e}"))?
            .error_for_status()
            .map_err(|e| anyhow!("{e}"))?
            .json()
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let account = value
            .pointer("/contents/0/accountSectionListRenderer/contents/0/accountItemSectionRenderer/contents/0/accountItem")
            .ok_or_else(|| anyhow!("account profile missing in response"))?;
        let name = account
            .pointer("/accountName/runs/0/text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() {
            return Err(anyhow!("account name missing in response"));
        }
        let thumb = account
            .pointer("/accountPhoto/thumbnails")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.iter().find_map(|t| t.get("url").and_then(|u| u.as_str()).map(str::to_string)));
        Ok((name, thumb))
    }

    /// Read the signed-in account header using web cookies (used by browser login,
    /// where TV OAuth profile API is unavailable).
    pub async fn account_profile_cookie(&self, cookie: &str) -> Result<(String, Option<String>)> {
        if cookie.trim().is_empty() {
            return Err(anyhow!("no browser cookie"));
        }
        let body = serde_json::json!({
            "context": { "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": "1.20241211.14.00",
                "hl": &self.hl,
                "gl": &self.gl
            }}
        });
        let value: serde_json::Value = self
            .http
            .post("https://music.youtube.com/youtubei/v1/account/account_menu?prettyPrint=false")
            .header("Cookie", cookie)
            .header("Origin", "https://music.youtube.com")
            .header("Referer", "https://music.youtube.com/")
            .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
            .header("X-Goog-Api-Format-Version", "2")
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow!("account menu request: {e}"))?
            .error_for_status()
            .map_err(|e| anyhow!("account menu status: {e}"))?
            .json()
            .await
            .map_err(|e| anyhow!("account menu json: {e}"))?;
        fn find_key<'a>(v: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
            match v {
                serde_json::Value::Object(m) => {
                    if let Some(x) = m.get(key) {
                        return Some(x);
                    }
                    m.values().find_map(|x| find_key(x, key))
                }
                serde_json::Value::Array(a) => a.iter().find_map(|x| find_key(x, key)),
                _ => None,
            }
        }
        let name = find_key(&value, "accountName")
            .and_then(|n| {
                n.pointer("/runs/0/text")
                    .or_else(|| n.get("simpleText"))
                    .and_then(|s| s.as_str())
            })
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() {
            return Err(anyhow!("account name missing in cookie account response"));
        }
        let header = find_key(&value, "activeAccountHeaderRenderer");
        let thumb = header
            .and_then(|h| h.pointer("/accountPhoto/thumbnails"))
            .and_then(|v| v.as_array())
            .and_then(|a| a.iter().rev().find_map(|t| t.get("url").and_then(|u| u.as_str()).map(str::to_string)));
        Ok((name, thumb))
    }

    pub async fn auth_logout(&self) -> Result<()> {
        self.rp.user_auth_logout().await.map_err(|e| anyhow!("{e}"))
    }

    /// Apply a manually pasted YouTube Music cookie header to the live catalog client.
    pub async fn set_auth_cookie(&self, cookie: &str) -> Result<()> {
        self.rp
            .user_auth_set_cookie(cookie)
            .await
            .map_err(|e| anyhow!("{e}"))
    }

    pub async fn liked_remote(&self) -> Result<Vec<Track>> {
        let playlist = self
            .rp
            .query()
            .authenticated()
            .music_liked_tracks()
            .await
            .map_err(|e| anyhow!("{e}"))?;
        Ok(playlist.tracks.items.iter().map(track_from_item).collect())
    }

    pub async fn saved_tracks(&self) -> Result<Vec<Track>> {
        let p = self.rp.query().authenticated().music_saved_tracks().await.map_err(|e| anyhow!("{e}"))?;
        Ok(p.items.iter().map(track_from_item).collect())
    }

    pub async fn saved_albums(&self) -> Result<Vec<Card>> {
        let p = self.rp.query().authenticated().music_saved_albums().await.map_err(|e| anyhow!("{e}"))?;
        Ok(p.items.iter().map(album_card).collect())
    }

    pub async fn saved_artists(&self) -> Result<Vec<Card>> {
        let p = self.rp.query().authenticated().music_saved_artists().await.map_err(|e| anyhow!("{e}"))?;
        Ok(p.items.iter().map(artist_card).collect())
    }

    pub async fn saved_playlists(&self) -> Result<Vec<Card>> {
        let p = self.rp.query().authenticated().music_saved_playlists().await.map_err(|e| anyhow!("{e}"))?;
        Ok(p.items.iter().map(playlist_card).collect())
    }

    pub async fn history_tracks(&self) -> Result<Vec<Track>> {
        let p = self.rp.query().authenticated().music_history().await.map_err(|e| anyhow!("{e}"))?;
        Ok(p.items.iter().map(|h| track_from_item(&h.item)).collect())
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
            duration_secs,
            thumbnail: pick_thumbnail(&d.thumbnail),
        })
    }

    pub async fn resolve_stream(&self, video_id: &str, quality: &str) -> Result<String> {
        let tv_err = match self.resolve_stream_tv(video_id).await {
            Ok(url) => return Ok(url),
            Err(e) => e,
        };
        let preferred = if quality == "high" {
            StreamFilter::new().audio_max_bitrate(320_000)
        } else if quality == "low" {
            StreamFilter::new().audio_max_bitrate(128_000).audio_formats(vec![AudioFormat::M4a])
        } else {
            StreamFilter::new().audio_max_bitrate(192_000).audio_formats(vec![AudioFormat::M4a])
        };
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 0..3u64 {
            match self.rp.query().player(video_id).await {
                Ok(player) => {
                    if let Some(stream) = player.select_audio_stream(&preferred) {
                        return Ok(stream.url.clone());
                    }
                    let m4a = StreamFilter::new()
                        .audio_max_bitrate(192_000)
                        .audio_formats(vec![AudioFormat::M4a]);
                    if let Some(stream) = player.select_audio_stream(&m4a) {
                        return Ok(stream.url.clone());
                    }
                    let any = StreamFilter::new()
                        .audio_max_bitrate(256_000)
                        .audio_formats(vec![AudioFormat::M4a, AudioFormat::Webm]);
                    if let Some(stream) = player.select_audio_stream(&any) {
                        return Ok(stream.url.clone());
                    }
                    if let Some(stream) = player.audio_streams.iter().max_by_key(|s| s.bitrate) {
                        return Ok(stream.url.clone());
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
        Err(match last_err {
            Some(e) => anyhow!("TV player failed: {tv_err:#}; legacy player failed: {e:#}"),
            None => tv_err,
        })
    }

    pub async fn album_details(&self, album_id: &str) -> Result<DetailPage> {
        let album = self.rp.query().music_album(album_id).await.map_err(|e| anyhow!("{e}"))?;
        let tracks: Vec<Track> = album.tracks.iter().map(track_from_item).collect();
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
        Ok(DetailPage {
            kind: CardKind::Album,
            id: album.id.clone(),
            title: album.name.clone(),
            subtitle: if artists.is_empty() { "Album".into() } else { artists },
            description: meta,
            cover: pick_thumbnail(&album.cover),
            tracks,
            sections,
        })
    }

    pub async fn playlist_details(&self, playlist_id: &str) -> Result<DetailPage> {
        let playlist = self.rp.query().music_playlist(playlist_id).await.map_err(|e| anyhow!("{e}"))?;
        let tracks: Vec<Track> = playlist.tracks.items.iter().map(track_from_item).collect();
        let mut sections = Vec::new();
        let related: Vec<Card> = playlist.related_playlists.items.iter()
            .filter(|p| p.id != playlist.id)
            .take(18)
            .map(playlist_card)
            .collect();
        if !related.is_empty() {
            sections.push(HomeSection { title: "Related playlists".into(), cards: related });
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
        Ok(DetailPage {
            kind: CardKind::Playlist,
            id: playlist.id.clone(),
            title: playlist.name.clone(),
            subtitle,
            description: description_parts.join("\n"),
            cover: pick_thumbnail(&playlist.thumbnail),
            tracks,
            sections,
        })
    }

    pub async fn artist_details(&self, artist_id: &str) -> Result<DetailPage> {
        let artist = self.rp.query().music_artist(artist_id, false).await.map_err(|e| anyhow!("{e}"))?;
        let tracks: Vec<Track> = artist.tracks.iter().map(track_from_item).collect();
        let subtitle = match artist.subscriber_count {
            Some(n) if n > 0 => format!("{} subscribers", compact_number(n)),
            _ => "Artist".into(),
        };
        let mut sections = Vec::new();
        let albums: Vec<Card> = artist.albums.iter().map(album_card).collect();
        if !albums.is_empty() {
        sections.push(HomeSection { title: "Albums".into(), cards: albums });
        }
        let playlists: Vec<Card> = artist.playlists.iter().map(playlist_card).collect();
        if !playlists.is_empty() {
        sections.push(HomeSection { title: "Playlists".into(), cards: playlists });
        }
        let similar: Vec<Card> = artist.similar_artists.iter().filter(|a| a.id != artist.id).map(artist_card).collect();
        if !similar.is_empty() {
        sections.push(HomeSection { title: "Similar artists".into(), cards: similar });
        }
        Ok(DetailPage {
            kind: CardKind::Artist,
            id: artist.id.clone(),
            title: artist.name.clone(),
            subtitle,
            description: artist.description.unwrap_or_default(),
            cover: pick_thumbnail(&artist.header_image),
            tracks,
            sections,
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

    pub async fn artist_tracks(&self, artist_id: &str) -> Result<Vec<Track>> {
        Ok(self.artist_details(artist_id).await?.tracks)
    }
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

fn track_from_item(item: &TrackItem) -> Track {
    let artists = item.artists.iter().map(|a| a.name.as_str()).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", ");
    Track {
        id: item.id.clone(),
        title: item.name.clone(),
        artists,
        album: item.album.as_ref().map(|a| a.name.clone()),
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
    }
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
    fn track_subtitle_for_test() {
        let t = Track {
            id: "id".into(),
            title: "Title".into(),
            artists: "Artist".into(),
            album: None,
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
    fn playlist_labels_never_call_a_playlist_an_album() {
        assert_eq!(playlist_subtitle(None), "Playlist");
        assert_eq!(playlist_subtitle(Some("  ")), "Playlist");
        assert_eq!(playlist_subtitle(Some("Channel Name")), "Channel Name");
        assert_ne!(playlist_subtitle(None), "Album");
        assert_eq!(album_type_label(AlbumType::Ep), "EP");
        assert_eq!(album_type_label(AlbumType::Single), "Single");
    }
}
