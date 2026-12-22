//! Headless layout, liquid physics, interaction and theme checks for the maximized Now Playing
//! bottom padding and the liquid-filled vertical volume vessel. Uses Slint's testing backend
//! with the Skia software rasterizer and a real `LiquidHost` driving the 16 ms simulation clock.
//!
//! Set `AIRA_VOLUME_LAYOUT_DUMP=<dir>` to export rendered PNG evidence frames.

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Once;
use std::time::Duration;

use aira_core::settings::ThemeMode;
use aira_core::theme::{liquid_control_tokens, Rgba, Theme, ThemeInput};
use aira_ui::liquid::{LiquidHost, TRACK_H, TRACK_W};
use aira_ui::{AppWindow, CardItem};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{
    ComponentHandle, Image, LogicalPosition, LogicalSize, ModelRc, Rgba8Pixel, SharedPixelBuffer,
    VecModel, Weak,
};

const SURFACE: (u8, u8, u8) = (0x06, 0x05, 0x0F);
const COVER: (u8, u8, u8) = (0, 210, 255);

const POP_W: f32 = 72.0;
const POP_H: f32 = 196.0;
const POP_X_MAX: f32 = 23.0;
const VESSEL_INSET_X: f32 = 18.0;
const VESSEL_INSET_Y: f32 = 20.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Px {
    r: u8,
    g: u8,
    b: u8,
    a: u8,
}

impl Px {
    fn near(self, rgb: (u8, u8, u8), tol: i32) -> bool {
        self.a == 255
            && (self.r as i32 - rgb.0 as i32).abs() <= tol
            && (self.g as i32 - rgb.1 as i32).abs() <= tol
            && (self.b as i32 - rgb.2 as i32).abs() <= tol
    }
}

fn solid_image(r: u8, g: u8, b: u8) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(16, 16);
    for px in buffer.make_mut_slice() {
        *px = Rgba8Pixel { r, g, b, a: 255 };
    }
    Image::from_rgba8(buffer)
}

fn queue() -> Vec<CardItem> {
    (0..8)
        .map(|i| CardItem {
            id: format!("q-{i}").into(),
            title: format!("Long queue track title {i} that must stay inside the right SidePane")
                .into(),
            subtitle: "Long artist name, second artist, third artist".into(),
            artists: "Long Artist Name".into(),
            cover: solid_image(220, 180, 40),
            is_round: false,
            liked: i == 0,
            disliked: false,
        })
        .collect()
}

static PLATFORM: Once = Once::new();

fn advance(ms: u64) {
    let steps = (ms / 16).max(1);
    for _ in 0..steps {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis((ms / steps).max(1)));
    }
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
}

fn settle_liquid(host: &LiquidHost) {
    // First tick starts the simulation, then advance in 16 ms frames until settled.
    for i in 0..600 {
        if i > 0 && !host.is_animating() {
            break;
        }
        advance(16);
    }
    assert!(
        !host.is_animating(),
        "liquid simulation must settle and stop its timer"
    );
}

fn build_ui(w: f32, h: f32) -> (AppWindow, LiquidHost) {
    PLATFORM.call_once(|| {
        let backend = i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: true,
                renderer_name: Some("skia".into()),
            },
        );
        slint::platform::set_platform(Box::new(backend)).expect("install testing platform");
    });

    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("search".into());
    ui.set_now_visible(true);
    ui.set_now_maximized(true);
    ui.set_now_track_id("track-volume".into());
    ui.set_now_title("Midnight City".into());
    ui.set_now_subtitle("M83".into());
    ui.set_now_artist("M83".into());
    ui.set_now_album("Hurry Up, We're Dreaming".into());
    ui.set_now_album_id("album-1".into());
    ui.set_now_author("M83".into());
    ui.set_now_author_subs("1 234 567 subscribers".into());
    ui.set_now_upload_date("2011-10-18".into());
    ui.set_now_view_count("123 456 789".into());
    ui.set_now_like_count("9 876".into());
    ui.set_now_dislike_count("12".into());
    ui.set_now_description("Description".into());
    ui.set_now_info_description("Info".into());
    ui.set_now_cover(solid_image(COVER.0, COVER.1, COVER.2));
    ui.set_np_tab("queue".into());
    ui.set_queue_items(ModelRc::new(VecModel::from(queue())));
    ui.set_is_playing(true);
    ui.set_position(42.0);
    ui.set_position_text("1:23".into());
    ui.set_duration_text("4:56".into());
    ui.set_volume(0.48);
    ui.set_volume_popover_open(false);
    ui.set_background_image_enabled(false);
    apply_theme(&ui, &preset_theme("graphite"));

    ui.show().expect("show AppWindow");
    ui.window().set_size(LogicalSize::new(w, h));
    let host = LiquidHost::new();
    host.attach_app(&ui);
    advance(250);
    (ui, host)
}

fn snapshot(ui: &AppWindow) -> (u32, u32, Vec<Px>) {
    let shot = ui.window().take_snapshot().expect("render snapshot");
    let (w, h) = (shot.width(), shot.height());
    let px = shot
        .as_slice()
        .iter()
        .map(|p| Px {
            r: p.r,
            g: p.g,
            b: p.b,
            a: p.a,
        })
        .collect();
    (w, h, px)
}

fn at(px: &[Px], w: u32, x: u32, y: u32) -> Px {
    px[(y * w + x) as usize]
}

fn bounds_where<F: Fn(Px) -> bool>(
    px: &[Px],
    w: u32,
    h: u32,
    x0: u32,
    x1: u32,
    y0: u32,
    y1: u32,
    pred: F,
) -> Option<(u32, u32, u32, u32)> {
    let mut bounds: Option<(u32, u32, u32, u32)> = None;
    for y in y0..y1.min(h) {
        for x in x0..x1.min(w) {
            if pred(at(px, w, x, y)) {
                bounds = Some(match bounds {
                    None => (x, x, y, y),
                    Some((minx, maxx, miny, maxy)) => {
                        (minx.min(x), maxx.max(x), miny.min(y), maxy.max(y))
                    }
                });
            }
        }
    }
    bounds
}

fn color_bounds(
    px: &[Px],
    w: u32,
    h: u32,
    color: (u8, u8, u8),
    x0: u32,
    x1: u32,
    y0: u32,
    y1: u32,
) -> Option<(u32, u32, u32, u32)> {
    bounds_where(px, w, h, x0, x1, y0, y1, |p| p.near(color, 1))
}

fn rgb_of(c: Rgba) -> (u8, u8, u8) {
    (c.r, c.g, c.b)
}

fn lerp_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    (f(a.0, b.0), f(a.1, b.1), f(a.2, b.2))
}

