//! Headless pixel checks for track/card placeholder icons and row action icons across
//! runtime theme switches (dark Graphite -> light Paper and back).
//!
//! Uses Slint's testing backend with the Skia software rasterizer and mock time.
//! Set `AIRA_THEME_ICON_DUMP=<dir>` to export PNG snapshots for visual evidence.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once};
use std::time::Duration;

use aira_ui::{AppWindow, CardItem};
use slint::{
    Color, ComponentHandle, Image, LogicalSize, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel,
};

static INIT: Once = Once::new();
static SERIAL: Mutex<()> = Mutex::new(());

fn init_platform() {
    INIT.call_once(|| {
        let backend = i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: true,
                renderer_name: Some("skia".into()),
            },
        );
        slint::platform::set_platform(Box::new(backend)).expect("install testing platform");
    });
}

fn tick(ui: &AppWindow, ms: u64) {
    let _ = ui;
    let mut passed = 0u64;
    while passed < ms {
        let step = (ms - passed).min(16);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(step));
        passed += step;
    }
}

fn slint(c: (u8, u8, u8)) -> Color {
    Color::from_rgb_u8(c.0, c.1, c.2)
}

fn hex(c: (u8, u8, u8)) -> String {
    format!("#{:02X}{:02X}{:02X}", c.0, c.1, c.2)
}

struct Palette {
    preset: &'static str,
    dark: bool,
    background: (u8, u8, u8),
    surface: (u8, u8, u8),
    surface_variant: (u8, u8, u8),
    surface_bright: (u8, u8, u8),
    surface_container_low: (u8, u8, u8),
    surface_container: (u8, u8, u8),
    surface_container_high: (u8, u8, u8),
    surface_container_highest: (u8, u8, u8),
    primary: (u8, u8, u8),
    on_primary: (u8, u8, u8),
    primary_container: (u8, u8, u8),
    on_surface: (u8, u8, u8),
    on_surface_variant: (u8, u8, u8),
    outline: (u8, u8, u8),
    outline_variant: (u8, u8, u8),
    error: (u8, u8, u8),
}

const GRAPHITE: Palette = Palette {
    preset: "graphite",
    dark: true,
    background: (0x0F, 0x0E, 0x27),
    surface: (0x06, 0x05, 0x0F),
    surface_variant: (0x2C, 0x2B, 0x33),
    surface_bright: (0x1E, 0x1D, 0x26),
    surface_container_low: (0x0D, 0x0C, 0x16),
    surface_container: (0x14, 0x13, 0x1D),
    surface_container_high: (0x1B, 0x1A, 0x23),
    surface_container_highest: (0x25, 0x24, 0x2D),
    primary: (0xFD, 0xC5, 0xE2),
    on_primary: (0x1B, 0x1B, 0x1F),
    primary_container: (0x48, 0x3A, 0x54),
    on_surface: (0xF2, 0xF2, 0xF2),
    on_surface_variant: (0xB2, 0xB2, 0xB9),
    outline: (0x8C, 0x8C, 0x92),
    outline_variant: (0x4D, 0x4D, 0x55),
    error: (0xFF, 0xB4, 0xAB),
};

// Derived values for the light Paper preset (primary #2D6A4F on #FAFAF7).
const PAPER: Palette = Palette {
    preset: "paper",
    dark: false,
    background: (0xFA, 0xFA, 0xF7),
    surface: (0xF1, 0xF1, 0xEC),
    surface_variant: (0xE2, 0xE0, 0xDD),
    surface_bright: (0xFA, 0xFA, 0xF7),
    surface_container_low: (0xEE, 0xEE, 0xE9),
    surface_container: (0xEB, 0xEB, 0xE6),
    surface_container_high: (0xE6, 0xE6, 0xE2),
    surface_container_highest: (0xE1, 0xE1, 0xDC),
    primary: (0x2D, 0x6A, 0x4F),
    on_primary: (0xFF, 0xFF, 0xFF),
    primary_container: (0xCF, 0xDD, 0xD5),
    on_surface: (0x1F, 0x1F, 0x1F),
    on_surface_variant: (0x52, 0x50, 0x4E),
    outline: (0x80, 0x80, 0x80),
    outline_variant: (0xB6, 0xB4, 0xB1),
    error: (0xBA, 0x1A, 0x1A),
};

