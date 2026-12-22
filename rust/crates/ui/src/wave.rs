//! Material You streaming-player wave progress bar.
//!
//! Pure geometry and timing model shared by the Slint component `WaveSeekBar`
//! (`ui/app.slint`) and the desktop host ticker. Everything here is deterministic and
//! platform independent so it can be unit tested without a window or an audio player.
//!
//! Coordinate system: logical pixels local to the bar (`0..width`, `0..height`).
//! The played section is `y(x) = cy + A * ramp(x) * sin(2*pi*(x - x0)/lambda - phase)`
//! and the remaining track is a flat rounded line.

use std::f32::consts::TAU;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

// ---- Tunables (logical px / seconds) ----
/// Pause/resume and scrub amplitude fade duration.
pub const FADE_SECS: f32 = 0.180;
/// Visual amplitude while the thumb is being dragged (precision mode).
pub const SCRUB_AMPLITUDE_FACTOR: f32 = 0.52;
/// Wave cycles per second at 1.0x playback rate.
pub const WAVE_CYCLES_PER_SEC: f32 = 1.25;
/// Start-of-track amplitude envelope: 5% of duration, clamped to 0.8..2.0 s.
pub const START_ENV_FRACTION: f64 = 0.05;
pub const START_ENV_MIN_SECS: f64 = 0.8;
pub const START_ENV_MAX_SECS: f64 = 2.0;
/// End-of-track amplitude taper: last 4% of duration, clamped to 0.8..1.0 s.
pub const END_TAPER_FRACTION: f64 = 0.04;
pub const END_TAPER_MIN_SECS: f64 = 0.8;
pub const END_TAPER_MAX_SECS: f64 = 1.0;
/// Sinusoid sample density (points per wavelength) before the budget clamp.
pub const SAMPLES_PER_CYCLE: f32 = 7.0;
/// Hard point budget per bar (samples including the leading `M` point).
pub const MAX_WAVE_POINTS: usize = 220;
/// Clearance between the end of the wave/played line and the thumb edge.
pub const THUMB_GAP_PX: f32 = 2.0;
/// Large error (seconds) between predicted and reported mpv time that snaps the clock.
pub const SNAP_THRESHOLD_SECS: f64 = 0.35;
/// Fraction of a small sync error corrected per mpv poll (soft convergence).
pub const SOFT_CORRECTION_GAIN: f64 = 0.26;
/// Upper bound for one animation tick so a stalled UI thread cannot fling the phase.
pub const MAX_TICK_DT_SECS: f32 = 0.10;
/// Ignore stale mpv time reports for this long after an explicit seek.
pub const SEEK_HOLD_SECS: f64 = 0.6;
pub const RATE_MIN: f32 = 0.25;
pub const RATE_MAX: f32 = 4.0;

fn smoothstep01(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Measured geometry of one wave seek bar in logical px (reported by the Slint component).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BarMetrics {
    pub width: f32,
    pub height: f32,
}

impl BarMetrics {
    pub const fn new(width: f32, height: f32) -> Self {
        Self { width, height }
    }
    pub fn style(&self) -> WaveStyle {
        WaveStyle::for_bar(self.width, self.height)
    }
}

/// Size-adaptive wave style. `WaveSeekBar` in `app.slint` derives stroke, thumb size and side
/// padding from the same formulas, so the host-generated path matches the rendered track/thumb.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaveStyle {
    /// Peak amplitude at full visual scale (px).
    pub amplitude: f32,
    /// Wavelength (px).
    pub wavelength: f32,
    /// Stroke width (px).
    pub stroke: f32,
    /// Thumb diameter (px).
    pub thumb: f32,
    /// Horizontal inset from the bar edges to the 0% / 100% thumb centers (px).
    pub side_padding: f32,
}

impl WaveStyle {
    pub fn for_bar(width: f32, height: f32) -> Self {
        let width = if width.is_finite() {
            width.max(1.0)
        } else {
            1.0
        };
        let h = if height.is_finite() {
            height.clamp(14.0, 64.0)
        } else {
            24.0
        };
        let stroke = (h * 0.145).clamp(2.6, 3.5);
        let thumb = (h * 0.5).clamp(8.0, 12.0);
        let side_padding = thumb * 0.5 + 3.0;
        let amplitude = (h * 0.23)
            .clamp(2.2, 5.5)
            .min(((h - stroke) * 0.5 - 2.0).max(1.2));
        let wavelength = (width / 5.5).clamp(24.0, 36.0);
        Self {
            amplitude,
            wavelength,
            stroke,
            thumb,
            side_padding,
        }
    }
}

