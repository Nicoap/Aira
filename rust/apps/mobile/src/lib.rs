use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use aira_core::models::{DetailPage, DownloadRecord, ExploreFeed, FollowedArtist, GenreItem, GenrePage, LyricsData, LocalPlaylistSummary, PlaybackQueueState, SearchResults, SearchSuggestion};
use aira_core::settings::{AudioQuality, BackgroundFit, CustomThemePreset, LyricsProvider, RepeatMode, ThemeMode, WallpaperMediaKind};
use aira_core::{LyricLine, LyricsDocument, LyricsProviderId, LyricsService};
use aira_core::theme::{Rgba, Theme as CoreTheme, ThemeInput};
use aira_core::{AppSettings, Card, CardKind, Catalog, HomeFeed, HomeSection, LikeStatus, Store, Track};
use reqwest::Client;
use slint::{ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};

mod audio;
mod ejs_bridge;
mod platform;

// Skia's static C++ archive references libc++'s std::__ndk1::__hash_memory, which is not
// exported by the NDK r28 libc++_shared.so. Provide a stable FNV-1a implementation so the
// shared object resolves at dlopen time on Android.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn _ZNSt6__ndk113__hash_memoryEPKvm(data: *const u8, len: usize) -> usize {
    let bytes = if data.is_null() || len == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(data, len) } };
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash as usize
}

slint::include_modules!();

enum Event {
    Home(Result<HomeFeed, String>),
    HomeMore(Result<HomeFeed, String>),
    Search(Result<SearchResults, String>),
    Detail(Result<DetailPage, String>),
    Cover(String, Vec<u8>, u32, u32),
    Audio(u64, bool, Result<(), String>),
    Preloaded(String, Result<String, String>),
    Explore(Result<(ExploreFeed, Vec<GenreItem>), String>),
    Genre(Result<GenrePage, String>),
    Lyrics(String, Result<LyricsData, String>),
    TimedLyrics(String, String, Result<LyricsDocument, String>),
    Downloaded(Result<DownloadRecord, String>),
    Radio(u64, Result<Vec<Track>, String>),
    LoginCode(u64, String, String),
    LoginDone(u64, Result<(String, Option<String>), String>),
    CookieLogin(String, Result<(String, Option<String>), String>),
    Wallpaper(String, Vec<u8>, u32, u32),
    Suggestions(String, Result<SearchSuggestion, String>),
    QueueExtend(u64, Result<Vec<Track>, String>),
}

struct CachedStream {
    url: String,
    fetched_at: Instant,
}

const STREAM_CACHE_TTL: Duration = Duration::from_secs(20 * 60);

struct State {
    store: Store,
    catalog: Arc<Catalog>,
    runtime: tokio::runtime::Runtime,
    client: Client,
    tx: Sender<Event>,
    settings: AppSettings,
    audio: audio::Audio,
    images: std::collections::HashMap<String, Image>,
    requested: HashSet<String>,
    quick: Vec<Card>,
    shelves: Vec<HomeSection>,
    search: Vec<Card>,
    search_tab: String,
    search_tracks: Vec<Card>,
    search_videos: Vec<Card>,
    search_albums: Vec<Card>,
    search_artists: Vec<Card>,
    search_playlists: Vec<Card>,
    liked: Vec<Card>,
    recent: Vec<Card>,
    disliked: Vec<Card>,
    most_played: Vec<Card>,
    library_filter: String,
    suggestions: Vec<String>,
    suggestion_pending: Option<(String, Instant)>,
    search_query: String,
    followed: Vec<Card>,
    saved_albums: Vec<Card>,
    saved_playlists: Vec<Card>,
    detail: Vec<Card>,
    detail_title: String,
    detail_subtitle: String,
    detail_kind: String,
    detail_id: String,
    detail_cover: Option<String>,
    detail_description: String,
    detail_rename: String,
    detail_following: bool,
    detail_saved: bool,
    detail_loaded: bool,
    home_ready: bool,
    home_continuation: Option<String>,
    home_more_loading: bool,
    data_dir: std::path::PathBuf,
    genres: Vec<GenreItem>,
    explore_shelves: Vec<HomeSection>,
    explore_loaded: bool,
    local_playlists: Vec<LocalPlaylistSummary>,
    downloads: Vec<Card>,
    library_tab: String,
    playlist_name: String,
    wave_tracks: Vec<Card>,
    wave_artists: Vec<Card>,
    wave_albums: Vec<Card>,
    wave_stats: String,
    disliked_current: bool,
    downloaded_current: bool,
    now_panel: String,
    lyrics_text: String,
    lyrics_loading: bool,
    lyrics_fullscreen: bool,
    lyrics_lines: Vec<LyricLine>,
    lyrics_timed: bool,
    lyrics_active: i32,
    onboarding: bool,
    onboarding_page: i32,
    account_logged_in: bool,
    account_name: String,
    account_thumb: String,
    login_busy: bool,
    login_code: String,
    login_url: String,
    login_status: String,
    login_seq: u64,
    wallpaper_image: Option<Image>,
    wallpaper_loaded_path: String,
    theme_preset_name: String,
    context_open: bool,
    context_track: Option<Track>,
    context_tracks: Vec<Track>,
    context_track_index: usize,
    context_list: String,
    media_rx: mpsc::Receiver<String>,
    media_last_sec: i64,
    return_page: String,
    page: String,
    queue_cards: Vec<Card>,
    queue: Vec<Track>,
    queue_index: Option<usize>,
    current: Option<Track>,
    playing: bool,
    play_loading: bool,
    shuffle: bool,
    repeat: String,
    liked_current: bool,
    position: f32,
    position_secs: f64,
    duration_secs: f64,
    track_started: Option<std::time::Instant>,
    play_seq: u64,
    stream_cache: HashMap<String, CachedStream>,
    resolving: HashSet<String>,
    track_loaded: bool,
    pending_start_secs: f64,
    last_persist_at: Option<std::time::Instant>,
}

fn rgb(c: Rgba) -> slint::Color { slint::Color::from_argb_u8(c.a, c.r, c.g, c.b) }
fn argb_i32(c: Rgba) -> i32 { (((c.a as u32) << 24) | ((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32) as i32 }
fn core_theme(settings: &AppSettings) -> CoreTheme {
    let a = &settings.appearance;
    CoreTheme::derive_with_overrides(&ThemeInput {
        mode: a.theme_mode, primary: a.primary_color.clone(), background: a.background_color.clone(),
        surface: a.surface_color.clone(), text: a.text_color.clone(), secondary_text: a.secondary_text_color.clone(),
    }, &a.theme_overrides)
}

fn apply_theme(ui: &MobileWindow, settings: &AppSettings) {
    let theme = core_theme(settings);
    let c = &theme.colors;
    let t = ui.global::<Theme>();
    t.set_background(rgb(c.background)); t.set_surface(rgb(c.surface)); t.set_player_panel(rgb(c.player_panel));
    t.set_surface_variant(rgb(c.surface_variant)); t.set_surface_bright(rgb(c.surface_bright)); t.set_surface_dim(rgb(c.surface_dim));
    t.set_surface_container_lowest(rgb(c.surface_container_lowest)); t.set_surface_container_low(rgb(c.surface_container_low));
    t.set_surface_container(rgb(c.surface_container)); t.set_surface_container_high(rgb(c.surface_container_high));
    t.set_surface_container_highest(rgb(c.surface_container_highest)); t.set_surface_tint(rgb(c.surface_tint));
    t.set_primary(rgb(c.primary)); t.set_on_primary(rgb(c.on_primary)); t.set_primary_container(rgb(c.primary_container));
    t.set_on_primary_container(rgb(c.on_primary_container)); t.set_secondary(rgb(c.secondary)); t.set_on_secondary(rgb(c.on_secondary));
    t.set_secondary_container(rgb(c.secondary_container)); t.set_on_secondary_container(rgb(c.on_secondary_container));
    t.set_tertiary(rgb(c.tertiary)); t.set_on_tertiary(rgb(c.on_tertiary)); t.set_tertiary_container(rgb(c.tertiary_container));
    t.set_on_tertiary_container(rgb(c.on_tertiary_container)); t.set_text(rgb(c.on_background)); t.set_on_background(rgb(c.on_background));
    t.set_on_surface(rgb(c.on_surface)); t.set_on_surface_variant(rgb(c.on_surface_variant)); t.set_outline(rgb(c.outline));
    t.set_outline_variant(rgb(c.outline_variant)); t.set_error(rgb(c.error)); t.set_on_error(rgb(c.on_error));
    t.set_error_container(rgb(c.error_container)); t.set_on_error_container(rgb(c.on_error_container));
    t.set_inverse_surface(rgb(c.inverse_surface)); t.set_inverse_on_surface(rgb(c.inverse_on_surface)); t.set_inverse_primary(rgb(c.inverse_primary));
    crate::ejs_bridge::media_theme(argb_i32(c.primary), argb_i32(c.background), argb_i32(c.on_background), argb_i32(c.surface_container_high));
    let preset_id = settings.appearance.theme_active_preset.strip_prefix("builtin:").unwrap_or("graphite");
    let preset_id = if matches!(preset_id, "graphite" | "midnight" | "nord" | "sepia" | "paper") { preset_id } else { "graphite" };
    crate::ejs_bridge::launcher_theme(preset_id);
    crate::ejs_bridge::audio_speed(settings.playback.playback_speed);
    crate::ejs_bridge::audio_normalize(settings.playback.normalize_volume);
    crate::ejs_bridge::audio_equalizer(settings.equalizer.enabled, &settings.equalizer.band_amps);
    crate::ejs_bridge::audio_preamp(settings.equalizer.preamp);
    crate::ejs_bridge::audio_pitch(settings.playback.pitch_semitones as f32);
    crate::ejs_bridge::audio_volume(settings.playback.player_volume as f32);
    let _ = theme.dark;
}

fn format_secs(s: f64) -> String { let s = s.max(0.0) as u32; format!("{}:{:02}", s / 60, s % 60) }
fn quality_label(q: AudioQuality) -> String { match q { AudioQuality::Low => tr("Low", "Низкое"), AudioQuality::Medium => tr("Medium", "Среднее"), AudioQuality::High => tr("High", "Высокое") } }
fn sleep_label(minutes: u32) -> String { if minutes == 0 { tr("Off", "Выкл.") } else { format!("{} {}", minutes, tr("min", "мин")) } }
const CUSTOM_ACCENTS: [(&str, &str); 8] = [
    ("Rose", "#FDC5E2"), ("Blue", "#4C8DFF"), ("Cyan", "#88C0D0"), ("Amber", "#B5651D"),
    ("Green", "#2D6A4F"), ("Violet", "#B388FF"), ("Red", "#FF6B6B"), ("Orange", "#F5A623"),
];
fn accent_key(hex: &str) -> &'static str {
    let h = hex.trim().trim_start_matches('#').to_ascii_uppercase();
    CUSTOM_ACCENTS.iter().find(|(_, v)| v.trim_start_matches('#') == h).map(|(n, _)| *n).unwrap_or("Default")
}
fn accent_label(hex: &str) -> String {
    let name = accent_key(hex);
    match name { "Default" => tr("Default", "По умолчанию"), "Rose" => tr("Rose", "Розовый"), "Blue" => tr("Blue", "Синий"), "Teal" => tr("Teal", "Бирюзовый"), "Amber" => tr("Amber", "Янтарный"), "Green" => tr("Green", "Зелёный"), "Violet" => tr("Violet", "Фиолетовый"), "Red" => tr("Red", "Красный"), "Orange" => tr("Orange", "Оранжевый"), other => other.to_string() }
}
fn speed_label(speed: f32) -> String { format!("{:.2}", speed).trim_end_matches('0').trim_end_matches('.').to_string() + "x" }
static RUSSIAN: AtomicBool = AtomicBool::new(false);
fn tr(en: &str, ru: &str) -> String { if RUSSIAN.load(Ordering::Relaxed) { ru.to_string() } else { en.to_string() } }
fn localize_title(title: &str) -> String {
    if !RUSSIAN.load(Ordering::Relaxed) { return title.to_string(); }
    match title.trim() {
        "Jump back in" => "Вернуться к музыке".to_string(),
        "Listen again" => "Послушать снова".to_string(),
        "Made for you" => "Сделано для тебя".to_string(),
        "Quick picks" => "Быстрый выбор".to_string(),
        "Mixed for you" => "Микс для тебя".to_string(),
        "Forgotten favorites" => "Забытые хиты".to_string(),
        "Rewind" => "Ревью".to_string(),
        "Replay" => "Повторить".to_string(),
        "New releases" => "Новинки".to_string(),
        "Trending" => "В тренде".to_string(),
        "Charts" => "Чарты".to_string(),
        "Mood & genres" => "Настроение и жанры".to_string(),
        "Energy boosters" => "Заряд энергии".to_string(),
        "Focus" => "Для фокуса".to_string(),
        "Chill" => "Расслабься".to_string(),
        "Party" => "Вечеринка".to_string(),
        "Workout" => "Тренировка".to_string(),
        "Commute" => "В дорогу".to_string(),
        "Feel good" => "Хорошее настроение".to_string(),
        "Popular now" => "Сейчас популярно".to_string(),
        "Recommended for you" => "Рекомендуем".to_string(),
        "Your favorites" => "Твои любимые".to_string(),
        "Because you liked" => "Потому что тебе понравилось".to_string(),
        "Artists you follow" => "Ты подписан на артистов".to_string(),
        "Albums in your library" => "Альбомы из твоей медиатеки".to_string(),
        other => other.to_string(),
    }
}
fn apply_language(locale: &str) {
    let catalog = if locale.trim_start().to_ascii_lowercase().starts_with("ru") { "ru" } else { "en" };
    RUSSIAN.store(catalog == "ru", Ordering::Relaxed);
    if let Err(e) = slint::select_bundled_translation(catalog) {
        platform::log(&format!("translation {catalog}: {e}"));
    }
}
fn current_language_code(settings: &AppSettings) -> &'static str {
    if settings.content.language.trim_start().to_ascii_lowercase().starts_with("ru") { "ru" } else { "en" }
}
fn apply_builtin_to_settings(s: &mut State, id: &str) -> bool {
    let Some(input) = aira_core::theme::builtin_preset_input(id) else { return false; };
    let a = &mut s.settings.appearance;
    a.theme_mode = input.mode;
    a.primary_color = input.primary;
    a.background_color = input.background;
    a.surface_color = input.surface;
    a.text_color = input.text;
    a.secondary_text_color = input.secondary_text;
    a.theme_overrides.clear();
    a.theme_active_preset = format!("builtin:{id}");
    true
}
fn surface_for_bg(bg: &str) -> (&'static str, ThemeMode, &'static str) {
    match bg.trim().to_ascii_lowercase().as_str() {
        "#0f0e27" => ("#06050f", ThemeMode::Dark, "#f2f2f2"),
        "#0a1020" => ("#121a2e", ThemeMode::Dark, "#e8eef9"),
        "#2e3440" => ("#3b4252", ThemeMode::Dark, "#eceff4"),
        "#141418" => ("#1f1f24", ThemeMode::Dark, "#f2f2f2"),
        "#1c1917" => ("#292524", ThemeMode::Dark, "#f5f0ea"),
        "#f4ecd8" => ("#ebe0c7", ThemeMode::Light, "#3b2f2f"),
        "#fafaf7" => ("#f1f1ec", ThemeMode::Light, "#1f1f1f"),
        "#eef2f7" => ("#dde5ef", ThemeMode::Light, "#1f1f1f"),
        _ => ("#121216", ThemeMode::Dark, "#f2f2f2"),
    }
}
fn spawn_wallpaper(s: &mut State, path: &str) {
    let path = path.trim().to_string();
    if path.is_empty() { s.wallpaper_image = None; s.wallpaper_loaded_path.clear(); return; }
    if s.wallpaper_loaded_path == path && s.wallpaper_image.is_some() { return; }
    if !std::path::Path::new(&path).exists() { s.wallpaper_image = None; return; }
    s.wallpaper_loaded_path = path.clone();
    let tx = s.tx.clone(); let runtime = &s.runtime; let path_for_task = path.clone();
    let blur = s.settings.appearance.background_blur.clamp(0.0, 40.0);
    let mirror_x = s.settings.appearance.background_mirror_x;
    runtime.spawn(async move {
        let res = tokio::task::spawn_blocking(move || {
            let bytes = std::fs::read(&path_for_task)?;
            let img = image::load_from_memory(&bytes)?;
            let mut rgba = img.thumbnail(1400, 1400).to_rgba8();
            if mirror_x { rgba = image::imageops::flip_horizontal(&rgba); }
            if blur > 0.5 { rgba = image::imageops::blur(&rgba, (blur * 0.9).clamp(0.5, 30.0)); }
            let (w, h) = rgba.dimensions();
            Ok::<_, anyhow::Error>((rgba.into_raw(), w, h))
        }).await.unwrap_or_else(|_| Err(anyhow::anyhow!("wallpaper task failed")));
        if let Ok((raw, w, h)) = res { let _ = tx.send(Event::Wallpaper(path, raw, w, h)); }
    });
}
fn now_epoch() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }
fn genre_items(genres: &[GenreItem]) -> ModelRc<MobileCard> {
    ModelRc::new(VecModel::from(genres.iter().map(|g| MobileCard {
        id: g.id.clone().into(), kind: "genre".into(), title: g.name.clone().into(), subtitle: String::new().into(),
        cover: Default::default(), round: false,
    }).collect::<Vec<_>>()))
}
fn local_playlist_items(s: &State) -> ModelRc<MobileCard> {
    let q = s.library_filter.trim().to_lowercase();
    ModelRc::new(VecModel::from(s.local_playlists.iter().filter(|p| q.is_empty() || p.name.to_lowercase().contains(&q)).map(|p| MobileCard {
        id: p.id.to_string().into(), kind: "local".into(), title: p.name.clone().into(),
        subtitle: format!("{} {}", p.track_count, tr("tracks", "треков")).into(),
        cover: p.thumbnail.as_ref().and_then(|u| s.images.get(u)).cloned().unwrap_or_default(), round: false,
    }).collect::<Vec<_>>()))
}
fn shelves_model(shelves: &[HomeSection], s: &State) -> ModelRc<MobileShelf> {
    ModelRc::new(VecModel::from(shelves.iter().filter(|sh| !sh.cards.is_empty()).map(|sh| MobileShelf {
        title: localize_title(&sh.title).into(),
        items: ModelRc::new(VecModel::from(sh.cards.iter().map(|c| card_item(c, s)).collect::<Vec<_>>())),
    }).collect::<Vec<_>>()))
}

