//! Headless pixel checks for the real-audio Dynamic Island bottom-edge visualizer styles
//! (Stereo, Mountain, Mirror, Wave, Breathe).
//!
//! Frames are produced by the real PCM analyzer (`AudioAnalyzer`) from synthesized stereo PCM,
//! then mapped through the same `island_visual_props` dispatch the desktop host uses. Uses
//! Slint's testing backend with the Skia software rasterizer so snapshots are real RGBA pixels.
//! Every style must deform only the lower silhouette edge in both compact (264x60 = 36 px
//! content + 24 px wave margin) and expanded (424x202 = 178 px content + 24 px margin) islands,
//! bend clearly downward (up to 20 px) with real analyzed PCM, stay flat when paused/silent,
//! and different styles must differ visibly.

use std::f32::consts::PI;
use std::sync::Once;
use std::time::Duration;

use aira_ui::visualizer::{
    island_visual_props, AudioAnalyzer, IslandVisualProps, VisualFrame, VisualizerStyle,
};
use aira_ui::{AppWindow, IslandWindow};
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
}

fn apply(island: &IslandWindow, style: VisualizerStyle, frame: &VisualFrame, playing: bool) {
    island.set_is_playing(playing);
    let props = island_visual_props(style, (264.0, 60.0), (424.0, 202.0), frame, playing);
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

/// Stereo PCM where each channel has its own frequency and amplitude.
fn stereo_pcm(left: (f32, f32), right: (f32, f32), seconds: f32) -> Vec<i16> {
    let sr = 44_100u32;
    let frames = (sr as f32 * seconds) as usize;
    let mut pcm = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let t = i as f32 / sr as f32;
        let l = (2.0 * PI * left.0 * t).sin() * left.1;
        let r = (2.0 * PI * right.0 * t).sin() * right.1;
        pcm.push((l.clamp(-1.0, 1.0) * 32767.0) as i16);
        pcm.push((r.clamp(-1.0, 1.0) * 32767.0) as i16);
    }
    pcm
}

/// Run synthesized stereo PCM through the real analyzer + 30 fps UI blending (fast attack,
/// slow release) to steady state, exactly what the host does with captured Aira audio.
fn analyzed_frame(left: (f32, f32), right: (f32, f32)) -> VisualFrame {
    let sr = 44_100u32;
    let pcm = stereo_pcm(left, right, 0.7);
    let mut analyzer = AudioAnalyzer::new(sr);
    let chunk = sr as usize / 10 * 2;
    let mut since = 0usize;
    for part in pcm.chunks(chunk) {
        analyzer.push_interleaved_i16(part, 2);
        since += part.len() / 2;
        if since >= (sr / 30) as usize {
            let _ = analyzer.analyze();
            since = 0;
        }
    }
    let raw = analyzer.analyze();
    let mut blended = VisualFrame::default();
    for _ in 0..10 {
        blended.blend(&raw, 0.033);
    }
    blended
}

fn rich_real_frame() -> VisualFrame {
    // Broadband stereo mix: bass + mids + highs, slightly different per channel.
    analyzed_frame((110.0, 0.4), (440.0, 0.35))
}

