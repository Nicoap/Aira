//! Headless layout/background regression checks for the maximized Now Playing overlay and Zen.
//!
//! Uses Slint's testing backend with the Skia software rasterizer so snapshots contain real RGBA
//! pixels. Run with `cargo test -p aira-ui --offline`.
//!
//! Set `AIRA_ZEN_LAYOUT_DUMP=<dir>` to write the raw snapshots as PNG files for visual inspection.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aira_ui::{AppWindow, CardItem};
use slint::{
    ComponentHandle, Image, LogicalSize, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel,
};

const SURFACE: (u8, u8, u8) = (0x06, 0x05, 0x0F);
const BACKGROUND: (u8, u8, u8) = (0x0F, 0x0E, 0x27);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Px {
    r: u8,
    g: u8,
    b: u8,
    a: u8,
}

fn solid_image(r: u8, g: u8, b: u8) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(16, 16);
    for px in buffer.make_mut_slice() {
        *px = Rgba8Pixel { r, g, b, a: 255 };
    }
    Image::from_rgba8(buffer)
}

fn long_queue() -> Vec<CardItem> {
    (0..8)
        .map(|i| CardItem {
            id: format!("q-{i}").into(),
            title: format!(
                "Очень длинное название трека номер {i}, которое не должно распирать правую панель и ломать очередь {}",
                "x".repeat(90)
            )
            .into(),
            subtitle: format!(
                "Очень длинный список исполнителей, продюсеров и приглашённых артистов {}",
                "y".repeat(80)
            )
            .into(),
            artists: "Long Artist Name, Second Artist, Third Artist".into(),
            cover: solid_image(220, 180, 40),
            is_round: false,
            liked: i == 0,
            disliked: false,
        })
        .collect()
}

