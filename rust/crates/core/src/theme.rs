use crate::settings::ThemeMode;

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

    pub fn accent_brush(&self) -> (Rgba, Rgba) {
        let second = lerp_color(self.colors.primary, self.colors.on_surface, 0.16);
        (self.colors.primary, second)
    }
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
}