fn setup_island() -> IslandWindow {
    init_backend();
    let island = IslandWindow::new().expect("create IslandWindow");
    island
        .window()
        .set_size(slint::LogicalSize::new(264.0, 60.0));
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

fn expand(island: &IslandWindow) {
    island.set_expanded(true);
    island.set_window_expanded(true);
    island
        .window()
        .set_size(slint::LogicalSize::new(424.0, 202.0));
    settle(500);
}

fn collapse(island: &IslandWindow) {
    island.set_expanded(false);
    island.set_window_expanded(false);
    island
        .window()
        .set_size(slint::LogicalSize::new(264.0, 60.0));
    settle(500);
}

#[test]
fn five_visualizer_styles_render_real_audio_on_the_bottom_edge() {
    // Slint's testing backend is process-global and thread-affine, so all scenarios run on
    // the same test thread (libtest spawns one thread per #[test]).
    let island = setup_island();
    let frame = rich_real_frame();
    assert!(frame.level > 0.4, "analyzer level: {}", frame.level);
    assert!(frame.bass > 0.2, "analyzer bass: {}", frame.bass);

    // ---- Compact 264x44: every style bends the bottom edge, silent/paused stays flat ----
    let mut compact_active: Vec<(VisualizerStyle, Vec<slint::Rgba8Pixel>)> = Vec::new();
    apply(
        &island,
        VisualizerStyle::Liquid,
        &VisualFrame::default(),
        true,
    );
    settle(300);
    let (w, h, compact_flat) = snapshot(&island);
    assert_eq!((w, h), (264, 60));
    assert_eq!(
        opaque_count(w, &compact_flat, 30, 38, 234, 60),
        0,
        "silent/real-zero frame must keep the compact edge flat"
    );

    for style in VisualizerStyle::ALL {
        apply(&island, style, &frame, true);
        settle(300);
        let (w, h, shot) = snapshot(&island);
        assert_eq!((w, h), (264, 60));
        let bulge = opaque_count(w, &shot, 30, 38, 234, 60);
        let any = opaque_count(w, &shot, 30, 36, 234, 60);
        assert!(
            bulge > 20 && any > bulge + 20,
            "{style:?}: real audio should bend the compact lower edge down (below 38: {bulge}, below 36: {any})"
        );
        // Deformation never clips: baseline 36 + max bend 20 + glow half-stroke < window 60.
        assert_eq!(
            opaque_count(w, &shot, 0, 59, 264, 60),
            0,
            "{style:?}: silhouette must stay inside the 60 px window (24 px margin)"
        );
        let diff = region_diff(w, &compact_flat, &shot, 30, 36, 234, 60);
        assert!(
            diff > 150,
            "{style:?}: compact bottom contour must visibly change from idle (diff={diff})"
        );

        // Paused: flat straight edge again, no data leaks into the paused island.
        apply(&island, style, &frame, false);
        settle(300);
        let (_, _, paused) = snapshot(&island);
        assert_eq!(
            opaque_count(w, &paused, 30, 38, 234, 60),
            0,
            "{style:?}: paused island must be flat"
        );
        compact_active.push((style, shot));
    }

    // Every pair of styles must render visibly different compact pixels for the same frame.
    for i in 0..compact_active.len() {
        for j in (i + 1)..compact_active.len() {
            let (sa, a) = &compact_active[i];
            let (sb, b) = &compact_active[j];
            let diff = region_diff(w, a, b, 30, 36, 234, 60);
            assert!(
                diff > 40,
                "{sa:?} vs {sb:?} must differ on the compact bottom edge (diff={diff})"
            );
        }
    }

    // ---- Expanded 424x186: same bottom-edge-only deformation for each style ----
    expand(&island);
    apply(
        &island,
        VisualizerStyle::Liquid,
        &VisualFrame::default(),
        true,
    );
    settle(300);
    let (ew, eh, expanded_idle) = snapshot(&island);
    assert_eq!((ew, eh), (424, 202));
    // Baseline is content height 178; flat margin rows 179..202 stay transparent.
    assert_eq!(
        opaque_count(ew, &expanded_idle, 30, 179, 394, 202),
        0,
        "silent expanded island must stay flat"
    );
    let mut expanded_active: Vec<(VisualizerStyle, Vec<slint::Rgba8Pixel>)> = Vec::new();
    for style in VisualizerStyle::ALL {
        apply(&island, style, &frame, true);
        settle(300);
        let (w, h, shot) = snapshot(&island);
        assert_eq!((w, h), (424, 202));
        let base_bulge = opaque_count(ew, &shot, 30, 180, 394, 202);
        let any = opaque_count(ew, &shot, 30, 178, 394, 202);
        assert!(
            base_bulge > 40 && any > base_bulge + 40,
            "{style:?}: real audio should bend the expanded lower edge down (below 180: {base_bulge}, below 178: {any})"
        );
        let diff = region_diff(ew, &expanded_idle, &shot, 30, 178, 394, 202);
        assert!(
            diff > 300,
            "{style:?}: expanded bottom contour must visibly change from idle (diff={diff})"
        );
        // Deformation never clips: baseline 178 + max bend 20 + glow < window 202.
        assert_eq!(
            opaque_count(ew, &shot, 0, 201, 424, 202),
            0,
            "{style:?}: expanded silhouette must stay inside the 202 px window"
        );
        // Paused expanded: flat.
        apply(&island, style, &frame, false);
        settle(300);
        let (_, _, paused) = snapshot(&island);
        assert_eq!(
            opaque_count(ew, &paused, 30, 179, 394, 202),
            0,
            "{style:?}: paused expanded island must be flat"
        );
        expanded_active.push((style, shot));
    }
    for i in 0..expanded_active.len() {
        for j in (i + 1)..expanded_active.len() {
            let (sa, a) = &expanded_active[i];
            let (sb, b) = &expanded_active[j];
            let diff = region_diff(ew, a, b, 30, 178, 394, 202);
            assert!(
                diff > 40,
                "{sa:?} vs {sb:?} must differ on the expanded bottom edge (diff={diff})"
            );
        }
    }
    collapse(&island);

    // ---- Stereo style shows left/right channel + pan differences in pixels ----
    let left_only = analyzed_frame((330.0, 0.6), (330.0, 0.0));
    let right_only = analyzed_frame((330.0, 0.0), (330.0, 0.6));
    assert!(left_only.balance < -0.3, "left pan: {}", left_only.balance);
    assert!(
        right_only.balance > 0.3,
        "right pan: {}",
        right_only.balance
    );
    apply(&island, VisualizerStyle::Stereo, &left_only, true);
    settle(300);
    let (w, _, left_shot) = snapshot(&island);
    apply(&island, VisualizerStyle::Stereo, &right_only, true);
    settle(300);
    let (_, _, right_shot) = snapshot(&island);
    let left_pan_left_half = opaque_count(w, &left_shot, 30, 37, 132, 60);
    let left_pan_right_half = opaque_count(w, &left_shot, 132, 37, 234, 60);
    let right_pan_left_half = opaque_count(w, &right_shot, 30, 37, 132, 60);
    let right_pan_right_half = opaque_count(w, &right_shot, 132, 37, 234, 60);
    assert!(
        left_pan_left_half > left_pan_right_half * 2,
        "left-channel-only signal should bulge more on the left half: left={left_pan_left_half} right={left_pan_right_half}"
    );
    assert!(
        right_pan_right_half > right_pan_left_half * 2,
        "right-channel-only signal should bulge more on the right half: left={right_pan_left_half} right={right_pan_right_half}"
    );
    assert!(
        region_diff(w, &left_shot, &right_shot, 30, 36, 234, 60) > 60,
        "left and right channel content must render different Stereo contours"
    );

    // ---- Liquid (default) is the reference "edge as equalizer": real low-frequency PCM makes
    // downward spikes on the left side of the bottom edge, real high-frequency PCM on the right.
    let low_tone = analyzed_frame((75.0, 0.6), (75.0, 0.6));
    let high_tone = analyzed_frame((6_000.0, 0.6), (6_000.0, 0.6));
    assert!(low_tone.level > 0.4 && high_tone.level > 0.4);
    apply(&island, VisualizerStyle::Liquid, &low_tone, true);
    settle(300);
    let (w, _, low_shot) = snapshot(&island);
    apply(&island, VisualizerStyle::Liquid, &high_tone, true);
    settle(300);
    let (_, _, high_shot) = snapshot(&island);
    let low_left = opaque_count(w, &low_shot, 28, 37, 132, 60);
    let low_right = opaque_count(w, &low_shot, 132, 37, 236, 60);
    let high_left = opaque_count(w, &high_shot, 28, 37, 132, 60);
    let high_right = opaque_count(w, &high_shot, 132, 37, 236, 60);
    assert!(
        low_left > low_right * 2 && low_left > 12,
        "75 Hz PCM should hang spikes on the left of the Liquid edge: left={low_left} right={low_right}"
    );
    assert!(
        high_right > high_left * 2 && high_right > 12,
        "6 kHz PCM should hang spikes on the right of the Liquid edge: left={high_left} right={high_right}"
    );
    assert!(
        region_diff(w, &low_shot, &high_shot, 28, 36, 236, 60) > 80,
        "low and high frequency PCM must render different Liquid bottom edges"
    );

    // ---- Legacy style codes (bars/pulse/off) render exactly like Wave ----
    apply(&island, VisualizerStyle::Wave, &frame, true);
    settle(300);
    let (_, _, wave_shot) = snapshot(&island);
    for legacy in ["bars", "pulse", "off"] {
        apply(&island, VisualizerStyle::from_code(legacy), &frame, true);
        settle(300);
        let (_, _, migrated) = snapshot(&island);
        // Compare the bottom-edge band (the spinning vinyl area above it is time-dependent).
        assert_eq!(
            region_diff(w, &wave_shot, &migrated, 30, 36, 234, 60),
            0,
            "legacy style {legacy} must render identically to Wave"
        );
    }

    // ---- Settings UI state: master + five independent band controls and dropdown selection ----
    let app = AppWindow::new().expect("create AppWindow");
    assert_eq!(app.get_island_visualizer_sensitivity(), 1.0);
    assert_eq!(app.get_island_sensitivity_band().as_str(), "bass");
    for prop in [
        app.get_island_sensitivity_bass(),
        app.get_island_sensitivity_low_mid(),
        app.get_island_sensitivity_mid(),
        app.get_island_sensitivity_high_mid(),
        app.get_island_sensitivity_treble(),
    ] {
        assert_eq!(prop, 1.0);
    }
    // Selecting a frequency band switches the per-band slider binding without touching master
    // or the other four bands.
    app.set_island_visualizer_sensitivity(1.5);
    app.set_island_sensitivity_treble(2.25);
    app.set_island_sensitivity_band("treble".into());
    assert!((app.get_island_sensitivity_selected() - 2.25).abs() < 1e-5);
    assert_eq!(app.get_island_sensitivity_bass(), 1.0);
    app.set_island_sensitivity_band("bass".into());
    assert!((app.get_island_sensitivity_selected() - 1.0).abs() < 1e-5);
    // Selecting each band shows that band's stored value (independent multipliers).
    for (code, value) in [
        ("low_mid", 0.5),
        ("mid", 1.25),
        ("high_mid", 2.75),
        ("treble", 2.25),
    ] {
        app.set_island_sensitivity_band(code.into());
        let expected = match code {
            "low_mid" => {
                app.set_island_sensitivity_low_mid(value);
                value
            }
            "mid" => {
                app.set_island_sensitivity_mid(value);
                value
            }
            "high_mid" => {
                app.set_island_sensitivity_high_mid(value);
                value
            }
            _ => value,
        };
        assert!(
            (app.get_island_sensitivity_selected() - expected).abs() < 1e-5,
            "band {code} should bind its own value"
        );
    }
    // The strings backing the dropdown subtitle/readout resolve for the selected frequency.
    assert_eq!(app.get_island_visualizer_sensitivity(), 1.5);
}
