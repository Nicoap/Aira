//! Headless pixel checks for the real-audio Dynamic Island visualizer modes.
//!
//! Frames are produced by the real PCM analyzer (`AudioAnalyzer`) from synthesized PCM, then
//! mapped through the same `island_visual_props` dispatch the desktop host uses. Uses Slint's
//! testing backend with the Skia software rasterizer so snapshots are real RGBA pixels.

use std::f32::consts::PI;
use std::sync::Once;
use std::time::Duration;

use aira_ui::visualizer::{
    island_visual_props, AudioAnalyzer, IslandVisualProps, VisualFrame, VisualizerStyle,
};
use aira_ui::IslandWindow;
use slint::ComponentHandle;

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

fn settle(ms: u64) {
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(ms));
}

fn apply_props(island: &IslandWindow, props: IslandVisualProps) {
    island.set_silhouette_path_compact(props.silhouette_compact.into());
    island.set_silhouette_path_expanded(props.silhouette_expanded.into());
    island.set_edge_path_compact(props.edge_compact.into());
    island.set_edge_path_expanded(props.edge_expanded.into());
    island.set_bars_path_compact(props.bars_compact.into());
    island.set_bars_path_expanded(props.bars_expanded.into());
    island.set_pulse_level(props.pulse_level);
    island.set_pulse_bass(props.pulse_bass);
}

fn apply(island: &IslandWindow, style: VisualizerStyle, frame: &VisualFrame, playing: bool) {
    island.set_is_playing(playing);
    let props = island_visual_props(style, (264.0, 44.0), (424.0, 186.0), frame, playing);
    apply_props(island, props);
}

fn opaque_count(w: u32, pixels: &[slint::Rgba8Pixel], x0: u32, y0: u32, x1: u32, y1: u32) -> usize {
    let mut n = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            let p = pixels[(y * w + x) as usize];
            if p.a > 140 {
                n += 1;
            }
        }
    }
    n
}

fn accent_count(w: u32, pixels: &[slint::Rgba8Pixel], x0: u32, y0: u32, x1: u32, y1: u32) -> usize {
    let mut n = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            let p = pixels[(y * w + x) as usize];
            // Default accent #FDC5E2 composited over the dark island: pink-dominant, bright blue.
            if p.a > 140 && p.r > 165 && p.b > 140 && p.r > p.g.saturating_add(18) && p.b > p.g {
                n += 1;
            }
        }
    }
    n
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

/// Run synthesized PCM through the real analyzer + one UI blend tick, exactly what the host
/// does after receiving a capture frame.
fn analyzed_frame(freq: f32, second_freq: Option<f32>) -> VisualFrame {
    let sr = 44_100u32;
    let frames = sr as usize * 4 / 10;
    let mut pcm = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let t = i as f32 / sr as f32;
        let mut s = 0.55 * (2.0 * PI * freq * t).sin();
        if let Some(f2) = second_freq {
            s += 0.35 * (2.0 * PI * f2 * t).sin();
        }
        let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
        pcm.push(v);
        pcm.push(v);
    }
    let mut analyzer = AudioAnalyzer::new(sr);
    for chunk in pcm.chunks(sr as usize / 10 * 2) {
        analyzer.push_interleaved_i16(chunk, 2);
    }
    let raw = analyzer.analyze();
    // Simulate ~0.27 s of 30 fps UI blending (fast attack, slow release) to steady state.
    let mut blended = VisualFrame::default();
    for _ in 0..8 {
        blended.blend(&raw, 0.033);
    }
    blended
}

fn setup_island() -> IslandWindow {
    init_backend();
    let island = IslandWindow::new().expect("create IslandWindow");
    island
        .window()
        .set_size(slint::LogicalSize::new(264.0, 44.0));
    island.set_shown(true);
    island.set_has_track(true);
    island.set_track_title("A".into());
    island.set_track_subtitle("B".into());
    island.set_is_playing(true);
    island.set_hover_mode(false);
    island.set_position_text("1:00".into());
    island.set_duration_text("3:00".into());
    island.set_position(0.33);
    island.set_volume(0.7);
    island.show().expect("show island");
    settle(400);
    island
}

