//! Host binding for the player-control motion engine.
//!
//! Owns the single shared frame clock (`slint::Timer`, 16 ms) that is started only while
//! [`MotionEngine::is_active`] reports motion and stopped immediately once every spring, tween,
//! burst and ripple has settled. Idle windows therefore receive zero timer ticks and zero
//! property writes from this module.
//!
//! Wiring:
//! * `AppWindow` root `changed` handlers call `MotionInput.state-changed(...)`; the host feeds
//!   that into [`MotionEngine::sync`], so clicks, hotkeys, tray/media keys and sync updates all
//!   drive the same morphs.
//! * Hero controls call `MotionInput.touch-down(slot, control, x, y, size)` on primary pointer
//!   down only. That starts the clipped ripple + halo and invokes the haptic sink exactly once
//!   (touch-down hook). `touch-up` never ticks haptics.
//! * Each tick pushes one [`MotionFrame`] into the `global Motion` of every attached window
//!   (main window + Dynamic Island). Frames are compared with the last pushed frame so settled
//!   frames are never re-sent.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, Timer, TimerMode};

use crate::motion::{play_icon_path, ControlState, MotionEngine, MotionFrame, RepeatMode};
use crate::{AppWindow, IslandWindow, Motion, MotionInput};

/// Frame interval of the shared motion clock (~60 fps).
pub const FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// Haptic event kinds. Only `TouchDown` is ever emitted by this layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HapticKind {
    /// Primary pointer/touch went down on a control.
    TouchDown,
}

/// Pluggable haptic sink. Hardware rumble / controller haptics can implement this later.
pub trait HapticSink {
    fn tick(&mut self, kind: HapticKind);
}

/// Default desktop sink: strictly a no-op. No fake sound, no fake vibration.
#[derive(Default)]
pub struct NoopHaptics;

impl HapticSink for NoopHaptics {
    fn tick(&mut self, _kind: HapticKind) {}
}

enum Target {
    App(slint::Weak<AppWindow>),
    Island(slint::Weak<IslandWindow>),
}

struct HostInner {
    engine: MotionEngine,
    targets: Vec<Target>,
    timer: Timer,
    timer_running: bool,
    last_frame: Option<MotionFrame>,
    last_path: String,
    reduced: bool,
    haptics: Box<dyn HapticSink>,
    ticks: u64,
}

/// Cheap cloneable handle to the shared motion host. Keep one alive for the lifetime of the
/// event loop (e.g. a local in `main`).
#[derive(Clone)]
pub struct MotionHost {
    inner: Rc<RefCell<HostInner>>,
}

