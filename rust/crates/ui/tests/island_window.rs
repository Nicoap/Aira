//! Headless render/interaction checks for the Dynamic Island window.
//!
//! Uses Slint's testing backend with the Skia software rasterizer so snapshots have real RGBA
//! pixels. Run with `cargo test -p aira-ui --offline`.

use std::sync::Once;
use std::time::Duration;

use aira_ui::{island_wave_path, IslandWindow};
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
    island.set_wave_path_compact(island_wave_path(264.0, 36.0, phase, playing, active).into());
    island.set_wave_path_expanded(island_wave_path(424.0, 178.0, phase, playing, active).into());
}

fn parse_y_values(path: &str) -> Vec<f32> {
    let path = path.strip_prefix("M ").unwrap_or(path);
    path.split(" L ")
        .filter_map(|p| p.split_whitespace().nth(1))
        .filter_map(|v| v.parse::<f32>().ok())
        .collect()
}

#[test]
fn island_wave_path_matches_kotlin_taper_amplitude_and_pause_states() {
    let flat = island_wave_path(264.0, 36.0, 0.0, false, false);
    assert!(flat.starts_with("M 35.00 35.00"), "{flat}");
    assert!(flat.ends_with("L 229.00 35.00"), "{flat}");
    assert_eq!(flat.matches(" L ").count(), 32);
    // With no track the line is flat along the bottom edge (Kotlin paused fallback).
    for y in parse_y_values(&flat) {
        assert!((y - 35.0).abs() < 0.001, "expected flat line, got y={y}");
    }

    // Paused track: subtle tapered arc, never deeper than 1.15 dp * 0.55.
    let paused = island_wave_path(264.0, 36.0, 0.0, false, true);
    assert!(paused.starts_with("M 35.00 35.00"));
    assert!(paused.ends_with("L 229.00 35.00"));
    let ys = parse_y_values(&paused);
    assert!(!ys.is_empty());
    let min_y = ys.iter().cloned().fold(f32::INFINITY, f32::min);
    assert!(min_y >= 34.3 && min_y < 35.0, "paused arc min_y={min_y}");

    // Playing: Kotlin 4.5 dp amplitude, animated phase changes the polyline, endpoints stay tapered.
    let a = island_wave_path(424.0, 178.0, 0.0, true, true);
    let b = island_wave_path(424.0, 178.0, 1.7, true, true);
    assert!(a.starts_with("M 35.00 177.00"), "{a}");
    assert!(a.ends_with("L 389.00 177.00"), "{a}");
    assert_eq!(a.matches(" L ").count(), 32);
    assert_ne!(a, b, "playing waveform must react to phase");
    let min_playing = parse_y_values(&a).into_iter().fold(f32::INFINITY, f32::min);
    assert!(
        min_playing >= 168.0 && min_playing < 174.0,
        "playing wave should stay within the bottom ~9px band, min_y={min_playing}"
    );
}

