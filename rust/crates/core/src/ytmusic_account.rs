//! Raw WEB_REMIX account feeds: Home, Explore, "Mixed for you" mixes and
//! library grids, using the same response shapes as the old Kotlin scraper
//! (`YouTube.customQuery`, `getMixedForYou`, `getLibraryPlaylists`).
//!
//! rustypipe exposes charts, genres and saved library paginators, but not the
//! signed-in `FEmusic_home` / `FEmusic_explore` / `FEmusic_mixed_for_you`
//! shelves nor personalized mixes. This module builds the WEB_REMIX request
//! bodies and parses the current `musicCarouselShelfRenderer` /
//! `gridRenderer` / `musicResponsiveListItemRenderer` layouts into the shared
//! [`Card`] / [`HomeSection`] models.

use std::collections::HashSet;

use serde_json::{json, Value};

use crate::models::{Card, CardKind, ExploreFeed, ExploreShortcut, HomeFeed, HomeSection, Track};
use crate::ratings::{self, AccountProfileInfo, SessionScope};

pub const HOME_BROWSE_ID: &str = "FEmusic_home";
pub const EXPLORE_BROWSE_ID: &str = "FEmusic_explore";
pub const NEW_RELEASES_BROWSE_ID: &str = "FEmusic_new_releases";
pub const MOODS_AND_GENRES_BROWSE_ID: &str = "FEmusic_moods_and_genres";
pub const MIXED_FOR_YOU_BROWSE_ID: &str = "FEmusic_mixed_for_you";
pub const LIBRARY_PLAYLISTS_BROWSE_ID: &str = "FEmusic_liked_playlists";
pub const LIBRARY_ALBUMS_BROWSE_ID: &str = "FEmusic_liked_albums";
/// Params used by YouTube Music's library albums grid (decoded from the legacy
/// `FEmusic_liked_albums` continuation token so both request shapes agree).
pub const LIBRARY_ALBUMS_PARAMS: &str = "ggMGKgQIABABoAYB";

pub fn browse_url() -> String {
    format!("{}/browse?prettyPrint=false", ratings::MUSIC_API_BASE)
}

fn put_browse_target(
    body: &mut Value,
    browse_id: Option<&str>,
    params: Option<&str>,
    continuation: Option<&str>,
) {
    if let Some(id) = browse_id.map(str::trim).filter(|s| !s.is_empty()) {
        body["browseId"] = json!(id);
    }
    if let Some(params) = params.map(str::trim).filter(|s| !s.is_empty()) {
        body["params"] = json!(params);
    }
    if let Some(token) = continuation.map(str::trim).filter(|s| !s.is_empty()) {
        body["continuation"] = json!(token);
        body["ctoken"] = json!(token);
    }
}

/// Request body for an authenticated WEB_REMIX browse call (cookies +
/// `SAPISIDHASH` headers are added by `Catalog`).
pub fn build_authenticated_browse_body(
    hl: &str,
    gl: &str,
    scope: &SessionScope,
    browse_id: Option<&str>,
    params: Option<&str>,
    continuation: Option<&str>,
) -> Value {
    let mut body = json!({
        "context": ratings::build_context(hl, gl, scope),
    });
    put_browse_target(&mut body, browse_id, params, continuation);
    body
}

/// Request body for an anonymous (logged-out) WEB_REMIX browse call.
pub fn build_anonymous_browse_body(
    hl: &str,
    gl: &str,
    visitor_data: Option<&str>,
    browse_id: Option<&str>,
    params: Option<&str>,
    continuation: Option<&str>,
) -> Value {
    let mut client = json!({
        "clientName": ratings::WEB_REMIX_CLIENT_NAME,
        "clientVersion": ratings::WEB_REMIX_CLIENT_VERSION,
        "hl": hl,
        "gl": gl,
    });
    if let Some(visitor) = visitor_data.map(str::trim).filter(|s| !s.is_empty()) {
        client["visitorData"] = json!(visitor);
    }
    let mut body = json!({
        "context": {
            "client": client,
            "user": { "lockedSafetyMode": false },
            "request": { "useSsl": true },
        },
    });
    put_browse_target(&mut body, browse_id, params, continuation);
    body
}

/// Result of parsing `FEmusic_home` (both signed-in and logged-out payloads).
#[derive(Clone, Debug, Default)]
pub struct ParsedHome {
    pub account: Option<AccountProfileInfo>,
    pub quick_title: String,
    pub quick_picks: Vec<Card>,
    pub sections: Vec<HomeSection>,
    pub continuation: Option<String>,
}

impl ParsedHome {
    pub fn is_empty(&self) -> bool {
        self.quick_picks.is_empty() && self.sections.is_empty()
    }
}

/// Result of parsing `FEmusic_mixed_for_you` / `FEmusic_liked_playlists`.
#[derive(Clone, Debug, Default)]
pub struct ParsedPlaylistGrid {
    pub title: String,
    pub cards: Vec<Card>,
    pub continuation: Option<String>,
}

/// Result of parsing a `FEmusic_liked_albums` page (initial browse or continuation).
#[derive(Clone, Debug, Default)]
pub struct ParsedLibraryAlbums {
    pub cards: Vec<Card>,
    pub continuation: Option<String>,
}

/// True when an authenticated InnerTube response is actually the signed-out
/// "Sign in" prompt (expired cookie / wrong account scope). Used to fail the
/// sync instead of treating the response as a complete empty library.
pub fn is_sign_in_required(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            if map.contains_key("signInEndpoint") {
                return true;
            }
            map.values().any(is_sign_in_required)
        }
        Value::Array(items) => items.iter().any(is_sign_in_required),
        _ => false,
    }
}

