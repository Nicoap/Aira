//! Typed application settings for the Rust/Slint Aira desktop client.
//!
//! Storage format
//! --------------
//! All settings are stored as a single JSON object under the `settings_json` key of the existing
//! SQLite `settings` table (see [`crate::Store::get_setting`] / [`crate::Store::set_setting`]).
//! The schema is additive/forward compatible:
//! - every section and every field uses `#[serde(default)]`, so missing keys fall back to the
//!   corresponding old Kotlin DataStore default (documented on each field);
//! - unknown JSON fields are ignored by serde;
//! - string-backed enums deserialize unknown values to their old default (see `str_enum!`), so a
//!   downgrade or a value written by a newer build never breaks loading;
//! - [`AppSettings::load`] never fails (invalid JSON falls back to defaults); use
//!   [`AppSettings::load_with_recovery`] to salvage valid fields and preserve a corrupt
//!   `settings_json` row under `settings_json.corrupt.<timestamp>` before any rewrite, or
//!   [`AppSettings::load_checked`] to distinguish "not saved yet" from "corrupt JSON".
//!
//! The mapping to the old Kotlin `DataStoreManagerImpl` preference keys is documented per field.
//! Secret fields (cookies, session keys, tokens, proxy/TIDAL credentials) are intentionally kept
//! as plain fields for now; they should move to the OS credential store later.
//!
//! Unlike the old stringly-typed DataStore, booleans/numbers/arrays are stored natively in JSON.
//! Ranges that the old backend clamped on write (volume, EQ gains, preload count) are clamped by
//! [`AppSettings::clamp_in_place`] on load and save; getters are provided for the remaining legacy
//! conversions (quality labels/itags, AutoMix sentinel, effective VLC preload count).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// SQLite `settings` table key under which the whole [`AppSettings`] JSON is stored.
pub const SETTINGS_JSON_KEY: &str = "settings_json";

/// Old backend constant: `crossfade_duration == 0` means AutoMix.
pub const CROSSFADE_DURATION_AUTO_MS: u32 = 0;

/// Old backend onboarding sentinel (`doneOpenAppTime()` wrote 31 into `open_app_time`).
pub const ONBOARDING_DONE_OPEN_COUNT: u32 = 31;

/// Old VLC equalizer center frequencies (Hz), 10 bands.
pub const EQUALIZER_BAND_FREQUENCIES_HZ: [f32; 10] = [
    31.25, 62.5, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

pub const EQUALIZER_CUSTOM_1_NAME: &str = "Custom 1";
pub const EQUALIZER_CUSTOM_2_NAME: &str = "Custom 2";
pub const EQUALIZER_GAIN_MIN_DB: f32 = -20.0;
pub const EQUALIZER_GAIN_MAX_DB: f32 = 20.0;

/// Old backend Discord application id (local IPC on desktop; token transport on mobile).
pub const DISCORD_APPLICATION_ID: &str = "1584959540867239958";

/// SponsorBlock categories understood by the old backend (`SponsorBlockType.toList()` order).
pub const SPONSORBLOCK_CATEGORIES: [&str; 9] = [
    "sponsor",
    "selfpromo",
    "interaction",
    "intro",
    "outro",
    "preview",
    "music_offtopic",
    "poi_highlight",
    "filler",
];

/// Hardcoded Piped instances from the old `YouTube.listPipedInstances` (dead fallback; no legacy
/// DataStore key existed for this list).
pub const LEGACY_PIPED_INSTANCES: [&str; 8] = [
    "https://pipedapi.nosebs.ru",
    "https://pipedapi.kavin.rocks",
    "https://pipedapi.tokhmi.xyz",
    "https://pipedapi.syncpundit.io",
    "https://pipedapi.leptons.xyz",
    "https://pipedapi.r4fo.com",
    "https://yapi.vyper.me",
    "https://pipedapi-libre.kavin.rocks",
];

/// Old `SUPPORTED_LOCATION.items` (content region / `gl`).
pub const SUPPORTED_LOCATIONS: &[&str] = &[
    "AE", "AR", "AT", "AU", "AZ", "BA", "BD", "BE", "BG", "BH", "BO", "BR", "BY", "CA", "CH", "CL",
    "CO", "CR", "CY", "CZ", "DE", "DK", "DO", "DZ", "EC", "EE", "EG", "ES", "FI", "FR", "GB", "GE",
    "GH", "GR", "GT", "HK", "HN", "HR", "HU", "ID", "IE", "IL", "IN", "IQ", "IS", "IT", "JM", "JO",
    "JP", "KE", "KH", "KR", "KW", "KZ", "LA", "LB", "LI", "LK", "LT", "LU", "LV", "LY", "MA", "ME",
    "MK", "MT", "MX", "MY", "NG", "NI", "NL", "NO", "NP", "NZ", "OM", "PA", "PE", "PG", "PH", "PK",
    "PL", "PR", "PT", "PY", "QA", "RO", "RS", "RU", "SA", "SE", "SG", "SI", "SK", "SN", "SV", "TH",
    "TN", "TR", "TW", "TZ", "UA", "UG", "US", "UY", "VE", "VN", "YE", "ZA", "ZW",
];

/// Old `SUPPORTED_LANGUAGE.codes` (26 UI/YouTube Music languages).
pub const SUPPORTED_LANGUAGE_CODES: &[&str] = &[
    "en-US",
    "vi-VN",
    "it-IT",
    "de-DE",
    "ru-RU",
    "tr-TR",
    "fi-FI",
    "pl-PL",
    "pt-PT",
    "fr-FR",
    "es-ES",
    "zh-CN",
    "id-ID",
    "ar-SA",
    "ja-JP",
    "zh-Hant-TW",
    "uk-UA",
    "iw-IL",
    "az-AZ",
    "hi-IN",
    "th-TH",
    "nl-NL",
    "ko-KR",
    "ca-ES",
    "fa-AF",
    "bg-BG",
];

/// Old `QUALITY.items` / `QUALITY.itags` (audio streaming quality).
pub const AUDIO_QUALITY_ITAGS: [u16; 3] = [250, 251, 774];
/// Old `VIDEO_QUALITY.items` / `VIDEO_QUALITY.itags`.
pub const VIDEO_QUALITY_ITAGS: [u16; 3] = [137, 136, 134];

/// String-backed enum with lenient deserialization: aliases are accepted on input and unknown
/// values fall back to the variant marked `default = ...`, mirroring the old backend's tolerant
/// string comparisons. Serialization always writes the canonical string.
macro_rules! str_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            default = $default:ident;
            $(
                $(#[$vmeta:meta])*
                $variant:ident = $canonical:literal $(| $alias:literal)*,
            )+
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name {
            $(
                $(#[$vmeta])*
                $variant,
            )+
        }

        impl Default for $name {
            fn default() -> Self {
                Self::$default
            }
        }

        impl $name {
            pub const fn as_str(self) -> &'static str {
                match self {
                    $( Self::$variant => $canonical, )+
                }
            }

            /// Lenient parser used by deserialization: accepts aliases and maps unknown values to
            /// the legacy default instead of failing the whole settings load.
            pub fn from_str_lossy(value: &str) -> Self {
                match value {
                    $( $canonical $(| $alias)* => Self::$variant, )+
                    _ => Self::$default,
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl std::str::FromStr for $name {
            type Err = std::convert::Infallible;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Ok(Self::from_str_lossy(s))
            }
        }

        impl Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let value = <String as Deserialize>::deserialize(deserializer)?;
                Ok(Self::from_str_lossy(&value))
            }
        }
    };
}

str_enum! {
    /// Old keys `theme_mode` = `system` / `light` / `dark`, default `dark`.
    pub enum ThemeMode {
        default = Dark;
        System = "system",
        Light = "light",
        Dark = "dark",
    }
}

str_enum! {
    /// Custom background fit mode: `cover` (default), `contain` or `tile`.
    pub enum BackgroundFit {
        default = Cover;
        Cover = "cover",
        Contain = "contain",
        Tile = "tile",
    }
}

str_enum! {
    /// Media kind of a saved wallpaper: a static `photo` or an animated `gif`.
    pub enum WallpaperMediaKind {
        default = Photo;
        Photo = "photo",
        Gif = "gif",
    }
}

/// Bounds shared by the legacy single-background fields and every [`Wallpaper`] entry.
pub const WALLPAPER_BRIGHTNESS_MIN: f32 = 0.25;
pub const WALLPAPER_BRIGHTNESS_MAX: f32 = 1.75;
pub const WALLPAPER_BLUR_MIN: f32 = 0.0;
pub const WALLPAPER_BLUR_MAX: f32 = 40.0;
pub const WALLPAPER_OPACITY_MIN: f32 = 0.0;
pub const WALLPAPER_OPACITY_MAX: f32 = 1.0;
pub const WALLPAPER_SCALE_MIN: f32 = 0.5;
pub const WALLPAPER_SCALE_MAX: f32 = 3.0;
pub const WALLPAPER_OFFSET_MIN: f32 = -1.0;
pub const WALLPAPER_OFFSET_MAX: f32 = 1.0;

/// One saved wallpaper in the app-wide wallpaper library (`AppearanceSettings.wallpapers`).
///
/// `file` points at the asset copied into `app_data/backgrounds/` (content-hash filename), or
/// at the original path for entries migrated from the legacy single-background fields. Each
/// entry carries its own composition/tone settings so switching wallpapers restores how that
/// image was framed. The legacy `background_*` fields on [`AppearanceSettings`] always mirror
/// the active entry for the renderer and older settings readers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Wallpaper {
    pub id: String,
    pub name: String,
    pub file: String,
    pub media: WallpaperMediaKind,
    pub fit: BackgroundFit,
    pub scale: f32,
    pub offset_x: f32,
    pub offset_y: f32,
    pub mirror_x: bool,
    pub mirror_y: bool,
    /// Opacity `0.0..=1.0` (0-100%).
    pub opacity: f32,
    /// Brightness multiplier `0.25..=1.75`.
    pub brightness: f32,
    /// Blur radius `0..=40` logical px.
    pub blur: f32,
}

impl Default for Wallpaper {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            file: String::new(),
            media: WallpaperMediaKind::Photo,
            fit: BackgroundFit::Cover,
            scale: 1.0,
            offset_x: 0.0,
            offset_y: 0.0,
            mirror_x: false,
            mirror_y: false,
            opacity: 0.85,
            brightness: 1.0,
            blur: 0.0,
        }
    }
}

impl Wallpaper {
    /// Trim/heal fields and clamp every numeric control into its supported range.
    pub fn sanitize(&mut self) {
        self.id = self.id.trim().chars().take(64).collect();
        self.name = self.name.trim().chars().take(64).collect();
        if self.name.is_empty() {
            self.name = "Wallpaper".to_string();
        }
        self.file = self.file.trim().to_string();
        if crate::settings::looks_like_gif_path(&self.file) {
            self.media = WallpaperMediaKind::Gif;
        }
        if !self.brightness.is_finite() {
            self.brightness = 1.0;
        }
        self.brightness = self
            .brightness
            .clamp(WALLPAPER_BRIGHTNESS_MIN, WALLPAPER_BRIGHTNESS_MAX);
        if !self.blur.is_finite() {
            self.blur = 0.0;
        }
        self.blur = self.blur.clamp(WALLPAPER_BLUR_MIN, WALLPAPER_BLUR_MAX);
        if !self.opacity.is_finite() {
            self.opacity = 0.85;
        }
        self.opacity = self
            .opacity
            .clamp(WALLPAPER_OPACITY_MIN, WALLPAPER_OPACITY_MAX);
        if !self.scale.is_finite() {
            self.scale = 1.0;
        }
        self.scale = self.scale.clamp(WALLPAPER_SCALE_MIN, WALLPAPER_SCALE_MAX);
        if !self.offset_x.is_finite() {
            self.offset_x = 0.0;
        }
        self.offset_x = self
            .offset_x
            .clamp(WALLPAPER_OFFSET_MIN, WALLPAPER_OFFSET_MAX);
        if !self.offset_y.is_finite() {
            self.offset_y = 0.0;
        }
        self.offset_y = self
            .offset_y
            .clamp(WALLPAPER_OFFSET_MIN, WALLPAPER_OFFSET_MAX);
    }

    /// Capture the legacy single-background controls as a wallpaper entry.
    fn from_appearance(
        a: &AppearanceSettings,
        id: String,
        name: String,
        media: WallpaperMediaKind,
    ) -> Self {
        let mut w = Self {
            id,
            name,
            file: a.background_image.trim().to_string(),
            media,
            fit: a.background_fit,
            scale: a.background_scale,
            offset_x: a.background_offset_x,
            offset_y: a.background_offset_y,
            mirror_x: a.background_mirror_x,
            mirror_y: a.background_mirror_y,
            opacity: a.background_opacity,
            brightness: a.background_brightness,
            blur: a.background_blur,
        };
        w.sanitize();
        w
    }

    /// Mirror this entry into the legacy `background_*` fields used by the renderer.
    pub fn write_to_legacy(&self, a: &mut AppearanceSettings) {
        a.background_image = self.file.clone();
        a.background_fit = self.fit;
        a.background_scale = self.scale;
        a.background_offset_x = self.offset_x;
        a.background_offset_y = self.offset_y;
        a.background_mirror_x = self.mirror_x;
        a.background_mirror_y = self.mirror_y;
        a.background_opacity = self.opacity;
        a.background_brightness = self.brightness;
        a.background_blur = self.blur;
    }
}

/// True when a path/name carries a `.gif` extension (case-insensitive).
pub fn looks_like_gif_path(path: &str) -> bool {
    std::path::Path::new(path.trim())
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("gif"))
        .unwrap_or(false)
}

/// Human-friendly wallpaper name derived from a file path (file stem without extension).
pub fn wallpaper_name_from_path(path: &str) -> String {
    let stem = std::path::Path::new(path.trim())
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim();
    if stem.is_empty() {
        "Wallpaper".to_string()
    } else {
        stem.chars().take(64).collect()
    }
}

str_enum! {
    /// Old key `lyrics_provider` = `lrclib` (default) / `better_lyrics` / `youtube`.
    /// Legacy `"wavora"` (removed provider) is mapped to `lrclib`, matching
    /// `DataStoreManagerImpl.lyricsProvider`.
    pub enum LyricsProvider {
        default = Lrclib;
        Lrclib = "lrclib" | "wavora",
        BetterLyrics = "better_lyrics",
        YouTube = "youtube",
    }
}

str_enum! {
    /// Old keys `proxy_type` = `http` (default) / `socks`.
    pub enum ProxyType {
        default = Http;
        Http = "http",
        Socks = "socks",
    }
}

str_enum! {
    /// Old key `update_channel`, default `github_release` (old constant `GITHUB`).
    pub enum UpdateChannel {
        default = GitHubRelease;
        GitHubRelease = "github_release",
        Fdroid = "fdroid",
        GitHubFossNightly = "github_foss_nightly",
    }
}

str_enum! {
    /// Old key `repeat_key` = `REPEAT_MODE_OFF` / `REPEAT_ONE` / `REPEAT_ALL`.
    pub enum RepeatMode {
        default = Off;
        Off = "off" | "REPEAT_MODE_OFF",
        One = "one" | "REPEAT_ONE" | "REPEAT_MODE_ONE",
        All = "all" | "REPEAT_ALL" | "REPEAT_MODE_ALL",
    }
}

str_enum! {
    /// Old key `local_playlist_filter`, default `older_first`.
    pub enum LocalPlaylistFilter {
        default = OlderFirst;
        OlderFirst = "older_first",
        NewerFirst = "newer_first",
        Title = "title",
        CustomOrder = "custom_order",
    }
}

str_enum! {
    /// Old key `auto_backup_frequency`, default `daily`.
    pub enum AutoBackupFrequency {
        default = Daily;
        Daily = "daily",
        Weekly = "weekly",
        Monthly = "monthly",
    }
}

str_enum! {
    /// Old key `quality` / `download_quality`; default `High - 256kps (YT Premium)` (itag 774,
    /// falling back to AAC 141 when 774 is unavailable). Old labels are accepted as aliases.
    pub enum AudioQuality {
        default = High;
        Low = "low" | "Low - 66kps",
        Medium = "medium" | "Medium - 129kps",
        High = "high" | "High - 256kps (YT Premium)",
    }
}

str_enum! {
    /// Old key `video_quality` / `video_download_quality`, default `720p`.
    pub enum VideoQuality {
        default = P720;
        P1080 = "1080p",
        P720 = "720p",
        P360 = "360p",
    }
}

impl AudioQuality {
    /// Old `QUALITY.itags`: `[250, 251, 774]`.
    pub const fn itag(self) -> u16 {
        match self {
            AudioQuality::Low => 250,
            AudioQuality::Medium => 251,
            AudioQuality::High => 774,
        }
    }

    /// Exact old persisted display label (including the historical `kps` typo).
    pub const fn legacy_label(self) -> &'static str {
        match self {
            AudioQuality::Low => "Low - 66kps",
            AudioQuality::Medium => "Medium - 129kps",
            AudioQuality::High => "High - 256kps (YT Premium)",
        }
    }
}

impl VideoQuality {
    /// Old `VIDEO_QUALITY.itags`: `[137, 136, 134]`.
    pub const fn itag(self) -> u16 {
        match self {
            VideoQuality::P1080 => 137,
            VideoQuality::P720 => 136,
            VideoQuality::P360 => 134,
        }
    }

    pub const fn height(self) -> u32 {
        match self {
            VideoQuality::P1080 => 1080,
            VideoQuality::P720 => 720,
            VideoQuality::P360 => 360,
        }
    }
}

// ---------------------------------------------------------------------------
// Sections
// ---------------------------------------------------------------------------

/// App-level bookkeeping / onboarding state.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralSettings {
    /// old `app_version` (default `""`).
    pub app_version: String,
    /// old `open_app_time` (default `0`; `31` = onboarding completed, see [`AppSettings::complete_onboarding`]).
    pub open_app_time: u32,
}

/// Per-element translucent background opacities (0%..=100%). Only the element background
/// fades; text, icons and controls stay opaque. Stored per preset/override and applied live
/// as semantic theme surface colours with alpha.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeOpacities {
    pub navigation_rail_opacity: f32,
    pub mini_player_bar_opacity: f32,
    pub now_playing_pane_opacity: f32,
    pub chips_opacity: f32,
    pub cards_opacity: f32,
    pub dialogs_opacity: f32,
    pub panels_opacity: f32,
}

/// Element ids accepted by [`ThemeOpacities::set_normalized`] (also the Slint callback ids).
pub const THEME_OPACITY_ELEMENTS: [&str; 7] = [
    "navigation-rail",
    "mini-player-bar",
    "now-playing-pane",
    "chips",
    "cards",
    "dialogs",
    "panels",
];

impl Default for ThemeOpacities {
    fn default() -> Self {
        Self {
            navigation_rail_opacity: PANEL_OPACITY_DEFAULT,
            mini_player_bar_opacity: PANEL_OPACITY_DEFAULT,
            now_playing_pane_opacity: PANEL_OPACITY_DEFAULT,
            chips_opacity: PANEL_OPACITY_DEFAULT,
            cards_opacity: PANEL_OPACITY_DEFAULT,
            dialogs_opacity: PANEL_OPACITY_DEFAULT,
            panels_opacity: PANEL_OPACITY_DEFAULT,
        }
    }
}

impl ThemeOpacities {
    pub fn clamp_in_place(&mut self) {
        for value in [
            &mut self.navigation_rail_opacity,
            &mut self.mini_player_bar_opacity,
            &mut self.now_playing_pane_opacity,
            &mut self.chips_opacity,
            &mut self.cards_opacity,
            &mut self.dialogs_opacity,
            &mut self.panels_opacity,
        ] {
            if !value.is_finite() {
                *value = PANEL_OPACITY_DEFAULT;
            }
            *value = value.clamp(PANEL_OPACITY_MIN, PANEL_OPACITY_DEFAULT);
        }
    }

    pub fn get(&self, element: &str) -> Option<f32> {
        match element {
            "navigation-rail" => Some(self.navigation_rail_opacity),
            "mini-player-bar" => Some(self.mini_player_bar_opacity),
            "now-playing-pane" => Some(self.now_playing_pane_opacity),
            "chips" => Some(self.chips_opacity),
            "cards" => Some(self.cards_opacity),
            "dialogs" => Some(self.dialogs_opacity),
            "panels" => Some(self.panels_opacity),
            _ => None,
        }
    }

    /// Sets one element from its 0..=1 slider value (0 = 0%, 1 = 100%).
    pub fn set_normalized(&mut self, element: &str, normalized: f32) -> bool {
        if !normalized.is_finite() {
            return false;
        }
        let v = normalized.clamp(0.0, 1.0);
        let opacity = PANEL_OPACITY_MIN + v * (PANEL_OPACITY_DEFAULT - PANEL_OPACITY_MIN);
        match element {
            "navigation-rail" => self.navigation_rail_opacity = opacity,
            "mini-player-bar" => self.mini_player_bar_opacity = opacity,
            "now-playing-pane" => self.now_playing_pane_opacity = opacity,
            "chips" => self.chips_opacity = opacity,
            "cards" => self.cards_opacity = opacity,
            "dialogs" => self.dialogs_opacity = opacity,
            "panels" => self.panels_opacity = opacity,
            _ => return false,
        }
        self.clamp_in_place();
        true
    }
}

/// A user-saved Theme Studio preset: the four key colours plus advanced token overrides,
/// per-element opacities and the optional wallpaper path that was active when it was saved.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomThemePreset {
    pub id: String,
    pub name: String,
    /// Built-in preset id this theme was derived from (`graphite`, `paper`, ...) or `"custom"`.
    pub base_preset: String,
    pub theme_mode: ThemeMode,
    pub background_color: String,
    pub surface_color: String,
    pub text_color: String,
    pub primary_color: String,
    pub secondary_text_color: String,
    /// Non-core semantic token overrides (`token id -> #RRGGBB`).
    pub overrides: std::collections::BTreeMap<String, String>,
    pub opacities: ThemeOpacities,
    /// Wallpaper file path active when the preset was saved (empty = theme colour only).
    /// Kept for settings/backup compatibility with builds that predate the wallpaper library.
    pub wallpaper: String,
    /// Library id of the wallpaper referenced by this preset (empty = theme colour only).
    pub wallpaper_id: String,
    /// Snapshot of the referenced wallpaper's composition/tone settings at save time, so a card
    /// preview and restoring the preset still work if the library entry is later removed.
    pub wallpaper_settings: Option<Wallpaper>,
    /// Optional custom mini-player/island theme snapshot carried by this preset.
    pub mini_player_theme_enabled: bool,
    pub mini_player_background_color: String,
    pub mini_player_accent_color: String,
}

impl Default for CustomThemePreset {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            base_preset: "graphite".to_string(),
            theme_mode: ThemeMode::Dark,
            background_color: "#0F0E27".to_string(),
            surface_color: "#06050F".to_string(),
            text_color: "#F2F2F2".to_string(),
            primary_color: "#FDC5E2".to_string(),
            secondary_text_color: "auto".to_string(),
            overrides: std::collections::BTreeMap::new(),
            opacities: ThemeOpacities::default(),
            wallpaper: String::new(),
            wallpaper_id: String::new(),
            wallpaper_settings: None,
            mini_player_theme_enabled: false,
            mini_player_background_color: "auto".to_string(),
            mini_player_accent_color: "auto".to_string(),
        }
    }
}