fn card_item(card: &Card, state: &State) -> MobileCard {
    let cover = card.thumbnail.as_ref().and_then(|url| state.images.get(url)).cloned().unwrap_or_default();
    MobileCard {
        id: card.id.clone().into(), kind: card.kind.as_str().into(), title: card.title.clone().into(),
        subtitle: card.subtitle.clone().into(), cover, round: card.round || card.kind == CardKind::Artist,
    }
}
fn card_items(cards: &[Card], state: &State) -> ModelRc<MobileCard> {
    ModelRc::new(VecModel::from(cards.iter().map(|c| card_item(c, state)).collect::<Vec<_>>()))
}
fn filtered_card_items(cards: &[Card], state: &State) -> ModelRc<MobileCard> {
    let q = state.library_filter.trim().to_lowercase();
    if q.is_empty() { return card_items(cards, state); }
    ModelRc::new(VecModel::from(cards.iter().filter(|c| c.title.to_lowercase().contains(&q) || c.subtitle.to_lowercase().contains(&q)).map(|c| card_item(c, state)).collect::<Vec<_>>()))
}

fn push_media_notification(s: &State) {
    let dur = if s.duration_secs > 0.0 { s.duration_secs } else { s.current.as_ref().and_then(|t| t.duration_secs).map(|d| d as f64).unwrap_or(0.0) };
    if let Some(track) = &s.current {
        let rating = s.store.rating_of(&track.id);
        crate::ejs_bridge::media_update(
            true, &track.title, &track.artists, track.thumbnail.as_deref().unwrap_or(""),
            s.playing, rating == LikeStatus::Like, rating == LikeStatus::Dislike,
            s.shuffle, &s.repeat, s.settings.appearance.background_image.trim(),
            (s.position_secs * 1000.0) as i64, (dur * 1000.0) as i64,
        );
    } else {
        crate::ejs_bridge::media_update(false, "", "", "", false, false, false, false, "off", "", 0, 0);
    }
}

fn refresh_ui(ui: &MobileWindow, s: &State) {
    ui.set_page(s.page.clone().into());
    ui.set_onboarding(s.onboarding);
    ui.set_onboarding_page(s.onboarding_page);
    let lang = current_language_code(&s.settings);
    ui.set_app_language(lang.into());
    ui.set_language_label((if lang == "ru" { "Русский" } else { "English" }).into());
    ui.set_home_ready(s.home_ready);
    ui.set_home_more(s.home_continuation.is_some());
    ui.set_home_more_loading(s.home_more_loading);
    ui.set_loading(false);
    ui.set_quick(card_items(&s.quick, s));
    ui.set_quick_title(localize_title(&tr("Made for you", "Сделано для тебя")).into());
    ui.set_shelves(shelves_model(&s.shelves, s));
    ui.set_genres(genre_items(&s.genres));
    ui.set_explore_shelves(shelves_model(&s.explore_shelves, s));
    ui.set_local_playlists(local_playlist_items(s));
    ui.set_downloads(filtered_card_items(&s.downloads, s));
    ui.set_library_query(s.library_filter.clone().into());
    ui.set_disliked(filtered_card_items(&s.disliked, s));
    ui.set_most_played(filtered_card_items(&s.most_played, s));
    ui.set_suggestion_terms(ModelRc::new(VecModel::from(s.suggestions.iter().cloned().map(Into::into).collect::<Vec<_>>())));
    ui.set_library_tab(s.library_tab.clone().into());
    ui.set_playlist_name(s.playlist_name.clone().into());
    ui.set_wave_tracks(card_items(&s.wave_tracks, s));
    ui.set_wave_artists(card_items(&s.wave_artists, s));
    ui.set_wave_albums(card_items(&s.wave_albums, s));
    ui.set_wave_stats(s.wave_stats.clone().into());
    ui.set_search_results(card_items(&s.search, s));
    ui.set_liked(filtered_card_items(&s.liked, s));
    ui.set_recent(filtered_card_items(&s.recent, s));
    ui.set_followed_artists(filtered_card_items(&s.followed, s));
    ui.set_saved_albums(filtered_card_items(&s.saved_albums, s));
    ui.set_saved_playlists(filtered_card_items(&s.saved_playlists, s));
    ui.set_search_tab(s.search_tab.clone().into());
    ui.set_active_theme(s.settings.appearance.theme_active_preset.clone().into());
    ui.set_detail_title(s.detail_title.clone().into());
    ui.set_detail_subtitle(s.detail_subtitle.clone().into());
    ui.set_detail_items(card_items(&s.detail, s));
    ui.set_detail_description(s.detail_description.clone().into());
    ui.set_detail_cover(s.detail_cover.as_ref().and_then(|u| s.images.get(u)).cloned().unwrap_or_default());
    ui.set_detail_rename(s.detail_rename.clone().into());
    ui.set_detail_kind(s.detail_kind.clone().into());
    ui.set_detail_following(s.detail_following);
    ui.set_detail_saved(s.detail_saved);
    ui.set_recent_searches(ModelRc::new(VecModel::from(s.store.search_history(30).unwrap_or_default().into_iter().map(Into::into).collect::<Vec<_>>())));
    ui.set_has_track(s.current.is_some());
    if let Some(track) = &s.current {
        ui.set_now_title(track.title.clone().into());
        ui.set_now_artist(track.artists.clone().into());
        ui.set_now_album(track.album.clone().unwrap_or_default().into());
        let cover = track.thumbnail.as_ref().and_then(|u| s.images.get(u)).cloned().unwrap_or_default();
        ui.set_now_cover(cover);
    }
    ui.set_playing(s.playing);
    ui.set_play_loading(s.play_loading);
    ui.set_position(s.position);
    let dur = if s.duration_secs > 0.0 { s.duration_secs } else { s.current.as_ref().and_then(|t| t.duration_secs).map(|d| d as f64).unwrap_or(0.0) };
    ui.set_position_text(format_secs(s.position_secs).into());
    ui.set_duration_text(format_secs(dur).into());
    ui.set_shuffle(s.shuffle);
    ui.set_repeat_mode(s.repeat.clone().into());
    ui.set_liked_current(s.liked_current);
    ui.set_disliked_current(s.disliked_current);
    ui.set_downloaded_current(s.downloaded_current);
    ui.set_now_quality(s.settings.playback.audio_quality.as_str().into());
    ui.set_settings_quality(quality_label(s.settings.playback.audio_quality).into());
    ui.set_settings_sleep((if s.settings.playback.sleep_timer_end_of_track { tr("End of track", "Конец трека") } else { sleep_label(s.settings.playback.sleep_timer_minutes) }).into());
    ui.set_settings_endless(s.settings.playback.endless_queue);
    ui.set_settings_eq((if s.settings.equalizer.preset_name.trim().is_empty() { tr("Manual", "Вручную") } else { s.settings.equalizer.preset_name.clone() }).into());
    ui.set_settings_eq_enabled(s.settings.equalizer.enabled);
    {
        const LABELS: [&str; 10] = ["31", "62", "125", "250", "500", "1k", "2k", "4k", "8k", "16k"];
        let rows: Vec<EqBand> = LABELS.iter().zip(s.settings.equalizer.band_amps.iter()).map(|(label, gain)| EqBand {
            label: (*label).into(),
            gain_db: *gain,
            value_text: format!("{:+}", gain.round() as i32).into(),
        }).collect();
        ui.set_eq_bands(ModelRc::new(VecModel::from(rows)));
        ui.set_eq_preamp(((s.settings.equalizer.preamp + 20.0) / 40.0).clamp(0.0, 1.0));
        ui.set_eq_preamp_text(format!("{:+.1} dB", s.settings.equalizer.preamp).into());
    }
    ui.set_now_panel(s.now_panel.clone().into());
    ui.set_lyrics_text(s.lyrics_text.clone().into());
    ui.set_lyrics_loading(s.lyrics_loading);
    ui.set_lyrics_fullscreen(s.lyrics_fullscreen);
    ui.set_lyrics_active_index(s.lyrics_active);
    ui.set_settings_lyrics_provider(lyrics_provider_label(&s.settings.lyrics.provider).into());
    let (lyrics_count, lyrics_bytes) = s.store.lyrics_cache_stats().unwrap_or((0, 0));
    ui.set_storage_stats(if RUSSIAN.load(Ordering::Relaxed) {
        format!("Кэш текстов: {lyrics_count} треков, {:.1} МБ · Загрузки: {}", lyrics_bytes as f64 / (1024.0 * 1024.0), s.downloads.len())
    } else {
        format!("Lyrics cache: {lyrics_count} tracks, {:.1} MB · Downloads: {}", lyrics_bytes as f64 / (1024.0 * 1024.0), s.downloads.len())
    }.into());
    push_lyrics(ui, s);
    ui.set_settings_accent(accent_label(&s.settings.appearance.primary_color).into());
    ui.set_settings_speed(speed_label(s.settings.playback.playback_speed).into());
    ui.set_settings_pitch(format!("{:+} st", s.settings.playback.pitch_semitones).replace("+0 st", "0 st").into());
    ui.set_now_volume(s.settings.playback.player_volume);
    ui.set_volume_text(format!("{}%", (s.settings.playback.player_volume * 100.0).round() as i32).into());
    ui.set_settings_normalize(s.settings.playback.normalize_volume);
    ui.set_wallpaper_brightness((((s.settings.appearance.background_brightness - 0.25) / 1.5).clamp(0.0, 1.0)).into());
    ui.set_wallpaper_blur(((s.settings.appearance.background_blur / 40.0).clamp(0.0, 1.0)).into());
    ui.set_wallpaper_scale((((s.settings.appearance.background_scale - 0.5) / 2.5).clamp(0.0, 1.0)).into());
    ui.set_wallpaper_fit_label(match s.settings.appearance.background_fit { BackgroundFit::Contain => tr("Contain", "Вписать"), BackgroundFit::Tile => tr("Tile", "Плитка"), BackgroundFit::Cover => tr("Cover", "Заполнить") }.into());
    ui.set_wallpaper_mirror_x(s.settings.appearance.background_mirror_x);
    let bg_path = s.settings.appearance.background_image.trim();
    if bg_path.is_empty() || s.wallpaper_image.is_none() {
        ui.set_wallpaper(Default::default());
        ui.set_wallpaper_opacity(0.0);
        ui.set_wallpaper_name("None".into());
    } else {
        ui.set_wallpaper(s.wallpaper_image.clone().unwrap_or_default());
        ui.set_wallpaper_opacity((s.settings.appearance.background_opacity.clamp(0.0, 1.0) * 0.65).clamp(0.0, 0.75) as f32);
        let name = std::path::Path::new(bg_path).file_stem().and_then(|v| v.to_str()).unwrap_or("Wallpaper").to_string();
        ui.set_wallpaper_name(name.into());
    }
    ui.set_account_logged_in(s.account_logged_in);
    ui.set_account_name(s.account_name.clone().into());
    let avatar = if s.account_thumb.trim().is_empty() { Default::default() } else { s.images.get(&s.account_thumb).cloned().unwrap_or_default() };
    ui.set_account_avatar(avatar);
    ui.set_login_busy(s.login_busy);
    ui.set_login_code(s.login_code.clone().into());
    ui.set_login_url(s.login_url.clone().into());
    ui.set_login_status(s.login_status.clone().into());
    ui.set_theme_preset_name(s.theme_preset_name.clone().into());
    ui.set_theme_accent_hex(s.settings.appearance.primary_color.to_ascii_lowercase().into());
    ui.set_theme_bg_hex(s.settings.appearance.background_color.to_ascii_lowercase().into());
    ui.set_theme_text_hex(s.settings.appearance.text_color.to_ascii_lowercase().into());
    ui.set_theme_surface_hex(s.settings.appearance.surface_color.to_ascii_lowercase().into());
    let sec = s.settings.appearance.secondary_text_color.to_ascii_lowercase();
    ui.set_theme_secondary_hex(if sec == "auto" || sec.is_empty() { String::new() } else { sec }.into());
    ui.set_theme_accent_edit(s.settings.appearance.primary_color.to_ascii_lowercase().into());
    ui.set_theme_bg_edit(s.settings.appearance.background_color.to_ascii_lowercase().into());
    ui.set_theme_surface_edit(s.settings.appearance.surface_color.to_ascii_lowercase().into());
    ui.set_theme_text_edit(s.settings.appearance.text_color.to_ascii_lowercase().into());
    ui.set_theme_secondary_edit(s.settings.appearance.secondary_text_color.to_ascii_lowercase().into());
    ui.set_wallpaper_strength(s.settings.appearance.background_opacity.clamp(0.0, 1.0));
    let custom_themes: Vec<MobileCard> = s.settings.appearance.theme_presets.iter().map(|p| MobileCard {
        id: p.id.clone().into(), kind: "theme".into(), title: p.name.clone().into(),
        subtitle: format!("{} · {}", p.base_preset, p.primary_color).into(), cover: Default::default(), round: false,
    }).collect();
    ui.set_custom_themes(ModelRc::new(VecModel::from(custom_themes)));
    ui.set_context_open(s.context_open && s.context_track.is_some());
    if let Some(track) = &s.context_track {
        let rating = s.store.rating_of(&track.id);
        ui.set_context_title(track.title.clone().into());
        ui.set_context_subtitle(track.artists.clone().into());
        ui.set_context_liked(rating == LikeStatus::Like);
        ui.set_context_disliked(rating == LikeStatus::Dislike);
        ui.set_context_downloaded(s.store.is_downloaded(&track.id));
        ui.set_context_in_queue(s.queue.iter().any(|t| t.id == track.id));
    } else {
        ui.set_context_title("".into());
        ui.set_context_subtitle("".into());
        ui.set_context_liked(false);
        ui.set_context_disliked(false);
        ui.set_context_downloaded(false);
        ui.set_context_in_queue(false);
    }
    ui.set_queue(card_items(&s.queue_cards, s));
    ui.set_queue_index(s.queue_index.map(|i| i as i32).unwrap_or(-1));
    push_media_notification(s);
}

fn spawn_cover(s: &mut State, url: &str) {
    let url = url.trim().to_string();
    if url.is_empty() || s.images.contains_key(&url) || !s.requested.insert(url.clone()) { return; }
    let client = s.client.clone(); let tx = s.tx.clone();
    s.runtime.spawn(async move {
        let result = async {
            let bytes = client.get(&url).send().await?.error_for_status()?.bytes().await?;
            let img = image::load_from_memory(&bytes)?;
            let rgba = img.resize_to_fill(320, 320, image::imageops::FilterType::Triangle).to_rgba8();
            let (w, h) = rgba.dimensions();
            Ok::<_, anyhow::Error>((rgba.into_raw(), w, h))
        }.await;
        if let Ok((raw, w, h)) = result { let _ = tx.send(Event::Cover(url, raw, w, h)); }
    });
}
fn request_cards(s: &mut State, cards: &[Card]) {
    let urls: Vec<String> = cards.iter().filter_map(|c| c.thumbnail.clone()).collect();
    for url in urls { spawn_cover(s, &url); }
}
fn request_models(s: &mut State) {
    let quick = s.quick.clone(); let shelves = s.shelves.clone(); let search = s.search.clone(); let liked = s.liked.clone(); let recent = s.recent.clone(); let detail = s.detail.clone(); let queue = s.queue_cards.clone();
    let followed = s.followed.clone(); let saved_albums = s.saved_albums.clone(); let saved_playlists = s.saved_playlists.clone();
    for cards in [&quick[..], &search[..], &liked[..], &recent[..], &detail[..], &queue[..], &followed[..], &saved_albums[..], &saved_playlists[..]] { request_cards(s, cards); }
    let shelf_cards: Vec<Card> = shelves.iter().flat_map(|sh| sh.cards.iter().cloned()).collect();
    request_cards(s, &shelf_cards);
    let explore_cards: Vec<Card> = s.explore_shelves.iter().flat_map(|sh| sh.cards.iter().cloned()).collect();
    request_cards(s, &explore_cards);
    let extra: Vec<Card> = s.wave_tracks.iter().chain(s.wave_artists.iter()).chain(s.wave_albums.iter()).chain(s.downloads.iter()).chain(s.disliked.iter()).chain(s.most_played.iter()).cloned().collect();
    request_cards(s, &extra);
    let local_urls: Vec<String> = s.local_playlists.iter().filter_map(|p| p.thumbnail.clone()).collect();
    for url in local_urls { spawn_cover(s, &url); }
    if let Some(track) = s.current.clone() { if let Some(url) = track.thumbnail { spawn_cover(s, &url); } }
    if let Some(url) = s.detail_cover.clone() { spawn_cover(s, &url); }
    if !s.account_thumb.trim().is_empty() { spawn_cover(s, &s.account_thumb.clone()); }
}

fn fetch_library(s: &mut State) {
    let liked = s.store.liked_tracks(100).unwrap_or_default();
    let recent = s.store.recent_tracks(100).unwrap_or_default();
    s.liked = liked.into_iter().map(aira_core::catalog::card_from_track).collect();
    s.recent = recent.into_iter().map(aira_core::catalog::card_from_track).collect();
    s.followed = s.store.followed_artists(60).unwrap_or_default().into_iter().map(|a| Card {
        key: format!("artist:{}", a.id), kind: CardKind::Artist, id: a.id, title: a.name,
        subtitle: tr("Artist", "Исполнитель").into(), thumbnail: a.thumbnail, round: true, track: None, playlist_id: None,
    }).collect();
    s.saved_albums = s.store.saved_albums(60).unwrap_or_default().into_iter().filter(|c| c.kind == CardKind::Album).collect();
    s.saved_playlists = s.store.saved_playlists(60).unwrap_or_default().into_iter().filter(|c| c.kind == CardKind::Playlist).collect();
    s.local_playlists = s.store.local_playlists().unwrap_or_default();
    s.downloads = s.store.downloaded_tracks(100).unwrap_or_default().into_iter().map(|r| aira_core::catalog::card_from_track(r.track)).collect();
    s.disliked = s.store.disliked_tracks(100).unwrap_or_default().into_iter().map(aira_core::catalog::card_from_track).collect();
    s.most_played = s.store.top_tracks(100, None).unwrap_or_default().into_iter().map(|(t, _)| aira_core::catalog::card_from_track(t)).collect();
    if let Some(track) = &s.current { s.downloaded_current = s.store.is_downloaded(&track.id); }
}