/// Whether a shelf title is YouTube Music's personalized "Quick picks"
/// shelf (localized titles included for the shipped EN/RU/PL catalogues).
pub fn is_quick_picks_title(title: &str) -> bool {
    let lower = title.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }
    [
        "quick picks",
        "quick pick",
        "быстрый выбор",
        "быстрый подбор",
        "szybki wyb",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Parse `FEmusic_home` into quick picks plus every other shelf.
pub fn parse_home(value: &Value) -> ParsedHome {
    let account = ratings::parse_home_account_profile(value);
    let mut shortcuts = Vec::new();
    let sections = parse_sections(value, &mut shortcuts);
    let mut quick_title = String::new();
    let mut quick_picks = Vec::new();
    let mut rest = Vec::new();
    for section in sections {
        if quick_picks.is_empty() && is_quick_picks_title(&section.title) {
            quick_title = section.title;
            quick_picks = section.cards;
        } else {
            rest.push(section);
        }
    }
    ParsedHome {
        account,
        quick_title,
        quick_picks,
        sections: rest,
        continuation: continuation_token(value),
    }
}

/// Convert a parsed raw home response into the shared [`HomeFeed`], keeping
/// the published quick-picks heading.
pub fn home_feed_from_parsed(parsed: ParsedHome) -> HomeFeed {
    HomeFeed {
        quick_picks: parsed.quick_picks,
        quick_title: parsed.quick_title,
        sections: parsed.sections,
        explore_shortcuts: Vec::new(),
        continuation: parsed.continuation,
    }
}

/// Parse `FEmusic_explore` (shelves + category shortcuts such as New releases).
pub fn parse_explore(value: &Value) -> ExploreFeed {
    let mut shortcuts = Vec::new();
    let mut sections = parse_sections(value, &mut shortcuts);
    if sections.is_empty() && shortcuts.is_empty() {
        // Some signed-in Explore responses wrap everything in `itemSectionRenderer`
        // blocks; `parse_sections` already handles them, this only guards odd
        // continuation-only payloads.
        if let Some(items) = value
            .pointer("/continuationContents/sectionListContinuation/contents")
            .and_then(Value::as_array)
        {
            for item in items {
                push_section(item, &mut sections, &mut shortcuts);
            }
        }
    }
    ExploreFeed {
        sections,
        shortcuts,
    }
}

/// Parse the grid of playlists/mixes returned by `FEmusic_mixed_for_you`
/// (old Kotlin `getMixedForYou()`) and `FEmusic_liked_playlists`.
pub fn parse_playlist_grid(value: &Value) -> ParsedPlaylistGrid {
    let mut shortcuts = Vec::new();
    let sections = parse_sections(value, &mut shortcuts);
    let mut cards = Vec::new();
    let mut seen = HashSet::new();
    let mut title = String::new();
    for section in sections {
        if title.is_empty() && !section.title.is_empty() {
            title = section.title.clone();
        }
        for card in section.cards {
            let key = format!("{}:{}", card.kind.as_str(), card.id);
            if seen.insert(key) {
                cards.push(card);
            }
        }
    }
    ParsedPlaylistGrid {
        title,
        cards,
        continuation: continuation_token(value),
    }
}

/// Parse a `FEmusic_liked_albums` page into album cards (name, artists/year
/// subtitle, cover, album browse id and optional `OLAK5uy_` playlist id) plus
/// the next continuation token. Only album cards are kept so unrelated shelf
/// entries in a signed-in response never leak into the saved albums list.
pub fn parse_library_albums(value: &Value) -> ParsedLibraryAlbums {
    let mut shortcuts = Vec::new();
    let sections = parse_sections(value, &mut shortcuts);
    let mut cards = Vec::new();
    let mut seen = HashSet::new();
    for section in sections {
        for card in section.cards {
            if card.kind == CardKind::Album && seen.insert(card.id.clone()) {
                cards.push(card);
            }
        }
    }
    ParsedLibraryAlbums {
        cards,
        continuation: continuation_token(value),
    }
}

/// Parse the first continuation token in a browse response (section list,
/// grid, shelf, or `continuationItemRenderer` shapes).
pub fn continuation_token(value: &Value) -> Option<String> {
    if let Some(token) = find_continuation_field(value) {
        return Some(token);
    }
    for pointer in [
        "/continuationContents/sectionListContinuation/continuations/0/nextContinuationData/continuation",
        "/continuationContents/musicShelfContinuation/continuations/0/nextContinuationData/continuation",
        "/continuationContents/gridContinuation/continuations/0/nextContinuationData/continuation",
    ] {
        if let Some(token) = value
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(token.to_string());
        }
    }
    None
}

