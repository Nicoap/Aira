//! Headless render/interaction checks for the Dynamic Island window.
//!
//! Uses Slint's testing backend with the Skia software rasterizer so snapshots have real RGBA
//! pixels. Run with `cargo test -p aira-ui --offline`.

use std::sync::Once;
use std::time::Duration;

use aira_ui::motion::{ControlState, RepeatMode};
use aira_ui::motion_host::MotionHost;
use aira_ui::{island_bottom_edge_path, island_silhouette_path, IslandWindow, Motion};
use slint::platform::WindowEvent;
use slint::{ComponentHandle, LogicalPosition};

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

fn snapshot(island: &IslandWindow) -> (u32, u32, Vec<slint::Rgba8Pixel>) {
    let shot = island
        .window()
        .take_snapshot()
        .expect("render island snapshot");
    (shot.width(), shot.height(), shot.as_slice().to_vec())
}

fn luminance(p: slint::Rgba8Pixel) -> u32 {
    (p.r as u32 * 2126 + p.g as u32 * 7152 + p.b as u32 * 722) / 10000
}

fn bright_pixels(
    w: u32,
    pixels: &[slint::Rgba8Pixel],
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    min_luma: u32,
) -> usize {
    let mut count = 0;
    for y in y0..y1.min(pixels.len() as u32 / w) {
        for x in x0..x1.min(w) {
            if luminance(pixels[(y * w + x) as usize]) >= min_luma {
                count += 1;
            }
        }
    }
    count
}

fn region_diff(
    w: u32,
    a: &[slint::Rgba8Pixel],
    b: &[slint::Rgba8Pixel],
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
) -> usize {
    let mut changed = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            let i = (y * w + x) as usize;
            if a[i].r != b[i].r || a[i].g != b[i].g || a[i].b != b[i].b || a[i].a != b[i].a {
                changed += 1;
            }
        }
    }
    changed
}

fn set_wave(island: &IslandWindow, playing: bool, active: bool, phase: f32) {
    island.set_silhouette_path_compact(
        island_silhouette_path(264.0, 60.0, phase, playing, active).into(),
    );
    island.set_silhouette_path_expanded(
        island_silhouette_path(424.0, 202.0, phase, playing, active).into(),
    );
    island
        .set_edge_path_compact(island_bottom_edge_path(264.0, 60.0, phase, playing, active).into());
    island.set_edge_path_expanded(
        island_bottom_edge_path(424.0, 202.0, phase, playing, active).into(),
    );
}

fn parse_l_points(path: &str) -> Vec<(f32, f32)> {
    path.split(" L ")
        .skip(1)
        .filter_map(|part| {
            let mut it = part.split_whitespace();
            let x = it.next()?.parse::<f32>().ok()?;
            let y = it.next()?.parse::<f32>().ok()?;
            Some((x, y))
        })
        .collect()
}

fn wave_points(path: &str, max_x: f32) -> Vec<f32> {
    parse_l_points(path)
        .into_iter()
        .filter(|(x, _)| *x > 24.5 && *x < max_x - 24.5)
        .map(|(_, y)| y)
        .collect()
}

fn opaque_pixels(
    w: u32,
    pixels: &[slint::Rgba8Pixel],
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
) -> usize {
    let mut n = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            if pixels[(y * w + x) as usize].a > 180 {
                n += 1;
            }
        }
    }
    n
}

#[test]
fn island_silhouette_bottom_edge_is_downward_wave() {
    // No track: flat bottom edge between rounded corners at content height (60 - 24 = 36).
    let flat = island_silhouette_path(264.0, 60.0, 0.0, false, false);
    assert!(flat.starts_with("M 0 0 L 264.00 0"), "{flat}");
    assert!(flat.ends_with("Z"), "{flat}");
    let ys = wave_points(&flat, 264.0);
    assert!(!ys.is_empty());
    for y in ys {
        assert!(
            (y - 36.0).abs() < 0.01,
            "flat bottom edge expected y=36, got {y}"
        );
    }

    // Paused track: only a tiny downward breathing curve from the baseline.
    let paused = island_silhouette_path(264.0, 60.0, 0.0, false, true);
    let paused_max = wave_points(&paused, 264.0)
        .into_iter()
        .fold(0.0f32, f32::max);
    assert!(
        paused_max > 36.1 && paused_max < 37.4,
        "paused max={paused_max}"
    );

    // Playing: bottom edge itself bends DOWN below the 178 baseline (up to 20 px max).
    let a = island_silhouette_path(424.0, 202.0, 0.0, true, true);
    let b = island_silhouette_path(424.0, 202.0, 1.7, true, true);
    assert_ne!(a, b, "playing wave must animate with phase");
    let (min_y, max_y) = wave_points(&a, 424.0)
        .into_iter()
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), y| {
            (lo.min(y), hi.max(y))
        });
    assert!(
        min_y >= 177.9,
        "wave should start at/under baseline, min={min_y}"
    );
    assert!(
        max_y > 190.0 && max_y <= 198.2,
        "wave must bulge downward visibly, max={max_y}"
    );
    // Expanded height 202 leaves the wave (max 178 + 20 = 198) inside the 24 px bottom margin.
    let _ = island_silhouette_path(424.0, 202.0, 0.0, false, false);
}

