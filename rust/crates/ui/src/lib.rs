slint::include_modules!();

pub mod liquid;
pub mod local_search;
pub mod motion;
pub mod motion_host;
pub mod visualizer;
pub mod wave;

/// Scroll offset (positive pixels scrolled down from the top, clamped to the scroll range)
/// that vertically centres a lyric line, mirroring Kotlin `LazyListState.animateScrollAndCentralizeItem`.
/// `line_top` and `line_height` are measured in the scroll content's coordinate space.
pub fn lyric_center_scroll_offset(
    viewport_h: f32,
    content_h: f32,
    line_top: f32,
    line_height: f32,
) -> f32 {
    if viewport_h <= 0.0 || content_h <= 0.0 || line_height <= 0.0 {
        return 0.0;
    }
    let max_offset = (content_h - viewport_h).max(0.0);
    (line_top + line_height * 0.5 - viewport_h * 0.5).clamp(0.0, max_offset)
}

/// Target queue slot for a dragged row whose original top is `from * row_h` and which has
/// moved vertically by `dy` (nearest slot to the dragged row's centre).
pub fn queue_drop_slot(from: usize, dy: f32, row_h: f32, len: usize) -> usize {
    if len == 0 || row_h <= 0.0 {
        return 0;
    }
    let raw = ((from as f32 * row_h + dy) / row_h).round();
    raw.clamp(0.0, (len - 1) as f32) as usize
}

/// Build the Dynamic Island bottom-edge waveform polyline in island logical coordinates.
///
/// Port of Kotlin `DynamicIsland.kt` (`appendBottomWave` / `buildIslandWaveEdgePath`):
/// a 33-point approximation of the 48-point wave spanning `flare + corner` (35 dp) inset on
/// both sides, tapered to the bottom edge at both ends. While playing the wave scrolls with
/// `phase` and reaches the Kotlin 4.5 dp amplitude; paused tracks keep a subtle 1.15 dp arc;
/// with no track the line is flat along the bottom edge.
///
/// Legacy synthetic geometry (scrolls with `phase`): kept for the seek-bar regression
/// fixtures and old tests. The live island now uses
/// [`visualizer::island_wave_silhouette`] / [`visualizer::island_wave_edge`] driven by real
/// captured Aira audio (see `visualizer.rs`).
pub fn island_wave_path(
    width: f32,
    height: f32,
    phase: f32,
    playing: bool,
    active: bool,
) -> String {
    use std::fmt::Write as _;
    const START: f32 = 35.0; // Kotlin IslandFlare (11) + IslandCorner (24)
    const STEPS: usize = 32;
    let width = width.max(START * 2.0 + 1.0);
    let height = height.max(1.0);
    let span = width - START * 2.0;
    let amp = if playing {
        4.5
    } else if active {
        1.15
    } else {
        0.0
    };
    let mut out = String::with_capacity(760);
    for i in 0..=STEPS {
        let t = i as f32 / STEPS as f32;
        let x = START + span * t;
        let taper = (std::f32::consts::PI * t).sin();
        let sample = if playing {
            (0.62 * (t * 17.0 + phase * 3.1).sin() + 0.38 * (t * 6.5 - phase * 2.2).sin())
                * taper
                * 0.85
        } else {
            0.0
        };
        let y = height - 1.0 - amp * taper * (0.55 + 0.45 * sample);
        if i == 0 {
            let _ = write!(out, "M {x:.2} {y:.2}");
        } else {
            let _ = write!(out, " L {x:.2} {y:.2}");
        }
    }
    out
}

