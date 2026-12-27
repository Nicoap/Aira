//! Raw WEB_REMIX `browse` helpers for the legacy "More albums" / "More singles"
//! screens (old `YouTube.browse` + `MoreAlbumsViewModel`).
//!
//! `MPAD<channelId>` with the album or single params returns a page of cards.
//! rustypipe does not expose those params, so the host posts the same WEB_REMIX
//! browse body directly and maps the two-row / responsive-list renderers into
//! the shared [`Card`] model used by every other list in the app.

use std::collections::HashSet;

use serde_json::{json, Value};

use crate::models::{Card, CardKind, MoreAlbumsPage, Track};
use crate::ratings;

/// Old `MoreAlbumsViewModel.ALBUM_PARAM`.
pub const ALBUM_MORE_PARAM: &str = "ggMIegYIARoCAQI%3D";
/// Old `MoreAlbumsViewModel.SINGLE_PARAM`.
pub const SINGLE_MORE_PARAM: &str = "ggMIegYIAhoCAQI%3D";

/// Which list the "More" entry on an artist opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlbumMoreKind {
    Album,
    Single,
}

impl AlbumMoreKind {
    /// Accept the persisted/route value (`album`, `single`); unknown values fall back to albums.
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "single" | "singles" => AlbumMoreKind::Single,
            _ => AlbumMoreKind::Album,
        }
    }

    pub fn params(self) -> &'static str {
        match self {
            AlbumMoreKind::Album => ALBUM_MORE_PARAM,
            AlbumMoreKind::Single => SINGLE_MORE_PARAM,
        }
    }
}

/// Old ArtistScreen built `MPAD${channelId}` before navigating. Accept already-prefixed ids too.
pub fn browse_id_for_artist(id: &str) -> String {
    let trimmed = id.trim();
    if trimmed.to_ascii_uppercase().starts_with("MPAD") {
        trimmed.to_string()
    } else {
        format!("MPAD{trimmed}")
    }
}

/// Build the WEB_REMIX `/browse` request body shared by first page and continuations.
pub fn build_browse_body(
    hl: &str,
    gl: &str,
    browse_id: &str,
    params: Option<&str>,
    continuation: Option<&str>,
    visitor_data: Option<&str>,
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
        "browseId": browse_id,
    });
    if let Some(params) = params.map(str::trim).filter(|s| !s.is_empty()) {
        body["params"] = json!(params);
    }
    if let Some(token) = continuation.map(str::trim).filter(|s| !s.is_empty()) {
        body["continuation"] = json!(token);
    }
    body
}

/// Parse a WEB_REMIX browse response into a page title and card list.
///
/// Supports `gridRenderer`, `musicCarouselShelfRenderer`, `musicShelfRenderer`
/// and `musicResponsiveListItemRenderer` items, which cover the current
/// `MPAD` responses and older layouts. Duplicate cards (same kind + id) are
/// dropped in first-seen order. Malformed input yields an empty page.
pub fn parse_album_more(value: &Value) -> MoreAlbumsPage {
    let mut page = MoreAlbumsPage {
        title: header_title(value),
        cards: Vec::new(),
    };
    let mut seen: HashSet<String> = HashSet::new();

    for section in section_contents(value) {
        if let Some(grid) = section.get("gridRenderer") {
            if page.title.is_empty() {
                page.title = text_of(grid.pointer("/header/gridHeaderRenderer/title"));
            }
            push_items(&mut page.cards, &mut seen, grid.get("items"));
        } else if let Some(carousel) = section.get("musicCarouselShelfRenderer") {
            if page.title.is_empty() {
                page.title = text_of(
                    carousel.pointer("/header/musicCarouselShelfBasicHeaderRenderer/title"),
                );
            }
            push_items(&mut page.cards, &mut seen, carousel.get("contents"));
        } else if let Some(shelf) = section.get("musicShelfRenderer") {
            if page.title.is_empty() {
                page.title = text_of(shelf.pointer("/title"));
            }
            push_items(&mut page.cards, &mut seen, shelf.get("contents"));
        } else if let Some(items) = section
            .pointer("/itemSectionRenderer/contents")
            .and_then(Value::as_array)
        {
            for item in items {
                if let Some(shelf) = item.get("musicShelfRenderer") {
                    push_items(&mut page.cards, &mut seen, shelf.get("contents"));
                } else {
                    push_item(&mut page.cards, &mut seen, item);
                }
            }
        }
    }

    // Continuation responses (`gridContinuation` / `musicShelfContinuation`).
    if let Some(continuation) = value.get("continuationContents") {
        if let Some(items) = continuation.pointer("/gridContinuation/items") {
            push_items(&mut page.cards, &mut seen, Some(items));
        }
        if let Some(items) = continuation.pointer("/musicShelfContinuation/contents") {
            push_items(&mut page.cards, &mut seen, Some(items));
        }
    }

    for action in value.get("onResponseReceivedActions").and_then(Value::as_array).into_iter().flatten() {
        push_items(&mut page.cards, &mut seen, action.pointer("/appendContinuationItemsAction/continuationItems"));
    }
    page
}