fn find_continuation_field(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            if let Some(token) = map
                .get("nextContinuationData")
                .and_then(|v| v.get("continuation"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(token.to_string());
            }
            if let Some(token) = map
                .get("continuationCommand")
                .and_then(|v| v.get("token"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(token.to_string());
            }
            if let Some(token) = map
                .get("continuationEndpoint")
                .and_then(|v| v.pointer("/continuationCommand/token"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(token.to_string());
            }
            map.values().find_map(find_continuation_field)
        }
        Value::Array(items) => items.iter().find_map(find_continuation_field),
        _ => None,
    }
}

fn parse_sections(value: &Value, shortcuts: &mut Vec<ExploreShortcut>) -> Vec<HomeSection> {
    let mut sections = Vec::new();
    for block in top_level_blocks(value) {
        push_section(block, &mut sections, shortcuts);
    }
    if let Some(continuation) = value.get("continuationContents") {
        if let Some(items) = continuation
            .pointer("/sectionListContinuation/contents")
            .and_then(Value::as_array)
        {
            for item in items {
                push_section(item, &mut sections, shortcuts);
            }
        }
        if let Some(continuation_items) = continuation
            .pointer("/musicShelfContinuation/contents")
            .and_then(Value::as_array)
        {
            let mut cards = Vec::new();
            let mut seen = HashSet::new();
            for item in continuation_items {
                push_item_cards(item, &mut cards, &mut seen, shortcuts);
            }
            if !cards.is_empty() {
                let title = text_of(continuation.pointer("/musicShelfContinuation/title"));
                sections.push(HomeSection {
                    title: if title.is_empty() {
                        "YouTube Music".into()
                    } else {
                        title
                    },
                    cards,
                });
            }
        }
        if let Some(cards_value) = continuation.pointer("/gridContinuation/items") {
            let mut cards = Vec::new();
            let mut seen = HashSet::new();
            if let Some(items) = cards_value.as_array() {
                for item in items {
                    push_item_cards(item, &mut cards, &mut seen, shortcuts);
                }
            }
            if !cards.is_empty() {
                let title = text_of(
                    continuation.pointer("/gridContinuation/header/gridHeaderRenderer/title"),
                );
                sections.push(HomeSection {
                    title: if title.is_empty() {
                        "YouTube Music".into()
                    } else {
                        title
                    },
                    cards,
                });
            }
        }
    }
    sections
}

fn top_level_blocks(value: &Value) -> Vec<&Value> {
    const POINTERS: [&str; 6] = [
        "/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents",
        "/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer/contents",
        "/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents",
        "/contents/twoColumnBrowseResultsRenderer/primaryContents/sectionListRenderer/contents",
        "/contents/sectionListRenderer/contents",
        "/contents/itemSectionRenderer/contents",
    ];
    let mut out = Vec::new();
    for pointer in POINTERS {
        if let Some(items) = value.pointer(pointer).and_then(Value::as_array) {
            out.extend(items.iter());
        }
    }
    out
}

fn push_section(
    block: &Value,
    sections: &mut Vec<HomeSection>,
    shortcuts: &mut Vec<ExploreShortcut>,
) {
    if let Some(carousel) = block.get("musicCarouselShelfRenderer") {
        let title =
            text_of(carousel.pointer("/header/musicCarouselShelfBasicHeaderRenderer/title"));
        let mut cards = Vec::new();
        let mut seen = HashSet::new();
        if let Some(items) = carousel.get("contents").and_then(Value::as_array) {
            for item in items {
                push_item_cards(item, &mut cards, &mut seen, shortcuts);
            }
        }
        if !cards.is_empty() {
            sections.push(HomeSection {
                title: if title.is_empty() {
                    "YouTube Music".into()
                } else {
                    title
                },
                cards,
            });
        }
        return;
    }
    if let Some(grid) = block.get("gridRenderer") {
        let title = text_of(grid.pointer("/header/gridHeaderRenderer/title"));
        let mut cards = Vec::new();
        let mut seen = HashSet::new();
        if let Some(items) = grid.get("items").and_then(Value::as_array) {
            for item in items {
                push_item_cards(item, &mut cards, &mut seen, shortcuts);
            }
        }
        if !cards.is_empty() {
            sections.push(HomeSection {
                title: if title.is_empty() {
                    "YouTube Music".into()
                } else {
                    title
                },
                cards,
            });
        }
        return;
    }
    if let Some(shelf) = block.get("musicShelfRenderer") {
        let title = text_of(shelf.get("title"));
        let mut cards = Vec::new();
        let mut seen = HashSet::new();
        if let Some(items) = shelf.get("contents").and_then(Value::as_array) {
            for item in items {
                push_item_cards(item, &mut cards, &mut seen, shortcuts);
            }
        }
        if !cards.is_empty() {
            sections.push(HomeSection {
                title: if title.is_empty() {
                    "YouTube Music".into()
                } else {
                    title
                },
                cards,
            });
        }
        return;
    }
    if let Some(section) = block.get("itemSectionRenderer") {
        if let Some(items) = section.get("contents").and_then(Value::as_array) {
            for item in items {
                push_section(item, sections, shortcuts);
            }
        }
        return;
    }
    if let Some(section) = block.get("musicDescriptionShelfRenderer") {
        let _ = section;
        return;
    }
    if let Some(shelf) = block.get("musicShelfContinuation") {
        let mut cards = Vec::new();
        let mut seen = HashSet::new();
        if let Some(items) = shelf.get("contents").and_then(Value::as_array) {
            for item in items {
                push_item_cards(item, &mut cards, &mut seen, shortcuts);
            }
        }
        if !cards.is_empty() {
            let title = text_of(shelf.get("title"));
            sections.push(HomeSection {
                title: if title.is_empty() {
                    "YouTube Music".into()
                } else {
                    title
                },
                cards,
            });
        }
    }
}

fn push_item_cards(
    item: &Value,
    cards: &mut Vec<Card>,
    seen: &mut HashSet<String>,
    shortcuts: &mut Vec<ExploreShortcut>,
) {
    if let Some(button) = item.get("musicNavigationButtonRenderer") {
        if let Some(shortcut) = shortcut_from_button(button) {
            if !shortcuts.iter().any(|existing| {
                existing.title == shortcut.title
                    && existing.browse_id == shortcut.browse_id
                    && existing.params == shortcut.params
            }) {
                shortcuts.push(shortcut);
            }
        }
        return;
    }
    if let Some(card) = card_from_renderer(item) {
        if seen.insert(format!("{}:{}", card.kind.as_str(), card.id)) {
            cards.push(card);
        }
    }
}

fn shortcut_from_button(button: &Value) -> Option<ExploreShortcut> {
    let title = text_of(button.get("buttonText"));
    let browse = button.pointer("/clickCommand/browseEndpoint")?;
    let browse_id = browse
        .get("browseId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let params = browse
        .get("params")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let color = button
        .pointer("/solid/leftStripeColor")
        .and_then(Value::as_u64)
        .map(|v| v as u32);
    Some(ExploreShortcut {
        title,
        browse_id,
        params,
        color,
    })
}

fn card_from_renderer(item: &Value) -> Option<Card> {
    if let Some(row) = item.get("musicTwoRowItemRenderer") {
        return card_from_two_row(row);
    }
    if let Some(row) = item.get("musicResponsiveListItemRenderer") {
        return card_from_responsive_row(row);
    }
    if let Some(row) = item.get("musicMultiRowListItemRenderer") {
        return card_from_multi_row(row);
    }
    None
}

fn card_from_two_row(row: &Value) -> Option<Card> {
    let title = text_of(row.get("title"));
    if title.is_empty() {
        return None;
    }
    let raw_subtitle = text_of(row.get("subtitle"));
    let thumbnail = first_thumbnail(row);
    let endpoint = row
        .get("navigationEndpoint")
        .filter(|v| v.is_object())
        .or_else(|| row.pointer("/title/runs/0/navigationEndpoint"));
    let (kind, id) = classify_endpoint(endpoint?)?;
    let (subtitle, playlist_id) = if kind == CardKind::Album {
        (
            album_subtitle(row, &raw_subtitle),
            extract_album_playlist_id(row),
        )
    } else {
        (raw_subtitle, None)
    };
    finish_card(
        kind,
        id,
        title,
        subtitle.clone(),
        thumbnail,
        None,
        playlist_id,
        Some(track_artist_text(row, &subtitle)),
    )
}

fn card_from_responsive_row(row: &Value) -> Option<Card> {
    let flex = row.get("flexColumns").and_then(Value::as_array);
    let title_column = flex.and_then(|cols| cols.first());
    let title = text_of(
        title_column.and_then(|col| col.pointer("/musicResponsiveListItemFlexColumnRenderer/text")),
    );
    if title.is_empty() {
        return None;
    }
    let subtitle = flex
        .and_then(|cols| cols.get(1))
        .and_then(|col| col.pointer("/musicResponsiveListItemFlexColumnRenderer/text"))
        .map(|text| text_of(Some(text)))
        .unwrap_or_default();
    let duration_secs = row
        .pointer("/fixedColumns/0/musicResponsiveListItemFlexColumnRenderer/text")
        .and_then(|text| parse_duration(&text_of(Some(text))));
    let thumbnail = first_thumbnail(row);
    let endpoint = row
        .get("navigationEndpoint")
        .filter(|v| v.is_object())
        .or_else(|| {
            title_column.and_then(|col| {
                col.pointer(
                    "/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint",
                )
            })
        });
    let (kind, id) = classify_endpoint(endpoint?)?;
    let album = row
        .pointer("/flexColumns/2/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/browseEndpoint/browseId")
        .and_then(Value::as_str)
        .filter(|id| id.starts_with("MPRE"))
        .and_then(|_| {
            flex.and_then(|cols| cols.get(2))
                .and_then(|col| col.pointer("/musicResponsiveListItemFlexColumnRenderer/text"))
                .map(|t| text_of(Some(t)))
                .filter(|s| !s.is_empty())
        });
    finish_card(
        kind,
        id,
        title,
        subtitle.clone(),
        thumbnail,
        Some((duration_secs, album)),
        None,
        Some(track_artist_text(row, &subtitle)),
    )
}

fn card_from_multi_row(row: &Value) -> Option<Card> {
    let title = text_of(row.get("title"));
    if title.is_empty() {
        return None;
    }
    let subtitle = text_of(row.get("description"));
    let thumbnail = first_thumbnail(row);
    let endpoint = row
        .get("onTap")
        .filter(|v| v.is_object())
        .or_else(|| row.get("navigationEndpoint"));
    let (kind, id) = classify_endpoint(endpoint?)?;
    finish_card(
        kind,
        id,
        title,
        subtitle.clone(),
        thumbnail,
        Some((None, None)),
        None,
        Some(track_artist_text(row, &subtitle)),
    )
}

fn finish_card(
    kind: CardKind,
    id: String,
    title: String,
    subtitle: String,
    thumbnail: Option<String>,
    track_extra: Option<(Option<u32>, Option<String>)>,
    playlist_id: Option<String>,
    track_artists: Option<String>,
) -> Option<Card> {
    let id = id.trim().trim_start_matches("VL").to_string();
    let title = title.trim().to_string();
    if id.is_empty() || title.is_empty() {
        return None;
    }
    let (duration_secs, album) = track_extra.unwrap_or((None, None));
    let track = if kind == CardKind::Track {
        Some(Track {
            id: id.clone(),
            title: title.clone(),
            artists: track_artists.unwrap_or_else(|| track_artist_line(&subtitle)),
            album,
            album_id: None,
            duration_secs,
            thumbnail: thumbnail.clone(),
        })
    } else {
        None
    };
    let round = kind == CardKind::Artist;
    Some(Card {
        key: format!("{}:{}", kind.as_str(), id),
        kind,
        id,
        title,
        subtitle,
        thumbnail,
        round,
        track,
        playlist_id,
    })
}

/// Extract clean artist credits for a Track card from its subtitle runs. Home/Explore track
/// cards append metadata after the artists ("Artist • Album • 2024", "Artist • 111K views");
/// those suffixes must never become part of `Track::artists` (which is also used for the
/// clickable artist link on cards and for playback metadata).
fn track_artist_text(row: &Value, fallback: &str) -> String {
    let runs = row
        .pointer("/subtitle/runs")
        .and_then(Value::as_array)
        .or_else(|| {
            row.pointer("/flexColumns/1/musicResponsiveListItemFlexColumnRenderer/text/runs")
                .and_then(Value::as_array)
        })
        .or_else(|| row.pointer("/description/runs").and_then(Value::as_array));
    if let Some(runs) = runs {
        let mut artists: Vec<String> = Vec::new();
        for run in runs {
            let Some(text) = run.get("text").and_then(Value::as_str).map(str::trim) else {
                continue;
            };
            if text.is_empty() || is_track_metadata_token(text) {
                continue;
            }
            let is_artist = run
                .get("navigationEndpoint")
                .map(is_artist_endpoint)
                .unwrap_or(false);
            if is_artist
                && !artists
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(text))
            {
                artists.push(text.to_string());
            }
        }
        if !artists.is_empty() {
            return artists.join(", ");
        }
    }
    track_artist_line(fallback)
}

fn track_artist_line(raw: &str) -> String {
    raw.split(['•', '·'])
        .map(str::trim)
        .find(|part| !part.is_empty() && !is_track_metadata_token(part))
        .unwrap_or("")
        .to_string()
}

fn is_track_metadata_token(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    is_album_type_token(text)
        || extract_year(text).is_some()
        || matches!(
            lower.as_str(),
            "song" | "video" | "music video" | "song • single" | "песня" | "видео" | "клип"
        )
        || lower.ends_with(" views")
        || lower.ends_with(" view")
        || lower.ends_with(" просмотров")
        || lower.ends_with(" просмотра")
        || lower.ends_with(" просмотр")
        || lower.contains(" views")
        || lower.contains("просмотр")
}

fn album_subtitle(row: &Value, raw: &str) -> String {
    let mut artists: Vec<String> = Vec::new();
    let mut year: Option<String> = None;
    if let Some(runs) = row.pointer("/subtitle/runs").and_then(Value::as_array) {
        for run in runs {
            let text = run
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if text.is_empty() {
                continue;
            }
            if let Some(found) = extract_year(text) {
                year = Some(found);
            }
            let is_artist = run
                .get("navigationEndpoint")
                .map(is_artist_endpoint)
                .unwrap_or(false);
            if is_artist
                && !is_album_type_token(text)
                && !artists.iter().any(|existing| existing == text)
            {
                artists.push(text.to_string());
            }
        }
    }
    if !artists.is_empty() {
        let mut out = artists.join(", ");
        if let Some(y) = year {
            out.push_str(&format!(" • {y}"));
        }
        return out;
    }
    let parts: Vec<&str> = raw
        .split(['•', '·'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let mut kept: Vec<String> = Vec::new();
    let mut found_year: Option<String> = None;
    for part in &parts {
        if let Some(y) = extract_year(part) {
            found_year = Some(y);
            continue;
        }
        if is_album_type_token(part) {
            continue;
        }
        kept.push((*part).to_string());
    }
    if kept.is_empty() {
        if let Some(y) = found_year {
            return format!("Album • {y}");
        }
        return raw.trim().to_string();
    }
    let mut out = kept.join(" • ");
    if let Some(y) = found_year.or_else(|| extract_year(raw)) {
        out.push_str(&format!(" • {y}"));
    }
    out
}

fn extract_year(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < 4 {
        return None;
    }
    for window in chars.windows(4) {
        if window.iter().all(|c| c.is_ascii_digit()) {
            let value: String = window.iter().collect();
            if let Ok(year) = value.parse::<u32>() {
                if (1900..=2099).contains(&year) {
                    return Some(value);
                }
            }
        }
    }
    None
}

fn is_album_type_token(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    matches!(
        lower.as_str(),
        "album"
            | "single"
            | "ep"
            | "lp"
            | "mixtape"
            | "compilation"
            | "альбом"
            | "сингл"
            | "мини-альбом"
            | "сборник"
            | "playlist"
            | "плейлист"
    )
}

fn is_artist_endpoint(endpoint: &Value) -> bool {
    let Some(browse) = endpoint.get("browseEndpoint") else {
        return false;
    };
    if let Some(page_type) = browse
        .pointer("/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
        .and_then(Value::as_str)
    {
        if page_type.contains("ARTIST") {
            return true;
        }
    }
    browse
        .get("browseId")
        .and_then(Value::as_str)
        .map(|id| id.starts_with("UC") || id.starts_with("MPLA"))
        .unwrap_or(false)
}

fn extract_album_playlist_id(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            for key in ["audioPlaylistId", "playlistId", "browseId"] {
                if let Some(id) = map
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| id.starts_with("OLAK5uy_"))
                {
                    return Some(id.to_string());
                }
            }
            map.values().find_map(extract_album_playlist_id)
        }
        Value::Array(items) => items.iter().find_map(extract_album_playlist_id),
        _ => None,
    }
}

fn classify_endpoint(endpoint: &Value) -> Option<(CardKind, String)> {
    if let Some(browse) = endpoint.get("browseEndpoint") {
        let browse_id = browse
            .get("browseId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        if browse_id.starts_with("FEmusic_") {
            return None;
        }
        let page_type = browse
            .pointer(
                "/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType",
            )
            .and_then(Value::as_str)
            .unwrap_or("");
        let kind = if page_type.contains("ARTIST")
            || page_type.contains("USER_CHANNEL")
            || browse_id.starts_with("UC")
            || browse_id.starts_with("MPLA")
        {
            CardKind::Artist
        } else if page_type.contains("ALBUM")
            || page_type.contains("AUDIOBOOK")
            || browse_id.starts_with("MPRE")
        {
            CardKind::Album
        } else if page_type.contains("PODCAST")
            || page_type.contains("PLAYLIST")
            || browse_id.starts_with("VL")
            || browse_id.starts_with("RD")
            || browse_id.starts_with("PL")
            || browse_id.starts_with("OLAK5uy")
            || browse_id.starts_with("MPSP")
            || browse_id.starts_with("MPOD")
        {
            CardKind::Playlist
        } else {
            CardKind::Playlist
        };
        let id = if kind == CardKind::Playlist {
            ratings::normalize_playlist_id(browse_id)
        } else {
            browse_id.to_string()
        };
        return Some((kind, id));
    }
    if let Some(watch) = endpoint.get("watchEndpoint") {
        let video_id = watch
            .get("videoId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let playlist_id = watch
            .get("playlistId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(video_id) = video_id {
            return Some((CardKind::Track, video_id.to_string()));
        }
        if let Some(playlist_id) = playlist_id {
            return Some((
                CardKind::Playlist,
                ratings::normalize_playlist_id(playlist_id),
            ));
        }
    }
    if let Some(playlist_id) = endpoint
        .pointer("/watchPlaylistEndpoint/playlistId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some((
            CardKind::Playlist,
            ratings::normalize_playlist_id(playlist_id),
        ));
    }
    None
}

