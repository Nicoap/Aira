use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aira_core::models::{DetailPage, SearchResults};
use aira_core::settings::ThemeMode;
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
    Search(Result<SearchResults, String>),
    Detail(Result<DetailPage, String>),
    Cover(String, Vec<u8>, u32, u32),
    Audio(u64, Result<(), String>),
}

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
    followed: Vec<Card>,
    saved_albums: Vec<Card>,
    saved_playlists: Vec<Card>,
    detail: Vec<Card>,
    detail_title: String,
    detail_subtitle: String,
    detail_loaded: bool,
    home_ready: bool,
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
    crate::ejs_bridge::media_theme(argb_i32(c.primary), argb_i32(c.background));
    let _ = theme.dark;
}

fn format_secs(s: f64) -> String { let s = s.max(0.0) as u32; format!("{}:{:02}", s / 60, s % 60) }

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

fn refresh_ui(ui: &MobileWindow, s: &State) {
    ui.set_page(s.page.clone().into());
    ui.set_home_ready(s.home_ready);
    ui.set_loading(false);
    ui.set_quick(card_items(&s.quick, s));
    let shelves: Vec<MobileShelf> = s.shelves.iter().filter(|sh| !sh.cards.is_empty()).map(|sh| MobileShelf {
        title: sh.title.clone().into(),
        items: ModelRc::new(VecModel::from(sh.cards.iter().map(|c| card_item(c, s)).collect::<Vec<_>>())),
    }).collect();
    ui.set_shelves(ModelRc::new(VecModel::from(shelves)));
    ui.set_search_results(card_items(&s.search, s));
    ui.set_liked(card_items(&s.liked, s));
    ui.set_recent(card_items(&s.recent, s));
    ui.set_followed_artists(card_items(&s.followed, s));
    ui.set_saved_albums(card_items(&s.saved_albums, s));
    ui.set_saved_playlists(card_items(&s.saved_playlists, s));
    ui.set_search_tab(s.search_tab.clone().into());
    ui.set_active_theme(s.settings.appearance.theme_active_preset.clone().into());
    ui.set_detail_title(s.detail_title.clone().into());
    ui.set_detail_subtitle(s.detail_subtitle.clone().into());
    ui.set_detail_items(card_items(&s.detail, s));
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
    ui.set_queue(card_items(&s.queue_cards, s));
    ui.set_queue_index(s.queue_index.map(|i| i as i32).unwrap_or(-1));
    let dur = if s.duration_secs > 0.0 { s.duration_secs } else { s.current.as_ref().and_then(|t| t.duration_secs).map(|d| d as f64).unwrap_or(0.0) };
    if let Some(track) = &s.current {
        crate::ejs_bridge::media_update(
            true, &track.title, &track.artists, track.thumbnail.as_deref().unwrap_or(""),
            s.playing, (s.position_secs * 1000.0) as i64, (dur * 1000.0) as i64,
        );
    } else {
        crate::ejs_bridge::media_update(false, "", "", "", false, 0, 0);
    }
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
    if let Some(track) = s.current.clone() { if let Some(url) = track.thumbnail { spawn_cover(s, &url); } }
}

