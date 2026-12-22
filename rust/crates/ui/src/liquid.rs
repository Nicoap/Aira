//! Liquid-filled vertical volume vessel: deterministic fluid simulation + Slint path geometry
//! and an active-only 16 ms host clock.
//!
//! The simulation is pure Rust (no Slint/window dependencies) so it can be unit-tested and
//! reasoned about independently:
//! * `target` / `level` / `level_vel`: spring-damped liquid level with inertia; target changes
//!   kick velocity so rapid volume moves (wheel, drag, mute) slosh and overshoot slightly.
//! * `slope` / `slope_vel`: tilt spring driven by level velocity and target impulses; decays to
//!   a flat horizontal surface once input stops.
//! * `wave_amp` / `wave_vel` + `phase`: damped meniscus wave oscillator; amplitude decays to zero
//!   and the phase freezes when settled, so idle windows stay flat and the timer stops.
//!
//! Geometry: one filled `Path` sampled across the 36x156 capsule width (~38 points), wave pinned
//! to zero at the walls (taper), closing to the bottom. A matching open `meniscus` path traces
//! the exact same wave line for the optional thin highlight. At 0% both paths are empty; at 100%
//! the fill is the full capsule rectangle clipped by the rounded vessel.

use std::cell::RefCell;
use std::f32::consts::{PI, TAU};
use std::fmt::Write as _;
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, Timer, TimerMode, Weak};

use crate::{AppWindow, Liquid};

/// Vessel capsule size (logical px) inside the 72x196 volume card.
pub const TRACK_W: f32 = 36.0;
pub const TRACK_H: f32 = 156.0;
/// Number of path samples across the vessel width (32-40 point budget).
pub const PATH_SAMPLES: usize = 38;
/// Upper bounds for tilt (px at the walls) and wave amplitude (px at centre).
pub const MAX_SLOPE_PX: f32 = 6.0;
pub const MAX_WAVE_AMP_PX: f32 = 4.4;
/// Frame interval of the active-only liquid clock (~60 fps).
pub const FRAME_INTERVAL: Duration = Duration::from_millis(16);
/// Largest step accepted per tick so a stalled UI thread cannot explode the solver.
pub const MAX_STEP_SECS: f32 = 0.05;

const LEVEL_STIFFNESS: f32 = 135.0;
const LEVEL_DAMPING: f32 = 19.0;
const LEVEL_IMPULSE: f32 = 2.4;
const SLOPE_STIFFNESS: f32 = 92.0;
const SLOPE_DAMPING: f32 = 8.2;
const SLOPE_IMPULSE: f32 = 40.0;
const LEVEL_VEL_TO_SLOPE: f32 = 4.0;
const WAVE_STIFFNESS: f32 = 68.0;
const WAVE_DAMPING: f32 = 4.4;
const WAVE_IMPULSE: f32 = 30.0;
const WAVE_BASE_SPEED: f32 = 8.2;
const LEVEL_EPS: f32 = 0.0008;
const VEL_EPS: f32 = 0.004;
const SURFACE_EPS: f32 = 0.02;

fn finite_clamp(v: f32, lo: f32, hi: f32) -> f32 {
    if v.is_finite() {
        v.clamp(lo, hi)
    } else {
        lo
    }
}

/// Pure state of the liquid volume simulation.
#[derive(Clone, Debug, PartialEq)]
pub struct LiquidSim {
    target: f32,
    level: f32,
    level_vel: f32,
    slope: f32,
    slope_vel: f32,
    wave_amp: f32,
    wave_vel: f32,
    phase: f32,
}

impl LiquidSim {
    /// Create a settled simulation at `target` (0..=1).
    pub fn new(target: f32) -> Self {
        let target = finite_clamp(target, 0.0, 1.0);
        Self {
            target,
            level: target,
            level_vel: 0.0,
            slope: 0.0,
            slope_vel: 0.0,
            wave_amp: 0.0,
            wave_vel: 0.0,
            phase: 0.0,
        }
    }