pub(crate) fn artist_continuation(value: &Value) -> Option<&str> {
    let rows = section_contents(value);
    rows.into_iter()
        .flat_map(|row| [row.get("gridRenderer"), row.get("musicShelfRenderer")])
        .chain([
            value.pointer("/continuationContents/gridContinuation"),
            value.pointer("/continuationContents/musicShelfContinuation"),
            value.pointer("/onResponseReceivedActions/0/appendContinuationItemsAction"),
        ])
        .flatten()
        .find_map(|shelf| {
            shelf.pointer("/continuations/0/nextContinuationData/continuation").and_then(Value::as_str)
                .or_else(|| {
                    let tail = shelf.get("items").or_else(|| shelf.get("contents"))
                        .or_else(|| shelf.get("continuationItems"))?.as_array()?.last()?;
                    tail.pointer("/continuationItemRenderer/continuationEndpoint/continuationCommand/token")?.as_str()
                })
        })
        .filter(|token| !token.is_empty())
}

fn section_contents(value: &Value) -> Vec<&Value> {
    const POINTERS: [&str; 3] = [
        "/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents",
        "/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer/contents",
        "/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents",
    ];
    let mut out = Vec::new();
    for pointer in POINTERS {
        if let Some(items) = value.pointer(pointer).and_then(Value::as_array) {
            out.extend(items.iter());
        }
    }
    out
}

fn header_title(value: &Value) -> String {
    const HEADERS: [&str; 4] = [
        "musicHeaderRenderer",
        "musicImmersiveHeaderRenderer",
        "musicResponsiveHeaderRenderer",
        "musicVisualHeaderRenderer",
    ];
    let Some(header) = value.get("header") else {
        return String::new();
    };
    for key in HEADERS {
        if let Some(h) = header.get(key) {
            let title = text_of(h.get("title"));
            if !title.is_empty() {
                return title;
            }
        }
    }
    String::new()
}

fn push_items(cards: &mut Vec<Card>, seen: &mut HashSet<String>, items: Option<&Value>) {
    let Some(items) = items.and_then(Value::as_array) else {
        return;
    };
    for item in items {
        push_item(cards, seen, item);
    }
}

fn push_item(cards: &mut Vec<Card>, seen: &mut HashSet<String>, item: &Value) {
    if let Some(card) = card_from_item(item) {
        if seen.insert(format!("{}:{}", card.kind.as_str(), card.id)) {
            cards.push(card);
        }
    }
}

fn card_from_item(item: &Value) -> Option<Card> {
    if let Some(row) = item.get("musicTwoRowItemRenderer") {
        return card_from_two_row(row);
    }
    if let Some(row) = item.get("musicResponsiveListItemRenderer") {
        return card_from_responsive_row(row);
    }
    None
}

fn card_from_two_row(row: &Value) -> Option<Card> {
    let title = text_of(row.get("title"));
    let subtitle = text_of(row.get("subtitle"));
    let thumbnail = thumbnail_url(row);
    let endpoint = row.get("navigationEndpoint")?;
    let (kind, id) = classify_endpoint(endpoint)?;
    finish_card(kind, id, title, subtitle, thumbnail)
}