/// Closed Dynamic Island silhouette whose bottom edge itself is the audio waveform.
/// The shape is filled directly (no separate stroked stripe): the lower contour bends
/// downward from the rounded bottom corners while playing and eases back to a straight
/// edge when idle. `height` includes a 24 px transparent margin below the content so the
/// downward bulge (up to 20 px) never clips; compact 60 = 36 content + 24, expanded 202 =
/// 178 content + 24. Legacy synthetic geometry kept for old fixtures/tests.
pub fn island_silhouette_path(
    width: f32,
    height: f32,
    phase: f32,
    playing: bool,
    active: bool,
) -> String {
    use std::fmt::Write as _;
    const CORNER: f32 = 24.0;
    const MARGIN: f32 = 24.0;
    const STEPS: usize = 40;
    let width = width.max(CORNER * 2.0 + 1.0);
    let base = (height - MARGIN).max(CORNER + 1.0);
    let radius = CORNER.min(base - 1.0).min(width / 2.0);
    let k = 0.552_284_8;
    let amp = if playing {
        20.0
    } else if active {
        1.2
    } else {
        0.0
    };
    let mut out = String::with_capacity(1200);
    let _ = write!(
        out,
        "M 0 0 L {width:.2} 0 L {width:.2} {:.2}",
        base - radius
    );
    let _ = write!(
        out,
        " C {width:.2} {:.2} {:.2} {base:.2} {:.2} {base:.2}",
        base - radius + k * radius,
        width - radius + k * radius,
        width - radius
    );
    let span = width - radius * 2.0;
    for i in 1..=STEPS {
        let t = i as f32 / STEPS as f32;
        let x = (width - radius) - span * t;
        let taper = (std::f32::consts::PI * t).sin();
        let sample = if playing {
            (0.62 * (t * 17.0 + phase * 3.1).sin() + 0.38 * (t * 6.5 - phase * 2.2).sin())
                * taper
                * 0.85
        } else {
            0.0
        };
        let y = base + amp * taper * (0.55 + 0.45 * sample);
        let _ = write!(out, " L {x:.2} {y:.2}");
    }
    let _ = write!(
        out,
        " C {:.2} {base:.2} 0 {:.2} 0 {:.2} Z",
        radius - k * radius,
        base - radius + k * radius,
        base - radius
    );
    out
}

/// Open contour for the bottom edge (right lower corner, downward waveform,
/// left lower corner) of `island_silhouette_path`. Drawn as a stroked accent
/// edge so the active audio wave is highlighted without adding a separate bar
/// or line beneath the silhouette.
pub fn island_bottom_edge_path(
    width: f32,
    height: f32,
    phase: f32,
    playing: bool,
    active: bool,
) -> String {
    use std::fmt::Write as _;
    const CORNER: f32 = 24.0;
    const MARGIN: f32 = 24.0;
    const STEPS: usize = 40;
    let width = width.max(CORNER * 2.0 + 1.0);
    let base = (height - MARGIN).max(CORNER + 1.0);
    let radius = CORNER.min(base - 1.0).min(width / 2.0);
    let k = 0.552_284_8;
    let amp = if playing {
        20.0
    } else if active {
        1.2
    } else {
        0.0
    };
    let mut out = String::with_capacity(1200);
    let _ = write!(
        out,
        "M {width:.2} {:.2} C {width:.2} {:.2} {:.2} {base:.2} {:.2} {base:.2}",
        base - radius,
        base - radius + k * radius,
        width - radius + k * radius,
        width - radius
    );
    let span = width - radius * 2.0;
    for i in 1..=STEPS {
        let t = i as f32 / STEPS as f32;
        let x = (width - radius) - span * t;
        let taper = (std::f32::consts::PI * t).sin();
        let sample = if playing {
            (0.62 * (t * 17.0 + phase * 3.1).sin() + 0.38 * (t * 6.5 - phase * 2.2).sin())
                * taper
                * 0.85
        } else {
            0.0
        };
        let y = base + amp * taper * (0.55 + 0.45 * sample);
        let _ = write!(out, " L {x:.2} {y:.2}");
    }
    let _ = write!(
        out,
        " C {:.2} {base:.2} 0 {:.2} 0 {:.2}",
        radius - k * radius,
        base - radius + k * radius,
        base - radius
    );
    out
}