fn first_thumbnail(value: &Value) -> Option<String> {
    const POINTERS: [&str; 6] = [
        "/thumbnailRenderer/musicThumbnailRenderer/thumbnail/thumbnails",
        "/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails",
        "/thumbnail/croppedSquareThumbnailRenderer/thumbnail/thumbnails",
        "/thumbnail/thumbnails",
        "/thumbnailRenderer/thumbnail/thumbnails",
        "/thumbnail",
    ];
    for pointer in POINTERS {
        if let Some(thumb) = value.pointer(pointer) {
            if let Some(url) = best_thumbnail_from(thumb) {
                return Some(url);
            }
        }
    }
    // Fallback: locate the first non-empty `thumbnails` array anywhere in the renderer.
    fn find(node: &Value) -> Option<String> {
        match node {
            Value::Object(map) => {
                if let Some(thumbs) = map.get("thumbnails") {
                    if let Some(url) = best_thumbnail_from(thumbs) {
                        return Some(url);
                    }
                }
                map.values().find_map(find)
            }
            Value::Array(items) => items.iter().find_map(find),
            _ => None,
        }
    }
    find(value)
}

fn best_thumbnail_from(value: &Value) -> Option<String> {
    let array = if let Some(items) = value.as_array() {
        items.as_slice()
    } else if let Some(items) = value.get("thumbnails").and_then(Value::as_array) {
        items.as_slice()
    } else if let Some(url) = value.as_str() {
        return ratings::clean_avatar_url(url);
    } else {
        return None;
    };
    let mut best: Option<(u64, String)> = None;
    let mut last: Option<String> = None;
    for thumb in array {
        let raw = thumb
            .get("url")
            .and_then(Value::as_str)
            .or_else(|| thumb.as_str());
        let Some(url) = raw.and_then(ratings::clean_avatar_url) else {
            continue;
        };
        let width = thumb.get("width").and_then(Value::as_u64).unwrap_or(0);
        let height = thumb.get("height").and_then(Value::as_u64).unwrap_or(0);
        let area = if width > 0 && height > 0 {
            width.saturating_mul(height)
        } else {
            width.max(height)
        };
        if area > 0 && best.as_ref().map(|(a, _)| area >= *a).unwrap_or(true) {
            best = Some((area, url.clone()));
        }
        last = Some(url);
    }
    best.map(|(_, url)| url).or(last)
}