fn near_gradient(p: Px, top: (u8, u8, u8), bottom: (u8, u8, u8), tol: i32) -> bool {
    for i in 0..=24 {
        let t = i as f32 / 24.0;
        if p.near(lerp_rgb(top, bottom, t), tol) {
            return true;
        }
    }
    false
}

fn rel_luminance(rgb: (u8, u8, u8)) -> f32 {
    fn lin(ch: u8) -> f32 {
        let c = ch as f32 / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * lin(rgb.0) + 0.7152 * lin(rgb.1) + 0.0722 * lin(rgb.2)
}

fn contrast_rgb(a: (u8, u8, u8), b: (u8, u8, u8)) -> f32 {
    let la = rel_luminance(a);
    let lb = rel_luminance(b);
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

fn send_move(ui: &AppWindow, x: f32, y: f32) {
    ui.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(x, y),
    });
}

fn send_click(ui: &AppWindow, x: f32, y: f32) {
    let pos = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
    advance(15);
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button: PointerEventButton::Left,
    });
    advance(15);
}

fn send_right_click(ui: &AppWindow, x: f32, y: f32) {
    let pos = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Right,
    });
    advance(10);
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button: PointerEventButton::Right,
    });
    advance(10);
}

fn dump_dir() -> Option<PathBuf> {
    std::env::var_os("AIRA_VOLUME_LAYOUT_DUMP").map(PathBuf::from)
}

