//! Headless placement / information-architecture regression checks.
//!
//! Covers the layout-logic pass:
//! - Now Playing's info button opens the Song info sheet while the header kebab keeps
//!   opening the Now Playing options sheet.
//! - Library "Your library" completes the 3x2 tile grid with "Recently played" (so the
//!   `recent` tab is reachable); the separate "Recently added" page is gone.
//! - Local playlist rename/delete live in the detail overflow sheet instead of inline in
//!   the primary play/download/like action row.
//! - Add-to-playlist picker rows no longer render dead like / more buttons.
//!
//! Run with `cargo test -p aira-ui --offline`. Set `AIRA_EVIDENCE_DIR=<dir>` to dump the
//! rendered frames as PPM files for visual review.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use aira_ui::{AppWindow, CardItem};
use slint::platform::PointerEventButton;
use slint::{
    platform::WindowEvent, ComponentHandle, Image, LogicalPosition, LogicalSize, ModelRc,
    Rgba8Pixel, SharedPixelBuffer, VecModel,
};

fn solid_image(r: u8, g: u8, b: u8) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(16, 16);
    for px in buffer.make_mut_slice() {
        *px = Rgba8Pixel { r, g, b, a: 255 };
    }
    Image::from_rgba8(buffer)
}

fn dump_ppm(shot: &slint::SharedPixelBuffer<Rgba8Pixel>, name: &str) {
    let Ok(dir) = std::env::var("AIRA_EVIDENCE_DIR") else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let mut bytes = format!("P6\n{} {}\n255\n", shot.width(), shot.height()).into_bytes();
    for px in shot.as_slice() {
        bytes.extend_from_slice(&[px.r, px.g, px.b]);
    }
    let _ = std::fs::write(std::path::Path::new(&dir).join(name), bytes);
}

fn click(ui: &AppWindow, x: f32, y: f32) {
    let pos = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
}

/// Advance mock time in small steps so Slint timers (page-enter fade, etc.) and
/// animations converge before snapshotting or clicking.
fn settle(ui: &AppWindow, steps: usize) {
    for _ in 0..steps {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
        let _ = ui;
    }
}

fn size_ui(ui: &AppWindow) {
    ui.window().set_size(LogicalSize::new(1280.0, 780.0));
    ui.show().expect("show AppWindow");
    settle(ui, 20);
}