fn rebuild_search(s: &mut State) {
    let mut cards: Vec<Card> = Vec::new();
    let tab = s.search_tab.as_str();
    if tab == "all" || tab == "tracks" { cards.extend(s.search_tracks.clone()); }
    if tab == "all" || tab == "videos" { cards.extend(s.search_videos.clone()); }
    if tab == "all" || tab == "albums" { cards.extend(s.search_albums.clone()); }
    if tab == "all" || tab == "artists" { cards.extend(s.search_artists.clone()); }
    if tab == "all" || tab == "playlists" { cards.extend(s.search_playlists.clone()); }
    s.search = cards;
}

fn spawn_home(ui: &MobileWindow, st: &Rc<RefCell<State>>) {
    let catalog = st.borrow().catalog.clone(); let tx = st.borrow().tx.clone();
    ui.set_loading(true); ui.set_status("".into());
    st.borrow().runtime.spawn(async move {
        let res = catalog.home().await.map_err(|e| format!("{e:#}"));
        let _ = tx.send(Event::Home(res));
    });
}
fn spawn_home_more(ui: &MobileWindow, st: &Rc<RefCell<State>>) {
    let (catalog, tx, token) = { let mut s = st.borrow_mut(); let Some(t) = s.home_continuation.clone() else { return; }; if s.home_more_loading { return; } s.home_more_loading = true; (s.catalog.clone(), s.tx.clone(), t) };
    ui.set_home_more_loading(true);
    st.borrow().runtime.spawn(async move {
        let res = catalog.home_continuation(&token).await.map_err(|e| format!("{e:#}"));
        let _ = tx.send(Event::HomeMore(res));
    });
}
fn spawn_search(ui: &MobileWindow, st: &Rc<RefCell<State>>, query: String) {
    let q = query.trim().to_string(); if q.is_empty() { return; }
    let (catalog, tx) = { let mut s = st.borrow_mut(); let _ = s.store.add_search_history(&q); (s.catalog.clone(), s.tx.clone()) };
    ui.set_loading(true);
    st.borrow().runtime.spawn(async move {
        let res = catalog.search_all(&q).await.map_err(|e| format!("{e:#}"));
        let _ = tx.send(Event::Search(res));
    });
}
fn spawn_explore(ui: &MobileWindow, st: &Rc<RefCell<State>>) {
    let (catalog, tx) = { let s = st.borrow(); (s.catalog.clone(), s.tx.clone()) };
    ui.set_loading(true);
    st.borrow().runtime.spawn(async move {
        let res = async {
            let feed = catalog.explore().await?;
            let genres = catalog.genres().await.unwrap_or_default();
            Ok::<_, anyhow::Error>((feed, genres))
        }.await.map_err(|e| format!("{e:#}"));
        let _ = tx.send(Event::Explore(res));
    });
}
fn spawn_genre(ui: &MobileWindow, st: &Rc<RefCell<State>>, id: String, title: String) {
    let (catalog, tx) = { let s = st.borrow(); (s.catalog.clone(), s.tx.clone()) };
    ui.set_loading(true);
    let async_id = id.clone();
    st.borrow().runtime.spawn(async move {
        let res = catalog.genre_page(&async_id).await.map_err(|e| format!("{e:#}"));
        let _ = tx.send(Event::Genre(res));
    });
    let mut s = st.borrow_mut();
    if s.page != "detail" { s.return_page = s.page.clone(); }
    s.page = "detail".into();
    s.detail_kind = "genre".into();
    s.detail_id = id;
    s.detail_title = title;
    s.detail_subtitle = "Genre".into();
    s.detail.clear();
    s.detail_loaded = false;
    refresh_ui(ui, &s);
}
fn lyrics_provider_id(p: &LyricsProvider) -> LyricsProviderId {
    match p { LyricsProvider::BetterLyrics => LyricsProviderId::BetterLyrics, LyricsProvider::YouTube => LyricsProviderId::Youtube, _ => LyricsProviderId::Lrclib }
}
fn lyrics_provider_label(p: &LyricsProvider) -> &'static str {
    match p { LyricsProvider::BetterLyrics => "BetterLyrics", LyricsProvider::YouTube => "YouTube", _ => "LRCLIB" }
}
fn spawn_lyrics_for(s: &State, track: Track) {
    let catalog = s.catalog.clone();
    let tx = s.tx.clone();
    let provider = lyrics_provider_id(&s.settings.lyrics.provider);
    let id = track.id.clone();
    s.runtime.spawn(async move {
        if provider == LyricsProviderId::Youtube {
            let res = catalog.lyrics(&id).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(Event::Lyrics(id, res));
            return;
        }
        let fetched = async {
            let svc = LyricsService::new()?;
            match svc.fetch_document(&track, provider).await {
                Ok(doc) if !doc.is_empty() => Ok(doc),
                _ => svc.fetch_best(&track).await,
            }
        }.await;
        match fetched {
            Ok(doc) if !doc.is_empty() => { let _ = tx.send(Event::TimedLyrics(id, provider.as_str().to_string(), Ok(doc))); }
            Ok(_) => { let _ = tx.send(Event::TimedLyrics(id, provider.as_str().to_string(), Err("No lyrics".into()))); }
            Err(e) => { let _ = tx.send(Event::TimedLyrics(id, provider.as_str().to_string(), Err(format!("{e:#}")))); }
        }
    });
}
fn spawn_lyrics(st: &Rc<RefCell<State>>, track: Track) {
    let s = st.borrow();
    spawn_lyrics_for(&s, track);
}
fn active_lyric_index(lines: &[LyricLine], ms: u64) -> i32 {
    let mut idx = -1;
    for (i, l) in lines.iter().enumerate() { if l.start_ms <= ms { idx = i as i32; } else { break; } }
    idx
}
fn push_lyrics(ui: &MobileWindow, s: &State) {
    let rows: Vec<LyricRow> = if s.lyrics_lines.is_empty() {
        s.lyrics_text.lines().filter(|l| !l.trim().is_empty()).map(|l| LyricRow { text: l.into(), time_ms: -1, active: false, timed: false }).collect()
    } else {
        s.lyrics_lines.iter().enumerate().map(|(i, l)| LyricRow {
            text: l.words.clone().into(),
            time_ms: if s.lyrics_timed { l.start_ms.min(i32::MAX as u64) as i32 } else { -1 },
            active: s.lyrics_timed && i as i32 == s.lyrics_active,
            timed: s.lyrics_timed,
        }).collect()
    };
    ui.set_lyrics_lines(ModelRc::new(VecModel::from(rows)));
}
fn update_lyrics_tick(ui: &MobileWindow, s: &mut State) {
    if s.lyrics_timed && !s.lyrics_lines.is_empty() {
        let ms = (s.position_secs.max(0.0) * 1000.0) as u64;
        let idx = active_lyric_index(&s.lyrics_lines, ms);
        if idx != s.lyrics_active { s.lyrics_active = idx; push_lyrics(ui, s); }
    }
}
fn refresh_wave(s: &mut State) {
    let seed = now_epoch() ^ (s.store.recent_tracks(1).map(|v| v.len() as u64).unwrap_or(0) << 16) ^ (s.play_seq << 1);
    let mix = aira_core::discovery::generate_local_mix(&s.store, seed, 30);
    let analytics = aira_core::discovery::listening_analytics(&s.store, 30, 10);
    let mix_len = mix.len();
    s.wave_tracks = mix.into_iter().map(aira_core::catalog::card_from_track).collect();
    s.wave_artists = analytics.top_artists.into_iter().map(|a| Card {
        key: format!("artist:{}", a.name), kind: CardKind::Artist, id: a.name.clone(), title: a.name,
        subtitle: format!("{} {}", a.plays, tr("plays", "прослушиваний")), thumbnail: None, round: true, track: None, playlist_id: None,
    }).collect();
    s.wave_albums = analytics.top_albums.into_iter().map(|a| Card {
        key: format!("album:{}:{}", a.title, a.artists), kind: CardKind::Album, id: a.title.clone(),
        title: a.title.clone(), subtitle: format!("{} · {} {}", a.artists, a.plays, tr("plays", "прослушиваний")),
        thumbnail: a.thumbnail, round: false, track: None, playlist_id: None,
    }).collect();
    s.wave_stats = if RUSSIAN.load(Ordering::Relaxed) {
        format!("Недавно прослушано: {} · В миксе: {}", analytics.recent_count, mix_len)
    } else {
        format!("{} tracks played recently · {} tracks in your mix", analytics.recent_count, mix_len)
    };
}
fn spawn_detail(ui: &MobileWindow, st: &Rc<RefCell<State>>, kind: CardKind, id: String) {
    let (catalog, tx) = { let s = st.borrow(); (s.catalog.clone(), s.tx.clone()) };
    ui.set_loading(true);
    st.borrow().runtime.spawn(async move {
        let res = match kind {
            CardKind::Album => catalog.album_details(&id).await,
            CardKind::Playlist => {
                match catalog.playlist_details(&id).await {
                    Ok(mut page) => {
                        if let Ok((_title, all_tracks)) = catalog.playlist_all_tracks(&id).await {
                            if all_tracks.len() > page.tracks.len() { page.tracks = all_tracks; }
                        }
                        Ok(page)
                    }
                    Err(e) => Err(e),
                }
            }
            CardKind::Artist => catalog.artist_details(&id).await,
            CardKind::Track => catalog.album_details(&id).await,
        }.map_err(|e| format!("{e:#}"));
        let _ = tx.send(Event::Detail(res));
    });
}

fn stream_key(id: &str, quality: &str) -> String { format!("{id}|{quality}") }

fn cached_stream_url(s: &State, id: &str, quality: &str) -> Option<String> {
    let key = stream_key(id, quality);
    let entry = s.stream_cache.get(&key)?;
    if entry.fetched_at.elapsed() < STREAM_CACHE_TTL { Some(entry.url.clone()) } else { None }
}

fn persist_playback(s: &mut State) {
    if !s.settings.playback.save_recent_song_and_queue || s.queue.is_empty() { return; }
    let state = PlaybackQueueState {
        context_title: String::new(),
        queue: s.queue.clone(),
        index: s.queue_index,
        position_secs: s.position_secs.max(0.0),
        shuffle: s.shuffle,
        repeat_mode: s.repeat.clone(),
        playlist_id: None,
        continuation: None,
        allow_disliked: true,
    };
    if let Ok(json) = serde_json::to_string(&state) {
        if s.store.set_setting("saved_playback_queue_json", &json).is_ok() {
            s.last_persist_at = Some(Instant::now());
        }
    }
}

fn restore_playback(s: &mut State) {
    if !s.settings.playback.save_recent_song_and_queue { return; }
    let Some(raw) = s.store.get_setting("saved_playback_queue_json") else { return; };
    let Ok(mut parsed) = serde_json::from_str::<PlaybackQueueState>(&raw) else { return; };
    if parsed.queue.is_empty() { return; }
    for track in parsed.queue.iter_mut() { s.store.hydrate_track_album(track); }
    if !parsed.allow_disliked {
        let old_idx = parsed.index.unwrap_or(0);
        let mut kept: Vec<Track> = Vec::with_capacity(parsed.queue.len());
        let mut new_idx = 0usize;
        for (i, track) in parsed.queue.into_iter().enumerate() {
            if s.store.is_disliked(&track.id) { continue; }
            if i == old_idx { new_idx = kept.len(); }
            kept.push(track);
        }
        if kept.is_empty() { return; }
        parsed.queue = kept;
        parsed.index = Some(new_idx.min(parsed.queue.len() - 1));
    }
    let idx = parsed.index.unwrap_or(0).min(parsed.queue.len() - 1);
    let track = parsed.queue[idx].clone();
    let _ = s.store.remember_track_albums(&parsed.queue);
    s.queue_cards = parsed.queue.iter().cloned().map(aira_core::catalog::card_from_track).collect();
    s.queue = parsed.queue;
    s.queue_index = Some(idx);
    let duration = track.duration_secs.unwrap_or(0) as f64;
    let start = if parsed.position_secs.is_finite() && parsed.position_secs > 0.0 {
        if duration > 0.0 { parsed.position_secs.min((duration - 0.5).max(0.0)) } else { parsed.position_secs }
    } else { 0.0 };
    s.pending_start_secs = start;
    s.position_secs = start;
    s.duration_secs = duration;
    s.position = if duration > 0.0 { (start / duration).clamp(0.0, 1.0) as f32 } else { 0.0 };
    s.current = Some(track.clone());
    s.playing = false;
    s.play_loading = false;
    s.track_loaded = false;
    s.media_last_sec = -1;
    let rating = s.store.rating_of(&track.id);
    s.liked_current = rating == LikeStatus::Like;
    s.disliked_current = rating == LikeStatus::Dislike;
    s.downloaded_current = s.store.download_record(&track.id).ok().flatten()
        .filter(|r| std::path::Path::new(&r.file_path).exists()).is_some();
    if s.settings.playback.save_state_of_playback {
        s.shuffle = parsed.shuffle;
        s.repeat = match parsed.repeat_mode.as_str() { "all" => "all".into(), "one" => "one".into(), _ => "off".into() };
        s.settings.playback.shuffle = s.shuffle;
        s.settings.playback.repeat_mode = match s.repeat.as_str() { "all" => RepeatMode::All, "one" => RepeatMode::One, _ => RepeatMode::Off };
    }
    if let Some(url) = track.thumbnail { spawn_cover(s, &url); }
    platform::log(&format!("playback restored: {} tracks, index {}, pos {:.1}s", s.queue.len(), idx, start));
}

fn schedule_preload(s: &mut State) {
    if s.queue.is_empty() { return; }
    let quality = s.settings.playback.audio_quality.as_str().to_string();
    let cur = s.queue_index.unwrap_or(0);
    let next_idx = if cur + 1 < s.queue.len() { Some(cur + 1) } else if s.repeat == "all" && s.queue.len() > 1 { Some(0) } else { None };
    let Some(ni) = next_idx else { return; };
    let track = s.queue[ni].clone();
    let key = stream_key(&track.id, &quality);
    if s.resolving.contains(&key) || cached_stream_url(s, &track.id, &quality).is_some() { return; }
    if s.store.download_record(&track.id).ok().flatten().filter(|r| std::path::Path::new(&r.file_path).exists()).is_some() { return; }
    s.resolving.insert(key.clone());
    let catalog = s.catalog.clone(); let tx = s.tx.clone();
    s.runtime.spawn(async move {
        platform::log(&format!("preload start {}", track.id));
        let res = catalog.resolve_media(&track.id, &quality, "720p", false).await
            .map(|m| m.audio_url).map_err(|e| format!("{e:#}"));
        platform::log(&format!("preload done ok={}", res.is_ok()));
        let _ = tx.send(Event::Preloaded(key, res));
    });
}

fn play_track_at(ui: &MobileWindow, st: &Rc<RefCell<State>>, tracks: &[Track], index: usize, queue_cards: Vec<Card>) {
    play_track_at_from(ui, st, tracks, index, queue_cards, 0.0);
}

fn play_track_at_from(ui: &MobileWindow, st: &Rc<RefCell<State>>, tracks: &[Track], index: usize, queue_cards: Vec<Card>, start_secs: f64) {
    if tracks.is_empty() { return; }
    let idx = index.min(tracks.len() - 1);
    let mut s = st.borrow_mut();
    let track = tracks[idx].clone();
    let track_id = track.id.clone();
    let thumbnail = track.thumbnail.clone();
    let _ = queue_cards;
    s.queue_cards = tracks.iter().cloned().map(aira_core::catalog::card_from_track).collect();
    s.queue = tracks.to_vec();
    let _ = s.store.remember_track_albums(&s.queue);
    s.queue_index = Some(idx);
    s.current = Some(track.clone());
    s.playing = false;
    s.play_loading = true;
    s.track_loaded = false;
    s.track_started = None;
    s.play_seq = s.play_seq.wrapping_add(1);
    let seq = s.play_seq;
    let dur = track.duration_secs.unwrap_or(0) as f64;
    let start = if start_secs.is_finite() && start_secs > 0.0 {
        if dur > 0.0 { start_secs.min((dur - 0.5).max(0.0)) } else { start_secs }
    } else { 0.0 };
    s.pending_start_secs = start;
    s.position = if dur > 0.0 { (start / dur).clamp(0.0, 1.0) as f32 } else { 0.0 };
    s.position_secs = start;
    s.duration_secs = dur;
    s.media_last_sec = -1;
    let rating = s.store.rating_of(&track.id);
    s.liked_current = rating == LikeStatus::Like;
    s.disliked_current = rating == LikeStatus::Dislike;
    let downloaded = s.store.download_record(&track.id).ok().flatten().filter(|r| std::path::Path::new(&r.file_path).exists());
    s.downloaded_current = downloaded.is_some();
    if let Some(url) = thumbnail { spawn_cover(&mut s, &url); }
    let quality = s.settings.playback.audio_quality.as_str().to_string();
    let cached_url = if downloaded.is_some() { None } else { cached_stream_url(&s, &track.id, &quality) };
    let used_cache = cached_url.is_some();
    s.stream_cache.retain(|_, v| v.fetched_at.elapsed() < STREAM_CACHE_TTL);
    let need_lyrics = s.now_panel == "lyrics";
    if need_lyrics { s.lyrics_loading = true; s.lyrics_text.clear(); s.lyrics_lines.clear(); s.lyrics_timed = false; s.lyrics_active = -1; }
    if need_lyrics { spawn_lyrics_for(&s, track.clone()); }
    let catalog = s.catalog.clone(); let tx = s.tx.clone(); let runtime = &s.runtime; let audio = s.audio.clone();
    match (downloaded, cached_url) {
        (Some(rec), _) => {
            runtime.spawn(async move {
                platform::log(&format!("audio offline play {}", track_id));
                let r = audio.play(&rec.file_path).map_err(|e| format!("{e:#}"));
                if r.is_ok() && start > 0.001 { audio.seek(start); }
                let _ = tx.send(Event::Audio(seq, false, r));
            });
        }
        (None, Some(url)) => {
            runtime.spawn(async move {
                platform::log(&format!("audio play cached {}", track_id));
                let r = audio.play(&url).map_err(|e| format!("{e:#}"));
                if r.is_ok() && start > 0.001 { audio.seek(start); }
                platform::log(&format!("audio cached done ok={}", r.is_ok()));
                let _ = tx.send(Event::Audio(seq, used_cache, r));
            });
        }
        (None, None) => {
            runtime.spawn(async move {
                platform::log(&format!("resolve start {}", track_id));
                let resolved = catalog.resolve_media(&track_id, &quality, "720p", false).await;
                platform::log(&format!("resolve done ok={}", resolved.is_ok()));
                let res = match resolved {
                    Ok(media) => {
                        platform::log("audio play start");
                        let r = audio.play(&media.audio_url).map_err(|e| format!("{e:#}"));
                        if r.is_ok() && start > 0.001 { audio.seek(start); }
                        platform::log(&format!("audio play done ok={}", r.is_ok()));
                        r
                    }
                    Err(e) => Err(format!("{e:#}")),
                };
                let _ = tx.send(Event::Audio(seq, false, res));
            });
        }
    }
    persist_playback(&mut s);
    refresh_ui(ui, &s);
}