fn dump(ui: &AppWindow, file_name: &str) {
    let Some(dir) = dump_dir() else { return };
    fs::create_dir_all(&dir).expect("create dump dir");
    let (w, h, px) = snapshot(ui);
    write_png(&dir.join(file_name), w, h, &px).expect("write snapshot png");
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn write_png(path: &Path, w: u32, h: u32, px: &[Px]) -> std::io::Result<()> {
    let mut raw = Vec::with_capacity(((w as usize) * 4 + 1) * h as usize);
    for y in 0..h {
        raw.push(0);
        for x in 0..w {
            let p = px[(y * w + x) as usize];
            raw.extend_from_slice(&[p.r, p.g, p.b, p.a]);
        }
    }
    let mut zlib = vec![0x78, 0x01];
    let mut chunks = raw.chunks(65535).peekable();
    while let Some(chunk) = chunks.next() {
        let last = chunks.peek().is_none();
        zlib.push(if last { 1 } else { 0 });
        let len = chunk.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(chunk);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut out = Vec::new();
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    png_chunk(&mut out, b"IHDR", &ihdr);
    png_chunk(&mut out, b"IDAT", &zlib);
    png_chunk(&mut out, b"IEND", &[]);
    fs::write(path, out)
}

fn region_diff(a: &[Px], b: &[Px], w: u32, x0: u32, x1: u32, y0: u32, y1: u32) -> u64 {
    let mut diff = 0u64;
    for y in y0..y1 {
        for x in x0..x1 {
            let i = (y * w + x) as usize;
            diff += (a[i].r as i32 - b[i].r as i32).unsigned_abs() as u64
                + (a[i].g as i32 - b[i].g as i32).unsigned_abs() as u64
                + (a[i].b as i32 - b[i].b as i32).unsigned_abs() as u64;
        }
    }
    diff
}

fn apply_theme(ui: &AppWindow, theme: &Theme) {
    let c = &theme.colors;
    let col = |v: Rgba| slint::Color::from_argb_u8(v.a, v.r, v.g, v.b);
    ui.set_theme_background(col(c.background));
    ui.set_theme_surface(col(c.surface));
    ui.set_theme_surface_container_high(col(c.surface_container_high));
    ui.set_theme_primary(col(c.primary));
    ui.set_theme_primary_container(col(c.primary_container));
    ui.set_theme_on_primary(col(c.on_primary));
    ui.set_theme_on_primary_container(col(c.on_primary_container));
    ui.set_theme_on_surface(col(c.on_surface));
    ui.set_theme_on_surface_variant(col(c.on_surface_variant));
    let t = liquid_control_tokens(theme);
    ui.set_theme_volume_card(col(t.card));
    ui.set_theme_volume_vessel(col(t.vessel));
    ui.set_theme_volume_liquid_top(col(t.liquid_top));
    ui.set_theme_volume_liquid_bottom(col(t.liquid_bottom));
    ui.set_theme_volume_meniscus(col(t.meniscus));
    ui.set_theme_volume_icon_accent(col(t.icon_accent));
    ui.set_theme_volume_icon_on_open(col(t.icon_on_open));
    ui.set_theme_volume_shadow(col(t.shadow));
    ui.set_theme_dark(theme.dark);
}

fn preset_theme(id: &str) -> Theme {
    let (bg, surface, text, primary, mode) = match id {
        "graphite" => ("#0F0E27", "#06050F", "#F2F2F2", "#FDC5E2", ThemeMode::Dark),
        "midnight" => ("#0A1020", "#121A2E", "#E8EEF9", "#4C8DFF", ThemeMode::Dark),
        "paper" => ("#FAFAF7", "#F1F1EC", "#1F1F1F", "#2D6A4F", ThemeMode::Light),
        _ => unreachable!(),
    };
    Theme::derive(&ThemeInput {
        mode,
        primary: primary.into(),
        background: bg.into(),
        surface: surface.into(),
        text: text.into(),
        secondary_text: "auto".into(),
    })
}

fn liquid_bounds(
    px: &[Px],
    w: u32,
    h: u32,
    vessel_x: u32,
    vessel_y: u32,
    top: (u8, u8, u8),
    bottom: (u8, u8, u8),
    tol: i32,
) -> Option<(u32, u32, u32, u32)> {
    bounds_where(
        px,
        w,
        h,
        vessel_x,
        vessel_x + TRACK_W as u32,
        vessel_y,
        vessel_y + TRACK_H as u32,
        |p| near_gradient(p, top, bottom, tol),
    )
}

/// Surface row at a given vessel column: first liquid pixel scanning downward.
fn surface_y_at(
    px: &[Px],
    w: u32,
    x: u32,
    vessel_y: u32,
    top: (u8, u8, u8),
    bottom: (u8, u8, u8),
) -> Option<u32> {
    for y in vessel_y..vessel_y + TRACK_H as u32 {
        if near_gradient(at(px, w, x, y), top, bottom, 14) {
            return Some(y);
        }
    }
    None
}

#[test]
fn now_playing_liquid_volume_layout_and_interactions() {
    check_maximized_layout_and_liquid_geometry();
    liquid_wave_inertia_decay_and_timer_idle();
    volume_trigger_gestures_and_popover_interactions();
    mini_player_bar_reuses_liquid_volume_popover();
    liquid_theme_tokens_render_across_presets_and_custom_palettes();
}

fn check_maximized_layout_and_liquid_geometry() {
    // Source-level guard: no bottom button component/row, no knob, no borders/hardcoded hexes.
    let src = include_str!("../ui/app.slint");
    assert!(
        !src.contains("component VolumeRoundButton"),
        "old round button row must be removed"
    );
    assert!(
        !src.contains("root.down-label"),
        "old down-label must be removed"
    );
    assert!(
        !src.contains("root.up-label"),
        "old up-label must be removed"
    );
    let start = src
        .find("component VolumePopover inherits Rectangle")
        .expect("VolumePopover");
    let end = src[start..]
        .find("// Now Playing panel")
        .map(|i| start + i)
        .expect("Now Playing panel marker");
    let popover_src = &src[start..end];
    assert!(
        popover_src.contains("clip: true"),
        "vessel must clip the liquid"
    );
    assert!(
        popover_src.contains("Liquid.fill-path"),
        "liquid fill path must be wired"
    );
    assert!(
        popover_src.contains("Liquid.meniscus-path"),
        "meniscus highlight must be wired"
    );
    assert!(
        !popover_src.contains("border-width"),
        "no stacked border/outline on vessel/card"
    );
    assert!(
        !popover_src.contains("thumb"),
        "no separate thumb/knob in the liquid vessel"
    );
    assert!(
        !popover_src.contains('#'),
        "no hardcoded hex colours in liquid volume components"
    );

    let graphite = preset_theme("graphite");
    let tokens = liquid_control_tokens(&graphite);
    let card = rgb_of(tokens.card);
    let vessel = rgb_of(tokens.vessel);
    let top = rgb_of(tokens.liquid_top);
    let bottom = rgb_of(tokens.liquid_bottom);

    for (w, h) in [(1300.0f32, 818.0f32), (2018.0f32, 1063.0f32)] {
        let (ui, host) = build_ui(w, h);
        let tag = format!("{}x{}", w as u32, h as u32);
        dump(&ui, &format!("np_{tag}_closed.png"));
        let (sw, sh, px) = snapshot(&ui);
        assert_eq!((sw, sh), (w as u32, h as u32));

        // Right SidePane card ends at the Kotlin 32 dp bottom padding instead of the window edge.
        let (rx0, rx1, ry0, ry1) = color_bounds(&px, sw, sh, SURFACE, 200, sw, 64, sh)
            .expect("right SidePane surface card must be visible");
        let right_left = rx0;
        let right_right = rx1 + 1;
        let content_w = w - 80.0 - 56.0;
        let expected_right = content_w * 0.575;
        let expected_right_x = 40.0 + content_w * 0.425 + 56.0;
        println!(
            "[{tag}] pane x=[{right_left},{right_right}) y=[{ry0},{}) expected x={expected_right_x:.1} w={expected_right:.1}",
            ry1 + 1
        );
        assert!(
            (right_right - right_left) as f32 - expected_right <= 3.0
                && (right_left as f32 - expected_right_x).abs() <= 3.0
        );
        assert_eq!(ry0, 64, "body starts under the 64dp header");
        assert_eq!(
            ry1 + 1,
            sh - 32,
            "right pane must stop 32 px above the bottom edge at {tag}"
        );

        // Artwork stays a contained square inside the left column.
        let (ax0, ax1, ay0, ay1) = color_bounds(&px, sw, sh, COVER, 0, right_left - 56, 0, sh)
            .expect("cover must be visible");
        let aw = ax1 - ax0 + 1;
        let ah = ay1 - ay0 + 1;
        assert!(aw.abs_diff(ah) <= 2, "artwork must stay square at {tag}");
        assert!(
            ax0 >= 40 && ax1 < right_left - 56,
            "artwork stays in left column at {tag}"
        );
        assert!(
            ay0 >= 64 && ay1 < sh - 32,
            "artwork stays above bottom padding at {tag}"
        );

        let info_block_h = (sh - 32) - (ay1 + 1);
        assert!(
            info_block_h >= 200,
            "track info + controls below artwork need breathing room at {tag}: got {info_block_h}px"
        );
        let bottom_strip_white = color_bounds(
            &px,
            sw,
            sh,
            (0xF2, 0xF2, 0xF2),
            0,
            right_left - 56,
            sh - 32,
            sh,
        );
        assert!(
            bottom_strip_white.is_none(),
            "left player controls must leave the 32 px bottom padding empty at {tag}: {bottom_strip_white:?}"
        );

        assert!(
            !ui.get_volume_popover_open(),
            "closed popover must not be open at {tag}"
        );
        let idle_ticks = host.tick_count();
        ui.set_volume_popover_open(true);
        advance(250);
        assert_eq!(
            host.tick_count(),
            idle_ticks,
            "opening a settled popover must not start the liquid timer at {tag}"
        );
        assert!(!host.is_animating(), "timer must be idle at rest at {tag}");
        dump(&ui, &format!("np_{tag}_volume_open.png"));
        let (ow, oh, opx) = snapshot(&ui);
        assert_eq!((ow, oh), (sw, sh));

        let pop_x = POP_X_MAX;
        let pop_y = h - 274.0;
        let vessel_x = (pop_x + VESSEL_INSET_X) as u32;
        let vessel_y = (pop_y + VESSEL_INSET_Y) as u32;
        let vessel_yf = vessel_y as f32;

        // Compact 72x196 card, no outline, no bottom button row / knob.
        let card_bounds = color_bounds(
            &opx,
            ow,
            oh,
            card,
            (pop_x - 16.0).max(0.0) as u32,
            (pop_x + POP_W + 16.0) as u32,
            (pop_y - 16.0).max(0.0) as u32,
            oh,
        )
        .expect("volume card visible");
        assert_eq!(
            (card_bounds.0 as f32, card_bounds.2 as f32),
            (pop_x, pop_y),
            "card origin at {tag}"
        );
        assert_eq!(
            (card_bounds.1 - card_bounds.0 + 1) as f32,
            POP_W,
            "card width at {tag}"
        );
        assert_eq!(
            (card_bounds.3 - card_bounds.2 + 1) as f32,
            POP_H,
            "card height at {tag}"
        );
        let below = color_bounds(
            &opx,
            ow,
            oh,
            card,
            pop_x as u32,
            (pop_x + POP_W) as u32,
            (pop_y + POP_H + 1.0) as u32,
            oh,
        );
        assert!(
            below.is_none(),
            "no button row/profile below card at {tag}: {below:?}"
        );
        // No old light circular thumb anywhere in the vessel/card area.
        let knob = color_bounds(
            &opx,
            ow,
            oh,
            (0xF2, 0xF2, 0xF2),
            pop_x as u32,
            (pop_x + POP_W) as u32,
            pop_y as u32,
            (pop_y + POP_H) as u32,
        );
        assert!(
            knob.is_none(),
            "liquid vessel must not draw a separate knob at {tag}: {knob:?}"
        );
        // No border/outline around the card: card colour reaches the padding directly.
        assert!(
            at(&opx, ow, pop_x as u32 + 2, pop_y as u32 + 98).near(card, 2),
            "card surface must have no extra outline at {tag}"
        );
        assert!(
            at(&opx, ow, vessel_x - 1, vessel_y + 40).near(card, 3),
            "vessel must not add an outline border at {tag}"
        );

        // 0 / 25 / 50 / 100% geometry.
        for (level, label) in [(0.0f32, "0%"), (0.25, "25%"), (0.5, "50%"), (1.0, "100%")] {
            ui.set_volume(level);
            advance(16);
            settle_liquid(&host);
            let (_, _, lpx) = snapshot(&ui);
            let lb = liquid_bounds(&lpx, ow, oh, vessel_x, vessel_y, top, bottom, 14);
            if label == "0%" {
                assert!(
                    lb.is_none(),
                    "0% vessel must be completely empty: {lb:?} at {tag}"
                );
                // Vessel itself stays rendered (clean rounded empty capsule).
                assert!(
                    at(&lpx, ow, vessel_x + 18, vessel_y + 60).near(vessel, 2),
                    "empty vessel should show vessel token background at {tag}"
                );
                continue;
            }
            let b = lb.unwrap_or_else(|| panic!("{label} liquid must be visible at {tag}"));
            let h_px = (b.3 - b.2 + 1) as f32;
            let expected_h = TRACK_H * level;
            println!("[{tag}] liquid {label} bounds={b:?} h={h_px}");
            assert!(
                (h_px - expected_h).abs() <= 5.0,
                "{label} liquid height ~{expected_h:.1} at {tag}: got {h_px} ({b:?})"
            );
            assert!(
                (b.3 as f32 - (vessel_yf + TRACK_H - 1.0)).abs() <= 3.0,
                "{label} liquid anchored to vessel bottom at {tag}: {b:?}"
            );
            if label == "100%" {
                assert!(
                    (b.2 as f32 - vessel_yf).abs() <= 2.0,
                    "100% liquid reaches vessel top at {tag}: {b:?}"
                );
                // Top-rounded capsule clipping: corner pixel stays card, top centre is liquid.
                assert!(
                    at(&lpx, ow, vessel_x + 1, vessel_y + 1).near(card, 4),
                    "100% fill must respect rounded top corner at {tag}"
                );
                assert!(
                    near_gradient(at(&lpx, ow, vessel_x + 18, vessel_y + 1), top, bottom, 20),
                    "100% fill reaches top centre at {tag}"
                );
            } else {
                let surface_y = vessel_yf + TRACK_H * (1.0 - level);
                let above = at(&lpx, ow, vessel_x + 18, (surface_y - 10.0) as u32);
                assert!(
                    above.near(vessel, 4),
                    "{label} liquid must not overflow above its surface at {tag}: {above:?}"
                );
                // Liquid spans nearly the full vessel width just under the surface (no knob).
                let row_y = (surface_y + 12.0) as u32;
                let width = (vessel_x..vessel_x + TRACK_W as u32)
                    .filter(|&x| near_gradient(at(&lpx, ow, x, row_y), top, bottom, 20))
                    .count();
                assert!(
                    width >= 30,
                    "{label} liquid should fill vessel width at {tag}: {width}px"
                );
            }
        }
        // Leave at 48% flat for evidence snapshot consistency.
        ui.set_volume(0.48);
        advance(16);
        settle_liquid(&host);
        ui.set_volume_popover_open(false);
        advance(20);
    }
}

fn liquid_wave_inertia_decay_and_timer_idle() {
    let (w, h) = (1300.0f32, 818.0f32);
    let (ui, host) = build_ui(w, h);
    let graphite = preset_theme("graphite");
    let tokens = liquid_control_tokens(&graphite);
    let top = rgb_of(tokens.liquid_top);
    let bottom = rgb_of(tokens.liquid_bottom);
    let pop_y = h - 274.0;
    let vessel_x = (POP_X_MAX + VESSEL_INSET_X) as u32;
    let vessel_y = (pop_y + VESSEL_INSET_Y) as u32;

    // Hidden changes snap and never tick: 0 timer activity while closed.
    let ticks_hidden = host.tick_count();
    ui.set_volume(0.2);
    advance(200);
    assert_eq!(
        host.tick_count(),
        ticks_hidden,
        "closed popover must not tick"
    );
    assert!(!host.is_animating());

    ui.set_volume_popover_open(true);
    advance(60);
    assert_eq!(
        host.tick_count(),
        ticks_hidden,
        "opening settled vessel stays idle"
    );
    settle_liquid(&host);
    let (_, _, flat_px) = snapshot(&ui);
    let flat_lb = liquid_bounds(
        &flat_px, w as u32, h as u32, vessel_x, vessel_y, top, bottom, 14,
    )
    .expect("20% liquid visible");
    let flat_h = (flat_lb.3 - flat_lb.2 + 1) as f32;

    // Rapid target change sloshes/tilts, then decays to a flat surface and stops the timer.
    ui.set_volume(0.85);
    advance(16);
    assert!(
        host.is_animating(),
        "target change must start the active-only timer"
    );
    advance(80);
    let sim_mid = host.sim();
    assert!(
        sim_mid.slope().abs() > 0.2 || sim_mid.wave_amplitude().abs() > 0.2,
        "rapid change must excite slosh/wave: slope={} wave={}",
        sim_mid.slope(),
        sim_mid.wave_amplitude()
    );
    let (_, _, wave_px) = snapshot(&ui);
    let mid_ys: Vec<u32> = (vessel_x + 6..vessel_x + 30)
        .filter_map(|x| surface_y_at(&wave_px, w as u32, x, vessel_y, top, bottom))
        .collect();
    assert!(!mid_ys.is_empty());
    let mid_range = mid_ys.iter().max().unwrap() - mid_ys.iter().min().unwrap();
    println!(
        "wave frame surface range={mid_range}px y_min={} y_max={}",
        mid_ys.iter().min().unwrap(),
        mid_ys.iter().max().unwrap()
    );
    assert!(
        mid_range >= 1,
        "live meniscus wave should visibly tilt/wave mid-flight"
    );
    assert!(
        host.tick_count() > ticks_hidden,
        "timer ticked while liquid moved"
    );

    let ticks_moving = host.tick_count();
    settle_liquid(&host);
    let ticks_settled = host.tick_count();
    assert!(
        ticks_settled > ticks_moving,
        "liquid took multiple frames to damp"
    );
    let (_, _, settled_px) = snapshot(&ui);
    let settled_lb = liquid_bounds(
        &settled_px,
        w as u32,
        h as u32,
        vessel_x,
        vessel_y,
        top,
        bottom,
        14,
    )
    .expect("85% liquid visible");
    let settled_h = (settled_lb.3 - settled_lb.2 + 1) as f32;
    assert!(
        settled_h > flat_h + 60.0,
        "85% liquid rises above 20%: {flat_h} -> {settled_h}"
    );
    let settled_ys: Vec<u32> = (vessel_x + 6..vessel_x + 30)
        .filter_map(|x| surface_y_at(&settled_px, w as u32, x, vessel_y, top, bottom))
        .collect();
    let settled_range = settled_ys.iter().max().unwrap() - settled_ys.iter().min().unwrap();
    assert!(
        settled_range <= 1,
        "surface must decay to flat horizontal after input stops: range={settled_range} y={settled_ys:?}"
    );
    // Idle timer: no further ticks while settled/open, and none after close.
    advance(320);
    assert_eq!(
        host.tick_count(),
        ticks_settled,
        "timer must stay stopped when settled"
    );
    assert!(
        !host.is_animating(),
        "animating flag must clear when settled"
    );

    ui.set_volume_popover_open(false);
    advance(40);
    ui.set_volume(0.5);
    advance(120);
    assert_eq!(
        host.tick_count(),
        ticks_settled,
        "closed vessel changes never tick"
    );
    ui.set_volume_popover_open(true);
    advance(60);
    assert_eq!(
        host.tick_count(),
        ticks_settled,
        "reopening settled vessel stays idle"
    );
    ui.set_volume_popover_open(false);
    advance(20);
}

fn volume_trigger_gestures_and_popover_interactions() {
    let (w, h) = (1300.0f32, 818.0f32);
    let (ui, host) = build_ui(w, h);
    let events: Rc<RefCell<Vec<f32>>> = Rc::new(RefCell::new(Vec::new()));
    let weak: Weak<AppWindow> = ui.as_weak();
    let ev = events.clone();
    ui.on_set_volume(move |v| {
        ev.borrow_mut().push(v);
        if let Some(ui) = weak.upgrade() {
            ui.set_volume(v);
        }
    });
    let shortcuts: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let sc = shortcuts.clone();
    ui.on_shortcut(move |name| sc.borrow_mut().push(name.to_string()));
    let last = || *events.borrow().last().unwrap_or(&-1.0);
    let shortcuts_len = || shortcuts.borrow().len();

    let trigger = (59.0f32, h - 51.0f32);
    let pop_y = h - 274.0;
    let vessel_x = POP_X_MAX + VESSEL_INSET_X;
    let vessel_y = pop_y + VESSEL_INSET_Y;
    let vessel_center = (vessel_x + VESSEL_W_F / 2.0, vessel_y + TRACK_H / 2.0);

    // ---- Short click toggles mute (host shortcut) and never opens the popover ----
    send_move(&ui, trigger.0, trigger.1);
    advance(20);
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: LogicalPosition::new(trigger.0, trigger.1),
        button: PointerEventButton::Left,
    });
    advance(30);
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: LogicalPosition::new(trigger.0, trigger.1),
        button: PointerEventButton::Left,
    });
    advance(30);
    assert_eq!(shortcuts.borrow().last().map(String::as_str), Some("mute"));
    assert!(
        !ui.get_volume_popover_open(),
        "short click must not open popover"
    );
    // Icon crossfade/scale frames (native Slint 180 ms animation).
    advance(250);
    let (sw, _sh, start_px) = snapshot(&ui);
    ui.set_volume(0.0);
    advance(64);
    let (_, _, mid_px) = snapshot(&ui);
    advance(260);
    let (_, _, end_px) = snapshot(&ui);
    let (tx0, tx1) = ((trigger.0 - 19.0) as u32, (trigger.0 + 19.0) as u32);
    let (ty0, ty1) = ((trigger.1 - 19.0) as u32, (trigger.1 + 19.0) as u32);
    let d_start_mid = region_diff(&start_px, &mid_px, sw, tx0, tx1, ty0, ty1);
    let d_mid_end = region_diff(&mid_px, &end_px, sw, tx0, tx1, ty0, ty1);
    let d_start_end = region_diff(&start_px, &end_px, sw, tx0, tx1, ty0, ty1);
    println!("trigger mute frames diff start/mid={d_start_mid} mid/end={d_mid_end} start/end={d_start_end}");
    assert!(d_start_end > 120, "muted glyph must differ: {d_start_end}");
    assert!(
        d_start_mid > 20 && d_mid_end > 20,
        "muted <-> unmuted icon must crossfade/scale over 180 ms: {d_start_mid} / {d_mid_end}"
    );
    ui.set_volume(0.48);
    advance(650);
    send_move(&ui, 640.0, 300.0);
    advance(30);

    // ---- Hover ~200 ms opens the liquid popover ----
    send_move(&ui, trigger.0, trigger.1);
    advance(90);
    assert!(
        !ui.get_volume_popover_open(),
        "hover under 200 ms must not open yet"
    );
    advance(150);
    assert!(
        ui.get_volume_popover_open(),
        "hover ~200 ms opens the popover"
    );
    assert_eq!(shortcuts_len(), 1, "hover open must not toggle mute");
    send_move(&ui, vessel_center.0, vessel_center.1);
    advance(40);
    assert!(ui.get_volume_popover_open());
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    advance(20);
    assert!(!ui.get_volume_popover_open(), "Esc closes volume popover");
    send_move(&ui, 640.0, 300.0);
    advance(30);

    // ---- Press-and-hold ~280 ms opens; release must not toggle mute ----
    send_move(&ui, trigger.0, trigger.1);
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: LogicalPosition::new(trigger.0, trigger.1),
        button: PointerEventButton::Left,
    });
    advance(150);
    assert!(
        !ui.get_volume_popover_open(),
        "press-and-hold must wait for 280 ms (hover paused while pressed)"
    );
    advance(170);
    assert!(
        ui.get_volume_popover_open(),
        "press-and-hold ~280 ms opens the liquid popover"
    );
    let sc_before_release = shortcuts_len();
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: LogicalPosition::new(trigger.0, trigger.1),
        button: PointerEventButton::Left,
    });
    advance(40);
    assert_eq!(
        shortcuts_len(),
        sc_before_release,
        "long-press release must not toggle mute"
    );
    assert!(
        ui.get_volume_popover_open(),
        "long-press popover stays open on release"
    );
    ui.set_volume_popover_open(false);
    advance(20);
    send_move(&ui, 640.0, 300.0);
    advance(30);

    // ---- Right-click trigger toggles mute without opening ----
    let ev_before = events.borrow().len();
    let sc_before = shortcuts_len();
    send_right_click(&ui, trigger.0, trigger.1);
    assert_eq!(shortcuts.borrow().last().map(String::as_str), Some("mute"));
    assert_eq!(shortcuts_len(), sc_before + 1);
    assert_eq!(
        events.borrow().len(),
        ev_before,
        "right-click trigger does not emit set-volume"
    );
    assert!(
        !ui.get_volume_popover_open(),
        "right-click trigger must not open popover"
    );
    advance(260);
    assert!(!ui.get_volume_popover_open(), "right-click hover not armed");
    send_move(&ui, 640.0, 300.0);
    advance(30);

    // ---- Wheel over closed trigger adjusts ±5% without opening ----
    let events_before_wheel = events.borrow().len();
    send_move(&ui, trigger.0, trigger.1);
    let tpos = LogicalPosition::new(trigger.0, trigger.1);
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position: tpos,
        delta_x: 0.0,
        delta_y: -120.0,
    });
    advance(20);
    assert_eq!(events.borrow().len(), events_before_wheel + 1);
    assert!(
        (last() - 0.53).abs() < 0.011,
        "wheel over trigger raises volume 0.48 -> 0.53, got {}",
        last()
    );
    send_move(&ui, 640.0, 300.0);
    advance(30);
    ui.set_volume(0.48);
    events.borrow_mut().clear();
    advance(30);

    // ---- Open liquid popover, then wheel / click / drag the vessel ----
    ui.set_volume_popover_open(true);
    advance(60);
    let pos = LogicalPosition::new(vessel_center.0, vessel_center.1);
    send_move(&ui, vessel_center.0, vessel_center.1);
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position: pos,
        delta_x: 0.0,
        delta_y: -120.0,
    });
    advance(20);
    assert!(
        (last() - 0.53).abs() < 0.011,
        "wheel up over vessel raises volume 0.48 -> 0.53, got {}",
        last()
    );
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position: pos,
        delta_x: 0.0,
        delta_y: 120.0,
    });
    advance(20);
    assert!(
        (last() - 0.48).abs() < 0.011,
        "wheel down over vessel lowers volume 0.53 -> 0.48, got {}",
        last()
    );
    assert!(
        ui.get_volume_popover_open(),
        "wheel must not dismiss the popover"
    );

    let drag_start = LogicalPosition::new(vessel_center.0, vessel_y + TRACK_H / 2.0);
    send_move(&ui, vessel_center.0, vessel_y + TRACK_H / 2.0);
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: drag_start,
        button: PointerEventButton::Left,
    });
    advance(10);
    let drag_top = LogicalPosition::new(vessel_center.0, vessel_y + 20.0);
    send_move(&ui, drag_top.x, drag_top.y);
    advance(20);
    let top_val = last();
    assert!(
        (top_val - (1.0 - 20.0 / TRACK_H)).abs() < 0.03,
        "drag toward vessel top maps to ~87%, got {top_val}"
    );
    let drag_bottom = LogicalPosition::new(vessel_center.0, vessel_y + 152.0);
    send_move(&ui, drag_bottom.x, drag_bottom.y);
    advance(20);
    let bottom_val = last();
    assert!(
        (bottom_val - (1.0 - 152.0 / TRACK_H)).abs() < 0.03,
        "drag toward vessel bottom maps to ~3%, got {bottom_val}"
    );
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: drag_bottom,
        button: PointerEventButton::Left,
    });
    advance(30);
    assert!(ui.get_volume_popover_open(), "dragging keeps popover open");
    settle_liquid(&host);

    send_click(&ui, vessel_center.0, vessel_center.1);
    assert!(
        (last() - 0.5).abs() < 0.03,
        "click at vessel middle sets ~50%, got {}",
        last()
    );
    ui.set_volume(0.48);
    advance(16);
    settle_liquid(&host);
    events.borrow_mut().clear();

    // Right-click on the card body mutes/unmutes; liquid drains/rises over animation frames.
    let graphite = preset_theme("graphite");
    let tokens = liquid_control_tokens(&graphite);
    let top = rgb_of(tokens.liquid_top);
    let bottom = rgb_of(tokens.liquid_bottom);
    let vx = vessel_x as u32;
    let vy = vessel_y as u32;
    send_right_click(&ui, vessel_center.0, pop_y + 10.0);
    assert_eq!(last(), 0.0, "right-click card body mutes");
    assert!(
        ui.get_volume_popover_open(),
        "right-click mute keeps popover open"
    );
    advance(80);
    let (_, _, mid_drain_px) = snapshot(&ui);
    let mid_drain = liquid_bounds(&mid_drain_px, w as u32, h as u32, vx, vy, top, bottom, 14);
    assert!(
        mid_drain.is_some(),
        "mute drains the liquid smoothly with inertia (mid frame still has liquid)"
    );
    settle_liquid(&host);
    let (_, _, empty_px) = snapshot(&ui);
    assert!(
        liquid_bounds(&empty_px, w as u32, h as u32, vx, vy, top, bottom, 14).is_none(),
        "muted vessel drains completely to 0%"
    );
    send_right_click(&ui, vessel_center.0, pop_y + 10.0);
    assert!(
        (last() - 0.48).abs() < 0.011,
        "second right-click restores last audible 0.48, got {}",
        last()
    );
    advance(80);
    let (_, _, mid_rise_px) = snapshot(&ui);
    let mid_rise = liquid_bounds(&mid_rise_px, w as u32, h as u32, vx, vy, top, bottom, 14);
    assert!(mid_rise.is_some(), "unmute rises smoothly through frames");
    settle_liquid(&host);
    let (_, _, full_px) = snapshot(&ui);
    let full_rise = liquid_bounds(&full_px, w as u32, h as u32, vx, vy, top, bottom, 14)
        .expect("unmuted liquid restored");
    assert!(
        (full_rise.3 - full_rise.2 + 1) as f32 > 55.0,
        "unmuted liquid returns to 48% height: {full_rise:?}"
    );
    // Right-click directly on the vessel also toggles mute without closing.
    send_right_click(&ui, vessel_center.0, vessel_center.1);
    assert_eq!(last(), 0.0, "right-click vessel mutes");
    send_right_click(&ui, vessel_center.0, vessel_center.1);
    assert!((last() - 0.48).abs() < 0.011);
    ui.set_volume(0.48);
    advance(16);
    settle_liquid(&host);

    // Outside click dismisses without changing volume or triggering underlying controls.
    let before = events.borrow().len();
    send_click(&ui, 640.0, 300.0);
    assert!(
        !ui.get_volume_popover_open(),
        "click outside closes volume popover"
    );
    assert_eq!(
        events.borrow().len(),
        before,
        "outside dismiss must not adjust volume"
    );
    send_move(&ui, 640.0, 300.0);
    advance(20);

    // Esc dismisses.
    ui.set_volume_popover_open(true);
    advance(20);
    assert!(ui.get_volume_popover_open());
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    advance(20);
    assert!(!ui.get_volume_popover_open(), "Esc closes volume popover");

    // Keyboard volume shortcuts keep firing.
    let shortcuts_before = shortcuts.borrow().len();
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::UpArrow.into(),
    });
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::DownArrow.into(),
    });
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: "m".into() });
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: "M".into() });
    advance(10);
    assert_eq!(
        &shortcuts.borrow()[shortcuts_before..],
        &["volume-up", "volume-down", "mute", "mute"],
        "volume keyboard shortcuts must remain mapped"
    );

    // Leaving maximized closes the popover.
    ui.set_volume_popover_open(true);
    advance(20);
    assert!(ui.get_volume_popover_open());
    ui.set_now_maximized(false);
    advance(30);
    assert!(
        !ui.get_volume_popover_open(),
        "leaving maximized Now Playing closes volume popover"
    );
    assert!(!ui.get_mini_volume_open(), "mini popover stays closed");
}