    pub fn target(&self) -> f32 {
        self.target
    }
    pub fn level(&self) -> f32 {
        self.level
    }
    pub fn level_velocity(&self) -> f32 {
        self.level_vel
    }
    pub fn slope(&self) -> f32 {
        self.slope
    }
    pub fn slope_velocity(&self) -> f32 {
        self.slope_vel
    }
    pub fn wave_amplitude(&self) -> f32 {
        self.wave_amp
    }
    pub fn wave_velocity(&self) -> f32 {
        self.wave_vel
    }
    pub fn phase(&self) -> f32 {
        self.phase
    }

    /// Update the target volume. Target changes inject a level velocity impulse and excite the
    /// tilt/wave oscillators so rapid moves slosh with inertia. Returns true when the target
    /// noticeably changed.
    pub fn set_target(&mut self, target: f32) -> bool {
        let new_target = finite_clamp(target, 0.0, 1.0);
        let delta = new_target - self.target;
        self.target = new_target;
        if delta.abs() < 1e-4 {
            return false;
        }
        self.level_vel += delta * LEVEL_IMPULSE;
        self.slope_vel += delta * SLOPE_IMPULSE;
        self.wave_vel += delta * WAVE_IMPULSE;
        true
    }

    /// Snap to the target with flat surface and zero velocities (used when the popover hides).
    pub fn snap(&mut self) {
        self.level = self.target;
        self.level_vel = 0.0;
        self.slope = 0.0;
        self.slope_vel = 0.0;
        self.wave_amp = 0.0;
        self.wave_vel = 0.0;
    }

    /// Advance the simulation by `dt` seconds with fixed sub-stepping for stability.
    pub fn tick(&mut self, dt: f32) {
        let dt = if dt.is_finite() {
            dt.clamp(0.0, MAX_STEP_SECS)
        } else {
            0.0
        };
        if dt <= 0.0 {
            return;
        }
        let substeps = ((dt / 0.008).ceil() as usize).clamp(1, 8);
        let step = dt / substeps as f32;
        for _ in 0..substeps {
            self.substep(step);
        }
        if self.is_settled() {
            self.snap();
        }
    }

    fn substep(&mut self, step: f32) {
        // Liquid level: slightly underdamped spring with initial impulse from target changes.
        let level_acc =
            -LEVEL_STIFFNESS * (self.level - self.target) - LEVEL_DAMPING * self.level_vel;
        self.level_vel += level_acc * step;
        self.level += self.level_vel * step;
        if self.level <= 0.0 {
            self.level = 0.0;
            if self.level_vel < 0.0 {
                self.level_vel = 0.0;
            }
        } else if self.level >= 1.0 {
            self.level = 1.0;
            if self.level_vel > 0.0 {
                self.level_vel = 0.0;
            }
        }

        // Surface tilt spring: forced by level velocity, returns to flat zero when still.
        let slope_acc = -SLOPE_STIFFNESS * self.slope - SLOPE_DAMPING * self.slope_vel
            + LEVEL_VEL_TO_SLOPE * self.level_vel;
        self.slope_vel += slope_acc * step;
        self.slope = (self.slope + self.slope_vel * step).clamp(-MAX_SLOPE_PX, MAX_SLOPE_PX);

        // Meniscus wave amplitude: damped oscillator around flat zero.
        let wave_acc = -WAVE_STIFFNESS * self.wave_amp - WAVE_DAMPING * self.wave_vel;
        self.wave_vel += wave_acc * step;
        self.wave_amp =
            (self.wave_amp + self.wave_vel * step).clamp(-MAX_WAVE_AMP_PX, MAX_WAVE_AMP_PX);

        // Phase advances only while the surface has motion, then freezes.
        if self.wave_amp.abs() > SURFACE_EPS || self.level_vel.abs() > VEL_EPS {
            self.phase += (WAVE_BASE_SPEED + self.level_vel * 6.0) * step;
            self.phase = self.phase.rem_euclid(TAU);
        }
    }

    /// True when the liquid has visually settled flat at its target.
    pub fn is_settled(&self) -> bool {
        (self.level - self.target).abs() < LEVEL_EPS
            && self.level_vel.abs() < VEL_EPS
            && self.slope.abs() < SURFACE_EPS
            && self.slope_vel.abs() < 0.05
            && self.wave_amp.abs() < SURFACE_EPS
            && self.wave_vel.abs() < 0.05
    }

