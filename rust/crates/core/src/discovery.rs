//! Discovery helpers ported from old Aira: local listening mix, listening
//! analytics and genre mixes.
//!
//! Everything in this module is deterministic for a given seed and input
//! database state: randomness comes from a small local xorshift64* generator
//! instead of an external `rand` dependency.

use std::collections::HashSet;

use anyhow::{anyhow, Result};

use crate::catalog::Catalog;
use crate::models::{CardKind, GenrePage, TopAlbum, TopArtist, Track};
use crate::store::Store;

/// Default number of tracks requested by callers of the mix generators.
pub const DEFAULT_MIX_LIMIT: usize = 25;

/// Maximum number of playlists that are read when building a genre mix.
const MAX_GENRE_PLAYLISTS: usize = 6;

/// Rolling window (days) tried first for the local mix.
const LOCAL_MIX_PRIMARY_DAYS: i64 = 60;
/// Wider rolling window (days) used when the primary window is too sparse.
const LOCAL_MIX_WIDENED_DAYS: i64 = 3650;
/// Minimum number of play-history entries in the primary window before the
/// widened window is consulted.
const LOCAL_MIX_MIN_ENTRIES: usize = 10;
/// Maximum number of rows fetched per `top_tracks` query.
const LOCAL_MIX_FETCH_LIMIT: i64 = 500;

/// Small deterministic xorshift64* generator.
///
/// A zero seed is remapped to a fixed non-zero constant so that the state can
/// never collapse to zero (which would make every subsequent output zero).
struct MixRng {
    state: u64,
}