impl CustomThemePreset {
    pub fn sanitize(&mut self) {
        self.name = self.name.trim().chars().take(64).collect();
        if self.name.is_empty() {
            self.name = "Custom".to_string();
        }
        self.id = self.id.trim().to_string();
        self.base_preset = self.base_preset.trim().to_string();
        if self.base_preset.is_empty() {
            self.base_preset = "custom".to_string();
        }
        self.background_color = crate::theme::parse_hex(&self.background_color)
            .map(|c| c.hex())
            .unwrap_or_else(|| "#0F0E27".to_string());
        self.surface_color = crate::theme::parse_hex(&self.surface_color)
            .map(|c| c.hex())
            .unwrap_or_else(|| "#06050F".to_string());
        self.text_color = crate::theme::parse_hex(&self.text_color)
            .map(|c| c.hex())
            .unwrap_or_else(|| "#F2F2F2".to_string());
        self.primary_color = crate::theme::parse_hex(&self.primary_color)
            .map(|c| c.hex())
            .unwrap_or_else(|| "#FDC5E2".to_string());
        let secondary = self.secondary_text_color.trim();
        self.secondary_text_color =
            if secondary.eq_ignore_ascii_case("auto") || secondary.is_empty() {
                "auto".to_string()
            } else {
                crate::theme::parse_hex(secondary)
                    .map(|c| c.hex())
                    .unwrap_or_else(|| "auto".to_string())
            };
        self.overrides = std::mem::take(&mut self.overrides)
            .into_iter()
            .filter_map(|(key, raw)| {
                if crate::theme::is_overridable_theme_token(&key) {
                    crate::theme::parse_hex(&raw).map(|c| (key, c.hex()))
                } else {
                    None
                }
            })
            .collect();
        self.opacities.clamp_in_place();
        self.mini_player_background_color =
            sanitize_optional_theme_color(&self.mini_player_background_color);
        self.mini_player_accent_color =
            sanitize_optional_theme_color(&self.mini_player_accent_color);
        self.wallpaper = self.wallpaper.trim().to_string();
        self.wallpaper_id = self.wallpaper_id.trim().chars().take(64).collect();
        if let Some(snapshot) = self.wallpaper_settings.as_mut() {
            snapshot.sanitize();
            if snapshot.id.is_empty() {
                snapshot.id = self.wallpaper_id.clone();
            }
            if self.wallpaper_id.is_empty() {
                self.wallpaper_id = snapshot.id.clone();
            }
            if self.wallpaper.is_empty() {
                self.wallpaper = snapshot.file.clone();
            }
            if snapshot.file.is_empty() && !self.wallpaper.is_empty() {
                snapshot.file = self.wallpaper.clone();
            }
            if snapshot.file.is_empty() {
                self.wallpaper_settings = None;
            }
        }
    }
}

/// Saved override of a built-in preset ("Save Override"): starting from the built-in preset,
/// the user's tuned colours, advanced tokens and opacities are remembered and re-applied
/// whenever that built-in preset is selected again.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeOverride {
    pub base: String,
    pub theme_mode: ThemeMode,
    pub background_color: String,
    pub surface_color: String,
    pub text_color: String,
    pub primary_color: String,
    pub secondary_text_color: String,
    pub overrides: std::collections::BTreeMap<String, String>,
    pub opacities: ThemeOpacities,
    /// Library id of the wallpaper referenced by this built-in override (empty = colours only).
    pub wallpaper_id: String,
    /// Snapshot of the referenced wallpaper's settings when the override was saved.
    pub wallpaper_settings: Option<Wallpaper>,
    /// Optional custom mini-player/island theme snapshot carried by this override.
    pub mini_player_theme_enabled: bool,
    pub mini_player_background_color: String,
    pub mini_player_accent_color: String,
}

impl Default for ThemeOverride {
    fn default() -> Self {
        Self {
            base: "graphite".to_string(),
            theme_mode: ThemeMode::Dark,
            background_color: "#0F0E27".to_string(),
            surface_color: "#06050F".to_string(),
            text_color: "#F2F2F2".to_string(),
            primary_color: "#FDC5E2".to_string(),
            secondary_text_color: "auto".to_string(),
            overrides: std::collections::BTreeMap::new(),
            opacities: ThemeOpacities::default(),
            wallpaper_id: String::new(),
            wallpaper_settings: None,
            mini_player_theme_enabled: false,
            mini_player_background_color: "auto".to_string(),
            mini_player_accent_color: "auto".to_string(),
        }
    }
}

impl ThemeOverride {
    pub fn sanitize(&mut self) {
        self.base = self.base.trim().to_ascii_lowercase();
        self.background_color = crate::theme::parse_hex(&self.background_color)
            .map(|c| c.hex())
            .unwrap_or_else(|| "#0F0E27".to_string());
        self.surface_color = crate::theme::parse_hex(&self.surface_color)
            .map(|c| c.hex())
            .unwrap_or_else(|| "#06050F".to_string());
        self.text_color = crate::theme::parse_hex(&self.text_color)
            .map(|c| c.hex())
            .unwrap_or_else(|| "#F2F2F2".to_string());
        self.primary_color = crate::theme::parse_hex(&self.primary_color)
            .map(|c| c.hex())
            .unwrap_or_else(|| "#FDC5E2".to_string());
        let secondary = self.secondary_text_color.trim();
        self.secondary_text_color =
            if secondary.eq_ignore_ascii_case("auto") || secondary.is_empty() {
                "auto".to_string()
            } else {
                crate::theme::parse_hex(secondary)
                    .map(|c| c.hex())
                    .unwrap_or_else(|| "auto".to_string())
            };
        self.overrides = std::mem::take(&mut self.overrides)
            .into_iter()
            .filter_map(|(key, raw)| {
                if crate::theme::is_overridable_theme_token(&key) {
                    crate::theme::parse_hex(&raw).map(|c| (key, c.hex()))
                } else {
                    None
                }
            })
            .collect();
        self.opacities.clamp_in_place();
        self.mini_player_background_color =
            sanitize_optional_theme_color(&self.mini_player_background_color);
        self.mini_player_accent_color =
            sanitize_optional_theme_color(&self.mini_player_accent_color);
        self.wallpaper_id = self.wallpaper_id.trim().chars().take(64).collect();
        if let Some(snapshot) = self.wallpaper_settings.as_mut() {
            snapshot.sanitize();
            if snapshot.id.is_empty() {
                snapshot.id = self.wallpaper_id.clone();
            }
            if self.wallpaper_id.is_empty() {
                self.wallpaper_id = snapshot.id.clone();
            }
            if snapshot.file.is_empty() {
                self.wallpaper_settings = None;
            }
        }
    }
}

/// Snapshot of the user's own theme while an album/playlist-bound preset is temporarily shown.
/// Captures every field that preset selection (`load_builtin_preset_into_draft` /
/// `load_custom_preset_into_draft`) replaces so leaving the bound source restores it exactly.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeDefaultSnapshot {
    pub theme_mode: ThemeMode,
    pub primary_color: String,
    pub background_color: String,
    pub surface_color: String,
    pub text_color: String,
    pub secondary_text_color: String,
    pub custom_palette: String,
    pub theme_overrides: std::collections::BTreeMap<String, String>,
    pub opacities: ThemeOpacities,
    pub theme_active_preset: String,
    /// Keep the file identity as library IDs can be reused after deletion.
    pub wallpaper: Option<Wallpaper>,
    /// Custom mini-player/island theme at snapshot time.
    pub mini_player_theme_enabled: bool,
    pub mini_player_background_color: String,
    pub mini_player_accent_color: String,
}

impl Default for ThemeDefaultSnapshot {
    fn default() -> Self {
        let a = AppearanceSettings::default();
        let opacities = a.opacities();
        Self {
            theme_mode: a.theme_mode,
            primary_color: a.primary_color,
            background_color: a.background_color,
            surface_color: a.surface_color,
            text_color: a.text_color,
            secondary_text_color: a.secondary_text_color,
            custom_palette: a.custom_palette,
            theme_overrides: a.theme_overrides,
            opacities,
            theme_active_preset: a.theme_active_preset,
            wallpaper: None,
            mini_player_theme_enabled: false,
            mini_player_background_color: "auto".to_string(),
            mini_player_accent_color: "auto".to_string(),
        }
    }
}

/// Normalize an optional `auto` / `#RRGGBB` mini-player theme colour.
fn sanitize_optional_theme_color(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        "auto".to_string()
    } else {
        crate::theme::parse_hex(trimmed)
            .map(|c| c.hex())
            .unwrap_or_else(|| "auto".to_string())
    }
}

/// Valid album/playlist binding key format: `<kind>:<non-empty id>` where kind is one of
/// `album`, `playlist` (remote YouTube Music source) or `local` (local playlist row id).
pub fn is_theme_binding_key(key: &str) -> bool {
    let Some((kind, id)) = key.split_once(':') else {
        return false;
    };
    matches!(kind, "album" | "playlist" | "local") && !id.trim().is_empty()
}

/// Theme / visual appearance settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearanceSettings {
    /// old `theme_mode` (default `dark`).
    pub theme_mode: ThemeMode,
    /// old `theme_primary_color` (accent color, default `#FDC5E2`).
    pub primary_color: String,
    /// old `theme_background_color` (default `#0F0E27`).
    pub background_color: String,
    /// old `theme_surface_color` (default `#06050F`).
    pub surface_color: String,
    /// old `theme_text_color` (default `#F2F2F2`).
    pub text_color: String,
    /// old `theme_secondary_text_color` (default `auto`).
    pub secondary_text_color: String,
    /// old `theme_custom_palette` — last custom palette (`bg|surface|text|accent|secondary`,
    /// default `""`). Switching to a preset does not erase it in the old backend.
    pub custom_palette: String,
    /// old `liquid_glass` (default `false`).
    pub liquid_glass: bool,
    /// old `translucent_bottom_bar` (default `true`).
    pub translucent_bottom_bar: bool,
    /// Custom app background image path (photo or animated GIF). Empty = theme color only.
    /// Rust desktop extension (not present in the old DataStore schema).
    pub background_image: String,
    /// Background image brightness multiplier (0.25..=1.75, default 1.0).
    pub background_brightness: f32,
    /// Background image blur radius in logical pixels (0..=40, default 0).
    pub background_blur: f32,
    /// Background image opacity (0.10..=1.0, default 0.85).
    pub background_opacity: f32,
    /// Background image fit mode (`cover`, `contain` or `tile`, default `cover`).
    pub background_fit: BackgroundFit,
    /// Background image size multiplier relative to the selected fit (0.5..=3.0, default 1.0).
    pub background_scale: f32,
    /// Background image horizontal offset (-1.0..=1.0, default 0.0). `+1` aligns the image's
    /// left edge with the viewport's left edge; `-1` aligns the right edges.
    pub background_offset_x: f32,
    /// Background image vertical offset (-1.0..=1.0, default 0.0). `+1` aligns the image's
    /// top edge with the viewport's top edge; `-1` aligns the bottom edges.
    pub background_offset_y: f32,
    /// Mirror the background image left-to-right (default `false`).
    pub background_mirror_x: bool,
    /// Mirror the background image top-to-bottom (default `false`).
    pub background_mirror_y: bool,
    /// Left navigation rail background opacity (`0.0..=1.0`, default `1.0`).
    /// Rust desktop extension: `0` hides only the panel background while the theme background
    /// or custom photo/GIF shows through and content/controls remain opaque.
    pub navigation_rail_opacity: f32,
    /// Bottom MiniPlayerBar background opacity (`0.0..=1.0`, default `1.0`).
    pub mini_player_bar_opacity: f32,
    /// Shared Lyrics/Queue/Description background opacity in compact and maximized Now Playing
    /// (`0.0..=1.0`, default `1.0`).
    pub now_playing_pane_opacity: f32,
    /// Chips (genre/mood/remix filter chips) background opacity (`0.0..=1.0`, default `1.0`).
    pub chips_opacity: f32,
    /// Cards and list rows background opacity (`0.0..=1.0`, default `1.0`).
    pub cards_opacity: f32,
    /// Dialog / sheet panel background opacity (`0.0..=1.0`, default `1.0`).
    pub dialogs_opacity: f32,
    /// Generic panels (search field, popovers, overlays) background opacity (`0.30..=1.0`).
    pub panels_opacity: f32,
    /// Active non-core semantic token overrides (`token id -> #RRGGBB`) applied on top of the
    /// four key colours. Core tokens (`background`, `surface`, `primary`, `text`) live in the
    /// `*_color` fields above.
    pub theme_overrides: std::collections::BTreeMap<String, String>,
    /// `"builtin:<id>"` (default `"builtin:graphite"`) or `"custom:<id>"` selecting the active
    /// Theme Studio preset.
    pub theme_active_preset: String,
    /// User-saved custom theme presets (Theme Studio "Add Theme").
    pub theme_presets: Vec<CustomThemePreset>,
    /// Saved overrides of built-in presets ("Save Override").
    pub theme_builtin_overrides: Vec<ThemeOverride>,
    /// Most recent colours sampled with the Dynamic Dropper / colour dialog (newest first,
    /// up to 12 canonical `#RRGGBB` values).
    pub theme_recent_colors: Vec<String>,
    /// Album/playlist theme bindings: source key (`album:<id>`, `playlist:<id>`, `local:<id>`)
    /// mapped to an existing preset id (`builtin:<id>` or `custom:<id>`). Presets are referenced
    /// by id, never copied, so edits to the preset apply automatically.
    pub theme_bindings: std::collections::BTreeMap<String, String>,
    /// Present only while a bound preset is displayed in place of the user's own theme; stores
    /// the user's theme so leaving/finishing the bound playback source restores it.
    pub theme_binding_default: Option<ThemeDefaultSnapshot>,
    /// Saved wallpaper library (separate from theme presets; survives "Reset theme").
    /// Legacy single-background settings are migrated into an entry on first load.
    pub wallpapers: Vec<Wallpaper>,
    /// Id of the selected wallpaper in [`Self::wallpapers`]; empty = theme colours only.
    pub active_wallpaper_id: String,
}

/// Lowest selectable opacity for the translucent application panels (0% = fully transparent
/// foreground panel background, while content and controls stay opaque).
pub const PANEL_OPACITY_MIN: f32 = 0.0;
/// Default opacity for every panel before the user tunes it (100%).
pub const PANEL_OPACITY_DEFAULT: f32 = 1.0;

impl Default for AppearanceSettings {
    fn default() -> Self {
        Self {
            theme_mode: ThemeMode::Dark,
            primary_color: "#FDC5E2".to_string(),
            background_color: "#0F0E27".to_string(),
            surface_color: "#06050F".to_string(),
            text_color: "#F2F2F2".to_string(),
            secondary_text_color: "auto".to_string(),
            custom_palette: String::new(),
            liquid_glass: false,
            translucent_bottom_bar: true,
            background_image: String::new(),
            background_brightness: 1.0,
            background_blur: 0.0,
            background_opacity: 0.85,
            background_fit: BackgroundFit::Cover,
            background_scale: 1.0,
            background_offset_x: 0.0,
            background_offset_y: 0.0,
            background_mirror_x: false,
            background_mirror_y: false,
            navigation_rail_opacity: PANEL_OPACITY_DEFAULT,
            mini_player_bar_opacity: PANEL_OPACITY_DEFAULT,
            now_playing_pane_opacity: PANEL_OPACITY_DEFAULT,
            chips_opacity: PANEL_OPACITY_DEFAULT,
            cards_opacity: PANEL_OPACITY_DEFAULT,
            dialogs_opacity: PANEL_OPACITY_DEFAULT,
            panels_opacity: PANEL_OPACITY_DEFAULT,
            theme_overrides: std::collections::BTreeMap::new(),
            theme_active_preset: "builtin:graphite".to_string(),
            theme_presets: Vec::new(),
            theme_builtin_overrides: Vec::new(),
            theme_recent_colors: Vec::new(),
            theme_bindings: std::collections::BTreeMap::new(),
            theme_binding_default: None,
            wallpapers: Vec::new(),
            active_wallpaper_id: String::new(),
        }
    }
}

impl AppearanceSettings {
    /// Clamp the custom background controls into their supported ranges and heal non-finite
    /// values written by hand-edited settings/backup JSON.
    pub fn clamp_background_in_place(&mut self) {
        if !self.background_brightness.is_finite() {
            self.background_brightness = 1.0;
        }
        self.background_brightness = self.background_brightness.clamp(0.25, 1.75);
        if !self.background_blur.is_finite() {
            self.background_blur = 0.0;
        }
        self.background_blur = self.background_blur.clamp(0.0, 40.0);
        if !self.background_opacity.is_finite() {
            self.background_opacity = 0.85;
        }
        self.background_opacity = self.background_opacity.clamp(0.0, 1.0);
        if !self.background_scale.is_finite() {
            self.background_scale = 1.0;
        }
        self.background_scale = self.background_scale.clamp(0.5, 3.0);
        if !self.background_offset_x.is_finite() {
            self.background_offset_x = 0.0;
        }
        self.background_offset_x = self.background_offset_x.clamp(-1.0, 1.0);
        if !self.background_offset_y.is_finite() {
            self.background_offset_y = 0.0;
        }
        self.background_offset_y = self.background_offset_y.clamp(-1.0, 1.0);
        self.clamp_panel_opacities_in_place();
        self.reconcile_wallpapers_in_place();
    }

    /// Clear the legacy single-background fields back to "theme colours only" defaults.
    fn clear_legacy_background(&mut self) {
        let d = AppearanceSettings::default();
        self.background_image.clear();
        self.background_brightness = d.background_brightness;
        self.background_blur = d.background_blur;
        self.background_opacity = d.background_opacity;
        self.background_fit = d.background_fit;
        self.background_scale = d.background_scale;
        self.background_offset_x = d.background_offset_x;
        self.background_offset_y = d.background_offset_y;
        self.background_mirror_x = d.background_mirror_x;
        self.background_mirror_y = d.background_mirror_y;
    }

    /// Heal the wallpaper library and keep the legacy single-background fields mirrored from
    /// the active entry. When the library is empty but a legacy `background_image` is set, the
    /// old single background is migrated into a wallpaper entry without losing any setting.
    pub fn reconcile_wallpapers_in_place(&mut self) {
        let mut seen = BTreeSet::new();
        self.wallpapers.retain_mut(|w| {
            w.sanitize();
            if w.id.is_empty() || w.file.is_empty() || !seen.insert(w.id.clone()) {
                return false;
            }
            true
        });
        self.wallpapers.truncate(128);
        self.active_wallpaper_id = self.active_wallpaper_id.trim().chars().take(64).collect();
        let legacy_file = self.background_image.trim().to_string();
        if self.wallpapers.is_empty() && !legacy_file.is_empty() {
            let mut id = "wp-1".to_string();
            let mut n = 1u32;
            while self.wallpapers.iter().any(|w| w.id == id) {
                n += 1;
                id = format!("wp-{n}");
            }
            let media = if looks_like_gif_path(&legacy_file) {
                WallpaperMediaKind::Gif
            } else {
                WallpaperMediaKind::Photo
            };
            let entry = Wallpaper::from_appearance(
                self,
                id.clone(),
                wallpaper_name_from_path(&legacy_file),
                media,
            );
            self.wallpapers.push(entry);
            self.active_wallpaper_id = id;
        }
        if self.active_wallpaper_id.is_empty() && !legacy_file.is_empty() {
            if let Some(w) = self.wallpapers.iter().find(|w| w.file == legacy_file) {
                self.active_wallpaper_id = w.id.clone();
            }
        }
        if self.active_wallpaper_id.is_empty() {
            // Nothing selected: keep the already-clamped tone/framing values as they are (the
            // legacy controls may still be edited without a wallpaper present). A stray legacy
            // path that matches no library entry is dropped so the UI and library agree.
            if !legacy_file.is_empty() {
                self.background_image.clear();
            }
            return;
        }
        if let Some(active) = self
            .wallpapers
            .iter()
            .find(|w| w.id == self.active_wallpaper_id)
            .cloned()
        {
            active.write_to_legacy(self);
        } else {
            self.active_wallpaper_id.clear();
            self.clear_legacy_background();
        }
    }

    /// Clone of the wallpaper entry with the given id.
    pub fn wallpaper(&self, id: &str) -> Option<&Wallpaper> {
        self.wallpapers.iter().find(|w| w.id == id)
    }

    /// Clone of the currently selected wallpaper entry.
    pub fn active_wallpaper(&self) -> Option<&Wallpaper> {
        self.wallpaper(self.active_wallpaper_id.as_str())
    }

    fn next_wallpaper_id(&self) -> String {
        for n in 1..=u32::MAX {
            let candidate = format!("wp-{n}");
            if !self.wallpapers.iter().any(|w| w.id == candidate) {
                return candidate;
            }
        }
        "wp-1".to_string()
    }

    /// Copy the edited legacy `background_*` controls (sliders, fit, mirror, ...) back into
    /// the active wallpaper entry. Call this after mutating the legacy fields directly, then
    /// [`Self::clamp_background_in_place`] / [`Self::commit_background_edits`].
    pub fn sync_active_wallpaper_from_legacy(&mut self) {
        let id = self.active_wallpaper_id.clone();
        if id.is_empty() {
            return;
        }
        let Some(entry) = self.wallpapers.iter_mut().find(|w| w.id == id) else {
            return;
        };
        entry.fit = self.background_fit;
        entry.scale = self.background_scale;
        entry.offset_x = self.background_offset_x;
        entry.offset_y = self.background_offset_y;
        entry.mirror_x = self.background_mirror_x;
        entry.mirror_y = self.background_mirror_y;
        entry.opacity = self.background_opacity;
        entry.brightness = self.background_brightness;
        entry.blur = self.background_blur;
        entry.sanitize();
    }

    /// Commit direct legacy-field edits to the active wallpaper, then clamp and re-mirror.
    pub fn commit_background_edits_in_place(&mut self) {
        self.sync_active_wallpaper_from_legacy();
        self.clamp_background_in_place();
    }

    /// Select a wallpaper from the library. An empty id deselects (theme colours only).
    pub fn select_wallpaper(&mut self, id: &str) -> bool {
        let id = id.trim();
        if id.is_empty() {
            self.active_wallpaper_id.clear();
            self.clear_legacy_background();
            return true;
        }
        let Some(entry) = self.wallpaper(id).cloned() else {
            return false;
        };
        self.active_wallpaper_id = entry.id.clone();
        entry.write_to_legacy(self);
        true
    }

    /// Append a wallpaper asset to the library and make it active. Returns its new id, or an
    /// empty string when `file` is empty.
    pub fn add_wallpaper(
        &mut self,
        file: String,
        name: String,
        media: WallpaperMediaKind,
    ) -> String {
        let file = file.trim().to_string();
        if file.is_empty() {
            return String::new();
        }
        let id = self.next_wallpaper_id();
        let mut entry = Wallpaper {
            id: id.clone(),
            name: if name.trim().is_empty() {
                wallpaper_name_from_path(&file)
            } else {
                name
            },
            file,
            media,
            fit: self.background_fit,
            scale: self.background_scale,
            offset_x: self.background_offset_x,
            offset_y: self.background_offset_y,
            mirror_x: self.background_mirror_x,
            mirror_y: self.background_mirror_y,
            opacity: self.background_opacity,
            brightness: self.background_brightness,
            blur: self.background_blur,
        };
        entry.sanitize();
        self.wallpapers.push(entry);
        self.active_wallpaper_id = id.clone();
        let active = self.active_wallpaper().cloned();
        if let Some(w) = active {
            w.write_to_legacy(self);
        }
        id
    }

    /// Rename a wallpaper entry. Empty names are rejected.
    pub fn rename_wallpaper(&mut self, id: &str, name: &str) -> bool {
        let trimmed: String = name.trim().chars().take(64).collect();
        if trimmed.is_empty() {
            return false;
        }
        let Some(entry) = self.wallpapers.iter_mut().find(|w| w.id == id) else {
            return false;
        };
        entry.name = trimmed;
        true
    }

    /// Remove a wallpaper from the library. The copied asset file is intentionally kept on disk
    /// (content-hash name) so delete is recoverable by re-adding the same image or restoring a
    /// backup. When the active wallpaper is removed the next one is selected, or none if the
    /// library is now empty.
    pub fn remove_wallpaper(&mut self, id: &str) -> bool {
        let Some(index) = self.wallpapers.iter().position(|w| w.id == id) else {
            return false;
        };
        let was_active = self.active_wallpaper_id == id;
        self.wallpapers.remove(index);
        // Theme presets/overrides keep their own snapshot, so only drop the live reference.
        for preset in &mut self.theme_presets {
            if preset.wallpaper_id == id {
                preset.wallpaper_id.clear();
                preset.wallpaper.clear();
            }
        }
        for entry in &mut self.theme_builtin_overrides {
            if entry.wallpaper_id == id {
                entry.wallpaper_id.clear();
            }
        }
        if was_active {
            let next = self
                .wallpapers
                .get(index.min(self.wallpapers.len().saturating_sub(1)))
                .map(|w| w.id.clone());
            if let Some(next_id) = next {
                if let Some(entry) = self.wallpaper(&next_id).cloned() {
                    self.active_wallpaper_id = next_id;
                    entry.write_to_legacy(self);
                    return true;
                }
            }
            self.active_wallpaper_id.clear();
            self.clear_legacy_background();
        }
        true
    }