/// `AIRA_REDUCED_MOTION=1|true|yes|on` snaps all morphs to their targets and disables ripples.
pub fn reduced_motion_from_env() -> bool {
    std::env::var("AIRA_REDUCED_MOTION")
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn apply_to_global(
    global: &Motion,
    frame: &MotionFrame,
    icon_path: Option<&str>,
    reduced: bool,
    animating: bool,
) {
    global.set_enabled(!reduced);
    global.set_animating(animating);
    global.set_play_morph(frame.play_morph);
    if let Some(path) = icon_path {
        global.set_play_icon_path(path.into());
    }
    global.set_like_scale(frame.like_scale);
    global.set_like_color(frame.like_color);
    global.set_like_burst(frame.like_burst);
    global.set_dislike_scale(frame.dislike_scale);
    global.set_dislike_slash(frame.dislike_slash);
    global.set_dislike_jiggle(frame.dislike_jiggle);
    global.set_dislike_color(frame.dislike_color);
    global.set_dislike_hide(frame.dislike_hide);
    global.set_repeat_accent(frame.repeat_accent);
    global.set_repeat_scale(frame.repeat_scale);
    global.set_repeat_badge(frame.repeat_badge);
    global.set_shuffle_t(frame.shuffle_t);
    global.set_shuffle_scale(frame.shuffle_scale);
    global.set_ripple_active(frame.ripple_active);
    global.set_ripple_slot(frame.ripple_slot);
    global.set_ripple_control(frame.ripple_control);
    global.set_ripple_x(frame.ripple_x);
    global.set_ripple_y(frame.ripple_y);
    global.set_ripple_radius(frame.ripple_radius);
    global.set_ripple_alpha(frame.ripple_alpha);
    global.set_ripple_halo_alpha(frame.ripple_halo_alpha);
    global.set_ripple_halo_grow(frame.ripple_halo_grow);
}

fn push_frame(inner: &mut HostInner, force: bool) {
    let frame = inner.engine.frame();
    let path = play_icon_path(frame.play_morph);
    let path_changed = path != inner.last_path;
    if !force && !path_changed && inner.last_frame == Some(frame) {
        return;
    }
    let icon = if force || path_changed {
        inner.last_path = path.clone();
        Some(path.as_str())
    } else {
        None
    };
    let animating = inner.timer_running;
    let reduced = inner.reduced;
    for target in &inner.targets {
        match target {
            Target::App(weak) => {
                if let Some(ui) = weak.upgrade() {
                    apply_to_global(&ui.global::<Motion>(), &frame, icon, reduced, animating);
                }
            }
            Target::Island(weak) => {
                if let Some(island) = weak.upgrade() {
                    apply_to_global(&island.global::<Motion>(), &frame, icon, reduced, animating);
                }
            }
        }
    }
    inner.last_frame = Some(frame);
}

fn stop_timer(inner: &mut HostInner) {
    if inner.timer_running {
        inner.timer.stop();
        inner.timer_running = false;
        // Publish `animating = false` without re-sending the whole frame.
        for target in &inner.targets {
            match target {
                Target::App(weak) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.global::<Motion>().set_animating(false);
                    }
                }
                Target::Island(weak) => {
                    if let Some(island) = weak.upgrade() {
                        island.global::<Motion>().set_animating(false);
                    }
                }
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
    for target in &inner.targets {
        match target {
            Target::App(weak) => {
                if let Some(ui) = weak.upgrade() {
                    ui.global::<Motion>().set_animating(true);
                }
            }
            Target::Island(weak) => {
                if let Some(island) = weak.upgrade() {
                    island.global::<Motion>().set_animating(true);
                }
            }
        }
    }
}

/// Push the latest frame and make sure the clock runs iff the engine still has work.
fn after_activity(inner: &mut HostInner, rc: &Rc<RefCell<HostInner>>) {
    let active = inner.engine.is_active();
    if active {
        start_timer(inner, rc);
    } else {
        stop_timer(inner);
    }
    push_frame(inner, false);
}

/// One clock tick: a fixed 16 ms step. Slint's repeated timer coalesces under load, so a busy
/// frame delays the animation slightly instead of producing an unstable jump; the engine clamps
/// any step to `MAX_DT` regardless.
fn tick_clock(rc: &Rc<RefCell<HostInner>>) {
    let mut inner = rc.borrow_mut();
    inner.ticks = inner.ticks.saturating_add(1);
    inner.engine.tick(FRAME_INTERVAL.as_secs_f32());
    let active = inner.engine.is_active();
    push_frame(&mut inner, false);
    if !active {
        stop_timer(&mut inner);
    }
}

impl Default for MotionHost {
    fn default() -> Self {
        Self::new()
    }
}

impl MotionHost {
    pub fn new() -> Self {
        let reduced = reduced_motion_from_env();
        let mut engine = MotionEngine::new();
        engine.set_reduced_motion(reduced);
        Self {
            inner: Rc::new(RefCell::new(HostInner {
                engine,
                targets: Vec::new(),
                timer: Timer::default(),
                timer_running: false,
                last_frame: None,
                last_path: String::new(),
                reduced,
                haptics: Box::new(NoopHaptics),
                ticks: 0,
            })),
        }
    }

    /// Replace the haptic sink (desktop default is [`NoopHaptics`]).
    pub fn set_haptics(&self, sink: Box<dyn HapticSink>) {
        self.inner.borrow_mut().haptics = sink;
    }

    /// Attach the main window: registers the `MotionInput` handlers and starts receiving frames.
    pub fn attach_app(&self, ui: &AppWindow) {
        {
            let mut inner = self.inner.borrow_mut();
            inner.targets.push(Target::App(ui.as_weak()));
        }
        let rc = self.inner.clone();
        let input = ui.global::<MotionInput>();
        input.on_touch_down(move |slot, control, x, y, size| {
            let mut inner = rc.borrow_mut();
            let fired = inner.engine.pointer_down(slot, control, x, y, size);
            if fired {
                inner.haptics.tick(HapticKind::TouchDown);
            }
            after_activity(&mut inner, &rc);
        });
        let rc = self.inner.clone();
        input.on_touch_up(move |slot, control| {
            let mut inner = rc.borrow_mut();
            inner.engine.pointer_up(slot, control);
            after_activity(&mut inner, &rc);
        });
        let rc = self.inner.clone();
        input.on_state_changed(
            move |playing, repeat_mode, shuffle, liked, disliked, track_id| {
                let state = ControlState {
                    is_playing: playing,
                    repeat: RepeatMode::parse(repeat_mode.as_str()),
                    shuffle,
                    liked,
                    disliked,
                    track_id: track_id.to_string(),
                };
                let mut inner = rc.borrow_mut();
                inner.engine.sync(state);
                after_activity(&mut inner, &rc);
            },
        );
        let mut inner = self.inner.borrow_mut();
        push_frame(&mut inner, true);
    }

    /// Attach the Dynamic Island window (renders the shared motion frame, sends touch input).
    pub fn attach_island(&self, island: &IslandWindow) {
        {
            let mut inner = self.inner.borrow_mut();
            inner.targets.push(Target::Island(island.as_weak()));
        }
        let rc = self.inner.clone();
        let input = island.global::<MotionInput>();
        input.on_touch_down(move |slot, control, x, y, size| {
            let mut inner = rc.borrow_mut();
            let fired = inner.engine.pointer_down(slot, control, x, y, size);
            if fired {
                inner.haptics.tick(HapticKind::TouchDown);
            }
            after_activity(&mut inner, &rc);
        });
        let rc = self.inner.clone();
        input.on_touch_up(move |slot, control| {
            let mut inner = rc.borrow_mut();
            inner.engine.pointer_up(slot, control);
            after_activity(&mut inner, &rc);
        });
        let mut inner = self.inner.borrow_mut();
        push_frame(&mut inner, true);
    }

    /// True while the shared clock is running.
    pub fn is_animating(&self) -> bool {
        self.inner.borrow().timer_running
    }

    /// Number of clock ticks executed so far (diagnostics / perf tests).
    pub fn tick_count(&self) -> u64 {
        self.inner.borrow().ticks
    }

    /// Number of touch-down haptic hooks emitted so far.
    pub fn haptic_ticks(&self) -> u64 {
        self.inner.borrow().engine.haptic_ticks()
    }

    /// Force a state sync (used by tests; the live app syncs through `MotionInput`).
    pub fn sync_state(&self, state: ControlState) {
        let rc = self.inner.clone();
        let mut inner = rc.borrow_mut();
        inner.engine.sync(state);
        after_activity(&mut inner, &rc);
    }

    /// Simulate a touch-down (tests only; the live app calls `MotionInput.touch-down`).
    pub fn pointer_down(&self, slot: i32, control: i32, x: f32, y: f32, base_size: f32) -> bool {
        let rc = self.inner.clone();
        let mut inner = rc.borrow_mut();
        let fired = inner.engine.pointer_down(slot, control, x, y, base_size);
        if fired {
            inner.haptics.tick(HapticKind::TouchDown);
        }
        after_activity(&mut inner, &rc);
        fired
    }

    /// Simulate a touch-up (tests only).
    pub fn pointer_up(&self, slot: i32, control: i32) {
        let rc = self.inner.clone();
        let mut inner = rc.borrow_mut();
        inner.engine.pointer_up(slot, control);
        after_activity(&mut inner, &rc);
    }

    /// Detach every window and stop the clock (window teardown).
    pub fn stop(&self) {
        let mut inner = self.inner.borrow_mut();
        stop_timer(&mut inner);
        inner.targets.clear();
    }
}

/// Convenience for hosts that only need the environment-driven reduced-motion flag.
pub fn reduced_motion_enabled() -> bool {
    reduced_motion_from_env()
}