/// Resolved horizontal layout of a bar at a given progress value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaveLayout {
    pub style: WaveStyle,
    pub width: f32,
    pub height: f32,
    pub center_y: f32,
    /// Left anchor of the track / wave (never under the bar edge).
    pub track_x0: f32,
    /// Right anchor of the flat track.
    pub track_x1: f32,
    /// Thumb center for the current value.
    pub thumb_cx: f32,
    /// Rightmost x of the played wave (stops short of the thumb with a soft gap).
    pub wave_end: f32,
}

/// Compute the horizontal layout for `value` clamped to `0..=1`.
pub fn wave_layout(metrics: BarMetrics, value: f32) -> WaveLayout {
    let style = metrics.style();
    let width = if metrics.width.is_finite() {
        metrics.width.max(1.0)
    } else {
        1.0
    };
    let height = if metrics.height.is_finite() {
        metrics.height.max(1.0)
    } else {
        24.0
    };
    let value = if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let track_x0 = style.side_padding.min(width * 0.5);
    let track_x1 = (width - style.side_padding).max(track_x0);
    let thumb_cx = track_x0 + (track_x1 - track_x0) * value;
    let wave_end = (thumb_cx - (style.thumb * 0.5 + THUMB_GAP_PX)).max(track_x0);
    WaveLayout {
        style,
        width,
        height,
        center_y: height * 0.5,
        track_x0,
        track_x1,
        thumb_cx,
        wave_end,
    }
}

/// Start-of-track envelope duration in seconds for `duration_secs`.
pub fn start_envelope_secs(duration_secs: f64) -> f64 {
    if duration_secs.is_finite() && duration_secs > 0.0 {
        (duration_secs * START_ENV_FRACTION).clamp(START_ENV_MIN_SECS, START_ENV_MAX_SECS)
    } else {
        START_ENV_MIN_SECS
    }
}

/// End-of-track taper duration in seconds for `duration_secs`.
pub fn end_taper_secs(duration_secs: f64) -> f64 {
    if duration_secs.is_finite() && duration_secs > 0.0 {
        (duration_secs * END_TAPER_FRACTION).clamp(END_TAPER_MIN_SECS, END_TAPER_MAX_SECS)
    } else {
        END_TAPER_MIN_SECS
    }
}

/// Amplitude envelope in `0..=1`: smooth ramp-in at the start of the track and a gentle
/// taper to flat over the last moments before 100%.
pub fn envelope_scale(position_secs: f64, duration_secs: f64) -> f32 {
    let pos = if position_secs.is_finite() {
        position_secs.max(0.0)
    } else {
        0.0
    };
    let start = smoothstep01((pos / start_envelope_secs(duration_secs)).clamp(0.0, 1.0) as f32);
    let end = if duration_secs.is_finite() && duration_secs > 0.5 {
        let remaining = (duration_secs - pos).max(0.0);
        let t = (remaining / end_taper_secs(duration_secs)).clamp(0.0, 1.0) as f32;
        smoothstep01(t)
    } else {
        1.0
    };
    start * end
}

