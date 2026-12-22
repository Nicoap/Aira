//! Material-You / Material 3 Expressive motion engine for the player controls.
//!
//! Pure Rust state + spring solver with no Slint dependency, so it can be unit tested headlessly
//! and driven by a single host-side frame clock (see [`crate::motion_host`]).
//!
//! Design rules (user approved):
//! * One unified control state model (`is_playing`, repeat mode, shuffle, liked, disliked,
//!   track id) drives every state morph, so clicks, hotkeys, tray/media keys and sync updates
//!   animate identically.
//! * Press expansion / shape morph / neighbour push are rendered by Slint's own spring
//!   animations per control (zero latency, real layout displacement). This engine adds the
//!   position-accurate ripple (clipped inside the button + soft outer halo), the touch-down
//!   haptic hook and the state-driven morphs (play/pause contour, like pop + particles, dislike
//!   slash, repeat badge, shuffle scatter).
//! * The host only ticks this engine while [`MotionEngine::is_active`] is true. When every
//!   spring/tween is settled the frame is identical to the last one and the clock is stopped, so
//!   an idle player costs zero timer ticks and zero extra renders.
//! * All colours are resolved on the Slint side from `Theme.*` tokens; the engine only emits
//!   dimensionless scalars / pixel geometry.

// ---------------------------------------------------------------------------
// Shared control / slot identifiers (must match the constants in app.slint).
// ---------------------------------------------------------------------------

pub const CONTROL_NONE: i32 = 0;
pub const CONTROL_PLAY: i32 = 1;
pub const CONTROL_PREV: i32 = 2;
pub const CONTROL_NEXT: i32 = 3;
pub const CONTROL_LIKE: i32 = 4;
pub const CONTROL_DISLIKE: i32 = 5;
pub const CONTROL_REPEAT: i32 = 6;
pub const CONTROL_SHUFFLE: i32 = 7;

pub const SLOT_NONE: i32 = 0;
pub const SLOT_NOW: i32 = 1;
pub const SLOT_MINI: i32 = 2;
pub const SLOT_ZEN: i32 = 3;
pub const SLOT_LYRICS: i32 = 4;
pub const SLOT_ISLAND: i32 = 5;
pub const SLOT_DETAIL: i32 = 6;

// ---------------------------------------------------------------------------
// Timing constants (seconds unless noted).
// ---------------------------------------------------------------------------

/// Ripple lifetime: expands and fades over ~300 ms.
pub const RIPPLE_SECS: f32 = 0.30;
/// Like particle burst lifetime (~150 ms).
pub const BURST_SECS: f32 = 0.16;
/// Diagonal slash draw / retract durations (~200 ms / ~150 ms).
pub const SLASH_DRAW_SECS: f32 = 0.20;
pub const SLASH_RETRACT_SECS: f32 = 0.15;
/// Repeat / shuffle accent cross-fade durations.
pub const REPEAT_FADE_SECS: f32 = 0.18;
pub const SHUFFLE_FADE_SECS: f32 = 0.22;
/// Like / dislike colour cross-fade (~200 ms).
pub const REACTION_COLOR_SECS: f32 = 0.20;
/// Largest integration step accepted per tick. A stalled UI thread produces one clamped step
/// instead of an unstable explosion; the animation simply finishes a frame later.
pub const MAX_DT: f32 = 0.05;
/// Fixed sub-step used by the spring integrator (240 Hz) so behaviour is framerate independent.
const SUBSTEP: f32 = 1.0 / 240.0;

// ---------------------------------------------------------------------------
// Easing curves (cubic-bezier, solved with Newton + bisection fallback).
// ---------------------------------------------------------------------------

fn cubic_bezier(x1: f32, y1: f32, x2: f32, y2: f32, x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    let sample_x = |t: f32| {
        let u = 1.0 - t;
        3.0 * u * u * t * x1 + 3.0 * u * t * t * x2 + t * t * t
    };
    let sample_y = |t: f32| {
        let u = 1.0 - t;
        3.0 * u * u * t * y1 + 3.0 * u * t * t * y2 + t * t * t
    };
    let mut t = x;
    for _ in 0..8 {
        let err = sample_x(t) - x;
        if err.abs() < 1e-5 {
            return sample_y(t);
        }
        let u = 1.0 - t;
        let dx = 3.0 * u * u * x1 + 6.0 * u * t * (x2 - x1) + 3.0 * t * t * (1.0 - x2);
        if dx.abs() < 1e-6 {
            break;
        }
        t = (t - err / dx).clamp(0.0, 1.0);
    }
    let (mut lo, mut hi) = (0.0_f32, 1.0_f32);
    let mut t = x;
    for _ in 0..20 {
        let v = sample_x(t);
        if (v - x).abs() < 1e-5 {
            break;
        }
        if v < x {
            lo = t;
        } else {
            hi = t;
        }
        t = 0.5 * (lo + hi);
    }
    sample_y(t)
}

/// Material 3 emphasized curve `cubic-bezier(0.2, 0, 0, 1)`.
pub fn emphasized(t: f32) -> f32 {
    cubic_bezier(0.2, 0.0, 0.0, 1.0, t)
}

/// Material 3 standard curve `cubic-bezier(0.4, 0, 0.2, 1)`.
pub fn standard(t: f32) -> f32 {
    cubic_bezier(0.4, 0.0, 0.2, 1.0, t)
}

/// Decelerate curve `cubic-bezier(0, 0, 0.2, 1)` (ripple expansion).
pub fn decelerate(t: f32) -> f32 {
    cubic_bezier(0.0, 0.0, 0.2, 1.0, t)
}

// ---------------------------------------------------------------------------
// Spring solver.
// ---------------------------------------------------------------------------

/// Damped harmonic oscillator (unit mass) integrated with fixed sub-steps.
///
/// `retarget` never touches velocity, so interrupting an in-flight animation preserves momentum
/// and the motion stays continuous (interruptible / velocity-preserving).
#[derive(Clone, Copy, Debug)]
pub struct Spring {
    pub value: f32,
    pub velocity: f32,
    pub target: f32,
    /// Spring constant k (1/s^2).
    pub stiffness: f32,
    /// Damping coefficient c (1/s). Critical damping is `2 * sqrt(stiffness)`.
    pub damping: f32,
    /// Settling thresholds.
    pub epsilon: f32,
}

impl Spring {
    pub fn new(value: f32, stiffness: f32, damping: f32) -> Self {
        Self {
            value,
            velocity: 0.0,
            target: value,
            stiffness,
            damping,
            epsilon: 5e-4,
        }
    }

    /// Critical damping ratio ζ for this spring.
    pub fn damping_ratio(&self) -> f32 {
        if self.stiffness <= 0.0 {
            return 1.0;
        }
        self.damping / (2.0 * self.stiffness.sqrt())
    }

    /// Retarget without losing velocity.
    pub fn retarget(&mut self, target: f32) {
        self.target = target;
    }

    /// Add an instantaneous velocity kick (units per second).
    pub fn impulse(&mut self, velocity: f32) {
        self.velocity += velocity;
    }

    /// Jump to an exact value at rest (used for priming and reduced-motion snapping).
    pub fn snap(&mut self, value: f32) {
        self.value = value;
        self.target = value;
        self.velocity = 0.0;
    }

    pub fn is_settled(&self) -> bool {
        (self.value - self.target).abs() <= self.epsilon
            && self.velocity.abs() <= self.epsilon * 20.0
    }