#[test]
fn island_window_renders_metadata_marquee_wave_and_localized_labels() {
    init_backend();
    let island = IslandWindow::new().expect("create IslandWindow");
    // Like/dislike use the shared motion engine; in the app MotionHost is attached to both
    // windows. Attach it here too so state changes drive the accent fill animation.
    let host = MotionHost::new();
    host.attach_island(&island);
    let state = |liked: bool| ControlState {
        is_playing: true,
        repeat: RepeatMode::Off,
        shuffle: false,
        liked,
        disliked: false,
        track_id: "island-motion-test".into(),
    };
    host.sync_state(state(false));
    for _ in 0..30 {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    }
    slint::select_bundled_translation("ru").expect("select ru catalog");
    island.set_shown(true);
    island.set_has_track(true);
    island.set_track_title("Midnight City Lights Extended Mix (Deluxe Remastered Edition)".into());
    island.set_track_subtitle("M83 and Friends".into());
    island.set_is_playing(true);
    island.set_position_text("1:34".into());
    island.set_duration_text("4:21".into());
    island.set_position(0.36);
    island.set_volume(0.7);
    island.set_hover_mode(true);
    set_wave(&island, true, true, 0.8);

    // Expanded panel at 424x202 (178 content + 24 px downward-wave margin).
    island.set_window_expanded(true);
    island.set_expanded(true);
    island.show().expect("show island");
    // The real host calls reposition_island -> Window::set_size when expansion changes;
    // the testing backend does not resize from the Slint width/height binding alone.
    island
        .window()
        .set_size(slint::LogicalSize::new(424.0, 202.0));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(500));
    let (w, h, expanded_playing) = snapshot(&island);
    assert_eq!((w, h), (424, 202));

    // Localized empty state (Kotlin island_nothing_playing); hover/click labels now live in
    // Settings rather than on the island. Keep hover-mode untouched here so the expanded
    // island stays open for the pixel checks below (changing the mode while the pointer is
    // outside intentionally collapses it in the app).
    slint::select_bundled_translation("ru").expect("select ru catalog");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    assert_eq!(island.get_empty_label().as_str(), "Ничего не играет");
    slint::select_bundled_translation("en").expect("select en catalog");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    assert_eq!(island.get_empty_label().as_str(), "Nothing playing");
    slint::select_bundled_translation("ru").expect("select ru catalog");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));

    // Title + artist text must be present across the widened metadata column (x 99..378,
    // y 23..65), including the right half where the old action column used to sit.
    let text_right = bright_pixels(w, &expanded_playing, 180, 20, 378, 66, 110);
    assert!(
        text_right > 250,
        "title/artist text missing from expanded header (bright pixels={text_right})"
    );
    // Like sits at the right edge of the seek row, after the duration timecode.
    // Dislike is at the opposite edge; neither belongs to the transport row.
    island.set_liked(true);
    host.sync_state(state(true));
    for _ in 0..9 {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    }
    let (_, _, liked_shot) = snapshot(&island);
    let like_diff = region_diff(w, &expanded_playing, &liked_shot, 373, 72, 401, 100);
    assert!(
        like_diff > 20,
        "like button was not rendered at the seek row's right edge (diff={like_diff})"
    );
    // The shared motion engine keeps the dislike button hidden while the track stays liked.
    for _ in 0..80 {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    }
    assert!(
        island.global::<Motion>().get_dislike_hide() >= 0.999,
        "island dislike button stays hidden while liked, got {}",
        island.global::<Motion>().get_dislike_hide()
    );
    island.set_liked(false);
    host.sync_state(state(false));
    for _ in 0..40 {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    }
    assert_eq!(
        island.global::<Motion>().get_dislike_hide(),
        0.0,
        "island dislike button returns after unlike"
    );
    // Volume sits in the transport row's left slot x 23..105, y 117..137; changing volume
    // updates the slider fill there (and the left-side volume icon/slider pixels).
    let vol_pixels = bright_pixels(w, &expanded_playing, 23, 114, 105, 142, 90);
    assert!(
        vol_pixels > 10,
        "volume control missing from the transport row left slot (pixels={vol_pixels})"
    );
    island.set_volume(0.1);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    let (_, _, low_vol) = snapshot(&island);
    let vol_diff = region_diff(w, &expanded_playing, &low_vol, 23, 114, 105, 142);
    assert!(
        vol_diff > 10,
        "volume slider did not redraw in the left transport slot (diff={vol_diff})"
    );
    island.set_volume(0.7);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    let (_, _, expanded_playing) = snapshot(&island);

    // Bottom silhouette edge itself is the waveform: while playing it fills pixels
    // BELOW the 178 baseline (downward bulge); paused it relaxes to a thin straight edge.
    let playing_bulge = opaque_pixels(w, &expanded_playing, 35, 181, 389, 202);
    assert!(
        playing_bulge > 30,
        "playing silhouette must bend downward below baseline (opaque={playing_bulge})"
    );
    island.set_is_playing(false);
    set_wave(&island, false, true, 0.8);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(500));
    let (_, _, expanded_paused) = snapshot(&island);
    let paused_bulge = opaque_pixels(w, &expanded_paused, 35, 181, 389, 202);
    assert!(
        playing_bulge > paused_bulge + 30,
        "playing bottom edge must protrude further down than paused (playing={playing_bulge}, paused={paused_bulge})"
    );
    let wave_diff = region_diff(w, &expanded_playing, &expanded_paused, 35, 174, 389, 202);
    assert!(
        wave_diff > 100,
        "silhouette bottom edge did not change between playing and paused (diff={wave_diff})"
    );

    // Expanded artwork stays still even during playback.
    island.set_is_playing(true);
    set_wave(&island, true, true, 0.8);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    let (_, _, cover_a) = snapshot(&island);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(220));
    let (_, _, cover_b) = snapshot(&island);
    assert_eq!(region_diff(w, &cover_a, &cover_b, 23, 6, 87, 70), 0);

    // Wheel input requires no click or focus.
    island.set_volume(0.5);
    let weak = island.as_weak();
    island.on_set_volume(move |v| weak.unwrap().set_volume(v));
    let position = LogicalPosition::new(72.0, 127.0);
    island.window().dispatch_event(WindowEvent::PointerMoved { position });
    island.window().dispatch_event(WindowEvent::PointerScrolled {
        position, delta_x: 0.0, delta_y: -120.0,
    });
    assert!((island.get_volume() - 0.55).abs() < 0.001);

    // Hover marquee scrolls an overflowing title (keeps metadata readable on hover).
    let (_, _, before_hover) = snapshot(&island);
    island.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(160.0, 35.0),
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(600));
    let (_, _, after_hover) = snapshot(&island);
    let marquee_diff = region_diff(w, &before_hover, &after_hover, 99, 23, 329, 45);
    assert!(
        marquee_diff > 50,
        "hover marquee did not scroll overflowing title (diff={marquee_diff})"
    );
    island.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(-10.0, -10.0),
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(600));

    // Compact capsule at 264x60 still shows the track title next to cover and vinyl.
    island.set_expanded(false);
    island.set_window_expanded(false);
    // The real host calls reposition_island(..., false) -> Window::set_size after the shrink
    // delay; the testing backend does not resize from the Slint width/height binding alone.
    island
        .window()
        .set_size(slint::LogicalSize::new(264.0, 60.0));
    island.set_hover_mode(false); // avoid hover reopen timers in the test
    set_wave(&island, true, true, 0.8);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(500));
    let (cw, ch, compact) = snapshot(&island);
    assert_eq!((cw, ch), (264, 60));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(220));
    let (_, _, rotated) = snapshot(&island);
    assert!(region_diff(cw, &compact, &rotated, 219, 6, 243, 30) > 5,
        "compact disc must rotate during playback");
    let compact_title = bright_pixels(cw, &compact, 50, 4, 210, 32, 110);
    assert!(
        compact_title > 80,
        "compact title missing (bright pixels={compact_title})"
    );
    let compact_wave = opaque_pixels(cw, &compact, 35, 39, 229, 60);
    assert!(
        compact_wave > 20,
        "compact bottom edge waveform missing downward bulge (opaque={compact_wave})"
    );

    // Accent stroke follows the same lower wave contour (expanded view). The Slint
    // testing platform is thread-affine, so keep both render checks in one test.
    island
        .window()
        .set_size(slint::LogicalSize::new(424.0, 202.0));
    // Keep hover-mode off (it was disabled before the compact checks): switching to hover mode
    // while the pointer is outside intentionally collapses an expanded island, which is tested
    // by the Settings-driven behavior, not needed for this accent-contour pixel check.
    island.set_expanded(true);
    island.set_window_expanded(true);
    set_wave(&island, true, true, 0.4);
    island.set_accent_color(slint::Color::from_rgb_u8(255, 0, 170));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(500));
    let (w, _, accent) = snapshot(&island);
    // With an accent identical to the silhouette fill, the edge highlight vanishes.
    island.set_accent_color(slint::Color::from_rgb_u8(6, 5, 15));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(50));
    let (_, _, neutral) = snapshot(&island);
    let edge_diff = region_diff(w, &accent, &neutral, 16, 172, 408, 202);
    assert!(
        edge_diff > 150,
        "accent bottom edge was not drawn along the lower wave contour (diff={edge_diff})"
    );
}