/// SVG path for the played section of the bar.
///
/// The first point is anchored exactly on the center line (`y == center_y`) and the wave ramps
/// in over the first 0.75 wavelength, so the stroke can never be clipped at the left edge
/// regardless of phase. `amplitude_px` is the final peak amplitude (0 => flat played line).
/// The number of samples is bounded by [`MAX_WAVE_POINTS`].
pub fn wave_seek_path(metrics: BarMetrics, value: f32, phase: f32, amplitude_px: f32) -> String {
    let layout = wave_layout(metrics, value);
    let span = layout.wave_end - layout.track_x0;
    if !(span > 0.35) {
        return String::new();
    }
    let style = layout.style;
    let phase = if phase.is_finite() { phase } else { 0.0 };
    let amp = if amplitude_px.is_finite() {
        amplitude_px.max(0.0)
    } else {
        0.0
    };
    let step = (style.wavelength / SAMPLES_PER_CYCLE).max(0.5);
    let segments = ((span / step).ceil() as usize).clamp(1, MAX_WAVE_POINTS - 1);
    let k = TAU / style.wavelength;
    let ramp_len = (style.wavelength * 0.75).max(1.0);
    let mut out = String::with_capacity(24 + (segments + 1) * 14);
    let _ = write!(out, "M {:.2} {:.2}", layout.track_x0, layout.center_y);
    for i in 1..=segments {
        let u = span * (i as f32 / segments as f32);
        let x = layout.track_x0 + u;
        let ramp = smoothstep01((u / ramp_len).clamp(0.0, 1.0));
        let y = layout.center_y + amp * ramp * (k * u - phase).sin();
        let _ = write!(out, " L {:.2} {:.2}", x, y);
    }
    out
}

/// Parsed sample points of a generated path (test / diagnostics helper).
pub fn parse_path_points(path: &str) -> Vec<(f32, f32)> {
    let mut points = Vec::new();
    let mut tokens = path.split_whitespace();
    while let Some(cmd) = tokens.next() {
        if cmd == "M" || cmd == "L" {
            if let (Some(x), Some(y)) = (tokens.next(), tokens.next()) {
                if let (Ok(x), Ok(y)) = (x.parse::<f32>(), y.parse::<f32>()) {
                    points.push((x, y));
                }
            }
        }
    }
    points
}

/// Snapshot of everything needed to render the wave bars at one instant.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaveDisplay {
    /// Displayed progress (preview position while scrubbing).
    pub fraction: f32,
    /// Displayed playback time in seconds (preview time while scrubbing).
    pub time_secs: f64,
    /// Current wave phase in radians.
    pub phase: f32,
    /// Amplitude scale in `0..=1`: envelopes * playback fade * scrub reduction.
    pub amplitude_scale: f32,
    pub duration_secs: f64,
}

fn sanitize_rate(rate: f32) -> f32 {
    if rate.is_finite() {
        rate.clamp(RATE_MIN, RATE_MAX)
    } else {
        1.0
    }
}

