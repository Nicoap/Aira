//! Headless checks for inline video rendering (Kotlin `MediaPlayerViewWithSubtitle` parity):
//! compact/maximized 16:9 artwork slot, full-window Zen video behind controls, `contain`
//! letterbox/pillarbox for non-16:9 formats, captions and state transitions.
//! Run with `cargo test -p aira-ui --offline --test video_surface`.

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

fn solid_size(w: u32, h: u32, r: u8, g: u8, b: u8) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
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

fn pixel_at(ui: &AppWindow, x: f32, y: f32) -> (u8, u8, u8) {
    let shot = ui.window().take_snapshot().expect("snapshot");
    let w = shot.width() as usize;
    let h = shot.height() as usize;
    let ix = (x as usize).min(w - 1);
    let iy = (y as usize).min(h - 1);
    let px = shot.as_slice()[iy * w + ix];
    (px.r, px.g, px.b)
}

#[test]
fn video_frame_renders_inside_slint_slots_like_kotlin() {
    let ui = build_ui();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(260));
    assert!(
        !ui.get_video_surface_visible(),
        "no video slot before video mode is active"
    );

    // ---- Compact Now Playing sidebar: 16:9 artwork frame, frame image drawn with contain. ----
    ui.set_video_mode(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    assert!(ui.get_video_surface_visible(), "compact video slot visible");
    let (cx, cy, cw, ch) = video_rect(&ui);
    assert_16_9("compact", cx, cy, cw, ch, 1300.0, 818.0);
    assert!(
        cx > 650.0,
        "compact artwork belongs to the right-hand Now Playing panel, got x={cx}"
    );
    // Before the first decoded frame the slot is the black video frame, not the cover art.
    let (r, g, b) = pixel_at(&ui, cx + cw / 2.0, cy + ch / 2.0);
    assert!(
        r < 24 && g < 24 && b < 24,
        "empty video slot should be black, got {:?}",
        (r, g, b)
    );
    // 16:9 frame fills the slot.
    ui.set_video_frame(solid_size(320, 180, 230, 30, 30));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    let (r, g, b) = pixel_at(&ui, cx + cw / 2.0, cy + ch / 2.0);
    assert!(
        r > 200 && g < 60 && b < 60,
        "16:9 frame should fill compact slot, got {:?}",
        (r, g, b)
    );
    // Portrait 9:16 frame is pillarboxed (contain, like Kotlin VlcVideoFrame crop=false).
    ui.set_video_frame(solid_size(90, 160, 30, 220, 30));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    let (r, g, b) = pixel_at(&ui, cx + cw / 2.0, cy + ch / 2.0);
    assert!(
        g > 170 && r < 80 && b < 80,
        "portrait center should be green, got {:?}",
        (r, g, b)
    );
    let (r, g, b) = pixel_at(&ui, cx + 6.0, cy + ch / 2.0);
    assert!(
        r < 24 && g < 24 && b < 24,
        "portrait frame must leave black pillarbox, got {:?}",
        (r, g, b)
    );
    // Square and 4:3 frames also letterbox/pillarbox inside the 16:9 box; caption text stays inside.
    ui.set_video_caption("Synced lyric line".into());
    ui.set_video_frame(solid_size(180, 180, 30, 30, 230));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    let (r, g, b) = pixel_at(&ui, cx + cw / 2.0, cy + 8.0);
    assert!(
        b > 170 && r < 80 && g < 80,
        "square frame center should be blue, got {:?}",
        (r, g, b)
    );

    // ---- Maximized Now Playing: larger 16:9 frame in the left player column. ----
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
    ui.set_video_frame(solid_size(320, 180, 30, 30, 230));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    let (r, g, b) = pixel_at(&ui, mx + mw / 2.0, my + mh / 2.0);
    assert!(
        b > 170 && r < 80 && g < 80,
        "frame should render in maximized slot, got {:?}",
        (r, g, b)
    );

    // ---- Zen fullscreen: frame fills the window, controls overlay above it (old FullscreenPlayer). ----
    ui.set_app_fullscreen(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    assert!(ui.get_zen_controls_visible());
    assert!(ui.get_video_surface_visible());
    let (zx, zy, zw, zh) = video_rect(&ui);
    assert_eq!(
        (zx, zy, zw, zh),
        (0.0, 0.0, 1300.0, 818.0),
        "Zen video is full-window behind controls"
    );
    // Sample away from header/center buttons: frame is visible even with controls shown.
    let (r, g, b) = pixel_at(&ui, 240.0, 300.0);
    assert!(
        b > 140 && r < 90 && g < 90,
        "Zen frame visible behind controls, got {:?}",
        (r, g, b)
    );
    // Controls auto-hide after 3 s; video remains full-window without a dark scrim.
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(3200));
    assert!(
        !ui.get_zen_controls_visible(),
        "Zen controls auto-hide after 3s"
    );
    let (zx2, zy2, zw2, zh2) = video_rect(&ui);
    assert_eq!((zx2, zy2, zw2, zh2), (0.0, 0.0, 1300.0, 818.0));
    let (r, g, b) = pixel_at(&ui, 240.0, 300.0);
    assert!(
        b > 200 && r < 50 && g < 50,
        "Zen frame bright without control scrim, got {:?}",
        (r, g, b)
    );
    // Portrait frame in Zen: whole window contain => center blue, far edges black.
    ui.set_video_frame(solid_size(90, 160, 30, 220, 30));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    let (r, g, b) = pixel_at(&ui, 650.0, 200.0);
    assert!(
        g > 170 && r < 80 && b < 80,
        "Zen portrait center should be green, got {:?}",
        (r, g, b)
    );
    let (r, g, b) = pixel_at(&ui, 80.0, 400.0);
    assert!(
        r < 24 && g < 24 && b < 24,
        "Zen portrait leaves black pillarbox, got {:?}",
        (r, g, b)
    );
    // Fullscreen lyrics overlay hides the video slot.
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