fn card_from_responsive_row(row: &Value) -> Option<Card> {
    let columns = row.get("flexColumns").and_then(Value::as_array);
    let title = columns
        .and_then(|c| c.first())
        .and_then(|c| c.pointer("/musicResponsiveListItemFlexColumnRenderer/text"))
        .map(|t| text_of(Some(t)))
        .unwrap_or_default();
    let subtitle = columns
        .and_then(|c| c.get(1))
        .and_then(|c| c.pointer("/musicResponsiveListItemFlexColumnRenderer/text"))
        .map(|t| text_of(Some(t)))
        .unwrap_or_default();
    let thumbnail = thumbnail_url(row);
    let endpoint = row.get("navigationEndpoint")?;
    let (kind, id) = classify_endpoint(endpoint)?;
    finish_card(kind, id, title, subtitle, thumbnail)
}

fn finish_card(
    kind: CardKind,
    id: String,
    title: String,
    subtitle: String,
    thumbnail: Option<String>,
) -> Option<Card> {
    let id = id.trim().to_string();
    let title = title.trim().to_string();
    if id.is_empty() || title.is_empty() {
        return None;
    }
    let track = if kind == CardKind::Track {
        Some(Track {
            id: id.clone(),
            title: title.clone(),
            artists: subtitle.clone(),
            album: None,
            album_id: None,
            duration_secs: None,
            thumbnail: thumbnail.clone(),
        })
    } else {
        None
    };
    Some(Card {
        key: format!("{}:{}", kind.as_str(), id),
        kind,
        id,
        title,
        subtitle,
        thumbnail,
        round: kind == CardKind::Artist,
        track,
        playlist_id: None,
    })
}

