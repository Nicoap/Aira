use std::collections::BTreeMap;

use crate::settings::{CustomThemePreset, ThemeMode};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    pub const fn with_alpha(self, a: u8) -> Self {
        Self { a, ..self }
    }

    pub fn hex(self) -> String {
        format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
    }

    pub fn argb_hex(self) -> String {
        format!("#{:02X}{:02X}{:02X}{:02X}", self.a, self.r, self.g, self.b)
    }

    pub fn luminance(self) -> f32 {
        fn linear(channel: u8) -> f32 {
            let c = channel as f32 / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * linear(self.r) + 0.7152 * linear(self.g) + 0.0722 * linear(self.b)
    }

    /// Converts to HSV with the same convention as the old Kotlin `Color.toHsv()`:
    /// hue in degrees `0..360`, saturation `0..1`, value `0..1`.
    pub fn to_hsv(self) -> (f32, f32, f32) {
        let r = self.r as f32 / 255.0;
        let g = self.g as f32 / 255.0;
        let b = self.b as f32 / 255.0;
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let delta = max - min;
        let h = if delta <= f32::EPSILON {
            0.0
        } else if (max - r).abs() <= f32::EPSILON {
            ((((g - b) / delta) % 6.0) + 6.0) % 6.0 * 60.0
        } else if (max - g).abs() <= f32::EPSILON {
            ((b - r) / delta + 2.0) * 60.0
        } else {
            ((r - g) / delta + 4.0) * 60.0
        };
        let s = if max <= f32::EPSILON {
            0.0
        } else {
            delta / max
        };
        (h.clamp(0.0, 360.0), s.clamp(0.0, 1.0), max.clamp(0.0, 1.0))
    }
}

