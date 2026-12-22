//! Headless geometry checks for the inline video surface slot (Kotlin
//! MediaPlayerViewWithSubtitle placement): compact Now Playing art slot, maximized Now Playing art
//! slot, Zen fullscreen fit and overlay visibility. Run with `cargo test -p aira-ui --offline`.

use std::sync::Once;
use std::time::Duration;

use aira_ui::AppWindow;
use slint::{ComponentHandle, Image, LogicalSize, Rgba8Pixel, SharedPixelBuffer};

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

fn build_ui() -> AppWindow {
    init_backend();
    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("home".into());
    ui.set_now_visible(true);
    ui.set_now_track_id("video-track".into());
    ui.set_now_title("Video Track With A Very Long Title To Keep Layout Realistic".into());
    ui.set_now_subtitle("Artist".into());
    ui.set_now_artist("Artist".into());
    ui.set_now_cover(solid_image(0, 210, 255));
    ui.set_np_tab("queue".into());
    ui.set_is_playing(true);
    ui.set_position(0.2);
    ui.set_position_text("0:42".into());
    ui.set_duration_text("3:30".into());
    ui.set_volume(0.5);
    ui.show().expect("show AppWindow");
    ui.window().set_size(LogicalSize::new(1300.0, 818.0));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    ui
}

fn assert_16_9(label: &str, x: f32, y: f32, w: f32, h: f32, win_w: f32, win_h: f32) {
    assert!(w >= 120.0 && h >= 60.0, "{label}: too small: {w}x{h}");
    let ratio = w / h;
    assert!(
        (ratio - 16.0 / 9.0).abs() < 0.03,
        "{label}: expected 16:9, got {w}x{h} ({ratio})"
    );
    assert!(x >= -0.5 && y >= -0.5, "{label}: offscreen origin {x},{y}");
    assert!(
        x + w <= win_w + 0.5 && y + h <= win_h + 0.5,
        "{label}: rect {x},{y} {w}x{h} escapes window {win_w}x{win_h}"
    );
}

fn video_rect(ui: &AppWindow) -> (f32, f32, f32, f32) {
    (
        ui.get_video_surface_x(),
        ui.get_video_surface_y(),
        ui.get_video_surface_w(),
        ui.get_video_surface_h(),
    )
}

#[test]
fn video_surface_follows_compact_maximized_and_zen_layouts() {
    let ui = build_ui();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(260));
    assert!(
        !ui.get_video_surface_visible(),
        "no video surface before video mode is active"
    );

    // ---- Compact Now Playing sidebar: artwork slot turns into a 16:9 frame. ----
    ui.set_video_mode(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    assert!(ui.get_video_surface_visible(), "compact video slot visible");
    let (cx, cy, cw, ch) = video_rect(&ui);
    assert_16_9("compact", cx, cy, cw, ch, 1300.0, 818.0);
    assert!(
        cx > 650.0,
        "compact artwork belongs to the right-hand Now Playing panel, got x={cx}"
    );
    // The artwork slot must paint black behind the native child window instead of the cover.
    let shot = ui.window().take_snapshot().expect("snapshot compact");
    let px = shot.as_slice()
        [((cy + ch / 2.0) as usize) * shot.width() as usize + (cx + cw / 2.0) as usize];
    assert!(
        px.r < 24 && px.g < 24 && px.b < 24,
        "video frame should be black behind embedded video, got {px:?}"
    );

    // ---- Maximized Now Playing: left player column gets a larger 16:9 frame. ----
    ui.set_now_maximized(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(260));
    assert!(ui.get_video_surface_visible());
    let (mx, my, mw, mh) = video_rect(&ui);
    assert_16_9("maximized", mx, my, mw, mh, 1300.0, 818.0);
    assert!(
        mw > cw,
        "maximized video ({mw}x{mh}) should be larger than compact ({cw}x{ch})"
    );
    assert!(
        mx < 650.0,
        "maximized artwork sits in the left column, got x={mx}"
    );
    assert!(
        my >= 64.0,
        "maximized artwork starts below the 64px header, got y={my}"
    );

    // ---- Zen fullscreen: 16:9 fit inside the area left free by the controls. ----
    ui.set_app_fullscreen(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    assert!(ui.get_zen_controls_visible());
    assert!(ui.get_video_surface_visible());
    let (zx, zy, zw, zh) = video_rect(&ui);
    assert_16_9("zen controls", zx, zy, zw, zh, 1300.0, 818.0);
    assert!(zy >= 67.0, "Zen video leaves the header visible, y={zy}");
    assert!(
        zy + zh <= 818.0 - 117.0,
        "Zen video leaves the bottom controls visible, bottom={}",
        zy + zh
    );
    // After 3s the controls auto-hide and the video may use the full window height.
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(3200));
    assert!(
        !ui.get_zen_controls_visible(),
        "Zen controls auto-hide after 3s"
    );
    let (zx2, zy2, zw2, zh2) = video_rect(&ui);
    assert_16_9("zen hidden controls", zx2, zy2, zw2, zh2, 1300.0, 818.0);
    assert!(
        zh2 > zh + 60.0,
        "Zen video grows after controls hide: {zh} -> {zh2}"
    );
    // Fullscreen lyrics overlay hides the native video surface entirely.
    ui.set_show_fullscreen_lyrics(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    assert!(!ui.get_video_surface_visible());

    // Leaving Zen restores the normal window video slot; leaving video mode hides it.
    ui.set_show_fullscreen_lyrics(false);
    ui.set_app_fullscreen(false);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    assert!(ui.get_video_surface_visible());
    ui.set_video_mode(false);
    assert!(!ui.get_video_surface_visible());
}