fn classify_endpoint(endpoint: &Value) -> Option<(CardKind, String)> {
    if let Some(browse_id) = endpoint
        .pointer("/browseEndpoint/browseId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let page_type = endpoint
            .pointer("/browseEndpoint/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
            .and_then(Value::as_str)
            .unwrap_or("");
        let kind = if page_type.contains("ARTIST")
            || browse_id.starts_with("UC")
            || browse_id.starts_with("MPLA")
        {
            CardKind::Artist
        } else if page_type.contains("PODCAST")
            || browse_id.starts_with("MPSP")
            || page_type.contains("PLAYLIST")
            || browse_id.starts_with("VL")
        {
            CardKind::Playlist
        } else if page_type.contains("ALBUM")
            || page_type.contains("AUDIOBOOK")
            || browse_id.starts_with("MPRE")
        {
            CardKind::Album
        } else {
            // `MPAD` album lists are overwhelmingly albums; keep unknown browse cards
            // openable as albums rather than dropping them.
            CardKind::Album
        };
        return Some((kind, browse_id.to_string()));
    }
    if let Some(video_id) = endpoint
        .pointer("/watchEndpoint/videoId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some((CardKind::Track, video_id.to_string()));
    }
    None
}

fn thumbnail_url(value: &Value) -> Option<String> {
    const POINTERS: [&str; 3] = [
        "/thumbnailRenderer/musicThumbnailRenderer/thumbnail/thumbnails",
        "/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails",
        "/thumbnail/thumbnails",
    ];
    for pointer in POINTERS {
        let Some(thumbs) = value.pointer(pointer).and_then(Value::as_array) else {
            continue;
        };
        let mut best: Option<(u64, &str)> = None;
        for thumb in thumbs {
            let Some(url) = thumb
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let width = thumb.get("width").and_then(Value::as_u64).unwrap_or(0);
            if best.map(|(w, _)| width > w).unwrap_or(true) {
                best = Some((width, url));
            }
        }
        if let Some((_, url)) = best {
            return Some(url.to_string());
        }
    }
    None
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
    if let Some(runs) = value.get("runs").and_then(Value::as_array) {
        let mut out = String::new();
        for run in runs {
            if let Some(text) = run.get("text").and_then(Value::as_str) {
                out.push_str(text);
            }
        }
        return out.trim().to_string();
    }
    if let Some(text) = value.get("content").and_then(Value::as_str) {
        return text.trim().to_string();
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_row(title: &str, subtitle: &str, browse_id: &str, page_type: &str) -> Value {
        json!({
            "musicTwoRowItemRenderer": {
                "title": { "runs": [{ "text": title }] },
                "subtitle": { "runs": [{ "text": subtitle }] },
                "thumbnailRenderer": {
                    "musicThumbnailRenderer": {
                        "thumbnail": {
                            "thumbnails": [
                                { "url": "https://img/small.jpg", "width": 120 },
                                { "url": "https://img/large.jpg", "width": 544 }
                            ]
                        }
                    }
                },
                "navigationEndpoint": {
                    "browseEndpoint": {
                        "browseId": browse_id,
                        "browseEndpointContextSupportedConfigs": {
                            "browseEndpointContextMusicConfig": { "pageType": page_type }
                        }
                    }
                }
            }
        })
    }

    #[test]
    fn artist_grid_pagination_reads_both_token_shapes() {
        let grid = json!({"continuationContents":{"gridContinuation":{
            "continuations":[{"nextContinuationData":{"continuation":"page-2"}}]
        }}});
        assert_eq!(artist_continuation(&grid), Some("page-2"));
        let action = json!({"onResponseReceivedActions":[{"appendContinuationItemsAction":{
            "continuationItems":[{"continuationItemRenderer":{"continuationEndpoint":{
                "continuationCommand":{"token":"page-3"}
            }}}]
        }}]});
        assert_eq!(artist_continuation(&action), Some("page-3"));
        assert_eq!(artist_continuation(&json!({})), None);
    }

    #[test]
    fn album_more_kind_params_and_browse_id() {
        assert_eq!(AlbumMoreKind::parse("single").params(), SINGLE_MORE_PARAM);
        assert_eq!(AlbumMoreKind::parse("Singles").params(), SINGLE_MORE_PARAM);
        assert_eq!(AlbumMoreKind::parse("album").params(), ALBUM_MORE_PARAM);
        assert_eq!(AlbumMoreKind::parse("").params(), ALBUM_MORE_PARAM);
        assert_eq!(browse_id_for_artist("UC123"), "MPADUC123");
        assert_eq!(browse_id_for_artist("  MPADUC123 "), "MPADUC123");
        assert_eq!(browse_id_for_artist(""), "MPAD");
    }

    #[test]
    fn build_browse_body_contains_web_remix_context() {
        let body = build_browse_body(
            "ru",
            "RU",
            "MPADUC123",
            Some(ALBUM_MORE_PARAM),
            None,
            Some("visitor-1"),
        );
        assert_eq!(body["browseId"], "MPADUC123");
        assert_eq!(body["params"], ALBUM_MORE_PARAM);
        assert!(body.get("continuation").is_none());
        assert_eq!(body["context"]["client"]["clientName"], "WEB_REMIX");
        assert_eq!(body["context"]["client"]["hl"], "ru");
        assert_eq!(body["context"]["client"]["gl"], "RU");
        assert_eq!(body["context"]["client"]["visitorData"], "visitor-1");

        let continuation = build_browse_body("en", "US", "", None, Some("token-2"), None);
        assert_eq!(continuation["continuation"], "token-2");
        assert!(continuation.get("params").is_none());
        assert!(continuation["context"]["client"]
            .get("visitorData")
            .is_none());
    }

    #[test]
    fn parse_album_more_reads_grid_carousel_and_dedupes() {
        let value = json!({
            "header": {
                "musicHeaderRenderer": {
                    "title": { "runs": [{ "text": "More albums" }] }
                }
            },
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [
                                        {
                                            "gridRenderer": {
                                                "header": {
                                                    "gridHeaderRenderer": {
                                                        "title": { "runs": [{ "text": "Albums" }] }
                                                    }
                                                },
                                                "items": [
                                                    two_row("First Album", "Artist A • 2024", "MPREb_1", "MUSIC_PAGE_TYPE_ALBUM"),
                                                    two_row("First Album again", "Artist A • 2024", "MPREb_1", "MUSIC_PAGE_TYPE_ALBUM"),
                                                    two_row("A Playlist", "Playlist", "VLPL123", "MUSIC_PAGE_TYPE_PLAYLIST")
                                                ]
                                            }
                                        },
                                        {
                                            "musicCarouselShelfRenderer": {
                                                "header": {
                                                    "musicCarouselShelfBasicHeaderRenderer": {
                                                        "title": { "runs": [{ "text": "Singles" }] }
                                                    }
                                                },
                                                "contents": [
                                                    two_row("Artist A", "1.2K subscribers", "UC123", "MUSIC_PAGE_TYPE_ARTIST")
                                                ]
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }]
                }
            }
        });
        let page = parse_album_more(&value);
        assert_eq!(page.title, "More albums");
        assert_eq!(page.cards.len(), 3);
        assert_eq!(page.cards[0].kind, CardKind::Album);
        assert_eq!(page.cards[0].id, "MPREb_1");
        assert_eq!(page.cards[0].title, "First Album");
        assert_eq!(page.cards[0].subtitle, "Artist A • 2024");
        assert_eq!(
            page.cards[0].thumbnail.as_deref(),
            Some("https://img/large.jpg")
        );
        assert_eq!(page.cards[0].key, "album:MPREb_1");
        assert!(page.cards[0].track.is_none());
        assert_eq!(page.cards[1].kind, CardKind::Playlist);
        assert_eq!(page.cards[1].id, "VLPL123");
        assert_eq!(page.cards[2].kind, CardKind::Artist);
        assert_eq!(page.cards[2].id, "UC123");
        assert!(page.cards[2].round);
    }

    #[test]
    fn parse_album_more_reads_responsive_rows_podcast_and_video() {
        let value = json!({
            "header": {
                "musicImmersiveHeaderRenderer": {
                    "title": { "simpleText": "Singles" }
                }
            },
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "musicShelfRenderer": {
                                            "contents": [
                                                {
                                                    "musicResponsiveListItemRenderer": {
                                                        "flexColumns": [
                                                            { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Responsive Single" }] } } },
                                                            { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Artist B" }, { "text": " • 2025" }] } } }
                                                        ],
                                                        "thumbnail": {
                                                            "musicThumbnailRenderer": {
                                                                "thumbnail": {
                                                                    "thumbnails": [{ "url": "https://img/resp.jpg", "width": 360 }]
                                                                }
                                                            }
                                                        },
                                                        "navigationEndpoint": {
                                                            "browseEndpoint": {
                                                                "browseId": "MPREb_2",
                                                                "browseEndpointContextSupportedConfigs": {
                                                                    "browseEndpointContextMusicConfig": { "pageType": "MUSIC_PAGE_TYPE_ALBUM" }
                                                                }
                                                            }
                                                        }
                                                    }
                                                },
                                                two_row("A Podcast", "Show", "MPSP123", "MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE"),
                                                {
                                                    "musicTwoRowItemRenderer": {
                                                        "title": { "runs": [{ "text": "Music Video" }] },
                                                        "subtitle": { "runs": [{ "text": "Artist C" }] },
                                                        "navigationEndpoint": {
                                                            "watchEndpoint": { "videoId": "vid-9" }
                                                        }
                                                    }
                                                }
                                            ]
                                        }
                                    }]
                                }
                            }
                        }
                    }]
                }
            }
        });
        let page = parse_album_more(&value);
        assert_eq!(page.title, "Singles");
        assert_eq!(page.cards.len(), 3);
        assert_eq!(page.cards[0].kind, CardKind::Album);
        assert_eq!(page.cards[0].id, "MPREb_2");
        assert_eq!(page.cards[0].subtitle, "Artist B • 2025");
        assert_eq!(
            page.cards[0].thumbnail.as_deref(),
            Some("https://img/resp.jpg")
        );
        assert_eq!(page.cards[1].kind, CardKind::Playlist);
        assert_eq!(page.cards[1].id, "MPSP123");
        assert_eq!(page.cards[2].kind, CardKind::Track);
        assert_eq!(page.cards[2].id, "vid-9");
        assert_eq!(
            page.cards[2].track.as_ref().map(|t| t.artists.as_str()),
            Some("Artist C")
        );
    }

    #[test]
    fn parse_album_more_tolerates_empty_and_malformed_payloads() {
        assert!(parse_album_more(&json!({})).cards.is_empty());
        assert!(parse_album_more(&json!({ "contents": "nope" }))
            .cards
            .is_empty());
        let bad = json!({
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "gridRenderer": {
                                            "items": [
                                                { "musicTwoRowItemRenderer": { "title": { "runs": [{ "text": "No endpoint" }] } } },
                                                { "musicTwoRowItemRenderer": { "title": { "runs": [] }, "navigationEndpoint": { "browseEndpoint": { "browseId": "MPREb_x" } } } },
                                                { "unrelated": true }
                                            ]
                                        }
                                    }]
                                }
                            }
                        }
                    }]
                }
            }
        });
        assert!(parse_album_more(&bad).cards.is_empty());
    }
}