    /// Snap flat and clear residual velocities once settled; returns true if settled now.
    pub fn settle_if_done(&mut self) -> bool {
        if self.is_settled() {
            self.snap();
            true
        } else {
            false
        }
    }

    /// Generate the filled liquid path and matching meniscus line for the current state.
    pub fn paths(&self, width: f32, height: f32) -> LiquidPaths {
        liquid_paths(
            self.level,
            self.slope,
            self.wave_amp,
            self.phase,
            width,
            height,
            PATH_SAMPLES,
        )
    }
}

/// Generated SVG path data (Slint Path `commands`) for the liquid fill and meniscus highlight.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiquidPaths {
    pub fill: String,
    pub meniscus: String,
}

/// Pure path generator. `level` is clamped to 0..=1; `slope` tilts the surface (px at walls),
/// `wave_amp` is the centre wave amplitude (px), `phase` in radians.
pub fn liquid_paths(
    level: f32,
    slope: f32,
    wave_amp: f32,
    phase: f32,
    width: f32,
    height: f32,
    samples: usize,
) -> LiquidPaths {
    let width = if width.is_finite() {
        width.max(1.0)
    } else {
        TRACK_W
    };
    let height = if height.is_finite() {
        height.max(1.0)
    } else {
        TRACK_H
    };
    let level = finite_clamp(level, 0.0, 1.0);
    if level <= 0.0005 {
        return LiquidPaths::default();
    }
    if level >= 0.9995 {
        let mut fill = String::new();
        let _ = write!(
            fill,
            "M 0 0 L {w:.2} 0 L {w:.2} {h:.2} L 0 {h:.2} Z",
            w = width,
            h = height
        );
        return LiquidPaths {
            fill,
            meniscus: String::new(),
        };
    }
    let slope = if slope.is_finite() {
        slope.clamp(-MAX_SLOPE_PX, MAX_SLOPE_PX)
    } else {
        0.0
    };
    let wave_amp = if wave_amp.is_finite() {
        wave_amp.clamp(-MAX_WAVE_AMP_PX, MAX_WAVE_AMP_PX)
    } else {
        0.0
    };
    let phase = if phase.is_finite() { phase } else { 0.0 };
    let samples = samples.clamp(8, 64);
    let surface_y = height * (1.0 - level);

    let mut fill = String::with_capacity(samples * 18 + 48);
    let mut meniscus = String::with_capacity(samples * 16 + 8);
    let mut points = Vec::with_capacity(samples);
    for i in 0..samples {
        let t = i as f32 / (samples - 1) as f32;
        let x = width * t;
        // Pin the wave to zero at both vessel walls (smooth taper), while tilt stays linear.
        let taper = (PI * t).sin().max(0.0).powf(0.72);
        let wave = wave_amp
            * taper
            * (0.72 * (TAU * 1.45 * t + phase).sin()
                + 0.28 * (TAU * 2.35 * t - phase * 1.25).sin());
        let tilt = slope * (2.0 * t - 1.0);
        let y = (surface_y + tilt + wave).clamp(0.35, height - 0.35);
        points.push((x, y));
    }
    for (i, (x, y)) in points.iter().enumerate() {
        let cmd = if i == 0 { 'M' } else { 'L' };
        let _ = write!(fill, "{cmd} {x:.2} {y:.2} ");
        let _ = write!(meniscus, "{cmd} {x:.2} {y:.2} ");
    }
    // Close the liquid polygon down to the vessel bottom; the rounded vessel clip handles corners.
    let _ = write!(fill, "L {w:.2} {h:.2} L 0 {h:.2} Z", w = width, h = height);
    // Trim trailing spaces.
    while fill.ends_with(' ') {
        fill.pop();
    }
    while meniscus.ends_with(' ') {
        meniscus.pop();
    }
    LiquidPaths { fill, meniscus }
}

// ---------------------------------------------------------------------------
// Host bridge: active-only 16 ms frame clock + Slint global `Liquid` publishing.
// ---------------------------------------------------------------------------