/// Converts HSV (`h` degrees `0..360`, `s`/`v` `0..1`) to RGB, matching the Kotlin
/// `ColorPickerDialog.hsvToColor` maths.
pub fn hsv_to_rgb(h: f32, s: f32, v: f32) -> Rgba {
    let h = ((h % 360.0) + 360.0) % 360.0;
    let s = s.clamp(0.0, 1.0);
    let v = v.clamp(0.0, 1.0);
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r1, g1, b1) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    let channel = |value: f32| ((value + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    Rgba::new(channel(r1), channel(g1), channel(b1))
}

/// Normalizes user-entered `#RRGGBB` / `RRGGBB` text (trimmed, case-insensitive) into the
/// canonical `#RRGGBB` string persisted by the theme dialog. Returns `None` for "auto"/garbage.
pub fn normalize_hex(raw: &str) -> Option<String> {
    parse_hex(raw).map(Rgba::hex)
}

pub fn parse_hex(raw: &str) -> Option<Rgba> {
    let s = raw.trim();
    let s = s.strip_prefix('#').unwrap_or(s);
    if s.len() != 6 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let n = u32::from_str_radix(s, 16).ok()?;
    Some(Rgba::new(
        ((n >> 16) & 0xFF) as u8,
        ((n >> 8) & 0xFF) as u8,
        (n & 0xFF) as u8,
    ))
}

pub fn parse_theme_color(raw: &str, fallback: Rgba) -> Rgba {
    parse_hex(raw).unwrap_or(fallback)
}

pub fn parse_optional_theme_color(raw: &str) -> Option<Rgba> {
    let s = raw.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("auto") {
        None
    } else {
        parse_hex(s)
    }
}

pub fn lerp_color(a: Rgba, b: Rgba, fraction: f32) -> Rgba {
    fn channel(a: u8, b: u8, f: f32) -> u8 {
        let v = a as f32 + (b as f32 - a as f32) * f;
        v.round().clamp(0.0, 255.0) as u8
    }
    Rgba {
        r: channel(a.r, b.r, fraction),
        g: channel(a.g, b.g, fraction),
        b: channel(a.b, b.b, fraction),
        a: channel(a.a, b.a, fraction),
    }
}

pub fn content_color_for(color: Rgba) -> Rgba {
    if color.luminance() >= 0.179 {
        Rgba::new(0x1B, 0x1B, 0x1F)
    } else {
        Rgba::new(0xFF, 0xFF, 0xFF)
    }
}

pub fn contrast_ratio(a: Rgba, b: Rgba) -> f32 {
    let la = a.luminance();
    let lb = b.luminance();
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

pub fn readable_accent(accent: Rgba, background: Rgba) -> Rgba {
    if contrast_ratio(accent, background) >= 3.0 {
        return accent;
    }
    let toward = if background.luminance() < 0.5 {
        Rgba::new(0xFF, 0xFF, 0xFF)
    } else {
        Rgba::new(0, 0, 0)
    };
    let mut result = accent;
    for _ in 0..10 {
        if contrast_ratio(result, background) >= 3.0 {
            break;
        }
        result = lerp_color(result, toward, 0.15);
    }
    result
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WavoraPalette {
    pub ground: Rgba,
    pub surface1: Rgba,
    pub surface2: Rgba,
    pub hairline: Rgba,
    pub ink: Rgba,
    pub muted: Rgba,
}

impl WavoraPalette {
    pub fn default_palette() -> Self {
        Self {
            ground: Rgba::new(0x0B, 0x0B, 0x0B),
            surface1: Rgba::new(0x13, 0x13, 0x13),
            surface2: Rgba::new(0x1B, 0x1B, 0x1B),
            hairline: Rgba::new(0x26, 0x26, 0x26),
            ink: Rgba::new(0xF2, 0xF2, 0xF2),
            muted: Rgba::new(0x8C, 0x8C, 0x8C),
        }
    }
}

pub fn wavora_palette(background: Rgba, surface: Rgba, text: Rgba) -> WavoraPalette {
    WavoraPalette {
        ground: background,
        surface1: surface,
        surface2: lerp_color(surface, text, 0.10),
        hairline: lerp_color(background, text, 0.16),
        ink: text,
        muted: lerp_color(text, background, 0.28),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemeColors {
    pub primary: Rgba,
    pub on_primary: Rgba,
    pub primary_container: Rgba,
    pub on_primary_container: Rgba,
    pub secondary: Rgba,
    pub on_secondary: Rgba,
    pub secondary_container: Rgba,
    pub on_secondary_container: Rgba,
    pub tertiary: Rgba,
    pub on_tertiary: Rgba,
    pub tertiary_container: Rgba,
    pub on_tertiary_container: Rgba,
    pub error: Rgba,
    pub on_error: Rgba,
    pub error_container: Rgba,
    pub on_error_container: Rgba,
    pub background: Rgba,
    pub on_background: Rgba,
    pub surface: Rgba,
    pub on_surface: Rgba,
    pub surface_variant: Rgba,
    pub on_surface_variant: Rgba,
    pub outline: Rgba,
    pub outline_variant: Rgba,
    pub inverse_surface: Rgba,
    pub inverse_on_surface: Rgba,
    pub inverse_primary: Rgba,
    pub shadow: Rgba,
    pub surface_tint: Rgba,
    pub scrim: Rgba,
    pub surface_dim: Rgba,
    pub surface_bright: Rgba,
    pub surface_container_lowest: Rgba,
    pub surface_container_low: Rgba,
    pub surface_container: Rgba,
    pub surface_container_high: Rgba,
    pub surface_container_highest: Rgba,
}

impl ThemeColors {
    pub fn dark_base() -> Self {
        let primary = Rgba::new(0xFD, 0xC5, 0xE2);
        let background = Rgba::new(0x0F, 0x0E, 0x27);
        let surface = Rgba::new(0x06, 0x05, 0x0F);
        let border = Rgba::new(0x26, 0x26, 0x26);
        let secondary = Rgba::new(0xFF, 0x8F, 0xBF);
        Self {
            primary,
            on_primary: Rgba::new(0xFF, 0xFF, 0xFF),
            primary_container: Rgba::new(0x2D, 0x10, 0x50),
            on_primary_container: Rgba::new(0xDA, 0xE2, 0xFF),
            secondary,
            on_secondary: Rgba::new(0x2A, 0x30, 0x42),
            secondary_container: Rgba::new(0x1A, 0x0B, 0x2E),
            on_secondary_container: Rgba::new(0xDC, 0xE2, 0xF9),
            tertiary: Rgba::new(0xE1, 0xBB, 0xDD),
            on_tertiary: Rgba::new(0x41, 0x27, 0x41),
            tertiary_container: Rgba::new(0x5A, 0x3D, 0x59),
            on_tertiary_container: Rgba::new(0xFE, 0xD7, 0xF9),
            error: Rgba::new(0xFF, 0xB4, 0xAB),
            on_error: Rgba::new(0x69, 0x00, 0x05),
            error_container: Rgba::new(0x93, 0x00, 0x0A),
            on_error_container: Rgba::new(0xFF, 0xDA, 0xD6),
            background,
            on_background: Rgba::new(0xFF, 0xFF, 0xFF),
            surface,
            on_surface: Rgba::new(0xFF, 0xFF, 0xFF),
            surface_variant: border,
            on_surface_variant: Rgba::new(0xB3, 0xB3, 0xB3),
            outline: border,
            outline_variant: border,
            inverse_surface: Rgba::new(0xFF, 0xFF, 0xFF),
            inverse_on_surface: Rgba::new(0x1B, 0x1B, 0x1F),
            inverse_primary: Rgba::new(0x3A, 0x5B, 0xA9),
            shadow: Rgba::new(0, 0, 0),
            surface_tint: secondary,
            scrim: Rgba::new(0, 0, 0),
            surface_dim: background,
            surface_bright: surface,
            surface_container_lowest: background,
            surface_container_low: surface,
            surface_container: surface,
            surface_container_high: surface,
            surface_container_highest: surface,
        }
    }

    pub fn light_base() -> Self {
        let primary = Rgba::new(0xFD, 0xC5, 0xE2);
        let background = Rgba::new(0xF8, 0xF7, 0xFA);
        let surface = background;
        Self {
            primary,
            on_primary: Rgba::new(0xFF, 0xFF, 0xFF),
            primary_container: Rgba::new(0xEB, 0xDD, 0xFF),
            on_primary_container: Rgba::new(0x2D, 0x10, 0x50),
            secondary: Rgba::new(0x00, 0x68, 0x79),
            on_secondary: Rgba::new(0xFF, 0xFF, 0xFF),
            secondary_container: Rgba::new(0xB2, 0xEB, 0xF2),
            on_secondary_container: Rgba::new(0x00, 0x1F, 0x25),
            tertiary: Rgba::new(0x41, 0x27, 0x41),
            on_tertiary: Rgba::new(0xFF, 0xFF, 0xFF),
            tertiary_container: Rgba::new(0xFF, 0xD7, 0xF9),
            on_tertiary_container: Rgba::new(0x2D, 0x10, 0x50),
            error: Rgba::new(0xBA, 0x1A, 0x1A),
            on_error: Rgba::new(0xFF, 0xFF, 0xFF),
            error_container: Rgba::new(0xFF, 0xDA, 0xD6),
            on_error_container: Rgba::new(0x41, 0x00, 0x02),
            background,
            on_background: Rgba::new(0x1B, 0x1B, 0x1F),
            surface,
            on_surface: Rgba::new(0x1B, 0x1B, 0x1F),
            surface_variant: Rgba::new(0xE8, 0xE1, 0xEC),
            on_surface_variant: Rgba::new(0x49, 0x45, 0x4F),
            outline: Rgba::new(0x79, 0x74, 0x7E),
            outline_variant: Rgba::new(0xCA, 0xC4, 0xD0),
            inverse_surface: Rgba::new(0x30, 0x30, 0x36),
            inverse_on_surface: Rgba::new(0xF3, 0xED, 0xF7),
            inverse_primary: Rgba::new(0xFD, 0xC5, 0xE2),
            shadow: Rgba::new(0, 0, 0),
            surface_tint: primary,
            scrim: Rgba::new(0, 0, 0),
            surface_dim: background,
            surface_bright: surface,
            surface_container_lowest: background,
            surface_container_low: surface,
            surface_container: surface,
            surface_container_high: surface,
            surface_container_highest: surface,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Theme {
    pub dark: bool,
    pub colors: ThemeColors,
    pub palette: WavoraPalette,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemeInput {
    pub mode: ThemeMode,
    pub primary: String,
    pub background: String,
    pub surface: String,
    pub text: String,
    pub secondary_text: String,
}

impl Default for ThemeInput {
    fn default() -> Self {
        Self {
            mode: ThemeMode::Dark,
            primary: "#FDC5E2".into(),
            background: "#0F0E27".into(),
            surface: "#06050F".into(),
            text: "#F2F2F2".into(),
            secondary_text: "auto".into(),
        }
    }
}

impl Theme {
    pub fn derive(input: &ThemeInput) -> Self {
        let fallback_background = match input.mode {
            ThemeMode::Light => Rgba::new(0xF8, 0xF7, 0xFA),
            _ => Rgba::new(0x0F, 0x0E, 0x27),
        };
        let background = parse_theme_color(&input.background, fallback_background);
        let dark = background.luminance() < 0.5;
        let primary = readable_accent(
            parse_theme_color(&input.primary, Rgba::new(0xFD, 0xC5, 0xE2)),
            background,
        );
        let surface = parse_theme_color(
            &input.surface,
            if dark {
                Rgba::new(0x06, 0x05, 0x0F)
            } else {
                Rgba::new(0xF8, 0xF7, 0xFA)
            },
        );
        let text_color = parse_optional_theme_color(&input.text)
            .filter(|c| contrast_ratio(*c, background) >= 4.5)
            .unwrap_or_else(|| content_color_for(background));
        let secondary_text_color = parse_optional_theme_color(&input.secondary_text)
            .filter(|c| contrast_ratio(*c, background) >= 3.5)
            .unwrap_or_else(|| text_color.with_alpha((255.0_f32 * 0.72).round() as u8));

        let mut colors = if dark {
            ThemeColors::dark_base()
        } else {
            ThemeColors::light_base()
        };
        let p = primary;
        let bg = background;
        colors.primary = p;
        colors.on_primary = content_color_for(p);
        colors.primary_container = lerp_color(bg, p, if dark { 0.24 } else { 0.16 });
        colors.on_primary_container = content_color_for(bg);
        colors.secondary = p;
        colors.on_secondary = content_color_for(p);
        colors.secondary_container = lerp_color(bg, p, if dark { 0.18 } else { 0.12 });
        colors.on_secondary_container = content_color_for(bg);
        colors.tertiary = p;
        colors.on_tertiary = content_color_for(p);
        colors.tertiary_container = lerp_color(bg, p, if dark { 0.18 } else { 0.12 });
        colors.on_tertiary_container = content_color_for(bg);
        colors.background = bg;
        colors.on_background = text_color;
        colors.surface = surface;
        colors.on_surface = text_color;
        colors.surface_variant = lerp_color(surface, text_color, 0.16);
        colors.surface_dim = bg;
        colors.surface_bright = lerp_color(surface, text_color, 0.10);
        colors.surface_container_lowest = bg;
        colors.surface_container_low = lerp_color(surface, text_color, 0.03);
        colors.surface_container = lerp_color(surface, text_color, 0.06);
        colors.surface_container_high = lerp_color(surface, text_color, 0.09);
        colors.surface_container_highest = lerp_color(surface, text_color, 0.13);
        colors.on_surface_variant = secondary_text_color;
        colors.outline = content_color_for(surface).with_alpha((255.0_f32 * 0.55).round() as u8);
        colors.outline_variant =
            content_color_for(surface).with_alpha((255.0_f32 * 0.30).round() as u8);
        colors.inverse_surface = lerp_color(surface, text_color, 0.14);
        colors.inverse_on_surface = text_color;
        colors.surface_tint = p;
        colors.inverse_primary = p;

        let palette = wavora_palette(bg, surface, text_color);
        Self {
            dark,
            colors,
            palette,
        }
    }

    /// Derive the semantic theme from the four key colours and then apply advanced per-token
    /// overrides (`token id -> #RRGGBB`). Unknown ids and invalid colours are ignored.
    pub fn derive_with_overrides(input: &ThemeInput, overrides: &BTreeMap<String, String>) -> Self {
        let mut theme = Self::derive(input);
        theme.apply_overrides(overrides);
        theme
    }

    /// Apply advanced token overrides on top of an already derived theme, then recompute the
    /// Wavora palette from the effective background/surface/text tokens. Returns applied ids.
    pub fn apply_overrides(&mut self, overrides: &BTreeMap<String, String>) -> Vec<String> {
        let mut applied = Vec::new();
        for (id, raw) in overrides {
            if !is_overridable_theme_token(id) {
                continue;
            }
            if let Some(color) = parse_hex(raw) {
                if set_overridable_theme_token(&mut self.colors, id, color) {
                    applied.push(id.clone());
                }
            }
        }
        self.palette = wavora_palette(
            self.colors.background,
            self.colors.surface,
            self.colors.on_surface,
        );
        applied
    }

    pub fn accent_brush(&self) -> (Rgba, Rgba) {
        let second = lerp_color(self.colors.primary, self.colors.on_surface, 0.16);
        (self.colors.primary, second)
    }
}

// ---------------------------------------------------------------------------
// Theme Studio: token catalogue (four key colours + advanced semantic tokens)
// ---------------------------------------------------------------------------

/// Core tokens edited through the four key colours of a preset.
pub const CORE_THEME_TOKENS: [&str; 4] = ["background", "surface", "primary", "text"];

pub fn is_core_theme_token(id: &str) -> bool {
    CORE_THEME_TOKENS.contains(&id)
}

/// One editable semantic token shown in the Theme Studio editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThemeTokenDef {
    pub id: &'static str,
    /// Host localization key (`HOST_STRINGS` in the desktop crate).
    pub label_key: &'static str,
    pub core: bool,
}

/// One left-navigation group of the Theme Studio editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThemeTokenGroup {
    pub id: &'static str,
    pub label_key: &'static str,
    pub tokens: &'static [ThemeTokenDef],
}

const fn tok(id: &'static str, label_key: &'static str, core: bool) -> ThemeTokenDef {
    ThemeTokenDef {
        id,
        label_key,
        core,
    }
}

pub const CORE_TOKEN_DEFS: [ThemeTokenDef; 4] = [
    tok("background", "token.background", true),
    tok("surface", "token.surface", true),
    tok("primary", "token.primary", true),
    tok("text", "token.text", true),
];

const ALL_THEME_TOKENS: [ThemeTokenDef; 36] = [
    tok("background", "token.background", true),
    tok("surface", "token.surface", true),
    tok("primary", "token.primary", true),
    tok("text", "token.text", true),
    tok("on_background", "token.on_background", false),
    tok("on_surface", "token.on_surface", false),
    tok("on_surface_variant", "token.on_surface_variant", false),
    tok("surface_variant", "token.surface_variant", false),
    tok("surface_dim", "token.surface_dim", false),
    tok("surface_bright", "token.surface_bright", false),
    tok(
        "surface_container_lowest",
        "token.surface_container_lowest",
        false,
    ),
    tok(
        "surface_container_low",
        "token.surface_container_low",
        false,
    ),
    tok("surface_container", "token.surface_container", false),
    tok(
        "surface_container_high",
        "token.surface_container_high",
        false,
    ),
    tok(
        "surface_container_highest",
        "token.surface_container_highest",
        false,
    ),
    tok("on_primary", "token.on_primary", false),
    tok("primary_container", "token.primary_container", false),
    tok("on_primary_container", "token.on_primary_container", false),
    tok("secondary", "token.secondary", false),
    tok("on_secondary", "token.on_secondary", false),
    tok("secondary_container", "token.secondary_container", false),
    tok(
        "on_secondary_container",
        "token.on_secondary_container",
        false,
    ),
    tok("tertiary", "token.tertiary", false),
    tok("on_tertiary", "token.on_tertiary", false),
    tok("tertiary_container", "token.tertiary_container", false),
    tok(
        "on_tertiary_container",
        "token.on_tertiary_container",
        false,
    ),
    tok("error", "token.error", false),
    tok("on_error", "token.on_error", false),
    tok("error_container", "token.error_container", false),
    tok("on_error_container", "token.on_error_container", false),
    tok("outline", "token.outline", false),
    tok("outline_variant", "token.outline_variant", false),
    tok("inverse_surface", "token.inverse_surface", false),
    tok("inverse_on_surface", "token.inverse_on_surface", false),
    tok("inverse_primary", "token.inverse_primary", false),
    tok("surface_tint", "token.surface_tint", false),
];

const COMMON_TOKEN_DEFS: [ThemeTokenDef; 9] = [
    tok("background", "token.background", true),
    tok("surface", "token.surface", true),
    tok("primary", "token.primary", true),
    tok("text", "token.text", true),
    tok("on_background", "token.on_background", false),
    tok("on_surface", "token.on_surface", false),
    tok("on_surface_variant", "token.on_surface_variant", false),
    tok("outline", "token.outline", false),
    tok("outline_variant", "token.outline_variant", false),
];

const SIDEBAR_TOKEN_DEFS: [ThemeTokenDef; 7] = [
    tok(
        "surface_container_low",
        "token.surface_container_low",
        false,
    ),
    tok("surface_container", "token.surface_container", false),
    tok("surface_variant", "token.surface_variant", false),
    tok("outline_variant", "token.outline_variant", false),
    tok("on_surface_variant", "token.on_surface_variant", false),
    tok("primary", "token.primary", true),
    tok("on_primary", "token.on_primary", false),
];

const CARDS_TOKEN_DEFS: [ThemeTokenDef; 8] = [
    tok("surface_container", "token.surface_container", false),
    tok(
        "surface_container_high",
        "token.surface_container_high",
        false,
    ),
    tok(
        "surface_container_highest",
        "token.surface_container_highest",
        false,
    ),
    tok("primary_container", "token.primary_container", false),
    tok("on_primary_container", "token.on_primary_container", false),
    tok("secondary_container", "token.secondary_container", false),
    tok("tertiary_container", "token.tertiary_container", false),
    tok("outline", "token.outline", false),
];

const MINI_TOKEN_DEFS: [ThemeTokenDef; 7] = [
    tok("surface_bright", "token.surface_bright", false),
    tok("primary", "token.primary", true),
    tok("on_primary", "token.on_primary", false),
    tok("inverse_surface", "token.inverse_surface", false),
    tok("inverse_on_surface", "token.inverse_on_surface", false),
    tok("on_surface_variant", "token.on_surface_variant", false),
    tok("text", "token.text", true),
];

const NOW_PLAYING_TOKEN_DEFS: [ThemeTokenDef; 11] = [
    tok("background", "token.background", true),
    tok("surface_dim", "token.surface_dim", false),
    tok(
        "surface_container_lowest",
        "token.surface_container_lowest",
        false,
    ),
    tok("surface_variant", "token.surface_variant", false),
    tok("primary", "token.primary", true),
    tok("on_primary", "token.on_primary", false),
    tok("inverse_primary", "token.inverse_primary", false),
    tok("tertiary", "token.tertiary", false),
    tok("on_tertiary", "token.on_tertiary", false),
    tok("tertiary_container", "token.tertiary_container", false),
    tok(
        "on_tertiary_container",
        "token.on_tertiary_container",
        false,
    ),
];

const SETTINGS_TOKEN_DEFS: [ThemeTokenDef; 8] = [
    tok("surface", "token.surface", true),
    tok(
        "surface_container_low",
        "token.surface_container_low",
        false,
    ),
    tok("surface_container", "token.surface_container", false),
    tok("outline", "token.outline", false),
    tok("outline_variant", "token.outline_variant", false),
    tok("on_surface", "token.on_surface", false),
    tok("on_surface_variant", "token.on_surface_variant", false),
    tok("primary", "token.primary", true),
];

const DIALOGS_TOKEN_DEFS: [ThemeTokenDef; 9] = [
    tok(
        "surface_container_high",
        "token.surface_container_high",
        false,
    ),
    tok(
        "surface_container_highest",
        "token.surface_container_highest",
        false,
    ),
    tok("inverse_surface", "token.inverse_surface", false),
    tok("inverse_on_surface", "token.inverse_on_surface", false),
    tok("surface_tint", "token.surface_tint", false),
    tok("error", "token.error", false),
    tok("on_error", "token.on_error", false),
    tok("error_container", "token.error_container", false),
    tok("on_error_container", "token.on_error_container", false),
];

/// Left navigation groups of the Theme Studio editor, in display order. Tokens may appear in
/// several contextual groups; the `all` group lists every token once at the end.
pub const THEME_TOKEN_GROUPS: [ThemeTokenGroup; 8] = [
    ThemeTokenGroup {
        id: "common",
        label_key: "group.common",
        tokens: &COMMON_TOKEN_DEFS,
    },
    ThemeTokenGroup {
        id: "sidebar",
        label_key: "group.sidebar",
        tokens: &SIDEBAR_TOKEN_DEFS,
    },
    ThemeTokenGroup {
        id: "cards",
        label_key: "group.cards",
        tokens: &CARDS_TOKEN_DEFS,
    },
    ThemeTokenGroup {
        id: "mini",
        label_key: "group.mini",
        tokens: &MINI_TOKEN_DEFS,
    },
    ThemeTokenGroup {
        id: "nowplaying",
        label_key: "group.nowplaying",
        tokens: &NOW_PLAYING_TOKEN_DEFS,
    },
    ThemeTokenGroup {
        id: "settings",
        label_key: "group.settings",
        tokens: &SETTINGS_TOKEN_DEFS,
    },
    ThemeTokenGroup {
        id: "dialogs",
        label_key: "group.dialogs",
        tokens: &DIALOGS_TOKEN_DEFS,
    },
    ThemeTokenGroup {
        id: "all",
        label_key: "group.all",
        tokens: &ALL_THEME_TOKENS,
    },
];

/// True for semantic tokens that can be overridden individually (all non-core tokens).
pub fn is_overridable_theme_token(id: &str) -> bool {
    ALL_THEME_TOKENS.iter().any(|t| t.id == id && !t.core)
}

/// Look up a token definition by id.
pub fn theme_token_def(id: &str) -> Option<ThemeTokenDef> {
    ALL_THEME_TOKENS.iter().copied().find(|t| t.id == id)
}

fn set_overridable_theme_token(colors: &mut ThemeColors, id: &str, color: Rgba) -> bool {
    let slot = match id {
        "on_background" => &mut colors.on_background,
        "on_surface" => &mut colors.on_surface,
        "on_surface_variant" => &mut colors.on_surface_variant,
        "surface_variant" => &mut colors.surface_variant,
        "surface_dim" => &mut colors.surface_dim,
        "surface_bright" => &mut colors.surface_bright,
        "surface_container_lowest" => &mut colors.surface_container_lowest,
        "surface_container_low" => &mut colors.surface_container_low,
        "surface_container" => &mut colors.surface_container,
        "surface_container_high" => &mut colors.surface_container_high,
        "surface_container_highest" => &mut colors.surface_container_highest,
        "on_primary" => &mut colors.on_primary,
        "primary_container" => &mut colors.primary_container,
        "on_primary_container" => &mut colors.on_primary_container,
        "secondary" => &mut colors.secondary,
        "on_secondary" => &mut colors.on_secondary,
        "secondary_container" => &mut colors.secondary_container,
        "on_secondary_container" => &mut colors.on_secondary_container,
        "tertiary" => &mut colors.tertiary,
        "on_tertiary" => &mut colors.on_tertiary,
        "tertiary_container" => &mut colors.tertiary_container,
        "on_tertiary_container" => &mut colors.on_tertiary_container,
        "error" => &mut colors.error,
        "on_error" => &mut colors.on_error,
        "error_container" => &mut colors.error_container,
        "on_error_container" => &mut colors.on_error_container,
        "outline" => &mut colors.outline,
        "outline_variant" => &mut colors.outline_variant,
        "inverse_surface" => &mut colors.inverse_surface,
        "inverse_on_surface" => &mut colors.inverse_on_surface,
        "inverse_primary" => &mut colors.inverse_primary,
        "surface_tint" => &mut colors.surface_tint,
        _ => return false,
    };
    // Keep the user's exact RGB; override visibility/alpha is not part of the HEX row.
    *slot = color;
    true
}

/// Effective colour of a token for a derived theme. Core tokens resolve to the palette slots
/// the app reads (`text` -> `on_surface`, `primary` -> readable `primary`).
pub fn theme_token_color(theme: &Theme, id: &str) -> Option<Rgba> {
    let c = &theme.colors;
    Some(match id {
        "background" => c.background,
        "surface" => c.surface,
        "primary" => c.primary,
        "text" => c.on_surface,
        "on_background" => c.on_background,
        "on_surface" => c.on_surface,
        "on_surface_variant" => c.on_surface_variant,
        "surface_variant" => c.surface_variant,
        "surface_dim" => c.surface_dim,
        "surface_bright" => c.surface_bright,
        "surface_container_lowest" => c.surface_container_lowest,
        "surface_container_low" => c.surface_container_low,
        "surface_container" => c.surface_container,
        "surface_container_high" => c.surface_container_high,
        "surface_container_highest" => c.surface_container_highest,
        "on_primary" => c.on_primary,
        "primary_container" => c.primary_container,
        "on_primary_container" => c.on_primary_container,
        "secondary" => c.secondary,
        "on_secondary" => c.on_secondary,
        "secondary_container" => c.secondary_container,
        "on_secondary_container" => c.on_secondary_container,
        "tertiary" => c.tertiary,
        "on_tertiary" => c.on_tertiary,
        "tertiary_container" => c.tertiary_container,
        "on_tertiary_container" => c.on_tertiary_container,
        "error" => c.error,
        "on_error" => c.on_error,
        "error_container" => c.error_container,
        "on_error_container" => c.on_error_container,
        "outline" => c.outline,
        "outline_variant" => c.outline_variant,
        "inverse_surface" => c.inverse_surface,
        "inverse_on_surface" => c.inverse_on_surface,
        "inverse_primary" => c.inverse_primary,
        "surface_tint" => c.surface_tint,
        _ => return None,
    })
}

/// One contrast check that failed for a theme (shown as a warning in the Theme Studio editor).
#[derive(Clone, Debug, PartialEq)]
pub struct ContrastWarning {
    /// Token label key (`HOST_STRINGS`) of the foreground token.
    pub token_key: &'static str,
    /// Token label key of the background it is drawn on.
    pub against_key: &'static str,
    pub ratio: f32,
    pub required: f32,
}

/// WCAG contrast checks for the key foreground/background pairs used across Aira. Built-in
/// presets pass all of them; custom/overridden themes get explicit warnings instead of silently
/// unreadable text.
pub fn theme_contrast_warnings(theme: &Theme) -> Vec<ContrastWarning> {
    let c = &theme.colors;
    let opaque = |color: Rgba| Rgba::new(color.r, color.g, color.b);
    let checks: [(&'static str, &'static str, Rgba, Rgba, f32); 5] = [
        (
            "token.text",
            "token.background",
            opaque(c.on_background),
            opaque(c.background),
            4.5,
        ),
        (
            "token.text",
            "token.surface",
            opaque(c.on_surface),
            opaque(c.surface),
            4.5,
        ),
        (
            "token.primary",
            "token.background",
            opaque(c.primary),
            opaque(c.background),
            3.0,
        ),
        (
            "token.primary",
            "token.surface",
            opaque(c.primary),
            opaque(c.surface),
            3.0,
        ),
        (
            "token.on_surface_variant",
            "token.surface",
            opaque(c.on_surface_variant),
            opaque(c.surface),
            3.0,
        ),
    ];
    let mut warnings = Vec::new();
    for (token_key, against_key, fg, bg, required) in checks {
        let ratio = contrast_ratio(fg, bg);
        if ratio + 1e-4 < required {
            warnings.push(ContrastWarning {
                token_key,
                against_key,
                ratio,
                required,
            });
        }
    }
    warnings
}

// ---------------------------------------------------------------------------
// Theme Studio: JSON import / export
// ---------------------------------------------------------------------------

pub const THEME_EXPORT_FORMAT: &str = "aira-theme";
pub const THEME_EXPORT_VERSION: u32 = 1;

#[derive(serde::Serialize, serde::Deserialize)]
struct ThemeExportEnvelope {
    format: String,
    version: u32,
    preset: CustomThemePreset,
}

/// Serialize one custom preset (or draft snapshot) as a versioned JSON document.
pub fn export_theme_preset_json(preset: &CustomThemePreset) -> Result<String, String> {
    let mut clean = preset.clone();
    clean.sanitize();
    let envelope = ThemeExportEnvelope {
        format: THEME_EXPORT_FORMAT.to_string(),
        version: THEME_EXPORT_VERSION,
        preset: clean,
    };
    serde_json::to_string_pretty(&envelope).map_err(|e| format!("Theme export failed: {e}"))
}

/// Validate and parse a versioned theme JSON document. Rejects wrong format/version, missing
/// core colours, invalid HEX values, out-of-range opacities and unknown token ids.
pub fn import_theme_preset_json(raw: &str) -> Result<CustomThemePreset, String> {
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("Invalid JSON: {e}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "Theme file must be a JSON object".to_string())?;
    let format = object
        .get("format")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing theme format".to_string())?;
    if format != THEME_EXPORT_FORMAT {
        return Err(format!(
            "Unsupported theme format: {format} (expected {THEME_EXPORT_FORMAT})"
        ));
    }
    let version = object
        .get("version")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "Missing theme version".to_string())?;
    if version != THEME_EXPORT_VERSION as u64 {
        return Err(format!(
            "Unsupported theme version {version} (supported: {THEME_EXPORT_VERSION})"
        ));
    }
    let preset_value = object
        .get("preset")
        .ok_or_else(|| "Missing preset object".to_string())?;
    let mut preset: CustomThemePreset =
        serde_json::from_value(preset_value.clone()).map_err(|e| format!("Invalid preset: {e}"))?;
    if preset.name.trim().is_empty() {
        return Err("Theme name must not be empty".to_string());
    }
    if preset.name.trim().chars().count() > 64 {
        return Err("Theme name is too long (max 64 characters)".to_string());
    }
    for (label, raw) in [
        ("background", &preset.background_color),
        ("surface", &preset.surface_color),
        ("text", &preset.text_color),
        ("primary", &preset.primary_color),
    ] {
        if parse_hex(raw).is_none() {
            return Err(format!("Invalid {label} colour: {raw}"));
        }
    }
    let secondary = preset.secondary_text_color.trim();
    if !secondary.eq_ignore_ascii_case("auto")
        && !secondary.is_empty()
        && parse_hex(secondary).is_none()
    {
        return Err(format!("Invalid secondary text colour: {secondary}"));
    }
    for (key, raw) in &preset.overrides {
        if !is_overridable_theme_token(key) {
            return Err(format!("Unknown theme token: {key}"));
        }
        if parse_hex(raw).is_none() {
            return Err(format!("Invalid colour for {key}: {raw}"));
        }
    }
    let raw_opacities = preset_value.get("opacities");
    if let Some(map) = raw_opacities.and_then(|v| v.as_object()) {
        for (key, value) in map {
            let Some(number) = value.as_f64() else {
                return Err(format!("Invalid opacity for {key}"));
            };
            if !number.is_finite() || !(0.0..=1.0).contains(&number) {
                return Err(format!("Opacity out of range for {key}: {number}"));
            }
        }
    }
    preset.sanitize();
    Ok(preset)
}

/// Theme colours of a built-in preset as a `ThemeInput` (mode inferred from background luminance
/// by `Theme::derive`, the explicit mode mirrors the legacy preset list).
pub fn builtin_preset_input(id: &str) -> Option<ThemeInput> {
    let preset = WAVORA_THEME_PRESETS.iter().find(|p| p.id == id)?;
    Some(ThemeInput {
        mode: if preset.id == "paper" || preset.id == "sepia" {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        },
        primary: preset.primary.to_string(),
        background: preset.background.to_string(),
        surface: preset.surface.to_string(),
        text: preset.text.to_string(),
        secondary_text: "auto".to_string(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WavoraThemePreset {
    pub id: &'static str,
    pub label: &'static str,
    pub background: &'static str,
    pub surface: &'static str,
    pub text: &'static str,
    pub primary: &'static str,
}

pub const WAVORA_THEME_PRESETS: [WavoraThemePreset; 5] = [
    WavoraThemePreset {
        id: "graphite",
        label: "Graphite",
        background: "#0F0E27",
        surface: "#06050F",
        text: "#F2F2F2",
        primary: "#FDC5E2",
    },
    WavoraThemePreset {
        id: "midnight",
        label: "Midnight",
        background: "#0A1020",
        surface: "#121A2E",
        text: "#E8EEF9",
        primary: "#4C8DFF",
    },
    WavoraThemePreset {
        id: "nord",
        label: "Nord",
        background: "#2E3440",
        surface: "#3B4252",
        text: "#ECEFF4",
        primary: "#88C0D0",
    },
    WavoraThemePreset {
        id: "sepia",
        label: "Sepia",
        background: "#F4ECD8",
        surface: "#EBE0C7",
        text: "#3B2F2F",
        primary: "#B5651D",
    },
    WavoraThemePreset {
        id: "paper",
        label: "Paper",
        background: "#FAFAF7",
        surface: "#F1F1EC",
        text: "#1F1F1F",
        primary: "#2D6A4F",
    },
];

pub const WAVORA_CUSTOM_THEME_LABEL: &str = "Custom";

pub fn find_theme_preset(
    background: &str,
    surface: &str,
    text: &str,
    primary: &str,
) -> Option<&'static WavoraThemePreset> {
    fn norm(s: &str) -> String {
        s.trim().trim_start_matches('#').to_ascii_uppercase()
    }
    let bg = norm(background);
    let sf = norm(surface);
    let tx = norm(text);
    let pr = norm(primary);
    WAVORA_THEME_PRESETS.iter().find(|p| {
        norm(p.background) == bg
            && norm(p.surface) == sf
            && norm(p.text) == tx
            && norm(p.primary) == pr
    })
}

/// Derived semantic colours for the liquid-filled vertical volume vessel. Computed in Rust from
/// the active [`Theme`] (including custom HEX palettes) so the vessel, liquid gradient,
/// meniscus highlight and trigger icons keep readable contrast without hardcoded component hexes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiquidControlTokens {
    pub card: Rgba,
    pub vessel: Rgba,
    pub liquid_top: Rgba,
    pub liquid_bottom: Rgba,
    pub meniscus: Rgba,
    pub icon_accent: Rgba,
    pub icon_on_open: Rgba,
    pub shadow: Rgba,
}

/// Derive the liquid volume-control tokens from the active theme palette.
///
/// - `card` uses surface-container-high (or highest when indistinguishable from surface).
/// - `vessel` blends the card with low-alpha on-surface (10%).
/// - `liquid_top` picks primary or primary-container, whichever reads better against the vessel;
///   if both are too close it lifts the chosen colour with `readable_accent` (>= 2.2:1).
/// - `liquid_bottom` shifts toward primary-container (or primary when the container is the fill)
///   without dropping below the same contrast floor, producing the vertical liquid gradient.
/// - `meniscus` is the contrasting on-primary/on-primary-container content colour lifted to >= 3:1
///   against the liquid surface.
/// - `icon_accent` / `icon_on_open` are readable accent tints for the muted/open trigger states.
pub fn liquid_control_tokens(theme: &Theme) -> LiquidControlTokens {
    let c = &theme.colors;
    let card = if contrast_ratio(c.surface_container_high, c.surface) >= 1.06 {
        c.surface_container_high
    } else {
        c.surface_container_highest
    };
    let vessel = lerp_color(card, c.on_surface, 0.10);

    let primary_vs_vessel = contrast_ratio(c.primary, vessel);
    let container_vs_vessel = contrast_ratio(c.primary_container, vessel);
    let (mut fill, _from_primary) =
        if primary_vs_vessel >= 2.2 && primary_vs_vessel >= container_vs_vessel * 0.9 {
            (c.primary, true)
        } else if container_vs_vessel > primary_vs_vessel {
            (c.primary_container, false)
        } else {
            (c.primary, true)
        };
    if contrast_ratio(fill, vessel) < 2.2 {
        fill = readable_accent(fill, vessel);
    }
    let from_fill = content_color_for(fill);
    let meniscus_candidates = [
        readable_accent(c.on_primary, fill),
        readable_accent(c.on_primary_container, fill),
        readable_accent(from_fill, fill),
    ];
    let meniscus_base = meniscus_candidates
        .into_iter()
        .max_by(|a, b| {
            contrast_ratio(*a, fill)
                .partial_cmp(&contrast_ratio(*b, fill))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .unwrap_or(from_fill);
    let meniscus = meniscus_base.with_alpha((255.0_f32 * 0.90).round() as u8);
    let mut liquid_bottom = if fill == c.primary_container {
        lerp_color(fill, c.primary, 0.18)
    } else {
        lerp_color(fill, c.primary_container, 0.28)
    };
    if contrast_ratio(liquid_bottom, vessel) < 2.2 {
        liquid_bottom = fill;
    }
    let icon_accent = readable_accent(c.primary, c.background);
    let icon_on_open = readable_accent(c.primary, c.primary_container);
    let shadow = c.shadow.with_alpha((255.0_f32 * 0.35).round() as u8);
    LiquidControlTokens {
        card,
        vessel,
        liquid_top: fill,
        liquid_bottom,
        meniscus,
        icon_accent,
        icon_on_open,
        shadow,
    }
}

pub const WAVORA_SPACE_XS: f32 = 4.0;
pub const WAVORA_SPACE_SM: f32 = 8.0;
pub const WAVORA_SPACE_MD: f32 = 12.0;
pub const WAVORA_SPACE_LG: f32 = 16.0;
pub const WAVORA_SPACE_XL: f32 = 24.0;
pub const WAVORA_SPACE_XXL: f32 = 32.0;
pub const WAVORA_SPACE_XXXL: f32 = 40.0;
pub const WAVORA_RADIUS_THUMB: f32 = 4.0;
pub const WAVORA_RADIUS_ART: f32 = 8.0;
pub const WAVORA_RADIUS_PANEL: f32 = 12.0;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graphite_defaults_match_old_app() {
        let theme = Theme::derive(&ThemeInput::default());
        assert!(theme.dark);
        assert_eq!(theme.colors.background.hex(), "#0F0E27");
        assert_eq!(theme.colors.surface.hex(), "#06050F");
        assert_eq!(theme.colors.primary.hex(), "#FDC5E2");
        assert_eq!(theme.colors.on_background.hex(), "#F2F2F2");
        assert_eq!(theme.palette.ground.hex(), "#0F0E27");
        assert_eq!(theme.palette.surface1.hex(), "#06050F");
    }

    #[test]
    fn preset_lookup_ignores_hash_and_case() {
        let preset = find_theme_preset("#0f0e27", "06050f", "#f2f2f2", "#fdc5e2").unwrap();
        assert_eq!(preset.id, "graphite");
        let preset = find_theme_preset("#2E3440", "#3B4252", "#ECEFF4", "#88C0D0").unwrap();
        assert_eq!(preset.id, "nord");
    }

    #[test]
    fn low_contrast_text_falls_back_to_content_color() {
        let theme = Theme::derive(&ThemeInput {
            text: "#101010".into(),
            ..ThemeInput::default()
        });
        assert_eq!(theme.colors.on_background.hex(), "#FFFFFF");
    }

    #[test]
    fn auto_secondary_is_alpha_72() {
        let theme = Theme::derive(&ThemeInput::default());
        assert_eq!(theme.colors.on_surface_variant.a, 184);
    }

    #[test]
    fn readable_accent_reaches_three_to_one() {
        let bg = Rgba::new(0x0F, 0x0E, 0x27);
        let accent = readable_accent(Rgba::new(0x10, 0x10, 0x10), bg);
        assert!(contrast_ratio(accent, bg) >= 3.0);
    }

    #[test]
    fn hsv_roundtrip_matches_kotlin_colour_picker_maths() {
        for hex in [
            "#FDC5E2", "#0F0E27", "#2D6A4F", "#4C8DFF", "#FFFFFF", "#000000", "#808080", "#FF0000",
            "#00FF00", "#0000FF",
        ] {
            let rgb = parse_hex(hex).unwrap();
            let (h, s, v) = rgb.to_hsv();
            let back = hsv_to_rgb(h, s, v);
            assert!(
                (back.r as i32 - rgb.r as i32).abs() <= 1
                    && (back.g as i32 - rgb.g as i32).abs() <= 1
                    && (back.b as i32 - rgb.b as i32).abs() <= 1,
                "{hex} -> hsv({h}, {s}, {v}) -> {}",
                back.hex()
            );
        }
        // Pure hues and primaries on the Kotlin reference values.
        let (h, s, v) = Rgba::new(253, 197, 226).to_hsv();
        assert!((h - 328.92857).abs() < 0.05, "hue was {h}");
        assert!((s - 0.22134387).abs() < 0.002, "sat was {s}");
        assert!((v - 0.99215686).abs() < 0.002, "val was {v}");
        assert_eq!(hsv_to_rgb(0.0, 1.0, 1.0).hex(), "#FF0000");
        assert_eq!(hsv_to_rgb(120.0, 1.0, 1.0).hex(), "#00FF00");
        assert_eq!(hsv_to_rgb(240.0, 1.0, 1.0).hex(), "#0000FF");
        assert_eq!(hsv_to_rgb(330.0, 0.0, 0.5).hex(), "#808080");
    }

    #[test]
    fn normalize_hex_accepts_typed_variants_and_rejects_auto() {
        assert_eq!(normalize_hex(" #fdc5e2 ").as_deref(), Some("#FDC5E2"));
        assert_eq!(normalize_hex("0f0e27").as_deref(), Some("#0F0E27"));
        assert_eq!(normalize_hex("auto"), None);
        assert_eq!(normalize_hex("#12345"), None);
        assert_eq!(normalize_hex("#GGGGGG"), None);
        assert_eq!(normalize_hex(""), None);
    }

    fn preset_theme(id: &str) -> Theme {
        let preset = WAVORA_THEME_PRESETS
            .iter()
            .find(|p| p.id == id)
            .expect("known preset");
        Theme::derive(&ThemeInput {
            mode: if preset.id == "paper" || preset.id == "sepia" {
                ThemeMode::Light
            } else {
                ThemeMode::Dark
            },
            primary: preset.primary.into(),
            background: preset.background.into(),
            surface: preset.surface.into(),
            text: preset.text.into(),
            secondary_text: "auto".into(),
        })
    }

    #[test]
    fn liquid_tokens_keep_contrast_across_presets_and_custom_palettes() {
        let mut themes = vec![
            preset_theme("graphite"),
            preset_theme("midnight"),
            preset_theme("nord"),
            preset_theme("sepia"),
            preset_theme("paper"),
        ];
        for (mode, background, surface, text, primary) in [
            (ThemeMode::Dark, "#10131A", "#161B24", "#E8EEF4", "#00E5A0"),
            (ThemeMode::Dark, "#111111", "#1A1A1A", "#F5F5F5", "#232323"),
            (ThemeMode::Light, "#FFFDF7", "#F7F3EA", "#202020", "#FEFEFE"),
            (ThemeMode::Light, "#F0F4FF", "#E6ECFA", "#101828", "#3355FF"),
            (ThemeMode::Dark, "#1A0F1F", "#24162B", "#F4E8F8", "#3A3040"),
        ] {
            themes.push(Theme::derive(&ThemeInput {
                mode,
                primary: primary.into(),
                background: background.into(),
                surface: surface.into(),
                text: text.into(),
                secondary_text: "auto".into(),
            }));
        }
        for theme in &themes {
            let c = &theme.colors;
            let t = liquid_control_tokens(theme);
            assert!(
                contrast_ratio(t.vessel, t.card) >= 1.05,
                "vessel must stay distinguishable from card: vessel={} card={}",
                t.vessel.hex(),
                t.card.hex()
            );
            assert!(
                contrast_ratio(t.liquid_top, t.vessel) >= 2.2,
                "liquid fill must stand out from vessel: fill={} vessel={} ratio={:.2}",
                t.liquid_top.hex(),
                t.vessel.hex(),
                contrast_ratio(t.liquid_top, t.vessel)
            );
            assert!(
                contrast_ratio(t.liquid_bottom, t.vessel) >= 2.2,
                "liquid gradient bottom must stay readable: bottom={} vessel={}",
                t.liquid_bottom.hex(),
                t.vessel.hex()
            );
            assert!(
                contrast_ratio(t.meniscus, t.liquid_top) >= 3.0,
                "meniscus highlight must contrast with liquid surface: meniscus={} fill={}",
                t.meniscus.hex(),
                t.liquid_top.hex()
            );
            assert!(
                contrast_ratio(t.icon_accent, c.background) >= 3.0,
                "muted icon accent must read against background"
            );
            assert!(
                contrast_ratio(t.icon_on_open, c.primary_container) >= 3.0,
                "open icon accent must read against primary-container"
            );
            assert!(t.shadow.a <= 128, "shadow stays soft/low-alpha");
        }
    }

    #[test]
    fn studio_token_catalogue_covers_every_semantic_token() {
        for group in THEME_TOKEN_GROUPS {
            assert!(!group.tokens.is_empty(), "group {} is empty", group.id);
            for token in group.tokens {
                let def = theme_token_def(token.id).unwrap_or_else(|| {
                    panic!("group {} references unknown token {}", group.id, token.id)
                });
                assert_eq!(def.id, token.id);
                assert_eq!(def.core, is_core_theme_token(token.id));
                if !def.core {
                    assert!(
                        is_overridable_theme_token(token.id),
                        "non-core token {} must be overridable",
                        token.id
                    );
                }
                let theme = Theme::derive(&ThemeInput::default());
                assert!(
                    theme_token_color(&theme, token.id).is_some(),
                    "token {} has no resolved colour",
                    token.id
                );
            }
        }
        // Core four lead the "all" group and the common group.
        let common = THEME_TOKEN_GROUPS
            .iter()
            .find(|g| g.id == "common")
            .unwrap();
        assert_eq!(&common.tokens[..4], &CORE_TOKEN_DEFS[..]);
        let all = THEME_TOKEN_GROUPS.iter().find(|g| g.id == "all").unwrap();
        assert_eq!(all.tokens.len(), ALL_THEME_TOKENS.len());
        assert_eq!(all.tokens.len(), 36);
        // Every non-core token can actually be overridden and resolved.
        for token in ALL_THEME_TOKENS.iter().filter(|t| !t.core) {
            let mut overrides = BTreeMap::new();
            overrides.insert(token.id.to_string(), "#123456".to_string());
            let theme = Theme::derive_with_overrides(&ThemeInput::default(), &overrides);
            assert_eq!(
                theme_token_color(&theme, token.id).unwrap().hex(),
                "#123456",
                "override for {} must win",
                token.id
            );
        }
        // Core ids are never stored in the advanced override map.
        for core in CORE_THEME_TOKENS {
            assert!(!is_overridable_theme_token(core));
        }
    }

    #[test]
    fn overrides_apply_valid_colors_and_ignore_garbage() {
        let mut overrides = BTreeMap::new();
        overrides.insert("surface_container_high".into(), "#112233".into());
        overrides.insert("on_surface_variant".into(), "#AABBCC".into());
        overrides.insert("surface_container".into(), "not-a-colour".into());
        overrides.insert("background".into(), "#FF0000".into());
        let theme = Theme::derive_with_overrides(&ThemeInput::default(), &overrides);
        assert_eq!(theme.colors.surface_container_high.hex(), "#112233");
        assert_eq!(theme.colors.on_surface_variant.hex(), "#AABBCC");
        // Core token in the override map is ignored (core colours come from ThemeInput).
        assert_eq!(theme.colors.background.hex(), "#0F0E27");
        // Palette is recomputed from the effective background/surface/text.
        assert_eq!(theme.palette.ground.hex(), "#0F0E27");
        assert_eq!(theme.palette.surface1.hex(), "#06050F");
        assert_eq!(theme.palette.ink.hex(), "#F2F2F2");
    }

    #[test]
    fn contrast_warnings_pass_builtins_and_flag_unreadable_custom_themes() {
        for preset in WAVORA_THEME_PRESETS {
            let theme = Theme::derive(&builtin_preset_input(preset.id).unwrap());
            let warnings = theme_contrast_warnings(&theme);
            assert!(
                warnings.is_empty(),
                "built-in {} should pass contrast checks: {warnings:?}",
                preset.id
            );
        }
        // A light surface on a dark background keeps the derived light text + pastel accent,
        // which fail against the surface: both warnings must be reported.
        let bad = Theme::derive(&ThemeInput {
            mode: ThemeMode::Dark,
            background: "#202020".into(),
            surface: "#F0F0F0".into(),
            text: "#F2F2F2".into(),
            primary: "#FDC5E2".into(),
            secondary_text: "auto".into(),
        });
        let warnings = theme_contrast_warnings(&bad);
        assert!(warnings.iter().any(|w| w.token_key == "token.text"
            && w.against_key == "token.surface"
            && w.ratio < 4.5));
        assert!(warnings.iter().any(|w| w.token_key == "token.primary"
            && w.against_key == "token.surface"
            && w.ratio < 3.0));
        // An override that makes on_background unreadable on the background is flagged too.
        let mut overrides = BTreeMap::new();
        overrides.insert("on_background".into(), "#262626".into());
        let dark = Theme::derive_with_overrides(&ThemeInput::default(), &overrides);
        assert!(theme_contrast_warnings(&dark)
            .iter()
            .any(|w| w.token_key == "token.text"
                && w.against_key == "token.background"
                && w.ratio < 4.5));
    }

    fn sample_custom_preset() -> CustomThemePreset {
        let mut preset = CustomThemePreset {
            id: "custom-1".into(),
            name: "Ocean Dusk".into(),
            base_preset: "midnight".into(),
            background_color: "#0B1D2A".into(),
            surface_color: "#102A3A".into(),
            text_color: "#E6F4FF".into(),
            primary_color: "#3EC6FF".into(),
            secondary_text_color: "auto".into(),
            ..CustomThemePreset::default()
        };
        preset
            .overrides
            .insert("surface_container_high".into(), "#1B3A4D".into());
        preset.opacities.navigation_rail_opacity = 0.62;
        preset.opacities.chips_opacity = 0.55;
        preset.opacities.cards_opacity = 0.7;
        preset.wallpaper = "C:/pics/ocean.png".into();
        preset
    }

    #[test]
    fn preset_json_roundtrips_with_version_and_validation() {
        let preset = sample_custom_preset();
        let json = export_theme_preset_json(&preset).unwrap();
        assert!(json.contains("\"format\": \"aira-theme\""));
        assert!(json.contains("\"version\": 1"));
        let imported = import_theme_preset_json(&json).unwrap();
        assert_eq!(imported.name, "Ocean Dusk");
        assert_eq!(imported.background_color, "#0B1D2A");
        assert_eq!(
            imported
                .overrides
                .get("surface_container_high")
                .map(String::as_str),
            Some("#1B3A4D")
        );
        assert!((imported.opacities.navigation_rail_opacity - 0.62).abs() < 1e-6);
        assert!((imported.opacities.chips_opacity - 0.55).abs() < 1e-6);
        assert_eq!(imported.wallpaper, "C:/pics/ocean.png");

        let reject = |text: &str, needle: &str| {
            let err = import_theme_preset_json(text).expect_err("invalid theme must be rejected");
            assert!(
                err.contains(needle),
                "error {err:?} should mention {needle:?}"
            );
        };
        reject("not json", "Invalid JSON");
        reject(&json.replace("\"version\": 1", "\"version\": 9"), "version");
        reject(&json.replace("aira-theme", "other-app"), "format");
        reject(&json.replace("#0B1D2A", "#ZZZZZZ"), "background");
        reject(&json.replace("#1B3A4D", "#12345"), "surface_container_high");
        reject(&json.replace("0.62", "1.5"), "out of range");
        reject(&json.replace("0.62", "-0.01"), "out of range");
        let zero = import_theme_preset_json(&json.replace("0.62", "0.0")).unwrap();
        assert_eq!(zero.opacities.navigation_rail_opacity, 0.0);
        reject(&json.replace("\"Ocean Dusk\"", "\"\""), "name");
    }

    #[test]
    fn builtin_preset_inputs_derive_matching_themes() {
        assert!(builtin_preset_input("missing").is_none());
        for preset in WAVORA_THEME_PRESETS {
            let input = builtin_preset_input(preset.id).unwrap();
            let theme = Theme::derive(&input);
            assert_eq!(theme.colors.primary.hex(), preset.primary);
            assert_eq!(theme.colors.background.hex(), preset.background);
            assert_eq!(theme.colors.surface.hex(), preset.surface);
            assert_eq!(theme.colors.on_surface.hex(), preset.text);
        }
    }
}