const VESSEL_W_F: f32 = 36.0;

fn mini_player_bar_reuses_liquid_volume_popover() {
    let (w, h) = (1280.0f32, 780.0f32);
    let (ui, host) = build_ui(w, h);
    ui.set_now_visible(false);
    ui.set_now_maximized(false);
    advance(160);
    dump(&ui, "mini_bar_closed.png");

    let events: Rc<RefCell<Vec<f32>>> = Rc::new(RefCell::new(Vec::new()));
    let weak: Weak<AppWindow> = ui.as_weak();
    let ev = events.clone();
    ui.on_set_volume(move |v| {
        ev.borrow_mut().push(v);
        if let Some(ui) = weak.upgrade() {
            ui.set_volume(v);
        }
    });
    let shortcuts: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let sc = shortcuts.clone();
    ui.on_shortcut(move |name| sc.borrow_mut().push(name.to_string()));
    let last = || *events.borrow().last().unwrap_or(&-1.0);

    let trigger = (w - 72.0, h - 42.0);
    let pop_x = w - 108.0;
    let pop_y = h - 264.0;

    send_right_click(&ui, trigger.0, trigger.1);
    assert_eq!(shortcuts.borrow().last().map(String::as_str), Some("mute"));
    assert!(
        !ui.get_mini_volume_open(),
        "right-click MiniPlayerBar trigger must not open"
    );
    send_move(&ui, 200.0, 200.0);
    advance(30);
    send_click(&ui, trigger.0, trigger.1);
    assert_eq!(
        shortcuts.borrow().len(),
        2,
        "short click on MiniPlayerBar trigger toggles mute"
    );
    assert!(
        !ui.get_mini_volume_open(),
        "short click must not open MiniPlayerBar popover"
    );
    send_move(&ui, 200.0, 200.0);
    advance(30);

    send_move(&ui, trigger.0, trigger.1);
    advance(90);
    assert!(!ui.get_mini_volume_open());
    advance(150);
    assert!(
        ui.get_mini_volume_open(),
        "hover opens MiniPlayerBar liquid popover"
    );
    dump(&ui, "mini_bar_volume_open.png");
    let (sw, sh, px) = snapshot(&ui);
    assert_eq!((sw, sh), (w as u32, h as u32));

    let graphite = preset_theme("graphite");
    let tokens = liquid_control_tokens(&graphite);
    let card = rgb_of(tokens.card);
    let top = rgb_of(tokens.liquid_top);
    let bottom = rgb_of(tokens.liquid_bottom);
    let card_bounds = color_bounds(
        &px,
        sw,
        sh,
        card,
        (pop_x - 12.0) as u32,
        (pop_x + POP_W + 12.0) as u32,
        (pop_y - 12.0) as u32,
        (pop_y + POP_H + 12.0) as u32,
    )
    .expect("MiniPlayerBar volume card visible");
    assert_eq!(
        (card_bounds.0 as f32, card_bounds.1 - card_bounds.0 + 1),
        (pop_x, POP_W as u32),
        "MiniPlayerBar card width/anchoring"
    );
    assert_eq!(
        (card_bounds.2 as f32, card_bounds.3 - card_bounds.2 + 1),
        (pop_y, POP_H as u32),
        "MiniPlayerBar card height/anchoring"
    );
    let vessel_x = (pop_x + VESSEL_INSET_X) as u32;
    let vessel_y = (pop_y + VESSEL_INSET_Y) as u32;
    let fill = liquid_bounds(&px, sw, sh, vessel_x, vessel_y, top, bottom, 14)
        .expect("MiniPlayerBar liquid visible");
    let fill_h = (fill.3 - fill.2 + 1) as f32;
    assert!(
        (fill_h - TRACK_H * 0.48).abs() <= 6.0,
        "MiniPlayerBar liquid height tracks 48%: {fill:?}"
    );

    // Click/drag + right-click mute work identically through the shared component.
    let drag = LogicalPosition::new(vessel_x as f32 + VESSEL_W_F / 2.0, vessel_y as f32 + 30.0);
    send_move(&ui, drag.x, drag.y);
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: drag,
        button: PointerEventButton::Left,
    });
    advance(15);
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: drag,
        button: PointerEventButton::Left,
    });
    advance(20);
    let expected_drag = 1.0 - 30.0 / TRACK_H;
    assert!(
        (last() - expected_drag).abs() < 0.04,
        "click near top of MiniPlayerBar vessel sets ~{expected_drag:.2}, got {}",
        last()
    );
    settle_liquid(&host);
    send_right_click(&ui, vessel_x as f32 + VESSEL_W_F / 2.0, pop_y + 10.0);
    assert_eq!(last(), 0.0, "right-click MiniPlayerBar popover body mutes");
    settle_liquid(&host);
    let (_, _, muted_px) = snapshot(&ui);
    assert!(
        liquid_bounds(&muted_px, sw, sh, vessel_x, vessel_y, top, bottom, 14).is_none(),
        "MiniPlayerBar popover liquid drains at mute"
    );
    send_right_click(&ui, vessel_x as f32 + VESSEL_W_F / 2.0, pop_y + 10.0);
    assert!(
        (last() - expected_drag).abs() < 0.04,
        "unmute restores last audible level, got {}",
        last()
    );
    settle_liquid(&host);

    // Outside click / Esc dismiss this popover too.
    send_click(&ui, 200.0, 200.0);
    assert!(
        !ui.get_mini_volume_open(),
        "outside click closes MiniPlayerBar popover"
    );
    ui.set_mini_volume_open(true);
    advance(30);
    assert!(ui.get_mini_volume_open());
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    advance(20);
    assert!(
        !ui.get_mini_volume_open(),
        "Esc closes MiniPlayerBar popover"
    );

    // Tune button still opens the Sound & remix FX popover, staying mutually exclusive.
    ui.set_mini_volume_open(true);
    advance(20);
    assert!(ui.get_mini_volume_open());
    ui.set_show_speed_sheet(true);
    ui.set_mini_volume_open(false);
    advance(30);
    assert!(!ui.get_mini_volume_open() && ui.get_show_speed_sheet());
    ui.set_show_speed_sheet(false);
    advance(30);
    send_move(&ui, 640.0, 300.0);
    advance(20);
    send_click(&ui, w - 16.0 - 18.0, h - 42.0);
    assert!(
        ui.get_show_speed_sheet(),
        "tune button still opens FX popover"
    );
    assert!(
        !ui.get_mini_volume_open(),
        "FX and volume popovers stay mutually exclusive"
    );
}