#[test]
fn island_visualizer_modes_render_real_audio_pcm() {
    // Slint's testing backend is process-global and thread-affine, so all scenarios run on
    // the same test thread (libtest spawns one thread per #[test]).
    wave_scenario();
    bars_scenario();
    pulse_scenario();
}

fn wave_scenario() {
    let island = setup_island();
    let frame_440 = analyzed_frame(440.0, Some(110.0));
    assert!(frame_440.level > 0.4, "analyzer level: {}", frame_440.level);

    let silent = VisualFrame::default();
    apply(&island, VisualizerStyle::Wave, &silent, true);
    settle(300);
    let (w, h, flat) = snapshot(&island);
    assert_eq!((w, h), (264, 44));
    let flat_bulge = opaque_count(w, &flat, 30, 38, 234, 44);
    assert_eq!(
        flat_bulge, 0,
        "silent/real-zero frame must keep the edge flat"
    );

    // Real analyzed 440 Hz + 110 Hz PCM bends the silhouette down into the 8 px margin.
    apply(&island, VisualizerStyle::Wave, &frame_440, true);
    settle(300);
    let (_, _, wave_a) = snapshot(&island);
    let wave_bulge = opaque_count(w, &wave_a, 30, 38, 234, 44);
    let wave_any_bulge = opaque_count(w, &wave_a, 30, 36, 234, 44);
    assert!(
        wave_bulge > 20 && wave_any_bulge > wave_bulge + 20,
        "real waveform should bend the lower edge down (below 38: {wave_bulge}, total below 36: {wave_any_bulge})"
    );
    assert!(
        region_diff(w, &flat, &wave_a, 30, 36, 234, 44) > 150,
        "wave frame must visibly change the bottom contour"
    );

    // A different real signal (high-frequency content) yields a different contour geometry.
    let frame_hi = analyzed_frame(2_500.0, Some(7_000.0));
    let props_a = island_visual_props(
        VisualizerStyle::Wave,
        (264.0, 44.0),
        (424.0, 186.0),
        &frame_440,
        true,
    );
    let props_b = island_visual_props(
        VisualizerStyle::Wave,
        (264.0, 44.0),
        (424.0, 186.0),
        &frame_hi,
        true,
    );
    assert_ne!(props_a.silhouette_compact, props_b.silhouette_compact);
    assert_ne!(props_a.silhouette_expanded, props_b.silhouette_expanded);
    apply(&island, VisualizerStyle::Wave, &frame_hi, true);
    settle(300);
    let (_, _, wave_b) = snapshot(&island);
    let ab_diff = region_diff(w, &wave_a, &wave_b, 30, 36, 234, 44);
    assert!(
        ab_diff > 40,
        "two different real spectra must render different silhouettes (diff={ab_diff})"
    );

    // Paused: flat straight edge again, no data leaks into the paused island.
    apply(&island, VisualizerStyle::Wave, &frame_440, false);
    settle(300);
    let (_, _, paused) = snapshot(&island);
    assert_eq!(
        opaque_count(w, &paused, 30, 38, 234, 44),
        0,
        "paused island must be flat"
    );
    assert!(
        region_diff(w, &wave_a, &paused, 30, 36, 234, 44) > 120,
        "pausing must relax the contour"
    );
}