#[test]
fn layout_logic_regressions() {
    let backend = i_slint_backend_testing::TestingBackend::new(
        i_slint_backend_testing::TestingBackendOptions {
            mock_time: true,
            threading: true,
            renderer_name: Some("skia".into()),
        },
    );
    slint::platform::set_platform(Box::new(backend)).expect("install testing platform");

    let ui = AppWindow::new().expect("create AppWindow");
    ui.window().set_size(LogicalSize::new(1280.0, 780.0));
    ui.set_active_page("home".into());
    size_ui(&ui);

    // ------------------------------------------------------------------
    // 1. Now Playing compact panel: info icon -> Song info, header kebab -> options.
    // ------------------------------------------------------------------
    ui.set_now_title("Midnight City".into());
    ui.set_now_subtitle("M83".into());
    ui.set_now_artist("M83".into());
    ui.set_now_track_id("track-layout-logic".into());
    ui.set_now_visible(true);
    settle(&ui, 20);

    // Geometry at 1280x780: rail 80; compact panel x = 80 + 1200*0.65 + 8 = 868, w = 412.
    // Header is 64 px, artwork 240 px (compact-art-size), spacing 16, title row height 60.
    let panel_x = 80.0 + 1200.0 * 0.65 + 8.0;
    let panel_w = 1200.0 * 0.35 - 8.0;
    let title_row_center_y = 64.0 + 240.0 + 16.0 + 30.0;

    // The host opens the shared menu for the current queue occurrence.
    let weak = ui.as_weak();
    ui.on_row_context(move |list, idx| {
        assert_eq!(list.as_str(), "current");
        assert_eq!(idx, 0);
        weak.unwrap().set_show_track_menu(true);
    });
    click(&ui, panel_x + panel_w - 8.0 - 19.0, 32.0);
    assert!(
        !ui.get_show_info_sheet(),
        "header kebab must not open the Song info sheet"
    );
    assert!(
        ui.get_show_track_menu(),
        "header kebab must still open the shared track menu"
    );
    ui.set_show_track_menu(false);
    settle(&ui, 15);

    // Title row info button (right padding 16, button 36, centered): opens Song info.
    click(&ui, panel_x + panel_w - 16.0 - 18.0, title_row_center_y);
    assert!(
        ui.get_show_info_sheet(),
        "info icon in the Now Playing title row must open the Song info sheet"
    );
    assert!(
        !ui.get_show_track_menu(),
        "info icon must not open the shared track menu"
    );
    let shot = ui.window().take_snapshot().expect("snapshot song info");
    dump_ppm(&shot, "nowplaying-info-sheet.ppm");
    ui.set_show_info_sheet(false);
    ui.set_now_visible(false);
    settle(&ui, 15);

    // ------------------------------------------------------------------
    // 2. Library: 6-tile grid; no separate "Recently added" section remains.
    // ------------------------------------------------------------------
    let changed = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
    {
        let changed = changed.clone();
        ui.on_setting_changed(move |section, value| {
            changed
                .borrow_mut()
                .push((section.to_string(), value.to_string()));
        });
    }
    ui.set_active_page("library".into());
    ui.set_library_tab("your".into());
    settle(&ui, 30);
    let shot = ui.window().take_snapshot().expect("snapshot library");
    dump_ppm(&shot, "library-your-tiles.ppm");

    // Page host x=80, w=1200; column padding 16 -> tiles container x 96..1264, top 112, h 254.
    // Tile 6 ("Recently played") sits bottom-right at y 288..366.
    click(&ui, 974.0, 325.0);
    assert_eq!(
        ui.get_library_tab(),
        "recent",
        "bottom-right Library tile must open the Recently played view"
    );
    ui.set_library_tab("your".into());
    settle(&ui, 6);

    // Top-left tile still opens Favorite; sanity check that coordinates are right.
    click(&ui, 385.0, 151.0);
    assert_eq!(ui.get_library_tab(), "liked");
    ui.set_library_tab("your".into());
    settle(&ui, 6);
    assert!(
        !changed
            .borrow()
            .iter()
            .any(|(section, value)| section == "home" && value == "recent"),
        "Library must not navigate to the removed Recently added page: {:?}",
        changed.borrow()
    );
    changed.borrow_mut().clear();

    // ------------------------------------------------------------------
    // 3. Local playlist detail: rename/delete live in the overflow sheet.
    // ------------------------------------------------------------------
    ui.set_active_page("detail".into());
    ui.set_detail_kind("local".into());
    ui.set_detail_title("Road Trip".into());
    ui.set_detail_subtitle("3 tracks".into());
    ui.set_detail_cover(solid_image(230, 60, 140));
    settle(&ui, 30);
    // Flush the detail-title change handler (it closes the sheet) before opening the sheet.
    ui.set_show_detail_menu(true);
    settle(&ui, 20);
    let shot = ui
        .window()
        .take_snapshot()
        .expect("snapshot detail options");
    dump_ppm(&shot, "local-playlist-options.ppm");

    // Sheets float above the 84 px MiniPlayerBar at the bottom: overlay height 780-84=696.
    // Detail sheet: 234 px tall -> y = 696 - 234 = 462; padding-top 8; handle 16, header 65,
    // divider 13 -> Rename row 564..612 (center 588), Delete row 612..660 (center 636).
    click(&ui, 640.0, 588.0);
    assert_eq!(
        changed.borrow().last(),
        Some(&("local".to_string(), "rename".to_string())),
        "Rename playlist row must trigger the rename dialog"
    );
    assert!(
        !ui.get_show_detail_menu(),
        "options sheet must close after choosing an action"
    );
    changed.borrow_mut().clear();

    ui.set_show_detail_menu(true);
    settle(&ui, 20);
    click(&ui, 640.0, 636.0);
    assert_eq!(
        changed.borrow().last(),
        Some(&("local".to_string(), "delete".to_string())),
        "Delete playlist row must trigger the delete confirmation"
    );
    assert!(!ui.get_show_detail_menu());
    changed.borrow_mut().clear();

    // ------------------------------------------------------------------
    // 4. Add-to-playlist picker rows: no dead like / more buttons.
    // ------------------------------------------------------------------
    ui.set_local_playlists(ModelRc::new(VecModel::from(vec![CardItem {
        id: "1".into(),
        title: "Mix".into(),
        subtitle: "2 tracks".into(),
        artists: String::new().into(),
        cover: solid_image(230, 40, 90),
        is_round: false,
        liked: false,
        disliked: false,
    }])));
    ui.set_show_playlist_picker(true);
    settle(&ui, 20);
    let shot = ui.window().take_snapshot().expect("snapshot picker");
    dump_ppm(&shot, "add-to-playlist-picker.ppm");
    let w = shot.width() as usize;
    let px = shot.as_slice();
    let at = |x: usize, y: usize| px[y * w + x];

    // Sheet x = 380..900 (centered 520 wide), y = 696 - 440 = 256; row starts at y 330, h 58.
    // Cover thumbnail (x 415..457) must be the tinted cover colour.
    let mut cover_px = 0;
    for y in 334..382 {
        for x in 416..456 {
            let p = at(x, y);
            if p.r > 180 && p.g < 90 && p.b > 60 && p.b < 150 {
                cover_px += 1;
            }
        }
    }
    assert!(
        cover_px > 600,
        "picker row cover should render (got {cover_px} px)"
    );
    // Right 90 px band of the row (x 790..880): with dead like/more buttons it contains
    // bright icon pixels; without them only the flat sheet surface remains.
    let sheet_x = (1280 - 520) / 2;
    let mut bright_right = 0;
    for y in 332..384 {
        for x in (sheet_x + 520 - 110)..(sheet_x + 520 - 14) {
            let p = at(x, y);
            if p.r > 95 || p.g > 95 || p.b > 95 {
                bright_right += 1;
            }
        }
    }
    assert_eq!(
        bright_right, 0,
        "add-to-playlist rows must not draw like/more icons on the right (got {bright_right} bright px)"
    );

    let _ = ui.hide();
}