fn fetch_library(s: &mut State) {
    let liked = s.store.liked_tracks(100).unwrap_or_default();
    let recent = s.store.recent_tracks(100).unwrap_or_default();
    s.liked = liked.into_iter().map(aira_core::catalog::card_from_track).collect();
    s.recent = recent.into_iter().map(aira_core::catalog::card_from_track).collect();
    s.followed = s.store.followed_artists(60).unwrap_or_default().into_iter().map(|a| Card {
        key: format!("artist:{}", a.id), kind: CardKind::Artist, id: a.id, title: a.name,
        subtitle: "Artist".into(), thumbnail: a.thumbnail, round: true, track: None, playlist_id: None,
    }).collect();
    s.saved_albums = s.store.saved_albums(60).unwrap_or_default().into_iter().filter(|c| c.kind == CardKind::Album).collect();
    s.saved_playlists = s.store.saved_playlists(60).unwrap_or_default().into_iter().filter(|c| c.kind == CardKind::Playlist).collect();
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
fn spawn_search(ui: &MobileWindow, st: &Rc<RefCell<State>>, query: String) {
    let q = query.trim().to_string(); if q.is_empty() { return; }
    let (catalog, tx) = { let mut s = st.borrow_mut(); let _ = s.store.add_search_history(&q); (s.catalog.clone(), s.tx.clone()) };
    ui.set_loading(true);
    st.borrow().runtime.spawn(async move {
        let res = catalog.search_all(&q).await.map_err(|e| format!("{e:#}"));
        let _ = tx.send(Event::Search(res));
    });
}
fn spawn_detail(ui: &MobileWindow, st: &Rc<RefCell<State>>, kind: CardKind, id: String) {
    let (catalog, tx) = { let s = st.borrow(); (s.catalog.clone(), s.tx.clone()) };
    ui.set_loading(true);
    st.borrow().runtime.spawn(async move {
        let res = match kind {
            CardKind::Album => catalog.album_details(&id).await,
            CardKind::Playlist => catalog.playlist_details(&id).await,
            CardKind::Artist => catalog.artist_details(&id).await,
            CardKind::Track => catalog.album_details(&id).await,
        }.map_err(|e| format!("{e:#}"));
        let _ = tx.send(Event::Detail(res));
    });
}

fn play_track_at(ui: &MobileWindow, st: &Rc<RefCell<State>>, tracks: &[Track], index: usize, queue_cards: Vec<Card>) {
    if tracks.is_empty() { return; }
    let idx = index.min(tracks.len() - 1);
    let mut s = st.borrow_mut();
    let track = tracks[idx].clone();
    let thumbnail = track.thumbnail.clone();
    let _ = queue_cards;
    s.queue_cards = tracks.iter().cloned().map(aira_core::catalog::card_from_track).collect();
    s.queue = tracks.to_vec();
    s.queue_index = Some(idx);
    s.current = Some(track.clone());
    s.playing = false;
    s.play_loading = true;
    s.play_seq = s.play_seq.wrapping_add(1);
    let seq = s.play_seq;
    s.position = 0.0; s.position_secs = 0.0; s.duration_secs = track.duration_secs.unwrap_or(0) as f64;
    s.liked_current = s.store.rating_of(&track.id) == LikeStatus::Like;
    if let Some(url) = thumbnail { spawn_cover(&mut s, &url); }
    let catalog = s.catalog.clone(); let tx = s.tx.clone(); let runtime = &s.runtime; let audio = s.audio.clone();
    runtime.spawn(async move {
        platform::log(&format!("resolve start {}", track.id));
        let resolved = catalog.resolve_media(&track.id, "high", "720p", false).await;
        platform::log(&format!("resolve done ok={}", resolved.is_ok()));
        let res = match resolved {
            Ok(media) => { platform::log("audio play start"); let r = audio.play(&media.audio_url).map_err(|e| format!("{e:#}")); platform::log(&format!("audio play done ok={}", r.is_ok())); r },
            Err(e) => Err(format!("{e:#}")),
        };
        let _ = tx.send(Event::Audio(seq, res));
    });
    refresh_ui(ui, &s);
}

fn activate_card(ui: &MobileWindow, st: &Rc<RefCell<State>>, list: &str, index: i32) {
    let idx = index.max(0) as usize;
    let (card, cards, is_queue) = {
        let s = st.borrow();
        let cards: Vec<Card> = if list == "quick" { s.quick.clone() }
            else if let Some(rest) = list.strip_prefix("shelf:") { rest.parse::<usize>().ok().and_then(|i| s.shelves.get(i)).map(|sh| sh.cards.clone()).unwrap_or_default() }
            else if list == "search" { s.search.clone() } else if list == "liked" { s.liked.clone() }
            else if list == "followed" { s.followed.clone() } else if list == "albums" { s.saved_albums.clone() }
            else if list == "playlists" { s.saved_playlists.clone() }
            else if list == "recent" { s.recent.clone() } else if list == "detail" { s.detail.clone() }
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
        { let mut s = st.borrow_mut(); if s.page != "detail" { s.return_page = s.page.clone(); } s.page = "detail".into(); s.detail_loaded = false; s.detail.clear(); s.detail_title = card.title.clone(); s.detail_subtitle = card.subtitle.clone(); }
        refresh_ui(ui, &st.borrow());
        spawn_detail(ui, st, kind, id);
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
    let (tx, rx) = mpsc::channel::<Event>();
    let (media_tx, media_rx) = mpsc::channel::<String>();
    crate::ejs_bridge::set_media_handler(media_tx);
    let audio = audio::Audio::new(platform::vm_ptr());
    let state = Rc::new(RefCell::new(State {
        store, catalog, runtime, client: Client::builder().build().expect("http"), tx: tx.clone(), settings,
        audio, images: Default::default(), requested: Default::default(), quick: Vec::new(), shelves: Vec::new(),
        search: Vec::new(), search_tab: "all".into(), search_tracks: Vec::new(), search_videos: Vec::new(),
        search_albums: Vec::new(), search_artists: Vec::new(), search_playlists: Vec::new(),
        liked: Vec::new(), recent: Vec::new(), followed: Vec::new(), saved_albums: Vec::new(), saved_playlists: Vec::new(),
        detail: Vec::new(), detail_title: String::new(),
        detail_subtitle: String::new(), detail_loaded: false, home_ready: false, media_rx, media_last_sec: -1, return_page: "home".into(), page: "home".into(),
        queue_cards: Vec::new(), queue: Vec::new(), queue_index: None, current: None, playing: false, play_loading: false,
        shuffle: false, repeat: "off".into(), liked_current: false, position: 0.0, position_secs: 0.0,
        duration_secs: 0.0, track_started: None, play_seq: 0,
    }));

    platform::log("creating mobile window");
    let ui = match MobileWindow::new() { Ok(u) => u, Err(e) => { platform::log(&format!("MobileWindow::new failed: {e:?}")); return; } };
    platform::log("mobile window created");
    apply_theme(&ui, &state.borrow().settings);
    {
        let mut s = state.borrow_mut();
        fetch_library(&mut s);
    }
    refresh_ui(&ui, &state.borrow());
    spawn_home(&ui, &state);

    // Initial covers (liked / recent).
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
            loop {
                let cmd = match s.media_rx.try_recv() { Ok(c) => c, Err(_) => break };
                match cmd.as_str() {
                    "toggle" => {
                        if s.current.is_some() && !s.play_loading {
                            if s.playing { s.audio.pause(); s.playing = false; } else { s.audio.resume(); s.playing = true; }
                            ui.set_playing(s.playing);
                            changed = true;
                        }
                    }
                    "next" => media_next = 1,
                    "prev" => media_next = -1,
                    other => {
                        if let Some(ms) = other.strip_prefix("seek:").and_then(|v| v.parse::<i64>().ok()) {
                            let target = (ms.max(0) as f64) / 1000.0;
                            s.audio.seek(target);
                            s.position_secs = target;
                            if let Some(track) = &s.current {
                                let dur = if s.duration_secs > 0.0 { s.duration_secs } else { track.duration_secs.unwrap_or(0) as f64 };
                                if dur > 0.0 { s.position = (target / dur).clamp(0.0, 1.0) as f32; ui.set_position(s.position); }
                            }
                            ui.set_position_text(format_secs(target).into());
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
                                // local personalisation shelves are assembled by shared core / host
                                let mut local: Vec<HomeSection> = Vec::new();
                                let recent = s.store.recent_tracks(18).unwrap_or_default();
                                if recent.len() >= 3 { local.push(HomeSection { title: "Jump back in".into(), cards: recent.into_iter().map(aira_core::catalog::card_from_track).collect() }); }
                                let followed: Vec<Card> = s.store.followed_artists(18).unwrap_or_default().into_iter().map(|a| Card { key: format!("artist:{}", a.id), kind: CardKind::Artist, id: a.id, title: a.name, subtitle: "Artist".into(), thumbnail: a.thumbnail, round: true, track: None, playlist_id: None }).collect();
                                if !followed.is_empty() { local.push(HomeSection { title: "Artists you follow".into(), cards: followed }); }
                                let albums: Vec<Card> = s.store.saved_albums(18).unwrap_or_default().into_iter().filter(|c| c.kind == CardKind::Album).collect();
                                if !albums.is_empty() { local.push(HomeSection { title: "Albums in your library".into(), cards: albums }); }
                                if !local.is_empty() { local.append(&mut s.shelves); s.shelves = local; }
                                ui.set_status("".into());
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
                                s.detail = page.tracks.into_iter().map(aira_core::catalog::card_from_track).collect();
                                s.detail_loaded = true; s.page = "detail".into();
                                ui.set_detail_items(card_items(&s.detail, &s));
                                let url = page.cover; if let Some(u) = url { spawn_cover(&mut s, &u); }
                                request_models(&mut s);
                            }
                            Err(e) => { ui.set_status(e.into()); s.page = s.return_page.clone(); ui.set_page(s.page.clone().into()); }
                        }
                    }
                    Event::Cover(url, raw, w, h) => {
                        let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
                        for (px, chunk) in buf.make_mut_slice().iter_mut().zip(raw.chunks_exact(4)) {
                            *px = Rgba8Pixel { r: chunk[0], g: chunk[1], b: chunk[2], a: chunk[3] };
                        }
                        s.images.insert(url, Image::from_rgba8(buf));
                    }
                    Event::Audio(seq, res) => {
                        if seq != s.play_seq { continue; }
                        s.play_loading = false;
                        match res {
                            Ok(()) => { s.playing = true; s.track_started = Some(std::time::Instant::now()); s.position_secs = 0.0; ui.set_status("".into()); }
                            Err(e) => { platform::log(&format!("playback error: {e}")); ui.set_status(format!("Playback: {e}").into()); }
                        }
                    }
                }
            }
            if media_next != 0 {
                let (tracks, idx, qc) = {
                    let len = s.queue.len().max(1);
                    let idx = s.queue_index.map(|i| if media_next > 0 { (i + 1) % len } else if i == 0 { len - 1 } else { i - 1 }).unwrap_or(0);
                    (s.queue.clone(), idx, s.queue_cards.clone())
                };
                drop(s);
                play_track_at(&ui, &st, &tracks, idx, qc);
                s = st.borrow_mut();
            }
            if s.playing { if let Some(start) = s.track_started {
                let pos = s.audio.position();
                s.position_secs = pos; let dur = s.audio.duration().unwrap_or(s.duration_secs);
                if dur > 0.0 { s.duration_secs = dur; s.position = (pos / dur).clamp(0.0, 1.0) as f32; ui.set_position(s.position); }
                ui.set_position_text(format_secs(pos).into()); ui.set_duration_text(format_secs(dur).into());
                let sec_now = pos as i64;
                if sec_now != s.media_last_sec {
                    s.media_last_sec = sec_now;
                    if let Some(track) = &s.current {
                        crate::ejs_bridge::media_update(true, &track.title, &track.artists, track.thumbnail.as_deref().unwrap_or(""), true, (pos * 1000.0) as i64, (dur * 1000.0) as i64);
                    }
                }
                if !s.audio.is_playing() { let _ = start; /* ended / paused externally */ }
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
        s.page = tab.clone(); s.detail_loaded = false;
        if tab == "search" { s.search.clear(); s.search_tracks.clear(); s.search_videos.clear(); s.search_albums.clear(); s.search_artists.clear(); s.search_playlists.clear(); ui.set_search_text("".into()); }
        request_models(&mut s);
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_nav_back(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        if s.page == "detail" { s.page = s.return_page.clone(); }
        else if s.page == "now" { s.page = s.return_page.clone(); }
        if s.page.is_empty() { s.page = "home".into(); }
        refresh_ui(&ui, &s);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_search_edited(move |text| {
        let Some(ui) = weak.upgrade() else { return; };
        let text = text.to_string();
        let mut s = st.borrow_mut();
        if text.trim().is_empty() { s.search.clear(); ui.set_search_results(card_items(&s.search, &s)); }
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_search_submitted(move |q| {
        let Some(ui) = weak.upgrade() else { return; };
        let q = q.to_string();
        ui.set_search_text(q.clone().into());
        { let mut s = st.borrow_mut(); s.page = "search".into(); s.search.clear(); ui.set_search_results(card_items(&s.search, &s)); }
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
        if let Some(input) = aira_core::theme::builtin_preset_input(&id) {
            let a = &mut s.settings.appearance;
            a.theme_mode = input.mode;
            a.primary_color = input.primary;
            a.background_color = input.background;
            a.surface_color = input.surface;
            a.text_color = input.text;
            a.secondary_text_color = input.secondary_text;
            a.theme_overrides.clear();
            a.theme_active_preset = format!("builtin:{id}");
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
        if s.play_loading { return; }
        if s.current.is_none() { return; }
        if s.playing { s.audio.pause(); s.playing = false; } else { s.audio.resume(); s.playing = true; }
        ui.set_playing(s.playing);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_next_track(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let (tracks, idx, qc) = { let s = st.borrow(); (s.queue.clone(), s.queue_index.map(|i| (i + 1) % s.queue.len().max(1)).unwrap_or(0), s.queue_cards.clone()) };
        play_track_at(&ui, &st, &tracks, idx, qc);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_prev_track(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let (tracks, idx, qc) = { let s = st.borrow(); (s.queue.clone(), s.queue_index.map(|i| if i == 0 { s.queue.len().saturating_sub(1) } else { i - 1 }).unwrap_or(0), s.queue_cards.clone()) };
        play_track_at(&ui, &st, &tracks, idx, qc);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_toggle_like(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut s = st.borrow_mut();
        let Some(track) = s.current.clone() else { return; };
        let next = if s.liked_current { LikeStatus::None } else { LikeStatus::Like };
        let _ = s.store.set_rating(&track, next);
        s.liked_current = next == LikeStatus::Like; ui.set_liked_current(s.liked_current);
    });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_toggle_shuffle(move || { let Some(ui) = weak.upgrade() else { return; }; let mut s = st.borrow_mut(); s.shuffle = !s.shuffle; ui.set_shuffle(s.shuffle); });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_cycle_repeat(move || { let Some(ui) = weak.upgrade() else { return; }; let mut s = st.borrow_mut(); s.repeat = match s.repeat.as_str() { "off" => "all".into(), "all" => "one".into(), _ => "off".into() }; ui.set_repeat_mode(s.repeat.clone().into()); });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_seek(move |f| { let Some(ui) = weak.upgrade() else { return; }; let mut s = st.borrow_mut(); let dur = if s.duration_secs > 0.0 { s.duration_secs } else { s.current.as_ref().and_then(|t| t.duration_secs).map(|d| d as f64).unwrap_or(0.0) }; let target = (f as f64).clamp(0.0, 1.0) * dur; s.audio.seek(target); s.position = f.clamp(0.0, 1.0); s.position_secs = target; ui.set_position(s.position); ui.set_position_text(format_secs(target).into()); });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_open_now(move || { let Some(ui) = weak.upgrade() else { return; }; let mut s = st.borrow_mut(); if s.page != "now" { s.return_page = s.page.clone(); } s.page = "now".into(); ui.set_queue_open(false); refresh_ui(&ui, &s); });
    let weak = ui.as_weak(); let st = state.clone();
    ui.on_refresh_home(move || { let Some(ui) = weak.upgrade() else { return; }; spawn_home(&ui, &st); });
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
        refresh_ui(&ui, &s);
    });
}