    /// Snapshot of the active wallpaper (id + settings) for saving into a theme preset/override.
    pub fn active_wallpaper_snapshot(&self) -> (String, Option<Wallpaper>, String) {
        match self.active_wallpaper() {
            Some(w) => (w.id.clone(), Some(w.clone()), w.file.clone()),
            None => (String::new(), None, String::new()),
        }
    }

    /// Apply a theme preset/override wallpaper reference: prefer a live library entry, fall
    /// back to the saved snapshot (re-adding it to the library when its asset still exists),
    /// and deselect when neither is present.
    pub fn apply_theme_wallpaper_reference(
        &mut self,
        wallpaper_id: &str,
        snapshot: Option<&Wallpaper>,
        legacy_path: &str,
    ) {
        let id = wallpaper_id.trim();
        if !id.is_empty() {
            if self.wallpaper(id).is_some() {
                let _ = self.select_wallpaper(id);
                return;
            }
        }
        if let Some(snap) = snapshot {
            if !snap.file.trim().is_empty() {
                if let Some(existing) = self
                    .wallpapers
                    .iter()
                    .find(|w| w.file == snap.file)
                    .cloned()
                {
                    let _ = self.select_wallpaper(&existing.id);
                    return;
                }
                let mut entry = snap.clone();
                entry.sanitize();
                if entry.id.is_empty() || self.wallpaper(&entry.id).is_some() {
                    entry.id = self.next_wallpaper_id();
                }
                let entry_id = entry.id.clone();
                self.wallpapers.push(entry);
                self.active_wallpaper_id = entry_id.clone();
                if let Some(w) = self.wallpaper(&entry_id).cloned() {
                    w.write_to_legacy(self);
                }
                return;
            }
        }
        let legacy = legacy_path.trim();
        if !legacy.is_empty() {
            if let Some(existing) = self.wallpapers.iter().find(|w| w.file == legacy).cloned() {
                let _ = self.select_wallpaper(&existing.id);
                return;
            }
            if std::path::Path::new(legacy).exists() {
                let media = if looks_like_gif_path(legacy) {
                    WallpaperMediaKind::Gif
                } else {
                    WallpaperMediaKind::Photo
                };
                let mut entry = Wallpaper {
                    name: wallpaper_name_from_path(legacy),
                    file: legacy.to_string(),
                    media,
                    ..Wallpaper::default()
                };
                entry.id = self.next_wallpaper_id();
                entry.sanitize();
                let entry_id = entry.id.clone();
                self.wallpapers.push(entry);
                let _ = self.select_wallpaper(&entry_id);
                return;
            }
        }
        // Theme colours only.
        self.active_wallpaper_id.clear();
        self.clear_legacy_background();
    }

    /// Snapshot of the seven translucent element opacities.
    pub fn opacities(&self) -> ThemeOpacities {
        ThemeOpacities {
            navigation_rail_opacity: self.navigation_rail_opacity,
            mini_player_bar_opacity: self.mini_player_bar_opacity,
            now_playing_pane_opacity: self.now_playing_pane_opacity,
            chips_opacity: self.chips_opacity,
            cards_opacity: self.cards_opacity,
            dialogs_opacity: self.dialogs_opacity,
            panels_opacity: self.panels_opacity,
        }
    }

    /// Replace the seven opacity fields from a validated snapshot.
    pub fn set_opacities(&mut self, opacities: ThemeOpacities) {
        let mut opacities = opacities;
        opacities.clamp_in_place();
        self.navigation_rail_opacity = opacities.navigation_rail_opacity;
        self.mini_player_bar_opacity = opacities.mini_player_bar_opacity;
        self.now_playing_pane_opacity = opacities.now_playing_pane_opacity;
        self.chips_opacity = opacities.chips_opacity;
        self.cards_opacity = opacities.cards_opacity;
        self.dialogs_opacity = opacities.dialogs_opacity;
        self.panels_opacity = opacities.panels_opacity;
    }

    /// Heal and clamp the translucent element opacity values (0%..100%).
    pub fn clamp_panel_opacities_in_place(&mut self) {
        for value in [
            &mut self.navigation_rail_opacity,
            &mut self.mini_player_bar_opacity,
            &mut self.now_playing_pane_opacity,
            &mut self.chips_opacity,
            &mut self.cards_opacity,
            &mut self.dialogs_opacity,
            &mut self.panels_opacity,
        ] {
            if !value.is_finite() {
                *value = PANEL_OPACITY_DEFAULT;
            }
            *value = value.clamp(PANEL_OPACITY_MIN, PANEL_OPACITY_DEFAULT);
        }
    }

    /// Apply a normalized (`0.0..=1.0`) opacity slider value for one UI element. Returns `false`
    /// for an unknown control or a non-finite value so the host can ignore malformed callbacks.
    pub fn apply_panel_opacity_slider(&mut self, control: &str, normalized: f32) -> bool {
        if !normalized.is_finite() {
            return false;
        }
        let v = normalized.clamp(0.0, 1.0);
        let opacity = PANEL_OPACITY_MIN + v * (PANEL_OPACITY_DEFAULT - PANEL_OPACITY_MIN);
        match control {
            "navigation-rail" => self.navigation_rail_opacity = opacity,
            "mini-player-bar" => self.mini_player_bar_opacity = opacity,
            "now-playing-pane" => self.now_playing_pane_opacity = opacity,
            "chips" => self.chips_opacity = opacity,
            "cards" => self.cards_opacity = opacity,
            "dialogs" => self.dialogs_opacity = opacity,
            "panels" => self.panels_opacity = opacity,
            _ => return false,
        }
        self.clamp_panel_opacities_in_place();
        true
    }

    /// Sanitize every Theme Studio field after load / restore / hand-edited JSON: keep only
    /// known semantic token overrides with valid HEX values, clamp preset/override opacities,
    /// deduplicate preset ids and repair the active preset pointer.
    pub fn sanitize_theme_studio_in_place(&mut self) {
        self.theme_overrides = std::mem::take(&mut self.theme_overrides)
            .into_iter()
            .filter_map(|(key, raw)| {
                if crate::theme::is_overridable_theme_token(&key) {
                    crate::theme::parse_hex(&raw).map(|c| (key, c.hex()))
                } else {
                    None
                }
            })
            .collect();
        let mut seen = BTreeSet::new();
        self.theme_presets.retain_mut(|preset| {
            preset.sanitize();
            if preset.id.is_empty() || !seen.insert(preset.id.clone()) {
                return false;
            }
            true
        });
        self.theme_presets.truncate(64);
        self.theme_recent_colors.truncate(64);
        let mut recent = Vec::new();
        for raw in std::mem::take(&mut self.theme_recent_colors) {
            if let Some(color) = crate::theme::parse_hex(&raw) {
                let hex = color.hex();
                if !recent.contains(&hex) {
                    recent.push(hex);
                }
            }
            if recent.len() >= 12 {
                break;
            }
        }
        self.theme_recent_colors = recent;
        let mut seen_overrides = BTreeSet::new();
        self.theme_builtin_overrides.retain_mut(|entry| {
            entry.sanitize();
            if entry.base.is_empty() || !seen_overrides.insert(entry.base.clone()) {
                return false;
            }
            true
        });
        let active = self.theme_active_preset.trim().to_string();
        let valid = if let Some(id) = active.strip_prefix("custom:") {
            self.theme_presets.iter().any(|p| p.id == id)
        } else if let Some(base) = active.strip_prefix("builtin:") {
            crate::theme::WAVORA_THEME_PRESETS
                .iter()
                .any(|p| p.id == base)
        } else {
            false
        };
        self.theme_active_preset = if valid {
            active
        } else {
            "builtin:graphite".to_string()
        };
        // Bindings reference existing presets by id; drop malformed keys and bindings whose
        // preset was deleted so playback and the detail badge never see dangling targets.
        let custom_ids: BTreeSet<String> =
            self.theme_presets.iter().map(|p| p.id.clone()).collect();
        self.theme_bindings.retain(|key, preset_id| {
            is_theme_binding_key(key)
                && (preset_id.starts_with("builtin:")
                    && crate::theme::WAVORA_THEME_PRESETS
                        .iter()
                        .any(|p| Some(p.id) == preset_id.strip_prefix("builtin:"))
                    || preset_id
                        .strip_prefix("custom:")
                        .map(|id| custom_ids.contains(id))
                        .unwrap_or(false))
        });
    }

    /// True when `id` names an existing built-in or custom Theme Studio preset.
    pub fn is_known_theme_preset(&self, id: &str) -> bool {
        if let Some(base) = id.strip_prefix("builtin:") {
            crate::theme::WAVORA_THEME_PRESETS
                .iter()
                .any(|p| p.id == base)
        } else if let Some(custom) = id.strip_prefix("custom:") {
            self.theme_presets.iter().any(|p| p.id == custom)
        } else {
            false
        }
    }

    /// Display name of an existing theme preset (`None` when the preset was deleted/unknown).
    pub fn theme_preset_display_name(&self, id: &str) -> Option<String> {
        if let Some(base) = id.strip_prefix("builtin:") {
            crate::theme::WAVORA_THEME_PRESETS
                .iter()
                .find(|p| p.id == base)
                .map(|p| p.label.to_string())
        } else if let Some(custom) = id.strip_prefix("custom:") {
            self.find_custom_preset(custom).map(|p| p.name.clone())
        } else {
            None
        }
    }

    /// Name of the theme bound to `key` (`album:...`, `playlist:...`, `local:...`), or `None`
    /// when unbound or the referenced preset no longer exists.
    pub fn theme_binding_name(&self, key: &str) -> Option<String> {
        let preset_id = self.theme_bindings.get(key)?;
        self.theme_preset_display_name(preset_id)
    }

    /// Capture the user's current theme (before a bound album/playlist preset replaces it).
    pub fn capture_theme_default(&self) -> ThemeDefaultSnapshot {
        ThemeDefaultSnapshot {
            theme_mode: self.theme_mode,
            primary_color: self.primary_color.clone(),
            background_color: self.background_color.clone(),
            surface_color: self.surface_color.clone(),
            text_color: self.text_color.clone(),
            secondary_text_color: self.secondary_text_color.clone(),
            custom_palette: self.custom_palette.clone(),
            theme_overrides: self.theme_overrides.clone(),
            opacities: self.opacities(),
            theme_active_preset: self.theme_active_preset.clone(),
            wallpaper: self.active_wallpaper().cloned(),
            mini_player_theme_enabled: false,
            mini_player_background_color: "auto".to_string(),
            mini_player_accent_color: "auto".to_string(),
        }
    }

    /// Restore the user's theme from a previously captured snapshot (heals hand-edited JSON).
    pub fn restore_theme_default(&mut self, snapshot: &ThemeDefaultSnapshot) {
        let hex_or = |raw: &str, fallback: &str| {
            crate::theme::parse_hex(raw)
                .map(|c| c.hex())
                .unwrap_or_else(|| fallback.to_string())
        };
        let d = AppearanceSettings::default();
        self.theme_mode = snapshot.theme_mode;
        self.primary_color = hex_or(&snapshot.primary_color, &d.primary_color);
        self.background_color = hex_or(&snapshot.background_color, &d.background_color);
        self.surface_color = hex_or(&snapshot.surface_color, &d.surface_color);
        self.text_color = hex_or(&snapshot.text_color, &d.text_color);
        let secondary = snapshot.secondary_text_color.trim();
        self.secondary_text_color =
            if secondary.eq_ignore_ascii_case("auto") || secondary.is_empty() {
                "auto".to_string()
            } else {
                crate::theme::parse_hex(secondary)
                    .map(|c| c.hex())
                    .unwrap_or_else(|| "auto".to_string())
            };
        self.custom_palette = snapshot.custom_palette.clone();
        self.theme_overrides = snapshot
            .theme_overrides
            .iter()
            .filter_map(|(key, raw)| {
                if crate::theme::is_overridable_theme_token(key) {
                    crate::theme::parse_hex(raw).map(|c| (key.clone(), c.hex()))
                } else {
                    None
                }
            })
            .collect();
        self.set_opacities(snapshot.opacities);
        // A temporary binding must not resurrect a deleted wallpaper or select a
        // replacement that happens to have the same ID.
        let wallpaper_id = snapshot
            .wallpaper
            .as_ref()
            .filter(|saved| self.wallpaper(&saved.id).is_some_and(|w| w.file == saved.file))
            .map_or("", |saved| saved.id.as_str());
        self.select_wallpaper(wallpaper_id);
        self.theme_active_preset = snapshot.theme_active_preset.trim().to_string();
        if !self.is_known_theme_preset(&self.theme_active_preset) {
            self.theme_active_preset = "builtin:graphite".to_string();
        }
    }

    /// On startup/backup-restore no bound playback source is active, so a persisted default
    /// snapshot left by an interrupted session is restored immediately. Returns true if changed.
    pub fn restore_theme_binding_default_if_any(&mut self) -> bool {
        if let Some(snapshot) = self.theme_binding_default.take() {
            self.restore_theme_default(&snapshot);
            true
        } else {
            false
        }
    }

    pub fn find_custom_preset(&self, id: &str) -> Option<&CustomThemePreset> {
        self.theme_presets.iter().find(|p| p.id == id)
    }

    pub fn find_builtin_override(&self, base: &str) -> Option<&ThemeOverride> {
        self.theme_builtin_overrides.iter().find(|o| o.base == base)
    }

    /// Apply a normalized (`0.0..=1.0`) custom background slider value. Returns `false` for an
    /// unknown control or a non-finite value so the host can ignore malformed UI callbacks.
    pub fn apply_background_slider(&mut self, control: &str, normalized: f32) -> bool {
        if !normalized.is_finite() {
            return false;
        }
        let v = normalized.clamp(0.0, 1.0);
        match control {
            "brightness" => self.background_brightness = 0.25 + v * 1.5,
            "blur" => self.background_blur = v * 40.0,
            "opacity" => self.background_opacity = v,
            "scale" => self.background_scale = 0.5 + v * 2.5,
            "offset-x" => self.background_offset_x = -1.0 + v * 2.0,
            "offset-y" => self.background_offset_y = -1.0 + v * 2.0,
            _ => return false,
        }
        self.commit_background_edits_in_place();
        true
    }
}

/// A pinned album or playlist shown in the left navigation rail.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PinnedLibraryItem {
    /// "album" | "playlist" | "local".
    pub kind: String,
    /// YouTube Music browse id (or local playlist id for kind == "local").
    pub id: String,
    pub title: String,
    pub subtitle: String,
    /// Remote cover URL used to reload artwork on the next launch.
    pub thumbnail: String,
}

/// Language, region, home layout and content filters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContentSettings {
    /// old `selected_language` (`SUPPORTED_LANGUAGE.codes` entry). Old default is the OS locale
    /// matched against the supported list, falling back to `en-US`; this struct defaults to
    /// `en-US` because the Rust core has no locale detector yet (see [`AppSettings::suggested_language_for_locale`]).
    pub language: String,
    /// old `location` (YouTube `gl` country code, default `VN`).
    pub location: String,
    /// old `chart_key` (charts country code, default `ZZ` = Global).
    pub chart_key: String,
    /// old `home_limit` (default `5`).
    pub home_limit: u32,
    /// old `home_genre_chip_titles` (legacy `|`-joined titles; migrated into `home_chip_ids`
    /// when the user has not saved the new chip picker yet).
    pub home_genre_chip_titles: Vec<String>,
    /// Enabled Home chip ids: `"g:<genre id>"` for moods/genres and `"s:<browse_id>[:<params>]"`
    /// for embedded Explore shortcuts. Empty means only the always-present "All" chip is shown.
    pub home_chip_ids: Vec<String>,
    /// True once the user saved the "Choose genres" dialog; makes an empty `home_chip_ids`
    /// an explicit choice (only All) instead of a fresh/unconfigured profile.
    pub home_chip_ids_configured: bool,
    /// Albums/playlists pinned in the left navigation rail, in display order.
    pub pinned_items: Vec<PinnedLibraryItem>,
    /// old `local_playlist_filter` (default `older_first`).
    pub local_playlist_filter: LocalPlaylistFilter,
    /// old `keep_youtube_playlist_offline` (default `false`).
    pub keep_youtube_playlist_offline: bool,
    /// old `combine_local_and_youtube_liked` (default `true`).
    ///
    /// `true` keeps local likes alongside YouTube Music liked songs during sync; `false`
    /// replaces them with the remote liked snapshot. Older builds persisted `false` without
    /// exposing any UI control, so [`Self::migrate_legacy_likes_sync_mode`] treats that value
    /// as "not chosen yet" until the user toggles the setting explicitly.
    pub combine_local_and_youtube_liked: bool,
    /// Whether the user explicitly chose a value for
    /// `combine_local_and_youtube_liked` in Settings. Older settings JSON lacks this field;
    /// the first load migrates it to the safe "combine" mode instead of deleting local likes.
    pub combine_local_and_youtube_liked_configured: bool,
    /// old `explicit_content_enabled` (default `true`; when `false`, explicit tracks are skipped).
    pub explicit_content_enabled: bool,
}

impl Default for ContentSettings {
    fn default() -> Self {
        Self {
            language: "en-US".to_string(),
            location: "VN".to_string(),
            chart_key: "ZZ".to_string(),
            home_limit: 5,
            home_genre_chip_titles: Vec::new(),
            home_chip_ids: Vec::new(),
            home_chip_ids_configured: false,
            pinned_items: Vec::new(),
            local_playlist_filter: LocalPlaylistFilter::OlderFirst,
            keep_youtube_playlist_offline: false,
            combine_local_and_youtube_liked: true,
            combine_local_and_youtube_liked_configured: false,
            explicit_content_enabled: true,
        }
    }
}

impl ContentSettings {
    /// Before the Settings toggle existed, the legacy default `false` was never an explicit
    /// user choice. Treat it as "combine local and YouTube likes" on load so the first full
    /// remote sync cannot silently delete local-only likes.
    pub fn migrate_legacy_likes_sync_mode(&mut self) {
        if !self.combine_local_and_youtube_liked_configured {
            self.combine_local_and_youtube_liked = true;
        }
    }

    /// Persist an explicit user choice for "Combine local and YouTube likes".
    pub fn set_combine_local_and_youtube_liked(&mut self, enabled: bool) {
        self.combine_local_and_youtube_liked = enabled;
        self.combine_local_and_youtube_liked_configured = true;
    }
}

/// Playback, queue/restore, crossfade/DJ/AutoMix, sleep timer and misc transport settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaybackSettings {
    /// old `quality` (streaming audio quality; default High / itag 774).
    pub audio_quality: AudioQuality,
    /// old `video_quality` (streaming video quality; default `720p`).
    pub video_quality: VideoQuality,
    /// old `watch_video_instead_of_playing_audio` (default `false`).
    pub watch_video_instead_of_playing_audio: bool,
    /// old `player_volume` (Float 0..1, default `1.0`).
    pub player_volume: f32,
    /// old `playback_speed` (Float, default `1.0`).
    pub playback_speed: f32,
    /// old `pitch` (Int semitones, default `0`; old VLC path ignored it, Android used 2^(pitch/12)).
    pub pitch_semitones: i32,
    /// Enabled remix/effect preset IDs (e.g. `"slowed"`, `"reverb"`, `"8d-audio"`), combinable.
    /// Requested extension: the old backend had no remix presets. Empty = off. Unknown IDs are
    /// ignored by the host DSP and stripped by `clamp_in_place`. `#[serde(default)]` keeps older
    /// settings JSON (missing this field) loading with an empty list.
    pub remix_effects: Vec<String>,
    /// old `normalize_volume` (default `false`; legacy JVM path was a no-op, Android used LoudnessEnhancer).
    pub normalize_volume: bool,
    /// old `skip_silent` (default `false`; legacy JVM path read it but never applied it).
    pub skip_silent: bool,
    /// old `crossfade_enabled` (default `false`).
    pub crossfade_enabled: bool,
    /// old `crossfade_duration` in ms (default `5000`; `0` = AutoMix sentinel).
    pub crossfade_duration_ms: u32,
    /// Explicit AutoMix flag for the new backend. Legacy backend encoded AutoMix as
    /// `crossfade_duration == 0`; see [`PlaybackSettings::effective_crossfade_duration_ms`].
    pub automix_enabled: bool,
    /// old `crossfade_dj_mode` (default `true` in DataStore; old VLC adapter field started `false`
    /// until the flow emitted).
    pub crossfade_dj_mode: bool,
    /// old `media_preload_count` (Int 0..5, default `2`). Effective value is clamped to 0..5
    /// so the requested number of upcoming tracks is actually prefetched.
    pub media_preload_count: u8,
    /// Sleep timer duration in minutes (0 = off). Old backend had **no persisted key**; the timer
    /// lived only in `JvmMediaPlayerHandlerImpl` and was lost on exit. Persisted here as a requested
    /// parity extension for the new client.
    pub sleep_timer_minutes: u32,
    /// Absolute Unix-epoch deadline (seconds) for the sleep timer, so a restart resumes the
    /// remaining time instead of starting the full interval again.
    pub sleep_timer_deadline_epoch: Option<u64>,
    /// Sleep timer "end of current track" mode (old `Int.MAX_VALUE` sentinel in `sleepStart`).
    /// Also a requested runtime-persistence extension; not persisted in the old backend.
    pub sleep_timer_end_of_track: bool,
    /// old `save_state_of_playback` (default `true`; restores shuffle/repeat on start).
    pub save_state_of_playback: bool,
    /// old `save_recent_song` (default `true`; gates recent song/queue save + restore).
    pub save_recent_song_and_queue: bool,
    /// old `shuffle_key` (default `false`).
    pub shuffle: bool,
    /// old `repeat_key` (default `REPEAT_MODE_OFF`).
    pub repeat_mode: RepeatMode,
    /// old `recent_song_media_id` (default `""`).
    pub recent_song_media_id: String,
    /// old `recent_song_position` (old stored ms as text, default `"0"`).
    pub recent_song_position_ms: u64,
    /// old `from_saved_playlist` (saved queue's playlist name, default `""`).
    pub playlist_from_saved: String,
    /// old `endless_queue` (default `false`; auto-extends non-local queues with YouTube radio).
    pub endless_queue: bool,
    /// old `ignore_audio_focus_loss` (default `false`; Android-only).
    pub ignore_audio_focus_loss: bool,
    /// old `kill_service_on_exit` (default `false`; Android service release behavior; JVM
    /// `shouldReleaseOnTaskRemoved` read it).
    pub kill_service_on_exit: bool,
    /// old `keep_service_alive` (default `false`; Android service only).
    pub keep_service_alive: bool,
}

impl Default for PlaybackSettings {
    fn default() -> Self {
        Self {
            audio_quality: AudioQuality::High,
            video_quality: VideoQuality::P720,
            watch_video_instead_of_playing_audio: false,
            player_volume: 1.0,
            playback_speed: 1.0,
            pitch_semitones: 0,
            remix_effects: Vec::new(),
            normalize_volume: false,
            skip_silent: false,
            crossfade_enabled: false,
            crossfade_duration_ms: 5000,
            automix_enabled: false,
            crossfade_dj_mode: true,
            media_preload_count: 2,
            sleep_timer_minutes: 0,
            sleep_timer_deadline_epoch: None,
            sleep_timer_end_of_track: false,
            save_state_of_playback: true,
            save_recent_song_and_queue: true,
            shuffle: false,
            repeat_mode: RepeatMode::Off,
            recent_song_media_id: String::new(),
            recent_song_position_ms: 0,
            playlist_from_saved: String::new(),
            endless_queue: false,
            ignore_audio_focus_loss: false,
            kill_service_on_exit: false,
            keep_service_alive: false,
        }
    }
}

/// Maximum number of persisted remix effect IDs (guards malformed/hand-edited JSON).
pub const MAX_REMIX_EFFECTS: usize = 32;

/// Trim, drop empties/oversized values, dedupe (first occurrence wins) and cap remix effect IDs.
pub fn normalize_remix_effect_ids(ids: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        let trimmed = id.trim();
        if trimmed.is_empty() || trimmed.len() > 48 {
            continue;
        }
        if !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
        if out.len() >= MAX_REMIX_EFFECTS {
            break;
        }
    }
    out
}

impl PlaybackSettings {
    /// `0` means AutoMix, either via the explicit flag or the legacy duration-0 sentinel.
    pub fn effective_crossfade_duration_ms(&self) -> u32 {
        if self.automix_enabled || self.crossfade_duration_ms == CROSSFADE_DURATION_AUTO_MS {
            CROSSFADE_DURATION_AUTO_MS
        } else {
            self.crossfade_duration_ms
        }
    }