struct HostInner {
    sim: LiquidSim,
    targets: Vec<Weak<AppWindow>>,
    timer: Timer,
    timer_running: bool,
    visible: bool,
    ticks: u64,
    last_fill: String,
    last_meniscus: String,
    last_level: f32,
    last_target: f32,
}

/// Cheap cloneable host handle. Keep it alive for the lifetime of the event loop; callbacks also
/// hold `Rc` clones so the bridge survives scope moves.
#[derive(Clone)]
pub struct LiquidHost {
    inner: Rc<RefCell<HostInner>>,
}

fn publish(inner: &mut HostInner, force: bool) {
    let paths = inner.sim.paths(TRACK_W, TRACK_H);
    let level = inner.sim.level();
    let animating = inner.timer_running;
    if !force
        && paths.fill == inner.last_fill
        && paths.meniscus == inner.last_meniscus
        && (level - inner.last_level).abs() < 1e-4
        && (inner.sim.target() - inner.last_target).abs() < 1e-4
    {
        return;
    }
    inner.last_fill = paths.fill.clone();
    inner.last_meniscus = paths.meniscus.clone();
    inner.last_level = level;
    inner.last_target = inner.sim.target();
    for weak in &inner.targets {
        if let Some(ui) = weak.upgrade() {
            let liquid = ui.global::<Liquid>();
            liquid.set_fill_path(paths.fill.as_str().into());
            liquid.set_meniscus_path(paths.meniscus.as_str().into());
            liquid.set_display_level(level);
            liquid.set_animating(animating);
        }
    }
}

fn stop_timer(inner: &mut HostInner) {
    if inner.timer_running {
        inner.timer.stop();
        inner.timer_running = false;
        for weak in &inner.targets {
            if let Some(ui) = weak.upgrade() {
                ui.global::<Liquid>().set_animating(false);
            }
        }
    }
}

fn start_timer(inner: &mut HostInner, rc: &Rc<RefCell<HostInner>>) {
    if inner.timer_running {
        return;
    }
    let weak = Rc::downgrade(rc);
    inner
        .timer
        .start(TimerMode::Repeated, FRAME_INTERVAL, move || {
            if let Some(rc) = weak.upgrade() {
                tick_clock(&rc);
            }
        });
    inner.timer_running = true;
    for weak in &inner.targets {
        if let Some(ui) = weak.upgrade() {
            ui.global::<Liquid>().set_animating(true);
        }
    }
}

fn after_activity(inner: &mut HostInner, rc: &Rc<RefCell<HostInner>>) {
    let active = inner.visible && !inner.sim.is_settled();
    if active {
        start_timer(inner, rc);
    } else {
        if inner.visible {
            inner.sim.snap();
        }
        stop_timer(inner);
    }
    publish(inner, false);
}

fn tick_clock(rc: &Rc<RefCell<HostInner>>) {
    let mut inner = rc.borrow_mut();
    if !inner.visible {
        stop_timer(&mut inner);
        return;
    }
    inner.ticks = inner.ticks.saturating_add(1);
    inner.sim.tick(FRAME_INTERVAL.as_secs_f32());
    let done = inner.sim.settle_if_done();
    if done {
        inner.sim.snap();
        publish(&mut inner, true);
        stop_timer(&mut inner);
        for weak in &inner.targets {
            if let Some(ui) = weak.upgrade() {
                ui.global::<Liquid>().set_animating(false);
            }
        }
    } else {
        publish(&mut inner, false);
    }
}

impl Default for LiquidHost {
    fn default() -> Self {
        Self::new()
    }
}