fn bars_scenario() {
    let island = setup_island();
    let low = analyzed_frame(110.0, None);
    let high = analyzed_frame(6_000.0, None);

    let flat = island_visual_props(
        VisualizerStyle::Off,
        (264.0, 44.0),
        (424.0, 186.0),
        &low,
        true,
    );
    apply_props(&island, flat);
    settle(300);
    let (w, h, baseline) = snapshot(&island);
    assert_eq!((w, h), (264, 44));
    assert_eq!(opaque_count(w, &baseline, 30, 37, 234, 44), 0);
    let base_accent = accent_count(w, &baseline, 30, 37, 234, 44);
    assert_eq!(base_accent, 0, "Off mode must not draw bars");

    apply(&island, VisualizerStyle::Bars, &low, true);
    settle(300);
    let (_, _, bars_low) = snapshot(&island);
    let low_accent = accent_count(w, &bars_low, 28, 38, 236, 44);
    assert!(
        low_accent > 15,
        "low-frequency bars must be visible as accent pixels below the edge (got {low_accent})"
    );
    // Off-style silhouette stays flat at the baseline while bars hang below it.
    let flat_sil = island_visual_props(
        VisualizerStyle::Bars,
        (264.0, 44.0),
        (424.0, 186.0),
        &low,
        true,
    );
    assert_eq!(
        flat_sil.silhouette_compact,
        island_visual_props(
            VisualizerStyle::Off,
            (264.0, 44.0),
            (424.0, 186.0),
            &low,
            true
        )
        .silhouette_compact
    );
    assert!(!flat_sil.bars_expanded.is_empty());

    // High-frequency content lights the right-hand bars instead of the left-hand ones.
    apply(&island, VisualizerStyle::Bars, &high, true);
    settle(300);
    let (_, _, bars_high) = snapshot(&island);
    let diff = region_diff(w, &bars_low, &bars_high, 28, 37, 236, 44);
    assert!(
        diff > 60,
        "different real spectra must draw different bars (diff={diff})"
    );
    let left_low = accent_count(w, &bars_low, 28, 38, 132, 44);
    let right_low = accent_count(w, &bars_low, 132, 38, 236, 44);
    let left_high = accent_count(w, &bars_high, 28, 38, 132, 44);
    let right_high = accent_count(w, &bars_high, 132, 38, 236, 44);
    assert!(
        left_low > right_low + 10,
        "110 Hz bars should sit on the left: left={left_low} right={right_low}"
    );
    assert!(
        right_high > left_high + 5,
        "6 kHz bars should sit on the right: left={left_high} right={right_high}"
    );

    // Bars and Wave are visibly different styles for the same frame.
    apply(&island, VisualizerStyle::Wave, &low, true);
    settle(300);
    let (_, _, wave_low) = snapshot(&island);
    assert!(
        region_diff(w, &bars_low, &wave_low, 28, 36, 236, 44) > 100,
        "bars and wave styles must render differently"
    );

    // Paused: bars disappear completely.
    apply(&island, VisualizerStyle::Bars, &low, false);
    settle(300);
    let (_, _, paused) = snapshot(&island);
    assert_eq!(
        accent_count(w, &paused, 28, 37, 236, 44),
        0,
        "paused Bars mode must not draw bars"
    );
}

fn pulse_scenario() {
    let island = setup_island();
    let mut frame = analyzed_frame(80.0, Some(180.0));
    frame.level = 0.9;
    frame.bass = 0.8;

    apply(&island, VisualizerStyle::Pulse, &frame, true);
    settle(300);
    let (w, _, pulsing) = snapshot(&island);
    // Compact vinyl sits at x 219..243, y 6..30; the halo extends around it.
    let halo_accent = accent_count(w, &pulsing, 198, 0, 264, 44);
    assert!(
        halo_accent > 20,
        "Pulse mode should draw an accent halo around the vinyl (got {halo_accent})"
    );

    apply(
        &island,
        VisualizerStyle::Pulse,
        &VisualFrame::default(),
        true,
    );
    settle(300);
    let (_, _, idle) = snapshot(&island);
    let idle_accent = accent_count(w, &idle, 198, 0, 264, 44);
    assert!(
        halo_accent > idle_accent + 20,
        "silent frame must hide the pulse halo (pulsing={halo_accent}, idle={idle_accent})"
    );
    assert!(
        region_diff(w, &pulsing, &idle, 198, 0, 264, 44) > 30,
        "pulse halo must change the pixels around the vinyl"
    );

    // Pulse keeps the silhouette flat (no bottom bulge), unlike Wave.
    assert_eq!(
        opaque_count(w, &pulsing, 30, 38, 234, 44),
        0,
        "Pulse mode keeps the bottom edge flat"
    );
    let pulse_props = island_visual_props(
        VisualizerStyle::Pulse,
        (264.0, 44.0),
        (424.0, 186.0),
        &frame,
        true,
    );
    assert_eq!(
        (pulse_props.pulse_level, pulse_props.pulse_bass),
        (0.9, 0.8)
    );
    let off_props = island_visual_props(
        VisualizerStyle::Off,
        (264.0, 44.0),
        (424.0, 186.0),
        &frame,
        true,
    );
    assert_eq!((off_props.pulse_level, off_props.pulse_bass), (0.0, 0.0));
    assert!(off_props.bars_compact.is_empty());
}