    pub fn is_automix(&self) -> bool {
        self.effective_crossfade_duration_ms() == CROSSFADE_DURATION_AUTO_MS
    }

    /// Sets the duration; `0` enables the AutoMix flag, any other value disables it.
    pub fn set_crossfade_duration_ms(&mut self, ms: u32) {
        self.crossfade_duration_ms = ms;
        self.automix_enabled = ms == CROSSFADE_DURATION_AUTO_MS;
    }

    /// Legacy VLC adapter coerced the 0..5 DataStore setting down to 0..1 player precache slots;
    /// the Rust backend prefetches all requested upcoming tracks (clamped to 0..5).
    pub fn effective_media_preload_count(&self) -> u8 {
        self.media_preload_count.min(5)
    }

    pub fn set_player_volume(&mut self, volume: f32) {
        self.player_volume = clamp_unit(volume, 1.0);
    }
}

/// One equalizer preset from the old curated VLC set.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EqualizerPreset {
    pub name: &'static str,
    pub preamp: f32,
    pub bands: [f32; 10],
}

/// Curated equalizer presets (old `VlcPlayerAdapter.curatedPresets`; replaces VLC/Winamp presets).
pub const EQUALIZER_PRESETS: [EqualizerPreset; 10] = [
    EqualizerPreset {
        name: "Flat",
        preamp: 0.0,
        bands: [0.0; 10],
    },
    EqualizerPreset {
        name: "Bass Boost",
        preamp: -2.0,
        bands: [6.0, 5.0, 3.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    EqualizerPreset {
        name: "Vocal Boost",
        preamp: 0.0,
        bands: [-2.0, -1.0, 0.0, 2.0, 4.0, 4.0, 2.0, 0.0, -1.0, -1.0],
    },
    EqualizerPreset {
        name: "Treble Boost",
        preamp: -2.0,
        bands: [0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 3.0, 5.0, 6.0, 6.0],
    },
    EqualizerPreset {
        name: "V-Shape",
        preamp: -2.0,
        bands: [5.0, 4.0, 2.0, 0.0, -3.0, -3.0, 0.0, 2.0, 4.0, 5.0],
    },
    EqualizerPreset {
        name: "Podcast",
        preamp: 2.0,
        bands: [-6.0, -4.0, -2.0, 0.0, 3.0, 4.0, 3.0, 0.0, -2.0, -4.0],
    },
    EqualizerPreset {
        name: "Rock",
        preamp: -1.0,
        bands: [4.0, 3.0, 1.0, 0.0, -1.0, 0.0, 1.0, 3.0, 4.0, 4.0],
    },
    EqualizerPreset {
        name: "Pop",
        preamp: 0.0,
        bands: [-1.0, 0.0, 2.0, 4.0, 4.0, 2.0, 0.0, -1.0, -1.0, -1.0],
    },
    EqualizerPreset {
        name: "Electronic",
        preamp: -2.0,
        bands: [5.0, 4.0, 1.0, 0.0, -2.0, -1.0, 0.0, 2.0, 4.0, 5.0],
    },
    EqualizerPreset {
        name: "Acoustic",
        preamp: 0.0,
        bands: [3.0, 2.0, 1.0, 0.0, 0.0, 1.0, 2.0, 2.0, 1.0, 0.0],
    },
];

/// 10-band equalizer state (desktop/VLC only in legacy backend).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EqualizerSettings {
    /// old `equalizer_enabled` (default `false`).
    pub enabled: bool,
    /// old `equalizer_preamp` (dB, default `0.0`, clamped -20..20).
    pub preamp: f32,
    /// old `equalizer_band_amps` (old comma-separated floats; default all zeros).
    pub band_amps: [f32; 10],
    /// old `equalizer_preset_name` (default `""` = manual; `"Custom 1"` / `"Custom 2"` for slots).
    pub preset_name: String,
    /// old `equalizer_custom1_preamp` (default `0.0`, clamped -20..20).
    pub custom1_preamp: f32,
    /// old `equalizer_custom1_band_amps` (default all zeros).
    pub custom1_band_amps: [f32; 10],
    /// old `equalizer_custom2_preamp` (default `0.0`, clamped -20..20).
    pub custom2_preamp: f32,
    /// old `equalizer_custom2_band_amps` (default all zeros).
    pub custom2_band_amps: [f32; 10],
}

impl Default for EqualizerSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            preamp: 0.0,
            band_amps: [0.0; 10],
            preset_name: String::new(),
            custom1_preamp: 0.0,
            custom1_band_amps: [0.0; 10],
            custom2_preamp: 0.0,
            custom2_band_amps: [0.0; 10],
        }
    }
}

impl EqualizerSettings {
    pub fn preset_names() -> Vec<&'static str> {
        EQUALIZER_PRESETS.iter().map(|p| p.name).collect()
    }

    /// Loads a curated preset by exact name (old `loadEqualizerPreset`). Returns `false` if unknown.
    pub fn apply_preset(&mut self, name: &str) -> bool {
        let Some(preset) = EQUALIZER_PRESETS.iter().find(|p| p.name == name) else {
            return false;
        };
        self.preamp = preset.preamp;
        self.band_amps = preset.bands;
        self.preset_name = preset.name.to_string();
        true
    }

    /// Edits preamp. While a custom slot is selected the change is stored into that slot; editing
    /// from a curated preset/manual state clears the preset name (old `persistCurrentBandsOrSlot`).
    pub fn set_preamp_db(&mut self, preamp: f32) {
        let preamp = clamp_eq_gain(preamp);
        self.preamp = preamp;
        match self.preset_name.as_str() {
            EQUALIZER_CUSTOM_1_NAME => self.custom1_preamp = preamp,
            EQUALIZER_CUSTOM_2_NAME => self.custom2_preamp = preamp,
            _ => self.preset_name.clear(),
        }
    }

    /// Edits one band gain (dB, clamped -20..20). Mirrors custom-slot persistence semantics.
    pub fn set_band_db(&mut self, index: usize, db: f32) {
        if index >= self.band_amps.len() {
            return;
        }
        let db = clamp_eq_gain(db);
        self.band_amps[index] = db;
        match self.preset_name.as_str() {
            EQUALIZER_CUSTOM_1_NAME => self.custom1_band_amps[index] = db,
            EQUALIZER_CUSTOM_2_NAME => self.custom2_band_amps[index] = db,
            _ => self.preset_name.clear(),
        }
    }

    /// Loads `Custom 1` (`slot == 1`) or `Custom 2` (`slot == 2`) into the active values.
    pub fn load_custom_slot(&mut self, slot: u8) -> bool {
        match slot {
            1 => {
                self.preamp = clamp_eq_gain(self.custom1_preamp);
                self.band_amps = self.custom1_band_amps.map(clamp_eq_gain);
                self.preset_name = EQUALIZER_CUSTOM_1_NAME.to_string();
                true
            }
            2 => {
                self.preamp = clamp_eq_gain(self.custom2_preamp);
                self.band_amps = self.custom2_band_amps.map(clamp_eq_gain);
                self.preset_name = EQUALIZER_CUSTOM_2_NAME.to_string();
                true
            }
            _ => false,
        }
    }

    /// Saves the active preamp/bands into Custom 1/2 and selects that slot.
    pub fn save_to_custom_slot(&mut self, slot: u8) -> bool {
        let preamp = clamp_eq_gain(self.preamp);
        let bands = self.band_amps.map(clamp_eq_gain);
        self.preamp = preamp;
        self.band_amps = bands;
        match slot {
            1 => {
                self.custom1_preamp = preamp;
                self.custom1_band_amps = bands;
                self.preset_name = EQUALIZER_CUSTOM_1_NAME.to_string();
                true
            }
            2 => {
                self.custom2_preamp = preamp;
                self.custom2_band_amps = bands;
                self.preset_name = EQUALIZER_CUSTOM_2_NAME.to_string();
                true
            }
            _ => false,
        }
    }

    /// Old `resetEqualizerToDefault`: resets the selected custom slot to flat (keeping the slot
    /// selected) or reloads the selected curated preset, falling back to Flat.
    pub fn reset_to_default(&mut self) {
        let current = self.preset_name.clone();
        match current.as_str() {
            EQUALIZER_CUSTOM_1_NAME => {
                self.preamp = 0.0;
                self.band_amps = [0.0; 10];
                self.custom1_preamp = 0.0;
                self.custom1_band_amps = [0.0; 10];
            }
            EQUALIZER_CUSTOM_2_NAME => {
                self.preamp = 0.0;
                self.band_amps = [0.0; 10];
                self.custom2_preamp = 0.0;
                self.custom2_band_amps = [0.0; 10];
            }
            "" => {
                let _ = self.apply_preset("Flat");
            }
            name => {
                if !self.apply_preset(name) {
                    let _ = self.apply_preset("Flat");
                }
            }
        }
    }

    pub fn clamp_in_place(&mut self) {
        self.preamp = clamp_eq_gain(self.preamp);
        self.band_amps = self.band_amps.map(clamp_eq_gain);
        self.custom1_preamp = clamp_eq_gain(self.custom1_preamp);
        self.custom1_band_amps = self.custom1_band_amps.map(clamp_eq_gain);
        self.custom2_preamp = clamp_eq_gain(self.custom2_preamp);
        self.custom2_band_amps = self.custom2_band_amps.map(clamp_eq_gain);
    }
}

/// SponsorBlock category switches (old per-category string keys named by category value).
/// Default is all `false` (old keys were absent until the user selected categories).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SponsorBlockCategories {
    pub sponsor: bool,
    pub selfpromo: bool,
    pub interaction: bool,
    pub intro: bool,
    pub outro: bool,
    pub preview: bool,
    pub music_offtopic: bool,
    pub poi_highlight: bool,
    pub filler: bool,
}

impl SponsorBlockCategories {
    pub fn get(&self, category: &str) -> Option<bool> {
        Some(match category {
            "sponsor" => self.sponsor,
            "selfpromo" => self.selfpromo,
            "interaction" => self.interaction,
            "intro" => self.intro,
            "outro" => self.outro,
            "preview" => self.preview,
            "music_offtopic" => self.music_offtopic,
            "poi_highlight" => self.poi_highlight,
            "filler" => self.filler,
            _ => return None,
        })
    }

    /// Sets a category by its old value string. Returns `false` for unknown category names.
    pub fn set(&mut self, category: &str, enabled: bool) -> bool {
        match category {
            "sponsor" => self.sponsor = enabled,
            "selfpromo" => self.selfpromo = enabled,
            "interaction" => self.interaction = enabled,
            "intro" => self.intro = enabled,
            "outro" => self.outro = enabled,
            "preview" => self.preview = enabled,
            "music_offtopic" => self.music_offtopic = enabled,
            "poi_highlight" => self.poi_highlight = enabled,
            "filler" => self.filler = enabled,
            _ => return false,
        }
        true
    }

    pub fn enabled_categories(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        for category in SPONSORBLOCK_CATEGORIES {
            if self.get(category).unwrap_or(false) {
                out.push(category);
            }
        }
        out
    }

    pub fn enabled_set(&self) -> BTreeSet<&'static str> {
        self.enabled_categories().into_iter().collect()
    }

    pub fn set_all(&mut self, enabled: bool) {
        for category in SPONSORBLOCK_CATEGORIES {
            self.set(category, enabled);
        }
    }
}

/// SponsorBlock skip settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SponsorBlockSettings {
    /// old `sponsor_block_enabled` (default `true`).
    pub enabled: bool,
    /// old per-category keys (`sponsor`, `selfpromo`, `interaction`, `intro`, `outro`, `preview`,
    /// `music_offtopic`, `poi_highlight`, `filler`). All default `false`/unselected.
    pub categories: SponsorBlockCategories,
}

impl Default for SponsorBlockSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            categories: SponsorBlockCategories::default(),
        }
    }
}

/// Download settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DownloadsSettings {
    /// old `download_quality` (default High = 256kbps preset; legacy JVM downloader actually chose
    /// the highest-bitrate stream and ignored this setting).
    pub audio_quality: AudioQuality,
    /// old `video_download_quality` (default `720p`).
    pub video_quality: VideoQuality,
    /// old `download_video_enabled` (default `false` per implementation; old KDoc claimed `true`).
    pub download_video_enabled: bool,
    /// old `download_folder` (default `""` = default folder `~/.aira/downloads`).
    pub download_folder: String,
}

impl Default for DownloadsSettings {
    fn default() -> Self {
        Self {
            audio_quality: AudioQuality::High,
            video_quality: VideoQuality::P720,
            download_video_enabled: false,
            download_folder: String::new(),
        }
    }
}

/// Storage/cache settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageSettings {
    /// old `maxSongCacheSize` (Int, default `-1` = unlimited; MB in the old UI list). Android
    /// ExoPlayer cache only; unused by the legacy JVM player.
    pub max_song_cache_size_mb: i64,
}

impl Default for StorageSettings {
    fn default() -> Self {
        Self {
            max_song_cache_size_mb: -1,
        }
    }
}

/// Proxy / network / stream transport settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkSettings {
    /// old `using_proxy` (default `false`).
    pub using_proxy: bool,
    /// old `proxy_type` (default `http`).
    pub proxy_type: ProxyType,
    /// old `proxy_host` (default `""`).
    pub proxy_host: String,
    /// old `proxy_port` (default `8000`).
    pub proxy_port: u16,
    /// old `proxy_username` (default `""`).
    pub proxy_username: String,
    /// old `proxy_password` (SECRET; default `""`, stored plaintext for now).
    pub proxy_password: String,
    /// old `direct_stream_enabled` (default `true`; try direct googlevideo before local proxy/HLS).
    pub direct_stream_enabled: bool,
    /// Optional dead/legacy Piped instance override. Old backend had a hardcoded list
    /// ([`LEGACY_PIPED_INSTANCES`]) and an unused `pipeStream` call; there was no DataStore key.
    pub piped_instance: String,
    /// Optional dead/legacy Piped fallback toggle (no old DataStore key; default `false`).
    pub piped_fallback_enabled: bool,
}

impl Default for NetworkSettings {
    fn default() -> Self {
        Self {
            using_proxy: false,
            proxy_type: ProxyType::Http,
            proxy_host: String::new(),
            proxy_port: 8000,
            proxy_username: String::new(),
            proxy_password: String::new(),
            direct_stream_enabled: true,
            piped_instance: String::new(),
            piped_fallback_enabled: false,
        }
    }
}

impl NetworkSettings {
    /// Schemes + host:port for the configured proxy, or `None` when disabled/host blank.
    /// Credentials are kept separately (`proxy_username`/`proxy_password`).
    pub fn proxy_url(&self) -> Option<String> {
        if !self.using_proxy || self.proxy_host.trim().is_empty() {
            return None;
        }
        let scheme = match self.proxy_type {
            ProxyType::Http => "http",
            ProxyType::Socks => "socks5",
        };
        Some(format!(
            "{scheme}://{}:{}",
            self.proxy_host.trim(),
            self.proxy_port
        ))
    }
}

/// Lyrics settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LyricsSettings {
    /// old `lyrics_provider` (default `lrclib`; old `"wavora"` maps to `lrclib`).
    pub provider: LyricsProvider,
    /// old `youtube_subtitle_language`: old default derived from the first two letters of
    /// `language`, else `"en"`; stored as `"en"` here with
    /// [`AppSettings::effective_youtube_subtitle_language`] preserving the derivation.
    pub youtube_subtitle_language: String,
    /// Lyrics translation was removed in the old app (startup purge of `use_ai_translation`,
    /// `translation_language`, etc.; see [`LegacyRemovedSettings`]). Kept disabled/empty as a
    /// forward-compatible extension for the new backend.
    pub translation_enabled: bool,
    /// Target translation language/BCP-47 tag when translation is enabled (default `""`).
    pub translation_language: String,
}

impl Default for LyricsSettings {
    fn default() -> Self {
        Self {
            provider: LyricsProvider::Lrclib,
            youtube_subtitle_language: "en".to_string(),
            translation_enabled: false,
            translation_language: String::new(),
        }
    }
}

/// Legacy removed-feature keys. The old backend purged these from DataStore at startup
/// (`clearRemovedFeaturePreferences`) and deleted the Spotify/AI modules. They are represented
/// here with cleared defaults for import compatibility and future migration; secrets are plain
/// fields like the rest of the settings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LegacyRemovedSettings {
    /// old `sp_dc` (removed Spotify cookie).
    pub sp_dc: String,
    /// old `spotify_lyrics`.
    pub spotify_lyrics: bool,
    /// old `spotify_canvas`.
    pub spotify_canvas: bool,
    /// old `spotify_client_token` (SECRET).
    pub spotify_client_token: String,
    /// old `spotify_personal_token` (SECRET).
    pub spotify_personal_token: String,
    /// old `spotify_client_token_expires` (Long epoch, default `0`).
    pub spotify_client_token_expires: i64,
    /// old `spotify_personal_token_expires` (Long epoch, default `0`).
    pub spotify_personal_token_expires: i64,
    /// old `use_ai_translation`.
    pub use_ai_translation: bool,
    /// old `ai_provider`.
    pub ai_provider: String,
    /// old `ai_gemini_api_key` (SECRET).
    pub ai_gemini_api_key: String,
    /// old `custom_model_id`.
    pub custom_model_id: String,
    /// old `custom_openai_base_url`.
    pub custom_openai_base_url: String,
    /// old `custom_openai_headers`.
    pub custom_openai_headers: String,
    /// old `use_translation_language`.
    pub use_translation_language: bool,
    /// old `translation_language`.
    pub translation_language: String,
    /// old `help_build_lyrics_database`.
    pub help_build_lyrics_database: bool,
    /// old `contributor_name`.
    pub contributor_name: String,
    /// old `contributor_email`.
    pub contributor_email: String,
}

/// Last.fm scrobbling. App API key/secret are build-time config in the old backend (BuildKonfig),
/// not DataStore keys; only the user's username and permanent session key are persisted.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LastFmSettings {
    /// old `scrobble_lastfm_enabled` (default `false`).
    pub enabled: bool,
    /// old `scrobble_lastfm_username` (default `""`).
    pub username: String,
    /// old `scrobble_lastfm_session_key` (SECRET; default `""`). The password is never stored.
    pub session_key: String,
}

impl LastFmSettings {
    pub fn is_configured(&self) -> bool {
        self.enabled && !self.session_key.trim().is_empty()
    }
}

/// ListenBrainz scrobbling.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ListenBrainzSettings {
    /// old `scrobble_listenbrainz_enabled` (default `false`).
    pub enabled: bool,
    /// old `scrobble_listenbrainz_token` (SECRET; default `""`).
    pub token: String,
}

impl ListenBrainzSettings {
    pub fn is_configured(&self) -> bool {
        self.enabled && !self.token.trim().is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScrobblingSettings {
    pub last_fm: LastFmSettings,
    pub listen_brainz: ListenBrainzSettings,
}

/// Discord Rich Presence settings. On desktop the old backend used local Discord IPC (no token);
/// `token` is the mobile/Kizzy token transport key kept for parity.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscordSettings {
    /// old `rich_presence` (default `false`).
    pub rich_presence_enabled: bool,
    /// old `discord_token` (SECRET; default `""`; mobile/WebSocket transport only).
    pub token: String,
    /// old `discord_rpc_button_one_label` (default `Listen on Aira`).
    pub button_one_label: String,
    /// old `discord_rpc_button_one_enabled` (default `true`).
    pub button_one_enabled: bool,
    /// old `discord_rpc_button_one_url` (default `https://music.youtube.com/watch?v={videoId}`).
    pub button_one_url: String,
    /// old `discord_rpc_button_two_label` (default `Visit Aira`).
    pub button_two_label: String,
    /// old `discord_rpc_button_two_enabled` (default `true`).
    pub button_two_enabled: bool,
    /// old `discord_rpc_button_two_url` (default `https://github.com/Nicoap/Aira`).
    pub button_two_url: String,
    /// old `discord_rpc_small_image_url` (default `""` = bundled app logo asset).
    pub small_image_url: String,
    /// old `discord_rpc_paused_small_image_url` (default `""`).
    pub paused_small_image_url: String,
}

impl Default for DiscordSettings {
    fn default() -> Self {
        Self {
            rich_presence_enabled: false,
            token: String::new(),
            button_one_label: "Listen on Aira".to_string(),
            button_one_enabled: true,
            button_one_url: "https://music.youtube.com/watch?v={videoId}".to_string(),
            button_two_label: "Visit Aira".to_string(),
            button_two_enabled: true,
            button_two_url: "https://github.com/Nicoap/Aira".to_string(),
            small_image_url: String::new(),
            paused_small_image_url: String::new(),
        }
    }
}

impl DiscordSettings {
    pub fn active_buttons(&self) -> Vec<(&str, String)> {
        let mut out = Vec::new();
        if self.button_one_enabled
            && !self.button_one_label.trim().is_empty()
            && !self.button_one_url.trim().is_empty()
        {
            out.push((self.button_one_label.trim(), self.button_one_url.clone()));
        }
        if self.button_two_enabled
            && !self.button_two_label.trim().is_empty()
            && !self.button_two_url.trim().is_empty()
        {
            out.push((self.button_two_label.trim(), self.button_two_url.clone()));
        }
        out
    }
}

/// Login/session state and cached account profile values.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountSettings {
    /// old `logged_in` (default `false`).
    pub logged_in: bool,
    /// old `cookie` (SECRET; YouTube Cookie header incl. SAPISID; default `""`).
    pub cookie: String,
    /// old `page_id` (Google account page id / `X-Goog-Pageid`; default `""`).
    pub page_id: String,
    /// old `data_sync_id` (default `""`).
    pub data_sync_id: String,
    /// old `visitor_data` (default `""`).
    pub visitor_data: String,
    /// old `tidal_client_id` (remote-config cached; default `""`).
    pub tidal_client_id: String,
    /// old `tidal_client_secret` (SECRET; remote-config cached; default `""`).
    pub tidal_client_secret: String,
    /// Old generic DataStore string `AccountName` (display cache; default `""`).
    pub account_name: String,
    /// Old generic DataStore string `AccountThumbUrl` (display cache; default `""`).
    pub account_thumb_url: String,
    /// old `should_show_log_in_required_alert` (default `true`).
    pub should_show_log_in_required_alert: bool,
}

impl Default for AccountSettings {
    fn default() -> Self {
        Self {
            logged_in: false,
            cookie: String::new(),
            page_id: String::new(),
            data_sync_id: String::new(),
            visitor_data: String::new(),
            tidal_client_id: String::new(),
            tidal_client_secret: String::new(),
            account_name: String::new(),
            account_thumb_url: String::new(),
            should_show_log_in_required_alert: true,
        }
    }
}

impl AccountSettings {
    pub fn has_session(&self) -> bool {
        self.logged_in && !self.cookie.trim().is_empty()
    }
}

/// Manual backup + auto-backup settings. Old desktop auto-backup was Android-only; keys existed
/// in shared DataStore/settings UI.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackupSettings {
    /// old `backup_downloaded` (default `false`; Android auto-backup includes downloads; desktop
    /// `backupNative` ignored it).
    pub backup_downloaded: bool,
    /// old `auto_backup_enabled` (default `false`).
    pub auto_backup_enabled: bool,
    /// old `auto_backup_frequency` (default `daily`).
    pub auto_backup_frequency: AutoBackupFrequency,
    /// old `auto_backup_max_files` (Int, default `5`).
    pub auto_backup_max_files: u32,
    /// old `auto_backup_last_time` (Long epoch millis; default `0`).
    pub auto_backup_last_time_ms: u64,
}

impl Default for BackupSettings {
    fn default() -> Self {
        Self {
            backup_downloaded: false,
            auto_backup_enabled: false,
            auto_backup_frequency: AutoBackupFrequency::Daily,
            auto_backup_max_files: 5,
            auto_backup_last_time_ms: 0,
        }
    }
}

/// Update checks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateSettings {
    /// old `auto_check_for_updates` (default `true`).
    pub auto_check_for_updates: bool,
    /// old `update_channel` (default `github_release`).
    pub channel: UpdateChannel,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self {
            auto_check_for_updates: true,
            channel: UpdateChannel::GitHubRelease,
        }
    }
}