/// Apply the same host root-theme property set as `apply_theme_to_ui`.
fn apply_theme(ui: &AppWindow, p: &Palette) {
    ui.set_theme_background(slint(p.background));
    ui.set_theme_surface(slint(p.surface));
    ui.set_theme_surface_variant(slint(p.surface_variant));
    ui.set_theme_surface_bright(slint(p.surface_bright));
    ui.set_theme_surface_dim(slint(p.background));
    ui.set_theme_surface_container_lowest(slint(p.background));
    ui.set_theme_surface_container_low(slint(p.surface_container_low));
    ui.set_theme_surface_container(slint(p.surface_container));
    ui.set_theme_surface_container_high(slint(p.surface_container_high));
    ui.set_theme_surface_container_highest(slint(p.surface_container_highest));
    ui.set_theme_shimmer_base(Color::from_argb_u8(0x7E, 0x80, 0x80, 0x80));
    ui.set_theme_shimmer_highlight(slint(p.surface_container_high));
    ui.set_theme_surface_tint(slint(p.primary));
    ui.set_theme_primary(slint(p.primary));
    ui.set_theme_on_primary(slint(p.on_primary));
    ui.set_theme_primary_container(slint(p.primary_container));
    ui.set_theme_on_primary_container(slint(p.on_surface));
    ui.set_theme_secondary(slint(p.primary));
    ui.set_theme_on_secondary(slint(p.on_primary));
    ui.set_theme_secondary_container(slint(p.primary_container));
    ui.set_theme_on_secondary_container(slint(p.on_surface));
    ui.set_theme_tertiary(slint(p.primary));
    ui.set_theme_on_tertiary(slint(p.on_primary));
    ui.set_theme_tertiary_container(slint(p.primary_container));
    ui.set_theme_on_tertiary_container(slint(p.on_surface));
    ui.set_theme_text(slint(p.on_surface));
    ui.set_theme_on_background(slint(p.on_surface));
    ui.set_theme_on_surface(slint(p.on_surface));
    ui.set_theme_on_surface_variant(slint(p.on_surface_variant));
    ui.set_theme_outline(slint(p.outline));
    ui.set_theme_outline_variant(slint(p.outline_variant));
    ui.set_theme_error(slint(p.error));
    ui.set_theme_on_error(slint((255, 255, 255)));
    ui.set_theme_error_container(slint(p.error));
    ui.set_theme_on_error_container(slint((255, 255, 255)));
    ui.set_theme_inverse_surface(slint(p.surface_container_high));
    ui.set_theme_inverse_on_surface(slint(p.on_surface));
    ui.set_theme_inverse_primary(slint(p.primary));
    ui.set_theme_palette_ground(slint(p.background));
    ui.set_theme_palette_surface1(slint(p.surface));
    ui.set_theme_palette_surface2(slint(p.surface_container_high));
    ui.set_theme_palette_hairline(slint(p.outline_variant));
    ui.set_theme_palette_ink(slint(p.on_surface));
    ui.set_theme_palette_muted(slint(p.on_surface_variant));
    ui.set_theme_accent_gradient_start(slint(p.primary));
    ui.set_theme_accent_gradient_end(slint(p.primary));
    ui.set_theme_dark(p.dark);
    ui.set_theme_preset(p.preset.into());
    ui.set_theme_primary_hex(hex(p.primary).into());
    ui.set_theme_background_hex(hex(p.background).into());
    ui.set_theme_surface_hex(hex(p.surface).into());
    ui.set_theme_text_hex(hex(p.on_surface).into());
    ui.set_theme_secondary_hex(hex(p.on_surface_variant).into());
    ui.set_theme_secondary_raw("auto".into());
    ui.set_mini_theme_enabled(false);
    ui.set_mini_player_background(slint(p.surface));
    ui.set_mini_player_accent(slint(p.primary));
    ui.set_mini_player_background_hex(hex(p.surface).into());
    ui.set_mini_player_accent_hex(hex(p.primary).into());
    tick(ui, 220);
}

fn solid_image(r: u8, g: u8, b: u8) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(8, 8);
    for px in buf.make_mut_slice() {
        *px = Rgba8Pixel { r, g, b, a: 255 };
    }
    Image::from_rgba8(buf)
}

