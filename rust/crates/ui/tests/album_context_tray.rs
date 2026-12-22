//! Headless render/geometry checks for the album/track context sheet and the tray popup's
//! active-track header. Run with `cargo test -p aira-ui --offline`.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use aira_ui::{AppWindow, TrayPopupWindow};
use slint::platform::PointerEventButton;
use slint::{
    platform::WindowEvent, ComponentHandle, Image, LogicalPosition, Rgba8Pixel, SharedPixelBuffer,
};

fn solid_image(r: u8, g: u8, b: u8) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(16, 16);
    for px in buffer.make_mut_slice() {
        *px = Rgba8Pixel { r, g, b, a: 255 };
    }
    Image::from_rgba8(buffer)
}

/// Optional evidence dump: `AIRA_EVIDENCE_DIR=<dir>` writes PPM snapshots for visual review.
fn dump_ppm(shot: &slint::SharedPixelBuffer<Rgba8Pixel>, name: &str) {
    let Ok(dir) = std::env::var("AIRA_EVIDENCE_DIR") else {
        return;
    };
    let mut bytes = format!("P6\n{} {}\n255\n", shot.width(), shot.height()).into_bytes();
    for px in shot.as_slice() {
        bytes.extend_from_slice(&[px.r, px.g, px.b]);
    }
    let _ = std::fs::write(std::path::Path::new(&dir).join(name), bytes);
}

fn click(window: &impl slint::ComponentHandle, x: f32, y: f32) {
    let pos = LogicalPosition::new(x, y);
    window
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    window.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased {
            position: pos,
            button: PointerEventButton::Left,
        });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
}

#[test]
fn tray_header_and_track_sheet_render_and_behave() {
    let backend = i_slint_backend_testing::TestingBackend::new(
        i_slint_backend_testing::TestingBackendOptions {
            mock_time: true,
            threading: true,
            renderer_name: Some("skia".into()),
        },
    );
    slint::platform::set_platform(Box::new(backend)).expect("install testing platform");

    // --- Tray popup: active-track header adds 67 px and renders the cover ---
    let popup = TrayPopupWindow::new().expect("create TrayPopupWindow");
    popup.set_window_visible(true);
    popup.set_is_playing(true);
    popup.set_has_track(false);
    popup.show().expect("show tray popup");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    let base_size = popup.window().size();
    assert_eq!(base_size.width, 248);
    assert_eq!(base_size.height, 311);
    let shot_without = popup.window().take_snapshot().expect("snapshot tray");
    assert!(shot_without.width() > 0 && shot_without.height() > 0);

    popup.set_has_track(true);
    popup.set_now_title("Never Gonna Give You Up".into());
    popup.set_now_artist("Rick Astley".into());
    popup.set_now_cover(solid_image(230, 40, 90));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    // The host resizes the popup to `tray_popup_logical_height(true, true)` = 378 px
    // when opening (the testing backend does not follow Window height bindings).
    popup
        .window()
        .set_size(slint::LogicalSize::new(248.0, 378.0));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    let shot_with = popup
        .window()
        .take_snapshot()
        .expect("snapshot tray with track");
    assert_eq!(shot_with.width(), 248);
    assert_eq!(shot_with.height(), 378);
    dump_ppm(&shot_with, "tray-popup.ppm");
    // The 44 px cover thumbnail near the top-left must contain the cover colour.
    let pixels = shot_with.as_slice();
    let colored = (0..shot_with.height())
        .flat_map(|y| (0..shot_with.width()).map(move |x| (x, y)))
        .filter(|&(x, y)| {
            let px = pixels[(y * shot_with.width() + x) as usize];
            px.r > 180 && px.g < 90 && px.b > 50 && px.b < 140
        })
        .count();
    assert!(
        colored > 400,
        "active-track cover should be visible in the tray header (got {colored} px)"
    );

    let _ = popup.hide();

    // --- Track context sheet (old NowPlayingBottomSheet) ---
    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_show_track_menu(true);
    ui.set_track_menu_title("I Want It That Way".into());
    ui.set_track_menu_subtitle("Backstreet Boys".into());
    ui.set_track_menu_album("Millennium".into());
    ui.set_track_menu_album_id("MPREb_8lq7jQrHjAy".into());
    ui.set_track_menu_cover(solid_image(20, 160, 230));
    ui.set_track_menu_liked(true);
    ui.set_track_menu_download_state("downloaded".into());
    ui.show().expect("show AppWindow");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));

    let closed_flag = Rc::new(Cell::new(false));
    {
        let weak = ui.as_weak();
        let closed_ref = closed_flag.clone();
        ui.on_close_track_menu(move || {
            closed_ref.set(true);
            if let Some(ui) = weak.upgrade() {
                ui.set_show_track_menu(false);
            }
        });
    }
    // Clicking the scrim above the sheet must dismiss it.
    click(&ui, 20.0, 20.0);
    assert!(
        closed_flag.get(),
        "clicking the scrim must close the track context sheet"
    );

    // Reopen and verify the sheet renders a cover thumbnail and action rows at the bottom.
    ui.set_show_track_menu(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(320));
    let shot = ui.window().take_snapshot().expect("snapshot track sheet");
    let w = shot.width();
    let h = shot.height();
    assert!(w > 0 && h > 0);
    dump_ppm(&shot, "track-context-sheet.ppm");
    let bytes = shot.as_slice();
    let blue_pixels = (0..h)
        .flat_map(|y| (0..w).map(move |x| (x, y)))
        .filter(|&(x, y)| {
            let px = bytes[(y * w + x) as usize];
            px.b > 180 && px.r < 80 && px.g > 100
        })
        .count();
    assert!(
        blue_pixels > 200,
        "track sheet header cover should render (got {blue_pixels} px)"
    );
    // Bottom sheet scrim is dark at the top of the window; the sheet surface itself is opaque.
    let top = bytes[(10 * w + 10) as usize];
    assert!(top.a == 255, "scrim must be opaque");
}