fn liquid_theme_tokens_render_across_presets_and_custom_palettes() {
    let (w, h) = (1300.0f32, 818.0f32);
    let (ui, host) = build_ui(w, h);
    let pop_x = POP_X_MAX;
    let pop_y = h - 274.0;
    let vessel_x = (pop_x + VESSEL_INSET_X) as u32;
    let vessel_y = (pop_y + VESSEL_INSET_Y) as u32;
    let mut themes: Vec<(&str, Theme)> = vec![
        ("graphite", preset_theme("graphite")),
        ("midnight", preset_theme("midnight")),
        ("paper", preset_theme("paper")),
        (
            "custom-dark",
            Theme::derive(&ThemeInput {
                mode: ThemeMode::Dark,
                primary: "#00E5A0".into(),
                background: "#10131A".into(),
                surface: "#161B24".into(),
                text: "#E8EEF4".into(),
                secondary_text: "auto".into(),
            }),
        ),
        (
            "custom-lowcontrast",
            Theme::derive(&ThemeInput {
                mode: ThemeMode::Dark,
                primary: "#232323".into(),
                background: "#111111".into(),
                surface: "#1A1A1A".into(),
                text: "#F5F5F5".into(),
                secondary_text: "auto".into(),
            }),
        ),
        (
            "custom-light",
            Theme::derive(&ThemeInput {
                mode: ThemeMode::Light,
                primary: "#3355FF".into(),
                background: "#F0F4FF".into(),
                surface: "#E6ECFA".into(),
                text: "#101828".into(),
                secondary_text: "auto".into(),
            }),
        ),
    ];
    let mut seen = Vec::new();
    for (name, theme) in &mut themes {
        apply_theme(&ui, theme);
        ui.set_volume(0.55);
        advance(16);
        ui.set_volume_popover_open(true);
        advance(20);
        settle_liquid(&host);
        dump(&ui, &format!("volume_theme_{name}.png"));
        let t = liquid_control_tokens(theme);
        let card = rgb_of(t.card);
        let vessel = rgb_of(t.vessel);
        let top = rgb_of(t.liquid_top);
        let bottom = rgb_of(t.liquid_bottom);
        let (sw, sh, px) = snapshot(&ui);
        for (label, cx, cy) in [
            ("top-left padding", pop_x + 6.0, pop_y + 24.0),
            ("top-right padding", pop_x + POP_W - 6.0, pop_y + 24.0),
            ("bottom-left padding", pop_x + 6.0, pop_y + POP_H - 24.0),
            (
                "bottom-right padding",
                pop_x + POP_W - 6.0,
                pop_y + POP_H - 24.0,
            ),
        ] {
            let p = at(&px, sw, cx as u32, cy as u32);
            assert!(
                p.near(card, 3),
                "{name}: card token {} not rendered at {label}: {p:?}",
                t.card.hex()
            );
        }
        let fill =
            liquid_bounds(&px, sw, sh, vessel_x, vessel_y, top, bottom, 14).unwrap_or_else(|| {
                panic!(
                    "{name}: liquid gradient {:?}..{:?} not rendered",
                    top, bottom
                )
            });
        let fill_h = (fill.3 - fill.2 + 1) as f32;
        assert!(
            (fill_h - TRACK_H * 0.55).abs() <= 7.0,
            "{name}: liquid height tracks 55%: {fill_h}"
        );
        // Empty top of vessel shows the vessel token; no outline/border.
        let vessel_px = at(&px, sw, vessel_x + 18, vessel_y + 8);
        assert!(
            vessel_px.near(vessel, 4),
            "{name}: vessel background token should render, got {vessel_px:?} expected {vessel:?}"
        );
        assert!(
            contrast_rgb(top, vessel) >= 2.2,
            "{name}: liquid/vessel contrast too low ({top:?} vs {vessel:?})"
        );
        assert!(
            contrast_rgb(bottom, vessel) >= 2.2,
            "{name}: liquid gradient bottom contrast too low"
        );
        assert!(
            contrast_rgb(rgb_of(t.meniscus), top) >= 3.0,
            "{name}: meniscus contrast too low"
        );
        assert!(contrast_rgb(rgb_of(t.icon_accent), rgb_of(theme.colors.background)) >= 3.0);
        // Muted trigger icon accent over panel background.
        ui.set_volume_popover_open(false);
        ui.set_volume(0.0);
        send_move(&ui, 640.0, 300.0);
        advance(300);
        let (_, _, tpx) = snapshot(&ui);
        let bg = rgb_of(theme.colors.background);
        let mut best = 0.0f32;
        for y in (h - 70.0) as u32..(h - 32.0) as u32 {
            for x in 40u32..78u32 {
                let p = at(&tpx, sw, x, y);
                best = best.max(contrast_rgb((p.r, p.g, p.b), bg));
            }
        }
        assert!(
            best >= 2.0,
            "{name}: muted trigger accent not readable over panel ({best:.2})"
        );
        seen.push((name.to_string(), t.card, t.liquid_top, t.liquid_bottom));
        ui.set_volume(0.48);
        advance(50);
    }
    for i in 0..seen.len() {
        for j in (i + 1)..seen.len() {
            assert!(
                seen[i].1 != seen[j].1 || seen[i].2 != seen[j].2 || seen[i].3 != seen[j].3,
                "themes {} and {} must not share identical liquid tokens",
                seen[i].0,
                seen[j].0
            );
        }
    }
}