/// Main-window geometry. Old backend stored this in `java.util.prefs.Preferences` node
/// `Aira/MainWindow` (`width`/`height` floats, `x`/`y` ints with `-1` = unset, `maximized` bool).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowStateSettings {
    /// default `1280.0` dp.
    pub width: f64,
    /// default `780.0` dp.
    pub height: f64,
    /// Default `None` (old sentinel `-1`). Restored only when on a connected screen.
    pub x: Option<i32>,
    /// Default `None` (old sentinel `-1`).
    pub y: Option<i32>,
    /// default `false`.
    pub maximized: bool,
}

impl Default for WindowStateSettings {
    fn default() -> Self {
        Self {
            width: 1280.0,
            height: 780.0,
            x: None,
            y: None,
            maximized: false,
        }
    }
}

/// Dynamic Island visualizer sensitivity bounds and per-frequency band codes
/// (master multiplier and independent band multipliers are multiplicative, 0.2x..3.0x).
pub const ISLAND_SENSITIVITY_MIN: f32 = 0.2;
pub const ISLAND_SENSITIVITY_MAX: f32 = 3.0;
pub const ISLAND_SENSITIVITY_DEFAULT: f32 = 1.0;
pub const ISLAND_SENSITIVITY_BAND_COUNT: usize = 5;
pub const ISLAND_SENSITIVITY_BAND_CODES: [&str; ISLAND_SENSITIVITY_BAND_COUNT] =
    ["bass", "low_mid", "mid", "high_mid", "treble"];

/// Heal non-finite values and clamp a visualizer sensitivity multiplier to 0.2..=3.0.
pub fn clamp_island_sensitivity(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(ISLAND_SENSITIVITY_MIN, ISLAND_SENSITIVITY_MAX)
    } else {
        ISLAND_SENSITIVITY_DEFAULT
    }
}

/// Mini-player / dynamic-island state. Old backend kept `isOpen` in memory only; geometry/theme
/// keys were in `Aira/MiniPlayer` prefs and DataStore.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MiniPlayerSettings {
    /// Old `MiniPlayerManager.isOpen` (in-memory, default `false`). Persisted here as a requested
    /// convenience; may be left out of saved state if the new client keeps it runtime-only.
    pub open: bool,
    /// old Java Preferences `Aira/MiniPlayer:islandExpandOnHover` (default `true`).
    pub island_expand_on_hover: bool,
    #[serde(default)]
    pub island_hide_fullscreen: bool,
    /// old `mini_player_theme_enabled` (default `false`).
    pub theme_enabled: bool,
    /// old `mini_player_background_color` (default `auto`).
    pub background_color: String,
    /// old `mini_player_accent_color` (default `auto`).
    pub accent_color: String,
    /// Dynamic Island bottom-edge visualizer style: `liquid` (default; smooth ferrofluid
    /// spectral equalizer, low frequencies left -> high frequencies right), `channels` (preserved
    /// left/right channel Stereo style), `mountain`, `mirror`, `wave` or `breathe`. All six
    /// deform only the island's lower silhouette edge using real Aira audio. The previous
    /// default `stereo` migrates to `liquid`; legacy `bars` / `pulse` / `off` values migrate to
    /// `wave`; unknown values fall back to `liquid` (see
    /// `aira_ui::visualizer::VisualizerStyle::from_code`).
    pub island_visualizer_style: String,
    /// Global Dynamic Island visualizer sensitivity multiplier (`0.2..=3.0`, default `1.0`).
    /// Scales overall real-audio response independently of the per-frequency band multipliers.
    pub island_visualizer_sensitivity: f32,
    /// Independent per-frequency sensitivity multipliers in band order
    /// `bass` (20-120 Hz), `low_mid` (120-400 Hz), `mid` (400-1.2 kHz),
    /// `high_mid` (1.2-4 kHz), `treble` (4-16 kHz), each `0.2..=3.0`, default `1.0`.
    /// Effective spectrum gain for a band = `master * band_multiplier`.
    pub island_visualizer_band_sensitivity: [f32; ISLAND_SENSITIVITY_BAND_COUNT],
    /// Frequency band currently selected in the Settings frequency dropdown (`bass` default).
    pub island_visualizer_sensitivity_band: String,
}

impl Default for MiniPlayerSettings {
    fn default() -> Self {
        Self {
            open: false,
            island_expand_on_hover: true,
            island_hide_fullscreen: false,
            theme_enabled: false,
            background_color: "auto".to_string(),
            accent_color: "auto".to_string(),
            island_visualizer_style: "liquid".to_string(),
            island_visualizer_sensitivity: ISLAND_SENSITIVITY_DEFAULT,
            island_visualizer_band_sensitivity: [ISLAND_SENSITIVITY_DEFAULT;
                ISLAND_SENSITIVITY_BAND_COUNT],
            island_visualizer_sensitivity_band: "bass".to_string(),
        }
    }
}

impl MiniPlayerSettings {
    /// Heal/clamp the master and five band sensitivity values and validate the selected band
    /// code. Returns true when anything changed.
    pub fn clamp_island_visualizer_sensitivity_in_place(&mut self) -> bool {
        let before = (
            self.island_visualizer_sensitivity,
            self.island_visualizer_band_sensitivity,
            self.island_visualizer_sensitivity_band.clone(),
        );
        self.island_visualizer_sensitivity =
            clamp_island_sensitivity(self.island_visualizer_sensitivity);
        self.island_visualizer_band_sensitivity = self
            .island_visualizer_band_sensitivity
            .map(clamp_island_sensitivity);
        if !ISLAND_SENSITIVITY_BAND_CODES
            .contains(&self.island_visualizer_sensitivity_band.as_str())
        {
            self.island_visualizer_sensitivity_band = "bass".to_string();
        }
        before
            != (
                self.island_visualizer_sensitivity,
                self.island_visualizer_band_sensitivity,
                self.island_visualizer_sensitivity_band.clone(),
            )
    }

    /// Reset the master and all five frequency-band multipliers to 1.0 (band selection kept).
    pub fn reset_island_visualizer_sensitivity(&mut self) {
        self.island_visualizer_sensitivity = ISLAND_SENSITIVITY_DEFAULT;
        self.island_visualizer_band_sensitivity =
            [ISLAND_SENSITIVITY_DEFAULT; ISLAND_SENSITIVITY_BAND_COUNT];
    }

    /// Selected frequency band index (unknown codes fall back to 0 = bass).
    pub fn island_sensitivity_band_index(&self) -> usize {
        ISLAND_SENSITIVITY_BAND_CODES
            .iter()
            .position(|code| *code == self.island_visualizer_sensitivity_band.as_str())
            .unwrap_or(0)
    }
}

/// Desktop shell settings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopSettings {
    pub window: WindowStateSettings,
    pub mini_player: MiniPlayerSettings,
    /// old `launch_at_startup` (default `false`; synced to OS Run key / LaunchAgent / XDG autostart).
    pub launch_at_startup: bool,
    /// old `silent_startup` (default `false`; adds `--silent` to autostart entry).
    pub silent_startup: bool,
}

/// Privacy / network-identifying behavior toggles.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrivacySettings {
    /// old `local_tracking_enabled` (default `true`; local listening history/analytics only).
    pub local_tracking_enabled: bool,
    /// old `send_back_to_google` (default `true`; sends YouTube videostats playback/watch-time
    /// beacons while signed in with a browser cookie). Persisted value is honoured once
    /// `send_back_to_google_configured` is true.
    pub send_back_to_google: bool,
    /// True after the user explicitly toggled the control in this build. Older configs
    /// persisted a forced `false` while the toggle was inert; treating those as unconfigured
    /// enables tracking by default for signed-in cookie accounts while still respecting a
    /// later explicit turn-off.
    pub send_back_to_google_configured: bool,
}

impl PrivacySettings {
    /// Effective playback-tracking preference (default on until explicitly turned off).
    pub fn send_back_to_google_enabled(&self) -> bool {
        if self.send_back_to_google_configured {
            self.send_back_to_google
        } else {
            true
        }
    }
}

impl Default for PrivacySettings {
    fn default() -> Self {
        Self {
            local_tracking_enabled: true,
            send_back_to_google: true,
            send_back_to_google_configured: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Root settings
// ---------------------------------------------------------------------------

/// Complete typed mirror of the old Kotlin DataStore settings, stored as JSON under
/// `settings_json` (see module docs).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub general: GeneralSettings,
    pub appearance: AppearanceSettings,
    pub content: ContentSettings,
    pub playback: PlaybackSettings,
    pub equalizer: EqualizerSettings,
    pub sponsor_block: SponsorBlockSettings,
    pub downloads: DownloadsSettings,
    pub storage: StorageSettings,
    pub network: NetworkSettings,
    pub lyrics: LyricsSettings,
    pub scrobbling: ScrobblingSettings,
    pub discord: DiscordSettings,
    pub account: AccountSettings,
    pub backup: BackupSettings,
    pub updates: UpdateSettings,
    pub desktop: DesktopSettings,
    pub privacy: PrivacySettings,
    pub legacy_removed: LegacyRemovedSettings,
}

/// Outcome of [`AppSettings::load_with_recovery`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingsLoadStatus {
    /// No settings row has been stored yet.
    Missing,
    /// Stored JSON parsed cleanly.
    Loaded,
    /// Stored JSON needed repair; valid fields were kept and the original was backed up.
    Salvaged {
        backup_key: String,
        dropped_fields: Vec<String>,
    },
    /// Stored JSON could not be parsed/salvaged; defaults are in use and must not be
    /// auto-persisted so the original row stays intact.
    Corrupt {
        backup_key: Option<String>,
        error: String,
    },
}

/// Result of loading settings with corrupt-data preservation.
#[derive(Clone, Debug)]
pub struct SettingsLoadResult {
    pub settings: AppSettings,
    pub status: SettingsLoadStatus,
}

impl SettingsLoadResult {
    /// Whether the loaded value may be saved back safely. Only unrecoverable corruption is
    /// blocked; a successful salvage already has its raw original backed up.
    pub fn can_persist(&self) -> bool {
        !matches!(self.status, SettingsLoadStatus::Corrupt { .. })
    }

    /// User-facing warning when recovery or corruption was involved.
    pub fn warning(&self) -> Option<String> {
        match &self.status {
            SettingsLoadStatus::Salvaged {
                backup_key,
                dropped_fields,
            } => {
                if dropped_fields.is_empty() {
                    Some(format!(
                        "Settings data was repaired; the original was preserved as {backup_key}"
                    ))
                } else {
                    Some(format!(
                        "Settings data was partially corrupt; invalid fields were reset ({}) and the original was preserved as {backup_key}",
                        dropped_fields.join(", ")
                    ))
                }
            }
            SettingsLoadStatus::Corrupt { backup_key, error } => {
                let preserved = backup_key
                    .as_deref()
                    .map(|key| format!("original preserved as {key}"))
                    .unwrap_or_else(|| "original row left untouched".to_string());
                Some(format!(
                    "Settings JSON is corrupt ({error}); defaults are in use, {preserved}"
                ))
            }
            SettingsLoadStatus::Missing | SettingsLoadStatus::Loaded => None,
        }
    }

    pub fn backup_key(&self) -> Option<&str> {
        match &self.status {
            SettingsLoadStatus::Salvaged { backup_key, .. } => Some(backup_key),
            SettingsLoadStatus::Corrupt { backup_key, .. } => backup_key.as_deref(),
            _ => None,
        }
    }
}

fn collect_salvage_leaves(
    template: &serde_json::Value,
    raw: &serde_json::Value,
    path: &mut Vec<String>,
    out: &mut Vec<(Vec<String>, serde_json::Value)>,
) {
    let (serde_json::Value::Object(template_obj), serde_json::Value::Object(raw_obj)) =
        (template, raw)
    else {
        return;
    };
    for (key, raw_value) in raw_obj {
        let Some(template_value) = template_obj.get(key) else {
            continue; // unknown field: serde ignores it as well
        };
        path.push(key.clone());
        if template_value.is_object() && raw_value.is_object() {
            collect_salvage_leaves(template_value, raw_value, path, out);
        } else {
            out.push((path.clone(), raw_value.clone()));
        }
        path.pop();
    }
}

fn json_parent_mut<'a>(
    value: &'a mut serde_json::Value,
    path: &[String],
) -> Option<&'a mut serde_json::Map<String, serde_json::Value>> {
    let (last, parents) = path.split_last()?;
    let mut current = value;
    for segment in parents {
        current = current.as_object_mut()?.get_mut(segment)?;
    }
    let map = current.as_object_mut()?;
    map.contains_key(last).then_some(map)
}

impl AppSettings {
    /// SQLite key in the `settings` table (`settings_json`).
    pub const STORE_KEY: &'static str = SETTINGS_JSON_KEY;

    /// Loads settings from the store. Missing key or invalid JSON falls back to defaults; valid
    /// JSON is parsed leniently (missing fields/enum aliases) and clamped.
    ///
    /// This read-only helper never modifies stored data. Startup should call
    /// [`Self::load_with_recovery`] so corrupt JSON is backed up and valid fields are salvaged.
    pub fn load(store: &crate::Store) -> Self {
        Self::load_checked(store).ok().flatten().unwrap_or_default()
    }

    /// Loads settings while preserving corrupt data and salvaging every valid field it can.
    ///
    /// * missing row -> defaults (`Missing`)
    /// * valid row -> parsed settings (`Loaded`)
    /// * valid JSON with invalid field(s) -> valid leaves are kept, invalid ones fall back to
    ///   defaults, the original raw row is copied to `settings_json.corrupt.<ts>` and the healed
    ///   value may be persisted (`Salvaged`)
    /// * malformed JSON (or a non-object root / failed backup) -> defaults (`Corrupt`) with the
    ///   original raw row left untouched and copied to a backup key when possible; callers must
    ///   not overwrite `settings_json` based on this result (`can_persist() == false`)
    pub fn load_with_recovery(store: &crate::Store) -> SettingsLoadResult {
        let Some(raw) = store.get_setting(Self::STORE_KEY) else {
            return SettingsLoadResult {
                settings: Self::default(),
                status: SettingsLoadStatus::Missing,
            };
        };
        match Self::from_json(&raw) {
            Ok(settings) => SettingsLoadResult {
                settings,
                status: SettingsLoadStatus::Loaded,
            },
            Err(strict_err) => {
                // Back up the exact raw text before any caller can rewrite the row.
                let backup = store.backup_corrupt_setting(Self::STORE_KEY, &raw);
                let backup_key = backup.as_ref().ok().cloned();
                match Self::salvage_from_json(&raw) {
                    Ok((settings, dropped_fields)) => {
                        if let Some(backup_key) = backup_key {
                            SettingsLoadResult {
                                settings,
                                status: SettingsLoadStatus::Salvaged {
                                    backup_key,
                                    dropped_fields,
                                },
                            }
                        } else {
                            let backup_err =
                                backup.err().map(|e| format!("{e:#}")).unwrap_or_default();
                            SettingsLoadResult {
                                settings: Self::default(),
                                status: SettingsLoadStatus::Corrupt {
                                    backup_key: None,
                                    error: format!(
                                        "{strict_err:#}; could not preserve corrupt settings ({backup_err})"
                                    ),
                                },
                            }
                        }
                    }
                    Err(salvage_err) => SettingsLoadResult {
                        settings: Self::default(),
                        status: SettingsLoadStatus::Corrupt {
                            backup_key,
                            error: format!("{strict_err:#}; salvage failed: {salvage_err:#}"),
                        },
                    },
                }
            }
        }
    }

    /// Like [`Self::load`], but distinguishes "not stored yet" (`Ok(None)`) from corrupt JSON
    /// (`Err`).
    pub fn load_checked(store: &crate::Store) -> anyhow::Result<Option<Self>> {
        match store.get_setting(Self::STORE_KEY) {
            None => Ok(None),
            Some(raw) => {
                let settings = Self::from_json(&raw)
                    .map_err(|e| anyhow::anyhow!("invalid {SETTINGS_JSON_KEY}: {e}"))?;
                Ok(Some(settings))
            }
        }
    }

    /// Parses and normalizes a settings JSON string.
    pub fn from_json(raw: &str) -> anyhow::Result<Self> {
        let mut settings: Self = serde_json::from_str(raw)?;
        settings.content.migrate_legacy_likes_sync_mode();
        settings.clamp_in_place();
        Ok(settings)
    }

    /// Salvages valid leaf fields from a settings JSON document that failed strict
    /// deserialization (for example one broken numeric/boolean field). Unknown keys are ignored
    /// and invalid values are dropped back to their defaults.
    fn salvage_from_json(raw: &str) -> anyhow::Result<(Self, Vec<String>)> {
        let raw_value: serde_json::Value = serde_json::from_str(raw)?;
        if !raw_value.is_object() {
            anyhow::bail!("settings JSON root is not an object");
        }
        let template = serde_json::to_value(Self::default())?;
        let mut candidate = template.clone();
        let mut leaves = Vec::new();
        collect_salvage_leaves(&template, &raw_value, &mut Vec::new(), &mut leaves);
        let mut dropped_fields = Vec::new();
        for (path, value) in leaves {
            let Some(key) = path.last().cloned() else {
                continue;
            };
            let old = {
                let Some(parent) = json_parent_mut(&mut candidate, &path) else {
                    continue;
                };
                let old = parent.get(&key).cloned();
                parent.insert(key.clone(), value);
                old
            };
            if serde_json::from_value::<Self>(candidate.clone()).is_err() {
                if let Some(old) = old {
                    if let Some(parent) = json_parent_mut(&mut candidate, &path) {
                        parent.insert(key, old);
                    }
                }
                dropped_fields.push(path.join("."));
            }
        }
        let mut settings: Self = serde_json::from_value(candidate)?;
        settings.content.migrate_legacy_likes_sync_mode();
        settings.clamp_in_place();
        Ok((settings, dropped_fields))
    }

    /// Serializes to compact JSON after normalizing ranges. Secrets are serialized in plain text
    /// until the credential store lands.
    pub fn to_json(&self) -> anyhow::Result<String> {
        let mut normalized = self.clone();
        normalized.clamp_in_place();
        Ok(serde_json::to_string(&normalized)?)
    }

    /// Persists the whole struct as JSON in a single `settings_json` row.
    ///
    /// If the existing row is corrupt, it is copied to a `settings_json.corrupt.<timestamp>`
    /// backup row before being replaced; if that backup fails, the save is aborted so the only
    /// copy of the corrupt data is never destroyed. Use [`Self::load_with_recovery`] at startup
    /// and do not call `save` with defaults when recovery reports unrecoverable corruption.
    pub fn save(&self, store: &crate::Store) -> anyhow::Result<()> {
        if let Some(existing) = store.get_setting(Self::STORE_KEY) {
            if Self::from_json(&existing).is_err() {
                store.backup_corrupt_setting(Self::STORE_KEY, &existing)?;
            }
        }
        let json = self.to_json()?;
        store.set_setting(Self::STORE_KEY, &json)
    }

    /// Loads and replaces the current struct in place; returns `true` if a stored entry existed.
    pub fn reload_into(&mut self, store: &crate::Store) -> bool {
        match Self::load_checked(store) {
            Ok(Some(loaded)) => {
                *self = loaded;
                true
            }
            Ok(None) => false,
            Err(_) => false,
        }
    }

    /// Applies the write-time clamps from the old backend and heals non-finite values.
    pub fn clamp_in_place(&mut self) {
        self.playback.player_volume = clamp_unit(self.playback.player_volume, 1.0);
        if !self.playback.playback_speed.is_finite() || self.playback.playback_speed <= 0.0 {
            self.playback.playback_speed = 1.0;
        }
        self.playback.media_preload_count = self.playback.media_preload_count.min(5);
        self.playback.remix_effects = normalize_remix_effect_ids(&self.playback.remix_effects);
        self.equalizer.clamp_in_place();
        self.appearance.clamp_background_in_place();
        self.appearance.sanitize_theme_studio_in_place();
        self.desktop
            .mini_player
            .clamp_island_visualizer_sensitivity_in_place();

        if !self.desktop.window.width.is_finite() || self.desktop.window.width <= 0.0 {
            self.desktop.window.width = WindowStateSettings::default().width;
        }
        if !self.desktop.window.height.is_finite() || self.desktop.window.height <= 0.0 {
            self.desktop.window.height = WindowStateSettings::default().height;
        }
        // Old prefs used -1 as "unset" for x/y.
        if self.desktop.window.x == Some(-1) {
            self.desktop.window.x = None;
        }
        if self.desktop.window.y == Some(-1) {
            self.desktop.window.y = None;
        }
    }

    /// Old `doneOpenAppTime()` marked onboarding complete by setting `open_app_time = 31`.
    pub fn complete_onboarding(&mut self) {
        self.general.open_app_time = ONBOARDING_DONE_OPEN_COUNT;
    }

    pub fn onboarding_complete(&self) -> bool {
        self.general.open_app_time >= ONBOARDING_DONE_OPEN_COUNT
    }

    /// Old `increment open_app_time` (`openApp()` in DataStore).
    pub fn note_app_opened(&mut self) {
        self.general.open_app_time = self.general.open_app_time.saturating_add(1);
    }

    /// Old effective YouTube subtitle default: first two chars of selected language, else `en`,
    /// unless the user explicitly set `youtube_subtitle_language`.
    pub fn effective_youtube_subtitle_language(&self) -> String {
        let configured = self.lyrics.youtube_subtitle_language.trim();
        if !configured.is_empty() {
            return configured.to_string();
        }
        let lang = self.content.language.trim();
        if lang.len() >= 2 {
            lang[..2].to_string()
        } else {
            "en".to_string()
        }
    }

    /// Old startup rule: detect OS locale, match its primary language against the supported
    /// language list, fall back to the first supported code (`en-US`). The Rust core currently
    /// stores `en-US` by default; callers can use this helper with `sys-locale`/env when wiring UI.
    pub fn suggested_language_for_locale(locale_tag: &str) -> &'static str {
        let primary = locale_tag
            .split(['-', '_'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if !primary.is_empty() {
            for code in SUPPORTED_LANGUAGE_CODES {
                if code
                    .split(['-', '_'])
                    .next()
                    .unwrap_or("")
                    .eq_ignore_ascii_case(&primary)
                {
                    return code;
                }
            }
        }
        SUPPORTED_LANGUAGE_CODES[0]
    }

    /// Capture the full user's theme, including the custom mini-player/island theme.
    pub fn capture_theme_default(&self) -> ThemeDefaultSnapshot {
        let mut snapshot = self.appearance.capture_theme_default();
        snapshot.mini_player_theme_enabled = self.desktop.mini_player.theme_enabled;
        snapshot.mini_player_background_color = self.desktop.mini_player.background_color.clone();
        snapshot.mini_player_accent_color = self.desktop.mini_player.accent_color.clone();
        snapshot
    }

    /// Restore the full user's theme snapshot including the custom mini-player/island theme.
    pub fn restore_theme_default(&mut self, snapshot: &ThemeDefaultSnapshot) {
        self.appearance.restore_theme_default(snapshot);
        self.desktop.mini_player.theme_enabled = snapshot.mini_player_theme_enabled;
        self.desktop.mini_player.background_color =
            sanitize_optional_theme_color(&snapshot.mini_player_background_color);
        self.desktop.mini_player.accent_color =
            sanitize_optional_theme_color(&snapshot.mini_player_accent_color);
    }

    /// Restore a pending bound-source default snapshot (including mini-player theme).
    pub fn restore_theme_binding_default_if_any(&mut self) -> bool {
        if let Some(snapshot) = self.appearance.theme_binding_default.take() {
            self.restore_theme_default(&snapshot);
            true
        } else {
            false
        }
    }

    /// Old `resetThemeToDefaults()`: removes/resets theme keys (and mini-player theme keys,
    /// leaving window geometry, island hover mode and other appearance toggles intact).
    pub fn reset_theme_to_defaults(&mut self) {
        let defaults = AppearanceSettings::default();
        self.appearance.theme_mode = defaults.theme_mode;
        self.appearance.primary_color = defaults.primary_color;
        self.appearance.background_color = defaults.background_color;
        self.appearance.surface_color = defaults.surface_color;
        self.appearance.text_color = defaults.text_color;
        self.appearance.secondary_text_color = defaults.secondary_text_color;
        self.appearance.custom_palette = defaults.custom_palette;
        self.appearance.background_image = defaults.background_image;
        self.appearance.background_brightness = defaults.background_brightness;
        self.appearance.background_blur = defaults.background_blur;
        self.appearance.background_opacity = defaults.background_opacity;
        self.appearance.background_fit = defaults.background_fit;
        self.appearance.background_scale = defaults.background_scale;
        self.appearance.background_offset_x = defaults.background_offset_x;
        self.appearance.background_offset_y = defaults.background_offset_y;
        self.appearance.background_mirror_x = defaults.background_mirror_x;
        self.appearance.background_mirror_y = defaults.background_mirror_y;
        // The saved wallpaper library survives "Reset theme"; only the active selection is
        // cleared so the app returns to the solid theme background.
        self.appearance.active_wallpaper_id.clear();
        self.appearance.navigation_rail_opacity = defaults.navigation_rail_opacity;
        self.appearance.mini_player_bar_opacity = defaults.mini_player_bar_opacity;
        self.appearance.now_playing_pane_opacity = defaults.now_playing_pane_opacity;
        self.appearance.chips_opacity = defaults.chips_opacity;
        self.appearance.cards_opacity = defaults.cards_opacity;
        self.appearance.dialogs_opacity = defaults.dialogs_opacity;
        self.appearance.panels_opacity = defaults.panels_opacity;
        self.appearance.theme_overrides.clear();
        self.appearance.theme_active_preset = defaults.theme_active_preset;
        // User-saved custom presets and built-in overrides survive "Reset theme": only the
        // active draft returns to default Graphite.
        self.desktop.mini_player.theme_enabled = false;
        self.desktop.mini_player.background_color = "auto".to_string();
        self.desktop.mini_player.accent_color = "auto".to_string();
        self.desktop
            .mini_player
            .reset_island_visualizer_sensitivity();
        self.desktop.mini_player.island_visualizer_sensitivity_band = "bass".to_string();
    }

    /// Old `clearRemovedFeaturePreferences()`: resets removed Spotify/AI/translation/contributor
    /// keys (kept cleared here so callers can apply the same migration on load).
    pub fn clear_removed_feature_preferences(&mut self) {
        self.legacy_removed = LegacyRemovedSettings::default();
    }

    pub fn is_dark_theme(&self) -> bool {
        matches!(self.appearance.theme_mode, ThemeMode::Dark)
    }

    pub fn is_light_theme(&self) -> bool {
        matches!(self.appearance.theme_mode, ThemeMode::Light)
    }

    pub fn lastfm(&self) -> &LastFmSettings {
        &self.scrobbling.last_fm
    }

    pub fn listenbrainz(&self) -> &ListenBrainzSettings {
        &self.scrobbling.listen_brainz
    }

    pub fn sponsorblock_enabled_categories(&self) -> Vec<&'static str> {
        self.sponsor_block.categories.enabled_categories()
    }
}

