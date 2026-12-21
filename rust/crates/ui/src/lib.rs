slint::include_modules!();

/// Build the Dynamic Island bottom-edge waveform polyline in island logical coordinates.
///
/// Port of Kotlin `DynamicIsland.kt` (`appendBottomWave` / `buildIslandWaveEdgePath`):
/// a 33-point approximation of the 48-point wave spanning `flare + corner` (35 dp) inset on
/// both sides, tapered to the bottom edge at both ends. While playing the wave scrolls with
/// `phase` and reaches the Kotlin 4.5 dp amplitude; paused tracks keep a subtle 1.15 dp arc;
/// with no track the line is flat along the bottom edge. The host feeds this a synthetic
/// playback-driven phase until real WASAPI/audio levels are wired across the Slint boundary.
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