fn load_local_playlist_detail(s: &mut State, pid: i64) -> bool {
    let Some(pl) = s.local_playlists.iter().find(|p| p.id == pid).cloned() else { return false; };
    let tracks = s.store.local_playlist_tracks(pid).unwrap_or_default();
    s.detail_kind = "local".into();
    s.detail_id = pid.to_string();
    s.detail_title = pl.name.clone();
    s.detail_rename = pl.name;
    s.detail_subtitle = format!("{} tracks", tracks.len());
    s.detail_description = "Local playlist. Use arrows to reorder and Remove to edit the track list.".into();
    s.detail_cover = pl.thumbnail.clone();
    s.detail_following = false;
    s.detail_saved = false;
    s.detail = tracks.into_iter().map(aira_core::catalog::card_from_track).collect();
    s.detail_loaded = true;
    s.page = "detail".into();
    if let Some(url) = s.detail_cover.clone() { spawn_cover(s, &url); }
    request_models(s);
    true
}

fn cards_for_list(s: &State, list: &str) -> Vec<Card> {
    if list == "quick" { s.quick.clone() }
    else if let Some(rest) = list.strip_prefix("shelf:") { rest.parse::<usize>().ok().and_then(|i| s.shelves.get(i)).map(|sh| sh.cards.clone()).unwrap_or_default() }
    else if let Some(rest) = list.strip_prefix("explore:") { rest.parse::<usize>().ok().and_then(|i| s.explore_shelves.get(i)).map(|sh| sh.cards.clone()).unwrap_or_default() }
    else if list == "search" { s.search.clone() } else if list == "liked" { s.liked.clone() }
    else if list == "followed" { s.followed.clone() } else if list == "albums" { s.saved_albums.clone() }
    else if list == "playlists" { s.saved_playlists.clone() }
    else if list == "recent" { s.recent.clone() } else if list == "detail" { s.detail.clone() }
    else if list == "downloads" { s.downloads.clone() } else if list == "wave-mix" { s.wave_tracks.clone() }
    else if list == "disliked" { s.disliked.clone() } else if list == "top" { s.most_played.clone() }
    else if list == "queue" { s.queue_cards.clone() } else { Vec::new() }
}

fn activate_card(ui: &MobileWindow, st: &Rc<RefCell<State>>, list: &str, index: i32) {
    let idx = index.max(0) as usize;
    if list == "genre" {
        let picked = { let s = st.borrow(); s.genres.get(idx).map(|g| (g.id.clone(), g.name.clone())) };
        if let Some((id, name)) = picked { spawn_genre(ui, st, id, name); }
        return;
    }
    if list == "local" {
        let pid = { let s = st.borrow(); s.local_playlists.get(idx).map(|p| p.id) };
        let Some(pid) = pid else { return; };
        let mut s = st.borrow_mut();
        if s.page != "detail" { s.return_page = s.page.clone(); }
        if load_local_playlist_detail(&mut s, pid) { refresh_ui(ui, &s); }
        return;
    }
    if list == "wave-artist" || list == "wave-album" {
        let name = {
            let s = st.borrow();
            if list == "wave-artist" { s.wave_artists.get(idx).map(|c| c.title.clone()) }
            else { s.wave_albums.get(idx).map(|c| c.title.clone()) }
        };
        if let Some(name) = name {
            ui.set_search_text(name.clone().into());
            { let mut s = st.borrow_mut(); s.page = "search".into(); s.return_page = "wave".into(); s.search.clear(); }
            refresh_ui(ui, &st.borrow());
            spawn_search(ui, st, name);
        }
        return;
    }
    let (card, cards, is_queue) = {
        let s = st.borrow();
        let cards: Vec<Card> = if list == "quick" { s.quick.clone() }
            else if let Some(rest) = list.strip_prefix("shelf:") { rest.parse::<usize>().ok().and_then(|i| s.shelves.get(i)).map(|sh| sh.cards.clone()).unwrap_or_default() }
            else if let Some(rest) = list.strip_prefix("explore:") { rest.parse::<usize>().ok().and_then(|i| s.explore_shelves.get(i)).map(|sh| sh.cards.clone()).unwrap_or_default() }
            else if list == "search" { s.search.clone() } else if list == "liked" { s.liked.clone() }
            else if list == "followed" { s.followed.clone() } else if list == "albums" { s.saved_albums.clone() }
            else if list == "playlists" { s.saved_playlists.clone() }
            else if list == "recent" { s.recent.clone() } else if list == "detail" { s.detail.clone() }
            else if list == "downloads" { s.downloads.clone() } else if list == "wave-mix" { s.wave_tracks.clone() }
            else if list == "disliked" { s.disliked.clone() } else if list == "top" { s.most_played.clone() }
            else if list == "queue" { s.queue_cards.clone() } else { Vec::new() };
        (cards.get(idx).cloned(), cards, list == "queue")
    };
    let Some(card) = card else { return; };
    if is_queue {
        let Some(track) = card.track else { return; };
        let mut s = st.borrow_mut();
        if let Some(pos) = s.queue.iter().position(|t| t.id == track.id) { let tracks = s.queue.clone(); let qc = s.queue_cards.clone(); drop(s); play_track_at(ui, st, &tracks, pos, qc); }
        return;
    }
    if card.kind == CardKind::Track {
        if let Some(track) = card.track.clone() {
            let queue_cards = cards.clone();
            let tracks: Vec<Track> = cards.iter().filter_map(|c| c.track.clone()).collect();
            let start = cards[..idx].iter().filter(|c| c.track.is_some()).count();
            let _ = track;
            play_track_at(ui, st, &tracks, start, queue_cards);
        }
    } else {
        let id = card.id.clone(); let kind = card.kind;
        { let mut s = st.borrow_mut(); if s.page != "detail" { s.return_page = s.page.clone(); } s.page = "detail".into(); s.detail_loaded = false; s.detail.clear(); s.detail_title = card.title.clone(); s.detail_subtitle = card.subtitle.clone(); s.detail_kind = kind.as_str().to_string(); s.detail_id = id.clone(); s.detail_cover = card.thumbnail.clone(); s.detail_following = kind == CardKind::Artist && s.store.is_followed_artist(&id); s.detail_saved = match kind { CardKind::Playlist => s.store.is_saved_playlist(&id), CardKind::Album => s.store.is_saved_album(&id), _ => false }; }
        refresh_ui(ui, &st.borrow());
        spawn_detail(ui, st, kind, id);
    }
}

fn next_queue_index(s: &State, forward: bool) -> Option<usize> {
    let len = s.queue.len();
    if len == 0 { return None; }
    let cur = s.queue_index.unwrap_or(0);
    if s.shuffle && len > 1 {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos() as usize).unwrap_or(0);
        let step = 1 + nanos % (len - 1);
        return Some((cur + step) % len);
    }
    if forward {
        if cur + 1 < len { Some(cur + 1) } else if s.repeat == "all" { Some(0) } else { None }
    } else {
        Some(if cur == 0 { len - 1 } else { cur - 1 })
    }
}

fn go_back(ui: &MobileWindow, st: &Rc<RefCell<State>>) {
    let mut s = st.borrow_mut();
    if s.onboarding { return; }
    let page = s.page.clone();
    if page == "detail" || page == "now" || page == "explore" || page == "account" || page == "theme" {
        let mut target = s.return_page.clone();
        if target.is_empty() || target == page { target = "home".into(); }
        if target == "now" || target == "onboarding" { target = "home".into(); }
        s.page = target;
        if page == "now" { s.now_panel.clear(); s.lyrics_fullscreen = false; }
        if s.page == "library" { fetch_library(&mut s); }
        refresh_ui(ui, &s);
    } else if page == "search" {
        let text = ui.get_search_text().to_string();
        if !text.trim().is_empty() {
            ui.set_search_text("".into());
            s.search.clear(); s.search_tracks.clear(); s.search_videos.clear();
            s.search_albums.clear(); s.search_artists.clear(); s.search_playlists.clear();
            refresh_ui(ui, &s);
        } else {
            s.page = "home".into();
            refresh_ui(ui, &s);
        }
    } else if page != "home" {
        s.page = "home".into();
        refresh_ui(ui, &s);
    } else {
        crate::ejs_bridge::finish_activity();
    }
}

