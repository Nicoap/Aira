//! Headless render/animation checks for the Home loading shimmer and in-place loader ported
//! from the Kotlin/Compose original, plus the Home top-bar avatar/rail logo layout.
//!
//! Uses Slint's testing backend with the Skia software rasterizer and mock time.
//! Set `AIRA_HOME_BUFFERING_DUMP=<dir>` to write raw PNG evidence frames.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aira_ui::{AppWindow, CardItem, GenreChip};
use slint::{
    ComponentHandle, Image, LogicalSize, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Px {
    r: u8,
    g: u8,
    b: u8,
    a: u8,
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

fn color_dist(a: Px, b: Px) -> u32 {
    (a.r as i32 - b.r as i32).unsigned_abs()
        + (a.g as i32 - b.g as i32).unsigned_abs()
        + (a.b as i32 - b.b as i32).unsigned_abs()
}

fn diff_region(a: &[Px], b: &[Px], w: u32, x0: u32, y0: u32, x1: u32, y1: u32) -> usize {
    let mut n = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            if at(a, w, x, y) != at(b, w, x, y) {
                n += 1;
            }
        }
    }
    n
}

fn count_primary(px: &[Px], w: u32, x0: u32, y0: u32, x1: u32, y1: u32) -> usize {
    let mut n = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            let p = at(px, w, x, y);
            if p.a == 255 && p.r > 225 && p.g > 160 && p.g < 225 && p.b > 190 && p.b < 245 {
                n += 1;
            }
        }
    }
    n
}

fn solid_image(r: u8, g: u8, b: u8) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(16, 16);
    for px in buffer.make_mut_slice() {
        *px = Rgba8Pixel { r, g, b, a: 255 };
    }
    Image::from_rgba8(buffer)
}

fn card(id: &str, title: &str) -> CardItem {
    CardItem {
        id: id.into(),
        title: title.into(),
        subtitle: "Artist".into(),
        artists: "Artist".into(),
        cover: solid_image(70, 110, 160),
        is_round: false,
        liked: false,
        disliked: false,
    }
}

fn tick(ui: &AppWindow, ms: u64) {
    // Advance Slint's mock animation/timer clock in 16 ms frame steps so
    // animation-tick() and Timer transitions progress like a live 60 fps run.
    let _ = ui;
    let mut passed = 0u64;
    while passed < ms {
        let step = (ms - passed).min(16);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(step));
        passed += step;
    }
}

fn dump_dir() -> Option<PathBuf> {
    std::env::var_os("AIRA_HOME_BUFFERING_DUMP").map(PathBuf::from)
}

fn dump(px: &[Px], w: u32, h: u32, name: &str) {
    let Some(dir) = dump_dir() else { return };
    fs::create_dir_all(&dir).expect("create dump dir");
    write_png(&dir.join(name), w, h, px).expect("write snapshot png");
}

// Minimal dependency-free PNG writer (stored zlib blocks) for optional evidence dumps.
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