fn clamp_eq_gain(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(EQUALIZER_GAIN_MIN_DB, EQUALIZER_GAIN_MAX_DB)
    } else {
        0.0
    }
}

fn clamp_unit(value: f32, fallback: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        fallback
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (crate::Store, std::path::PathBuf) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("aira-settings-test-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db = dir.join("settings.sqlite");
        let store = crate::Store::open(&db).expect("open temp store");
        (store, dir)
    }

    #[test]
    fn defaults_match_old_datastore() {
        let s = AppSettings::default();
        assert_eq!(s.general.app_version, "");
        assert_eq!(s.general.open_app_time, 0);
        assert!(!s.onboarding_complete());

        assert_eq!(s.appearance.theme_mode, ThemeMode::Dark);
        assert_eq!(s.appearance.primary_color, "#FDC5E2");
        assert_eq!(s.appearance.background_color, "#0F0E27");
        assert_eq!(s.appearance.surface_color, "#06050F");
        assert_eq!(s.appearance.text_color, "#F2F2F2");
        assert_eq!(s.appearance.secondary_text_color, "auto");
        assert_eq!(s.appearance.custom_palette, "");
        assert!(!s.appearance.liquid_glass);
        assert!(s.appearance.translucent_bottom_bar);

        assert_eq!(s.content.language, "en-US");
        assert_eq!(s.content.location, "VN");
        assert_eq!(s.content.chart_key, "ZZ");
        assert_eq!(s.content.home_limit, 5);
        assert!(s.content.home_genre_chip_titles.is_empty());
        assert_eq!(
            s.content.local_playlist_filter,
            LocalPlaylistFilter::OlderFirst
        );
        assert!(!s.content.keep_youtube_playlist_offline);
        // Safety deviation from the old default (`false`): local likes are combined with
        // YouTube liked songs until the user explicitly opts into replacing them in Settings.
        assert!(s.content.combine_local_and_youtube_liked);
        assert!(!s.content.combine_local_and_youtube_liked_configured);
        assert!(s.content.explicit_content_enabled);

        assert_eq!(s.playback.audio_quality, AudioQuality::High);
        assert_eq!(s.playback.audio_quality.itag(), 774);
        assert_eq!(
            s.playback.audio_quality.legacy_label(),
            "High - 256kps (YT Premium)"
        );
        assert_eq!(s.playback.video_quality, VideoQuality::P720);
        assert_eq!(s.playback.video_quality.itag(), 136);
        assert_eq!(s.playback.player_volume, 1.0);
        assert_eq!(s.playback.playback_speed, 1.0);
        assert_eq!(s.playback.pitch_semitones, 0);
        assert!(s.playback.remix_effects.is_empty());
        assert!(!s.playback.normalize_volume);
        assert!(!s.playback.skip_silent);
        assert!(!s.playback.crossfade_enabled);
        assert_eq!(s.playback.crossfade_duration_ms, 5000);
        assert!(!s.playback.automix_enabled);
        assert!(!s.playback.is_automix());
        assert_eq!(s.playback.effective_crossfade_duration_ms(), 5000);
        assert!(s.playback.crossfade_dj_mode);
        assert_eq!(s.playback.media_preload_count, 2);
        assert_eq!(s.playback.effective_media_preload_count(), 2);
        assert_eq!(s.playback.sleep_timer_minutes, 0);
        assert_eq!(s.playback.sleep_timer_deadline_epoch, None);
        assert!(!s.playback.sleep_timer_end_of_track);
        assert!(s.playback.save_state_of_playback);
        assert!(s.playback.save_recent_song_and_queue);
        assert!(!s.playback.shuffle);
        assert_eq!(s.playback.repeat_mode, RepeatMode::Off);
        assert_eq!(s.playback.recent_song_media_id, "");
        assert_eq!(s.playback.recent_song_position_ms, 0);
        assert_eq!(s.playback.playlist_from_saved, "");
        assert!(!s.playback.endless_queue);
        assert!(!s.playback.watch_video_instead_of_playing_audio);
        assert!(!s.playback.ignore_audio_focus_loss);
        assert!(!s.playback.kill_service_on_exit);
        assert!(!s.playback.keep_service_alive);

        assert!(!s.equalizer.enabled);
        assert_eq!(s.equalizer.preamp, 0.0);
        assert_eq!(s.equalizer.band_amps, [0.0; 10]);
        assert_eq!(s.equalizer.preset_name, "");
        assert_eq!(s.equalizer.custom1_preamp, 0.0);
        assert_eq!(s.equalizer.custom1_band_amps, [0.0; 10]);
        assert_eq!(s.equalizer.custom2_preamp, 0.0);
        assert_eq!(s.equalizer.custom2_band_amps, [0.0; 10]);
        assert_eq!(EQUALIZER_PRESETS.len(), 10);

        assert!(s.sponsor_block.enabled);
        assert!(s.sponsor_block.categories.enabled_categories().is_empty());

        assert_eq!(s.downloads.audio_quality, AudioQuality::High);
        assert_eq!(s.downloads.video_quality, VideoQuality::P720);
        assert!(!s.downloads.download_video_enabled);
        assert_eq!(s.downloads.download_folder, "");

        assert_eq!(s.storage.max_song_cache_size_mb, -1);

        assert!(!s.network.using_proxy);
        assert_eq!(s.network.proxy_type, ProxyType::Http);
        assert_eq!(s.network.proxy_host, "");
        assert_eq!(s.network.proxy_port, 8000);
        assert_eq!(s.network.proxy_username, "");
        assert_eq!(s.network.proxy_password, "");
        assert!(s.network.direct_stream_enabled);
        assert_eq!(s.network.piped_instance, "");
        assert!(!s.network.piped_fallback_enabled);
        assert_eq!(s.network.proxy_url(), None);

        assert_eq!(s.lyrics.provider, LyricsProvider::Lrclib);
        assert_eq!(s.lyrics.youtube_subtitle_language, "en");
        assert!(!s.lyrics.translation_enabled);
        assert_eq!(s.lyrics.translation_language, "");

        assert_eq!(s.scrobbling, ScrobblingSettings::default());
        assert!(!s.scrobbling.last_fm.enabled);
        assert_eq!(s.scrobbling.last_fm.username, "");
        assert_eq!(s.scrobbling.last_fm.session_key, "");
        assert!(!s.scrobbling.last_fm.is_configured());
        assert!(!s.scrobbling.listen_brainz.enabled);
        assert_eq!(s.scrobbling.listen_brainz.token, "");
        assert!(!s.scrobbling.listen_brainz.is_configured());

        assert!(!s.discord.rich_presence_enabled);
        assert_eq!(s.discord.token, "");
        assert_eq!(s.discord.button_one_label, "Listen on Aira");
        assert!(s.discord.button_one_enabled);
        assert_eq!(
            s.discord.button_one_url,
            "https://music.youtube.com/watch?v={videoId}"
        );
        assert_eq!(s.discord.button_two_label, "Visit Aira");
        assert!(s.discord.button_two_enabled);
        assert_eq!(s.discord.button_two_url, "https://github.com/Nicoap/Aira");
        assert_eq!(s.discord.small_image_url, "");
        assert_eq!(s.discord.paused_small_image_url, "");
        assert_eq!(s.discord.active_buttons().len(), 2);

        assert!(!s.account.logged_in);
        assert_eq!(s.account.cookie, "");
        assert_eq!(s.account.page_id, "");
        assert_eq!(s.account.data_sync_id, "");
        assert_eq!(s.account.visitor_data, "");
        assert_eq!(s.account.tidal_client_id, "");
        assert_eq!(s.account.tidal_client_secret, "");
        assert_eq!(s.account.account_name, "");
        assert_eq!(s.account.account_thumb_url, "");
        assert!(s.account.should_show_log_in_required_alert);
        assert!(!s.account.has_session());

        assert!(!s.backup.backup_downloaded);
        assert!(!s.backup.auto_backup_enabled);
        assert_eq!(s.backup.auto_backup_frequency, AutoBackupFrequency::Daily);
        assert_eq!(s.backup.auto_backup_max_files, 5);
        assert_eq!(s.backup.auto_backup_last_time_ms, 0);

        assert!(s.updates.auto_check_for_updates);
        assert_eq!(s.updates.channel, UpdateChannel::GitHubRelease);
        assert_eq!(s.updates.channel.as_str(), "github_release");

        assert_eq!(s.desktop.window.width, 1280.0);
        assert_eq!(s.desktop.window.height, 780.0);
        assert_eq!(s.desktop.window.x, None);
        assert_eq!(s.desktop.window.y, None);
        assert!(!s.desktop.window.maximized);
        assert!(!s.desktop.mini_player.open);
        assert!(s.desktop.mini_player.island_expand_on_hover);
        assert_eq!(s.desktop.mini_player.island_visualizer_style, "liquid");
        assert!(!s.desktop.mini_player.theme_enabled);
        assert_eq!(s.desktop.mini_player.background_color, "auto");
        assert_eq!(s.desktop.mini_player.accent_color, "auto");
        assert!(!s.desktop.launch_at_startup);
        assert!(!s.desktop.silent_startup);

        assert!(s.privacy.local_tracking_enabled);
        assert!(s.privacy.send_back_to_google);
        assert!(!s.privacy.send_back_to_google_configured);
        assert!(s.privacy.send_back_to_google_enabled());
        assert_eq!(s.legacy_removed, LegacyRemovedSettings::default());
    }

    #[test]
    fn legacy_send_back_false_defaults_enabled_until_explicitly_disabled() {
        let legacy: PrivacySettings =
            serde_json::from_str(r#"{"send_back_to_google":false}"#).unwrap();
        assert!(!legacy.send_back_to_google);
        assert!(!legacy.send_back_to_google_configured);
        assert!(legacy.send_back_to_google_enabled());

        let explicit_off: PrivacySettings = serde_json::from_str(
            r#"{"send_back_to_google":false,"send_back_to_google_configured":true}"#,
        )
        .unwrap();
        assert!(!explicit_off.send_back_to_google_enabled());

        let explicit_on: PrivacySettings = serde_json::from_str(
            r#"{"send_back_to_google":true,"send_back_to_google_configured":true}"#,
        )
        .unwrap();
        assert!(explicit_on.send_back_to_google_enabled());
        assert!(PrivacySettings::default().send_back_to_google_enabled());
    }

    #[test]
    fn serde_roundtrip_and_partial_defaults() {
        let mut original = AppSettings::default();
        original.appearance.theme_mode = ThemeMode::Light;
        original.appearance.primary_color = "#112233".into();
        original.appearance.liquid_glass = true;
        original.content.language = "de-DE".into();
        original.content.location = "DE".into();
        original.content.home_genre_chip_titles = vec!["Rock, Pop".into(), "Jazz".into()];
        original.playback.audio_quality = AudioQuality::Medium;
        original.playback.crossfade_enabled = true;
        original.playback.set_crossfade_duration_ms(0);
        assert!(original.playback.automix_enabled);
        assert!(original.playback.is_automix());
        original.playback.media_preload_count = 5;
        original.playback.repeat_mode = RepeatMode::One;
        original.playback.player_volume = 0.42;
        original.playback.sleep_timer_minutes = 30;
        original.playback.sleep_timer_deadline_epoch = Some(1_900_000_000);
        original.playback.sleep_timer_end_of_track = true;
        original.equalizer.enabled = true;
        assert!(original.equalizer.apply_preset("Bass Boost"));
        original.sponsor_block.categories.set("sponsor", true);
        original
            .sponsor_block
            .categories
            .set("music_offtopic", true);
        original.downloads.audio_quality = AudioQuality::Low;
        original.downloads.download_video_enabled = true;
        original.downloads.download_folder = "D:/Music".into();
        original.network.using_proxy = true;
        original.network.proxy_type = ProxyType::Socks;
        original.network.proxy_host = "127.0.0.1".into();
        original.network.proxy_port = 1080;
        original.network.proxy_username = "u".into();
        original.network.proxy_password = "p".into();
        assert_eq!(
            original.network.proxy_url().as_deref(),
            Some("socks5://127.0.0.1:1080")
        );
        original.lyrics.provider = LyricsProvider::BetterLyrics;
        original.lyrics.youtube_subtitle_language = "de".into();
        original.lyrics.translation_enabled = true;
        original.lyrics.translation_language = "en".into();
        original.scrobbling.last_fm.enabled = true;
        original.scrobbling.last_fm.username = "user".into();
        original.scrobbling.last_fm.session_key = "session".into();
        original.scrobbling.listen_brainz.enabled = true;
        original.scrobbling.listen_brainz.token = "token".into();
        original.discord.rich_presence_enabled = true;
        original.discord.button_one_label = "Play".into();
        original.account.logged_in = true;
        original.account.cookie = "SAPISID=abc".into();
        original.account.page_id = "123".into();
        original.backup.auto_backup_enabled = true;
        original.backup.auto_backup_frequency = AutoBackupFrequency::Weekly;
        original.backup.auto_backup_max_files = 10;
        original.backup.auto_backup_last_time_ms = 1_700_000_000_000;
        original.updates.channel = UpdateChannel::GitHubFossNightly;
        original.desktop.window.x = Some(100);
        original.desktop.window.y = Some(200);
        original.desktop.window.maximized = true;
        original.desktop.mini_player.island_expand_on_hover = false;
        original.desktop.mini_player.theme_enabled = true;
        original.desktop.mini_player.background_color = "#000000".into();
        original.desktop.launch_at_startup = true;
        original.desktop.silent_startup = true;
        original.privacy.local_tracking_enabled = false;
        original.privacy.send_back_to_google = true;
        original.general.open_app_time = 31;
        assert!(original.onboarding_complete());

        let json = original.to_json().expect("serialize");
        let parsed = AppSettings::from_json(&json).expect("deserialize");
        assert_eq!(parsed, original);

        // Missing fields and missing nested fields fall back to old defaults.
        let partial = AppSettings::from_json(
            r#"{"playback":{"crossfade_enabled":true},"appearance":{"theme_mode":"light"}}"#,
        )
        .expect("partial JSON");
        assert!(partial.playback.crossfade_enabled);
        assert_eq!(partial.playback.crossfade_duration_ms, 5000);
        assert!(partial.playback.crossfade_dj_mode);
        assert_eq!(partial.playback.audio_quality, AudioQuality::High);
        assert_eq!(partial.appearance.theme_mode, ThemeMode::Light);
        assert_eq!(partial.appearance.primary_color, "#FDC5E2");
        assert!(partial.appearance.translucent_bottom_bar);
        assert!(partial.privacy.local_tracking_enabled);
    }

    #[test]
    fn lenient_enums_accept_legacy_aliases_and_fallback() {
        let s = AppSettings::from_json(
            r#"{
                "lyrics": {"provider": "wavora"},
                "playback": {
                    "repeat_mode": "REPEAT_ONE",
                    "audio_quality": "High - 256kps (YT Premium)",
                    "video_quality": "1080p"
                },
                "updates": {"channel": "github"},
                "appearance": {"theme_mode": "neon"},
                "content": {"local_playlist_filter": "weird"}
            }"#,
        )
        .expect("aliases");
        assert_eq!(s.lyrics.provider, LyricsProvider::Lrclib);
        assert_eq!(s.playback.repeat_mode, RepeatMode::One);
        assert_eq!(s.playback.audio_quality, AudioQuality::High);
        assert_eq!(s.playback.video_quality, VideoQuality::P1080);
        assert_eq!(s.updates.channel, UpdateChannel::GitHubRelease);
        // Unknown values fall back to defaults without failing the load.
        assert_eq!(s.appearance.theme_mode, ThemeMode::Dark);
        assert_eq!(
            s.content.local_playlist_filter,
            LocalPlaylistFilter::OlderFirst
        );

        let lyrics = AppSettings::from_json(r#"{"lyrics":{"provider":"better_lyrics"}}"#).unwrap();
        assert_eq!(lyrics.lyrics.provider, LyricsProvider::BetterLyrics);
        let yt = AppSettings::from_json(r#"{"lyrics":{"provider":"youtube"}}"#).unwrap();
        assert_eq!(yt.lyrics.provider, LyricsProvider::YouTube);
        let repeat =
            AppSettings::from_json(r#"{"playback":{"repeat_mode":"REPEAT_ALL"}}"#).unwrap();
        assert_eq!(repeat.playback.repeat_mode, RepeatMode::All);
        let old_audio =
            AppSettings::from_json(r#"{"playback":{"audio_quality":"Medium - 129kps"}}"#).unwrap();
        assert_eq!(old_audio.playback.audio_quality, AudioQuality::Medium);
    }

    #[test]
    fn remix_effects_are_backward_compatible_persisted_and_normalized() {
        // Older settings JSON (pre-remix-fx) without `remix_effects` loads with an empty list.
        let legacy =
            AppSettings::from_json(r#"{"playback":{"playback_speed":0.9,"pitch_semitones":-2}}"#)
                .expect("legacy JSON loads");
        assert!(legacy.playback.remix_effects.is_empty());
        assert_eq!(legacy.playback.playback_speed, 0.9);
        assert_eq!(legacy.playback.pitch_semitones, -2);

        // Enabled effects round-trip through JSON so combinations survive a restart.
        let mut s = AppSettings::default();
        s.playback.remix_effects = vec![
            "slowed".to_string(),
            "reverb".to_string(),
            "8d-audio".to_string(),
        ];
        let parsed = AppSettings::from_json(&s.to_json().expect("save")).expect("parse");
        assert_eq!(
            parsed.playback.remix_effects,
            vec![
                "slowed".to_string(),
                "reverb".to_string(),
                "8d-audio".to_string()
            ]
        );

        // clamp_in_place trims, drops empties/oversized IDs, dedupes and caps the list.
        s.playback.remix_effects = vec![
            " slowed ".to_string(),
            "reverb".to_string(),
            "".to_string(),
            "slowed".to_string(),
            "x".repeat(60),
            "  ".to_string(),
        ];
        let healed = AppSettings::from_json(&s.to_json().expect("save")).expect("parse");
        assert_eq!(
            healed.playback.remix_effects,
            vec!["slowed".to_string(), "reverb".to_string()]
        );
        let many: Vec<String> = (0..60).map(|i| format!("fx-{i}")).collect();
        let capped = normalize_remix_effect_ids(&many);
        assert_eq!(capped.len(), MAX_REMIX_EFFECTS);
        assert_eq!(capped[0], "fx-0");
    }

    #[test]
    fn clamp_heals_ranges_on_load_and_save() {
        let mut s = AppSettings::default();
        s.playback.player_volume = 9.0;
        s.playback.playback_speed = -1.0;
        s.playback.media_preload_count = 99;
        s.equalizer.preamp = -100.0;
        s.equalizer.band_amps[0] = 100.0;
        s.equalizer.custom1_preamp = f32::NAN;
        s.desktop.window.width = -5.0;
        s.desktop.window.x = Some(-1);
        let json = s.to_json().expect("save json");
        let parsed = AppSettings::from_json(&json).expect("parse json");
        assert_eq!(parsed.playback.player_volume, 1.0);
        assert_eq!(parsed.playback.playback_speed, 1.0);
        assert_eq!(parsed.playback.media_preload_count, 5);
        assert_eq!(parsed.equalizer.preamp, -20.0);
        assert_eq!(parsed.equalizer.band_amps[0], 20.0);
        assert_eq!(parsed.equalizer.custom1_preamp, 0.0);
        assert_eq!(parsed.desktop.window.width, 1280.0);
        assert_eq!(parsed.desktop.window.x, None);
    }

    #[test]
    fn equalizer_presets_and_custom_slots() {
        let mut eq = EqualizerSettings::default();
        assert_eq!(EqualizerSettings::preset_names().len(), 10);
        assert!(eq.apply_preset("Bass Boost"));
        assert_eq!(eq.preset_name, "Bass Boost");
        assert_eq!(eq.preamp, -2.0);
        assert_eq!(eq.band_amps[0], 6.0);

        // Editing a curated preset turns it into manual mode.
        eq.set_band_db(0, 3.0);
        assert_eq!(eq.preset_name, "");
        assert_eq!(eq.band_amps[0], 3.0);

        // Save to Custom 1 and continue editing it: edits land in the slot.
        assert!(eq.save_to_custom_slot(1));
        assert_eq!(eq.preset_name, EQUALIZER_CUSTOM_1_NAME);
        eq.set_band_db(0, 9.0);
        eq.set_preamp_db(-5.0);
        assert_eq!(eq.preset_name, EQUALIZER_CUSTOM_1_NAME);
        assert_eq!(eq.custom1_band_amps[0], 9.0);
        assert_eq!(eq.custom1_preamp, -5.0);

        // Custom 2 starts flat and stores its own values.
        assert!(eq.load_custom_slot(2));
        assert_eq!(eq.preset_name, EQUALIZER_CUSTOM_2_NAME);
        assert_eq!(eq.band_amps, [0.0; 10]);
        eq.set_preamp_db(4.0);
        assert_eq!(eq.custom2_preamp, 4.0);

        // Switching back restores Custom 1 values.
        assert!(eq.load_custom_slot(1));
        assert_eq!(eq.preamp, -5.0);
        assert_eq!(eq.band_amps[0], 9.0);
        assert_eq!(eq.custom2_preamp, 4.0);
        assert!(!eq.load_custom_slot(3));

        // Reset resets the active custom slot only.
        eq.reset_to_default();
        assert_eq!(eq.preset_name, EQUALIZER_CUSTOM_1_NAME);
        assert_eq!(eq.band_amps, [0.0; 10]);
        assert_eq!(eq.custom1_band_amps, [0.0; 10]);
        assert_eq!(eq.custom1_preamp, 0.0);
        assert_eq!(eq.custom2_preamp, 4.0);

        // Reset on a curated preset reloads that preset.
        assert!(eq.apply_preset("Rock"));
        eq.set_band_db(1, -15.0);
        assert_eq!(eq.preset_name, "");
        assert!(eq.apply_preset("Rock"));
        eq.reset_to_default();
        assert_eq!(eq.preset_name, "Rock");
        assert_eq!(eq.band_amps[0], 4.0);
    }

    #[test]
    fn sponsorblock_categories_and_helpers() {
        let mut sb = SponsorBlockSettings::default();
        assert!(sb.enabled);
        assert!(sb.categories.enabled_categories().is_empty());
        assert!(sb.categories.set("sponsor", true));
        assert!(sb.categories.set("filler", true));
        assert!(!sb.categories.set("nope", true));
        assert_eq!(
            sb.categories.enabled_categories(),
            vec!["sponsor", "filler"]
        );
        assert!(sb.categories.set("sponsor", false));
        assert_eq!(sb.categories.enabled_categories(), vec!["filler"]);
        sb.categories.set_all(true);
        assert_eq!(sb.categories.enabled_categories().len(), 9);
        sb.categories.set_all(false);
        assert!(sb.categories.enabled_categories().is_empty());
    }

    #[test]
    fn theme_reset_and_legacy_cleanup_and_language_helpers() {
        let mut s = AppSettings::default();
        s.appearance.theme_mode = ThemeMode::Light;
        s.appearance.primary_color = "#000000".into();
        s.appearance.custom_palette = "a|b|c|d|e".into();
        s.appearance.liquid_glass = true;
        s.desktop.mini_player.theme_enabled = true;
        s.desktop.mini_player.background_color = "#111111".into();
        s.desktop.mini_player.island_expand_on_hover = false;
        s.legacy_removed.use_ai_translation = true;
        s.legacy_removed.ai_gemini_api_key = "secret".into();
        s.appearance.liquid_glass = true;

        s.reset_theme_to_defaults();
        assert_eq!(s.appearance.theme_mode, ThemeMode::Dark);
        assert_eq!(s.appearance.primary_color, "#FDC5E2");
        assert_eq!(s.appearance.custom_palette, "");
        // Only theme keys reset; other appearance/desktop preferences survive.
        assert!(s.appearance.liquid_glass);
        assert!(!s.desktop.mini_player.theme_enabled);
        assert_eq!(s.desktop.mini_player.background_color, "auto");
        assert_eq!(s.desktop.mini_player.accent_color, "auto");
        assert!(!s.desktop.mini_player.island_expand_on_hover);

        s.clear_removed_feature_preferences();
        assert_eq!(s.legacy_removed, LegacyRemovedSettings::default());

        assert_eq!(AppSettings::suggested_language_for_locale("de-AT"), "de-DE");
        assert_eq!(AppSettings::suggested_language_for_locale("uk-UA"), "uk-UA");
        // Old matcher compared the primary subtag literally (he != iw), so unmatched -> first code.
        assert_eq!(AppSettings::suggested_language_for_locale("he-IL"), "en-US");
        assert_eq!(AppSettings::suggested_language_for_locale("xx-YY"), "en-US");

        s.content.language = "fr-FR".into();
        s.lyrics.youtube_subtitle_language = String::new();
        assert_eq!(s.effective_youtube_subtitle_language(), "fr");
        s.lyrics.youtube_subtitle_language = "es".into();
        assert_eq!(s.effective_youtube_subtitle_language(), "es");

        s.complete_onboarding();
        assert_eq!(s.general.open_app_time, ONBOARDING_DONE_OPEN_COUNT);
        assert!(s.onboarding_complete());
    }

    #[test]
    fn store_roundtrip_uses_settings_json_key() {
        let (store, dir) = temp_store();
        assert_eq!(AppSettings::load(&store), AppSettings::default());
        assert_eq!(AppSettings::load_checked(&store).unwrap(), None);

        let mut settings = AppSettings::default();
        settings.account.logged_in = true;
        settings.account.cookie = "SAPISID=xyz".into();
        settings.playback.crossfade_enabled = true;
        settings.playback.set_crossfade_duration_ms(0);
        settings.equalizer.enabled = true;
        assert!(settings.equalizer.apply_preset("Podcast"));
        settings.desktop.window.x = Some(10);
        settings.desktop.window.y = Some(20);
        settings.save(&store).expect("save settings");

        let stored = store
            .get_setting(SETTINGS_JSON_KEY)
            .expect("settings_json row exists");
        assert!(stored.contains("\"crossfade_enabled\":true"));
        assert!(stored.contains("\"theme_mode\":\"dark\""));

        let loaded = AppSettings::load(&store);
        assert_eq!(loaded, settings);
        let checked = AppSettings::load_checked(&store).unwrap().expect("present");
        assert_eq!(checked, settings);

        // Corrupt JSON never crashes load(); checked load reports the error.
        store.set_setting(SETTINGS_JSON_KEY, "{ not json").unwrap();
        assert_eq!(AppSettings::load(&store), AppSettings::default());
        assert!(AppSettings::load_checked(&store).is_err());

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_settings_are_backed_up_and_never_clobbered_by_load() {
        let (store, dir) = temp_store();
        let raw = r#"{"playback":{"player_volume":"loud"},"account":{"logged_in":true"#;
        store.set_setting(SETTINGS_JSON_KEY, raw).unwrap();

        let result = AppSettings::load_with_recovery(&store);
        assert_eq!(result.settings, AppSettings::default());
        assert!(!result.can_persist());
        let warning = result.warning().expect("warning surfaced");
        assert!(warning.contains("corrupt"), "warning: {warning}");
        let backup_key = result.backup_key().expect("backup key").to_string();
        assert!(backup_key.starts_with("settings_json.corrupt."));
        // Original active row must still hold the exact corrupt bytes and a backup copy must
        // exist; loading alone never rewrites either row.
        assert_eq!(store.get_setting(SETTINGS_JSON_KEY).as_deref(), Some(raw));
        assert_eq!(store.get_setting(&backup_key).as_deref(), Some(raw));
        let backup_rows = store
            .setting_keys()
            .unwrap()
            .into_iter()
            .filter(|k| k.starts_with("settings_json.corrupt."))
            .count();
        assert_eq!(backup_rows, 1);
        // Repeated loads reuse the identical backup instead of multiplying copies.
        let again = AppSettings::load_with_recovery(&store);
        assert_eq!(again.backup_key(), Some(backup_key.as_str()));
        assert_eq!(
            store
                .setting_keys()
                .unwrap()
                .into_iter()
                .filter(|k| k.starts_with("settings_json.corrupt."))
                .count(),
            1
        );

        // An explicit later save must preserve the corrupt original before overwriting.
        let mut changed = AppSettings::default();
        changed.playback.crossfade_enabled = true;
        changed.save(&store).expect("save after corrupt");
        assert_eq!(store.get_setting(&backup_key).as_deref(), Some(raw));
        let loaded = AppSettings::load_checked(&store)
            .unwrap()
            .expect("valid now");
        assert!(loaded.playback.crossfade_enabled);

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_preserves_corrupt_row_before_overwriting() {
        let (store, dir) = temp_store();
        let raw = "not json at all {{{";
        store.set_setting(SETTINGS_JSON_KEY, raw).unwrap();
        let mut settings = AppSettings::default();
        settings.account.logged_in = true;
        settings.account.cookie = "SAPISID=abc".into();
        settings.save(&store).expect("save");
        let keys = store.setting_keys().unwrap();
        let backup_key = keys
            .into_iter()
            .find(|k| k.starts_with("settings_json.corrupt."))
            .expect("backup key created on save");
        assert_eq!(store.get_setting(&backup_key).as_deref(), Some(raw));
        // The new settings are persisted intact.
        assert_eq!(
            AppSettings::load_checked(&store).unwrap().unwrap(),
            settings
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn island_visualizer_style_defaults_to_liquid_and_persists_round_trip() {
        let settings = AppSettings::default();
        assert_eq!(
            settings.desktop.mini_player.island_visualizer_style,
            "liquid"
        );
        // Older settings JSON without the field keeps the default liquid.
        let legacy: AppSettings =
            serde_json::from_str(r#"{"desktop":{"mini_player":{"island_expand_on_hover":false}}}"#)
                .expect("legacy settings parse");
        assert_eq!(legacy.desktop.mini_player.island_visualizer_style, "liquid");
        // Old persisted default `stereo` stays a valid legacy code at the settings layer and
        // migrates to the new Liquid style in VisualizerStyle::from_code; the preserved channel
        // Stereo style persists as `channels`.
        for style in [
            "liquid", "channels", "stereo", "mountain", "mirror", "wave", "breathe",
        ] {
            let mut s = AppSettings::default();
            s.desktop.mini_player.island_visualizer_style = style.to_string();
            let json = serde_json::to_string(&s).expect("serialize");
            let back: AppSettings = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back.desktop.mini_player.island_visualizer_style, style);
        }
    }

    #[test]
    fn island_visualizer_sensitivity_defaults_persists_clamps_and_resets() {
        let defaults = AppSettings::default();
        assert_eq!(
            defaults.desktop.mini_player.island_visualizer_sensitivity,
            1.0
        );
        assert_eq!(
            defaults
                .desktop
                .mini_player
                .island_visualizer_band_sensitivity,
            [1.0; ISLAND_SENSITIVITY_BAND_COUNT]
        );
        assert_eq!(
            defaults
                .desktop
                .mini_player
                .island_visualizer_sensitivity_band,
            "bass"
        );
        // Older settings JSON without any sensitivity keys keeps defaults for all fields.
        let legacy = AppSettings::from_json(
            r#"{"desktop":{"mini_player":{"island_visualizer_style":"mountain"}}}"#,
        )
        .expect("legacy settings parse");
        assert_eq!(
            legacy.desktop.mini_player.island_visualizer_style,
            "mountain"
        );
        assert_eq!(
            legacy.desktop.mini_player.island_visualizer_sensitivity,
            1.0
        );
        assert_eq!(
            legacy
                .desktop
                .mini_player
                .island_visualizer_band_sensitivity,
            [1.0; 5]
        );

        // Independent master + per-band values survive JSON and store round-trips.
        let mut tuned = AppSettings::default();
        tuned.desktop.mini_player.island_visualizer_sensitivity = 1.75;
        tuned.desktop.mini_player.island_visualizer_band_sensitivity = [2.5, 0.4, 1.2, 0.8, 3.0];
        tuned.desktop.mini_player.island_visualizer_sensitivity_band = "treble".into();
        let json = tuned.to_json().expect("serialize");
        // JSON backups carry the master, five band multipliers and selected band code.
        let value: serde_json::Value = serde_json::from_str(&json).expect("settings JSON");
        assert_eq!(
            value["desktop"]["mini_player"]["island_visualizer_sensitivity"],
            1.75
        );
        assert_eq!(
            value["desktop"]["mini_player"]["island_visualizer_band_sensitivity"]
                .as_array()
                .expect("band array")
                .len(),
            5
        );
        assert_eq!(
            value["desktop"]["mini_player"]["island_visualizer_sensitivity_band"],
            "treble"
        );
        let back = AppSettings::from_json(&json).expect("deserialize");
        assert_eq!(back.desktop.mini_player.island_visualizer_sensitivity, 1.75);
        assert_eq!(
            back.desktop.mini_player.island_visualizer_band_sensitivity,
            [2.5, 0.4, 1.2, 0.8, 3.0]
        );
        assert_eq!(
            back.desktop.mini_player.island_visualizer_sensitivity_band,
            "treble"
        );
        assert_eq!(back.desktop.mini_player.island_sensitivity_band_index(), 4);
        let (store, dir) = temp_store();
        tuned.save(&store).expect("save");
        let loaded = AppSettings::load_checked(&store).unwrap().unwrap();
        assert_eq!(
            loaded
                .desktop
                .mini_player
                .island_visualizer_band_sensitivity,
            [2.5, 0.4, 1.2, 0.8, 3.0]
        );
        assert_eq!(
            loaded
                .desktop
                .mini_player
                .island_visualizer_sensitivity_band,
            "treble"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);

        // Hand-edited out-of-range/non-finite values are healed to 0.2..=3.0 / defaults.
        let mut wild = AppSettings::default();
        wild.desktop.mini_player.island_visualizer_sensitivity = 99.0;
        wild.desktop.mini_player.island_visualizer_band_sensitivity =
            [-2.0, 0.01, f32::NAN, 1.5, f32::INFINITY];
        wild.desktop.mini_player.island_visualizer_sensitivity_band = "nope".into();
        let healed = AppSettings::from_json(&wild.to_json().unwrap()).unwrap();
        assert_eq!(
            healed.desktop.mini_player.island_visualizer_sensitivity,
            3.0
        );
        assert_eq!(
            healed
                .desktop
                .mini_player
                .island_visualizer_band_sensitivity,
            [0.2, 0.2, 1.0, 1.5, 1.0]
        );
        assert_eq!(
            healed
                .desktop
                .mini_player
                .island_visualizer_sensitivity_band,
            "bass"
        );

        // Reset theme restores master + band multipliers and selected band to defaults.
        let mut reset = tuned.clone();
        reset.reset_theme_to_defaults();
        assert_eq!(reset.desktop.mini_player.island_visualizer_sensitivity, 1.0);
        assert_eq!(
            reset.desktop.mini_player.island_visualizer_band_sensitivity,
            [1.0; 5]
        );
        assert_eq!(
            reset.desktop.mini_player.island_visualizer_sensitivity_band,
            "bass"
        );
        // Reset sensitivity helper keeps the selected band code.
        let mut partial = tuned.clone();
        partial
            .desktop
            .mini_player
            .reset_island_visualizer_sensitivity();
        assert_eq!(
            partial.desktop.mini_player.island_visualizer_sensitivity,
            1.0
        );
        assert_eq!(
            partial
                .desktop
                .mini_player
                .island_visualizer_band_sensitivity,
            [1.0; 5]
        );
    }

    #[test]
    fn partially_invalid_settings_salvage_valid_fields_and_back_up_original() {
        let (store, dir) = temp_store();
        let raw = r##"{
            "playback": {"player_volume": 0.42, "media_preload_count": "oops"},
            "appearance": {"primary_color": 123, "liquid_glass": true},
            "account": {"logged_in": true, "cookie": "SAPISID=secret"},
            "desktop": {"mini_player": {"background_color": "#102030", "island_expand_on_hover": false}},
            "scrobbling": {"last_fm": {"username": "listener", "session_key": 7}},
            "unknown_future_section": {"x": 1}
        }"##;
        store.set_setting(SETTINGS_JSON_KEY, raw).unwrap();
        assert!(AppSettings::load_checked(&store).is_err());

        let result = AppSettings::load_with_recovery(&store);
        assert!(result.can_persist(), "salvaged data may be persisted");
        let backup_key = result.backup_key().expect("backup key").to_string();
        assert_eq!(store.get_setting(&backup_key).as_deref(), Some(raw));
        let saved = &result.settings;
        assert_eq!(saved.playback.player_volume, 0.42);
        assert_eq!(saved.playback.media_preload_count, 2);
        assert!(saved.appearance.liquid_glass);
        assert_eq!(saved.appearance.primary_color, "#FDC5E2");
        assert!(saved.account.logged_in);
        assert_eq!(saved.account.cookie, "SAPISID=secret");
        assert_eq!(saved.desktop.mini_player.background_color, "#102030");
        assert!(!saved.desktop.mini_player.island_expand_on_hover);
        assert_eq!(saved.desktop.mini_player.island_visualizer_style, "liquid");
        assert_eq!(saved.scrobbling.last_fm.username, "listener");
        assert_eq!(saved.scrobbling.last_fm.session_key, "");
        let status = match &result.status {
            SettingsLoadStatus::Salvaged { dropped_fields, .. } => dropped_fields.clone(),
            other => panic!("unexpected status: {other:?}"),
        };
        assert!(status.iter().any(|f| f == "playback.media_preload_count"));
        assert!(status.iter().any(|f| f == "appearance.primary_color"));
        assert!(status.iter().any(|f| f == "scrobbling.last_fm.session_key"));
        assert!(!status.iter().any(|f| f.contains("player_volume")));

        // Saving the salvaged value keeps the backup and upgrades the active row to valid JSON.
        result.settings.save(&store).expect("persist salvaged");
        assert_eq!(store.get_setting(&backup_key).as_deref(), Some(raw));
        let reloaded = AppSettings::load_checked(&store).unwrap().unwrap();
        assert_eq!(reloaded, result.settings);
        // Second load no longer sees corruption and creates no new backup.
        let clean = AppSettings::load_with_recovery(&store);
        assert!(clean.warning().is_none());
        assert_eq!(
            store
                .setting_keys()
                .unwrap()
                .into_iter()
                .filter(|k| k.starts_with("settings_json.corrupt."))
                .count(),
            1
        );

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn background_appearance_defaults_clamp_and_roundtrip() {
        let d = AppearanceSettings::default();
        assert_eq!(d.background_image, "");
        assert_eq!(d.background_brightness, 1.0);
        assert_eq!(d.background_blur, 0.0);
        assert_eq!(d.background_opacity, 0.85);
        assert_eq!(d.background_fit, BackgroundFit::Cover);
        assert_eq!(d.background_scale, 1.0);
        assert_eq!(d.background_offset_x, 0.0);
        assert_eq!(d.background_offset_y, 0.0);
        assert!(!d.background_mirror_x);
        assert!(!d.background_mirror_y);

        let mut s = AppSettings::default();
        s.appearance.background_image = "C:/pics/wall.gif".into();
        s.appearance.background_brightness = 9.0;
        s.appearance.background_blur = -5.0;
        s.appearance.background_opacity = f32::NAN;
        s.appearance.background_scale = 9.0;
        s.appearance.background_offset_x = -4.0;
        s.appearance.background_offset_y = f32::NAN;
        let json = s.to_json().unwrap();
        let parsed = AppSettings::from_json(&json).unwrap();
        assert_eq!(parsed.appearance.background_image, "C:/pics/wall.gif");
        assert_eq!(parsed.appearance.background_brightness, 1.75);
        assert_eq!(parsed.appearance.background_blur, 0.0);
        assert_eq!(parsed.appearance.background_opacity, 0.85);
        assert_eq!(parsed.appearance.background_scale, 3.0);
        assert_eq!(parsed.appearance.background_offset_x, -1.0);
        assert_eq!(parsed.appearance.background_offset_y, 0.0);

        // Valid scale/offset values survive a JSON roundtrip.
        let mut tuned = AppSettings::default();
        tuned.appearance.background_scale = 1.75;
        tuned.appearance.background_offset_x = 0.4;
        tuned.appearance.background_offset_y = -0.6;
        tuned.appearance.background_fit = BackgroundFit::Contain;
        tuned.appearance.background_mirror_x = true;
        tuned.appearance.background_mirror_y = true;
        let tuned_json = tuned.to_json().unwrap();
        let tuned_parsed = AppSettings::from_json(&tuned_json).unwrap();
        assert_eq!(tuned_parsed.appearance.background_scale, 1.75);
        assert_eq!(tuned_parsed.appearance.background_offset_x, 0.4);
        assert_eq!(tuned_parsed.appearance.background_offset_y, -0.6);
        assert!(tuned_parsed.appearance.background_mirror_x);
        assert!(tuned_parsed.appearance.background_mirror_y);
        assert_eq!(
            tuned_parsed.appearance.background_fit,
            BackgroundFit::Contain
        );
        tuned.appearance.background_fit = BackgroundFit::Tile;
        let tile_parsed = AppSettings::from_json(&tuned.to_json().unwrap()).unwrap();
        assert_eq!(tile_parsed.appearance.background_fit, BackgroundFit::Tile);
        // Unknown fit values fall back to cover instead of failing settings load.
        let unknown_fit = r##"{"appearance":{"background_fit":"stretch-bad"}}"##;
        assert_eq!(
            AppSettings::from_json(unknown_fit)
                .unwrap()
                .appearance
                .background_fit,
            BackgroundFit::Cover
        );

        // Settings JSON written before these fields existed still loads with defaults.
        let old = r##"{"appearance":{"background_color":"#112233"}}"##;
        let old_parsed = AppSettings::from_json(old).unwrap();
        assert_eq!(old_parsed.appearance.background_color, "#112233");
        assert_eq!(old_parsed.appearance.background_image, "");
        assert_eq!(old_parsed.appearance.background_brightness, 1.0);
        assert_eq!(old_parsed.appearance.background_fit, BackgroundFit::Cover);
        assert_eq!(old_parsed.appearance.background_scale, 1.0);
        assert_eq!(old_parsed.appearance.background_offset_x, 0.0);
        assert_eq!(old_parsed.appearance.background_offset_y, 0.0);
        assert!(!old_parsed.appearance.background_mirror_x);
        assert!(!old_parsed.appearance.background_mirror_y);

        // Reset theme clears the custom background as well.
        let mut reset = parsed.clone();
        reset.appearance.background_scale = 2.0;
        reset.appearance.background_offset_x = 0.5;
        reset.appearance.background_offset_y = -0.5;
        reset.appearance.background_fit = BackgroundFit::Tile;
        reset.appearance.background_mirror_x = true;
        reset.appearance.background_mirror_y = true;
        reset.reset_theme_to_defaults();
        assert_eq!(reset.appearance.background_image, "");
        assert_eq!(reset.appearance.background_opacity, 0.85);
        assert_eq!(reset.appearance.background_fit, BackgroundFit::Cover);
        assert_eq!(reset.appearance.background_scale, 1.0);
        assert_eq!(reset.appearance.background_offset_x, 0.0);
        assert_eq!(reset.appearance.background_offset_y, 0.0);
        assert!(!reset.appearance.background_mirror_x);
        assert!(!reset.appearance.background_mirror_y);
    }

    #[test]
    fn background_slider_mapping_covers_all_controls_and_rejects_invalid() {
        let mut a = AppearanceSettings::default();
        assert!(a.apply_background_slider("scale", 0.0));
        assert_eq!(a.background_scale, 0.5);
        assert!(a.apply_background_slider("scale", 1.0));
        assert_eq!(a.background_scale, 3.0);
        assert!(a.apply_background_slider("scale", 0.5));
        assert_eq!(a.background_scale, 1.75);

        assert!(a.apply_background_slider("offset-x", 0.0));
        assert_eq!(a.background_offset_x, -1.0);
        assert!(a.apply_background_slider("offset-x", 0.5));
        assert_eq!(a.background_offset_x, 0.0);
        assert!(a.apply_background_slider("offset-x", 1.0));
        assert_eq!(a.background_offset_x, 1.0);

        assert!(a.apply_background_slider("offset-y", 0.25));
        assert_eq!(a.background_offset_y, -0.5);
        assert!(a.apply_background_slider("offset-y", 0.75));
        assert_eq!(a.background_offset_y, 0.5);

        // Existing controls keep their mapping through the shared model helper.
        assert!(a.apply_background_slider("brightness", 0.5));
        assert_eq!(a.background_brightness, 1.0);
        assert!(a.apply_background_slider("blur", 0.25));
        assert_eq!(a.background_blur, 10.0);
        assert!(a.apply_background_slider("opacity", 0.5));
        assert_eq!(a.background_opacity, 0.5);
        // Opacity spans 0-100%: 0 hides the wallpaper completely.
        assert!(a.apply_background_slider("opacity", 0.0));
        assert_eq!(a.background_opacity, 0.0);

        // Out-of-range normalized values clamp; NaN/infinity and unknown fields are ignored.
        assert!(a.apply_background_slider("scale", 7.0));
        assert_eq!(a.background_scale, 3.0);
        assert!(!a.apply_background_slider("scale", f32::NAN));
        assert!(!a.apply_background_slider("offset-x", f32::INFINITY));
        assert!(!a.apply_background_slider("unknown", 0.5));
        assert_eq!(a.background_scale, 3.0);
    }

    #[test]
    fn panel_opacity_defaults_clamp_slide_roundtrip_reset_and_old_json() {
        let d = AppearanceSettings::default();
        assert_eq!(d.navigation_rail_opacity, 1.0);
        assert_eq!(d.mini_player_bar_opacity, 1.0);
        assert_eq!(d.now_playing_pane_opacity, 1.0);

        // Settings JSON written before the panel opacity fields existed keeps 100% panels.
        let old = r##"{"appearance":{"background_color":"#112233"}}"##;
        let old_parsed = AppSettings::from_json(old).unwrap();
        assert_eq!(old_parsed.appearance.navigation_rail_opacity, 1.0);
        assert_eq!(old_parsed.appearance.mini_player_bar_opacity, 1.0);
        assert_eq!(old_parsed.appearance.now_playing_pane_opacity, 1.0);

        // Slider mapping: normalized 0 -> 0%, 1 -> 100%, 0.5 -> 50%.
        let mut a = AppearanceSettings::default();
        assert!(a.apply_panel_opacity_slider("navigation-rail", 0.0));
        assert_eq!(a.navigation_rail_opacity, PANEL_OPACITY_MIN);
        assert!(a.apply_panel_opacity_slider("mini-player-bar", 1.0));
        assert_eq!(a.mini_player_bar_opacity, 1.0);
        assert!(a.apply_panel_opacity_slider("now-playing-pane", 0.5));
        assert!((a.now_playing_pane_opacity - 0.5).abs() < 1e-6);
        // Out-of-range values clamp; non-finite and unknown controls are rejected.
        assert!(a.apply_panel_opacity_slider("navigation-rail", 7.0));
        assert_eq!(a.navigation_rail_opacity, 1.0);
        assert!(a.apply_panel_opacity_slider("mini-player-bar", -3.0));
        assert_eq!(a.mini_player_bar_opacity, PANEL_OPACITY_MIN);
        assert!(!a.apply_panel_opacity_slider("mini-player-bar", f32::NAN));
        assert!(!a.apply_panel_opacity_slider("now-playing-pane", f32::INFINITY));
        assert!(!a.apply_panel_opacity_slider("unknown", 0.5));

        // Hand-edited JSON values heal to the supported 0%..100% range.
        let mut s = AppSettings::default();
        s.appearance.navigation_rail_opacity = -0.5;
        s.appearance.mini_player_bar_opacity = 9.0;
        s.appearance.now_playing_pane_opacity = f32::NAN;
        let json = s.to_json().unwrap();
        let parsed = AppSettings::from_json(&json).unwrap();
        assert_eq!(parsed.appearance.navigation_rail_opacity, PANEL_OPACITY_MIN);
        assert_eq!(parsed.appearance.mini_player_bar_opacity, 1.0);
        assert_eq!(parsed.appearance.now_playing_pane_opacity, 1.0);

        // Tuned values survive a JSON roundtrip and theme reset restores 100%.
        let mut tuned = AppSettings::default();
        tuned.appearance.navigation_rail_opacity = 0.42;
        tuned.appearance.mini_player_bar_opacity = 0.58;
        tuned.appearance.now_playing_pane_opacity = 0.76;
        let round = AppSettings::from_json(&tuned.to_json().unwrap()).unwrap();
        assert!((round.appearance.navigation_rail_opacity - 0.42).abs() < 1e-6);
        assert!((round.appearance.mini_player_bar_opacity - 0.58).abs() < 1e-6);
        assert!((round.appearance.now_playing_pane_opacity - 0.76).abs() < 1e-6);
        let mut reset = round.clone();
        reset.reset_theme_to_defaults();
        assert_eq!(reset.appearance.navigation_rail_opacity, 1.0);
        assert_eq!(reset.appearance.mini_player_bar_opacity, 1.0);
        assert_eq!(reset.appearance.now_playing_pane_opacity, 1.0);

        // Persisted store roundtrip keeps the tuned panel opacities.
        let (store, dir) = temp_store();
        tuned.save(&store).expect("save");
        let loaded = AppSettings::load_checked(&store).unwrap().unwrap();
        assert!((loaded.appearance.navigation_rail_opacity - 0.42).abs() < 1e-6);
        assert!((loaded.appearance.mini_player_bar_opacity - 0.58).abs() < 1e-6);
        assert!((loaded.appearance.now_playing_pane_opacity - 0.76).abs() < 1e-6);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn language_and_content_country_persist_across_save_load() {
        let (store, dir) = temp_store();
        let mut s = AppSettings::default();
        s.content.language = "ru-RU".into();
        s.content.location = "RU".into();
        s.save(&store).expect("save");
        let loaded = AppSettings::load_checked(&store).unwrap().unwrap();
        assert_eq!(loaded.content.language, "ru-RU");
        assert_eq!(loaded.content.location, "RU");
        // Switching back to English persists too (catalog rebuild relies on this value).
        s.content.language = "en-US".into();
        s.content.location = "US".into();
        s.save(&store).expect("save");
        let loaded = AppSettings::load_checked(&store).unwrap().unwrap();
        assert_eq!(loaded.content.language, "en-US");
        assert_eq!(loaded.content.location, "US");
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_likes_mode_migrates_and_explicit_combine_choice_persists() {
        let (store, dir) = temp_store();
        // Settings written before the Settings row existed stored the legacy default `false`
        // without any explicit choice marker.
        let legacy = r#"{"content":{"combine_local_and_youtube_liked":false}}"#;
        store.set_setting(SETTINGS_JSON_KEY, legacy).unwrap();
        let loaded = AppSettings::load_checked(&store).unwrap().unwrap();
        assert!(
            loaded.content.combine_local_and_youtube_liked,
            "legacy false without UI choice must migrate to preserve local likes"
        );
        assert!(!loaded.content.combine_local_and_youtube_liked_configured);

        // Explicitly turning the setting off in Settings persists and is honored on reload.
        let mut chosen = loaded.clone();
        chosen.content.set_combine_local_and_youtube_liked(false);
        chosen.save(&store).unwrap();
        let reloaded = AppSettings::load_checked(&store).unwrap().unwrap();
        assert!(!reloaded.content.combine_local_and_youtube_liked);
        assert!(reloaded.content.combine_local_and_youtube_liked_configured);

        // Explicitly turning it back on also round-trips.
        let mut back_on = reloaded.clone();
        back_on.content.set_combine_local_and_youtube_liked(true);
        back_on.save(&store).unwrap();
        let reloaded_on = AppSettings::load_checked(&store).unwrap().unwrap();
        assert!(reloaded_on.content.combine_local_and_youtube_liked);
        assert!(
            reloaded_on
                .content
                .combine_local_and_youtube_liked_configured
        );

        // Missing field entirely (older JSON) also migrates to combining.
        let missing = r#"{"content":{"language":"ru-RU"}}"#;
        let parsed = AppSettings::from_json(missing).unwrap();
        assert!(parsed.content.combine_local_and_youtube_liked);

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn theme_studio_presets_overrides_opacities_roundtrip_and_sanitize() {
        let mut settings = AppSettings::default();
        let a = &mut settings.appearance;
        assert_eq!(a.theme_active_preset, "builtin:graphite");
        a.apply_panel_opacity_slider("chips", 0.0);
        a.apply_panel_opacity_slider("cards", 0.5);
        a.apply_panel_opacity_slider("dialogs", 1.0);
        a.apply_panel_opacity_slider("panels", 0.25);
        assert!((a.chips_opacity - 0.0).abs() < 1e-6);
        assert!((a.cards_opacity - 0.5).abs() < 1e-6);
        assert!((a.dialogs_opacity - 1.0).abs() < 1e-6);
        assert!((a.panels_opacity - 0.25).abs() < 1e-6);
        assert!(a.apply_panel_opacity_slider("navigation-rail", f32::NAN) == false);
        assert!(a.apply_panel_opacity_slider("unknown", 0.5) == false);

        a.theme_overrides
            .insert("surface_container_high".into(), "#112233".into());
        a.theme_overrides
            .insert("background".into(), "#FF0000".into());
        a.theme_overrides.insert("bogus".into(), "#445566".into());
        a.theme_overrides.insert("outline".into(), "nope".into());
        let mut preset = CustomThemePreset {
            id: "custom-1".into(),
            name: "  My Ocean  ".into(),
            background_color: "#0b1d2a".into(),
            primary_color: "bad".into(),
            ..CustomThemePreset::default()
        };
        preset.overrides.insert("surface".into(), "#000000".into());
        preset.opacities.mini_player_bar_opacity = -0.05;
        let mut override_entry = ThemeOverride {
            base: "nord".into(),
            primary_color: "#ffcc00".into(),
            ..ThemeOverride::default()
        };
        override_entry.opacities.now_playing_pane_opacity = 9.0;
        a.theme_presets = vec![preset.clone(), preset];
        a.theme_builtin_overrides = vec![override_entry];
        a.theme_active_preset = "custom:custom-1".into();

        settings.clamp_in_place();
        let a = &settings.appearance;
        // Unknown / core / invalid overrides are dropped and HEX is canonicalised.
        assert_eq!(a.theme_overrides.len(), 1);
        assert_eq!(
            a.theme_overrides
                .get("surface_container_high")
                .map(String::as_str),
            Some("#112233")
        );
        // Duplicate preset ids collapse; colours and opacities are repaired.
        assert_eq!(a.theme_presets.len(), 1);
        let p = &a.theme_presets[0];
        assert_eq!(p.name, "My Ocean");
        assert_eq!(p.background_color, "#0B1D2A");
        assert_eq!(p.primary_color, "#FDC5E2");
        assert!(p.overrides.is_empty());
        assert!((p.opacities.mini_player_bar_opacity - 0.0).abs() < 1e-6);
        let o = &a.theme_builtin_overrides[0];
        assert_eq!(o.primary_color, "#FFCC00");
        assert!((o.opacities.now_playing_pane_opacity - 1.0).abs() < 1e-6);

        // JSON round-trip preserves presets, override and opacity state; older JSON defaults.
        let json = settings.to_json().unwrap();
        let mut back = AppSettings::from_json(&json).unwrap();
        back.clamp_in_place();
        assert_eq!(
            back.appearance.theme_presets,
            settings.appearance.theme_presets
        );
        assert_eq!(
            back.appearance.theme_builtin_overrides,
            settings.appearance.theme_builtin_overrides
        );
        assert_eq!(back.appearance.theme_active_preset, "custom:custom-1");
        assert_eq!(back.appearance.opacities(), settings.appearance.opacities());
        let legacy =
            AppSettings::from_json(r#"{"appearance":{"navigation_rail_opacity":0.5}}"#).unwrap();
        assert_eq!(legacy.appearance.theme_active_preset, "builtin:graphite");
        assert!(legacy.appearance.theme_presets.is_empty());
        assert_eq!(legacy.appearance.chips_opacity, 1.0);

        // Broken active pointer falls back to Graphite.
        let mut broken = settings.clone();
        broken.appearance.theme_active_preset = "custom:missing".into();
        broken.clamp_in_place();
        assert_eq!(broken.appearance.theme_active_preset, "builtin:graphite");

        // Reset Theme restores Graphite + opacity defaults but keeps user presets/overrides.
        settings.reset_theme_to_defaults();
        assert_eq!(settings.appearance.theme_active_preset, "builtin:graphite");
        assert!(settings.appearance.theme_overrides.is_empty());
        assert_eq!(settings.appearance.chips_opacity, 1.0);
        assert_eq!(settings.appearance.cards_opacity, 1.0);
        assert_eq!(settings.appearance.theme_presets.len(), 1);
        assert_eq!(settings.appearance.theme_builtin_overrides.len(), 1);
    }

    #[test]
    fn theme_bindings_sanitize_serde_and_default_snapshot_restore() {
        let mut settings = AppSettings::default();
        let a = &mut settings.appearance;
        // Preset selection changes colours, overrides, opacities and the active pointer.
        a.theme_active_preset = "builtin:nord".into();
        a.background_color = "#2E3440".into();
        a.primary_color = "#88C0D0".into();
        a.theme_overrides
            .insert("surface_container_high".into(), "#123456".into());
        a.chips_opacity = 0.4;
        let mut custom = CustomThemePreset {
            id: "ocean".into(),
            name: "Ocean".into(),
            primary_color: "#00AAFF".into(),
            ..CustomThemePreset::default()
        };
        custom.sanitize();
        a.theme_presets.push(custom);
        a.theme_bindings
            .insert("album:MPRE1".into(), "builtin:midnight".into());
        a.theme_bindings
            .insert("playlist:PL1".into(), "custom:ocean".into());
        a.theme_bindings
            .insert("local:9".into(), "builtin:sepia".into());
        a.theme_bindings
            .insert("album:deleted".into(), "custom:gone".into());
        a.theme_bindings
            .insert("artist:nope".into(), "builtin:nord".into());
        a.theme_bindings.insert("".into(), "builtin:nord".into());

        let before = a.capture_theme_default();
        a.theme_binding_default = Some(before.clone());
        settings.clamp_in_place();

        let a = &settings.appearance;
        assert_eq!(a.theme_bindings.len(), 3);
        assert_eq!(
            a.theme_binding_name("album:MPRE1").as_deref(),
            Some("Midnight")
        );
        assert_eq!(
            a.theme_binding_name("playlist:PL1").as_deref(),
            Some("Ocean")
        );
        assert_eq!(a.theme_binding_name("local:9").as_deref(), Some("Sepia"));
        assert_eq!(a.theme_binding_name("album:deleted"), None);
        assert_eq!(
            a.theme_bindings.get("album:MPRE1").map(String::as_str),
            Some("builtin:midnight")
        );

        // JSON round-trip keeps bindings (references to existing presets, not copies) and the
        // default snapshot; older JSON without the fields defaults to no bindings / no snapshot.
        let json = settings.to_json().unwrap();
        let back = AppSettings::from_json(&json).unwrap();
        assert_eq!(back.appearance.theme_bindings, a.theme_bindings);
        assert_eq!(back.appearance.theme_binding_default, Some(before.clone()));
        let legacy =
            AppSettings::from_json(r#"{"appearance":{"theme_active_preset":"builtin:nord"}}"#)
                .unwrap();
        assert!(legacy.appearance.theme_bindings.is_empty());
        assert!(legacy.appearance.theme_binding_default.is_none());

        // Simulate a bound preset replacing the user's theme, then restore the snapshot exactly.
        let mut settings = settings;
        settings.appearance.background_color = "#0A1020".into();
        settings.appearance.primary_color = "#4C8DFF".into();
        settings.appearance.theme_overrides.clear();
        settings.appearance.set_opacities(ThemeOpacities::default());
        settings.appearance.theme_active_preset = "builtin:midnight".into();
        assert!(settings.appearance.theme_binding_default.is_some());
        assert!(settings.appearance.restore_theme_binding_default_if_any());
        assert_eq!(settings.appearance.background_color, "#2E3440");
        assert_eq!(settings.appearance.primary_color, "#88C0D0");
        assert_eq!(settings.appearance.theme_active_preset, "builtin:nord");
        assert_eq!(settings.appearance.chips_opacity, 0.4);
        assert_eq!(
            settings
                .appearance
                .theme_overrides
                .get("surface_container_high")
                .map(String::as_str),
            Some("#123456")
        );
        assert!(settings.appearance.theme_binding_default.is_none());
        assert!(!settings.appearance.restore_theme_binding_default_if_any());
        // Bindings survive restoring the default theme (they stay attached to their sources).
        assert_eq!(settings.appearance.theme_bindings.len(), 3);
    }

    #[test]
    fn bound_wallpaper_restores_previous_selection_or_no_wallpaper() {
        let mut settings = AppSettings::default();
        let plain = settings.capture_theme_default();
        let original = settings.appearance.add_wallpaper(
            "C:/data/bg-1.png".into(),
            "Sunset".into(),
            WallpaperMediaKind::Photo,
        );
        settings.appearance.theme_binding_default = Some(settings.capture_theme_default());
        settings.appearance.add_wallpaper(
            "C:/data/bg-2.gif".into(),
            "Rain".into(),
            WallpaperMediaKind::Gif,
        );
        let mut restored = AppSettings::from_json(&settings.to_json().unwrap()).unwrap();
        assert!(restored.restore_theme_binding_default_if_any());
        assert_eq!(restored.appearance.active_wallpaper_id, original);
        assert_eq!(restored.appearance.background_image, "C:/data/bg-1.png");
        restored.restore_theme_default(&plain);
        assert!(restored.appearance.active_wallpaper_id.is_empty());
        assert!(restored.appearance.background_image.is_empty());
        assert_eq!(restored.appearance.wallpapers.len(), 2);
    }

    #[test]
    fn legacy_single_background_migrates_into_wallpaper_library_without_data_loss() {
        let legacy = r##"{
            "appearance": {
                "background_image": "C:/pics/Sunset.GIF",
                "background_brightness": 1.35,
                "background_blur": 12.0,
                "background_opacity": 0.6,
                "background_fit": "tile",
                "background_scale": 1.9,
                "background_offset_x": -0.4,
                "background_offset_y": 0.7,
                "background_mirror_x": true,
                "background_mirror_y": false
            }
        }"##;
        let mut parsed = AppSettings::from_json(legacy).unwrap();
        let a = &parsed.appearance;
        assert_eq!(a.wallpapers.len(), 1);
        let w = &a.wallpapers[0];
        assert_eq!(a.active_wallpaper_id, w.id);
        assert_eq!(w.name, "Sunset");
        assert_eq!(w.file, "C:/pics/Sunset.GIF");
        assert_eq!(w.media, WallpaperMediaKind::Gif);
        assert_eq!(w.fit, BackgroundFit::Tile);
        assert!((w.scale - 1.9).abs() < 1e-6);
        assert!((w.offset_x + 0.4).abs() < 1e-6);
        assert!((w.offset_y - 0.7).abs() < 1e-6);
        assert!((w.opacity - 0.6).abs() < 1e-6);
        assert!((w.brightness - 1.35).abs() < 1e-6);
        assert!((w.blur - 12.0).abs() < 1e-6);
        assert!(w.mirror_x && !w.mirror_y);
        assert_eq!(a.background_image, "C:/pics/Sunset.GIF");
        assert_eq!(a.background_fit, BackgroundFit::Tile);

        // Migrating again is stable and the JSON roundtrip keeps the library.
        let json = parsed.to_json().unwrap();
        let back = AppSettings::from_json(&json).unwrap();
        assert_eq!(back.appearance.wallpapers, parsed.appearance.wallpapers);
        assert_eq!(
            back.appearance.active_wallpaper_id,
            parsed.appearance.active_wallpaper_id
        );
        parsed.clamp_in_place();
        assert_eq!(parsed.appearance.wallpapers.len(), 1);
    }

    #[test]
    fn wallpaper_library_add_select_rename_edit_delete_and_backup_fields() {
        let mut s = AppSettings::default();
        let a = &mut s.appearance;
        let first = a.add_wallpaper(
            "C:/data/bg-1.png".into(),
            "Sunset".into(),
            WallpaperMediaKind::Photo,
        );
        assert_eq!(first, "wp-1");
        a.apply_background_slider("scale", 1.0); // 3.0
        a.apply_background_slider("offset-x", 1.0); // +1.0
        a.apply_background_slider("opacity", 0.5);
        a.background_mirror_x = true;
        a.commit_background_edits_in_place();
        assert!((a.active_wallpaper().unwrap().scale - 3.0).abs() < 1e-6);
        assert_eq!(a.active_wallpaper().unwrap().offset_x, 1.0);
        assert!(a.active_wallpaper().unwrap().mirror_x);

        let second = a.add_wallpaper(
            "C:/data/bg-2.gif".into(),
            "".into(),
            WallpaperMediaKind::Photo,
        );
        assert_eq!(second, "wp-2");
        let w2 = a.wallpaper(&second).unwrap();
        assert_eq!(
            w2.media,
            WallpaperMediaKind::Gif,
            ".gif is always treated as animated media"
        );
        assert_eq!(w2.name, "bg-2");
        assert_eq!(a.active_wallpaper_id, second);
        // Adding a second wallpaper keeps the legacy fields mirrored from the new active entry.
        assert_eq!(a.background_image, "C:/data/bg-2.gif");

        // Switching back restores the first wallpaper's own framing.
        assert!(a.select_wallpaper(&first));
        assert_eq!(a.background_image, "C:/data/bg-1.png");
        assert!((a.background_scale - 3.0).abs() < 1e-6);
        assert!(a.background_mirror_x);
        assert!(!a.select_wallpaper("missing"));
        assert_eq!(a.active_wallpaper_id, first);

        assert!(a.rename_wallpaper(&first, "  Ocean  "));
        assert_eq!(a.wallpaper(&first).unwrap().name, "Ocean");
        assert!(!a.rename_wallpaper(&first, "   "));

        // Removing the active wallpaper selects the remaining one; removing the last clears it.
        assert!(a.remove_wallpaper(&first));
        assert_eq!(a.active_wallpaper_id, second);
        assert_eq!(a.background_image, "C:/data/bg-2.gif");
        assert!(a.remove_wallpaper(&second));
        assert!(a.wallpapers.is_empty());
        assert_eq!(a.active_wallpaper_id, "");
        assert_eq!(a.background_image, "");
        assert!(!a.remove_wallpaper(&second));

        // Deselecting explicitly keeps the library but returns to theme colours only.
        let id = a.add_wallpaper(
            "C:/data/bg-3.png".into(),
            "Forest".into(),
            WallpaperMediaKind::Photo,
        );
        assert!(a.select_wallpaper(""));
        assert_eq!(a.active_wallpaper_id, "");
        assert_eq!(a.background_image, "");
        assert_eq!(a.wallpapers.len(), 1);
        assert!(a.select_wallpaper(&id));

        // JSON / backup roundtrip keeps wallpapers and the active id.
        let mut restored = AppSettings::from_json(&s.to_json().unwrap()).unwrap();
        assert_eq!(restored.appearance.wallpapers, s.appearance.wallpapers);
        assert_eq!(restored.appearance.active_wallpaper_id, id);
        restored.clamp_in_place();
        assert_eq!(restored.appearance.active_wallpaper_id, id);
    }

    #[test]
    fn theme_preset_and_override_reference_wallpaper_id_and_snapshot() {
        let mut s = AppSettings::default();
        let a = &mut s.appearance;
        let id = a.add_wallpaper(
            "C:/data/bg-1.png".into(),
            "Sunset".into(),
            WallpaperMediaKind::Photo,
        );
        a.apply_background_slider("scale", 1.0);
        a.apply_background_slider("offset-y", 0.25);
        let (wallpaper_id, snapshot, legacy) = a.active_wallpaper_snapshot();
        assert_eq!(wallpaper_id, id);
        let snap = snapshot.clone().unwrap();
        assert!((snap.scale - 3.0).abs() < 1e-6);
        let mut preset = CustomThemePreset {
            id: "custom-1".into(),
            name: "Ocean".into(),
            wallpaper: legacy,
            wallpaper_id,
            wallpaper_settings: snapshot,
            ..CustomThemePreset::default()
        };
        preset.sanitize();
        assert_eq!(preset.wallpaper_id, id);
        assert_eq!(preset.wallpaper_settings.as_ref().unwrap().id, id);
        a.theme_presets = vec![preset.clone()];
        a.theme_builtin_overrides = vec![ThemeOverride {
            base: "nord".into(),
            wallpaper_id: id.clone(),
            wallpaper_settings: Some(snap.clone()),
            ..ThemeOverride::default()
        }];

        // Roundtrip preserves the reference + snapshot.
        let back = AppSettings::from_json(&s.to_json().unwrap()).unwrap();
        let p = back.appearance.find_custom_preset("custom-1").unwrap();
        assert_eq!(p.wallpaper_id, id);
        assert_eq!(p.wallpaper_settings.as_ref().unwrap().scale, snap.scale);
        let ov = back.appearance.find_builtin_override("nord").unwrap();
        assert_eq!(ov.wallpaper_id, id);
        assert!(ov.wallpaper_settings.is_some());

        // Applying a preset whose library entry was deleted restores it from the snapshot.
        let mut restored = s.clone();
        restored.appearance.remove_wallpaper(&id);
        let p = restored
            .appearance
            .find_custom_preset("custom-1")
            .unwrap()
            .clone();
        restored.appearance.apply_theme_wallpaper_reference(
            &p.wallpaper_id,
            p.wallpaper_settings.as_ref(),
            &p.wallpaper,
        );
        let active = restored.appearance.active_wallpaper().unwrap();
        assert_eq!(active.file, "C:/data/bg-1.png");
        assert!((restored.appearance.background_scale - 3.0).abs() < 1e-6);

        // Applying a preset with no wallpaper returns to theme colours only.
        restored
            .appearance
            .apply_theme_wallpaper_reference("", None, "");
        assert_eq!(restored.appearance.active_wallpaper_id, "");
        assert_eq!(restored.appearance.background_image, "");

        // Reset theme keeps the wallpaper library but clears the active selection.
        let mut reset = s.clone();
        reset.reset_theme_to_defaults();
        assert_eq!(reset.appearance.background_image, "");
        assert_eq!(reset.appearance.active_wallpaper_id, "");
        assert_eq!(reset.appearance.wallpapers.len(), 1);
        reset.clamp_in_place();
        assert_eq!(reset.appearance.wallpapers.len(), 1);
        assert_eq!(reset.appearance.background_image, "");
    }
}
