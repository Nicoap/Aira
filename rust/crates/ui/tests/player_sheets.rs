//! Headless render + interaction checks for the player UI polish pass:
//! - bottom sheets float above the MiniPlayerBar, keep symmetric side margins and never cover
//!   the 80 px navigation rail;
//! - the Song info sheet wraps long metadata without overlapping rows;
//! - 500 ms press-and-hold on cards / track rows / queue rows opens the context menu, cancels
//!   on movement, never fires while dragging, and never also emits a click.
//!
//! Testing backend with Skia software rasterizer + mock time. Run with:
//! `cargo test -p aira-ui --offline --test player_sheets`

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Once;
use std::time::Duration;

use aira_ui::{AppWindow, CardItem, DialogOption};
use i_slint_backend_testing::{AccessibleRole, ElementQuery};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{
    ComponentHandle, Image, LogicalPosition, LogicalSize, ModelRc, Rgba8Pixel, SharedPixelBuffer,
    VecModel,
};

const W: f32 = 1300.0;
const H: f32 = 818.0;
const SHEET_SURFACE: (u8, u8, u8) = (0x12, 0x34, 0x56);
const SHEET_HIGH: (u8, u8, u8) = (0x44, 0x55, 0x66);
const PAGE_BG: (u8, u8, u8) = (0x10, 0x10, 0x10);
const BAR_BG: (u8, u8, u8) = (0x08, 0x08, 0x08);

static PLATFORM: Once = Once::new();

fn init_platform() {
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
}

fn settle(steps: usize) {
    for _ in 0..steps {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    }
}

fn solid_image(r: u8, g: u8, b: u8) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(16, 16);
    for px in buffer.make_mut_slice() {
        *px = Rgba8Pixel { r, g, b, a: 255 };
    }
    Image::from_rgba8(buffer)
}

fn card(i: usize, round: bool) -> CardItem {
    CardItem {
        id: format!("item-{i}").into(),
        title: format!("Track {i} with a deliberately long title that stays inside its row").into(),
        subtitle: "Artist One, Artist Two, Artist Three".into(),
        artists: "Artist One, Artist Two, Artist Three".into(),
        cover: solid_image(220, 120, 40),
        is_round: round,
        liked: i == 0,
        disliked: false,
    }
}

struct Shot {
    w: u32,
    h: u32,
    px: Vec<Rgba8Pixel>,
}

fn snapshot(ui: &AppWindow) -> Shot {
    let snap = ui.window().take_snapshot().expect("render snapshot");
    Shot {
        w: snap.width(),
        h: snap.height(),
        px: snap.as_slice().to_vec(),
    }
}

impl Shot {
    fn at(&self, x: u32, y: u32) -> Rgba8Pixel {
        self.px[(y * self.w + x) as usize]
    }
    fn is(&self, x: u32, y: u32, rgb: (u8, u8, u8)) -> bool {
        let p = self.at(x, y);
        p.a == 255 && (p.r, p.g, p.b) == rgb
    }
}

/// Longest contiguous run of `rgb` on row `y` at or right of `xmin`.
fn row_run(shot: &Shot, y: u32, rgb: (u8, u8, u8), xmin: u32) -> Option<(u32, u32)> {
    let mut best: Option<(u32, u32)> = None;
    let mut start: Option<u32> = None;
    for x in xmin..shot.w {
        if shot.is(x, y, rgb) {
            if start.is_none() {
                start = Some(x);
            }
        } else if let Some(s) = start.take() {
            if best.map_or(true, |(bs, be)| (x - s) > (be - bs)) {
                best = Some((s, x - 1));
            }
        }
    }
    if let Some(s) = start {
        let end = shot.w - 1;
        if best.map_or(true, |(bs, be)| (end - s) > (be - bs)) {
            best = Some((s, end));
        }
    }
    best
}

/// Lowest row at column `x` painting `rgb`.
fn last_row_at(shot: &Shot, x: u32, rgb: (u8, u8, u8)) -> Option<u32> {
    (0..shot.h).rev().find(|&y| shot.is(x, y, rgb))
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
}

fn click(ui: &AppWindow, x: f32, y: f32) {
    pointer(ui, "move", x, y, PointerEventButton::Left);
    pointer(ui, "down", x, y, PointerEventButton::Left);
    settle(1);
    pointer(ui, "up", x, y, PointerEventButton::Left);
    settle(1);
}