fn card(id: &str, title: &str, with_cover: bool) -> CardItem {
    CardItem {
        id: id.into(),
        title: title.into(),
        subtitle: "Artist".into(),
        artists: "Artist".into(),
        cover: if with_cover {
            solid_image(70, 110, 160)
        } else {
            Image::default()
        },
        is_round: false,
        liked: false,
        disliked: false,
    }
}

fn build_ui(page: &str) -> AppWindow {
    let ui = AppWindow::new().expect("create AppWindow");
    ui.window().set_size(LogicalSize::new(1280.0, 780.0));
    apply_theme(&ui, &GRAPHITE);
    ui.set_active_page(page.into());
    ui.set_is_loading(false);
    ui.set_home_refreshing(false);
    ui.set_library_refreshing(false);
    ui.set_quick_title("Listen again".into());
    // Mix cards: two without covers (note placeholder icons visible) + one with cover.
    let cards = vec![
        card("t1", "No Cover Track One", false),
        card("t2", "No Cover Track Two", false),
        card("t3", "With Cover", true),
    ];
    ui.set_quick_items(ModelRc::from(std::rc::Rc::new(VecModel::from(cards))));
    ui.set_home_rows(ModelRc::from(std::rc::Rc::new(VecModel::from(Vec::<
        aira_ui::HomeRowItem,
    >::new(
    )))));
    ui.set_home_shortcuts(ModelRc::from(std::rc::Rc::new(VecModel::from(Vec::<
        aira_ui::GenreChip,
    >::new(
    )))));
    ui.set_library_tab("recent".into());
    let recent = vec![
        card("r1", "Recent No Cover", false),
        card("r2", "Recent With Cover", true),
    ];
    ui.set_recent_items(ModelRc::from(std::rc::Rc::new(VecModel::from(recent))));
    ui.set_now_title("Current Track".into());
    ui.set_now_subtitle("Artist".into());
    ui.set_now_artist("Artist".into());
    ui.set_now_track_id("track:t1".into());
    ui.set_now_cover(Image::default());
    ui.set_now_visible(false);
    ui.set_is_playing(false);
    ui.set_status_text("".into());
    ui.set_now_glow_color(slint(GRAPHITE.primary));
    ui.show().expect("show window");
    tick(&ui, 320);
    ui
}

struct Shot {
    w: u32,
    h: u32,
    px: Vec<Rgba8Pixel>,
}

impl Shot {
    fn at(&self, x: u32, y: u32) -> Rgba8Pixel {
        self.px[(y * self.w + x) as usize]
    }
}

fn snapshot(ui: &AppWindow) -> Shot {
    let shot = ui.window().take_snapshot().expect("render snapshot");
    Shot {
        w: shot.width(),
        h: shot.height(),
        px: shot.as_slice().to_vec(),
    }
}

fn dump(ui: &AppWindow, name: &str) {
    let Ok(dir) = std::env::var("AIRA_THEME_ICON_DUMP") else {
        return;
    };
    let shot = snapshot(ui);
    let _ = fs::create_dir_all(&dir);
    let path = PathBuf::from(&dir).join(name);
    let _ = write_png(&path, shot.w, shot.h, &shot.px);
}