fn clamp01(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Shared playback clock, wave phase driver and amplitude state machine.
///
/// * Position between mpv polls is interpolated from a monotonic [`Instant`] anchor and the
///   effective playback rate; small report errors are softly corrected, large jumps/seeks snap.
/// * Phase advances only while actually playing and not scrubbing.
/// * Amplitude fades linearly over [`FADE_SECS`] on pause/resume, drops to
///   [`SCRUB_AMPLITUDE_FACTOR`] while scrubbing and returns smoothly on release.
#[derive(Debug)]
pub struct WaveClock {
    base_time: f64,
    base_instant: Instant,
    last_tick: Option<Instant>,
    playing: bool,
    scrubbing: bool,
    preview_frac: f32,
    scrub_start_time: f64,
    rate: f32,
    duration: f64,
    phase: f32,
    visual_amp: f32,
    seek_hold_until: Option<Instant>,
    initialized: bool,
}

impl WaveClock {
    pub fn new(now: Instant) -> Self {
        Self {
            base_time: 0.0,
            base_instant: now,
            last_tick: None,
            playing: false,
            scrubbing: false,
            preview_frac: 0.0,
            scrub_start_time: 0.0,
            rate: 1.0,
            duration: 0.0,
            phase: 0.0,
            visual_amp: 0.0,
            seek_hold_until: None,
            initialized: false,
        }
    }

    /// Restart for a newly started track: position 0, clean phase, first mpv report snaps.
    pub fn reset_for_track(&mut self, now: Instant, duration_secs: f64) {
        self.base_time = 0.0;
        self.base_instant = now;
        self.last_tick = Some(now);
        self.scrubbing = false;
        self.preview_frac = 0.0;
        self.scrub_start_time = 0.0;
        self.duration = if duration_secs.is_finite() {
            duration_secs.max(0.0)
        } else {
            0.0
        };
        self.phase = 0.0;
        self.seek_hold_until = None;
        self.initialized = false;
        self.playing = false;
    }

    /// Feed the authoritative mpv state (called from the 100 ms player poll).
    ///
    /// * large error / resume / first report => snap the anchor to `reported_time`
    /// * small error while playing => correct [`SOFT_CORRECTION_GAIN`] of the error per poll
    /// * paused => anchor on the reported time (no drift)
    /// * while scrubbing or within [`SEEK_HOLD_SECS`] after a seek => ignore stale position
    pub fn sync(
        &mut self,
        reported_time: f64,
        playing: bool,
        rate: f32,
        duration_secs: f64,
        now: Instant,
    ) {
        if !reported_time.is_finite() {
            return;
        }
        // Predict with the previous anchor/rate before switching to the new report's rate, so a
        // mid-play rate change (manual speed or remix preset) never causes a time jump.
        let predicted = self.position_at(now);
        let was_playing = self.playing;
        self.playing = playing;
        self.rate = sanitize_rate(rate);
        if duration_secs.is_finite() && duration_secs > 0.0 {
            self.duration = duration_secs;
        }
        if self.scrubbing {
            return;
        }
        if matches!(self.seek_hold_until, Some(until) if now < until) {
            return;
        }
        self.seek_hold_until = None;
        let err = reported_time.max(0.0) - predicted;
        if !self.initialized || (playing && !was_playing) || err.abs() > SNAP_THRESHOLD_SECS {
            self.anchor(reported_time, now);
        } else if playing {
            self.anchor(predicted + err * SOFT_CORRECTION_GAIN, now);
        } else {
            self.anchor(reported_time, now);
        }
        self.initialized = true;
    }

    /// Explicit seek committed to the player: snap the clock and ignore stale reports briefly.
    pub fn seek(&mut self, target_secs: f64, now: Instant) {
        let target = if target_secs.is_finite() {
            target_secs.max(0.0)
        } else {
            0.0
        };
        self.anchor(target, now);
        self.initialized = true;
        self.seek_hold_until = Some(now + Duration::from_secs_f64(SEEK_HOLD_SECS));
        if self.scrubbing {
            self.preview_frac = self.fraction_of(target);
        }
    }

    /// Change the effective playback rate without a jump: re-anchor at the predicted position.
    pub fn set_rate(&mut self, rate: f32, now: Instant) {
        let rate = sanitize_rate(rate);
        if (rate - self.rate).abs() > 1e-4 {
            if !self.scrubbing {
                let predicted = self.position_at(now);
                self.anchor(predicted, now);
            }
            self.rate = rate;
        }
    }

    /// Begin a scrub/drag: freeze the anchor at the current displayed position and remember the
    /// origin so a cancelled drag can return to it.
    pub fn begin_scrub(&mut self, now: Instant) {
        if self.scrubbing {
            return;
        }
        let pos = self.displayed_time(now);
        self.scrub_start_time = pos;
        self.anchor(pos, now);
        self.preview_frac = self.fraction_of(pos);
        self.scrubbing = true;
    }

    /// Update the preview position while scrubbing (`0..=1`).
    pub fn scrub_preview(&mut self, fraction: f32) {
        self.preview_frac = clamp01(fraction);
        self.scrubbing = true;
    }

    /// Release the scrub and commit `target_secs` to the player.
    pub fn end_scrub(&mut self, target_secs: f64, now: Instant) {
        let target = if target_secs.is_finite() {
            target_secs.max(0.0)
        } else {
            0.0
        };
        self.scrubbing = false;
        self.anchor(target, now);
        self.initialized = true;
        self.seek_hold_until = Some(now + Duration::from_secs_f64(SEEK_HOLD_SECS));
    }

    /// Cancel the scrub and return to the position where the drag started.
    pub fn cancel_scrub(&mut self, now: Instant) -> f64 {
        self.scrubbing = false;
        let origin = self.scrub_start_time;
        self.anchor(origin, now);
        self.initialized = true;
        self.seek_hold_until = Some(now + Duration::from_secs_f64(SEEK_HOLD_SECS));
        origin
    }

    /// Reset `last_tick` when (re)starting the animation timer so a long idle gap cannot jump
    /// the phase or amplitude fade.
    pub fn resume(&mut self, now: Instant) {
        self.last_tick = Some(now);
    }

    /// Advance the phase and amplitude fade state to `now`.
    pub fn tick(&mut self, now: Instant) {
        let dt = match self.last_tick {
            Some(prev) => now
                .saturating_duration_since(prev)
                .as_secs_f32()
                .clamp(0.0, MAX_TICK_DT_SECS),
            None => 0.0,
        };
        self.last_tick = Some(now);
        if dt <= 0.0 {
            return;
        }
        if self.playing && !self.scrubbing {
            let dphi = TAU * WAVE_CYCLES_PER_SEC * self.rate * dt;
            self.phase = (self.phase + dphi).rem_euclid(TAU);
        }
        let target = if !self.playing {
            0.0
        } else if self.scrubbing {
            SCRUB_AMPLITUDE_FACTOR
        } else {
            1.0
        };
        let step = dt / FADE_SECS;
        if self.visual_amp < target {
            self.visual_amp = (self.visual_amp + step).min(target);
        } else if self.visual_amp > target {
            self.visual_amp = (self.visual_amp - step).max(target);
        }
        self.visual_amp = self.visual_amp.clamp(0.0, 1.0);
    }

    /// Whether the shared ticker still has work to do. `any_visible` covers the host's
    /// hidden/minimized gates: no visible bar => never tick.
    pub fn needs_tick(&self, any_visible: bool) -> bool {
        if !any_visible {
            return false;
        }
        self.playing || self.scrubbing || self.visual_amp > 0.0
    }

    /// Everything needed to render a frame.
    pub fn display(&self, now: Instant) -> WaveDisplay {
        let time_secs = self.displayed_time(now);
        let fraction = self.displayed_fraction(now);
        let envelope = envelope_scale(time_secs, self.duration);
        WaveDisplay {
            fraction,
            time_secs,
            phase: self.phase,
            amplitude_scale: envelope * self.visual_amp,
            duration_secs: self.duration,
        }
    }

    /// Generate the played-wave path for one bar at this instant.
    pub fn render_path(&self, metrics: BarMetrics, now: Instant) -> String {
        let d = self.display(now);
        let style = metrics.style();
        wave_seek_path(
            metrics,
            d.fraction,
            d.phase,
            style.amplitude * d.amplitude_scale,
        )
    }

    pub fn playing(&self) -> bool {
        self.playing
    }

    pub fn scrubbing(&self) -> bool {
        self.scrubbing
    }

    pub fn phase(&self) -> f32 {
        self.phase
    }

    pub fn visual_amp(&self) -> f32 {
        self.visual_amp
    }

    pub fn rate(&self) -> f32 {
        self.rate
    }

    pub fn duration(&self) -> f64 {
        self.duration
    }

    pub fn preview_fraction(&self) -> f32 {
        self.preview_frac
    }

    /// Displayed playback time: preview time while scrubbing, predicted mpv time otherwise.
    pub fn displayed_time(&self, now: Instant) -> f64 {
        if self.scrubbing {
            if self.duration > 0.5 {
                self.preview_frac as f64 * self.duration
            } else {
                0.0
            }
        } else {
            self.position_at(now)
        }
    }

    /// Displayed progress in `0..=1`.
    pub fn displayed_fraction(&self, now: Instant) -> f32 {
        if self.scrubbing {
            clamp01(self.preview_frac)
        } else if self.duration > 0.5 {
            (self.position_at(now) / self.duration).clamp(0.0, 1.0) as f32
        } else {
            0.0
        }
    }

    fn fraction_of(&self, time_secs: f64) -> f32 {
        if self.duration > 0.5 {
            (time_secs / self.duration).clamp(0.0, 1.0) as f32
        } else {
            0.0
        }
    }

    fn anchor(&mut self, time_secs: f64, now: Instant) {
        self.base_time = if time_secs.is_finite() {
            time_secs.max(0.0)
        } else {
            0.0
        };
        self.base_instant = now;
    }

    fn position_at(&self, now: Instant) -> f64 {
        let elapsed = now
            .saturating_duration_since(self.base_instant)
            .as_secs_f64()
            .min(3600.0);
        let raw = if self.playing {
            self.base_time + elapsed * self.rate as f64
        } else {
            self.base_time
        };
        let raw = raw.max(0.0);
        if self.duration > 0.5 {
            raw.min(self.duration)
        } else {
            raw
        }
    }
}