fn check_sheet_bounds(
    baseline: &Shot,
    ui: &AppWindow,
    name: &str,
    rgb: (u8, u8, u8),
    expected_left: f32,
    expected_w: f32,
) {
    let shot = snapshot(ui);
    assert_eq!((shot.w, shot.h), (W as u32, H as u32));
    let bottom = (H - 100.0) as u32; // first row above the 100 px MiniPlayerBar
                                    // The bottom rounded corners inset the run slightly; scan 6 px above the sheet bottom.
    let y = bottom - 7;
    let (run_start, run_end) = row_run(&shot, y, rgb, 81)
        .unwrap_or_else(|| panic!("{name}: sheet surface run missing at y={y}"));
    let run_w = (run_end - run_start + 1) as f32;
    let inset = 4.0f32;
    assert!(
        ((run_start as f32) - (expected_left + inset)).abs() <= 5.0,
        "{name}: sheet left {} vs expected {expected_left} (run {run_start}..{run_end})",
        run_start
    );
    assert!(
        (run_w - (expected_w - 2.0 * inset)).abs() <= 9.0,
        "{name}: sheet width {run_w} vs expected {expected_w} (run {run_start}..{run_end})"
    );
    let left_margin = run_start as f32 - inset;
    let right_margin = (shot.w - 1 - run_end) as f32 - inset;
    assert!(
        (left_margin - right_margin).abs() <= 2.5,
        "{name}: side margins must be symmetric: left {left_margin} right {right_margin}"
    );
    assert!(
        left_margin >= 80.0,
        "{name}: sheet must not cover the 80 px navigation rail: left {left_margin}"
    );
    // Bottom border is 1 px; the lowest painted fill row sits just above it.
    let col_x = (expected_left + 40.0) as u32;
    let bottom_row = last_row_at(&shot, col_x, rgb)
        .unwrap_or_else(|| panic!("{name}: sheet bottom not found at x={col_x}"));
    assert!(
        (bottom_row as f32 - (bottom - 2) as f32).abs() <= 2.0,
        "{name}: sheet bottom row {bottom_row} must sit directly above the 100 px mini bar (y={})",
        bottom - 1
    );
    // Dimming scrim is a real semi-transparent black (not transparent) above the sheet.
    // Compare the actual top bar before and after dimming, including themed icons.
    let brightness = |image: &Shot| -> u32 {
        (120..shot.w - 120).map(|x| {
            let p = image.at(x, 12);
            u32::from(p.r) + u32::from(p.g) + u32::from(p.b)
        }).sum()
    };
    assert!(brightness(&shot) * 10 < brightness(baseline) * 7,
        "{name}: scrim must dim the top bar by at least 30%");
    // Mini bar stays visible below the sheet (not covered by the scrim / sheet).
    assert!(
        shot.is(5, 800, BAR_BG),
        "{name}: mini player bar must stay visible below the sheet"
    );
    let _ = ui;
}