fn write_png(path: &Path, w: u32, h: u32, px: &[Rgba8Pixel]) -> std::io::Result<()> {
    let mut raw = Vec::with_capacity(((w as usize) * 4 + 1) * h as usize);
    for y in 0..h {
        raw.push(0);
        for x in 0..w {
            let p = &px[(y * w + x) as usize];
            raw.extend_from_slice(&[p.r, p.g, p.b, p.a]);
        }
    }
    let mut z = vec![0x78, 0x01];
    let mut i = 0;
    while i < raw.len() {
        let end = (i + 65535).min(raw.len());
        let block = &raw[i..end];
        let last = end == raw.len();
        z.push(if last { 1 } else { 0 });
        let len = block.len() as u16;
        z.extend_from_slice(&len.to_le_bytes());
        z.extend_from_slice(&(!len).to_le_bytes());
        z.extend_from_slice(block);
        i = end;
    }
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in &raw {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    let adler = (b << 16) | a;
    z.extend_from_slice(&adler.to_be_bytes());
    let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
    let mut chunk = |kind: &[u8; 4], data: &[u8]| {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in &out[start..] {
            crc ^= byte as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        out.extend_from_slice(&(!crc).to_be_bytes());
    };
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(b"IHDR", &ihdr);
    chunk(b"IDAT", &z);
    chunk(b"IEND", &[]);
    fs::write(path, out)
}

fn luminance(c: (u8, u8, u8)) -> f32 {
    fn lin(v: u8) -> f32 {
        let c = v as f32 / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * lin(c.0) + 0.7152 * lin(c.1) + 0.0722 * lin(c.2)
}

fn contrast(a: (u8, u8, u8), b: (u8, u8, u8)) -> f32 {
    let la = luminance(a);
    let lb = luminance(b);
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Pixel in `region` with the highest WCAG contrast against `bg`.
fn strongest_pixel(
    shot: &Shot,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    bg: (u8, u8, u8),
) -> ((u8, u8, u8), f32) {
    let mut best = ((0u8, 0u8, 0u8), -1.0f32);
    for y in y0..y1.min(shot.h) {
        for x in x0..x1.min(shot.w) {
            let p = shot.at(x, y);
            if p.a < 200 {
                continue;
            }
            let c = (p.r, p.g, p.b);
            let ratio = contrast(c, bg);
            if ratio > best.1 {
                best = (c, ratio);
            }
        }
    }
    best
}

fn changed_pixels(a: &Shot, b: &Shot, x0: u32, y0: u32, x1: u32, y1: u32) -> usize {
    let mut n = 0;
    for y in y0..y1.min(a.h) {
        for x in x0..x1.min(a.w) {
            let p = a.at(x, y);
            let q = b.at(x, y);
            if (p.r as i32 - q.r as i32).abs()
                + (p.g as i32 - q.g as i32).abs()
                + (p.b as i32 - q.b as i32).abs()
                > 18
            {
                n += 1;
            }
        }
    }
    n
}

fn assert_placeholder_theme(
    label: &str,
    dark: &Shot,
    light: &Shot,
    dark_again: &Shot,
    region: (u32, u32, u32, u32),
    bg_dark: (u8, u8, u8),
    bg_light: (u8, u8, u8),
) {
    let (x0, y0, x1, y1) = region;
    let (dark_px, dark_contrast) = strongest_pixel(dark, x0, y0, x1, y1, bg_dark);
    let (light_px, light_contrast) = strongest_pixel(light, x0, y0, x1, y1, bg_light);
    let (again_px, again_contrast) = strongest_pixel(dark_again, x0, y0, x1, y1, bg_dark);

    assert!(
        dark_contrast >= 2.0,
        "{label}: dark placeholder icon must be visible, got {dark_px:?} contrast {dark_contrast:.2}"
    );
    assert!(
        light_contrast >= 3.0,
        "{label}: light theme placeholder icon must stay clearly visible (>=3:1), got {light_px:?} contrast {light_contrast:.2} (was {dark_px:?})"
    );
    // Theme switch must actually recolor the icon: pink accent in Graphite, green in Paper.
    assert!(
        dark_px.0 > dark_px.1 + 4,
        "{label}: dark placeholder tint should follow pink Graphite accent, got {dark_px:?}"
    );
    assert!(
        light_px.1 > light_px.0 + 8,
        "{label}: light placeholder tint should follow green Paper accent, got {light_px:?}"
    );
    assert!(
        again_px.0 > again_px.1 + 4 && again_contrast >= 2.0,
        "{label}: switching back to Graphite must restore the pink placeholder, got {again_px:?} contrast {again_contrast:.2}"
    );
    assert!(
        changed_pixels(dark, light, x0, y0, x1, y1) > 20,
        "{label}: placeholder icon pixels must change with the theme"
    );
}

#[test]
fn theme_switch_updates_track_placeholder_and_action_icons() {
    let _guard = SERIAL.lock().unwrap();
    init_platform();

    // ---- Home MediaCard placeholder note icons + mini player artwork ----
    let ui = build_ui("home");
    dump(&ui, "home_dark.png");
    let home_dark = snapshot(&ui);
    apply_theme(&ui, &PAPER);
    dump(&ui, "home_light.png");
    let home_light = snapshot(&ui);
    apply_theme(&ui, &GRAPHITE);
    dump(&ui, "home_dark_again.png");
    let home_dark_again = snapshot(&ui);

    // First card cover art is at x=104..260, y=168..324; note icon centered inside.
    assert_placeholder_theme(
        "home card",
        &home_dark,
        &home_light,
        &home_dark_again,
        (160, 224, 206, 270),
        GRAPHITE.surface_container_high,
        PAPER.surface_container_high,
    );
    // Mini player artwork at bottom-left (x=16..72, y=712..768 in a 780px window).
    assert_placeholder_theme(
        "mini player",
        &home_dark,
        &home_light,
        &home_dark_again,
        (31, 727, 59, 755),
        GRAPHITE.surface_variant,
        PAPER.surface_variant,
    );

    // ---- Library TrackRow: placeholder cover icon + heart/more action icons ----
    let ui = build_ui("library");
    dump(&ui, "library_dark.png");
    let lib_dark = snapshot(&ui);
    apply_theme(&ui, &PAPER);
    dump(&ui, "library_light.png");
    let lib_light = snapshot(&ui);
    apply_theme(&ui, &GRAPHITE);
    dump(&ui, "library_dark_again.png");
    let lib_dark_again = snapshot(&ui);
    assert_placeholder_theme(
        "track row",
        &lib_dark,
        &lib_light,
        &lib_dark_again,
        (112, 167, 140, 195),
        GRAPHITE.surface_container_high,
        PAPER.surface_container_high,
    );

    // Row action icons (heart / more-vert) use Theme.on-surface-variant; they must
    // stay legible against the page background in both themes.
    let (action_dark, action_dark_contrast) =
        strongest_pixel(&lib_dark, 1165, 155, 1245, 190, GRAPHITE.background);
    let (action_light, action_light_contrast) =
        strongest_pixel(&lib_light, 1165, 155, 1245, 190, PAPER.background);
    assert!(
        action_dark_contrast >= 4.5 && action_dark.0 > 120 && action_dark.1 > 120,
        "dark row action icons must be light and legible, got {action_dark:?} contrast {action_dark_contrast:.2}"
    );
    assert!(
        action_light_contrast >= 4.5 && action_light.0 < 120 && action_light.1 < 120,
        "light row action icons must be dark ink and legible, got {action_light:?} contrast {action_light_contrast:.2}"
    );
    assert!(
        changed_pixels(&lib_dark, &lib_light, 1165, 155, 1245, 190) > 20,
        "row action icon pixels must change with the theme"
    );

    // ---- Detail header artwork placeholder ----
    let ui = build_ui("detail");
    ui.set_detail_kind("playlist".into());
    ui.set_detail_title("Невесомость".into());
    ui.set_detail_subtitle("Лемиум".into());
    ui.set_detail_description("Playlist".into());
    let tracks = vec![
        card("d1", "Track Without Cover", false),
        card("d2", "Track With Cover", true),
    ];
    ui.set_detail_tracks(ModelRc::from(std::rc::Rc::new(VecModel::from(tracks))));
    tick(&ui, 220);
    let detail_dark = snapshot(&ui);
    apply_theme(&ui, &PAPER);
    dump(&ui, "detail_light.png");
    let detail_light = snapshot(&ui);
    apply_theme(&ui, &GRAPHITE);
    let detail_dark_again = snapshot(&ui);
    assert_placeholder_theme(
        "detail header",
        &detail_dark,
        &detail_light,
        &detail_dark_again,
        (635, 138, 725, 246),
        GRAPHITE.surface,
        PAPER.surface,
    );

    // ---- Compact Now Playing artwork placeholder ----
    let ui = build_ui("home");
    ui.set_now_visible(true);
    ui.set_now_maximized(false);
    tick(&ui, 220);
    let now_dark = snapshot(&ui);
    apply_theme(&ui, &PAPER);
    dump(&ui, "now_compact_light.png");
    let now_light = snapshot(&ui);
    apply_theme(&ui, &GRAPHITE);
    let now_dark_again = snapshot(&ui);
    assert_placeholder_theme(
        "now playing compact",
        &now_dark,
        &now_light,
        &now_dark_again,
        (1040, 150, 1120, 230),
        GRAPHITE.surface,
        PAPER.surface,
    );
}