impl MixRng {
    fn new(seed: u64) -> Self {
        const ZERO_SEED_FALLBACK: u64 = 0x9E37_79B9_7F4A_7C15;
        Self {
            state: if seed == 0 {
                ZERO_SEED_FALLBACK
            } else {
                seed
            },
        }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform float in `[0, 1)` with 53 bits of precision.
    fn next_unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Uniform integer in `[0, upper)` using rejection sampling (no modulo
    /// bias). `upper` must be greater than zero.
    fn below(&mut self, upper: usize) -> usize {
        debug_assert!(upper > 0);
        let upper = upper as u64;
        let threshold = upper.wrapping_neg() % upper;
        loop {
            let value = self.next_u64();
            if value >= threshold {
                return (value % upper) as usize;
            }
        }
    }
}

/// Number of tracks and summary statistics for the selected mood/genre.
#[derive(Clone, Debug, Default)]
pub struct ListeningAnalytics {
    /// Most played tracks in the window with their play counts.
    pub top_tracks: Vec<(Track, i64)>,
    /// Most played artists in the window with their play counts.
    pub top_artists: Vec<TopArtist>,
    /// Most played albums in the window with their play counts.
    pub top_albums: Vec<TopAlbum>,
    /// Number of distinct tracks in the recent-listening table, capped by the
    /// requested `limit`.
    pub recent_count: usize,
}

/// Builds a deterministic local "For you" mix from local play history.
///
/// Candidate selection:
/// 1. Top tracks for the last 60 days (`top_tracks(500, Some(60))`).
/// 2. If that yields fewer than 10 entries (or is empty / fails), top tracks
///    for the last 3650 days (`top_tracks(500, Some(3650))`).
/// 3. If that is still empty, the most recent tracks (`recent_tracks` with a
///    fetch limit of `limit.max(25)`), which are not part of play history yet.
///
/// Each play-history candidate is weighted by `sqrt(play_count.max(1))`;
/// recent-only fallback candidates all have weight `1.0`. Tracks are drawn
/// without replacement by weighted random selection and returned in draw
/// order, up to `min(limit, candidate_count)` tracks. Candidates are sorted by
/// track id before sampling so SQLite tie ordering in the store queries cannot
/// change the mixture. `limit == 0` returns an empty vector.
///
/// Store errors are tolerated as empty results, so an unavailable database
/// yields an empty mix. The same seed and same candidate set/weights always
/// produce the same output.
pub fn generate_local_mix(store: &Store, seed: u64, limit: usize) -> Vec<Track> {
    if limit == 0 {
        return Vec::new();
    }

    // Disliked tracks never enter an automatically generated mix: drop them before the
    // candidate count/weights are computed and from the recent-only fallback as well.
    let mut candidates: Vec<(Track, i64)> = store
        .top_tracks(LOCAL_MIX_FETCH_LIMIT, Some(LOCAL_MIX_PRIMARY_DAYS))
        .unwrap_or_default()
        .into_iter()
        .filter(|(track, _)| !store.is_disliked(&track.id))
        .collect();

    if candidates.len() < LOCAL_MIX_MIN_ENTRIES {
        candidates = store
            .top_tracks(LOCAL_MIX_FETCH_LIMIT, Some(LOCAL_MIX_WIDENED_DAYS))
            .unwrap_or_default()
            .into_iter()
            .filter(|(track, _)| !store.is_disliked(&track.id))
            .collect();
    }

    let (tracks, weights) = if candidates.is_empty() {
        let fetch_limit = clamp_to_i64(limit.max(DEFAULT_MIX_LIMIT));
        let mut recent: Vec<Track> = store
            .recent_tracks(fetch_limit)
            .unwrap_or_default()
            .into_iter()
            .filter(|track| !store.is_disliked(&track.id))
            .collect();
        recent.sort_by(|a, b| a.id.cmp(&b.id));
        let weights = vec![1.0; recent.len()];
        (recent, weights)
    } else {
        candidates.sort_by(|a, b| a.0.id.cmp(&b.0.id));
        let weights = candidates
            .iter()
            .map(|(_, plays)| ((*plays).max(1) as f64).sqrt())
            .collect();
        let tracks = candidates.into_iter().map(|(track, _)| track).collect();
        (tracks, weights)
    };

    let mut rng = MixRng::new(seed);
    weighted_sample_without_replacement(tracks, weights, limit, &mut rng)
}

/// Collects listening analytics for the last `days` days.
///
/// Mirrors the old Aira dashboard: top tracks/artists/albums are limited to
/// `limit` entries each, and `recent_count` is the number of recently played
/// tracks returned by `recent_tracks(limit)`. Failed store queries yield empty
/// sections (and `recent_count == 0`) instead of an error.
pub fn listening_analytics(store: &Store, days: u32, limit: usize) -> ListeningAnalytics {
    let sql_limit = clamp_to_i64(limit);
    let window = Some(days as i64);

    let top_tracks = store.top_tracks(sql_limit, window).unwrap_or_default();
    let top_artists = store.top_artists(sql_limit, window).unwrap_or_default();
    let top_albums = store.top_albums(sql_limit, window).unwrap_or_default();
    let recent_count = store
        .recent_tracks(sql_limit)
        .map(|tracks| tracks.len())
        .unwrap_or(0);

    ListeningAnalytics {
        top_tracks,
        top_artists,
        top_albums,
        recent_count,
    }
}

/// Builds a deterministic mix for a genre from its playlists.
///
/// Steps:
/// 1. Fetch the genre page (`Catalog::genre_page`). Errors are returned.
/// 2. Collect unique playlist ids from playlist-kind cards across all
///    sections, in section/card order, capped at 6 playlists.
/// 3. Fetch each playlist's tracks; an error for an individual playlist is
///    tolerated and the remaining playlists are still used.
/// 4. Flatten tracks and deduplicate by `track.id`, keeping the first
///    occurrence.
/// 5. Shuffle deterministically with `seed` (Fisher-Yates) and truncate to
///    `limit`.
///
/// Returns an error when the genre page has no playlist cards or when no
/// tracks could be collected (including when every playlist fetch failed).
/// `limit == 0` returns an empty vector once tracks are found.
pub async fn generate_genre_mix(
    catalog: &Catalog,
    genre_id: &str,
    seed: u64,
    limit: usize,
) -> Result<Vec<Track>> {
    let page = catalog.genre_page(genre_id).await?;
    let playlist_ids = collect_playlist_ids(&page);

    let mut tracks: Vec<Track> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut errors: Vec<String> = Vec::new();

    for playlist_id in &playlist_ids {
        match catalog.playlist_tracks(playlist_id).await {
            Ok(playlist_tracks) => {
                for track in playlist_tracks {
                    if seen_ids.insert(track.id.clone()) {
                        tracks.push(track);
                    }
                }
            }
            Err(err) => {
                errors.push(format!("{playlist_id}: {err}"));
            }
        }
    }

    if tracks.is_empty() {
        let mut message = format!("Для жанра «{genre_id}» не найдено треков");
        if !errors.is_empty() {
            message.push_str(&format!(" (ошибки плейлистов: {})", errors.join("; ")));
        }
        return Err(anyhow!(message));
    }

    shuffle_tracks(&mut tracks, seed);
    tracks.truncate(limit);
    Ok(tracks)
}

/// Extracts up to [`MAX_GENRE_PLAYLISTS`] unique non-empty playlist ids from a
/// genre page, preserving first-seen order.
fn collect_playlist_ids(page: &GenrePage) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for section in &page.sections {
        for card in &section.cards {
            if card.kind != CardKind::Playlist || card.id.is_empty() {
                continue;
            }
            if ids.iter().any(|existing| existing == &card.id) {
                continue;
            }
            ids.push(card.id.clone());
            if ids.len() >= MAX_GENRE_PLAYLISTS {
                return ids;
            }
        }
    }
    ids
}

/// Fisher-Yates shuffle driven by [`MixRng`].
fn shuffle_tracks(tracks: &mut [Track], seed: u64) {
    let mut rng = MixRng::new(seed);
    for i in (1..tracks.len()).rev() {
        let j = rng.below(i + 1);
        tracks.swap(i, j);
    }
}

/// Draws up to `min(limit, candidates.len())` items without replacement.
///
/// `weights[i]` is the selection weight of `candidates[i]`; weights must be
/// non-negative. If the total weight is not a usable positive finite number,
/// selection falls back to uniform picking. The returned items are in draw
/// order.
fn weighted_sample_without_replacement(
    mut candidates: Vec<Track>,
    mut weights: Vec<f64>,
    limit: usize,
    rng: &mut MixRng,
) -> Vec<Track> {
    debug_assert_eq!(candidates.len(), weights.len());
    let target = limit.min(candidates.len());
    let mut out = Vec::with_capacity(target);

    while out.len() < target && !candidates.is_empty() {
        let total: f64 = weights.iter().copied().sum();
        let chosen = if total.is_finite() && total > 0.0 {
            let mut ticket = rng.next_unit() * total;
            let mut index = weights.len() - 1;
            for (i, weight) in weights.iter().enumerate() {
                if ticket < *weight {
                    index = i;
                    break;
                }
                ticket -= *weight;
            }
            index
        } else {
            rng.below(weights.len())
        };

        out.push(candidates.swap_remove(chosen));
        weights.swap_remove(chosen);
    }

    out
}

fn clamp_to_i64(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Card, GenreSection, LikeStatus};
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Temporary sqlite database that removes its files (including WAL/SHM
    /// sidecars) when dropped, after the `Store` opened from it is dropped.
    struct TempDb {
        path: PathBuf,
    }

    impl TempDb {
        fn new(tag: &str) -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "wavora-discovery-{tag}-{}-{nanos}-{id}.sqlite",
                std::process::id()
            ));
            Self { path }
        }

        fn open(&self) -> Store {
            Store::open(&self.path).expect("open temporary store")
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
            for suffix in ["-wal", "-shm"] {
                let mut name = OsString::from(self.path.as_os_str());
                name.push(suffix);
                let _ = std::fs::remove_file(PathBuf::from(name));
            }
        }
    }

    fn make_track(id: &str, artist: &str, album: Option<&str>) -> Track {
        Track {
            id: id.to_string(),
            title: format!("Title {id}"),
            artists: artist.to_string(),
            album: album.map(str::to_string),
            album_id: album.map(|a| format!("MPREb_{a}")),
            duration_secs: Some(180),
            thumbnail: None,
        }
    }

    fn make_card(kind: CardKind, id: &str) -> Card {
        Card {
            key: format!("{:?}:{id}", kind),
            kind,
            id: id.to_string(),
            title: format!("Card {id}"),
            subtitle: String::new(),
            thumbnail: None,
            round: false,
            track: None,
            playlist_id: None,
        }
    }

    #[test]
    fn local_mix_is_deterministic_and_respects_limit() {
        let db = TempDb::new("local-deterministic");
        let store = db.open();

        for i in 0..14 {
            let track = make_track(
                &format!("t{i:02}"),
                &format!("Artist {}", i % 4),
                Some(&format!("Album {}", i % 3)),
            );
            let plays = (i % 5) + 1;
            for _ in 0..plays {
                store.record_play(&track, 60_000).unwrap();
            }
        }

        let first = generate_local_mix(&store, 42, 5);
        let second = generate_local_mix(&store, 42, 5);
        assert_eq!(first, second, "same seed must produce the same mix");
        assert_eq!(first.len(), 5);
        let ids: HashSet<&str> = first.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids.len(), 5, "mix must not repeat tracks");
        assert!(ids.iter().all(|id| id.starts_with('t')));

        let other = generate_local_mix(&store, 43, 5);
        assert_eq!(other.len(), 5);
        assert_ne!(first, other, "different seeds should draw a different mix");

        // Requesting more than available returns every candidate exactly once.
        let all = generate_local_mix(&store, 42, 100);
        assert_eq!(all.len(), 14);
        let all_ids: HashSet<&str> = all.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(all_ids.len(), 14);

        assert!(generate_local_mix(&store, 42, 0).is_empty());
    }

    #[test]
    fn local_mix_falls_back_when_history_is_sparse_or_empty() {
        let db = TempDb::new("local-fallback");
        let store = db.open();

        assert!(generate_local_mix(&store, 7, 25).is_empty());

        // Fewer than 10 entries in the last 60 days -> widened 3650-day window
        // is consulted and still returns the played tracks.
        for i in 0..3 {
            let track = make_track(&format!("p{i}"), "Artist P", None);
            store.record_play(&track, 1_000).unwrap();
        }
        let widened = generate_local_mix(&store, 7, 25);
        assert_eq!(widened.len(), 3);
        let ids: HashSet<&str> = widened.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, HashSet::from(["p0", "p1", "p2"]));

        // No play history at all, only recents -> recent_tracks fallback.
        let recent_db = TempDb::new("local-recent");
        let recent_store = recent_db.open();
        for i in 0..4 {
            let track = make_track(&format!("r{i}"), "Artist R", None);
            recent_store.add_recent(&track).unwrap();
        }

        let recent = generate_local_mix(&recent_store, 99, 3);
        let recent_again = generate_local_mix(&recent_store, 99, 3);
        assert_eq!(recent, recent_again);
        assert_eq!(recent.len(), 3);
        let ids: HashSet<&str> = recent.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids.len(), 3);
        assert!(ids.iter().all(|id| id.starts_with('r')));
    }

    #[test]
    fn local_mix_excludes_disliked_tracks_from_history_and_recent_fallback() {
        let db = TempDb::new("local-disliked");
        let store = db.open();

        let disliked_history = make_track("h-disliked", "Artist H", None);
        let kept_history = make_track("h-kept", "Artist H", None);
        for _ in 0..4 {
            store.record_play(&disliked_history, 60_000).unwrap();
            store.record_play(&kept_history, 60_000).unwrap();
        }
        store
            .set_rating(&disliked_history, LikeStatus::Dislike)
            .unwrap();
        let history_mix = generate_local_mix(&store, 5, 25);
        assert!(history_mix.iter().any(|t| t.id == "h-kept"));
        assert!(
            history_mix.iter().all(|t| t.id != "h-disliked"),
            "disliked history track must not enter the local mix: {history_mix:?}"
        );

        // Recent-only fallback (fresh store with no play history) also drops disliked tracks.
        let recent_db = TempDb::new("local-recent-disliked");
        let recent_store = recent_db.open();
        let disliked_recent = make_track("r-disliked", "Artist R", None);
        let kept_recent = make_track("r-kept", "Artist R", None);
        recent_store.add_recent(&disliked_recent).unwrap();
        recent_store.add_recent(&kept_recent).unwrap();
        recent_store
            .set_rating(&disliked_recent, LikeStatus::Dislike)
            .unwrap();
        let recent_mix = generate_local_mix(&recent_store, 9, 25);
        assert!(recent_mix.iter().any(|t| t.id == "r-kept"));
        assert!(
            recent_mix.iter().all(|t| t.id != "r-disliked"),
            "disliked recent fallback track must not enter the local mix: {recent_mix:?}"
        );
    }

    #[test]
    fn weighted_sampling_prefers_heavier_candidates() {
        let candidates = vec![
            make_track("light", "Artist A", None),
            make_track("heavy", "Artist B", None),
        ];
        let weights = vec![1.0, 9.0];

        let mut heavy_first = 0;
        for seed in 1..=200u64 {
            let mut rng = MixRng::new(seed);
            let picked = weighted_sample_without_replacement(
                candidates.clone(),
                weights.clone(),
                1,
                &mut rng,
            );
            assert_eq!(picked.len(), 1);
            if picked[0].id == "heavy" {
                heavy_first += 1;
            }
        }
        assert!(
            heavy_first > 140,
            "heavy candidate should win most draws, got {heavy_first}/200"
        );

        // Drawing more than available returns both without replacement.
        let mut rng = MixRng::new(11);
        let both =
            weighted_sample_without_replacement(candidates.clone(), weights.clone(), 10, &mut rng);
        assert_eq!(both.len(), 2);
        let ids: HashSet<&str> = both.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, HashSet::from(["light", "heavy"]));
    }

    #[test]
    fn listening_analytics_aggregates_play_history() {
        let db = TempDb::new("analytics");
        let store = db.open();

        let empty = listening_analytics(&store, 30, 10);
        assert!(empty.top_tracks.is_empty());
        assert!(empty.top_artists.is_empty());
        assert!(empty.top_albums.is_empty());
        assert_eq!(empty.recent_count, 0);

        let a = make_track("a", "Artist A", Some("Album A"));
        let b = make_track("b", "Artist B", Some("Album B"));
        let c = make_track("c", "Artist A", Some("Album A"));
        for _ in 0..3 {
            store.record_play(&a, 120_000).unwrap();
        }
        store.record_play(&b, 1_000).unwrap();
        for _ in 0..2 {
            store.record_play(&c, 1_000).unwrap();
        }

        let analytics = listening_analytics(&store, 30, 10);

        assert_eq!(analytics.top_tracks.len(), 3);
        assert_eq!(analytics.top_tracks[0].0.id, "a");
        assert_eq!(analytics.top_tracks[0].1, 3);
        assert_eq!(analytics.top_tracks[1].0.id, "c");
        assert_eq!(analytics.top_tracks[1].1, 2);
        assert_eq!(analytics.top_tracks[2].0.id, "b");
        assert_eq!(analytics.top_tracks[2].1, 1);

        assert_eq!(analytics.top_artists.len(), 2);
        assert_eq!(analytics.top_artists[0].name, "Artist A");
        assert_eq!(analytics.top_artists[0].plays, 5);
        assert_eq!(analytics.top_artists[1].name, "Artist B");
        assert_eq!(analytics.top_artists[1].plays, 1);

        assert_eq!(analytics.top_albums.len(), 2);
        assert_eq!(analytics.top_albums[0].title, "Album A");
        assert_eq!(analytics.top_albums[0].artists, "Artist A");
        assert_eq!(analytics.top_albums[0].plays, 5);
        assert_eq!(analytics.top_albums[1].title, "Album B");
        assert_eq!(analytics.top_albums[1].artists, "Artist B");
        assert_eq!(analytics.top_albums[1].plays, 1);

        assert_eq!(analytics.recent_count, 3);

        let limited = listening_analytics(&store, 30, 2);
        assert_eq!(limited.top_tracks.len(), 2);
        assert_eq!(limited.top_artists.len(), 2);
        assert_eq!(limited.top_albums.len(), 2);
        assert_eq!(limited.recent_count, 2);
    }

    #[test]
    fn shuffle_is_deterministic_and_keeps_all_tracks() {
        let original: Vec<Track> = (0..20)
            .map(|i| make_track(&format!("s{i:02}"), "Artist", None))
            .collect();

        let mut first = original.clone();
        let mut second = original.clone();
        shuffle_tracks(&mut first, 12_345);
        shuffle_tracks(&mut second, 12_345);

        assert_eq!(first, second, "shuffle must be deterministic per seed");
        assert_ne!(first, original, "shuffle should reorder a long list");

        let mut shuffled_ids: Vec<&str> = first.iter().map(|t| t.id.as_str()).collect();
        shuffled_ids.sort_unstable();
        let mut original_ids: Vec<&str> = original.iter().map(|t| t.id.as_str()).collect();
        original_ids.sort_unstable();
        assert_eq!(shuffled_ids, original_ids, "shuffle must keep every track");
    }

    #[test]
    fn collect_playlist_ids_filters_dedupes_and_caps() {
        let page = GenrePage {
            id: "genre-1".into(),
            title: "Genre".into(),
            sections: vec![
                GenreSection {
                    title: "One".into(),
                    subgenre_id: None,
                    cards: vec![
                        make_card(CardKind::Playlist, "p1"),
                        make_card(CardKind::Track, "t1"),
                        make_card(CardKind::Album, "a1"),
                        make_card(CardKind::Artist, "ar1"),
                        make_card(CardKind::Playlist, "p1"),
                        make_card(CardKind::Playlist, ""),
                        make_card(CardKind::Playlist, "p2"),
                    ],
                },
                GenreSection {
                    title: "Two".into(),
                    subgenre_id: None,
                    cards: vec![
                        make_card(CardKind::Playlist, "p3"),
                        make_card(CardKind::Playlist, "p4"),
                        make_card(CardKind::Playlist, "p5"),
                        make_card(CardKind::Playlist, "p6"),
                        make_card(CardKind::Playlist, "p7"),
                    ],
                },
            ],
        };

        assert_eq!(
            collect_playlist_ids(&page),
            vec!["p1", "p2", "p3", "p4", "p5", "p6"]
        );

        let empty = GenrePage {
            id: "genre-2".into(),
            title: "Empty".into(),
            sections: Vec::new(),
        };
        assert!(collect_playlist_ids(&empty).is_empty());
    }
}