fn start_mobile() {
    #[cfg(target_os = "android")]
    aira_core::yt_tv::register_platform_solver(|html| crate::ejs_bridge::solve(html));
    let dir = platform::data_dir();
    platform::log(&format!("start_mobile: dir={}", dir.display()));
    if let Err(e) = std::fs::create_dir_all(&dir) { platform::log(&format!("create_dir_all failed: {e}")); return; }
    let store = match Store::open(&dir.join("music.db")) { Ok(s) => s, Err(e) => { platform::log(&format!("Store::open failed: {e:#}")); return; } };
    platform::log("store opened");
    let settings = AppSettings::load(&store);
    let runtime = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() { Ok(r) => r, Err(e) => { platform::log(&format!("runtime failed: {e}")); return; } };
    let catalog = {
        let _guard = runtime.enter();
        match Catalog::new(&dir) { Ok(c) => Arc::new(c), Err(e) => { platform::log(&format!("Catalog::new failed: {e:#}")); return; } }
    };
    platform::log("catalog created");
    catalog.set_direct_stream(true);
    catalog.set_force_direct_stream(true);
    let saved_cookie = settings.account.cookie.trim().to_string();
    if settings.account.logged_in && !saved_cookie.is_empty() { catalog.prime_auth_cookie(&saved_cookie); }
    let (tx, rx) = mpsc::channel::<Event>();
    let (media_tx, media_rx) = mpsc::channel::<String>();
    crate::ejs_bridge::set_media_handler(media_tx);
    let audio = audio::Audio::new(platform::vm_ptr());
    let init_onboarding = !settings.onboarding_complete();
    let settings_account_logged_in = settings.account.logged_in;
    let settings_account_name = settings.account.account_name.clone();
    let settings_account_thumb = settings.account.account_thumb_url.clone();
    let init_wallpaper = settings.appearance.background_image.trim().to_string();
    let init_shuffle = settings.playback.shuffle;
    let init_repeat = match settings.playback.repeat_mode { RepeatMode::One => "one", RepeatMode::All => "all", RepeatMode::Off => "off" }.to_string();
    let state = Rc::new(RefCell::new(State {
        store, catalog, runtime, client: Client::builder().build().expect("http"), tx: tx.clone(), settings,
        audio, images: Default::default(), requested: Default::default(), quick: Vec::new(), shelves: Vec::new(),
        search: Vec::new(), search_tab: "all".into(), search_tracks: Vec::new(), search_videos: Vec::new(),
        search_albums: Vec::new(), search_artists: Vec::new(), search_playlists: Vec::new(),
        liked: Vec::new(), recent: Vec::new(), disliked: Vec::new(), most_played: Vec::new(), library_filter: String::new(), suggestions: Vec::new(), suggestion_pending: None, search_query: String::new(), followed: Vec::new(), saved_albums: Vec::new(), saved_playlists: Vec::new(),
        detail: Vec::new(), detail_title: String::new(),
        detail_subtitle: String::new(), detail_kind: String::new(), detail_id: String::new(), detail_cover: None, detail_description: String::new(), detail_rename: String::new(),
        detail_following: false, detail_saved: false, detail_loaded: false, home_ready: false, home_continuation: None, home_more_loading: false,
        data_dir: dir.clone(), genres: Vec::new(), explore_shelves: Vec::new(), explore_loaded: false,
        local_playlists: Vec::new(), downloads: Vec::new(), library_tab: "overview".into(), playlist_name: String::new(),
        wave_tracks: Vec::new(), wave_artists: Vec::new(), wave_albums: Vec::new(), wave_stats: String::new(),
        disliked_current: false, downloaded_current: false, now_panel: String::new(), lyrics_text: String::new(), lyrics_loading: false, lyrics_fullscreen: false, lyrics_lines: Vec::new(), lyrics_timed: false, lyrics_active: -1,
        onboarding: init_onboarding, onboarding_page: 0,
        account_logged_in: settings_account_logged_in, account_name: settings_account_name, account_thumb: settings_account_thumb,
        login_busy: false, login_code: String::new(), login_url: String::new(), login_status: String::new(), login_seq: 0,
        wallpaper_image: None, wallpaper_loaded_path: String::new(), theme_preset_name: String::new(),
        context_open: false, context_track: None, context_tracks: Vec::new(), context_track_index: 0, context_list: String::new(),
        media_rx, media_last_sec: -1, return_page: "home".into(), page: "home".into(),
        queue_cards: Vec::new(), queue: Vec::new(), queue_index: None, current: None, playing: false, play_loading: false,
        shuffle: init_shuffle, repeat: init_repeat, liked_current: false, position: 0.0, position_secs: 0.0,
        duration_secs: 0.0, track_started: None, play_seq: 0,
        stream_cache: HashMap::new(), resolving: HashSet::new(), track_loaded: false, pending_start_secs: 0.0, last_persist_at: None,
    }));

    platform::log("creating mobile window");
    let ui = match MobileWindow::new() { Ok(u) => u, Err(e) => { platform::log(&format!("MobileWindow::new failed: {e:?}")); return; } };
    platform::log("mobile window created");
    apply_language(&state.borrow().settings.content.language);
    apply_theme(&ui, &state.borrow().settings);
    {
        let mut s = state.borrow_mut();
        fetch_library(&mut s);
        refresh_wave(&mut s);
        restore_playback(&mut s);
        if !init_wallpaper.is_empty() { spawn_wallpaper(&mut s, &init_wallpaper); }
    }
    refresh_ui(&ui, &state.borrow());
    spawn_home(&ui, &state);
    spawn_explore(&ui, &state);

    // Initial covers (liked / recent / playlists / downloads).
    {
        let mut s = state.borrow_mut(); request_models(&mut s);
    }

    install_callbacks(&ui, &state);

    let poll = slint::Timer::default();
    {
        let weak = ui.as_weak(); let st = state.clone();
        poll.start(slint::TimerMode::Repeated, Duration::from_millis(50), move || {
            let Some(ui) = weak.upgrade() else { return; };
            let mut changed = false;
            let mut s = st.borrow_mut();
            let mut media_next: i32 = 0;
            let mut media_completed = false;
            let mut media_back = false;
            loop {
                let cmd = match s.media_rx.try_recv() { Ok(c) => c, Err(_) => break };
                match cmd.as_str() {
                    "toggle" => {
                        if s.current.is_some() && !s.play_loading {
                            if !s.track_loaded {
                                let tracks = s.queue.clone(); let idx = s.queue_index.unwrap_or(0); let qc = s.queue_cards.clone();
                                let pos = s.pending_start_secs.max(s.position_secs);
                                drop(s);
                                play_track_at_from(&ui, &st, &tracks, idx, qc, pos);
                                s = st.borrow_mut();
                                changed = true;
                            } else {
                                if s.playing { s.audio.pause(); s.playing = false; } else { s.audio.resume(); s.playing = true; }
                                persist_playback(&mut s);
                                ui.set_playing(s.playing);
                                changed = true;
                            }
                        }
                    }
                    other if other.starts_with("state:") => {
                        let rest = &other["state:".len()..];
                        let (flag, pos_s) = rest.split_once(':').unwrap_or((rest, "0"));
                        s.playing = flag == "playing";
                        if let Ok(ms) = pos_s.parse::<i64>() {
                            let target = (ms.max(0) as f64) / 1000.0;
                            s.position_secs = target;
                            s.media_last_sec = -1;
                            let dur = if s.duration_secs > 0.0 { s.duration_secs } else { s.current.as_ref().and_then(|t| t.duration_secs).map(|d| d as f64).unwrap_or(0.0) };
                            if dur > 0.0 { s.position = (target / dur).clamp(0.0, 1.0) as f32; ui.set_position(s.position); }
                            ui.set_position_text(format_secs(target).into());
                        }
                        ui.set_playing(s.playing);
                        update_lyrics_tick(&ui, &mut s);
                        persist_playback(&mut s);
                        changed = true;
                    }
                    other if other.starts_with("seeked:") => {
                        if let Ok(ms) = other["seeked:".len()..].parse::<i64>() {
                            let target = (ms.max(0) as f64) / 1000.0;
                            s.position_secs = target;
                            s.media_last_sec = -1;
                            let dur = if s.duration_secs > 0.0 { s.duration_secs } else { s.current.as_ref().and_then(|t| t.duration_secs).map(|d| d as f64).unwrap_or(0.0) };
                            if dur > 0.0 { s.position = (target / dur).clamp(0.0, 1.0) as f32; ui.set_position(s.position); }
                            ui.set_position_text(format_secs(target).into());
                            if !s.track_loaded { s.pending_start_secs = target; }
                            persist_playback(&mut s);
                            changed = true;
                        }
                    }
                    "next" => media_next = 1,
                    "prev" => media_next = -1,
                    "completed" => media_completed = true,
                    "back" => media_back = true,
                    "shuffle" => {
                        s.shuffle = !s.shuffle;
                        s.settings.playback.shuffle = s.shuffle;
                        let _ = s.settings.save(&s.store);
                        ui.set_shuffle(s.shuffle);
                        persist_playback(&mut s);
                        changed = true;
                    }
                    "repeat" => {
                        s.repeat = match s.repeat.as_str() { "off" => "all".into(), "all" => "one".into(), _ => "off".into() };
                        s.settings.playback.repeat_mode = match s.repeat.as_str() { "all" => RepeatMode::All, "one" => RepeatMode::One, _ => RepeatMode::Off };
                        let _ = s.settings.save(&s.store);
                        ui.set_repeat_mode(s.repeat.clone().into());
                        persist_playback(&mut s);
                        changed = true;
                    }
                    "like" => {
                        if let Some(track) = s.current.clone() {
                            let next = if s.store.rating_of(&track.id) == LikeStatus::Like { LikeStatus::None } else { LikeStatus::Like };
                            let _ = s.store.set_rating(&track, next);
                            s.liked_current = next == LikeStatus::Like;
                            if next == LikeStatus::Like { s.disliked_current = false; }
                            ui.set_liked_current(s.liked_current);
                            ui.set_disliked_current(s.disliked_current);
                            changed = true;
                        }
                    }
                    "dislike" => {
                        if let Some(track) = s.current.clone() {
                            let next = if s.store.rating_of(&track.id) == LikeStatus::Dislike { LikeStatus::None } else { LikeStatus::Dislike };
                            let _ = s.store.set_rating(&track, next);
                            s.disliked_current = next == LikeStatus::Dislike;
                            if next == LikeStatus::Dislike { s.liked_current = false; ui.set_liked_current(false); }
                            ui.set_disliked_current(s.disliked_current);
                            changed = true;
                        }
                    }
                    "login_cancel" => {
                        s.login_busy = false;
                        s.login_status = "Sign-in cancelled".into();
                        changed = true;
                    }
                    other if other.starts_with("cookie:") => {
                        let cookie = other["cookie:".len()..].trim().to_string();
                        s.login_busy = true;
                        s.login_code.clear();
                        s.login_url.clear();
                        s.login_status = "Completing sign-in...".into();
                        let catalog = s.catalog.clone(); let tx = s.tx.clone();
                        s.runtime.spawn(async move {
                            let res = async {
                                catalog.set_auth_cookie(&cookie).await.map_err(|e| format!("{e:#}"))?;
                                let profile = catalog.account_profile_cookie(&cookie).await
                                    .unwrap_or_else(|_| ("Google account".to_string(), None));
                                Ok::<_, String>(profile)
                            }.await;
                            let _ = tx.send(Event::CookieLogin(cookie, res));
                        });
                        changed = true;
                    }
                    other if other.starts_with("wallpaper:") => {
                        let path = other["wallpaper:".len()..].to_string();
                        if !path.trim().is_empty() {
                            let name = std::path::Path::new(&path).file_stem().and_then(|v| v.to_str()).unwrap_or("Wallpaper").to_string();
                            let _ = s.settings.appearance.add_wallpaper(path.clone(), name, WallpaperMediaKind::Photo);
                            let _ = s.settings.save(&s.store);
                            spawn_wallpaper(&mut s, &path);
                            ui.set_status(tr("Wallpaper updated", "Обои обновлены").into());
                            changed = true;
                        }
                    }
                    other => {
                        if let Some(ms) = other.strip_prefix("seek:").and_then(|v| v.parse::<i64>().ok()) {
                            let target = (ms.max(0) as f64) / 1000.0;
                            if s.track_loaded { s.audio.seek(target); } else { s.pending_start_secs = target; }
                            s.position_secs = target;
                            if let Some(track) = &s.current {
                                let dur = if s.duration_secs > 0.0 { s.duration_secs } else { track.duration_secs.unwrap_or(0) as f64 };
                                if dur > 0.0 { s.position = (target / dur).clamp(0.0, 1.0) as f32; ui.set_position(s.position); }
                            }
                            ui.set_position_text(format_secs(target).into());
                            persist_playback(&mut s);
                            changed = true;
                        }
                    }
                }
            }
            while let Ok(event) = rx.try_recv() {
                changed = true;
                match event {
                    Event::Home(res) => {
                        s.home_ready = true;
                        ui.set_home_ready(true);
                        ui.set_loading(false);
                        match res {
                            Ok(feed) => {
                                s.shelves = feed.sections.into_iter().filter(|x| !x.cards.is_empty()).collect();
                                s.quick = feed.quick_picks;
                                s.home_continuation = feed.continuation.clone().filter(|c| !c.trim().is_empty());
                                s.home_more_loading = false;
                                // local personalisation shelves are assembled by shared core / host
                                let mut local: Vec<HomeSection> = Vec::new();
                                let recent = s.store.recent_tracks(18).unwrap_or_default();
                                if recent.len() >= 3 { local.push(HomeSection { title: localize_title("Jump back in"), cards: recent.into_iter().map(aira_core::catalog::card_from_track).collect() }); }
                                let followed: Vec<Card> = s.store.followed_artists(18).unwrap_or_default().into_iter().map(|a| Card { key: format!("artist:{}", a.id), kind: CardKind::Artist, id: a.id, title: a.name, subtitle: tr("Artist", "Исполнитель").into(), thumbnail: a.thumbnail, round: true, track: None, playlist_id: None }).collect();
                                if !followed.is_empty() { local.push(HomeSection { title: localize_title("Artists you follow"), cards: followed }); }
                                let albums: Vec<Card> = s.store.saved_albums(18).unwrap_or_default().into_iter().filter(|c| c.kind == CardKind::Album).collect();
                                if !albums.is_empty() { local.push(HomeSection { title: localize_title("Albums in your library"), cards: albums }); }
                                if !local.is_empty() { local.append(&mut s.shelves); s.shelves = local; }
                                ui.set_status("".into());
                                request_models(&mut s);
                            }
                            Err(e) => { ui.set_status(e.into()); }
                        }
                    }
                    Event::HomeMore(res) => {
                        s.home_more_loading = false;
                        ui.set_loading(false);
                        match res {
                            Ok(feed) => {
                                for sec in feed.sections.into_iter().filter(|x| !x.cards.is_empty()) { s.shelves.push(sec); }
                                s.home_continuation = feed.continuation.clone().filter(|c| !c.trim().is_empty());
                                request_models(&mut s);
                            }
                            Err(e) => { ui.set_status(e.into()); }
                        }
                    }
                    Event::Search(res) => {
                        ui.set_loading(false);
                        match res {
                            Ok(r) => {
                                s.search_tracks = r.tracks; s.search_videos = r.videos; s.search_albums = r.albums;
                                s.search_artists = r.artists; s.search_playlists = r.playlists;
                                rebuild_search(&mut s); request_models(&mut s);
                            }
                            Err(e) => { ui.set_status(e.into()); }
                        }
                    }
                    Event::Detail(res) => {
                        ui.set_loading(false);
                        match res {
                            Ok(page) => {
                                s.detail_title = page.title; s.detail_subtitle = page.subtitle;
                                s.detail_kind = page.kind.as_str().to_string(); s.detail_id = page.id.clone();
                                s.detail_cover = page.cover.clone();
                                s.detail_description = page.description.clone();
                                s.detail_rename.clear();
                                s.detail_following = page.kind == CardKind::Artist && s.store.is_followed_artist(&page.id);
                                s.detail_saved = match page.kind { CardKind::Playlist => s.store.is_saved_playlist(&page.id), CardKind::Album => s.store.is_saved_album(&page.id), _ => false };
                                s.detail = page.tracks.into_iter().map(aira_core::catalog::card_from_track).collect();
                                s.detail_loaded = true; s.page = "detail".into();
                                ui.set_detail_items(card_items(&s.detail, &s));
                                let url = page.cover; if let Some(u) = url { spawn_cover(&mut s, &u); }
                                request_models(&mut s);
                            }
                            Err(e) => { ui.set_status(e.into()); s.page = s.return_page.clone(); ui.set_page(s.page.clone().into()); }
                        }
                    }
                    Event::Explore(res) => {
                        ui.set_loading(false);
                        match res {
                            Ok((feed, genres)) => {
                                s.explore_shelves = feed.sections.into_iter().filter(|x| !x.cards.is_empty()).collect();
                                s.genres = genres;
                                s.explore_loaded = true;
                                request_models(&mut s);
                            }
                            Err(e) => { ui.set_status(format!("Explore: {e}").into()); }
                        }
                    }
                    Event::Genre(res) => {
                        ui.set_loading(false);
                        match res {
                            Ok(page) => {
                                s.detail_title = page.title.clone(); s.detail_subtitle = "Genre".into();
                                s.detail_kind = "genre".into(); s.detail_id = page.id;
                                let cards: Vec<Card> = page.sections.into_iter().flat_map(|sec| sec.cards).collect();
                                s.detail = cards;
                                s.detail_loaded = true; s.page = "detail".into();
                                request_models(&mut s);
                            }
                            Err(e) => { ui.set_status(format!("Genre: {e}").into()); s.page = s.return_page.clone(); ui.set_page(s.page.clone().into()); }
                        }
                    }
                    Event::Lyrics(id, res) => {
                        let is_current = s.current.as_ref().map(|t| t.id == id).unwrap_or(false);
                        if is_current {
                            s.lyrics_loading = false;
                            match res {
                                Ok(data) => {
                                    let body = data.body.trim().to_string();
                                    let footer = data.footer.trim().to_string();
                                    s.lyrics_text = if footer.is_empty() { body } else if body.is_empty() { footer } else { format!("{body}\n\n{footer}") };
                                    s.lyrics_lines.clear(); s.lyrics_timed = false; s.lyrics_active = -1;
                                }
                                Err(e) => { platform::log(&format!("lyrics error: {e}")); s.lyrics_text.clear(); s.lyrics_lines.clear(); s.lyrics_timed = false; s.lyrics_active = -1; }
                            }
                        }
                    }
                    Event::TimedLyrics(id, prov, res) => {
                        let is_current = s.current.as_ref().map(|t| t.id == id).unwrap_or(false);
                        if is_current {
                            s.lyrics_loading = false;
                            match res {
                                Ok(doc) => {
                                    let timed = doc.lines.iter().any(|l| l.end_ms > l.start_ms || l.start_ms > 0);
                                    s.lyrics_text = doc.lines.iter().map(|l| l.words.trim()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join("\n");
                                    s.lyrics_lines = doc.lines.clone();
                                    s.lyrics_timed = timed;
                                    s.lyrics_active = if timed { active_lyric_index(&s.lyrics_lines, (s.position_secs.max(0.0) * 1000.0) as u64) } else { -1 };
                                    let pid = if prov == "better_lyrics" { LyricsProviderId::BetterLyrics } else { LyricsProviderId::Lrclib };
                                    let _ = aira_core::lyrics::save_cached(&s.store, &id, pid, "", &doc);
                                }
                                Err(e) => { platform::log(&format!("timed lyrics error: {e}")); s.lyrics_lines.clear(); s.lyrics_timed = false; s.lyrics_active = -1; }
                            }
                        }
                    }
                    Event::Downloaded(res) => {
                        match res {
                            Ok(rec) => {
                                let id = rec.track.id.clone();
                                let _ = s.store.save_download(&rec);
                                fetch_library(&mut s);
                                if s.current.as_ref().map(|t| t.id == id).unwrap_or(false) { s.downloaded_current = true; }
                                ui.set_status(tr("Saved for offline playback", "Сохранено для офлайн-прослушивания").into());
                            }
                            Err(e) => { ui.set_status(format!("Download: {e}").into()); }
                        }
                    }
                    Event::Radio(seq, res) => {
                        if seq != s.play_seq { continue; }
                        match res {
                            Ok(tracks) if !tracks.is_empty() => {
                                let cards: Vec<Card> = tracks.iter().cloned().map(aira_core::catalog::card_from_track).collect();
                                ui.set_status(tr("Radio ready", "Радио готово").into());
                                drop(s);
                                play_track_at(&ui, &st, &tracks, 0, cards);
                                s = st.borrow_mut();
                            }
                            Ok(_) => { ui.set_status(tr("No radio tracks found", "Радио не нашло треков").into()); }
                            Err(e) => { ui.set_status(format!("Radio: {e}").into()); }
                        }
                    }
                    Event::LoginCode(seq, code, url) => {
                        if seq != s.login_seq { continue; }
                        s.login_code = code;
                        s.login_url = url.clone();
                        s.login_status = "Complete sign-in in the browser, then return to Aira.".into();
                        crate::ejs_bridge::open_url(&url);
                    }
                    Event::LoginDone(seq, res) => {
                        if seq != s.login_seq { continue; }
                        s.login_busy = false;
                        s.login_code.clear();
                        s.login_url.clear();
                        match res {
                            Ok((name, thumb)) => {
                                s.account_logged_in = true;
                                s.account_name = if name.trim().is_empty() { "Google account".into() } else { name };
                                s.account_thumb = thumb.clone().unwrap_or_default();
                                s.settings.account.logged_in = true;
                                s.settings.account.account_name = s.account_name.clone();
                                s.settings.account.account_thumb_url = s.account_thumb.clone();
                                let _ = s.settings.save(&s.store);
                                s.login_status = format!("Signed in as {}", s.account_name);
                                if let Some(url) = thumb { spawn_cover(&mut s, &url); }
                            }
                            Err(e) => { s.login_status = format!("Sign-in failed: {e}"); }
                        }
                    }
                    Event::CookieLogin(cookie, res) => {
                        s.login_busy = false;
                        match res {
                            Ok((name, thumb)) => {
                                s.account_logged_in = true;
                                s.account_name = if name.trim().is_empty() { "Google account".into() } else { name };
                                s.account_thumb = thumb.clone().unwrap_or_default();
                                s.settings.account.logged_in = true;
                                s.settings.account.cookie = cookie;
                                s.settings.account.account_name = s.account_name.clone();
                                s.settings.account.account_thumb_url = s.account_thumb.clone();
                                let _ = s.settings.save(&s.store);
                                s.login_status = format!("Signed in as {}", s.account_name);
                                if let Some(url) = thumb { spawn_cover(&mut s, &url); }
                            }
                            Err(e) => { s.login_status = format!("Sign-in failed: {e}"); }
                        }
                    }
                    Event::Wallpaper(path, raw, w, h) => {
                        if s.settings.appearance.background_image.trim() == path.trim() {
                            let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
                            for (px, chunk) in buf.make_mut_slice().iter_mut().zip(raw.chunks_exact(4)) {
                                *px = Rgba8Pixel { r: chunk[0], g: chunk[1], b: chunk[2], a: chunk[3] };
                            }
                            s.wallpaper_image = Some(Image::from_rgba8(buf));
                        }
                    }
                    Event::Suggestions(q, res) => {
                        if q == s.search_query {
                            match res {
                                Ok(sug) => {
                                    s.suggestions = sug.terms.into_iter().take(8).collect();
                                    ui.set_suggestion_terms(ModelRc::new(VecModel::from(s.suggestions.iter().cloned().map(Into::into).collect::<Vec<_>>())));
                                }
                                Err(_) => { s.suggestions.clear(); ui.set_suggestion_terms(ModelRc::new(VecModel::default())); }
                            }
                        }
                    }
                    Event::QueueExtend(seq, res) => {
                        if seq != s.play_seq { continue; }
                        match res {
                            Ok(tracks) if !tracks.is_empty() => {
                                let mut added = 0usize;
                                for tr in tracks {
                                    if s.queue.iter().any(|t| t.id == tr.id) { continue; }
                                    s.queue_cards.push(aira_core::catalog::card_from_track(tr.clone()));
                                    s.queue.push(tr);
                                    added += 1;
                                }
                                if added > 0 {
                                    let idx = s.queue_index.map(|i| i + 1).unwrap_or(0).min(s.queue.len().saturating_sub(1));
                                    let (tracks, qc) = (s.queue.clone(), s.queue_cards.clone());
                                    ui.set_status(if RUSSIAN.load(Ordering::Relaxed) { format!("Добавлено треков радио: {added}") } else { format!("Added {added} radio tracks") }.into());
                                    drop(s);
                                    play_track_at(&ui, &st, &tracks, idx, qc);
                                    s = st.borrow_mut();
                                } else {
                                    ui.set_status(tr("No new radio tracks found", "Новых треков для радио не найдено").into());
                                    s.playing = false; ui.set_playing(false); changed = true;
                                }
                            }
                            Ok(_) => { ui.set_status(tr("No radio tracks found", "Радио не нашло треков").into()); s.playing = false; ui.set_playing(false); changed = true; }
                            Err(e) => { ui.set_status(format!("Radio: {e}").into()); s.playing = false; ui.set_playing(false); changed = true; }
                        }
                    }
                    Event::Cover(url, raw, w, h) => {
                        let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
                        for (px, chunk) in buf.make_mut_slice().iter_mut().zip(raw.chunks_exact(4)) {
                            *px = Rgba8Pixel { r: chunk[0], g: chunk[1], b: chunk[2], a: chunk[3] };
                        }
                        s.images.insert(url, Image::from_rgba8(buf));
                    }
                    Event::Preloaded(key, res) => {
                        s.resolving.remove(&key);
                        match res {
                            Ok(url) => { s.stream_cache.insert(key, CachedStream { url, fetched_at: Instant::now() }); }
                            Err(e) => { platform::log(&format!("preload failed: {e}")); }
                        }
                    }
                    Event::Audio(seq, used_cache, res) => {
                        if seq != s.play_seq { continue; }
                        s.play_loading = false;
                        match res {
                            Ok(()) => {
                                s.track_loaded = true;
                                s.playing = true;
                                s.track_started = Some(Instant::now());
                                let start = s.pending_start_secs.max(0.0);
                                if start > 0.001 { s.audio.seek(start); }
                                s.pending_start_secs = 0.0;
                                s.media_last_sec = -1;
                                if let Some(track) = s.current.clone() { let _ = s.store.add_recent(&track); }
                                ui.set_status("".into());
                                persist_playback(&mut s);
                                schedule_preload(&mut s);
                            }
                            Err(e) => {
                                platform::log(&format!("playback error: {e}"));
                                ui.set_status(format!("Playback: {e}").into());
                                if used_cache {
                                    let quality = s.settings.playback.audio_quality.as_str().to_string();
                                    if let Some(id) = s.current.as_ref().map(|t| t.id.clone()) {
                                        let key = stream_key(&id, &quality);
                                        s.stream_cache.remove(&key);
                                    }
                                    let retry = s.pending_start_secs;
                                    let tracks = s.queue.clone(); let idx = s.queue_index.unwrap_or(0); let qc = s.queue_cards.clone();
                                    s.play_loading = false;
                                    drop(s);
                                    play_track_at_from(&ui, &st, &tracks, idx, qc, retry);
                                    s = st.borrow_mut();
                                }
                            }
                        }
                    }
                }
            }
            if let Some((q, at)) = s.suggestion_pending.clone() {
                if at.elapsed() >= Duration::from_millis(250) {
                    s.suggestion_pending = None;
                    if !q.trim().is_empty() {
                        let catalog = s.catalog.clone(); let tx = s.tx.clone();
                        s.runtime.spawn(async move {
                            let res = catalog.suggestions(&q).await.map_err(|e| format!("{e:#}"));
                            let _ = tx.send(Event::Suggestions(q, res));
                        });
                    }
                }
            }
            if media_completed {
                if s.settings.playback.sleep_timer_end_of_track {
                    s.playing = false;
                    s.position = 1.0;
                    s.settings.playback.sleep_timer_minutes = 0;
                    s.settings.playback.sleep_timer_deadline_epoch = None;
                    s.settings.playback.sleep_timer_end_of_track = false;
                    let _ = s.settings.save(&s.store);
                    ui.set_playing(false);
                    ui.set_position(1.0);
                    ui.set_status(tr("Sleep timer stopped playback", "Таймер сна остановил воспроизведение").into());
                    persist_playback(&mut s);
                    changed = true;
                } else if s.repeat == "one" && s.current.is_some() {
                    s.audio.seek(0.0);
                    s.audio.resume();
                    s.playing = true;
                    s.position = 0.0;
                    s.position_secs = 0.0;
                    s.media_last_sec = -1;
                    s.track_started = Some(std::time::Instant::now());
                    ui.set_playing(true);
                    ui.set_position(0.0);
                    ui.set_position_text("0:00".into());
                    persist_playback(&mut s);
                    changed = true;
                } else if let Some(idx) = next_queue_index(&s, true) {
                    let (tracks, qc) = (s.queue.clone(), s.queue_cards.clone());
                    drop(s);
                    play_track_at(&ui, &st, &tracks, idx, qc);
                    s = st.borrow_mut();
                } else if s.settings.playback.endless_queue && s.current.is_some() {
                    if let Some(track) = s.current.clone() {
                        let catalog = s.catalog.clone(); let tx = s.tx.clone(); let seq = s.play_seq; let vid = track.id.clone();
                        ui.set_status(tr("Extending queue with radio...", "Дополняем очередь радио...").into());
                        s.runtime.spawn(async move {
                            let res = catalog.radio_tracks(&vid).await.map_err(|e| format!("{e:#}"));
                            let _ = tx.send(Event::QueueExtend(seq, res));
                        });
                    }
                } else {
                    s.playing = false;
                    s.position = 1.0;
                    ui.set_playing(false);
                    ui.set_position(1.0);
                    persist_playback(&mut s);
                    changed = true;
                }
            }
            if media_next != 0 {
                let target = if media_next > 0 {
                    next_queue_index(&s, true).or_else(|| s.queue_index)
                } else {
                    next_queue_index(&s, false)
                };
                if let Some(idx) = target {
                    let (tracks, qc) = (s.queue.clone(), s.queue_cards.clone());
                    drop(s);
                    play_track_at(&ui, &st, &tracks, idx, qc);
                    s = st.borrow_mut();
                }
            }
            if media_back {
                drop(s);
                go_back(&ui, &st);
                s = st.borrow_mut();
            }
            if s.playing {
                if let Some(deadline) = s.settings.playback.sleep_timer_deadline_epoch {
                    if now_epoch() >= deadline {
                        s.audio.pause();
                        s.playing = false;
                        s.settings.playback.sleep_timer_minutes = 0;
                        s.settings.playback.sleep_timer_deadline_epoch = None;
                        s.settings.playback.sleep_timer_end_of_track = false;
                        let _ = s.settings.save(&s.store);
                        ui.set_playing(false);
                        ui.set_status(tr("Sleep timer stopped playback", "Таймер сна остановил воспроизведение").into());
                        changed = true;
                    }
                }
            }
            if s.playing { if let Some(start) = s.track_started {
                let pos = s.audio.position();
                s.position_secs = pos; let dur = s.audio.duration().unwrap_or(s.duration_secs);
                if dur > 0.0 { s.duration_secs = dur; s.position = (pos / dur).clamp(0.0, 1.0) as f32; ui.set_position(s.position); }
                ui.set_position_text(format_secs(pos).into()); ui.set_duration_text(format_secs(dur).into());
                update_lyrics_tick(&ui, &mut s);
                let sec_now = pos as i64;
                if sec_now != s.media_last_sec {
                    s.media_last_sec = sec_now;
                    push_media_notification(&s);
                }
                if s.last_persist_at.map(|t| t.elapsed() >= Duration::from_secs(5)).unwrap_or(true) {
                    persist_playback(&mut s);
                }
            } }
            if changed {
                refresh_ui(&ui, &s);
            }
        });
    }
    platform::log("entering ui.run()");
    if let Err(e) = ui.run() { platform::log(&format!("ui.run failed: {e:?}")); }
}

fn install_callbacks(ui: &MobileWindow, state: &Rc<RefCell<State>>) {
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_nav(move |tab| {
        let Some(ui) = weak.upgrade() else { return; };
        let tab = tab.to_string();
        let mut s = st.borrow_mut();
        if tab == "library" { fetch_library(&mut s); }
        s.lyrics_fullscreen = false;
        if tab == "wave" { refresh_wave(&mut s); }
        s.page = tab.clone(); s.detail_loaded = false;
        if tab == "search" { s.search.clear(); s.search_tracks.clear(); s.search_videos.clear(); s.search_albums.clear(); s.search_artists.clear(); s.search_playlists.clear(); ui.set_search_text("".into()); }
        request_models(&mut s);
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_nav_back(move || {
        let Some(ui) = weak.upgrade() else { return; };
        go_back(&ui, &st);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_search_edited(move |text| {
        let Some(ui) = weak.upgrade() else { return; };
        let text = text.to_string();
        let mut s = st.borrow_mut();
        s.search_query = text.trim().to_string();
        if s.search_query.is_empty() {
            s.search.clear(); ui.set_search_results(card_items(&s.search, &s));
            s.suggestions.clear(); s.suggestion_pending = None;
            ui.set_suggestion_terms(ModelRc::new(VecModel::default()));
        } else if s.search_query.chars().count() >= 2 {
            s.suggestion_pending = Some((s.search_query.clone(), Instant::now()));
        } else {
            s.suggestions.clear(); s.suggestion_pending = None;
            ui.set_suggestion_terms(ModelRc::new(VecModel::default()));
        }
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_search_submitted(move |q| {
        let Some(ui) = weak.upgrade() else { return; };
        let q = q.to_string();
        ui.set_search_text(q.clone().into());
        { let mut s = st.borrow_mut(); s.page = "search".into(); s.search.clear(); s.search_query = q.trim().to_string(); s.suggestions.clear(); s.suggestion_pending = None; ui.set_suggestion_terms(ModelRc::new(VecModel::default())); ui.set_search_results(card_items(&s.search, &s)); }
        spawn_search(&ui, &st, q);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_search_tab_changed(move |tab| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        s.search_tab = tab.to_string();
        rebuild_search(&mut s);
        request_models(&mut s);
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_theme_chosen(move |id| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let preset_key = id.strip_prefix("builtin:").unwrap_or(&id).to_string();
        if let Some(input) = aira_core::theme::builtin_preset_input(&preset_key) {
            let a = &mut s.settings.appearance;
            a.theme_mode = input.mode;
            a.primary_color = input.primary;
            a.background_color = input.background;
            a.surface_color = input.surface;
            a.text_color = input.text;
            a.secondary_text_color = input.secondary_text;
            a.theme_overrides.clear();
            a.theme_active_preset = format!("builtin:{preset_key}");
            let _ = s.settings.save(&s.store);
            apply_theme(&ui, &s.settings);
            refresh_ui(&ui, &s);
        }
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_clear_history(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let s = st.borrow(); let _ = s.store.clear_search_history();
        ui.set_recent_searches(ModelRc::new(VecModel::from(Vec::<slint::SharedString>::new())));
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_card_activated(move |list, index| {
        let Some(ui) = weak.upgrade() else { return; };
        let list = list.to_string();
        activate_card(&ui, &st, &list, index);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_toggle_play(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        if s.play_loading || s.current.is_none() { return; }
        if !s.track_loaded {
            let tracks = s.queue.clone(); let idx = s.queue_index.unwrap_or(0); let qc = s.queue_cards.clone();
            let pos = s.pending_start_secs.max(s.position_secs);
            drop(s);
            play_track_at_from(&ui, &st, &tracks, idx, qc, pos);
            return;
        }
        if s.playing { s.audio.pause(); s.playing = false; } else { s.audio.resume(); s.playing = true; }
        persist_playback(&mut s);
        ui.set_playing(s.playing);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_next_track(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let (tracks, idx, qc) = { let s = st.borrow(); (s.queue.clone(), next_queue_index(&s, true).or(s.queue_index).unwrap_or(0), s.queue_cards.clone()) };
        play_track_at(&ui, &st, &tracks, idx, qc);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_prev_track(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let (tracks, idx, qc) = { let s = st.borrow(); (s.queue.clone(), next_queue_index(&s, false).unwrap_or(0), s.queue_cards.clone()) };
        play_track_at(&ui, &st, &tracks, idx, qc);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_toggle_like(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let Some(track) = s.current.clone() else { return; };
        let next = if s.liked_current { LikeStatus::None } else { LikeStatus::Like };
        let _ = s.store.set_rating(&track, next);
        s.liked_current = next == LikeStatus::Like;
        if s.liked_current { s.disliked_current = false; }
        fetch_library(&mut s);
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_toggle_dislike(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let Some(track) = s.current.clone() else { return; };
        let next = if s.disliked_current { LikeStatus::None } else { LikeStatus::Dislike };
        let _ = s.store.set_rating(&track, next);
        s.disliked_current = next == LikeStatus::Dislike;
        if s.disliked_current { s.liked_current = false; }
        fetch_library(&mut s);
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_toggle_shuffle(move || { let Some(ui) = weak.upgrade() else { return; }; let mut s = st.borrow_mut(); s.shuffle = !s.shuffle; s.settings.playback.shuffle = s.shuffle; let _ = s.settings.save(&s.store); ui.set_shuffle(s.shuffle); persist_playback(&mut s); });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_cycle_repeat(move || { let Some(ui) = weak.upgrade() else { return; }; let mut s = st.borrow_mut(); s.repeat = match s.repeat.as_str() { "off" => "all".into(), "all" => "one".into(), _ => "off".into() }; s.settings.playback.repeat_mode = match s.repeat.as_str() { "all" => RepeatMode::All, "one" => RepeatMode::One, _ => RepeatMode::Off }; let _ = s.settings.save(&s.store); ui.set_repeat_mode(s.repeat.clone().into()); persist_playback(&mut s); });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_seek(move |f| { let Some(ui) = weak.upgrade() else { return; }; let mut s = st.borrow_mut(); let dur = if s.duration_secs > 0.0 { s.duration_secs } else { s.current.as_ref().and_then(|t| t.duration_secs).map(|d| d as f64).unwrap_or(0.0) }; let target = (f as f64).clamp(0.0, 1.0) * dur; if s.track_loaded { s.audio.seek(target); } else { s.pending_start_secs = target; } s.position = f.clamp(0.0, 1.0); s.position_secs = target; ui.set_position(s.position); ui.set_position_text(format_secs(target).into()); persist_playback(&mut s); });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_open_now(move || { let Some(ui) = weak.upgrade() else { return; }; let mut s = st.borrow_mut(); if s.page != "now" { s.return_page = s.page.clone(); } s.page = "now".into(); s.now_panel = String::new(); ui.set_queue_open(false); refresh_ui(&ui, &s); });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_refresh_home(move || { let Some(ui) = weak.upgrade() else { return; }; { let mut s = st.borrow_mut(); s.home_continuation = None; s.home_more_loading = false; } spawn_home(&ui, &st); });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_load_more_home(move || { let Some(ui) = weak.upgrade() else { return; }; spawn_home_more(&ui, &st); });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_queue_remove(move |index| {
        let Some(ui) = weak.upgrade() else { return; };
        let idx = index.max(0) as usize;
        let mut s = st.borrow_mut();
        if idx >= s.queue.len() || s.queue_index == Some(idx) { return; }
        s.queue.remove(idx);
        if idx < s.queue_cards.len() { s.queue_cards.remove(idx); }
        if let Some(cur) = s.queue_index.as_mut() {
            if idx < *cur { *cur -= 1; }
        }
        persist_playback(&mut s);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_open_explore(move || {
        let Some(ui) = weak.upgrade() else { return; };
        {
            let mut s = st.borrow_mut();
            if s.page != "explore" { s.return_page = s.page.clone(); }
            s.page = "explore".into();
            refresh_ui(&ui, &s);
        }
        spawn_explore(&ui, &st);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_toggle_lyrics_fullscreen(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        s.lyrics_fullscreen = !s.lyrics_fullscreen;
        if s.lyrics_fullscreen && s.now_panel != "lyrics" { s.now_panel = "lyrics".into(); }
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_now_panel_chosen(move |panel| {
        let Some(ui) = weak.upgrade() else { return; };
        let panel = panel.to_string();
        let (want_lyrics, current_track) = {
            let mut s = st.borrow_mut();
            if s.now_panel == panel { s.now_panel.clear(); } else { s.now_panel = panel.clone(); }
            let want = s.now_panel == "lyrics" && s.current.is_some();
            if want { s.lyrics_loading = true; s.lyrics_text.clear(); s.lyrics_lines.clear(); s.lyrics_timed = false; s.lyrics_active = -1; }
            (want, s.current.clone())
        };
        refresh_ui(&ui, &st.borrow());
        if want_lyrics { if let Some(track) = current_track { spawn_lyrics(&st, track); } }
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_download_current(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let Some(track) = s.current.clone() else { return; };
        if s.downloaded_current {
            if let Ok(Some(rec)) = s.store.download_record(&track.id) {
                let _ = std::fs::remove_file(&rec.file_path);
            }
            let _ = s.store.remove_download(&track.id);
            s.downloaded_current = false;
            fetch_library(&mut s);
            ui.set_status(tr("Removed offline download", "Офлайн-загрузка удалена").into());
            refresh_ui(&ui, &s);
            return;
        }
        let catalog = s.catalog.clone(); let tx = s.tx.clone(); let client = s.client.clone();
        let dir = s.data_dir.join("downloads");
        let quality = s.settings.playback.audio_quality.as_str().to_string();
        let track_id = track.id.clone();
        ui.set_status(tr("Downloading for offline playback...", "Загружаем для офлайн-прослушивания...").into());
        s.runtime.spawn(async move {
            let res = async {
                let media = catalog.resolve_media(&track_id, &quality, "720p", false).await?;
                let bytes = client.get(&media.audio_url).header("User-Agent", "Mozilla/5.0").send().await?.error_for_status()?.bytes().await?;
                std::fs::create_dir_all(&dir)?;
                let safe: String = track_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
                let path = dir.join(format!("{safe}.m4a"));
                std::fs::write(&path, &bytes)?;
                Ok::<_, anyhow::Error>(DownloadRecord {
                    track: track.clone(), file_path: path.to_string_lossy().to_string(),
                    quality, downloaded_at: now_epoch() as i64,
                })
            }.await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(Event::Downloaded(res));
        });
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_add_to_playlist(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let Some(track) = s.current.clone() else { return; };
        let pid = if let Some(pl) = s.local_playlists.first() {
            Some((pl.id, pl.name.clone()))
        } else {
            match s.store.create_playlist("Aira mix") {
                Ok(id) => Some((id, "Aira mix".to_string())),
                Err(_) => None,
            }
        };
        if let Some((id, name)) = pid {
            let added = s.store.add_track_to_playlist(id, &track).unwrap_or(false);
            fetch_library(&mut s);
            ui.set_status((if added { format!("Added to {name}") } else { format!("Already in {name}") }).into());
            refresh_ui(&ui, &s);
        }
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_start_radio(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let s = st.borrow();
        let Some(track) = &s.current else { return; };
        let catalog = s.catalog.clone(); let tx = s.tx.clone(); let seq = s.play_seq; let vid = track.id.clone();
        ui.set_status(tr("Building radio...", "Собираем радио...").into());
        s.runtime.spawn(async move {
            let res = catalog.radio_tracks(&vid).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(Event::Radio(seq, res));
        });
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_library_tab_changed(move |tab| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        s.library_tab = tab.to_string();
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_playlist_create(move |name| {
        let Some(ui) = weak.upgrade() else { return; };
        let name = name.trim().to_string();
        if name.is_empty() { return; }
        let mut s = st.borrow_mut();
        let _ = s.store.create_playlist(&name);
        s.playlist_name.clear();
        fetch_library(&mut s);
        ui.set_status(if RUSSIAN.load(Ordering::Relaxed) { format!("Создан плейлист {name}") } else { format!("Created playlist {name}") }.into());
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_playlist_delete(move |index| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let idx = index.max(0) as usize;
        let Some(pl) = s.local_playlists.get(idx).cloned() else { return; };
        let _ = s.store.delete_playlist(pl.id);
        fetch_library(&mut s);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_cycle_quality(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let next = match s.settings.playback.audio_quality {
            AudioQuality::High => AudioQuality::Medium,
            AudioQuality::Medium => AudioQuality::Low,
            AudioQuality::Low => AudioQuality::High,
        };
        s.settings.playback.audio_quality = next;
        let _ = s.settings.save(&s.store);
        ui.set_status(format!("{}: {}", tr("Stream quality", "Качество потока"), quality_label(next)).into());
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_cycle_sleep(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let cur = s.settings.playback.sleep_timer_minutes;
        let was_end = s.settings.playback.sleep_timer_end_of_track;
        let (next, end_of_track) = if was_end { (0, false) } else { match cur { 0 => (15, false), 15 => (30, false), 30 => (60, false), 60 => (120, false), 120 => (0, true), _ => (0, false) } };
        s.settings.playback.sleep_timer_minutes = next;
        s.settings.playback.sleep_timer_end_of_track = end_of_track;
        if next == 0 && !end_of_track {
            s.settings.playback.sleep_timer_deadline_epoch = None;
        } else {
            s.settings.playback.sleep_timer_deadline_epoch = if end_of_track { None } else { Some(now_epoch() + (next as u64) * 60) };
        }
        let _ = s.settings.save(&s.store);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_cycle_eq(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let names = aira_core::settings::EqualizerSettings::preset_names();
        if names.is_empty() { return; }
        let cur = names.iter().position(|n| *n == s.settings.equalizer.preset_name).unwrap_or(0);
        let next = names[(cur + 1) % names.len()];
        if s.settings.equalizer.apply_preset(next) {
            let _ = s.settings.save(&s.store);
            crate::ejs_bridge::audio_equalizer(s.settings.equalizer.enabled, &s.settings.equalizer.band_amps);
            refresh_ui(&ui, &s);
        }
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_eq_band_set(move |index, value| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        if index < 0 || index >= 10 { return; }
        let db = ((f32::from(value).clamp(-20.0, 20.0)) * 2.0).round() / 2.0;
        s.settings.equalizer.set_band_db(index as usize, db);
        let _ = s.settings.save(&s.store);
        crate::ejs_bridge::audio_equalizer(s.settings.equalizer.enabled, &s.settings.equalizer.band_amps);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_eq_preamp_set(move |value| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let db = ((f32::from(value) * 40.0 - 20.0) * 2.0).round() / 2.0;
        s.settings.equalizer.set_preamp_db(db);
        let _ = s.settings.save(&s.store);
        crate::ejs_bridge::audio_preamp(s.settings.equalizer.preamp);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_cycle_pitch(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        const STEPS: [i32; 9] = [-6, -3, -2, -1, 0, 1, 2, 3, 6];
        let cur = s.settings.playback.pitch_semitones;
        let idx = STEPS.iter().position(|v| *v == cur).unwrap_or(4);
        let next = STEPS[(idx + 1) % STEPS.len()];
        s.settings.playback.pitch_semitones = next;
        let _ = s.settings.save(&s.store);
        crate::ejs_bridge::audio_pitch(next as f32);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_set_volume(move |value| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let v = ((f32::from(value).clamp(0.0, 1.0)) * 100.0).round() / 100.0;
        s.settings.playback.player_volume = v;
        let _ = s.settings.save(&s.store);
        crate::ejs_bridge::audio_volume(v);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_toggle_eq(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        s.settings.equalizer.enabled = !s.settings.equalizer.enabled;
        let _ = s.settings.save(&s.store);
        crate::ejs_bridge::audio_equalizer(s.settings.equalizer.enabled, &s.settings.equalizer.band_amps);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_detail_play_all(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let (tracks, cards) = { let s = st.borrow(); (s.detail.iter().filter_map(|c| c.track.clone()).collect::<Vec<_>>(), s.detail.clone()) };
        if !tracks.is_empty() { play_track_at(&ui, &st, &tracks, 0, cards); }
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_detail_shuffle(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let (tracks, cards) = {
            let mut s = st.borrow_mut();
            s.shuffle = true;
            s.settings.playback.shuffle = true;
            let _ = s.settings.save(&s.store);
            (s.detail.iter().filter_map(|c| c.track.clone()).collect::<Vec<_>>(), s.detail.clone())
        };
        if tracks.is_empty() { return; }
        let n = now_epoch() as usize % tracks.len();
        let mut ordered = tracks.clone();
        ordered.rotate_left(n);
        play_track_at(&ui, &st, &ordered, 0, cards);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_detail_follow(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        if s.detail_kind != "artist" { return; }
        let next = !s.detail_following;
        let artist = FollowedArtist { id: s.detail_id.clone(), name: s.detail_title.clone(), thumbnail: s.detail_cover.clone() };
        let _ = s.store.set_followed_artist(&artist, next);
        s.detail_following = next;
        fetch_library(&mut s);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_detail_save(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let kind = match s.detail_kind.as_str() { "playlist" => CardKind::Playlist, "album" => CardKind::Album, _ => return };
        let next = !s.detail_saved;
        let card = Card {
            key: format!("{}:{}", kind.as_str(), s.detail_id), kind, id: s.detail_id.clone(),
            title: s.detail_title.clone(), subtitle: s.detail_subtitle.clone(),
            thumbnail: s.detail_cover.clone(), round: false, track: None, playlist_id: if kind == CardKind::Playlist { Some(s.detail_id.clone()) } else { None },
        };
        if kind == CardKind::Album { let _ = s.store.set_saved_album(&card, None, next); } else { let _ = s.store.set_saved_playlist(&card, next); }
        s.detail_saved = next;
        fetch_library(&mut s);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_detail_add_all(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let tracks: Vec<Track> = s.detail.iter().filter_map(|c| c.track.clone()).collect();
        if tracks.is_empty() { return; }
        let (pid, name) = if let Some(pl) = s.local_playlists.first() { (pl.id, pl.name.clone()) } else {
            match s.store.create_playlist("Aira mix") { Ok(id) => (id, "Aira mix".to_string()), Err(_) => return }
        };
        let mut added = 0usize;
        for t in &tracks { if s.store.add_track_to_playlist(pid, t).unwrap_or(false) { added += 1; } }
        fetch_library(&mut s);
        ui.set_status(if RUSSIAN.load(Ordering::Relaxed) { format!("Добавлено треков: {added} → {name}") } else { format!("Added {added} tracks to {name}") }.into());
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_detail_download_all(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let tracks: Vec<Track> = s.detail.iter().filter_map(|c| c.track.clone()).filter(|t| !s.store.is_downloaded(&t.id)).collect();
        if tracks.is_empty() { ui.set_status(tr("All tracks are already available offline", "Все треки уже доступны офлайн").into()); return; }
        let catalog = s.catalog.clone(); let tx = s.tx.clone(); let client = s.client.clone();
        let dir = s.data_dir.join("downloads");
        let quality = s.settings.playback.audio_quality.as_str().to_string();
        ui.set_status(if RUSSIAN.load(Ordering::Relaxed) { format!("Загружаем треков офлайн: {}...", tracks.len()) } else { format!("Downloading {} tracks for offline playback...", tracks.len()) }.into());
        s.runtime.spawn(async move {
            let _ = std::fs::create_dir_all(&dir);
            for track in tracks {
                let track_id = track.id.clone();
                let res = async {
                    let media = catalog.resolve_media(&track_id, &quality, "720p", false).await?;
                    let bytes = client.get(&media.audio_url).header("User-Agent", "Mozilla/5.0").send().await?.error_for_status()?.bytes().await?;
                    let safe: String = track_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
                    let path = dir.join(format!("{safe}.m4a"));
                    std::fs::write(&path, &bytes)?;
                    Ok::<_, anyhow::Error>(DownloadRecord { track: track.clone(), file_path: path.to_string_lossy().to_string(), quality: quality.clone(), downloaded_at: now_epoch() as i64 })
                }.await.map_err(|e| format!("{e:#}"));
                let _ = tx.send(Event::Downloaded(res));
            }
        });
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_wave_refresh(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        refresh_wave(&mut s);
        request_models(&mut s);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_open_account(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        if s.page != "account" { s.return_page = s.page.clone(); }
        s.page = "account".into();
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_login_browser(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        s.login_busy = true;
        s.login_status = "Sign in with your Google account in the browser window.".into();
        crate::ejs_bridge::start_browser_login();
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_login_manual_cookie(move |cookie_text| {
        let Some(ui) = weak.upgrade() else { return; };
        let cookie = cookie_text.trim().to_string();
        if cookie.is_empty() { ui.set_status(tr("Paste a YouTube Music cookie header first", "Сначала вставь cookie-заголовок YouTube Music").into()); return; }
        let mut s = st.borrow_mut();
        s.login_busy = true;
        s.login_status = "Signing in with cookie...".into();
        let catalog = s.catalog.clone(); let tx = s.tx.clone();
        s.runtime.spawn(async move {
            let res = async {
                catalog.set_auth_cookie(&cookie).await.map_err(|e| format!("{e:#}"))?;
                let profile = catalog.account_profile_cookie(&cookie).await
                    .unwrap_or_else(|_| ("Google account".to_string(), None));
                Ok::<_, String>(profile)
            }.await;
            let _ = tx.send(Event::CookieLogin(cookie, res));
        });
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_logout(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        s.login_seq = s.login_seq.wrapping_add(1);
        s.account_logged_in = false;
        s.account_name.clear();
        s.account_thumb.clear();
        s.settings.account.logged_in = false;
        s.settings.account.cookie.clear();
        s.settings.account.account_name.clear();
        s.settings.account.account_thumb_url.clear();
        s.login_busy = false;
        s.login_code.clear();
        s.login_url.clear();
        s.login_status = "Signed out".into();
        let _ = s.settings.save(&s.store);
        let catalog = s.catalog.clone();
        s.runtime.spawn(async move { let _ = catalog.auth_logout().await; });
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_pick_wallpaper(move || {
        let Some(ui) = weak.upgrade() else { return; };
        crate::ejs_bridge::pick_wallpaper();
        ui.set_status(tr("Choose an image from your gallery", "Выбери изображение из галереи").into());
        let _ = st;
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_clear_wallpaper(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let _ = s.settings.appearance.select_wallpaper("");
        let _ = s.settings.save(&s.store);
        s.wallpaper_image = None;
        s.wallpaper_loaded_path.clear();
        ui.set_status(tr("Wallpaper removed", "Обои удалены").into());
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_cycle_accent(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let cur = accent_key(&s.settings.appearance.primary_color);
        let idx = CUSTOM_ACCENTS.iter().position(|(n, _)| *n == cur).unwrap_or(0);
        let next = CUSTOM_ACCENTS[(idx + 1) % CUSTOM_ACCENTS.len()];
        let a = &mut s.settings.appearance;
        a.primary_color = next.1.to_string();
        a.theme_overrides.clear();
        a.theme_active_preset = "custom".into();
        let _ = s.settings.save(&s.store);
        apply_theme(&ui, &s.settings);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_cycle_speed(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let presets = [0.75f32, 1.0, 1.25, 1.5, 2.0];
        let cur = s.settings.playback.playback_speed;
        let pos = presets.iter().position(|v| (*v - cur).abs() < 0.01).unwrap_or(1);
        let next = presets[(pos + 1) % presets.len()];
        s.settings.playback.playback_speed = next;
        let _ = s.settings.save(&s.store);
        crate::ejs_bridge::audio_speed(next);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_toggle_normalize(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        s.settings.playback.normalize_volume = !s.settings.playback.normalize_volume;
        let _ = s.settings.save(&s.store);
        crate::ejs_bridge::audio_normalize(s.settings.playback.normalize_volume);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_clear_play_history(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let _ = s.store.clear_play_history();
        let _ = s.store.clear_recent();
        fetch_library(&mut s);
        refresh_wave(&mut s);
        ui.set_status(tr("Play history cleared", "История прослушиваний очищена").into());
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_clear_downloads(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        for rec in s.store.downloaded_tracks(1000).unwrap_or_default() {
            let _ = std::fs::remove_file(&rec.file_path);
            let _ = s.store.remove_download(&rec.track.id);
        }
        s.downloaded_current = false;
        fetch_library(&mut s);
        ui.set_status(tr("Downloads removed", "Загрузки удалены").into());
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_open_theme_editor(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        if s.page != "theme" { s.return_page = s.page.clone(); }
        s.page = "theme".into();
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_theme_accent_chosen(move |color| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let color = color.trim().to_ascii_lowercase();
        let a = &mut s.settings.appearance;
        a.primary_color = color;
        a.theme_overrides.clear();
        a.theme_active_preset = "custom".into();
        let _ = s.settings.save(&s.store);
        apply_theme(&ui, &s.settings);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_theme_bg_chosen(move |color| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let color = color.trim().to_ascii_lowercase();
        let (surface, mode, text) = surface_for_bg(&color);
        let a = &mut s.settings.appearance;
        a.background_color = color.clone();
        a.surface_color = surface.to_string();
        a.theme_mode = mode;
        a.text_color = text.to_string();
        a.secondary_text_color = "auto".into();
        a.theme_overrides.clear();
        a.theme_active_preset = "custom".into();
        let _ = s.settings.save(&s.store);
        apply_theme(&ui, &s.settings);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_theme_text_chosen(move |color| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let a = &mut s.settings.appearance;
        a.text_color = color.trim().to_ascii_lowercase();
        a.secondary_text_color = "auto".into();
        a.theme_overrides.clear();
        a.theme_active_preset = "custom".into();
        let _ = s.settings.save(&s.store);
        apply_theme(&ui, &s.settings);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_theme_surface_chosen(move |color| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let color = color.trim().to_ascii_lowercase();
        let a = &mut s.settings.appearance;
        a.surface_color = color;
        a.theme_overrides.clear();
        a.theme_active_preset = "custom".into();
        let _ = s.settings.save(&s.store);
        apply_theme(&ui, &s.settings);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_theme_secondary_chosen(move |color| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let color = color.trim().to_ascii_lowercase();
        let a = &mut s.settings.appearance;
        a.secondary_text_color = color;
        a.theme_overrides.clear();
        a.theme_active_preset = "custom".into();
        let _ = s.settings.save(&s.store);
        apply_theme(&ui, &s.settings);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_theme_hex_submit(move |kind, raw| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let Some(parsed) = aira_core::theme::parse_hex(raw.as_str()) else {
            ui.set_status(tr("Invalid hex color (use #RRGGBB)", "Неверный HEX-цвет (нужен #RRGGBB)").into());
            refresh_ui(&ui, &s);
            return;
        };
        let color = format!("#{:02x}{:02x}{:02x}", parsed.r, parsed.g, parsed.b);
        let luminance = 0.2126 * (parsed.r as f32 / 255.0) + 0.7152 * (parsed.g as f32 / 255.0) + 0.0722 * (parsed.b as f32 / 255.0);
        let a = &mut s.settings.appearance;
        match kind.as_str() {
            "accent" => a.primary_color = color.clone(),
            "bg" => { a.background_color = color.clone(); a.theme_mode = if luminance > 0.55 { ThemeMode::Light } else { ThemeMode::Dark }; }
            "surface" => a.surface_color = color.clone(),
            "text" => a.text_color = color.clone(),
            "secondary" => a.secondary_text_color = color.clone(),
            _ => return,
        }
        a.theme_overrides.clear();
        a.theme_active_preset = "custom".into();
        let _ = s.settings.save(&s.store);
        ui.set_status(format!("{}: {color}", tr("Theme color updated", "Цвет темы обновлён")).into());
        apply_theme(&ui, &s.settings);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_theme_reset(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let active = s.settings.appearance.theme_active_preset.clone();
        let mut base = active.strip_prefix("builtin:").map(|v| v.to_string());
        if base.is_none() {
            base = s.settings.appearance.find_custom_preset(&active).map(|p| p.base_preset.clone());
        }
        let mut base = base.unwrap_or_else(|| "graphite".into());
        if aira_core::theme::builtin_preset_input(&base).is_none() { base = "graphite".into(); }
        if apply_builtin_to_settings(&mut s, &base) {
            let _ = s.settings.save(&s.store);
            apply_theme(&ui, &s.settings);
            refresh_ui(&ui, &s);
        }
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_save_custom_theme(move |name| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let a = s.settings.appearance.clone();
        let mut preset = CustomThemePreset::default();
        preset.id = format!("custom-{}-{}", now_epoch(), a.theme_presets.len());
        preset.name = if name.trim().is_empty() { "My theme".to_string() } else { name.trim().to_string() };
        preset.base_preset = a.theme_active_preset.strip_prefix("builtin:").map(|v| v.to_string())
            .or_else(|| a.find_custom_preset(&a.theme_active_preset).map(|p| p.base_preset.clone()))
            .unwrap_or_else(|| "custom".into());
        preset.theme_mode = a.theme_mode;
        preset.background_color = a.background_color.clone();
        preset.surface_color = a.surface_color.clone();
        preset.text_color = a.text_color.clone();
        preset.primary_color = a.primary_color.clone();
        preset.secondary_text_color = a.secondary_text_color.clone();
        preset.overrides = a.theme_overrides.clone();
        preset.wallpaper = a.background_image.trim().to_string();
        preset.wallpaper_id = a.active_wallpaper_id.clone();
        preset.sanitize();
        let id = preset.id.clone();
        s.settings.appearance.theme_presets.push(preset);
        s.settings.appearance.theme_active_preset = id;
        s.theme_preset_name.clear();
        let _ = s.settings.save(&s.store);
        ui.set_status(tr("Theme saved", "Тема сохранена").into());
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_apply_custom_theme(move |index| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let idx = index.max(0) as usize;
        let Some(preset) = s.settings.appearance.theme_presets.get(idx).cloned() else { return; };
        {
            let a = &mut s.settings.appearance;
            a.theme_mode = preset.theme_mode;
            a.background_color = preset.background_color.clone();
            a.surface_color = preset.surface_color.clone();
            a.text_color = preset.text_color.clone();
            a.primary_color = preset.primary_color.clone();
            a.secondary_text_color = preset.secondary_text_color.clone();
            a.theme_overrides = preset.overrides.clone();
            a.theme_active_preset = preset.id.clone();
            if !preset.wallpaper_id.is_empty() { let _ = a.select_wallpaper(&preset.wallpaper_id); }
            else if !preset.wallpaper.trim().is_empty() { a.background_image = preset.wallpaper.clone(); a.active_wallpaper_id.clear(); }
        }
        let _ = s.settings.save(&s.store);
        let path = s.settings.appearance.background_image.trim().to_string();
        if path.is_empty() { s.wallpaper_image = None; s.wallpaper_loaded_path.clear(); }
        else if s.wallpaper_loaded_path != path { spawn_wallpaper(&mut s, &path); }
        apply_theme(&ui, &s.settings);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_delete_custom_theme(move |index| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let idx = index.max(0) as usize;
        if idx >= s.settings.appearance.theme_presets.len() { return; }
        let removed = s.settings.appearance.theme_presets.remove(idx);
        if s.settings.appearance.theme_active_preset == removed.id { s.settings.appearance.theme_active_preset = "custom".into(); }
        let _ = s.settings.save(&s.store);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_set_wallpaper_opacity(move |strength| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        s.settings.appearance.background_opacity = (strength as f32).clamp(0.0, 1.0);
        s.settings.appearance.commit_background_edits_in_place();
        let _ = s.settings.save(&s.store);
        let path = s.settings.appearance.background_image.trim().to_string();
        if !path.is_empty() && s.wallpaper_image.is_none() { spawn_wallpaper(&mut s, &path); }
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_onboarding_language_chosen(move |lang| {
        let Some(ui) = weak.upgrade() else { return; };
        let code = if lang.trim().to_ascii_lowercase().starts_with("ru") { "ru-RU" } else { "en-US" };
        let mut s = st.borrow_mut();
        s.settings.content.language = code.into();
        let _ = s.settings.save(&s.store);
        apply_language(code);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_onboarding_next(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        if s.onboarding_page < 3 {
            s.onboarding_page += 1;
            refresh_ui(&ui, &s);
        } else {
            s.onboarding = false;
            s.onboarding_page = 0;
            s.settings.complete_onboarding();
            let _ = s.settings.save(&s.store);
            refresh_ui(&ui, &s);
        }
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_onboarding_back(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        if s.onboarding_page > 0 {
            s.onboarding_page -= 1;
            refresh_ui(&ui, &s);
        }
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_onboarding_skip(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        s.onboarding = false;
        s.onboarding_page = 0;
        s.settings.complete_onboarding();
        let _ = s.settings.save(&s.store);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_cycle_language(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let next = if current_language_code(&s.settings) == "ru" { "en-US" } else { "ru-RU" };
        s.settings.content.language = next.into();
        let _ = s.settings.save(&s.store);
        apply_language(next);
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_cycle_lyrics_provider(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let (reload, track) = {
            let mut s = st.borrow_mut();
            s.settings.lyrics.provider = match s.settings.lyrics.provider {
                LyricsProvider::Lrclib => LyricsProvider::BetterLyrics,
                LyricsProvider::BetterLyrics => LyricsProvider::YouTube,
                LyricsProvider::YouTube => LyricsProvider::Lrclib,
            };
            let _ = s.settings.save(&s.store);
            let want = s.now_panel == "lyrics" && s.current.is_some();
            if want { s.lyrics_loading = true; s.lyrics_text.clear(); s.lyrics_lines.clear(); s.lyrics_timed = false; s.lyrics_active = -1; }
            (want, s.current.clone())
        };
        refresh_ui(&ui, &st.borrow());
        if reload { if let Some(t) = track { spawn_lyrics(&st, t); } }
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_lyric_seek(move |ms| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        if s.current.is_none() || ms < 0 { return; }
        let target = (ms as f64) / 1000.0;
        if s.track_loaded { s.audio.seek(target); } else { s.pending_start_secs = target; }
        s.position_secs = target;
        let dur = if s.duration_secs > 0.0 { s.duration_secs } else { s.current.as_ref().and_then(|t| t.duration_secs).map(|d| d as f64).unwrap_or(0.0) };
        if dur > 0.0 { s.position = (target / dur).clamp(0.0, 1.0) as f32; ui.set_position(s.position); }
        ui.set_position_text(format_secs(target).into());
        s.media_last_sec = -1;
        update_lyrics_tick(&ui, &mut s);
        persist_playback(&mut s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_search_suggestion_chosen(move |term| {
        let Some(ui) = weak.upgrade() else { return; };
        let q = term.to_string();
        ui.set_search_text(q.clone().into());
        { let mut s = st.borrow_mut(); s.suggestions.clear(); s.suggestion_pending = None; s.search_query = q.trim().to_string(); ui.set_suggestion_terms(ModelRc::new(VecModel::default())); }
        spawn_search(&ui, &st, q);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_library_filter_changed(move |q| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        s.library_filter = q.to_string();
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_queue_move_up(move |index| {
        let Some(ui) = weak.upgrade() else { return; };
        let idx = index.max(0) as usize;
        if idx == 0 { return; }
        let mut s = st.borrow_mut();
        if idx >= s.queue.len() { return; }
        s.queue.swap(idx, idx - 1);
        if idx < s.queue_cards.len() && idx - 1 < s.queue_cards.len() { s.queue_cards.swap(idx, idx - 1); }
        if s.queue_index == Some(idx) { s.queue_index = Some(idx - 1); }
        else if s.queue_index == Some(idx - 1) { s.queue_index = Some(idx); }
        persist_playback(&mut s);
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_queue_move_down(move |index| {
        let Some(ui) = weak.upgrade() else { return; };
        let idx = index.max(0) as usize;
        let mut s = st.borrow_mut();
        if idx + 1 >= s.queue.len() { return; }
        s.queue.swap(idx, idx + 1);
        if idx + 1 < s.queue_cards.len() { s.queue_cards.swap(idx, idx + 1); }
        if s.queue_index == Some(idx) { s.queue_index = Some(idx + 1); }
        else if s.queue_index == Some(idx + 1) { s.queue_index = Some(idx); }
        persist_playback(&mut s);
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_queue_dedupe(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let current_id = s.current.as_ref().map(|t| t.id.clone());
        let mut seen = HashSet::new();
        let mut new_queue = Vec::new();
        let mut new_cards = Vec::new();
        for (i, tr) in s.queue.iter().enumerate() {
            if seen.insert(tr.id.clone()) {
                new_queue.push(tr.clone());
                if let Some(c) = s.queue_cards.get(i) { new_cards.push(c.clone()); }
            }
        }
        let removed = s.queue.len().saturating_sub(new_queue.len());
        s.queue = new_queue;
        s.queue_cards = new_cards;
        s.queue_index = current_id.as_ref().and_then(|id| s.queue.iter().position(|t| &t.id == id)).or(if s.queue.is_empty() { None } else { Some(0) });
        ui.set_status(if RUSSIAN.load(Ordering::Relaxed) { format!("Удалено дублей: {removed}") } else { format!("Removed {removed} duplicates") }.into());
        persist_playback(&mut s);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_toggle_endless(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        s.settings.playback.endless_queue = !s.settings.playback.endless_queue;
        let _ = s.settings.save(&s.store);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_detail_rename_submit(move |name| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        if s.detail_kind != "local" { return; }
        let Ok(pid) = s.detail_id.parse::<i64>() else { return; };
        let name = name.trim().to_string();
        if name.is_empty() { return; }
        if s.store.rename_playlist(pid, &name).is_ok() {
            s.detail_title = name.clone(); s.detail_rename = name.clone();
            fetch_library(&mut s);
            ui.set_status(if RUSSIAN.load(Ordering::Relaxed) { format!("Плейлист переименован в {name}") } else { format!("Renamed playlist to {name}") }.into());
            refresh_ui(&ui, &s);
        }
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_detail_delete(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        if s.detail_kind != "local" { return; }
        let Ok(pid) = s.detail_id.parse::<i64>() else { return; };
        let _ = s.store.delete_playlist(pid);
        fetch_library(&mut s);
        s.page = "library".into(); s.library_tab = "playlists".into();
        ui.set_status(tr("Deleted playlist", "Плейлист удалён").into());
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_detail_remove_track(move |index| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        if s.detail_kind != "local" { return; }
        let Ok(pid) = s.detail_id.parse::<i64>() else { return; };
        let idx = index.max(0) as usize;
        let Some(card) = s.detail.get(idx).cloned() else { return; };
        let _ = s.store.remove_track_from_playlist(pid, &card.id);
        fetch_library(&mut s);
        load_local_playlist_detail(&mut s, pid);
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_detail_move_up(move |index| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        if s.detail_kind != "local" { return; }
        let Ok(pid) = s.detail_id.parse::<i64>() else { return; };
        let idx = index.max(0) as usize;
        if idx == 0 || idx >= s.detail.len() { return; }
        let mut ids: Vec<String> = s.detail.iter().map(|c| c.id.clone()).collect();
        ids.swap(idx, idx - 1);
        let _ = s.store.reorder_playlist(pid, &ids);
        load_local_playlist_detail(&mut s, pid);
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_detail_move_down(move |index| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        if s.detail_kind != "local" { return; }
        let Ok(pid) = s.detail_id.parse::<i64>() else { return; };
        let idx = index.max(0) as usize;
        if idx + 1 >= s.detail.len() { return; }
        let mut ids: Vec<String> = s.detail.iter().map(|c| c.id.clone()).collect();
        ids.swap(idx, idx + 1);
        let _ = s.store.reorder_playlist(pid, &ids);
        load_local_playlist_detail(&mut s, pid);
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_set_wallpaper_brightness(move |v| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        s.settings.appearance.background_brightness = (0.25 + (v as f32).clamp(0.0, 1.0) * 1.5).clamp(0.25, 1.75);
        s.settings.appearance.commit_background_edits_in_place();
        let _ = s.settings.save(&s.store);
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_set_wallpaper_blur(move |v| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        s.settings.appearance.background_blur = ((v as f32).clamp(0.0, 1.0) * 40.0).clamp(0.0, 40.0);
        s.settings.appearance.commit_background_edits_in_place();
        let _ = s.settings.save(&s.store);
        let path = s.settings.appearance.background_image.trim().to_string();
        if !path.is_empty() { s.wallpaper_loaded_path.clear(); spawn_wallpaper(&mut s, &path); }
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_set_wallpaper_scale(move |v| {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        s.settings.appearance.background_scale = (0.5 + (v as f32).clamp(0.0, 1.0) * 2.5).clamp(0.5, 3.0);
        s.settings.appearance.commit_background_edits_in_place();
        let _ = s.settings.save(&s.store);
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_cycle_wallpaper_fit(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        s.settings.appearance.background_fit = match s.settings.appearance.background_fit {
            BackgroundFit::Cover => BackgroundFit::Contain,
            BackgroundFit::Contain => BackgroundFit::Tile,
            BackgroundFit::Tile => BackgroundFit::Cover,
        };
        s.settings.appearance.commit_background_edits_in_place();
        let _ = s.settings.save(&s.store);
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_toggle_wallpaper_mirror(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        s.settings.appearance.background_mirror_x = !s.settings.appearance.background_mirror_x;
        s.settings.appearance.commit_background_edits_in_place();
        let _ = s.settings.save(&s.store);
        let path = s.settings.appearance.background_image.trim().to_string();
        if !path.is_empty() { s.wallpaper_loaded_path.clear(); spawn_wallpaper(&mut s, &path); }
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_clear_lyrics_cache(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let _ = s.store.clear_lyrics_cache();
        s.lyrics_text.clear(); s.lyrics_lines.clear(); s.lyrics_timed = false; s.lyrics_active = -1;
        ui.set_status(tr("Lyrics cache cleared", "Кэш текстов очищен").into());
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_detail_radio(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let (catalog, tx, seq, vid) = {
            let s = st.borrow();
            let seed = s.detail.iter().find_map(|c| c.track.as_ref().map(|t| t.id.clone())).unwrap_or_else(|| s.detail_id.clone());
            if seed.trim().is_empty() { return; }
            (s.catalog.clone(), s.tx.clone(), s.play_seq, seed)
        };
        ui.set_status(tr("Building radio...", "Собираем радио...").into());
        st.borrow().runtime.spawn(async move {
            let res = catalog.radio_tracks(&vid).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(Event::Radio(seq, res));
        });
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_card_more(move |list, index| {
        let Some(ui) = weak.upgrade() else { return; };
        let list = list.to_string();
        let idx = index.max(0) as usize;
        let mut s = st.borrow_mut();
        let cards = cards_for_list(&s, &list);
        let Some(card) = cards.get(idx).cloned() else { return; };
        let Some(track) = card.track.clone() else { return; };
        let tracks: Vec<Track> = cards.iter().filter_map(|c| c.track.clone()).collect();
        let track_index = cards[..idx].iter().filter(|c| c.track.is_some()).count().min(tracks.len().saturating_sub(1));
        s.context_open = true;
        s.context_track = Some(track);
        s.context_tracks = tracks;
        s.context_track_index = track_index;
        s.context_list = list;
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_context_close(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        s.context_open = false;
        refresh_ui(&ui, &s);
    });

    let weak = ui.as_weak(); let st = state.clone();
    ui.on_context_action(move |action| {
        let Some(ui) = weak.upgrade() else { return; };
        let action = action.to_string();
        let (track, tracks, track_idx, list) = {
            let s = st.borrow();
            let Some(track) = s.context_track.clone() else { return; };
            (track, s.context_tracks.clone(), s.context_track_index, s.context_list.clone())
        };
        match action.as_str() {
            "share" => {
                let url = format!("https://music.youtube.com/watch?v={}", track.id);
                crate::ejs_bridge::share_text(&url, &track.title);
                let mut s = st.borrow_mut();
                s.context_open = false;
                ui.set_status(format!("{}: {}", tr("Shared", "Отправлено"), track.title).into());
                refresh_ui(&ui, &s);
            }
            "play-now" => {
                {
                    let mut s = st.borrow_mut();
                    s.context_open = false;
                    s.now_panel.clear();
                }
                let list_tracks = if tracks.is_empty() { vec![track.clone()] } else { tracks };
                let idx = track_idx.min(list_tracks.len().saturating_sub(1));
                let qc = list_tracks.iter().cloned().map(aira_core::catalog::card_from_track).collect();
                play_track_at(&ui, &st, &list_tracks, idx, qc);
            }
            "play-next" | "add-queue" => {
                let mut s = st.borrow_mut();
                let card = aira_core::catalog::card_from_track(track.clone());
                if s.queue.is_empty() {
                    s.queue.push(track.clone());
                    s.queue_cards.push(card);
                    if action == "play-next" {
                        drop(s);
                        let qc = vec![aira_core::catalog::card_from_track(track.clone())];
                        play_track_at(&ui, &st, &[track.clone()], 0, qc);
                    } else {
                        persist_playback(&mut s);
                        s.context_open = false;
                        ui.set_status(format!("Added to queue: {}", track.title).into());
                        refresh_ui(&ui, &s);
                    }
                } else {
                    let insert_at = if action == "play-next" {
                        s.queue_index.map(|i| (i + 1).min(s.queue.len())).unwrap_or(s.queue.len())
                    } else { s.queue.len() };
                    s.queue.insert(insert_at, track.clone());
                    if insert_at <= s.queue_cards.len() { s.queue_cards.insert(insert_at, card.clone()); } else { s.queue_cards.push(card.clone()); }
                    persist_playback(&mut s);
                    s.context_open = false;
                    ui.set_status((if action == "play-next" { format!("Up next: {}", track.title) } else { format!("Added to queue: {}", track.title) }).into());
                    refresh_ui(&ui, &s);
                }
            }
            "like" | "dislike" => {
                let mut s = st.borrow_mut();
                let want = if action == "like" { LikeStatus::Like } else { LikeStatus::Dislike };
                let next = if s.store.rating_of(&track.id) == want { LikeStatus::None } else { want };
                let _ = s.store.set_rating(&track, next);
                if s.current.as_ref().map(|t| t.id == track.id).unwrap_or(false) {
                    s.liked_current = next == LikeStatus::Like;
                    s.disliked_current = next == LikeStatus::Dislike;
                    ui.set_liked_current(s.liked_current);
                    ui.set_disliked_current(s.disliked_current);
                }
                fetch_library(&mut s);
                ui.set_status((if next == LikeStatus::Like { format!("Liked: {}", track.title) } else if next == LikeStatus::Dislike { format!("Disliked: {}", track.title) } else { format!("Cleared rating: {}", track.title) }).into());
                refresh_ui(&ui, &s);
            }
            "download" => {
                let mut s = st.borrow_mut();
                if s.store.is_downloaded(&track.id) {
                    if let Ok(Some(rec)) = s.store.download_record(&track.id) { let _ = std::fs::remove_file(&rec.file_path); }
                    let _ = s.store.remove_download(&track.id);
                    if s.current.as_ref().map(|t| t.id == track.id).unwrap_or(false) { s.downloaded_current = false; }
                    fetch_library(&mut s);
                    s.context_open = false;
                    ui.set_status(tr("Removed offline download", "Офлайн-загрузка удалена").into());
                    refresh_ui(&ui, &s);
                } else {
                    let catalog = s.catalog.clone(); let tx = s.tx.clone(); let client = s.client.clone();
                    let dir = s.data_dir.join("downloads");
                    let quality = s.settings.playback.audio_quality.as_str().to_string();
                    let track_for_job = track.clone();
                    let track_id = track.id.clone();
                    let title = track.title.clone();
                    s.context_open = false;
                    ui.set_status(format!("Downloading {title} for offline playback...").into());
                    s.runtime.spawn(async move {
                        let res = async {
                            let media = catalog.resolve_media(&track_id, &quality, "720p", false).await?;
                            let bytes = client.get(&media.audio_url).header("User-Agent", "Mozilla/5.0").send().await?.error_for_status()?.bytes().await?;
                            std::fs::create_dir_all(&dir)?;
                            let safe: String = track_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
                            let path = dir.join(format!("{safe}.m4a"));
                            std::fs::write(&path, &bytes)?;
                            Ok::<_, anyhow::Error>(DownloadRecord { track: track_for_job, file_path: path.to_string_lossy().to_string(), quality, downloaded_at: now_epoch() as i64 })
                        }.await.map_err(|e| format!("{e:#}"));
                        let _ = tx.send(Event::Downloaded(res));
                    });
                    refresh_ui(&ui, &s);
                }
            }
            "add-playlist" => {
                let mut s = st.borrow_mut();
                let pid = if let Some(pl) = s.local_playlists.first() { Some((pl.id, pl.name.clone())) } else {
                    match s.store.create_playlist("Aira mix") { Ok(id) => Some((id, "Aira mix".to_string())), Err(_) => None }
                };
                if let Some((id, name)) = pid {
                    let added = s.store.add_track_to_playlist(id, &track).unwrap_or(false);
                    fetch_library(&mut s);
                    s.context_open = false;
                    ui.set_status((if added { format!("Added to {name}") } else { format!("Already in {name}") }).into());
                    refresh_ui(&ui, &s);
                }
            }
            "remove-queue" => {
                let mut s = st.borrow_mut();
                if list == "queue" || !s.queue.is_empty() {
                    if let Some(pos) = s.queue.iter().position(|t| t.id == track.id) {
                        if s.queue_index == Some(pos) {
                            ui.set_status(tr("Cannot remove the currently playing track", "Нельзя удалить трек, который сейчас играет").into());
                        } else {
                            s.queue.remove(pos);
                            if pos < s.queue_cards.len() { s.queue_cards.remove(pos); }
                            if let Some(cur) = s.queue_index { if pos < cur { s.queue_index = Some(cur - 1); } }
                            persist_playback(&mut s);
                            s.context_open = false;
                            s.context_track = None;
                            ui.set_status(tr("Removed from queue", "Удалено из очереди").into());
                        }
                    }
                    refresh_ui(&ui, &s);
                }
            }
            _ => {}
        }
    });

}