#[test]
fn home_loading_shimmer_loader_and_idle_states() {
    let backend = i_slint_backend_testing::TestingBackend::new(
        i_slint_backend_testing::TestingBackendOptions {
            mock_time: true,
            threading: true,
            renderer_name: Some("skia".into()),
        },
    );
    slint::platform::set_platform(Box::new(backend)).expect("install testing platform");

    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("home".into());
    ui.set_account_logged_in(true);
    ui.set_account_name("Alice Smith".into());
    ui.set_account_initials("AS".into());
    ui.set_account_thumb(solid_image(230, 90, 120));
    ui.show().expect("show window");
    ui.window().set_size(LogicalSize::new(1280.0, 820.0));
    // Let the page-enter fade finish before comparing animation frames.
    tick(&ui, 260);

    // ---- 1. Initial Home loading: HomeShimmer port ----
    ui.set_is_loading(true);
    let (w, h, t0) = snapshot(&ui);
    assert_eq!((w, h), (1280, 820), "snapshot size must be stable");
    let bg = at(&t0, w, 90, 200);
    assert_eq!(
        (bg.r, bg.g, bg.b, bg.a),
        (15, 14, 39, 255),
        "content background must stay Theme.background behind the shimmer"
    );
    // Quick-picks title pill: x=95..244, y=126..145 (15 px outer padding + 8 px inner padding).
    assert!(
        color_dist(at(&t0, w, 110, 136), bg) > 10,
        "title shimmer block must be visible at its original position"
    );
    assert!(
        color_dist(at(&t0, w, 96, 127), bg) < 10,
        "shimmer corner must stay rounded (transparent outside the 10 px radius)"
    );
    let mut min_x = w;
    let mut max_x = 0u32;
    for x in 80..450u32 {
        if color_dist(at(&t0, w, x, 136), bg) > 6 {
            min_x = min_x.min(x);
            max_x = max_x.max(x);
        }
    }
    assert!(
        min_x.abs_diff(95) <= 1 && max_x.abs_diff(244) <= 1,
        "QuickPicks title pill must be 150 px wide at x=95..244, got {min_x}..{max_x}"
    );
    dump(&t0, w, h, "home_shimmer_t000.png");

    // Sweep advances over time only inside the shimmer blocks.
    tick(&ui, 220);
    let (w, _, t1) = snapshot(&ui);
    let moved = diff_region(&t0, &t1, w, 80, 112, w, h);
    assert!(
        moved > 800,
        "shimmer gradient must animate over time (changed={moved}px)"
    );
    assert_eq!(
        diff_region(&t0, &t1, w, 0, 0, 80, h),
        0,
        "rail must not repaint during Home loading"
    );
    assert_eq!(
        diff_region(&t0, &t1, w, 80, 0, w, 112),
        0,
        "Home header must not change while the feed skeleton animates"
    );
    assert_eq!(
        diff_region(&t0, &t1, w, 80, 112, 94, h),
        0,
        "15 px left content padding must stay background (no layout shift/overflow)"
    );
    dump(&t1, w, h, "home_shimmer_t220.png");

    tick(&ui, 180);
    let (w, _, t2) = snapshot(&ui);
    let moved2 = diff_region(&t1, &t2, w, 80, 112, w, h);
    assert!(
        moved2 > 800,
        "shimmer must keep progressing across frames (changed={moved2}px)"
    );
    dump(&t2, w, h, "home_shimmer_t400.png");

    // After loading finishes the skeleton disappears and no timer keeps repainting.
    ui.set_is_loading(false);
    tick(&ui, 80);
    let (w, h, idle0) = snapshot(&ui);
    tick(&ui, 700);
    let (_, _, idle1) = snapshot(&ui);
    assert_eq!(
        diff_region(&idle0, &idle1, w, 0, 0, w, h),
        0,
        "Home shimmer ticker must stop when loading ends"
    );

    // ---- 2. In-place chip/genre loading: selected-chip ring + CenterLoadingBox footer ----
    ui.set_quick_items(ModelRc::new(VecModel::from(vec![card(
        "quick-0",
        "Quick track",
    )])));
    ui.set_home_chips(ModelRc::new(VecModel::from(vec![
        GenreChip {
            id: "".into(),
            name: "All".into(),
        },
        GenreChip {
            id: "g1".into(),
            name: "Rock".into(),
        },
    ])));
    ui.set_home_chip_id("g1".into());
    ui.set_home_refreshing(false);
    tick(&ui, 320);
    let (w, _, feed_idle) = snapshot(&ui);
    let loader_box = 80 + (w - 80) / 2; // content-area centre = 680 px
    let (lx0, lx1, ly0, ly1) = (loader_box - 50, loader_box + 50, 460, 590);
    assert!(
        count_primary(&feed_idle, w, lx0, ly0, lx1, ly1) < 8,
        "no loader footer while Home is idle"
    );

    ui.set_is_loading(true);
    tick(&ui, 200);
    let (w, h, inplace_a) = snapshot(&ui);
    let loader_px = count_primary(&inplace_a, w, lx0, ly0, lx1, ly1);
    assert!(
        loader_px > 250,
        "in-place Home loading must show the 56 px CenterLoadingBox indicator (primary px={loader_px})"
    );
    let ring_added = diff_region(&feed_idle, &inplace_a, w, 80, 64, 520, 112);
    assert!(
        ring_added > 30,
        "selected chip must gain the loading sweep border (changed={ring_added}px)"
    );
    dump(&inplace_a, w, h, "home_inplace_loader_a.png");

    tick(&ui, 560);
    let (w, h, inplace_b) = snapshot(&ui);
    let loader_moved = diff_region(&inplace_a, &inplace_b, w, lx0, ly0, lx1, ly1);
    assert!(
        loader_moved > 120,
        "CenterLoadingBox must morph/rotate over time (changed={loader_moved}px)"
    );
    let ring_moved = diff_region(&inplace_a, &inplace_b, w, 80, 64, 520, 112);
    assert!(
        ring_moved > 20,
        "chip loading border must rotate over time (changed={ring_moved}px)"
    );
    dump(&inplace_b, w, h, "home_inplace_loader_b.png");

    // ---- 3. Pull-to-refresh keeps the existing top RefreshIndicator, not the footer loader ----
    ui.set_home_refreshing(true);
    tick(&ui, 220);
    let (w, h, refresh_px) = snapshot(&ui);
    dump(&refresh_px, w, h, "home_refresh_indicator.png");
    let footer_px = count_primary(&refresh_px, w, lx0, ly0, lx1, ly1);
    assert!(
        footer_px < 8,
        "pull-to-refresh must not duplicate the footer loader (primary px={footer_px})"
    );
    // Home's RefreshIndicator settles at y=62 with a 42 px container; its 24 px
    // spinner starts at y=71. The former y=4..68 region missed the spinner.
    let (rx0, rx1, ry0, ry1) = (loader_box - 21, loader_box + 21, 62, 104);
    let top_indicator_px = count_primary(&refresh_px, w, rx0, ry0, rx1, ry1);
    assert!(
        top_indicator_px > 8,
        "existing top RefreshIndicator must be visible while refreshing (primary px={top_indicator_px})"
    );
    tick(&ui, 160);
    let (_, _, refresh_next) = snapshot(&ui);
    assert!(
        diff_region(&refresh_px, &refresh_next, w, rx0, ry0, rx1, ry1) > 20,
        "top RefreshIndicator must animate while refreshing"
    );

    ui.set_home_refreshing(false);
    ui.set_is_loading(false);
    tick(&ui, 420);
    let (w, h, settled0) = snapshot(&ui);
    assert!(
        count_primary(&settled0, w, rx0, ry0, rx1, ry1) < 8,
        "top RefreshIndicator must disappear when refreshing ends"
    );
    tick(&ui, 600);
    let (_, _, settled1) = snapshot(&ui);
    assert_eq!(
        diff_region(&settled0, &settled1, w, 0, 0, w, h),
        0,
        "idle Home after in-place loading/refresh must stop all tickers"
    );

    // ---- 4. Theme retint: shimmer tokens follow the active theme ----
    ui.set_quick_items(ModelRc::new(VecModel::default()));
    ui.set_home_chips(ModelRc::new(VecModel::default()));
    ui.set_home_chip_id("".into());
    ui.set_theme_background(slint::Color::from_rgb_u8(0xF8, 0xF7, 0xFA));
    ui.set_theme_surface(slint::Color::from_rgb_u8(0xF8, 0xF7, 0xFA));
    ui.set_theme_on_background(slint::Color::from_rgb_u8(0x1B, 0x1B, 0x1F));
    ui.set_theme_shimmer_base(slint::Color::from_argb_u8(0x7E, 0xE8, 0xE1, 0xEC));
    ui.set_theme_shimmer_highlight(slint::Color::from_rgb_u8(0xC6, 0xC1, 0xCF));
    ui.set_is_loading(true);
    let (w, h, light) = snapshot(&ui);
    let light_bg = at(&light, w, 90, 200);
    let light_block = at(&light, w, 110, 136);
    assert!(
        light_bg.r > 230 && light_bg.a == 255,
        "light theme background should render light, got {light_bg:?}"
    );
    assert!(
        light_block.r > 180 && light_block.g > 180 && light_block.b > 180,
        "shimmer blocks must adapt to the active light theme tokens, got {light_block:?}"
    );
    dump(&light, w, h, "home_shimmer_light.png");
    ui.set_is_loading(false);
}