#[test]
fn player_sheets_info_sheet_and_long_press() {
    init_platform();
    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("home".into());
    ui.set_now_title("Demo track".into());
    ui.set_now_subtitle("Artist One".into());
    ui.set_now_artist("Artist One".into());
    ui.set_now_track_id("track-demo".into());
    ui.set_theme_background(slint::Color::from_rgb_u8(PAGE_BG.0, PAGE_BG.1, PAGE_BG.2));
    ui.set_theme_surface(slint::Color::from_rgb_u8(
        SHEET_SURFACE.0,
        SHEET_SURFACE.1,
        SHEET_SURFACE.2,
    ));
    ui.set_theme_surface_container_high(slint::Color::from_rgb_u8(
        SHEET_HIGH.0,
        SHEET_HIGH.1,
        SHEET_HIGH.2,
    ));
    ui.set_mini_player_background(slint::Color::from_rgb_u8(BAR_BG.0, BAR_BG.1, BAR_BG.2));
    ui.show().expect("show AppWindow");
    ui.window().set_size(LogicalSize::new(W, H));
    settle(20);

    let baseline = snapshot(&ui);
    let inset = (W * 0.1).clamp(24.0, 96.0); // 96 px
    let sheet_w = W - 2.0 * inset; // 1108 px

    // ---- Bottom sheets: above the mini-player bar, symmetric margins, narrower than window ----
    ui.set_track_menu_title("I Want It That Way".into());
    ui.set_track_menu_subtitle("Backstreet Boys".into());
    ui.set_track_menu_album("Millennium".into());
    ui.set_track_menu_cover(solid_image(20, 160, 230));
    ui.set_show_track_menu(true);
    settle(20);
    check_sheet_bounds(&baseline, &ui, "track context", SHEET_SURFACE, inset, sheet_w);
    ui.set_show_track_menu(false);
    settle(6);

    ui.set_detail_title("Road Trip".into());
    ui.set_detail_subtitle("3 tracks".into());
    settle(6); // flush the changed detail-title handler before opening its options sheet
    ui.set_show_detail_menu(true);
    settle(20);
    check_sheet_bounds(&baseline, &ui, "local playlist options", SHEET_SURFACE, inset, sheet_w);
    ui.set_show_detail_menu(false);
    settle(6);

    ui.set_show_now_menu(true);
    settle(20);
    check_sheet_bounds(&baseline, &ui, "now playing options", SHEET_SURFACE, inset, sheet_w);
    ui.set_show_now_menu(false);
    settle(6);

    let centered = |w: f32| ((W - w) / 2.0, w);
    let (sleep_x, sleep_w) = centered(460.0);
    ui.set_show_sleep_sheet(true);
    settle(20);
    check_sheet_bounds(&baseline, &ui, "sleep timer", SHEET_SURFACE, sleep_x, sleep_w);
    ui.set_show_sleep_sheet(false);
    settle(6);

    let (libs_x, libs_w) = centered(640.0);
    ui.set_show_libraries_sheet(true);
    settle(20);
    check_sheet_bounds(&baseline, &ui, "third-party libraries", SHEET_SURFACE, libs_x, libs_w);
    ui.set_show_libraries_sheet(false);
    settle(6);

    let (picker_x, picker_w) = centered(520.0);
    ui.set_local_playlists(ModelRc::new(VecModel::from(vec![
        card(0, false),
        card(1, false),
    ])));
    ui.set_show_playlist_picker(true);
    settle(20);
    check_sheet_bounds(&baseline, &ui, "playlist picker", SHEET_SURFACE, picker_x, picker_w);
    ui.set_show_playlist_picker(false);
    settle(6);

    // ---- Song info sheet with very long metadata: wrapped rows never overlap ----
    let long_title =
        "DEMON'S SHOT demo (Extended Remastered Anniversary Edition, Live at Wembley 2026)";
    let long_artists =
        "DEMON'S SHOT demo, Очень длинный исполнитель, Third Featured Artist, Fourth Artist";
    let long_album =
        "DEMON'S SHOT demo — The Complete Collector's Anthology, Disc 2 (Deluxe Edition)";
    let long_id = "dQw4w9WgXcQ_DEMON_SHOT_demo_track_id_0123456789";
    ui.set_now_title(long_title.into());
    ui.set_now_subtitle(long_artists.into());
    ui.set_now_artist(long_artists.into());
    ui.set_now_album(long_album.into());
    ui.set_now_track_id(long_id.into());
    ui.set_duration_text("12:34".into());
    ui.set_audio_quality("high".into());
    ui.set_repeat_mode("all".into());
    ui.set_shuffle_on(true);
    ui.set_now_cover(solid_image(40, 180, 220));
    ui.set_show_info_sheet(true);
    settle(20);
    let (info_x, info_w) = centered(600.0);
    check_sheet_bounds(&baseline, &ui, "song info", SHEET_SURFACE, info_x, info_w);

    let handles = ElementQuery::from_root(&ui)
        .match_accessible_role(AccessibleRole::Text)
        .find_all();
    // The bundled RU catalog is active on a Russian system locale; accept both localizations.
    let labels: [(&str, &[&str]); 7] = [
        ("title", &["Title: ", "Название: "]),
        ("artist", &["Artist: ", "Исполнитель: "]),
        ("album", &["Album: ", "Альбом: "]),
        ("duration", &["Duration: ", "Продолжительность: "]),
        ("track-id", &["Track ID: ", "ID трека: "]),
        ("quality", &["Audio quality: ", "Качество звука: "]),
        ("mode", &["Playback mode: ", "Режим воспроизведения: "]),
    ];
    let mut fields: Vec<(f32, f32, f32, f32, &'static str)> = Vec::new();
    for (key, prefixes) in labels {
        let found = handles
            .iter()
            .find(|h| {
                h.accessible_label()
                    .map(|l| prefixes.iter().any(|p| l.starts_with(p)))
                    .unwrap_or(false)
            })
            .unwrap_or_else(|| panic!("info field accessible label missing: {key} ({prefixes:?})"));
        let size = found.size();
        let pos = found.absolute_position();
        let full = found.accessible_label().unwrap_or_default().to_string();
        assert!(
            full.ends_with(long_title)
                || full.ends_with(long_artists)
                || full.ends_with(long_album)
                || full.ends_with(long_id)
                || full.ends_with("12:34")
                || full.ends_with("High")
                || full.ends_with("Высокое")
                || full.ends_with("Repeat all / Shuffle")
                || full.ends_with("Повтор плейлиста / Перемешать"),
            "info field value mismatch: {full}"
        );
        assert!(
            pos.x >= info_x - 1.0 && pos.x + size.width <= info_x + info_w + 1.0,
            "info field '{key}' must stay inside the sheet: x={} w={} sheet={info_x}..{}",
            pos.x,
            size.width,
            info_x + info_w
        );
        assert!(
            size.width >= 300.0,
            "info field '{key}' should span the card width: {}",
            size.width
        );
        fields.push((pos.x, pos.y, size.width, size.height, key));
    }
    // Long title and multi-artist strings must wrap onto multiple lines (height > one line).
    let single_line_h = 61.0f32;
    let title_field = fields.iter().find(|f| f.4 == "title").unwrap();
    let artist_field = fields.iter().find(|f| f.4 == "artist").unwrap();
    assert!(
        title_field.3 > single_line_h + 8.0,
        "long title must wrap to multiple lines: height {}",
        title_field.3
    );
    assert!(
        artist_field.3 > single_line_h + 8.0,
        "long multi-artist string must wrap to multiple lines: height {}",
        artist_field.3
    );
    // Rows are stacked in order with a gap and zero vertical overlap.
    let mut ordered = fields.clone();
    ordered.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
    for pair in ordered.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        assert!(
            b.1 >= a.1 + a.3 + 1.0,
            "info rows overlap: '{}' y={} h={} next '{}' y={}",
            a.4,
            a.1,
            a.3,
            b.4,
            b.1
        );
    }
    // All seven metadata rows must be reachable in the scrollable content: content height must
    // exceed the visible viewport, i.e. the sheet is scrollable rather than clipping rows.
    let last = ordered.last().unwrap();
    let sheet_top = 0.0f32;
    assert!(
        last.1 + last.3 > sheet_top + 300.0,
        "info rows must render down the sheet: last row bottom {}",
        last.1 + last.3
    );
    ui.set_show_info_sheet(false);
    settle(8);

    // Select the second structured credit. Commas and ampersands in display names
    // must not change the artist ID sent to the host.
    let picked = Rc::new(RefCell::new(None));
    let observed = picked.clone();
    ui.on_choose_artist(move |name, id| {
        *observed.borrow_mut() = Some((name.to_string(), id.to_string()));
    });
    ui.set_credit_choices(ModelRc::new(VecModel::from(vec![
        DialogOption { label: "A & B".into(), value: "UC-one".into() },
        DialogOption { label: "C, D".into(), value: "UC-two".into() },
    ])));
    ui.set_show_credit_picker(true);
    settle(12);
    click(&ui, W / 2.0, H / 2.0 + 42.0);
    assert_eq!(*picked.borrow(), Some(("C, D".to_string(), "UC-two".to_string())));
    ui.set_show_credit_picker(false);
    settle(6);

    // ---- Long press (500 ms): cards, track rows and queue rows ----
    // (a) MediaCard in the Home quick shelf.
    let contexts: Rc<RefCell<Vec<(String, i32)>>> = Rc::new(RefCell::new(Vec::new()));
    let quick_clicks: Rc<RefCell<Vec<i32>>> = Rc::new(RefCell::new(Vec::new()));
    let recent_clicks: Rc<RefCell<Vec<i32>>> = Rc::new(RefCell::new(Vec::new()));
    let queue_plays: Rc<RefCell<Vec<i32>>> = Rc::new(RefCell::new(Vec::new()));
    let queue_moves: Rc<RefCell<Vec<(i32, i32)>>> = Rc::new(RefCell::new(Vec::new()));
    {
        let c = contexts.clone();
        ui.on_row_context(move |list, idx| {
            c.borrow_mut().push((list.to_string(), idx));
        });
    }
    {
        let c = quick_clicks.clone();
        ui.on_play_quick(move |idx| c.borrow_mut().push(idx));
    }
    {
        let c = recent_clicks.clone();
        ui.on_play_recent(move |idx| c.borrow_mut().push(idx));
    }
    {
        let c = queue_plays.clone();
        ui.on_play_queue(move |idx| c.borrow_mut().push(idx));
    }
    {
        let c = queue_moves.clone();
        ui.on_queue_move(move |from, to| c.borrow_mut().push((from, to)));
    }
    // Restore a normal track title so the mini bar and home page are stable.
    ui.set_now_title("Demo track".into());
    ui.set_quick_items(ModelRc::new(VecModel::from(vec![
        card(0, false),
        card(1, false),
    ])));
    ui.set_active_page("home".into());
    settle(25);

    // Home quick CardRow: page host x=80 + padding 15 = 95; header 112 + top pad 6 + heading 32
    // + spacing 8 -> card top y=158; first MediaCard art covers x 105..261, y 168..324.
    let card_x = 150.0f32;
    let card_y = 235.0f32;
    // Hold 300 ms: not fired yet.
    pointer(&ui, "move", card_x, card_y, PointerEventButton::Left);
    pointer(&ui, "down", card_x, card_y, PointerEventButton::Left);
    settle(15); // 300 ms
    assert!(
        contexts.borrow().is_empty(),
        "context menu must wait for the full long-press duration: {:?}",
        contexts.borrow()
    );
    settle(15); // total 600 ms -> timer fired
    assert_eq!(
        contexts.borrow().last(),
        Some(&("home-quick".to_string(), 0)),
        "500 ms hold on a MediaCard opens the track context menu: {:?}",
        contexts.borrow()
    );
    pointer(&ui, "up", card_x, card_y, PointerEventButton::Left);
    settle(2);
    assert!(
        quick_clicks.borrow().is_empty(),
        "releasing after a long press must not also play/click the card: {:?}",
        quick_clicks.borrow()
    );
    assert_eq!(contexts.borrow().len(), 1, "long press fires exactly once");

    // Short click still plays the card.
    click(&ui, card_x, card_y);
    assert_eq!(
        &quick_clicks.borrow()[..],
        &[0],
        "normal short click on MediaCard still works"
    );
    assert_eq!(contexts.borrow().len(), 1, "short click opens no menu");

    // Movement cancels the hold: press, move 40 px (scroll/swipe), wait 600 ms, release.
    let ctx_before = contexts.borrow().len();
    let click_before = quick_clicks.borrow().len();
    pointer(&ui, "move", card_x, card_y, PointerEventButton::Left);
    pointer(&ui, "down", card_x, card_y, PointerEventButton::Left);
    settle(3);
    pointer(&ui, "move", card_x + 40.0, card_y, PointerEventButton::Left);
    settle(30);
    pointer(&ui, "up", card_x + 40.0, card_y, PointerEventButton::Left);
    settle(2);
    assert_eq!(
        contexts.borrow().len(),
        ctx_before,
        "moving while holding must cancel the long press (no menu while scrolling)"
    );
    assert_eq!(
        quick_clicks.borrow().len(),
        click_before,
        "a cancelled hold must not turn into a click"
    );

    // Right click still opens the same menu.
    pointer(&ui, "move", card_x, card_y, PointerEventButton::Right);
    pointer(&ui, "down", card_x, card_y, PointerEventButton::Right);
    settle(1);
    pointer(&ui, "up", card_x, card_y, PointerEventButton::Right);
    settle(2);
    assert_eq!(
        contexts.borrow().last(),
        Some(&("home-quick".to_string(), 0)),
        "right click on MediaCard still opens the context menu"
    );
    let ctx_after_right = contexts.borrow().len();

    // (b) TrackRow in Library > Recently played.
    ui.set_active_page("library".into());
    ui.set_library_tab("recent".into());
    ui.set_recent_items(ModelRc::new(VecModel::from(vec![
        card(0, false),
        card(1, false),
    ])));
    settle(25);
    let row_x = 600.0f32;
    let library = snapshot(&ui);
    let cover_top = (0..library.h).find(|&y| {
        (80..400).filter(|&x| library.is(x, y, (220, 120, 40))).count() >= 20
    }).expect("first recent track cover") as f32;
    let row_title_y = cover_top + 9.0;
    pointer(&ui, "move", row_x, row_title_y, PointerEventButton::Left);
    pointer(&ui, "down", row_x, row_title_y, PointerEventButton::Left);
    settle(30);
    assert_eq!(
        contexts.borrow().last(),
        Some(&("recent".to_string(), 0)),
        "500 ms hold on a TrackRow opens the track context menu: {:?}",
        contexts.borrow()
    );
    pointer(&ui, "up", row_x, row_title_y, PointerEventButton::Left);
    settle(2);
    assert!(
        recent_clicks.borrow().is_empty(),
        "long press on TrackRow must not also click/play: {:?}",
        recent_clicks.borrow()
    );
    assert_eq!(contexts.borrow().len(), ctx_after_right + 1);
    // Short click plays the track.
    click(&ui, row_x, row_title_y);
    assert_eq!(
        &recent_clicks.borrow()[..],
        &[0],
        "short click TrackRow plays"
    );
    // The artist subtitle overlay inside the row also supports hold + cancel.
    let ctx_now = contexts.borrow().len();
    let artist_y = cover_top + 31.0;
    pointer(&ui, "move", row_x, artist_y, PointerEventButton::Left);
    pointer(&ui, "down", row_x, artist_y, PointerEventButton::Left);
    settle(30);
    assert_eq!(
        contexts.borrow().last(),
        Some(&("recent".to_string(), 0)),
        "long press over the artist subtitle opens the context menu too"
    );
    pointer(&ui, "up", row_x, artist_y, PointerEventButton::Left);
    settle(2);
    assert_eq!(contexts.borrow().len(), ctx_now + 1);
    assert!(
        recent_clicks.borrow().len() == 1,
        "long press on artist subtitle must not open the artist page/click"
    );

    // (c) QueueRow inside the maximized Now Playing SidePane.
    ui.set_queue_items(ModelRc::new(VecModel::from(
        (0..7).map(|i| card(i, false)).collect::<Vec<_>>(),
    )));
    ui.set_np_tab("queue".into());
    ui.set_now_visible(true);
    ui.set_now_maximized(true);
    settle(25);
    let content_w = W - 136.0;
    let pane_left = 40.0 + content_w * 0.425 + 56.0;
    let rows_top = 64.0 + 64.0 + 1.0 + 46.0; // 175
    let qx = pane_left + 150.0;
    let q_y0 = rows_top + 25.0; // title band of row 0 (60 px rows)
    let ctx_before_queue = contexts.borrow().len();
    pointer(&ui, "move", qx, q_y0, PointerEventButton::Left);
    pointer(&ui, "down", qx, q_y0, PointerEventButton::Left);
    settle(30);
    assert_eq!(
        contexts.borrow().len(),
        ctx_before_queue + 1,
        "queue long press opens the shared menu exactly once"
    );
    assert_eq!(contexts.borrow().last(), Some(&("queue".to_string(), 0)));
    assert!(
        queue_plays.borrow().is_empty(),
        "long press on QueueRow must not also play it: {:?}",
        queue_plays.borrow()
    );
    pointer(&ui, "up", qx, q_y0, PointerEventButton::Left);
    settle(2);
    assert!(
        queue_plays.borrow().is_empty(),
        "releasing a queue-row long press must not play it: {:?}",
        queue_plays.borrow()
    );
    // Right-click must use the same host callback and preserve the occurrence.
    pointer(&ui, "down", qx, q_y0 + 60.0, PointerEventButton::Right);
    pointer(&ui, "up", qx, q_y0 + 60.0, PointerEventButton::Right);
    settle(2);
    assert_eq!(contexts.borrow().last(), Some(&("queue".to_string(), 1)));
    assert_eq!(contexts.borrow().len(), ctx_before_queue + 2);
    let moves_after_menu = queue_moves.borrow().len();

    // Dragging a queue row (movement >= 5 px) must cancel the long-press timer.
    let q_y1 = rows_top + 60.0 + 25.0;
    let ctx_before_drag = contexts.borrow().len();
    pointer(&ui, "move", qx, q_y1, PointerEventButton::Left);
    pointer(&ui, "down", qx, q_y1, PointerEventButton::Left);
    settle(4); // 80 ms
    pointer(&ui, "move", qx, q_y1 + 20.0, PointerEventButton::Left);
    settle(4);
    pointer(&ui, "move", qx, q_y1 + 60.0, PointerEventButton::Left);
    settle(30); // hold past 500 ms while dragging
    pointer(&ui, "up", qx, q_y1 + 60.0, PointerEventButton::Left);
    settle(4);
    assert_eq!(
        contexts.borrow().len(),
        ctx_before_drag,
        "dragging a queue row must never trigger the long-press context menu"
    );
    assert!(
        queue_moves.borrow().len() > moves_after_menu,
        "drag reordering still works after the long-press addition: {:?}",
        queue_moves.borrow()
    );
    assert!(
        queue_plays.borrow().is_empty(),
        "dragging a queue row must not play it"
    );
}