impl LiquidHost {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(RefCell::new(HostInner {
                sim: LiquidSim::new(0.0),
                targets: Vec::new(),
                timer: Timer::default(),
                timer_running: false,
                visible: false,
                ticks: 0,
                last_fill: String::new(),
                last_meniscus: String::new(),
                last_level: f32::NAN,
                last_target: f32::NAN,
            })),
        }
    }

    /// Attach the main window: registers `LiquidInput` callbacks, initializes the simulation at
    /// the current volume and publishes the settled frame immediately.
    pub fn attach_app(&self, ui: &AppWindow) {
        let initial_target = ui.get_volume();
        let initial_visible = ui.get_volume_popover_open() || ui.get_mini_volume_open();
        {
            let mut inner = self.inner.borrow_mut();
            inner.targets.push(ui.as_weak());
            inner.sim = LiquidSim::new(initial_target);
            inner.visible = initial_visible;
            inner.last_fill.clear();
            inner.last_meniscus.clear();
            inner.last_level = f32::NAN;
            inner.last_target = f32::NAN;
            publish(&mut inner, true);
        }
        let rc = self.inner.clone();
        let liquid = ui.global::<Liquid>();
        liquid.on_target_changed(move |value| {
            let mut inner = rc.borrow_mut();
            let changed = inner.sim.set_target(value);
            if !inner.visible {
                inner.sim.snap();
                publish(&mut inner, changed);
                return;
            }
            if changed {
                after_activity(&mut inner, &rc);
            }
        });
        let rc = self.inner.clone();
        liquid.on_visibility_changed(move |visible| {
            let mut inner = rc.borrow_mut();
            if visible == inner.visible {
                return;
            }
            inner.visible = visible;
            if visible {
                // Opening starts from the settled current level; only animate if a target change
                // happens while open.
                if inner.sim.is_settled() {
                    inner.sim.snap();
                }
                after_activity(&mut inner, &rc);
            } else {
                inner.sim.snap();
                stop_timer(&mut inner);
                publish(&mut inner, true);
            }
        });
    }

    /// True while the active-only 16 ms frame clock is running.
    pub fn is_animating(&self) -> bool {
        self.inner.borrow().timer_running
    }

    /// Number of 16 ms simulation ticks executed so far (diagnostics / timer-idle tests).
    pub fn tick_count(&self) -> u64 {
        self.inner.borrow().ticks
    }

    /// Current simulation snapshot (diagnostics / tests).
    pub fn sim(&self) -> LiquidSim {
        self.inner.borrow().sim.clone()
    }

    /// Stop the clock and detach windows.
    pub fn stop(&self) {
        let mut inner = self.inner.borrow_mut();
        stop_timer(&mut inner);
        inner.targets.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_first_and_bounds(path: &str) -> (f32, f32, f32, f32, usize) {
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        let mut count = 0usize;
        let mut first_y = 0.0f32;
        let tokens: Vec<&str> = path.split_whitespace().collect();
        let mut i = 0;
        while i + 2 < tokens.len() {
            let cmd = tokens[i];
            if cmd == "M" || cmd == "L" {
                let x: f32 = tokens[i + 1].parse().unwrap_or(0.0);
                let y: f32 = tokens[i + 2].parse().unwrap_or(0.0);
                if count == 0 {
                    first_y = y;
                }
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
                count += 1;
                i += 3;
            } else {
                i += 1;
            }
        }
        (first_y, min_x, max_x, min_y.max(max_y), count)
    }

    #[test]
    fn geometry_empty_partial_and_full() {
        let empty = liquid_paths(0.0, 0.0, 0.0, 0.0, TRACK_W, TRACK_H, PATH_SAMPLES);
        assert!(empty.fill.is_empty(), "0% must have no liquid path");
        assert!(empty.meniscus.is_empty(), "0% must have no meniscus");

        let quarter = liquid_paths(0.25, 0.0, 0.0, 0.0, TRACK_W, TRACK_H, PATH_SAMPLES);
        assert!(
            quarter.meniscus.starts_with("M 0.00 "),
            "meniscus starts at left wall"
        );
        let (_, min_x, max_x, _, count) = parse_first_and_bounds(&quarter.fill);
        assert!(
            count >= 32 && count <= 44,
            "path sample budget ~32-40, got {count}"
        );
        assert!(
            min_x <= 0.01 && max_x >= TRACK_W - 0.01,
            "fill spans full vessel width"
        );
        let tokens: Vec<&str> = quarter.fill.split_whitespace().collect();
        let surface_y: f32 = tokens[2].parse().unwrap();
        assert!(
            (surface_y - TRACK_H * 0.75).abs() <= 0.6,
            "25% surface should sit at 75% height: {surface_y}"
        );
        assert!(
            quarter
                .fill
                .contains(&format!("L {TRACK_W:.2} {TRACK_H:.2} L 0 {TRACK_H:.2} Z")),
            "fill closure missing: {}",
            quarter.fill
        );

        let half = liquid_paths(0.5, 0.0, 0.0, 0.0, TRACK_W, TRACK_H, PATH_SAMPLES);
        let half_tokens: Vec<&str> = half.fill.split_whitespace().collect();
        let half_y: f32 = half_tokens[2].parse().unwrap();
        assert!(
            (half_y - TRACK_H * 0.5).abs() <= 0.6,
            "50% surface: {half_y}"
        );

        let full = liquid_paths(1.0, 0.0, 0.0, 0.0, TRACK_W, TRACK_H, PATH_SAMPLES);
        assert_eq!(full.fill, "M 0 0 L 36.00 0 L 36.00 156.00 L 0 156.00 Z");
        assert!(
            full.meniscus.is_empty(),
            "full vessel has no exposed meniscus surface"
        );

        // Wave is pinned to zero at both vessel walls even with amplitude + tilt.
        let wavy = liquid_paths(0.5, 0.0, 4.0, 0.7, TRACK_W, TRACK_H, PATH_SAMPLES);
        let (first_y, _, _, _, _) = parse_first_and_bounds(&wavy.fill);
        assert!(
            (first_y - TRACK_H * 0.5).abs() <= 0.4,
            "wave must taper to zero at the left wall: {first_y}"
        );
        // Every meniscus sample matches a fill sample (same wave line).
        for (a, b) in wavy
            .fill
            .split_whitespace()
            .zip(wavy.meniscus.split_whitespace())
        {
            assert_eq!(a, b);
        }
    }

    #[test]
    fn sim_impulse_slosh_and_decay_to_flat() {
        let mut sim = LiquidSim::new(0.2);
        assert!(sim.is_settled());
        sim.set_target(0.85);
        assert!(!sim.is_settled());
        let mut max_slope = 0.0f32;
        let mut max_wave = 0.0f32;
        let mut max_overshoot = 0.0f32;
        for _ in 0..240 {
            sim.tick(1.0 / 60.0);
            max_slope = max_slope.max(sim.slope().abs());
            max_wave = max_wave.max(sim.wave_amplitude().abs());
            max_overshoot = max_overshoot.max(sim.level() - sim.target());
        }
        assert!(
            max_slope > 1.0,
            "rapid target change must slosh/tilt: {max_slope}"
        );
        assert!(
            max_wave > 0.5,
            "rapid target change must excite wave: {max_wave}"
        );
        assert!(
            max_overshoot > 0.002,
            "liquid inertia should slightly overshoot: {max_overshoot}"
        );
        // After oscillations decay, surface is flat and level matches target exactly.
        for _ in 0..120 {
            sim.tick(1.0 / 60.0);
        }
        assert!(sim.is_settled(), "sim must settle after input stops");
        assert!((sim.level() - 0.85).abs() < 0.001);
        assert_eq!(sim.slope(), 0.0);
        assert_eq!(sim.wave_amplitude(), 0.0);

        // Mute drain 0.85 -> 0 and unmute 0 -> 0.85 both animate and settle.
        sim.set_target(0.0);
        sim.tick(1.0 / 60.0);
        assert!(
            sim.level() > 0.0 && sim.level() < 0.85,
            "mute drains smoothly: {}",
            sim.level()
        );
        for _ in 0..240 {
            sim.tick(1.0 / 60.0);
        }
        assert!(sim.is_settled());
        assert_eq!(sim.level(), 0.0, "muted liquid is completely empty");
        sim.set_target(0.85);
        sim.tick(1.0 / 60.0);
        assert!(sim.level() > 0.0 && sim.level() < 0.85);
        for _ in 0..240 {
            sim.tick(1.0 / 60.0);
        }
        assert!(sim.is_settled());
        assert!((sim.level() - 0.85).abs() < 0.001);
    }
}
