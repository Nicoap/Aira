use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artists: String,
    pub album: Option<String>,
    pub duration_secs: Option<u32>,
    pub thumbnail: Option<String>,
}

impl Track {
    pub fn subtitle(&self) -> String {
        let mut out = if self.artists.trim().is_empty() {
            "Unknown artist".to_string()
        } else {
            self.artists.clone()
        };
        if let Some(d) = self.duration_secs {
            if d > 0 {
                out.push_str(" • ");
                out.push_str(&format_duration(d));
            }
        }
        out
    }
}

pub fn format_duration(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardKind {
    Track,
    Album,
    Playlist,
    Artist,
}

impl CardKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CardKind::Track => "track",
            CardKind::Album => "album",
            CardKind::Playlist => "playlist",
            CardKind::Artist => "artist",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Card {
    pub key: String,
    pub kind: CardKind,
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub thumbnail: Option<String>,
    pub round: bool,
    pub track: Option<Track>,
}

#[derive(Clone, Debug, Default)]
pub struct HomeSection {
    pub title: String,
    pub cards: Vec<Card>,
}

#[derive(Clone, Debug, Default)]
pub struct HomeFeed {
    pub quick_picks: Vec<Card>,
    pub sections: Vec<HomeSection>,
}

#[derive(Clone, Debug, Default)]
pub struct SearchResults {
    pub tracks: Vec<Card>,
    pub albums: Vec<Card>,
    pub artists: Vec<Card>,
    pub playlists: Vec<Card>,
    pub videos: Vec<Card>,
}

impl SearchResults {
    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
            && self.albums.is_empty()
            && self.artists.is_empty()
            && self.playlists.is_empty()
            && self.videos.is_empty()
    }
}

#[derive(Clone, Debug)]
pub struct DetailPage {
    pub kind: CardKind,
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub description: String,
    pub cover: Option<String>,
    pub tracks: Vec<Track>,
    pub sections: Vec<HomeSection>,
}

#[derive(Clone, Debug, Default)]
pub struct LyricsData {
    pub body: String,
    pub footer: String,
}

#[derive(Clone, Debug)]
pub struct LocalPlaylistSummary {
    pub id: i64,
    pub name: String,
    pub track_count: i64,
    pub thumbnail: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TopArtist {
    pub name: String,
    pub plays: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TopAlbum {
    pub title: String,
    pub artists: String,
    pub plays: i64,
    pub thumbnail: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FollowedArtist {
    pub id: String,
    pub name: String,
    pub thumbnail: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DownloadRecord {
    pub track: Track,
    pub file_path: String,
    pub quality: String,
    pub downloaded_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlaybackQueueState {
    pub queue: Vec<Track>,
    pub index: Option<usize>,
    pub position_secs: f64,
    pub shuffle: bool,
    pub repeat_mode: String,
}

impl Default for PlaybackQueueState {
    fn default() -> Self {
        Self {
            queue: Vec::new(),
            index: None,
            position_secs: 0.0,
            shuffle: false,
            repeat_mode: "off".into(),
        }
    }
}

pub const EQUALIZER_BAND_FREQS: [f32; 10] = [
    31.25, 62.5, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EqualizerSettings {
    pub enabled: bool,
    pub preamp: f32,
    pub bands: [f32; 10],
}

impl Default for EqualizerSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            preamp: 0.0,
            bands: [0.0; 10],
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GenreItem {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub is_mood: bool,
    pub color: u32,
}

#[derive(Clone, Debug, Default)]
pub struct GenreSection {
    pub title: String,
    pub subgenre_id: Option<String>,
    pub cards: Vec<Card>,
}

#[derive(Clone, Debug, Default)]
pub struct GenrePage {
    pub id: String,
    pub title: String,
    pub sections: Vec<GenreSection>,
}

#[derive(Clone, Debug, Default)]
pub struct SearchSuggestion {
    pub terms: Vec<String>,
    pub cards: Vec<Card>,
}