fn build_ui(with_background: bool) -> AppWindow {
    let backend = i_slint_backend_testing::TestingBackend::new(
        i_slint_backend_testing::TestingBackendOptions {
            mock_time: true,
            threading: true,
            renderer_name: Some("skia".into()),
        },
    );
    slint::platform::set_platform(Box::new(backend)).expect("install testing platform");

    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("search".into());
    ui.set_now_visible(true);
    ui.set_now_track_id("track-long".into());
    ui.set_now_title(
        "Очень длинное название композиции, которое раньше распирало левую колонку и сжимало правую панель до двухсот восьмидесяти пикселей — James Brown Remastered Extended Megamix".into(),
    );
    ui.set_now_subtitle(
        "Очень длинный исполнитель, второй исполнитель, третий исполнитель и ещё один очень длинный гость".into(),
    );
    ui.set_now_artist(
        "Очень длинный исполнитель, второй исполнитель, третий исполнитель и ещё один очень длинный гость".into(),
    );
    ui.set_now_description("Описание композиции ".repeat(40).into());
    ui.set_now_author("Long Artist Channel Name That Should Elide In The Header".into());
    ui.set_now_author_subs("123 456 789 subscribers".into());
    ui.set_now_album("Long Album Name That Should Wrap Or Elide Without Crushing The Pane".into());
    ui.set_now_upload_date("31 December 2025".into());
    ui.set_now_view_count("1 234 567 890".into());
    ui.set_now_like_count("9 876 543".into());
    ui.set_now_dislike_count("1 234".into());
    ui.set_now_info_description("Long description line ".repeat(30).into());
    ui.set_now_cover(solid_image(0, 210, 255));
    ui.set_np_tab("queue".into());
    ui.set_queue_items(ModelRc::new(VecModel::from(long_queue())));
    ui.set_is_playing(true);
    ui.set_position(0.42);
    ui.set_position_text("1:23".into());
    ui.set_duration_text("4:56".into());
    ui.set_volume(0.48);
    ui.set_background_fit("cover".into());
    ui.set_background_scale(1.0);
    ui.set_background_offset_x(0.0);
    ui.set_background_offset_y(0.0);
    ui.set_background_image_opacity(1.0);
    ui.set_background_opacity(1.0);
    ui.set_background_image_aspect(16.0 / 9.0);
    if with_background {
        // Distinct red photo so the custom background layer is unambiguous in pixel checks.
        ui.set_background_image(solid_image(224, 48, 64));
        ui.set_background_image_enabled(true);
    } else {
        ui.set_background_image_enabled(false);
    }

    ui.show().expect("show AppWindow");
    ui.window().set_size(LogicalSize::new(1300.0, 818.0));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    ui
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

fn count_transparent(px: &[Px]) -> usize {
    px.iter().filter(|p| p.a != 255).count()
}

/// Bounding box of an exact RGB color within a region.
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
    let mut bounds: Option<(u32, u32, u32, u32)> = None;
    for y in y0..y1.min(h) {
        for x in x0..x1.min(w) {
            let p = at(px, w, x, y);
            if p.a == 255 && (p.r, p.g, p.b) == color {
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

fn dump_dir() -> Option<PathBuf> {
    std::env::var_os("AIRA_ZEN_LAYOUT_DUMP").map(PathBuf::from)
}

fn dump(ui: &AppWindow, file_name: &str) {
    let Some(dir) = dump_dir() else { return };
    fs::create_dir_all(&dir).expect("create dump dir");
    let (w, h, px) = snapshot(ui);
    write_png(&dir.join(file_name), w, h, &px).expect("write snapshot png");
}

// Minimal dependency-free PNG writer (stored zlib blocks) used only for optional evidence dumps.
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
fn maximized_now_playing_layout_and_opaque_backgrounds() {
    // ---- 1. Maximized overlay with custom background OFF: exact 0.85/1.15 split + containment. ----
    let ui = build_ui(false);
    ui.set_now_maximized(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
    dump(&ui, "max_no_bg.png");
    let (w, h, px) = snapshot(&ui);
    assert_eq!((w, h), (1300, 818), "snapshot must be 1300x818");

    // The whole maximized overlay is opaque; the search page underneath never leaks.
    assert_eq!(
        count_transparent(&px),
        0,
        "maximized frame must be fully opaque"
    );
    assert_eq!(
        at(&px, w, 5, 5),
        Px {
            r: BACKGROUND.0,
            g: BACKGROUND.1,
            b: BACKGROUND.2,
            a: 255
        },
        "maximized root backdrop must be opaque Theme.background"
    );

    // Right SidePane card has Theme.surface as its background; scan the body rows for its exact
    // horizontal bounds. Its left/right 24 px padding strips are always pure surface.
    let (surf_min_x, surf_max_x, surf_min_y, surf_max_y) =
        color_bounds(&px, w, h, SURFACE, 200, w, 64, h - 32)
            .expect("right SidePane surface card must be visible");
    let right_left = surf_min_x;
    let right_right = surf_max_x + 1;
    let right_width = (right_right - right_left) as f32;
    let left_x = 40.0f32;
    let content_w = w as f32 - 80.0 - 56.0;
    let expected_left = content_w * 0.85 / 2.0;
    let expected_right = content_w * 1.15 / 2.0;
    let expected_right_x = left_x + expected_left + 56.0;
    println!(
        "max no-bg: surface bbox x=[{right_left},{right_right}) y=[{surf_min_y},{surf_max_y}] width={right_width} (expected right x={expected_right_x:.1}, width={expected_right:.1})"
    );
    assert!(
        (right_width - expected_right).abs() <= 3.0,
        "right SidePane must keep the Kotlin 1.15/2 (57.5%) share: got {right_width}px, expected {expected_right}px"
    );
    assert!(
        (right_left as f32 - expected_right_x).abs() <= 3.0,
        "right SidePane x must follow 40dp pad + 0.85/2 content + 56dp gap: got {right_left}, expected {expected_right_x:.1}"
    );
    assert_eq!(
        right_right,
        w - 40,
        "right SidePane must end at 40dp right padding"
    );
    assert_eq!(surf_min_y, 64, "body starts under 64dp header");
    assert_eq!(surf_max_y + 1, h - 32, "body ends at 32dp bottom padding");
    let left_right = right_left - 56;

    // Artwork is a contained square inside the left player column, never overlapping the gap/pane.
    let cover = (0u8, 210u8, 255u8);
    let (aminx, amaxx, aminy, amaxy) =
        color_bounds(&px, w, h, cover, 0, right_left - 56, 0, h).expect("cover must be visible");
    let aw = amaxx - aminx + 1;
    let ah = amaxy - aminy + 1;
    println!(
        "max no-bg: artwork bbox x=[{aminx},{amaxx}] y=[{aminy},{amaxy}] size={aw}x{ah}, left col=[40,{left_right}]"
    );
    assert!(aw.abs_diff(ah) <= 2, "artwork must stay square: {aw}x{ah}");
    assert!(aminx >= 40, "artwork must respect left padding: x={aminx}");
    assert!(
        amaxx < left_right,
        "artwork must stay inside the 0.85 left column: max x={amaxx}, left column ends at {left_right}"
    );
    assert!(
        amaxx < right_left,
        "artwork must never overlap/cross into the 56dp gap or right pane"
    );
    assert!(aminy >= 64, "artwork starts under the header");
    assert!(amaxy <= h - 32, "artwork must stay above bottom padding");

    // Queue rows stay inside the right pane (no overflow past the card's right padding).
    // The rightmost 12px strip of the card must remain pure surface at the queue rows' centre.
    let row_probe_y = 64 + 64 + 46 + 30;
    assert_eq!(
        at(&px, w, right_right - 4, row_probe_y),
        Px {
            r: SURFACE.0,
            g: SURFACE.1,
            b: SURFACE.2,
            a: 255
        },
        "long queue rows must not bleed into the right padding of the SidePane"
    );

    // The Description and Lyrics tabs must keep the same right-pane geometry and never push
    // the 0.85 left column or overflow the card with long metadata/lyrics.
    ui.set_np_description_tab(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    dump(&ui, "max_description.png");
    let (wd, hd, pxd) = snapshot(&ui);
    let (dx0, dx1, _, _) = color_bounds(&pxd, wd, hd, SURFACE, 200, wd, 64, hd - 32)
        .expect("Description tab keeps the right SidePane card");
    assert!(
        (dx0 as i32 - right_left as i32).abs() <= 1 && (dx1 as i32 - surf_max_x as i32).abs() <= 1,
        "Description tab must keep the 0.85/1.15 split: x=[{dx0},{dx1}) vs [{right_left},{})",
        surf_max_x + 1
    );
    assert_eq!(
        count_transparent(&pxd),
        0,
        "Description tab frame stays opaque"
    );
    ui.set_np_description_tab(false);
    ui.set_np_tab("lyrics".into());
    ui.set_lyrics_text(
        "Очень длинная строка текста песни, которая должна переноситься по словам внутри правой панели и не расширять её\n"
            .repeat(24)
            .into(),
    );
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    dump(&ui, "max_lyrics.png");
    let (wl, hl, pxl) = snapshot(&ui);
    let (lx0, lx1, _, _) = color_bounds(&pxl, wl, hl, SURFACE, 200, wl, 64, hl - 32)
        .expect("Lyrics tab keeps the right SidePane card");
    assert!(
        (lx0 as i32 - right_left as i32).abs() <= 1 && (lx1 as i32 - surf_max_x as i32).abs() <= 1,
        "Lyrics tab must keep the 0.85/1.15 split: x=[{lx0},{lx1})"
    );
    assert_eq!(count_transparent(&pxl), 0, "Lyrics tab frame stays opaque");
    ui.set_lyrics_text("".into());
    ui.set_np_tab("queue".into());

    // ---- 2. Maximized overlay with custom background ON: opaque base + photo on top. ----
    ui.set_background_image(solid_image(224, 48, 64));
    ui.set_background_image_enabled(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    dump(&ui, "max_bg.png");
    let (w2, h2, px2) = snapshot(&ui);
    assert_eq!((w2, h2), (w, h));
    assert_eq!(
        count_transparent(&px2),
        0,
        "maximized frame with custom background must still be fully opaque"
    );
    // The 56dp gap between the left player and the right SidePane shows the original custom photo
    // over the opaque Theme.background base, and not the search page underneath.
    let gap_x = (right_left - 28) as u32;
    let gap = at(&px2, w2, gap_x, 200);
    println!("max bg: gap pixel at ({gap_x},200) = {gap:?}");
    assert!(
        gap.a == 255 && gap.r.abs_diff(224) <= 2 && gap.g.abs_diff(48) <= 2 && gap.b.abs_diff(64) <= 2,
        "gap must retain the wallpaper colors, got {gap:?}"
    );
    // Right pane and artwork geometry stay identical with the background enabled.
    let (surf_min_x2, surf_max_x2, _, _) =
        color_bounds(&px2, w2, h2, SURFACE, 200, w2, 64, h2 - 32)
            .expect("right SidePane surface card must stay visible over custom background");
    assert!(
        (surf_min_x2 as i32 - right_left as i32).abs() <= 1
            && (surf_max_x2 as i32 - surf_max_x as i32).abs() <= 1,
        "custom background must not change the 0.85/1.15 geometry"
    );
    let cover2 = color_bounds(&px2, w2, h2, cover, 0, surf_min_x2 - 56, 0, h2)
        .expect("cover must stay visible over custom background");
    assert!(
        cover2.0 >= 40
            && cover2.1 < surf_min_x2 - 56 + 1
            && (cover2.1 - cover2.0).abs_diff(cover2.3 - cover2.2) <= 2,
        "artwork stays contained square with custom background: {cover2:?}"
    );

    // Custom background fit/opacity settings are honoured in the maximized view: `contain` with
    // a 16:9 photo leaves the dark themed base visible above/below the photo on a 1300x818 window,
    // and lowering photo opacity darkens the photo toward the theme background.
    ui.set_background_fit("contain".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    let (wc, _, pxc) = snapshot(&ui);
    let top_band = at(&pxc, wc, gap_x, 6);
    let mid_photo = at(&pxc, wc, gap_x, 200);
    assert!(
        top_band.a == 255 && top_band.r < 45 && top_band.r + 30 < mid_photo.r,
        "contain fit must leave the opaque themed base visible above the centred photo, got top={top_band:?} photo={mid_photo:?}"
    );
    assert!(
        mid_photo.a == 255 && mid_photo.r > mid_photo.b + 30,
        "contain fit must still show the photo in the centre, got {mid_photo:?}"
    );
    // A black fallback also passes the dark-theme check. Switch to a saturated
    // theme and verify the uncovered band independently of the opaque image.
    let original_bg = ui.get_theme_background();
    ui.set_theme_background(slint::Color::from_rgb_u8(214, 47, 92));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
    dump(&ui, "pink-wallpaper-bands.png");
    let (wp, _, pink) = snapshot(&ui);
    let band = at(&pink, wp, gap_x, 6);
    let photo = at(&pink, wp, gap_x, 200);
    assert_eq!((band.r, band.g, band.b), (214, 47, 92));
    assert_eq!((photo.r, photo.g, photo.b), (mid_photo.r, mid_photo.g, mid_photo.b));
    ui.set_theme_background(original_bg);
    ui.set_background_fit("cover".into());
    ui.set_background_image_opacity(0.45);
    // The rendered opacity eases over 80 ms; let the mock clock settle the transition.
    for _ in 0..8 {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    }
    let (wo, _, pxo) = snapshot(&ui);
    let dim_gap = at(&pxo, wo, gap_x, 200);
    println!("max bg: opacity .45 gap pixel = {dim_gap:?} vs opacity 1.0 {gap:?}");
    assert!(
        dim_gap.a == 255 && dim_gap.r > 45 && dim_gap.r < gap.r - 15,
        "lower background opacity must dim the photo toward the opaque theme base: {dim_gap:?} vs {gap:?}"
    );
    ui.set_background_image_opacity(1.0);

    // Minimum window width (1191x779): split is still 42.5% / 57.5% of content width.
    ui.window().set_size(LogicalSize::new(1191.0, 779.0));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
    dump(&ui, "max_min_size.png");
    let (wm, hm, pxm) = snapshot(&ui);
    assert_eq!((wm, hm), (1191, 779));
    let (mx0, mx1, _, _) = color_bounds(&pxm, wm, hm, SURFACE, 200, wm, 64, hm - 32)
        .expect("right SidePane visible at minimum window size");
    let expected_min_content = wm as f32 - 80.0 - 56.0;
    let expected_min_right = expected_min_content * 0.575;
    let expected_min_x = 40.0 + expected_min_content * 0.425 + 56.0;
    println!(
        "min size: right x=[{mx0},{}) width={} expected x={expected_min_x:.1} width={expected_min_right:.1}",
        mx1 + 1,
        mx1 + 1 - mx0
    );
    assert!(
        ((mx1 + 1 - mx0) as f32 - expected_min_right).abs() <= 3.0
            && (mx0 as f32 - expected_min_x).abs() <= 3.0,
        "min-size maximized view must keep the 57.5% right pane: x=[{mx0},{}] vs expected [{expected_min_x:.1},{}]",
        mx1 + 1,
        expected_min_x + expected_min_right
    );
    assert_eq!(count_transparent(&pxm), 0, "min-size frame stays opaque");
    ui.window().set_size(LogicalSize::new(1300.0, 818.0));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));

    // ---- 3. Compact panel keeps its transparent root so the shell custom background shows. ----
    ui.set_now_maximized(false);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
    dump(&ui, "compact_bg.png");
    let (w3, h3, px3) = snapshot(&ui);
    assert_eq!(
        count_transparent(&px3),
        0,
        "compact frame with custom background stays opaque"
    );
    // Compact panel starts at content-x 0.65*1200 + 8 = 788 -> global 868; 4px into its left padding
    // at y=380 (below the 46% glow) must show the shell photo, not an opaque panel fill.
    let compact_pad_px = at(&px3, w3, 80 + 788 + 4, 380);
    println!("compact bg: panel-padding pixel = {compact_pad_px:?}");
    assert!(
        compact_pad_px.a == 255 && compact_pad_px.r > compact_pad_px.b + 30 && compact_pad_px.r >= 80,
        "compact Now Playing must stay transparent over the shell custom background, got {compact_pad_px:?} (h={h3})"
    );

    // ---- 4. Zen/fullscreen: opaque base, custom photo layered on top, no shell leak. ----
    ui.set_background_image_enabled(false);
    ui.set_theme_background(slint::Color::from_rgb_u8(19, 24, 31));
    ui.set_app_fullscreen(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(50));
    dump(&ui, "zen_no_bg.png");
    let (w4, h4, px4) = snapshot(&ui);
    assert_eq!(
        count_transparent(&px4),
        0,
        "Zen frame without custom bg must be opaque"
    );
    for (x, y) in [(0u32, 0u32), (w4 - 1, 0), (0, h4 - 1), (w4 - 1, h4 - 1)] {
        let corner = at(&px4, w4, x, y);
        assert_eq!(corner.a, 255, "Zen corner ({x},{y}) must stay opaque");
        assert!(
            (corner.r, corner.g, corner.b) == (19, 24, 31),
            "Zen corner ({x},{y}) must match the theme when no custom background is set, got {corner:?}"
        );
    }

    ui.set_background_image_enabled(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(50));
    dump(&ui, "zen_bg.png");
    let (w5, h5, px5) = snapshot(&ui);
    assert_eq!(
        count_transparent(&px5),
        0,
        "Zen frame with custom bg must be opaque"
    );
    let corner = at(&px5, w5, 10, 10);
    // The responsive artwork covers the window centre. Probe beside it,
    // away from both the header and the bottom controls/readability gradient.
    let background = at(&px5, w5, w5 / 4, h5 / 2);
    println!("zen bg: corner(10,10)={corner:?} side-background={background:?}");
    assert!(
        corner.a == 255 && u16::from(corner.r) > u16::from(corner.b) + 5 && corner.r < 90,
        "Zen corner must be the dark-scrimmed custom photo over the opaque base, got {corner:?}"
    );
    assert!(
        background.a == 255
            && background.r.abs_diff(224) <= 2
            && background.g.abs_diff(48) <= 2
            && background.b.abs_diff(64) <= 2,
        "Zen background beside the artwork must preserve the custom photo colors, got {background:?} vs corner {corner:?}"
    );
}