#[test]
fn island_window_renders_metadata_marquee_wave_and_localized_labels() {
    init_backend();
    let island = IslandWindow::new().expect("create IslandWindow");
    slint::select_bundled_translation("ru").expect("select ru catalog");
    island.set_shown(true);
    island.set_has_track(true);
    island.set_track_title("Midnight City Lights Extended Mix".into());
    island.set_track_subtitle("M83 and Friends".into());
    island.set_is_playing(true);
    island.set_position_text("1:34".into());
    island.set_duration_text("4:21".into());
    island.set_position(0.36);
    island.set_volume(0.7);
    island.set_hover_mode(true);
    set_wave(&island, true, true, 0.8);

    // Expanded panel at 424x178.
    island.set_window_expanded(true);
    island.set_expanded(true);
    island.show().expect("show island");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(500));
    let (w, h, expanded_playing) = snapshot(&island);
    assert_eq!((w, h), (424, 178));

    // Localized mode pill / empty state (Kotlin island_mode_hover/click/nothing_playing).
    slint::select_bundled_translation("ru").expect("select ru catalog");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    assert_eq!(island.get_mode_label().as_str(), "Наведение");
    assert_eq!(island.get_empty_label().as_str(), "Ничего не играет");
    island.set_hover_mode(false);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    assert_eq!(island.get_mode_label().as_str(), "Клик");
    island.set_hover_mode(true);
    slint::select_bundled_translation("en").expect("select en catalog");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    assert_eq!(island.get_mode_label().as_str(), "Hover");
    assert_eq!(island.get_empty_label().as_str(), "Nothing playing");
    island.set_hover_mode(false);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    assert_eq!(island.get_mode_label().as_str(), "Click");
    island.set_hover_mode(true);
    slint::select_bundled_translation("ru").expect("select ru catalog");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));

    // Title + artist text must be present in the text column (x 99..329, y 23..65), including
    // the right half of the column where the old collapsed layout left only floating icons.
    let text_right = bright_pixels(w, &expanded_playing, 180, 20, 320, 66, 110);
    assert!(
        text_right > 250,
        "title/artist text missing from expanded header (bright pixels={text_right})"
    );
    // Gap between text column (ends x=329) and action column (starts x=341) stays empty.
    let gap = bright_pixels(w, &expanded_playing, 330, 14, 340, 76, 60);
    assert_eq!(gap, 0, "header text overlaps action controls");
    // Action icons still render in the right column (close/like/dislike).
    let actions = bright_pixels(w, &expanded_playing, 341, 12, 401, 76, 110);
    assert!(
        actions > 100,
        "island action icons missing (pixels={actions})"
    );

    // Bottom-edge waveform renders inside the clipped silhouette and differs while paused.
    let wave_playing = bright_pixels(w, &expanded_playing, 35, 166, 389, 178, 55);
    assert!(
        wave_playing > 120,
        "playing bottom waveform missing (pixels={wave_playing})"
    );
    let wave_playing_strong = bright_pixels(w, &expanded_playing, 35, 166, 389, 178, 140);
    island.set_is_playing(false);
    set_wave(&island, false, true, 0.8);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(500));
    let (_, _, expanded_paused) = snapshot(&island);
    let wave_paused = bright_pixels(w, &expanded_paused, 35, 166, 389, 178, 55);
    assert!(
        wave_paused > 100,
        "paused bottom waveform missing (pixels={wave_paused})"
    );
    let wave_paused_strong = bright_pixels(w, &expanded_paused, 35, 166, 389, 178, 140);
    assert!(
        wave_playing_strong > wave_paused_strong + 100,
        "playing waveform should be visibly stronger than paused (playing={wave_playing_strong}, paused={wave_paused_strong})"
    );
    let wave_diff = region_diff(w, &expanded_playing, &expanded_paused, 35, 160, 389, 178);
    assert!(
        wave_diff > 100,
        "waveform did not change between playing and paused (diff={wave_diff})"
    );

    // Spinning vinyl disc keeps animating while playing (disc area x 23..87, y 12..76).
    island.set_is_playing(true);
    set_wave(&island, true, true, 0.8);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    let (_, _, disc_a) = snapshot(&island);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(220));
    let (_, _, disc_b) = snapshot(&island);
    let disc_diff = region_diff(w, &disc_a, &disc_b, 23, 12, 87, 76);
    assert!(
        disc_diff > 20,
        "spinning vinyl disc did not animate (diff={disc_diff})"
    );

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

    // Compact capsule at 264x36 still shows the track title next to cover and vinyl.
    island.set_expanded(false);
    island.set_window_expanded(false);
    // The real host calls reposition_island(..., false) -> Window::set_size after the shrink
    // delay; the testing backend does not resize from the Slint width/height binding alone.
    island
        .window()
        .set_size(slint::LogicalSize::new(264.0, 36.0));
    island.set_hover_mode(false); // avoid hover reopen timers in the test
    set_wave(&island, true, true, 0.8);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(500));
    let (cw, ch, compact) = snapshot(&island);
    assert_eq!((cw, ch), (264, 36));
    let compact_title = bright_pixels(cw, &compact, 50, 4, 210, 32, 110);
    assert!(
        compact_title > 80,
        "compact title missing (bright pixels={compact_title})"
    );
    let compact_wave = bright_pixels(cw, &compact, 35, 28, 229, 36, 55);
    assert!(
        compact_wave > 60,
        "compact bottom waveform missing (pixels={compact_wave})"
    );
}
