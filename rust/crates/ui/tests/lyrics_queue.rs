//! Headless render/interaction checks for the rebuilt lyrics pane + fullscreen overlay and
//! pointer drag-and-drop queue reordering. Uses Slint's testing backend with the Skia software
//! rasterizer so snapshots contain real pixels.
//!
//! Set `AIRA_LYRICS_DUMP=<dir>` to save PNG evidence snapshots.

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Once;
use std::time::Duration;

use aira_ui::{
    lyric_center_scroll_offset, queue_drop_slot, AppWindow, CardItem, LyricLineItem, LyricWordItem,
};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{
    ComponentHandle, Image, LogicalPosition, LogicalSize, Model, ModelRc, Rgba8Pixel,
    SharedPixelBuffer, VecModel,
};

static BACKEND: Once = Once::new();

fn init_backend() {
    BACKEND.call_once(|| {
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

fn solid_image(r: u8, g: u8, b: u8) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(16, 16);
    for px in buffer.make_mut_slice() {
        *px = Rgba8Pixel { r, g, b, a: 255 };
    }
    Image::from_rgba8(buffer)
}

fn plain_line(time_ms: i32, text: &str) -> LyricLineItem {
    LyricLineItem {
        time_ms,
        end_ms: time_ms + 2_000,
        text: text.into(),
        words: ModelRc::new(VecModel::from(Vec::<LyricWordItem>::new())),
    }
}

fn rich_line(time_ms: i32, end_ms: i32, words: &[(i32, i32, &str)]) -> LyricLineItem {
    let text = words
        .iter()
        .map(|(_, _, word)| *word)
        .collect::<Vec<_>>()
        .join(" ");
    LyricLineItem {
        time_ms,
        end_ms,
        text: text.into(),
        words: ModelRc::new(VecModel::from(
            words
                .iter()
                .map(|(start, end, word)| LyricWordItem {
                    start_ms: *start,
                    end_ms: *end,
                    text: (*word).into(),
                })
                .collect::<Vec<_>>(),
        )),
    }
}

fn lyric_fixture() -> Vec<LyricLineItem> {
    let mut lines: Vec<LyricLineItem> = (0..18)
        .map(|i| {
            plain_line(
                1_000 + i * 1_000,
                &format!("Lyric line number {i:02} with a readable phrase"),
            )
        })
        .collect();
    // Rich-sync first line to exercise word-level wipe colours.
    lines[0] = rich_line(
        1_000,
        2_800,
        &[
            (1_000, 1_600, "Hello"),
            (1_600, 2_200, "bright"),
            (2_200, 2_800, "world"),
        ],
    );
    // A long line must wrap inside the pane instead of clipping or widening it.
    lines[4] = plain_line(
        5_000,
        "This is a deliberately very long lyric line that must wrap cleanly across several lines \
         inside the side pane without ever pushing the layout wider or clipping the words",
    );
    lines
}

fn queue_fixture() -> Vec<CardItem> {
    (0..7)
        .map(|i| CardItem {
            id: format!("track:t{i}").into(),
            title: format!(
                "Queue track number {i} with a long title that overflows and scrolls on hover"
            )
            .into(),
            subtitle: format!("Artist {i}, Featured Artist").into(),
            artists: format!("Artist {i}, Featured Artist").into(),
            cover: solid_image(40 + i as u8 * 20, 120, 200),
            is_round: false,
            liked: i == 2,
            disliked: false,
        })
        .collect()
}

fn build_ui() -> AppWindow {
    init_backend();
    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("search".into());
    ui.set_now_visible(true);
    ui.set_now_maximized(true);
    ui.set_now_track_id("track:t2".into());
    ui.set_now_title(
        "Очень длинное название композиции, которое должно прокручиваться при наведении".into(),
    );
    ui.set_now_subtitle(
        "Очень длинный исполнитель, второй исполнитель и ещё один приглашённый артист".into(),
    );
    ui.set_now_artist(
        "Очень длинный исполнитель, второй исполнитель и ещё один приглашённый артист".into(),
    );
    ui.set_now_cover(solid_image(0, 210, 255));
    ui.set_now_backdrop(solid_image(0, 120, 160));
    ui.set_np_tab("lyrics".into());
    ui.set_np_description_tab(false);
    ui.set_is_playing(true);
    ui.set_liked(false);
    ui.set_position(0.35);
    ui.set_position_text("1:23".into());
    ui.set_duration_text("3:59".into());
    ui.set_show_fullscreen_lyrics(false);
    ui.set_blur_fullscreen_lyrics(true);
    ui.set_lyrics_loading(false);
    ui.set_lyrics_meta("Synced · LRCLIB".into());
    ui.set_lyrics_active(-1);
    ui.set_lyrics_time_ms(0);
    ui.set_lyrics_lines(ModelRc::new(VecModel::from(Vec::<LyricLineItem>::new())));
    ui.set_queue_items(ModelRc::new(VecModel::from(queue_fixture())));
    ui.show().expect("show AppWindow");
    ui.window().set_size(LogicalSize::new(1300.0, 818.0));
    advance(ui.window(), 100);
    ui
}

fn snapshot(ui: &AppWindow) -> (u32, u32, Vec<Rgba8Pixel>) {
    let shot = ui.window().take_snapshot().expect("render snapshot");
    (shot.width(), shot.height(), shot.as_slice().to_vec())
}

fn advance(window: &slint::Window, ms: u64) {
    let steps = (ms / 16).max(1);
    for _ in 0..steps {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis((ms / steps).max(1)));
    }
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    let _ = window;
}

fn luma(p: &Rgba8Pixel) -> u32 {
    (p.r as u32 * 2126 + p.g as u32 * 7152 + p.b as u32 * 722) / 10000
}

fn region_counts(
    w: u32,
    pixels: &[Rgba8Pixel],
    x0: u32,
    x1: u32,
    y0: u32,
    y1: u32,
) -> (usize, usize, f64) {
    let mut bright = 0usize;
    let mut dim = 0usize;
    let mut bright_y_sum = 0f64;
    let mut bright_count = 0f64;
    for y in y0..y1 {
        for x in x0..x1.min(w) {
            let p = &pixels[(y * w + x) as usize];
            if p.a < 200 {
                continue;
            }
            let l = luma(p);
            if l >= 225 && p.r >= 220 && p.g >= 220 && p.b >= 220 {
                bright += 1;
                bright_y_sum += y as f64;
                bright_count += 1.0;
            } else if (45..170).contains(&l) {
                dim += 1;
            }
        }
    }
    let centroid = if bright_count > 0.0 {
        bright_y_sum / bright_count
    } else {
        0.0
    };
    (bright, dim, centroid)
}

fn region_diff(
    w: u32,
    a: &[Rgba8Pixel],
    b: &[Rgba8Pixel],
    x0: u32,
    x1: u32,
    y0: u32,
    y1: u32,
) -> usize {
    let mut changed = 0usize;
    for y in y0..y1 {
        for x in x0..x1.min(w) {
            let i = (y * w + x) as usize;
            if a[i].r != b[i].r || a[i].g != b[i].g || a[i].b != b[i].b || a[i].a != b[i].a {
                changed += 1;
            }
        }
    }
    changed
}

fn surface_bounds(pixels: &[Rgba8Pixel], w: u32, h: u32) -> Option<(u32, u32, u32, u32)> {
    let mut bounds: Option<(u32, u32, u32, u32)> = None;
    for y in 64..h.saturating_sub(32) {
        for x in 200..w {
            let p = &pixels[(y * w + x) as usize];
            if p.a == 255 && p.r == 0x06 && p.g == 0x05 && p.b == 0x0F {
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

fn dump(ui: &AppWindow, file_name: &str) {
    let Some(dir) = std::env::var_os("AIRA_LYRICS_DUMP").map(PathBuf::from) else {
        return;
    };
    let _ = fs::create_dir_all(&dir);
    let (w, h, px) = snapshot(ui);
    let _ = write_png(&dir.join(file_name), w, h, &px);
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

fn write_png(path: &Path, w: u32, h: u32, px: &[Rgba8Pixel]) -> std::io::Result<()> {
    let mut raw = Vec::with_capacity(((w as usize) * 4 + 1) * h as usize);
    for y in 0..h {
        raw.push(0);
        for x in 0..w {
            let p = &px[(y * w + x) as usize];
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

fn pointer(ui: &AppWindow, kind: &str, x: f32, y: f32, button: PointerEventButton) {
    let position = LogicalPosition::new(x, y);
    match kind {
        "move" => ui
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position }),
        "down" => ui
            .window()
            .dispatch_event(WindowEvent::PointerPressed { position, button }),
        "up" => ui
            .window()
            .dispatch_event(WindowEvent::PointerReleased { position, button }),
        _ => unreachable!(),
    }
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(8));
}

#[test]
fn lyric_scroll_and_drop_slot_math() {
    // Active line centre maps to a clamped scroll offset, like animateScrollAndCentralizeItem.
    assert_eq!(lyric_center_scroll_offset(600.0, 1200.0, 100.0, 40.0), 0.0);
    assert_eq!(
        lyric_center_scroll_offset(600.0, 1200.0, 500.0, 40.0),
        220.0
    );
    assert_eq!(
        lyric_center_scroll_offset(600.0, 1200.0, 1150.0, 40.0),
        600.0
    );
    assert_eq!(lyric_center_scroll_offset(800.0, 400.0, 100.0, 40.0), 0.0);
    assert_eq!(lyric_center_scroll_offset(0.0, 400.0, 100.0, 40.0), 0.0);

    // Drag row 1 by half a row height -> next slot; small jitter stays; clamped at ends.
    assert_eq!(queue_drop_slot(1, 0.0, 60.0, 5), 1);
    assert_eq!(queue_drop_slot(1, 20.0, 60.0, 5), 1);
    assert_eq!(queue_drop_slot(1, 40.0, 60.0, 5), 2);
    assert_eq!(queue_drop_slot(1, -40.0, 60.0, 5), 0);
    assert_eq!(queue_drop_slot(0, -500.0, 60.0, 5), 0);
    assert_eq!(queue_drop_slot(4, 500.0, 60.0, 5), 4);
}

#[test]
fn lyrics_and_queue_render_interact_and_drag_reorder_headlessly() {
    let ui = build_ui();

    // ---- 1. SidePane lyrics: full list, active prominence, auto-centring, wrapping, rich wipe ----
    let seek_events = Rc::new(RefCell::new(Vec::<i32>::new()));
    {
        let events = seek_events.clone();
        ui.on_lyrics_seek(move |ms| events.borrow_mut().push(ms));
    }
    let lines = lyric_fixture();
    ui.set_lyrics_lines(ModelRc::new(VecModel::from(lines)));
    advance(ui.window(), 200);

    // Before playback starts, every line is rendered dim (no active line).
    let (w, h, px_all_dim) = snapshot(&ui);
    let (sx0, sx1, sy0, sy1) =
        surface_bounds(&px_all_dim, w, h).expect("maximized SidePane surface must be visible");
    let lyrics_top = sy0 + 64 + 1 + 36;
    let lyrics_bottom = sy1 + 1;
    let lyrics_center = (lyrics_top + lyrics_bottom) as f64 / 2.0;
    let lyrics_x0 = sx0 + 1;
    let lyrics_x1 = sx1;
    let (all_dim_bright, all_dim_dim, _) = region_counts(
        w,
        &px_all_dim,
        lyrics_x0,
        lyrics_x1,
        lyrics_top,
        lyrics_bottom,
    );
    assert!(
        all_dim_dim > 500,
        "multiple non-active lyric lines must render dim, got {all_dim_dim}"
    );
    assert!(
        all_dim_bright < 20,
        "no lyric line should be white before playback starts, got {all_dim_bright}"
    );

    // Active line 0 -> white 23 px line; several lines visible and active line readable.
    ui.set_lyrics_active(0);
    ui.set_lyrics_time_ms(1_100);
    advance(ui.window(), 500);
    dump(&ui, "lyrics_side_active0.png");
    let (w, _h, px_active0) = snapshot(&ui);
    let (bright0, dim0, _) = region_counts(
        w,
        &px_active0,
        lyrics_x0,
        lyrics_x1,
        lyrics_top,
        lyrics_bottom,
    );
    assert!(
        bright0 > 30,
        "active lyric line must be bright white, got {bright0}"
    );
    assert!(
        dim0 > 400,
        "inactive lyric lines must stay visible/dim, got {dim0}"
    );

    // Click the first visible line -> seeks to its time-ms.
    pointer(
        &ui,
        "move",
        (sx0 + 200) as f32,
        (lyrics_top + 30) as f32,
        PointerEventButton::Left,
    );
    pointer(
        &ui,
        "down",
        (sx0 + 200) as f32,
        (lyrics_top + 30) as f32,
        PointerEventButton::Left,
    );
    pointer(
        &ui,
        "up",
        (sx0 + 200) as f32,
        (lyrics_top + 30) as f32,
        PointerEventButton::Left,
    );
    advance(ui.window(), 50);
    assert_eq!(
        seek_events.borrow().last().copied(),
        Some(1_000),
        "clicking a lyric line must seek to its start time"
    );

    // Move to line 9 -> auto-scroll centres the active white line vertically.
    ui.set_lyrics_active(9);
    ui.set_lyrics_time_ms(10_100);
    advance(ui.window(), 700);
    dump(&ui, "lyrics_side_active9.png");
    let (w, _h, px_active9) = snapshot(&ui);
    let (bright9, dim9, centroid9) = region_counts(
        w,
        &px_active9,
        lyrics_x0,
        lyrics_x1,
        lyrics_top,
        lyrics_bottom,
    );
    assert!(
        bright9 > 30,
        "active line 9 must be bright white, got {bright9}"
    );
    assert!(
        dim9 > 300,
        "surrounding lines must remain visible, got {dim9}"
    );
    assert!(
        (centroid9 - lyrics_center).abs() < 130.0,
        "active line must auto-scroll to the vertical centre: centroid {centroid9:.1} vs viewport centre {lyrics_center:.1}"
    );
    let scrolled_diff = region_diff(
        w,
        &px_active0,
        &px_active9,
        lyrics_x0,
        lyrics_x1,
        lyrics_top,
        lyrics_bottom,
    );
    assert!(
        scrolled_diff > 5_000,
        "changing active line must scroll/highlight content, diff={scrolled_diff}"
    );

    // Wrapped long line must not widen past the SidePane card right padding.
    let right_edge_pure = (sx1 - 2) as usize;
    let row_probe = lyrics_top + 2 + 4;
    assert_eq!(
        (&px_active9[(row_probe as u32 * w) as usize + right_edge_pure]).r,
        0x06,
        "lyrics must never bleed past the SidePane surface into its right edge"
    );

    // Rich-sync word wipe: later playback time reveals more white glyphs on the active line.
    ui.set_lyrics_active(0);
    ui.set_lyrics_time_ms(1_150);
    advance(ui.window(), 500);
    let (w, _h, px_rich_early) = snapshot(&ui);
    let (rich_early_bright, rich_early_dim, _) = region_counts(
        w,
        &px_rich_early,
        lyrics_x0,
        lyrics_x1,
        lyrics_top,
        lyrics_top + 90,
    );
    ui.set_lyrics_time_ms(2_750);
    advance(ui.window(), 100);
    dump(&ui, "lyrics_side_rich_wiped.png");
    let (w, _h, px_rich_late) = snapshot(&ui);
    let (rich_late_bright, _, _) = region_counts(
        w,
        &px_rich_late,
        lyrics_x0,
        lyrics_x1,
        lyrics_top,
        lyrics_top + 90,
    );
    assert!(
        rich_early_dim > 100,
        "rich line pending words must render in light grey, got {rich_early_dim}"
    );
    assert!(
        rich_early_bright > 10,
        "rich line first word must be partly wiped white, got {rich_early_bright}"
    );
    assert!(
        rich_late_bright > rich_early_bright + 20,
        "rich word wipe must reveal more white glyphs over time: early={rich_early_bright}, late={rich_late_bright}"
    );
    assert!(
        region_diff(
            w,
            &px_rich_early,
            &px_rich_late,
            lyrics_x0,
            lyrics_x1,
            lyrics_top,
            lyrics_top + 90
        ) > 200,
        "rich-sync word highlight must change with playback time"
    );

    // ---- 2. Fullscreen lyrics overlay uses the same full list with 50 dp padding ----
    let seek_fs = Rc::new(RefCell::new(Vec::<i32>::new()));
    {
        let events = seek_fs.clone();
        ui.on_lyrics_seek(move |ms| events.borrow_mut().push(ms));
    }
    ui.set_show_fullscreen_lyrics(true);
    ui.set_lyrics_active(0);
    ui.set_lyrics_time_ms(1_300);
    advance(ui.window(), 600);
    dump(&ui, "lyrics_fullscreen.png");
    let (wf, hf, px_fs) = snapshot(&ui);
    let (fs_bright, fs_dim, _) = region_counts(wf, &px_fs, 40, wf - 40, 90, hf - 150);
    assert!(
        fs_bright > 30,
        "fullscreen active line must be bright, got {fs_bright}"
    );
    assert!(
        fs_dim > 400,
        "fullscreen must show other lyric lines too, got {fs_dim}"
    );
    assert!(
        region_diff(wf, &px_active0, &px_fs, 0, wf, 0, hf) > 20_000,
        "fullscreen lyrics overlay must actually render over the Now Playing view"
    );
    // Fullscreen header must show the song title/artist and the cover poster (cyan solid).
    let mut cyan_pixels = 0usize;
    for y in 12..81 {
        for x in 36..wf - 36 {
            let p = &px_fs[(y * wf + x) as usize];
            if p.r < 10 && p.g > 190 && p.b > 230 {
                cyan_pixels += 1;
            }
        }
    }
    assert!(
        cyan_pixels > 500,
        "fullscreen header must draw the 45 dp cover poster, got {cyan_pixels}"
    );
    // Tap a fullscreen lyric line to seek (first line sits under the header).
    pointer(&ui, "move", 300.0, 120.0, PointerEventButton::Left);
    pointer(&ui, "down", 300.0, 120.0, PointerEventButton::Left);
    pointer(&ui, "up", 300.0, 120.0, PointerEventButton::Left);
    advance(ui.window(), 50);
    assert!(
        seek_fs.borrow().contains(&1_000),
        "clicking the first fullscreen lyric line must seek to its timestamp, got {:?}",
        seek_fs.borrow()
    );
    ui.set_show_fullscreen_lyrics(false);
    advance(ui.window(), 100);

    // ---- 3. Queue pointer drag-and-drop reordering (formula + callbacks) ----
    ui.set_np_tab("queue".into());
    ui.set_np_description_tab(false);
    let moves = Rc::new(RefCell::new(Vec::<(i32, i32)>::new()));
    {
        let moves = moves.clone();
        ui.on_queue_move(move |from, to| moves.borrow_mut().push((from, to)));
    }
    let plays = Rc::new(RefCell::new(Vec::<i32>::new()));
    {
        let plays = plays.clone();
        ui.on_play_queue(move |idx| plays.borrow_mut().push(idx));
    }
    advance(ui.window(), 150);
    let (w, h, px_q) = snapshot(&ui);
    let (sx0, _, sy0, _) =
        surface_bounds(&px_q, w, h).expect("SidePane surface visible on Queue tab");
    // Maximized panel header 64 + SidePane tabs 64 + 1 px divider + queue header 46.
    let rows_top = sy0 + 64 + 1 + 46;
    let row_h = 60.0f32;
    let x = (sx0 + 220) as f32;

    // Row 0 -> row 2 (drag down ~140 px).
    let y0 = rows_top as f32 + 30.0;
    pointer(&ui, "move", x, y0, PointerEventButton::Left);
    pointer(&ui, "down", x, y0, PointerEventButton::Left);
    for step in 1..=14 {
        pointer(
            &ui,
            "move",
            x,
            y0 + step as f32 * 10.0,
            PointerEventButton::Left,
        );
    }
    advance(ui.window(), 60);
    dump(&ui, "queue_dragging.png");
    pointer(&ui, "up", x, y0 + 140.0, PointerEventButton::Left);
    advance(ui.window(), 120);
    assert_eq!(
        moves.borrow().last().copied(),
        Some((0, 2)),
        "dragging queue row 0 to slot 2 must commit queue-move(0, 2), got {:?}",
        moves.borrow()
    );
    assert!(
        plays.borrow().is_empty(),
        "completing a drag must not trigger play-queue, got {:?}",
        plays.borrow()
    );
    dump(&ui, "queue_after_drop.png");

    // Row 3 -> row 1 (drag up ~120 px).
    let y3 = rows_top as f32 + 3.5 * row_h;
    pointer(&ui, "move", x, y3, PointerEventButton::Left);
    pointer(&ui, "down", x, y3, PointerEventButton::Left);
    for step in 1..=12 {
        pointer(
            &ui,
            "move",
            x,
            y3 - step as f32 * 10.0,
            PointerEventButton::Left,
        );
    }
    pointer(&ui, "up", x, y3 - 120.0, PointerEventButton::Left);
    advance(ui.window(), 120);
    assert_eq!(
        moves.borrow().last().copied(),
        Some((3, 1)),
        "dragging queue row 3 to slot 1 must commit queue-move(3, 1), got {:?}",
        moves.borrow()
    );

    // Small pointer jitter (< threshold) is a normal click -> play-queue(index), not a reorder.
    let y5 = rows_top as f32 + 5.5 * row_h;
    pointer(&ui, "move", x, y5, PointerEventButton::Left);
    pointer(&ui, "down", x, y5, PointerEventButton::Left);
    pointer(&ui, "move", x, y5 + 2.0, PointerEventButton::Left);
    pointer(&ui, "up", x, y5 + 2.0, PointerEventButton::Left);
    advance(ui.window(), 60);
    assert_eq!(
        plays.borrow().last().copied(),
        Some(5),
        "a click without drag distance must still play the queue row"
    );
    assert_eq!(
        moves.borrow().len(),
        2,
        "click must not emit queue-move, got {:?}",
        moves.borrow()
    );

    // Long queue title remains inside the SidePane right padding (no layout bleed).
    let (w, h, px_end) = snapshot(&ui);
    let (_, sx1, _, _) = surface_bounds(&px_end, w, h).expect("surface bounds");
    for y in rows_top + 20..rows_top + 5 * 60 {
        let p = &px_end[(y * w + (sx1 - 3)) as usize];
        assert!(
            p.a == 255 && p.r == 0x06 && p.g == 0x05 && p.b == 0x0F,
            "queue content must not bleed into SidePane right padding at y={y}: {p:?}"
        );
    }

    lyrics_status_checks(&ui);
}

fn lyrics_status_checks(ui: &AppWindow) {
    ui.set_np_tab("lyrics".into());
    ui.set_show_fullscreen_lyrics(false);
    ui.set_now_visible(true);
    let timed_lines: Vec<LyricLineItem> = (0..6)
        .map(|i| {
            plain_line(
                1_000 + i * 1_500,
                &format!("Строка синхронного текста номер {}", i + 1),
            )
        })
        .collect();
    ui.set_lyrics_loading(false);
    ui.set_lyrics_lines(ModelRc::new(VecModel::from(timed_lines)));
    ui.set_lyrics_text("".into());
    ui.set_lyrics_meta("Синхронизировано · LRCLIB".into());
    ui.set_lyrics_active(1);
    ui.set_lyrics_time_ms(2_600);
    advance(ui.window(), 600);
    dump(ui, "lyrics_status_timed_ru.png");

    assert_eq!(ui.get_lyrics_meta(), "Синхронизировано · LRCLIB");
    assert_eq!(ui.get_lyrics_active(), 1);
    assert_eq!(ui.get_lyrics_lines().row_count(), 6);
    let (w, h, timed_px) = snapshot(ui);
    let (sx0, sx1, sy0, sy1) = surface_bounds(&timed_px, w, h).expect("SidePane surface");
    let lyrics_top = sy0 + 64 + 1 + 36;
    let lyrics_bottom = sy1 + 1;
    let lyrics_x0 = sx0 + 1;
    let (timed_bright, timed_dim, _) =
        region_counts(w, &timed_px, lyrics_x0, sx1, lyrics_top, lyrics_bottom);
    assert!(
        timed_bright > 30,
        "active timed line must be bright white, got {timed_bright}"
    );
    assert!(
        timed_dim > 200,
        "other timed lines must stay dimmed, got {timed_dim}"
    );

    // Plain unsynced fallback uses the scrollable text branch with an honest status header.
    ui.set_lyrics_lines(ModelRc::new(VecModel::from(Vec::<LyricLineItem>::new())));
    ui.set_lyrics_text(
        "Первая строка обычного текста\nВторая строка обычного текста\nТретья строка".into(),
    );
    ui.set_lyrics_meta("Без синхронизации · LRCLIB".into());
    ui.set_lyrics_active(-1);
    ui.set_lyrics_time_ms(0);
    advance(ui.window(), 400);
    dump(ui, "lyrics_status_plain_ru.png");
    assert_eq!(ui.get_lyrics_meta(), "Без синхронизации · LRCLIB");
    assert_eq!(ui.get_lyrics_lines().row_count(), 0);
    let (w, _h, plain_px) = snapshot(ui);
    let (plain_bright, _, _) =
        region_counts(w, &plain_px, lyrics_x0, sx1, lyrics_top, lyrics_bottom);
    assert!(
        plain_bright > 30,
        "plain lyrics text must render bright, got {plain_bright}"
    );
    let diff = region_diff(
        w,
        &timed_px,
        &plain_px,
        lyrics_x0,
        sx1,
        lyrics_top,
        lyrics_bottom,
    );
    assert!(
        diff > 2_000,
        "timed list and plain text states must be visually distinct, diff={diff}"
    );
}