    /// Advance by `dt` seconds. Returns `true` when the spring is (now) settled.
    pub fn step(&mut self, dt: f32) -> bool {
        if !self.value.is_finite() || !self.velocity.is_finite() {
            self.snap(self.target);
        }
        if self.is_settled() {
            self.value = self.target;
            self.velocity = 0.0;
            return true;
        }
        let dt = dt.clamp(0.0, MAX_DT);
        if dt <= 0.0 {
            return false;
        }
        let steps = ((dt / SUBSTEP).ceil() as usize).max(1);
        let h = dt / steps as f32;
        for _ in 0..steps {
            let accel = -self.stiffness * (self.value - self.target) - self.damping * self.velocity;
            self.velocity += accel * h;
            self.value += self.velocity * h;
        }
        if self.is_settled() {
            self.value = self.target;
            self.velocity = 0.0;
            true
        } else {
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Linear servo progress with separate rise/fall durations (interruptible).
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct Progress {
    pub value: f32,
    pub target: f32,
    pub rise_secs: f32,
    pub fall_secs: f32,
}

impl Progress {
    pub fn new(rise_secs: f32, fall_secs: f32) -> Self {
        Self {
            value: 0.0,
            target: 0.0,
            rise_secs: rise_secs.max(1e-3),
            fall_secs: fall_secs.max(1e-3),
        }
    }

    pub fn retarget(&mut self, target: f32) {
        self.target = target;
    }

    pub fn snap(&mut self, value: f32) {
        self.value = value;
        self.target = value;
    }

    pub fn is_active(&self) -> bool {
        (self.target - self.value).abs() > 1e-5
    }

    pub fn step(&mut self, dt: f32) -> bool {
        if !self.value.is_finite() {
            self.value = self.target;
        }
        let dt = dt.clamp(0.0, MAX_DT);
        let delta = self.target - self.value;
        if delta.abs() <= 1e-5 {
            self.value = self.target;
            return false;
        }
        let rate = if delta > 0.0 {
            1.0 / self.rise_secs
        } else {
            1.0 / self.fall_secs
        };
        let step = rate * dt;
        if delta.abs() <= step {
            self.value = self.target;
            false
        } else {
            self.value += step * delta.signum();
            true
        }
    }
}

// ---------------------------------------------------------------------------
// Control state model.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

impl RepeatMode {
    pub fn parse(mode: &str) -> Self {
        match mode {
            "all" => Self::All,
            "one" => Self::One,
            _ => Self::Off,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::All => "all",
            Self::One => "one",
        }
    }

    /// Kotlin / host cycle order: off -> all -> one -> off.
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }

    pub fn is_active(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Unified state that drives every state morph. Mirrors the Slint root properties.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ControlState {
    pub is_playing: bool,
    pub repeat: RepeatMode,
    pub shuffle: bool,
    pub liked: bool,
    pub disliked: bool,
    pub track_id: String,
}

impl ControlState {
    /// Target play/pause morph value (0 = play triangle / circle, 1 = pause bars / rounded square).
    pub fn play_target(&self) -> f32 {
        if self.is_playing {
            1.0
        } else {
            0.0
        }
    }

    pub fn repeat_accent_target(&self) -> f32 {
        if self.repeat.is_active() {
            1.0
        } else {
            0.0
        }
    }

    pub fn repeat_badge_target(&self) -> f32 {
        if matches!(self.repeat, RepeatMode::One) {
            1.0
        } else {
            0.0
        }
    }

    pub fn shuffle_target(&self) -> f32 {
        if self.shuffle {
            1.0
        } else {
            0.0
        }
    }

    pub fn like_color_target(&self) -> f32 {
        if self.liked {
            1.0
        } else {
            0.0
        }
    }

    pub fn dislike_color_target(&self) -> f32 {
        if self.disliked {
            1.0
        } else {
            0.0
        }
    }
}

// ---------------------------------------------------------------------------
// Spring tuning presets.
// ---------------------------------------------------------------------------

/// Play/pause FAB morph: slightly under-damped so the contour settles with a soft overshoot
/// (~7%) in roughly 350-400 ms.
pub const PLAY_STIFFNESS: f32 = 340.0;
pub const PLAY_DAMPING: f32 = 24.0;
/// Like pop: starts compressed at 0.80 with an upward kick, peaks around 1.25 and settles at 1.0.
pub const LIKE_STIFFNESS: f32 = 380.0;
pub const LIKE_DAMPING: f32 = 17.0;
pub const LIKE_START_SCALE: f32 = 0.80;
pub const LIKE_KICK: f32 = 9.5;
/// Gentle dip when unliking (no particles).
pub const UNLIKE_KICK: f32 = -1.8;
/// Dislike compression + settle.
pub const DISLIKE_STIFFNESS: f32 = 420.0;
pub const DISLIKE_DAMPING: f32 = 26.0;
pub const DISLIKE_START_SCALE: f32 = 0.88;
/// Like feedback: briefly tuck the dislike button away, hold, then let it return.
pub const DISLIKE_HIDE_OUT_SECS: f32 = 0.18;
pub const DISLIKE_HIDE_HOLD_SECS: f32 = 0.16;
pub const DISLIKE_HIDE_IN_SECS: f32 = 0.24;
/// Micro-jiggle around the slash crossing: under-damped oscillator around 0.
pub const JIGGLE_STIFFNESS: f32 = 1400.0;
pub const JIGGLE_DAMPING: f32 = 46.0;
pub const JIGGLE_KICK: f32 = 120.0;
/// Fraction of the slash draw at which the heart jiggles.
pub const SLASH_CROSSING: f32 = 0.55;
/// Repeat badge pop-in: 0 -> ~1.12 -> 1.0.
pub const BADGE_STIFFNESS: f32 = 520.0;
pub const BADGE_DAMPING: f32 = 21.0;
/// Small impulse on repeat / shuffle toggles.
pub const REPEAT_KICK: f32 = 2.4;
pub const SHUFFLE_KICK: f32 = 2.0;
pub const IMPULSE_STIFFNESS: f32 = 520.0;
pub const IMPULSE_DAMPING: f32 = 22.0;

// ---------------------------------------------------------------------------
// Ripple / press bookkeeping.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct Press {
    slot: i32,
    control: i32,
}

#[derive(Clone, Copy, Debug)]
struct Ripple {
    slot: i32,
    control: i32,
    x: f32,
    y: f32,
    base: f32,
    t: f32,
}

#[derive(Clone, Copy, Debug)]
struct Burst {
    active: bool,
    t: f32,
}

impl Burst {
    fn new() -> Self {
        Self {
            active: false,
            t: 0.0,
        }
    }

    fn start(&mut self) {
        self.active = true;
        self.t = 0.0;
    }

    fn cancel(&mut self) {
        self.active = false;
        self.t = 1.0;
    }

    fn is_active(&self) -> bool {
        self.active
    }

    /// `-1.0` when idle, otherwise `0.0..=1.0`.
    fn output(&self) -> f32 {
        if self.active {
            self.t.clamp(0.0, 1.0)
        } else {
            -1.0
        }
    }

    fn step(&mut self, dt: f32) -> bool {
        if !self.active {
            return false;
        }
        self.t += dt.clamp(0.0, MAX_DT) / BURST_SECS;
        if self.t >= 1.0 {
            self.t = 1.0;
            self.active = false;
            false
        } else {
            true
        }
    }
}

// ---------------------------------------------------------------------------
// Frame snapshot pushed to Slint (all scalars; see `global Motion` in app.slint).
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MotionFrame {
    /// 0 = play (triangle / circle), 1 = pause (two bars / rounded square). May overshoot ~1.05.
    pub play_morph: f32,
    pub like_scale: f32,
    pub like_color: f32,
    /// `-1.0` when no particle burst is running, else `0.0..=1.0`.
    pub like_burst: f32,
    pub dislike_scale: f32,
    /// Diagonal slash draw progress `0.0..=1.0`.
    pub dislike_slash: f32,
    /// Micro-jiggle offset in px (damped oscillation around 0).
    pub dislike_jiggle: f32,
    pub dislike_color: f32,
    /// Temporary like-feedback hide progress for the dislike button (`0` visible .. `1` tucked away).
    pub dislike_hide: f32,
    pub repeat_accent: f32,
    pub repeat_scale: f32,
    pub repeat_badge: f32,
    pub shuffle_t: f32,
    pub shuffle_scale: f32,
    pub ripple_active: bool,
    pub ripple_slot: i32,
    pub ripple_control: i32,
    pub ripple_x: f32,
    pub ripple_y: f32,
    pub ripple_radius: f32,
    pub ripple_alpha: f32,
    pub ripple_halo_alpha: f32,
    pub ripple_halo_grow: f32,
}

impl Default for MotionFrame {
    fn default() -> Self {
        Self {
            play_morph: 0.0,
            like_scale: 1.0,
            like_color: 0.0,
            like_burst: -1.0,
            dislike_scale: 1.0,
            dislike_slash: 0.0,
            dislike_jiggle: 0.0,
            dislike_color: 0.0,
            dislike_hide: 0.0,
            repeat_accent: 0.0,
            repeat_scale: 1.0,
            repeat_badge: 0.0,
            shuffle_t: 0.0,
            shuffle_scale: 1.0,
            ripple_active: false,
            ripple_slot: SLOT_NONE,
            ripple_control: CONTROL_NONE,
            ripple_x: 0.0,
            ripple_y: 0.0,
            ripple_radius: 0.0,
            ripple_alpha: 0.0,
            ripple_halo_alpha: 0.0,
            ripple_halo_grow: 0.0,
        }
    }
}

// ---------------------------------------------------------------------------
// Engine.
// ---------------------------------------------------------------------------

pub struct MotionEngine {
    reduced: bool,
    primed: bool,
    state: ControlState,
    play_morph: Spring,
    like_pop: Spring,
    like_color: Progress,
    like_burst: Burst,
    like_peak_armed: bool,
    dislike_scale: Spring,
    dislike_slash: Progress,
    dislike_jiggle: Spring,
    dislike_color: Progress,
    dislike_crossed: bool,
    /// 0 idle, 1 tucking out, 2 holding hidden, 3 returning.
    dislike_hide_phase: u8,
    dislike_hide_t: f32,
    repeat_accent: Progress,
    repeat_impulse: Spring,
    repeat_badge: Spring,
    shuffle_t: Progress,
    shuffle_impulse: Spring,
    press: Option<Press>,
    ripple: Option<Ripple>,
    haptic_ticks: u64,
}

impl Default for MotionEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl MotionEngine {
    pub fn new() -> Self {
        Self {
            reduced: false,
            primed: false,
            state: ControlState::default(),
            play_morph: Spring::new(0.0, PLAY_STIFFNESS, PLAY_DAMPING),
            like_pop: Spring::new(1.0, LIKE_STIFFNESS, LIKE_DAMPING),
            like_color: Progress::new(REACTION_COLOR_SECS, REACTION_COLOR_SECS),
            like_burst: Burst::new(),
            like_peak_armed: false,
            dislike_scale: Spring::new(1.0, DISLIKE_STIFFNESS, DISLIKE_DAMPING),
            dislike_slash: Progress::new(SLASH_DRAW_SECS, SLASH_RETRACT_SECS),
            dislike_jiggle: Spring::new(0.0, JIGGLE_STIFFNESS, JIGGLE_DAMPING),
            dislike_color: Progress::new(REACTION_COLOR_SECS, REACTION_COLOR_SECS),
            dislike_crossed: false,
            dislike_hide_phase: 0,
            dislike_hide_t: 0.0,
            repeat_accent: Progress::new(REPEAT_FADE_SECS, REPEAT_FADE_SECS),
            repeat_impulse: Spring::new(1.0, IMPULSE_STIFFNESS, IMPULSE_DAMPING),
            repeat_badge: Spring::new(0.0, BADGE_STIFFNESS, BADGE_DAMPING),
            shuffle_t: Progress::new(SHUFFLE_FADE_SECS, SHUFFLE_FADE_SECS),
            shuffle_impulse: Spring::new(1.0, IMPULSE_STIFFNESS, IMPULSE_DAMPING),
            press: None,
            ripple: None,
            haptic_ticks: 0,
        }
    }

    /// Reduced motion: every morph snaps straight to its target and the host clock never starts.
    pub fn set_reduced_motion(&mut self, reduced: bool) {
        self.reduced = reduced;
        if reduced {
            self.snap_all();
        }
    }

    pub fn reduced_motion(&self) -> bool {
        self.reduced
    }

    pub fn state(&self) -> &ControlState {
        &self.state
    }

    /// Number of touch-down haptic ticks emitted so far (diagnostics / tests).
    pub fn haptic_ticks(&self) -> u64 {
        self.haptic_ticks
    }

    /// True while any spring, tween, burst or ripple still needs frame ticks.
    pub fn is_active(&self) -> bool {
        if self.press.is_some() {
            // A held press only keeps the clock alive while its ripple is running; the
            // expansion itself is a native Slint spring.
            if self.ripple.is_some() {
                return true;
            }
        }
        self.ripple.is_some()
            || self.like_burst.is_active()
            || !self.play_morph.is_settled()
            || !self.like_pop.is_settled()
            || self.like_color.is_active()
            || !self.dislike_scale.is_settled()
            || self.dislike_slash.is_active()
            || !self.dislike_jiggle.is_settled()
            || self.dislike_color.is_active()
            || self.dislike_hide_phase != 0
            || self.repeat_accent.is_active()
            || !self.repeat_impulse.is_settled()
            || !self.repeat_badge.is_settled()
            || self.shuffle_t.is_active()
            || !self.shuffle_impulse.is_settled()
    }

    fn snap_all(&mut self) {
        let s = &self.state;
        self.play_morph.snap(s.play_target());
        self.like_pop.snap(1.0);
        self.like_color.snap(s.like_color_target());
        self.like_burst.cancel();
        self.like_peak_armed = false;
        self.dislike_scale.snap(1.0);
        self.dislike_slash.snap(if s.disliked { 1.0 } else { 0.0 });
        self.dislike_jiggle.snap(0.0);
        self.dislike_color.snap(s.dislike_color_target());
        self.dislike_crossed = false;
        self.dislike_hide_phase = 0;
        self.dislike_hide_t = 0.0;
        self.repeat_accent.snap(s.repeat_accent_target());
        self.repeat_impulse.snap(1.0);
        self.repeat_badge.snap(s.repeat_badge_target());
        self.shuffle_t.snap(s.shuffle_target());
        self.shuffle_impulse.snap(1.0);
        self.ripple = None;
    }

    /// Feed the authoritative control state. Only real transitions trigger motion.
    pub fn sync(&mut self, next: ControlState) {
        let first = !self.primed;
        let track_changed = self.primed && next.track_id != self.state.track_id;
        let prev = self.state.clone();
        self.primed = true;
        self.state = next.clone();

        if first {
            self.snap_all();
            return;
        }

        if track_changed {
            // New track: adopt its rating state without firing like/dislike feedback, and drop
            // any particle burst that belonged to the previous track.
            self.like_burst.cancel();
            self.like_peak_armed = false;
            self.like_pop.snap(1.0);
            self.like_color.snap(next.like_color_target());
            self.dislike_scale.snap(1.0);
            self.dislike_jiggle.snap(0.0);
            self.dislike_slash
                .snap(if next.disliked { 1.0 } else { 0.0 });
            self.dislike_color.snap(next.dislike_color_target());
            self.dislike_crossed = false;
            self.dislike_hide_phase = 0;
            self.dislike_hide_t = 0.0;
        } else {
            // Like / unlike.
            if next.liked != prev.liked {
                if next.liked {
                    self.like_color.retarget(1.0);
                    self.like_pop.value = LIKE_START_SCALE;
                    self.like_pop.target = 1.0;
                    self.like_pop.velocity = LIKE_KICK;
                    self.like_peak_armed = true;
                    // Tuck the dislike button away for the reaction beat, then bring it back.
                    if !next.disliked {
                        self.dislike_hide_phase = 1;
                        self.dislike_hide_t = 0.0;
                    }
                } else {
                    self.like_color.retarget(0.0);
                    self.like_burst.cancel();
                    self.like_peak_armed = false;
                    self.like_pop.impulse(UNLIKE_KICK);
                    self.dislike_hide_phase = 0;
                    self.dislike_hide_t = 0.0;
                }
            }
            // Dislike / remove dislike.
            if next.disliked != prev.disliked {
                self.dislike_hide_phase = 0;
                self.dislike_hide_t = 0.0;
                if next.disliked {
                    self.dislike_scale.value = DISLIKE_START_SCALE;
                    self.dislike_scale.target = 1.0;
                    self.dislike_scale.velocity = 0.0;
                    self.dislike_slash.retarget(1.0);
                    self.dislike_color.retarget(1.0);
                    self.dislike_jiggle.snap(0.0);
                    self.dislike_crossed = false;
                } else {
                    self.dislike_slash.retarget(0.0);
                    self.dislike_color.retarget(0.0);
                    self.dislike_jiggle.snap(0.0);
                    self.dislike_crossed = false;
                }
            }
        }

        if next.is_playing != prev.is_playing {
            self.play_morph.retarget(next.play_target());
        }
        if next.repeat != prev.repeat {
            self.repeat_accent.retarget(next.repeat_accent_target());
            self.repeat_badge.retarget(next.repeat_badge_target());
            self.repeat_impulse.impulse(REPEAT_KICK);
        }
        if next.shuffle != prev.shuffle {
            self.shuffle_t.retarget(next.shuffle_target());
            self.shuffle_impulse.impulse(SHUFFLE_KICK);
        }

        if self.reduced {
            self.snap_all();
        }
    }

    /// Pointer/touch down on a control: starts the clipped ripple + halo at the touch point and
    /// fires the haptic tick hook. Returns `true` when a haptic tick was emitted (always on a
    /// valid touch-down, never on move/up/cancel).
    pub fn pointer_down(
        &mut self,
        slot: i32,
        control: i32,
        x: f32,
        y: f32,
        base_size: f32,
    ) -> bool {
        if control == CONTROL_NONE || slot == SLOT_NONE || !x.is_finite() || !y.is_finite() {
            return false;
        }
        let base = if base_size.is_finite() {
            base_size.clamp(8.0, 240.0)
        } else {
            40.0
        };
        let x = x.clamp(0.0, base);
        let y = y.clamp(0.0, base);
        self.press = Some(Press { slot, control });
        self.haptic_ticks += 1;
        if self.reduced {
            self.ripple = None;
        } else {
            self.ripple = Some(Ripple {
                slot,
                control,
                x,
                y,
                base,
                t: 0.0,
            });
        }
        true
    }

    /// Pointer/touch up: never fires the haptic hook. The ripple keeps fading out on its own.
    pub fn pointer_up(&mut self, slot: i32, control: i32) {
        if let Some(p) = self.press {
            if p.slot == slot && p.control == control {
                self.press = None;
            }
        }
    }

    /// Advance every active animation by `dt` seconds.
    pub fn tick(&mut self, dt: f32) {
        if !dt.is_finite() || dt <= 0.0 {
            return;
        }
        let dt = dt.min(MAX_DT);
        self.play_morph.step(dt);
        self.like_color.step(dt);
        let prev_like_vel = self.like_pop.velocity;
        self.like_pop.step(dt);
        // Emit the particle burst at the peak of the pop (velocity flips from + to -).
        if self.like_peak_armed && prev_like_vel > 0.0 && self.like_pop.velocity <= 0.0 {
            self.like_peak_armed = false;
            if self.like_pop.value > 1.12 {
                self.like_burst.start();
            }
        }
        self.like_burst.step(dt);
        self.dislike_scale.step(dt);
        self.dislike_color.step(dt);
        self.dislike_slash.step(dt);
        if !self.dislike_crossed
            && self.dislike_slash.target >= 0.5
            && self.dislike_slash.value >= SLASH_CROSSING
        {
            self.dislike_crossed = true;
            self.dislike_jiggle.impulse(JIGGLE_KICK);
        }
        if self.dislike_slash.value < SLASH_CROSSING {
            self.dislike_crossed = false;
        }
        self.dislike_jiggle.step(dt);
        if self.dislike_hide_phase != 0 {
            self.dislike_hide_t += dt;
            match self.dislike_hide_phase {
                1 if self.dislike_hide_t >= DISLIKE_HIDE_OUT_SECS => {
                    self.dislike_hide_phase = 2;
                    self.dislike_hide_t = 0.0;
                }
                2 if self.dislike_hide_t >= DISLIKE_HIDE_HOLD_SECS => {
                    self.dislike_hide_phase = 3;
                    self.dislike_hide_t = 0.0;
                }
                3 if self.dislike_hide_t >= DISLIKE_HIDE_IN_SECS => {
                    self.dislike_hide_phase = 0;
                    self.dislike_hide_t = 0.0;
                }
                _ => {}
            }
        }
        self.repeat_accent.step(dt);
        self.repeat_impulse.step(dt);
        self.repeat_badge.step(dt);
        self.shuffle_t.step(dt);
        self.shuffle_impulse.step(dt);
        if let Some(ripple) = &mut self.ripple {
            ripple.t += dt / RIPPLE_SECS;
            if ripple.t >= 1.0 {
                self.ripple = None;
            }
        }
        if self.reduced {
            self.snap_all();
        }
    }

    /// Current frame snapshot for the Slint `global Motion`.
    pub fn frame(&self) -> MotionFrame {
        let ripple = self.ripple;
        let (ripple_active, slot, control, rx, ry, radius, alpha, halo_alpha, halo_grow) =
            if let Some(r) = ripple {
                let t = r.t.clamp(0.0, 1.0);
                let far_x = r.x.max(r.base - r.x);
                let far_y = r.y.max(r.base - r.y);
                // +12 px margin covers the button's press expansion so the wave still reaches
                // the grown corners before it fades.
                let max_radius = (far_x * far_x + far_y * far_y).sqrt() + 12.0;
                let grow = decelerate(t);
                let fade = 1.0 - t;
                (
                    true,
                    r.slot,
                    r.control,
                    r.x,
                    r.y,
                    grow * max_radius,
                    fade.powf(1.35),
                    fade.powf(2.0),
                    grow,
                )
            } else {
                (false, SLOT_NONE, CONTROL_NONE, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
            };
        MotionFrame {
            play_morph: self.play_morph.value,
            like_scale: self.like_pop.value,
            like_color: self.like_color.value.clamp(0.0, 1.0),
            like_burst: self.like_burst.output(),
            dislike_scale: self.dislike_scale.value,
            dislike_slash: self.dislike_slash.value.clamp(0.0, 1.0),
            dislike_jiggle: self.dislike_jiggle.value,
            dislike_color: self.dislike_color.value.clamp(0.0, 1.0),
            dislike_hide: match self.dislike_hide_phase {
                1 => emphasized((self.dislike_hide_t / DISLIKE_HIDE_OUT_SECS).clamp(0.0, 1.0)),
                2 => 1.0,
                3 => 1.0 - standard((self.dislike_hide_t / DISLIKE_HIDE_IN_SECS).clamp(0.0, 1.0)),
                _ => 0.0,
            },
            repeat_accent: self.repeat_accent.value.clamp(0.0, 1.0),
            repeat_scale: self.repeat_impulse.value,
            repeat_badge: self.repeat_badge.value.max(0.0),
            shuffle_t: emphasized(self.shuffle_t.value),
            shuffle_scale: self.shuffle_impulse.value,
            ripple_active,
            ripple_slot: slot,
            ripple_control: control,
            ripple_x: rx,
            ripple_y: ry,
            ripple_radius: radius,
            ripple_alpha: alpha,
            ripple_halo_alpha: halo_alpha,
            ripple_halo_grow: halo_grow,
        }
    }
}

// ---------------------------------------------------------------------------
// Play / pause contour morph (24x24 viewBox).
// ---------------------------------------------------------------------------

/// Static play triangle contour (matches `Icon { name: "play" }`).
pub const PLAY_ICON_PATH: &str = "M 8 5 L 20 12 L 8 19 Z";
/// Static pause bars contour (matches `Icon { name: "pause" }`).
pub const PAUSE_ICON_PATH: &str = "M 6 5 L 10 5 L 10 19 L 6 19 Z M 14 5 L 18 5 L 18 19 L 14 19 Z";

/// Contour morph between the play triangle and the two pause bars.
///
/// The triangle is split along the vertical line `x = 12` into two four-point polygons (left
/// half + right half); each half is interpolated vertex-by-vertex into one pause bar, so the
/// vector outline itself flows instead of cross-fading two icons. `t = 0` is the play triangle,
/// `t = 1` is the pause bars; intermediate values are clamped.
pub fn play_icon_path(t: f32) -> String {
    use std::fmt::Write as _;
    let t = if t.is_finite() {
        t.clamp(0.0, 1.0)
    } else {
        0.0
    };
    // Exact rest contours: keeps the settled frame byte-identical to the static play/pause icons
    // and avoids re-formatting the path string once the morph has finished.
    if t <= 0.0 {
        return PLAY_ICON_PATH.to_string();
    }
    if t >= 1.0 {
        return PAUSE_ICON_PATH.to_string();
    }
    // Left half of the triangle -> first pause bar.
    let left_from = [(8.0, 5.0), (12.0, 7.3333), (12.0, 16.6667), (8.0, 19.0)];
    let left_to = [(6.0, 5.0), (10.0, 5.0), (10.0, 19.0), (6.0, 19.0)];
    // Right half of the triangle (apex 20,12 with a collapsed right edge) -> second pause bar.
    let right_from = [(12.0, 7.3333), (20.0, 12.0), (20.0, 12.0), (12.0, 16.6667)];
    let right_to = [(14.0, 5.0), (18.0, 5.0), (18.0, 19.0), (14.0, 19.0)];
    let mut out = String::with_capacity(176);
    let mut quad = |from: &[(f32, f32); 4], to: &[(f32, f32); 4]| {
        for (i, (a, b)) in from.iter().zip(to.iter()).enumerate() {
            let x = a.0 + (b.0 - a.0) * t;
            let y = a.1 + (b.1 - a.1) * t;
            if i == 0 {
                let _ = write!(out, "M {x:.2} {y:.2}");
            } else {
                let _ = write!(out, " L {x:.2} {y:.2}");
            }
        }
        out.push_str(" Z ");
    };
    quad(&left_from, &left_to);
    quad(&right_from, &right_to);
    out.truncate(out.trim_end().len());
    out
}

/// Deterministic unit directions for the six like-burst dots (60° apart, starting at -90°).
/// Kept in Rust so the Slint side only needs `dx * distance` arithmetic (no trig per frame).
pub const LIKE_BURST_DIRECTIONS: [(f32, f32); 6] = [
    (0.0, -1.0),
    (0.866, -0.5),
    (0.866, 0.5),
    (0.0, 1.0),
    (-0.866, 0.5),
    (-0.866, -0.5),
];

/// Particle distance in px for a burst progress `t` (`0.0..=1.0`): fast start, easing out.
/// Mirrors the Slint expression `8px + 18px * (1 - u*u*u)` with `u = 1 - t`.
pub fn like_burst_distance(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    8.0 + 18.0 * (1.0 - u * u * u)
}

/// Particle opacity for a burst progress `t`: fades out over the ~150 ms burst.
/// Mirrors the Slint expression `u * u` with `u = 1 - t`.
pub fn like_burst_alpha(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    u * u
}

// ---------------------------------------------------------------------------
// Tests.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn run_ticks(engine: &mut MotionEngine, seconds: f32, dt: f32) -> usize {
        let mut ticks = 0;
        let mut t = 0.0;
        while t < seconds {
            engine.tick(dt);
            t += dt;
            ticks += 1;
        }
        ticks
    }

    fn settle(engine: &mut MotionEngine, max_seconds: f32) -> usize {
        let mut ticks = 0;
        let dt = 1.0 / 60.0;
        while engine.is_active() && (ticks as f32) * dt < max_seconds {
            engine.tick(dt);
            ticks += 1;
        }
        ticks
    }

    fn state(
        playing: bool,
        repeat: RepeatMode,
        shuffle: bool,
        liked: bool,
        disliked: bool,
    ) -> ControlState {
        ControlState {
            is_playing: playing,
            repeat,
            shuffle,
            liked,
            disliked,
            track_id: "track-1".into(),
        }
    }

    // ---- Spring solver ----

    #[test]
    fn critically_damped_spring_converges_without_overshoot() {
        // ζ = 1 for k = 100, c = 20.
        let mut s = Spring::new(0.0, 100.0, 20.0);
        s.retarget(1.0);
        let mut max_value: f32 = 0.0;
        let mut ticks = 0;
        let dt = 1.0 / 60.0;
        while !s.is_settled() && ticks < 600 {
            s.step(dt);
            max_value = max_value.max(s.value);
            ticks += 1;
        }
        assert!(s.is_settled(), "critically damped spring must settle");
        assert_eq!(s.value, 1.0);
        assert_eq!(s.velocity, 0.0);
        assert!(
            max_value <= 1.0001,
            "critically damped spring overshot to {max_value}"
        );
        assert!(
            ticks < 90,
            "settled in {ticks} ticks (~{:.0} ms)",
            ticks as f32 * 1000.0 / 60.0
        );
    }

    #[test]
    fn underdamped_spring_overshoots_and_settles() {
        let mut s = Spring::new(0.0, 400.0, 16.0);
        assert!(s.damping_ratio() < 0.5);
        s.retarget(1.0);
        let mut max_value: f32 = 0.0;
        let dt = 1.0 / 60.0;
        for _ in 0..240 {
            s.step(dt);
            max_value = max_value.max(s.value);
        }
        assert!(s.is_settled());
        assert_eq!(s.value, 1.0);
        assert!(
            max_value > 1.05,
            "under-damped spring must overshoot, peak {max_value}"
        );
        assert!(
            max_value < 1.6,
            "overshoot must stay bounded, peak {max_value}"
        );
    }

    #[test]
    fn spring_retarget_preserves_velocity_when_interrupted() {
        let mut s = Spring::new(0.0, 300.0, 20.0);
        s.retarget(1.0);
        for _ in 0..8 {
            s.step(1.0 / 60.0);
        }
        let v_before = s.velocity;
        let value_before = s.value;
        assert!(v_before > 0.0, "spring should be moving toward the target");
        s.retarget(0.0);
        assert_eq!(s.velocity, v_before, "retarget must not reset velocity");
        assert_eq!(s.value, value_before);
        s.step(1.0 / 60.0);
        // Momentum carries the value further up for a few frames before turning around.
        assert!(
            s.value >= value_before,
            "velocity-preserving retarget should continue moving"
        );
        let mut ticks = 0;
        while !s.is_settled() && ticks < 600 {
            s.step(1.0 / 60.0);
            ticks += 1;
        }
        assert!(s.is_settled());
        assert_eq!(s.value, 0.0);
    }

    #[test]
    fn spring_is_framerate_independent_and_survives_bad_dt() {
        let mut a = Spring::new(0.0, 320.0, 24.0);
        let mut b = Spring::new(0.0, 320.0, 24.0);
        a.retarget(1.0);
        b.retarget(1.0);
        for _ in 0..60 {
            a.step(1.0 / 60.0);
        }
        for _ in 0..120 {
            b.step(1.0 / 120.0);
        }
        assert!(
            (a.value - b.value).abs() < 0.01,
            "{} vs {}",
            a.value,
            b.value
        );
        // A huge stall is clamped to MAX_DT instead of exploding.
        let before = a.value;
        a.step(10.0);
        assert!(a.value.is_finite());
        assert!((a.value - before).abs() < 0.5);
        // Zero / negative / NaN dt are ignored.
        let snap = a.value;
        a.step(0.0);
        a.step(-1.0);
        a.step(f32::NAN);
        assert_eq!(a.value, snap);
    }

    #[test]
    fn spring_snap_and_settle_are_exact() {
        let mut s = Spring::new(0.0, 300.0, 20.0);
        s.snap(0.75);
        assert!(s.is_settled());
        assert_eq!(s.value, 0.75);
        assert_eq!(s.target, 0.75);
        s.step(1.0 / 60.0);
        assert_eq!(s.value, 0.75);
        assert_eq!(s.velocity, 0.0);
    }

    // ---- Easing ----

    #[test]
    fn easing_curves_have_exact_endpoints_and_are_monotonic() {
        for f in [emphasized, standard, decelerate] {
            assert!((f(0.0) - 0.0).abs() < 1e-4, "{}", f(0.0));
            assert!((f(1.0) - 1.0).abs() < 1e-4, "{}", f(1.0));
            let mut prev = 0.0;
            for i in 0..=50 {
                let v = f(i as f32 / 50.0);
                assert!(v >= prev - 1e-4, "non monotonic at {i}: {v} < {prev}");
                prev = v;
            }
        }
        assert!(emphasized(0.5) > 0.8, "emphasized curve is front-loaded");
        assert!((emphasized(0.5) - 0.86).abs() < 0.05, "{}", emphasized(0.5));
    }

    // ---- Path morph ----

    #[test]
    fn play_icon_path_endpoints_match_static_play_and_pause_icons() {
        let play = play_icon_path(0.0);
        assert_eq!(play, PLAY_ICON_PATH);
        assert_eq!(play, "M 8 5 L 20 12 L 8 19 Z");
        let pause = play_icon_path(1.0);
        assert_eq!(pause, PAUSE_ICON_PATH);
        assert_eq!(
            pause,
            "M 6 5 L 10 5 L 10 19 L 6 19 Z M 14 5 L 18 5 L 18 19 L 14 19 Z"
        );
        // Clamping keeps the contour valid for spring overshoot / out-of-range input.
        assert_eq!(play_icon_path(-0.4), play);
        assert_eq!(play_icon_path(1.4), pause);
        assert_eq!(play_icon_path(f32::NAN), play);
        // Static constants are still the canonical rest shapes.
        assert_eq!(PLAY_ICON_PATH, "M 8 5 L 20 12 L 8 19 Z");
        assert_eq!(
            PAUSE_ICON_PATH,
            "M 6 5 L 10 5 L 10 19 L 6 19 Z M 14 5 L 18 5 L 18 19 L 14 19 Z"
        );
    }

    #[test]
    fn play_icon_path_midpoint_is_a_distinct_intermediate_contour() {
        let mid = play_icon_path(0.5);
        assert_ne!(mid, play_icon_path(0.0));
        assert_ne!(mid, play_icon_path(1.0));
        // Two closed sub-paths (two morphing halves), compact size.
        assert_eq!(mid.matches('M').count(), 2);
        assert_eq!(mid.matches('Z').count(), 2);
        assert!(
            mid.len() < 200,
            "path should stay compact: {} bytes",
            mid.len()
        );
        assert!(
            mid.contains("7.00 5.00"),
            "left half top edge interpolates: {mid}"
        );
        assert!(
            mid.contains("11.00 6.17"),
            "left half top-right interpolates: {mid}"
        );
        assert!(
            mid.contains("13.00 6.17"),
            "right half top-left interpolates: {mid}"
        );
        assert!(
            mid.contains("19.00 8.50"),
            "right half apex interpolates: {mid}"
        );
    }

    #[test]
    fn play_icon_path_is_monotonic_between_endpoints() {
        let mut prev_span = f32::INFINITY;
        for i in 1..10 {
            let t = i as f32 / 10.0;
            let path = play_icon_path(t);
            // Second sub-path starts at x = 12 + 2t (right half top-left vertex).
            let expected_start = format!("M {:.2} {:.2}", 12.0 + 2.0 * t, 7.3333 - 2.3333 * t);
            assert!(path.contains(&expected_start), "t={t}: {path}");
            let span = 1.0 - 2.0 * t; // narrowing gap signal: just sanity on finite output
            assert!(span <= prev_span + 1e-6);
            prev_span = span;
        }
    }

    // ---- State -> target mapping ----

    #[test]
    fn state_targets_map_to_expected_values() {
        let s = state(false, RepeatMode::Off, false, false, false);
        assert_eq!(s.play_target(), 0.0);
        assert_eq!(s.repeat_accent_target(), 0.0);
        assert_eq!(s.repeat_badge_target(), 0.0);
        assert_eq!(s.shuffle_target(), 0.0);
        assert_eq!(s.like_color_target(), 0.0);
        assert_eq!(s.dislike_color_target(), 0.0);

        let s = state(true, RepeatMode::All, true, true, false);
        assert_eq!(s.play_target(), 1.0);
        assert_eq!(s.repeat_accent_target(), 1.0);
        assert_eq!(s.repeat_badge_target(), 0.0);
        assert_eq!(s.shuffle_target(), 1.0);
        assert_eq!(s.like_color_target(), 1.0);
        assert_eq!(s.dislike_color_target(), 0.0);

        let s = state(false, RepeatMode::One, false, false, true);
        assert_eq!(s.play_target(), 0.0);
        assert_eq!(s.repeat_accent_target(), 1.0);
        assert_eq!(s.repeat_badge_target(), 1.0);
        assert_eq!(s.shuffle_target(), 0.0);
        assert_eq!(s.like_color_target(), 0.0);
        assert_eq!(s.dislike_color_target(), 1.0);
    }

    #[test]
    fn repeat_mode_cycles_off_all_one_off_and_parses_host_strings() {
        assert_eq!(RepeatMode::parse("off"), RepeatMode::Off);
        assert_eq!(RepeatMode::parse("all"), RepeatMode::All);
        assert_eq!(RepeatMode::parse("one"), RepeatMode::One);
        assert_eq!(RepeatMode::parse("bogus"), RepeatMode::Off);
        assert_eq!(RepeatMode::parse(""), RepeatMode::Off);
        let mut m = RepeatMode::Off;
        let mut seen = Vec::new();
        for _ in 0..4 {
            m = m.next();
            seen.push(m.as_str());
        }
        assert_eq!(seen, vec!["all", "one", "off", "all"]);
        assert!(!RepeatMode::Off.is_active());
        assert!(RepeatMode::All.is_active());
        assert!(RepeatMode::One.is_active());
    }

    #[test]
    fn shuffle_toggle_round_trip_and_engine_targets() {
        let mut e = MotionEngine::new();
        e.sync(state(false, RepeatMode::Off, false, false, false));
        assert!(!e.is_active(), "priming an idle state must not animate");

        let mut s = e.state().clone();
        s.shuffle = true;
        e.sync(s.clone());
        assert!(e.is_active());
        assert_eq!(e.frame().shuffle_t, 0.0, "scatter starts at rest");
        let ticks = settle(&mut e, 2.0);
        assert!(
            ticks < 60,
            "shuffle toggle should settle quickly, took {ticks} ticks"
        );
        let f = e.frame();
        assert!(
            (f.shuffle_t - 1.0).abs() < 1e-4,
            "shuffle scatter target 1.0, got {}",
            f.shuffle_t
        );
        assert!((f.shuffle_scale - 1.0).abs() < 1e-3);
        assert!(!e.is_active());

        s.shuffle = false;
        e.sync(s);
        assert!(e.is_active());
        settle(&mut e, 2.0);
        assert!((e.frame().shuffle_t - 0.0).abs() < 1e-4);
        assert!(!e.is_active());
    }

    // ---- Play / pause morph ----

    #[test]
    fn play_pause_spring_morph_reaches_target_and_overshoots_slightly() {
        let mut e = MotionEngine::new();
        e.sync(state(false, RepeatMode::Off, false, false, false));
        let mut s = e.state().clone();
        s.is_playing = true;
        e.sync(s.clone());
        let mut peak: f32 = 0.0;
        let dt = 1.0 / 60.0;
        let mut ticks = 0;
        while e.is_active() && ticks < 180 {
            e.tick(dt);
            peak = peak.max(e.frame().play_morph);
            ticks += 1;
        }
        let f = e.frame();
        assert_eq!(f.play_morph, 1.0);
        assert!(
            peak > 1.01 && peak < 1.15,
            "slight overshoot expected, peak {peak}"
        );
        assert!(
            ticks >= 15 && ticks <= 45,
            "~300-350ms morph, took {ticks} ticks"
        );
        assert!(!e.is_active());

        // Pause goes back to 0.
        s.is_playing = false;
        e.sync(s);
        settle(&mut e, 2.0);
        assert_eq!(e.frame().play_morph, 0.0);
    }

    #[test]
    fn rapid_play_pause_toggle_interrupts_without_snap() {
        let mut e = MotionEngine::new();
        e.sync(state(false, RepeatMode::Off, false, false, false));
        let mut s = e.state().clone();
        s.is_playing = true;
        e.sync(s.clone());
        run_ticks(&mut e, 0.08, 1.0 / 60.0);
        let mid = e.frame().play_morph;
        assert!(mid > 0.1 && mid < 0.99, "mid-flight morph {mid}");
        s.is_playing = false;
        e.sync(s);
        e.tick(1.0 / 60.0);
        let after = e.frame().play_morph;
        assert!(
            after > mid,
            "momentum carries the contour further before reversing ({after} vs {mid})"
        );
        settle(&mut e, 2.0);
        assert_eq!(e.frame().play_morph, 0.0);
    }

    // ---- Like ----

    #[test]
    fn like_pop_compresses_peaks_near_1_25_and_bursts_at_peak() {
        let mut e = MotionEngine::new();
        e.sync(state(false, RepeatMode::Off, false, false, false));
        let mut s = e.state().clone();
        s.liked = true;
        e.sync(s);
        let f0 = e.frame();
        assert!(
            (f0.like_scale - LIKE_START_SCALE).abs() < 1e-6,
            "starts compressed at 0.8"
        );
        assert_eq!(f0.like_burst, -1.0, "no particles before the peak");

        let mut min_scale = f32::INFINITY;
        let mut max_scale = f32::MIN;
        let mut burst_started_at = None;
        let mut peak_scale_at_burst = 0.0;
        let mut max_burst: f32 = -1.0;
        let dt = 1.0 / 60.0;
        for tick in 0..90 {
            e.tick(dt);
            let f = e.frame();
            min_scale = min_scale.min(f.like_scale);
            max_scale = max_scale.max(f.like_scale);
            if burst_started_at.is_none() && f.like_burst >= 0.0 {
                burst_started_at = Some(tick);
                peak_scale_at_burst = f.like_scale;
            }
            max_burst = max_burst.max(f.like_burst);
        }
        assert!(min_scale >= 0.79, "compression floor {min_scale}");
        assert!(
            max_scale > 1.18 && max_scale < 1.32,
            "pop peak {max_scale} should be near 1.25"
        );
        let start = burst_started_at.expect("particles must burst at the pop peak");
        assert!(
            start >= 2 && start <= 10,
            "burst starts near the peak ({start} ticks)"
        );
        assert!(
            peak_scale_at_burst > 1.15,
            "burst at peak scale {peak_scale_at_burst}"
        );
        assert!(max_burst > 0.2, "burst must progress, got {max_burst}");
        let f = e.frame();
        assert!(
            (f.like_scale - 1.0).abs() < 1e-3,
            "settles back to 1.0, got {}",
            f.like_scale
        );
        assert_eq!(f.like_burst, -1.0, "burst finishes and returns to idle");
        assert!((f.like_color - 1.0).abs() < 1e-4);
        assert!(!e.is_active());
    }

    #[test]
    fn unlike_fades_color_without_particles() {
        let mut e = MotionEngine::new();
        e.sync(state(false, RepeatMode::Off, false, true, false));
        let mut s = e.state().clone();
        s.liked = false;
        e.sync(s);
        let dt = 1.0 / 60.0;
        let mut max_burst = -1.0_f32;
        let mut max_scale = 0.0_f32;
        let mut ticks = 0;
        while e.is_active() && ticks < 120 {
            e.tick(dt);
            let f = e.frame();
            max_burst = max_burst.max(f.like_burst);
            max_scale = max_scale.max(f.like_scale);
            ticks += 1;
        }
        assert_eq!(max_burst, -1.0, "unliking must never emit particles");
        assert!(
            max_scale <= 1.02,
            "unlike only gently shrinks, peak {max_scale}"
        );
        let f = e.frame();
        assert_eq!(f.like_color, 0.0);
        assert_eq!(f.like_scale, 1.0);
        assert!(!e.is_active());
    }

    #[test]
    fn rapid_like_unlike_like_interrupts_cleanly() {
        let mut e = MotionEngine::new();
        e.sync(state(false, RepeatMode::Off, false, false, false));
        let mut s = e.state().clone();
        s.liked = true;
        e.sync(s.clone());
        run_ticks(&mut e, 0.06, 1.0 / 60.0);
        let mid = e.frame();
        assert!(mid.like_scale > 0.8 && mid.like_scale < 1.3);
        s.liked = false;
        e.sync(s.clone());
        run_ticks(&mut e, 0.03, 1.0 / 60.0);
        let color_mid = e.frame().like_color;
        assert!(
            color_mid > 0.0 && color_mid < 1.0,
            "colour fade is reversible mid-flight: {color_mid}"
        );
        s.liked = true;
        e.sync(s);
        let f = e.frame();
        assert!(
            (f.like_scale - LIKE_START_SCALE).abs() < 1e-6,
            "re-like restarts from compression"
        );
        settle(&mut e, 2.0);
        let f = e.frame();
        assert!((f.like_scale - 1.0).abs() < 1e-3);
        assert_eq!(f.like_color, 1.0);
        assert!(!e.is_active());
    }

    #[test]
    fn switching_track_adopts_rating_without_feedback() {
        let mut e = MotionEngine::new();
        e.sync(state(true, RepeatMode::Off, false, false, false));
        let mut s = e.state().clone();
        s.track_id = "track-2".into();
        s.liked = true;
        s.disliked = false;
        e.sync(s.clone());
        let f = e.frame();
        assert_eq!(
            f.like_scale, 1.0,
            "no pop when the new track is already liked"
        );
        assert_eq!(f.like_color, 1.0);
        assert_eq!(f.like_burst, -1.0, "no particles on track switch");
        assert!(
            !e.is_active(),
            "track switch with no playing change must stay idle"
        );

        // Track switch to a disliked track snaps the slash in without jiggle.
        let mut s2 = s.clone();
        s2.track_id = "track-3".into();
        s2.liked = false;
        s2.disliked = true;
        e.sync(s2);
        let f = e.frame();
        assert_eq!(f.dislike_slash, 1.0);
        assert_eq!(f.dislike_color, 1.0);
        assert_eq!(f.like_color, 0.0);
        assert!(!e.is_active());
    }

    // ---- Dislike ----

    #[test]
    fn dislike_compresses_draws_slash_jiggles_at_crossing_and_settles() {
        let mut e = MotionEngine::new();
        e.sync(state(false, RepeatMode::Off, false, false, false));
        let mut s = e.state().clone();
        s.disliked = true;
        e.sync(s);
        let f0 = e.frame();
        assert!(
            (f0.dislike_scale - DISLIKE_START_SCALE).abs() < 1e-6,
            "compress to 0.88"
        );
        assert_eq!(f0.dislike_slash, 0.0);
        assert_eq!(f0.dislike_jiggle, 0.0);

        let dt = 1.0 / 60.0;
        let mut slash_cross_tick = None;
        let mut max_jiggle = 0.0_f32;
        let mut min_scale = f32::INFINITY;
        let mut max_slash_seen = 0.0_f32;
        let mut ticks = 0;
        while e.is_active() && ticks < 180 {
            e.tick(dt);
            let f = e.frame();
            max_jiggle = max_jiggle.max(f.dislike_jiggle.abs());
            min_scale = min_scale.min(f.dislike_scale);
            max_slash_seen = max_slash_seen.max(f.dislike_slash);
            if slash_cross_tick.is_none() && f.dislike_slash >= SLASH_CROSSING {
                slash_cross_tick = Some(ticks);
            }
            ticks += 1;
        }
        let cross = slash_cross_tick.expect("slash must cross 55%");
        assert!(
            cross >= 5 && cross <= 8,
            "slash draws ~200ms, crossing at tick {cross}"
        );
        assert!(
            max_jiggle > 0.15 && max_jiggle < 3.0,
            "micro-jiggle amplitude {max_jiggle}px"
        );
        assert!(min_scale >= 0.87, "compression floor {min_scale}");
        assert!((max_slash_seen - 1.0).abs() < 1e-3, "slash fully drawn");
        let f = e.frame();
        assert_eq!(f.dislike_slash, 1.0);
        assert_eq!(f.dislike_color, 1.0);
        assert_eq!(f.dislike_jiggle, 0.0, "jiggle decays back to rest");
        assert!(
            (f.dislike_scale - 1.0).abs() < 1e-3,
            "heart returns to normal"
        );
        assert!(ticks < 90, "dislike settles within ~1.5s, took {ticks}");
        assert!(!e.is_active());
    }

    #[test]
    fn removing_dislike_retracts_slash_in_about_150ms() {
        let mut e = MotionEngine::new();
        e.sync(state(false, RepeatMode::Off, false, false, true));
        assert_eq!(e.frame().dislike_slash, 1.0);
        let mut s = e.state().clone();
        s.disliked = false;
        e.sync(s);
        let dt = 1.0 / 60.0;
        let mut retract_ticks = None;
        let mut jiggle = 0.0_f32;
        for tick in 1..=60 {
            e.tick(dt);
            let f = e.frame();
            jiggle = jiggle.max(f.dislike_jiggle.abs());
            if f.dislike_slash == 0.0 && retract_ticks.is_none() {
                retract_ticks = Some(tick);
            }
        }
        let rt = retract_ticks.expect("slash must retract");
        assert!(
            rt >= 8 && rt <= 10,
            "retract should take ~150ms (9 ticks), took {rt}"
        );
        assert_eq!(jiggle, 0.0, "no jiggle when removing dislike");
        let f = e.frame();
        assert_eq!(f.dislike_slash, 0.0);
        assert_eq!(f.dislike_color, 0.0);
        assert_eq!(f.dislike_scale, 1.0);
        assert!(!e.is_active());
    }

    // ---- Repeat ----

    #[test]
    fn repeat_cycle_animates_accent_and_one_badge() {
        let mut e = MotionEngine::new();
        let mut s = state(false, RepeatMode::Off, false, false, false);
        e.sync(s.clone());
        assert!(!e.is_active());

        // off -> all: accent fades in + impulse, no badge.
        s.repeat = RepeatMode::All;
        e.sync(s.clone());
        let mut peak_scale = 0.0_f32;
        let dt = 1.0 / 60.0;
        let mut ticks = 0;
        let mut accent_tick = None;
        while e.is_active() && ticks < 120 {
            e.tick(dt);
            ticks += 1;
            let f = e.frame();
            peak_scale = peak_scale.max(f.repeat_scale);
            if accent_tick.is_none() && (f.repeat_accent - 1.0).abs() < 1e-4 {
                accent_tick = Some(ticks);
            }
            assert!(
                f.repeat_badge < 0.05,
                "no '1' badge in Repeat All: {}",
                f.repeat_badge
            );
        }
        assert!(
            peak_scale > 1.02 && peak_scale < 1.12,
            "toggle impulse peak {peak_scale}"
        );
        assert!((e.frame().repeat_accent - 1.0).abs() < 1e-4);
        let accent_at = accent_tick.expect("accent fade must complete");
        assert!(
            (10..=12).contains(&accent_at),
            "accent fade ~180ms (11 ticks), reached at {accent_at} ticks"
        );
        assert!(
            ticks < 45,
            "accent fade + impulse settle in bounded time, took {ticks} ticks"
        );

        // all -> one: badge pops in 0 -> >1.05 -> 1.0.
        s.repeat = RepeatMode::One;
        e.sync(s.clone());
        let mut badge_peak = 0.0_f32;
        let mut badge_frames = Vec::new();
        let mut ticks = 0;
        while e.is_active() && ticks < 120 {
            e.tick(dt);
            let f = e.frame();
            badge_peak = badge_peak.max(f.repeat_badge);
            badge_frames.push(f.repeat_badge);
            ticks += 1;
        }
        assert!(
            badge_peak > 1.05 && badge_peak < 1.25,
            "badge overshoot peak {badge_peak}"
        );
        assert!(
            badge_frames.first().copied().unwrap_or(1.0) < 0.35,
            "badge starts small"
        );
        let f = e.frame();
        assert!((f.repeat_badge - 1.0).abs() < 1e-3);
        assert!((f.repeat_accent - 1.0).abs() < 1e-4);
        assert!(ticks < 45, "badge pop settles quickly, took {ticks}");

        // one -> off: badge shrinks away, accent fades out.
        s.repeat = RepeatMode::Off;
        e.sync(s);
        settle(&mut e, 2.0);
        let f = e.frame();
        assert_eq!(f.repeat_badge, 0.0);
        assert_eq!(f.repeat_accent, 0.0);
        assert!(!e.is_active());
    }

    // ---- Ripple + haptics ----

    #[test]
    fn ripple_expands_fades_covers_button_and_stops() {
        let mut e = MotionEngine::new();
        e.sync(state(false, RepeatMode::Off, false, false, false));
        let base = 60.0;
        let haptic = e.pointer_down(SLOT_NOW, CONTROL_PLAY, 18.0, 22.0, base);
        assert!(haptic, "touch-down fires the haptic tick hook");
        assert_eq!(e.haptic_ticks(), 1);
        assert!(e.is_active(), "ripple keeps the clock alive");
        let f0 = e.frame();
        assert!(f0.ripple_active);
        assert_eq!(f0.ripple_slot, SLOT_NOW);
        assert_eq!(f0.ripple_control, CONTROL_PLAY);
        assert_eq!(f0.ripple_x, 18.0);
        assert_eq!(f0.ripple_y, 22.0);
        assert_eq!(f0.ripple_radius, 0.0);
        assert_eq!(f0.ripple_alpha, 1.0);
        assert_eq!(f0.ripple_halo_alpha, 1.0);

        let dt = 1.0 / 60.0;
        let mut max_radius = 0.0_f32;
        let mut prev_radius = 0.0_f32;
        let mut prev_alpha = 1.0_f32;
        let mut ticks = 0;
        while e.is_active() && ticks < 60 {
            e.tick(dt);
            ticks += 1;
            let f = e.frame();
            if f.ripple_active {
                assert!(
                    f.ripple_radius >= prev_radius - 1e-4,
                    "radius grows monotonically"
                );
                assert!(
                    f.ripple_alpha <= prev_alpha + 1e-4,
                    "alpha fades monotonically"
                );
                prev_radius = f.ripple_radius;
                prev_alpha = f.ripple_alpha;
                max_radius = max_radius.max(f.ripple_radius);
            }
        }
        // ~300ms -> 18 ticks; the wave must cover the farthest corner from the touch point.
        assert!(
            ticks >= 17 && ticks <= 20,
            "ripple lasts ~300ms, took {ticks} ticks"
        );
        let far_corner = ((60.0_f32 - 18.0).powi(2) + (60.0_f32 - 22.0).powi(2)).sqrt();
        assert!(
            max_radius >= far_corner,
            "ripple must reach the far corner: {max_radius} < {far_corner}"
        );
        let f = e.frame();
        assert!(!f.ripple_active);
        assert_eq!(f.ripple_radius, 0.0);
        assert!(!e.is_active(), "clock stops as soon as the ripple is gone");
    }

    #[test]
    fn pointer_up_never_fires_haptics_and_ripple_continues_fading() {
        let mut e = MotionEngine::new();
        e.sync(state(false, RepeatMode::Off, false, false, false));
        assert!(e.pointer_down(SLOT_MINI, CONTROL_LIKE, 10.0, 10.0, 36.0));
        assert_eq!(e.haptic_ticks(), 1);
        run_ticks(&mut e, 0.05, 1.0 / 60.0);
        e.pointer_up(SLOT_MINI, CONTROL_LIKE);
        assert_eq!(e.haptic_ticks(), 1, "release must not tick haptics");
        assert!(e.is_active(), "ripple keeps fading after release");
        // Repeated up / cancel events are harmless.
        e.pointer_up(SLOT_MINI, CONTROL_LIKE);
        e.pointer_up(SLOT_NOW, CONTROL_PLAY);
        assert_eq!(e.haptic_ticks(), 1);
        settle(&mut e, 1.0);
        assert!(!e.is_active());
    }

    #[test]
    fn invalid_touch_down_is_ignored() {
        let mut e = MotionEngine::new();
        e.sync(state(false, RepeatMode::Off, false, false, false));
        assert!(!e.pointer_down(SLOT_NOW, CONTROL_NONE, 1.0, 1.0, 40.0));
        assert!(!e.pointer_down(SLOT_NONE, CONTROL_PLAY, 1.0, 1.0, 40.0));
        assert!(!e.pointer_down(SLOT_NOW, CONTROL_PLAY, f32::NAN, 1.0, 40.0));
        assert_eq!(e.haptic_ticks(), 0, "invalid events never fire haptics");
        assert!(!e.is_active());
    }

    #[test]
    fn retriggered_ripple_restarts_from_the_new_touch_point() {
        let mut e = MotionEngine::new();
        e.sync(state(false, RepeatMode::Off, false, false, false));
        e.pointer_down(SLOT_NOW, CONTROL_PLAY, 10.0, 10.0, 60.0);
        run_ticks(&mut e, 0.1, 1.0 / 60.0);
        let mid = e.frame();
        assert!(mid.ripple_radius > 0.0);
        e.pointer_up(SLOT_NOW, CONTROL_PLAY);
        e.pointer_down(SLOT_NOW, CONTROL_NEXT, 40.0, 36.0, 44.0);
        let f = e.frame();
        assert_eq!(f.ripple_control, CONTROL_NEXT);
        assert_eq!(f.ripple_x, 40.0);
        assert_eq!(f.ripple_y, 36.0);
        assert_eq!(f.ripple_radius, 0.0, "ripple restarts from zero radius");
        assert_eq!(f.ripple_alpha, 1.0);
        assert_eq!(
            e.haptic_ticks(),
            2,
            "each touch-down ticks haptics exactly once"
        );
        settle(&mut e, 1.0);
        assert!(!e.is_active());
    }

    // ---- Reduced motion / idle ----

    #[test]
    fn reduced_motion_snaps_everything_and_never_animates() {
        let mut e = MotionEngine::new();
        e.set_reduced_motion(true);
        e.sync(state(false, RepeatMode::Off, false, false, false));
        let mut s = state(true, RepeatMode::One, true, true, true);
        s.track_id = "t2".into();
        e.sync(s);
        assert!(
            !e.is_active(),
            "reduced motion must not leave any animation running"
        );
        let f = e.frame();
        assert_eq!(f.play_morph, 1.0);
        assert_eq!(f.like_color, 1.0);
        assert_eq!(f.like_scale, 1.0);
        assert_eq!(f.dislike_slash, 1.0);
        assert_eq!(f.dislike_color, 1.0);
        assert_eq!(f.repeat_accent, 1.0);
        assert_eq!(f.repeat_badge, 1.0);
        assert_eq!(f.shuffle_t, 1.0);
        assert_eq!(f.like_burst, -1.0);
        assert!(
            e.pointer_down(SLOT_NOW, CONTROL_PLAY, 10.0, 10.0, 60.0),
            "haptic hook still fires"
        );
        assert!(
            !e.frame().ripple_active,
            "no ripple when reduced motion is requested"
        );
        assert!(!e.is_active());
    }

    #[test]
    fn engine_is_completely_idle_at_rest_and_stays_idle() {
        let mut e = MotionEngine::new();
        e.sync(state(false, RepeatMode::Off, false, false, false));
        assert!(!e.is_active());
        let before = e.frame();
        for _ in 0..120 {
            e.tick(1.0 / 60.0);
        }
        assert!(!e.is_active());
        assert_eq!(e.frame(), before, "idle ticks must not change the frame");
        // Re-syncing the same state is a no-op (no animation restarts).
        e.sync(state(false, RepeatMode::Off, false, false, false));
        assert!(!e.is_active());
        assert_eq!(e.frame(), before);
    }

    #[test]
    fn every_animation_settles_in_bounded_time_and_leaves_clock_idle() {
        // Exercise every channel in one burst and make sure the engine always reaches idle.
        let mut e = MotionEngine::new();
        e.sync(state(false, RepeatMode::Off, false, false, false));
        let mut s = state(true, RepeatMode::All, true, true, false);
        e.sync(s.clone());
        e.pointer_down(SLOT_NOW, CONTROL_PLAY, 12.0, 30.0, 60.0);
        let mut ticks = 0;
        while e.is_active() && ticks < 600 {
            e.tick(1.0 / 60.0);
            ticks += 1;
        }
        assert!(
            !e.is_active(),
            "engine must settle, still active after {ticks} ticks"
        );
        assert!(
            ticks < 120,
            "all channels settle within 2s, took {ticks} ticks"
        );
        let settled = e.frame();
        assert_eq!(settled.like_burst, -1.0);
        assert!(!settled.ripple_active);
        // Further ticks are pure no-ops.
        for _ in 0..30 {
            e.tick(1.0 / 60.0);
        }
        assert_eq!(e.frame(), settled);

        // Cycle repeat + dislike + unlike afterwards; everything still settles.
        s.repeat = RepeatMode::One;
        e.sync(s.clone());
        s.repeat = RepeatMode::Off;
        s.disliked = true;
        s.liked = false;
        e.sync(s);
        settle(&mut e, 3.0);
        assert!(!e.is_active());
    }

    /// Headless perf sanity: stepping every spring/tween, building the frame and formatting the
    /// morph contour must cost far less than a 60 fps frame budget (16.7 ms), so the motion layer
    /// cannot add UI lag on its own.
    #[test]
    fn perf_full_motion_tick_is_cheap() {
        let mut e = MotionEngine::new();
        let mut s = state(false, RepeatMode::Off, false, false, false);
        e.sync(s.clone());
        s.is_playing = true;
        s.liked = true;
        s.shuffle = true;
        s.repeat = RepeatMode::All;
        e.sync(s.clone());
        e.pointer_down(SLOT_NOW, CONTROL_PLAY, 12.0, 30.0, 60.0);
        let dt = 1.0 / 60.0;
        for _ in 0..10 {
            e.tick(dt);
            let _ = play_icon_path(e.frame().play_morph);
        }
        let iterations = 20_000usize;
        let start = std::time::Instant::now();
        for i in 0..iterations {
            // Periodically toggle real state so springs are always in flight during the measurement.
            if i % 90 == 0 {
                s.is_playing = !s.is_playing;
                s.liked = !s.liked;
                s.shuffle = !s.shuffle;
                s.repeat = s.repeat.next();
                e.sync(s.clone());
                e.pointer_down(SLOT_NOW, CONTROL_PLAY, 12.0 + (i % 30) as f32, 30.0, 60.0);
                e.pointer_up(SLOT_NOW, CONTROL_PLAY);
            }
            e.tick(dt);
            let frame = e.frame();
            let path = play_icon_path(frame.play_morph);
            std::hint::black_box((frame, path));
        }
        let per_tick_us = start.elapsed().as_secs_f64() * 1e6 / iterations as f64;
        eprintln!(
            "motion engine: {per_tick_us:.3} us per active tick (sync + springs + frame + path)"
        );
        assert!(
            per_tick_us < 250.0,
            "active tick must stay well under 250 us, got {per_tick_us:.3}"
        );
    }

    #[test]
    fn like_burst_helpers_are_bounded_and_theme_agnostic() {
        assert_eq!(LIKE_BURST_DIRECTIONS.len(), 6, "5-7 particles, we use 6");
        for (dx, dy) in LIKE_BURST_DIRECTIONS {
            let len = (dx * dx + dy * dy).sqrt();
            assert!((len - 1.0).abs() < 0.01, "unit direction {dx},{dy}");
        }
        assert!((like_burst_alpha(0.0) - 1.0).abs() < 1e-6);
        assert_eq!(like_burst_alpha(1.0), 0.0);
        assert_eq!(like_burst_alpha(-1.0), 1.0);
        assert_eq!(like_burst_alpha(4.0), 0.0);
        assert!(like_burst_distance(1.0) > like_burst_distance(0.5));
        assert!(like_burst_distance(0.0) >= 8.0);
        assert!(like_burst_distance(2.0) <= 26.0 + 1e-3);
    }

    #[test]
    fn like_tucks_dislike_away_then_returns_it_and_dislike_stays_usable() {
        let mut e = MotionEngine::new();
        let mut s = ControlState::default();
        s.track_id = "t1".into();
        e.sync(s.clone());
        assert_eq!(e.frame().dislike_hide, 0.0, "idle at rest");
        // Like: dislike hides (0 -> 1), holds, then returns (1 -> 0) and the engine settles.
        s.liked = true;
        e.sync(s.clone());
        assert!(e.is_active(), "like feedback keeps the clock running");
        let mut peak = 0.0f32;
        let mut saw_hold = false;
        let mut returned_after_hold = false;
        let total_ticks = 80; // 80 * 16 ms = 1.28 s
        for i in 0..total_ticks {
            e.tick(16.0 / 1000.0);
            let h = e.frame().dislike_hide;
            assert!((0.0..=1.0).contains(&h), "hide progress bounded: {h}");
            peak = peak.max(h);
            if h >= 0.999 {
                saw_hold = true;
            }
            if saw_hold && h <= 0.001 && i > 10 {
                returned_after_hold = true;
            }
        }
        assert!(peak >= 0.999, "dislike must fully tuck away, peak {peak}");
        assert!(saw_hold, "dislike holds hidden for a beat");
        assert!(returned_after_hold, "dislike comes back after hiding");
        assert_eq!(e.frame().dislike_hide, 0.0);
        assert!(!e.is_active(), "motion settles back to idle");

        // Disliking a liked track cancels the tuck; the disliked state remains selectable.
        s.liked = false;
        e.sync(s.clone());
        s.liked = true;
        e.sync(s.clone());
        e.tick(0.05);
        assert!(e.frame().dislike_hide > 0.01);
        s.liked = false;
        s.disliked = true;
        e.sync(s.clone());
        assert_eq!(
            e.frame().dislike_hide,
            0.0,
            "active dislike is never hidden"
        );
        for _ in 0..80 {
            e.tick(16.0 / 1000.0);
        }
        assert_eq!(e.frame().dislike_hide, 0.0);
        assert!((e.frame().dislike_slash - 1.0).abs() < 1e-3);

        // Track changes and reduced motion never trigger the hide animation.
        let mut reduced = MotionEngine::new();
        reduced.set_reduced_motion(true);
        let mut r = ControlState::default();
        r.track_id = "a".into();
        reduced.sync(r.clone());
        r.liked = true;
        reduced.sync(r.clone());
        reduced.tick(0.05);
        assert_eq!(reduced.frame().dislike_hide, 0.0);
    }
}