fn text_of(value: Option<&Value>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    if let Some(text) = value.as_str() {
        return text.trim().to_string();
    }
    if let Some(text) = value.get("simpleText").and_then(Value::as_str) {
        return text.trim().to_string();
    }
    if let Some(text) = value.get("content").and_then(Value::as_str) {
        return text.trim().to_string();
    }
    if let Some(text) = value.get("text").and_then(Value::as_str) {
        return text.trim().to_string();
    }
    if let Some(runs) = value.get("runs").and_then(Value::as_array) {
        let mut out = String::new();
        for run in runs {
            if let Some(text) = run.get("text").and_then(Value::as_str) {
                out.push_str(text);
            }
        }
        return out.trim().to_string();
    }
    String::new()
}

fn parse_duration(text: &str) -> Option<u32> {
    let cleaned = text.trim();
    if cleaned.is_empty() {
        return None;
    }
    let parts: Vec<&str> = cleaned.split(':').collect();
    if parts.len() > 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    let mut total: u32 = 0;
    for part in parts {
        total = total
            .saturating_mul(60)
            .saturating_add(part.parse::<u32>().ok()?);
    }
    if total > 0 {
        Some(total)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME_LOGGED_OUT: &str =
        include_str!("../tests/fixtures/ytm_account/home_logged_out.json");
    const HOME_SIGNED_IN: &str = include_str!("../tests/fixtures/ytm_account/home_signed_in.json");
    const EXPLORE: &str = include_str!("../tests/fixtures/ytm_account/explore.json");
    const MIXED_FOR_YOU: &str = include_str!("../tests/fixtures/ytm_account/mixed_for_you.json");
    const MOODS: &str = include_str!("../tests/fixtures/ytm_account/moods_and_genres.json");
    const SAVED_ALBUMS: &str = include_str!("../tests/fixtures/ytm_account/saved_albums.json");
    const SAVED_ALBUMS_CONTINUATION: &str =
        include_str!("../tests/fixtures/ytm_account/saved_albums_continuation.json");
    const SAVED_ALBUMS_SIGNIN: &str =
        include_str!("../tests/fixtures/ytm_account/saved_albums_signin_required.json");

    fn fixture(raw: &str) -> Value {
        serde_json::from_str(raw).expect("valid fixture JSON")
    }

    #[test]
    fn anonymous_home_parses_shelves_playlists_and_continuation() {
        let parsed = parse_home(&fixture(HOME_LOGGED_OUT));
        assert!(parsed.quick_picks.is_empty());
        assert!(!parsed.sections.is_empty());
        let first = &parsed.sections[0];
        assert!(!first.title.is_empty());
        assert!(!first.cards.is_empty());
        let playlist = first
            .cards
            .iter()
            .find(|c| c.kind == CardKind::Playlist)
            .expect("playlist card");
        assert!(
            !playlist.id.starts_with("VL"),
            "VL prefix stripped for browse"
        );
        assert!(playlist.thumbnail.is_some());
        assert!(parsed.continuation.is_some());
    }

    #[test]
    fn home_feed_keeps_home_continuation_token() {
        let parsed = parse_home(&fixture(HOME_SIGNED_IN));
        let feed = home_feed_from_parsed(parsed);
        assert_eq!(feed.continuation.as_deref(), Some("HOME_CONT_TOKEN"));
        assert!(feed.explore_shortcuts.is_empty());

        let parsed = parse_home(&fixture(HOME_LOGGED_OUT));
        let feed = home_feed_from_parsed(parsed);
        assert!(feed.continuation.is_some());
    }

    #[test]
    fn signed_in_home_extracts_quick_picks_account_mixes_and_radio_cards() {
        let parsed = parse_home(&fixture(HOME_SIGNED_IN));
        assert_eq!(parsed.quick_title, "Quick picks");
        assert_eq!(parsed.quick_picks.len(), 2);
        assert_eq!(parsed.quick_picks[0].kind, CardKind::Track);
        assert_eq!(parsed.quick_picks[0].id, "vid001");
        assert_eq!(
            parsed.quick_picks[0].track.as_ref().unwrap().duration_secs,
            Some(185)
        );
        assert_eq!(
            parsed.quick_picks[0].track.as_ref().unwrap().artists,
            "Artist One"
        );

        let profile = parsed.account.expect("account strapline parsed");
        assert_eq!(profile.name, "Test User");
        assert!(profile.thumb.as_deref().unwrap_or("").contains("s352"));

        let mixes = parsed
            .sections
            .iter()
            .find(|s| s.title == "Mixed for you")
            .expect("mixed shelf");
        let mix_card = &mixes.cards[0];
        assert_eq!(mix_card.kind, CardKind::Playlist);
        assert_eq!(mix_card.id, "RDCLAK5uy_mix1");
        assert!(!mix_card.id.starts_with("VL"));

        let radio = parsed
            .sections
            .iter()
            .flat_map(|s| s.cards.iter())
            .find(|c| c.id == "RDAMVMvid001")
            .expect("watch-playlist radio card");
        assert_eq!(radio.kind, CardKind::Playlist);

        let album = parsed
            .sections
            .iter()
            .flat_map(|s| s.cards.iter())
            .find(|c| c.kind == CardKind::Album)
            .expect("album card");
        assert!(album.id.starts_with("MPRE"));
    }

    #[test]
    fn explore_parses_shortcuts_and_all_shelf_renderer_kinds() {
        let feed = parse_explore(&fixture(EXPLORE));
        assert!(!feed.shortcuts.is_empty());
        assert!(feed
            .shortcuts
            .iter()
            .any(|s| s.title == "New releases" && s.browse_id == NEW_RELEASES_BROWSE_ID));
        assert!(feed
            .sections
            .iter()
            .any(|s| s.title == "New albums & singles"));
        let trending = feed
            .sections
            .iter()
            .find(|s| s.title == "Trending")
            .expect("trending shelf");
        assert_eq!(trending.cards[0].kind, CardKind::Track);
        assert!(trending.cards[0].id.len() > 3);
        let videos = feed
            .sections
            .iter()
            .find(|s| s.title == "New music videos")
            .expect("videos shelf");
        assert_eq!(videos.cards[0].kind, CardKind::Track);
        let video_artists = videos.cards[0].track.as_ref().unwrap().artists.as_str();
        assert_eq!(
            video_artists, "ZYARA",
            "metadata suffix leaked into artists: {video_artists}"
        );
        assert!(!video_artists.contains("views"));
    }

    #[test]
    fn mixed_for_you_grid_returns_normalized_playlist_cards() {
        let grid = parse_playlist_grid(&fixture(MIXED_FOR_YOU));
        assert!(!grid.cards.is_empty());
        assert!(grid.cards.iter().all(|c| c.kind == CardKind::Playlist));
        assert!(grid.cards.iter().all(|c| !c.id.starts_with("VL")));
        assert!(grid.cards.iter().any(|c| c.id == "RDCLAK5uy_my_mix_1"));
        assert!(grid.continuation.is_some());
    }

    #[test]
    fn saved_albums_grid_preserves_name_artists_year_cover_and_ids() {
        let parsed = parse_library_albums(&fixture(SAVED_ALBUMS));
        assert_eq!(parsed.cards.len(), 3);
        assert!(parsed.cards.iter().all(|c| c.kind == CardKind::Album));
        let night = &parsed.cards[0];
        assert_eq!(night.id, "MPREb_nightdrive");
        assert_eq!(night.title, "Night Drive");
        assert_eq!(night.subtitle, "Neon Artist • 2021");
        assert_eq!(
            night.thumbnail.as_deref(),
            Some("https://lh3.googleusercontent.com/album1=w544-h544-l90-rj")
        );
        assert_eq!(night.playlist_id.as_deref(), Some("OLAK5uy_nightdrive"));

        let two = &parsed.cards[1];
        assert_eq!(two.id, "MPREb_twoartists");
        assert_eq!(two.title, "Two Artists");
        assert_eq!(two.subtitle, "Artist One, Artist Two • 2023");
        assert_eq!(two.playlist_id, None);

        let old = &parsed.cards[2];
        assert_eq!(old.id, "MPREb_oldsingle");
        assert_eq!(old.subtitle, "Solo Artist • 2019");
        assert_eq!(
            old.thumbnail.as_deref(),
            Some("https://lh3.googleusercontent.com/album3=w544-h544-l90-rj")
        );

        assert_eq!(parsed.continuation.as_deref(), Some("ALBUM_GRID_PAGE_2"));
    }

    #[test]
    fn saved_albums_continuation_parses_grid_continuation_and_next_token() {
        let parsed = parse_library_albums(&fixture(SAVED_ALBUMS_CONTINUATION));
        assert_eq!(parsed.cards.len(), 1);
        let card = &parsed.cards[0];
        assert_eq!(card.kind, CardKind::Album);
        assert_eq!(card.id, "MPREb_secondpage");
        assert_eq!(card.title, "Second Page Album");
        assert_eq!(card.subtitle, "Page Artist • 2024");
        assert_eq!(card.playlist_id.as_deref(), Some("OLAK5uy_secondpage"));
        assert_eq!(parsed.continuation.as_deref(), Some("ALBUM_GRID_PAGE_3"));
    }

    #[test]
    fn saved_albums_signin_prompt_is_detected_instead_of_empty_complete_library() {
        let value = fixture(SAVED_ALBUMS_SIGNIN);
        assert!(is_sign_in_required(&value));
        assert!(parse_library_albums(&value).cards.is_empty());
        assert!(!is_sign_in_required(&fixture(SAVED_ALBUMS)));
    }

    #[test]
    fn moods_and_genres_grid_parses_navigation_buttons() {
        let mut shortcuts = Vec::new();
        let sections = parse_sections(&fixture(MOODS), &mut shortcuts);
        assert!(sections.is_empty());
        assert!(shortcuts.len() >= 2);
        assert!(shortcuts
            .iter()
            .any(|s| s.title == "Chill" && s.params.is_some()));
    }

    #[test]
    fn malformed_and_empty_payloads_do_not_panic() {
        for value in [
            json!({}),
            json!({"contents": "nope"}),
            json!([]),
            json!(null),
        ] {
            let home = parse_home(&value);
            assert!(home.is_empty());
            let explore = parse_explore(&value);
            assert!(explore.is_empty());
            let grid = parse_playlist_grid(&value);
            assert!(grid.cards.is_empty());
        }
    }

    #[test]
    fn request_bodies_match_web_remix_contexts() {
        let scope = SessionScope {
            logged_in: true,
            auth_user: "0".into(),
            page_id: Some("page".into()),
            data_sync_id: Some("sync".into()),
            visitor_data: Some("visitor".into()),
            client_version: Some("1.20260101.01.00".into()),
        };
        let signed =
            build_authenticated_browse_body("ru", "RU", &scope, Some(HOME_BROWSE_ID), None, None);
        assert_eq!(signed["browseId"], HOME_BROWSE_ID);
        assert_eq!(signed["context"]["client"]["clientName"], "WEB_REMIX");
        assert_eq!(signed["context"]["client"]["hl"], "ru");
        assert_eq!(signed["context"]["client"]["visitorData"], "visitor");
        assert_eq!(signed["context"]["user"]["onBehalfOfUser"], "sync");

        let anon =
            build_anonymous_browse_body("en", "US", None, Some(EXPLORE_BROWSE_ID), None, None);
        assert_eq!(anon["browseId"], EXPLORE_BROWSE_ID);
        assert_eq!(anon["context"]["client"]["clientName"], "WEB_REMIX");
        assert_eq!(anon["context"]["client"]["gl"], "US");

        let cont = build_anonymous_browse_body("en", "US", None, None, None, Some("token123"));
        assert_eq!(cont["continuation"], "token123");
        assert_eq!(cont["ctoken"], "token123");
        assert!(cont.get("browseId").is_none());
    }

    #[test]
    fn duration_parser_handles_minutes_and_hours() {
        assert_eq!(parse_duration("3:05"), Some(185));
        assert_eq!(parse_duration("1:02:03"), Some(3723));
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("Live"), None);
    }

    #[test]
    fn quick_picks_title_detection_is_localized() {
        assert!(is_quick_picks_title("Quick picks"));
        assert!(is_quick_picks_title("Быстрый выбор"));
        assert!(!is_quick_picks_title("Mixed for you"));
    }
}
