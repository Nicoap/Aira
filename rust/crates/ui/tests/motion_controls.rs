//! Headless render + interaction checks for the Material You player-control motion layer.
//!
//! Uses Slint's testing backend with the Skia software rasterizer (real RGBA pixels) and mock
//! time, so the host's 16 ms motion clock and Slint's native press springs advance
//! deterministically. Run with:
//!
//! `cargo test -p aira-ui --offline --test motion_controls -- --test-threads=1`
//!
//! Set `AIRA_MOTION_SNAPSHOT_DIR` to a directory to export cropped PNG evidence frames of the
//! mini-player control strip for each animated state.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Mutex, Once};
use std::time::Duration;

use aira_ui::motion::{ControlState, RepeatMode, PAUSE_ICON_PATH, PLAY_ICON_PATH};
use aira_ui::motion_host::{HapticKind, HapticSink, MotionHost};
use aira_ui::{AppWindow, Motion, Theme};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{Color, ComponentHandle, LogicalPosition, LogicalSize, Rgba8Pixel};

static INIT: Once = Once::new();
static SERIAL: Mutex<()> = Mutex::new(());

fn init_platform() {
    INIT.call_once(|| {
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

/// Advance mock time in 16 ms frames so both Slint's animation driver (native press springs)
/// and the host motion clock (16 ms repeated timer) tick frame by frame.
fn advance(ms: u64) {
    let mut left = ms;
    while left > 0 {
        let step = left.min(16);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(step));
        left -= step;
    }
}

fn pos(x: f32, y: f32) -> LogicalPosition {
    LogicalPosition::new(x, y)
}

fn pointer_down(ui: &AppWindow, x: f32, y: f32) {
    ui.window().dispatch_event(WindowEvent::PointerMoved {
        position: pos(x, y),
    });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos(x, y),
        button: PointerEventButton::Left,
    });
}

fn pointer_up(ui: &AppWindow, x: f32, y: f32) {
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: pos(x, y),
        button: PointerEventButton::Left,
    });
}

fn click(ui: &AppWindow, x: f32, y: f32) {
    pointer_down(ui, x, y);
    advance(32);
    pointer_up(ui, x, y);
    advance(16);
}

struct Shot {
    w: u32,
    h: u32,
    px: Vec<Rgba8Pixel>,
}

impl Shot {
    fn at(&self, x: i32, y: i32) -> Rgba8Pixel {
        let x = x.clamp(0, self.w as i32 - 1) as usize;
        let y = y.clamp(0, self.h as i32 - 1) as usize;
        self.px[y * self.w as usize + x]
    }
    fn crop(&self, x0: u32, y0: u32, w: u32, h: u32) -> Vec<Rgba8Pixel> {
        let mut out = Vec::with_capacity((w * h) as usize);
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                out.push(self.at(x as i32, y as i32));
            }
        }
        out
    }
}

fn shot(ui: &AppWindow) -> Shot {
    let snap = ui.window().take_snapshot().expect("snapshot");
    Shot {
        w: snap.width(),
        h: snap.height(),
        px: snap.as_slice().to_vec(),
    }
}

fn close(px: Rgba8Pixel, rgb: (u8, u8, u8), tol: i32) -> bool {
    (px.r as i32 - rgb.0 as i32).abs() <= tol
        && (px.g as i32 - rgb.1 as i32).abs() <= tol
        && (px.b as i32 - rgb.2 as i32).abs() <= tol
        && px.a >= 200
}

fn rgb(c: Color) -> (u8, u8, u8) {
    (c.red(), c.green(), c.blue())
}

/// Bounding box of pixels close to `rgb` inside the inclusive-exclusive region.
fn bbox(
    s: &Shot,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    color: (u8, u8, u8),
    tol: i32,
) -> Option<(i32, i32, i32, i32)> {
    let mut bb: Option<(i32, i32, i32, i32)> = None;
    for y in y0.max(0)..y1.min(s.h as i32) {
        for x in x0.max(0)..x1.min(s.w as i32) {
            if close(s.at(x, y), color, tol) {
                bb = Some(match bb {
                    None => (x, y, x, y),
                    Some((ax, ay, bx, by)) => (ax.min(x), ay.min(y), bx.max(x), by.max(y)),
                });
            }
        }
    }
    bb
}

fn diff_pixels(a: &Shot, b: &Shot, x0: i32, y0: i32, x1: i32, y1: i32) -> usize {
    let mut n = 0;
    for y in y0.max(0)..y1.min(a.h as i32) {
        for x in x0.max(0)..x1.min(a.w as i32) {
            let p = a.at(x, y);
            let q = b.at(x, y);
            if (p.r as i32 - q.r as i32).abs()
                + (p.g as i32 - q.g as i32).abs()
                + (p.b as i32 - q.b as i32).abs()
                > 12
            {
                n += 1;
            }
        }
    }
    n
}

fn save_evidence(name: &str, s: &Shot, x0: u32, y0: u32, w: u32, h: u32) {
    let Ok(dir) = std::env::var("AIRA_MOTION_SNAPSHOT_DIR") else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let path = format!("{dir}/{name}.png");
    let crop = s.crop(x0, y0, w, h);
    write_png(&path, w, h, &crop).expect("write evidence png");
}

#[derive(Default)]
struct RecordingHaptics {
    events: Rc<std::cell::RefCell<Vec<HapticKind>>>,
}

impl HapticSink for RecordingHaptics {
    fn tick(&mut self, kind: HapticKind) {
        self.events.borrow_mut().push(kind);
    }
}

struct Harness {
    ui: AppWindow,
    host: MotionHost,
    haptics: Rc<std::cell::RefCell<Vec<HapticKind>>>,
    prev_clicks: Rc<Cell<u32>>,
    next_clicks: Rc<Cell<u32>>,
}

fn new_harness() -> Harness {
    std::env::remove_var("AIRA_REDUCED_MOTION");
    let ui = AppWindow::new().expect("create AppWindow");
    ui.window().set_size(LogicalSize::new(1280.0, 780.0));
    ui.set_active_page("home".into());
    ui.set_now_title("Motion Test".into());
    ui.set_now_subtitle("Aira".into());
    ui.set_now_artist("Aira".into());
    ui.set_now_track_id("motion-track-1".into());
    ui.set_now_visible(true);

    let host = MotionHost::new();
    let haptics = Rc::new(std::cell::RefCell::new(Vec::new()));
    host.set_haptics(Box::new(RecordingHaptics {
        events: haptics.clone(),
    }));
    host.attach_app(&ui);

    // Minimal host callbacks mirroring main.rs state transitions.
    {
        let weak = ui.as_weak();
        ui.on_toggle_play(move || {
            if let Some(ui) = weak.upgrade() {
                let next = !ui.get_is_playing();
                ui.set_is_playing(next);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_toggle_like(move || {
            if let Some(ui) = weak.upgrade() {
                let next = !ui.get_liked();
                ui.set_liked(next);
                if next {
                    ui.set_disliked(false);
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_toggle_dislike(move || {
            if let Some(ui) = weak.upgrade() {
                let next = !ui.get_disliked();
                ui.set_disliked(next);
                if next {
                    ui.set_liked(false);
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_toggle_shuffle(move || {
            if let Some(ui) = weak.upgrade() {
                let next = !ui.get_shuffle_on();
                ui.set_shuffle_on(next);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_cycle_repeat(move || {
            if let Some(ui) = weak.upgrade() {
                let next = match ui.get_repeat_mode().as_str() {
                    "off" => "all",
                    "all" => "one",
                    _ => "off",
                };
                ui.set_repeat_mode(next.into());
            }
        });
    }
    let prev_clicks = Rc::new(Cell::new(0));
    let next_clicks = Rc::new(Cell::new(0));
    {
        let c = prev_clicks.clone();
        ui.on_prev_track(move || c.set(c.get() + 1));
    }
    {
        let c = next_clicks.clone();
        ui.on_next_track(move || c.set(c.get() + 1));
    }

    ui.show().expect("show window");
    advance(32);
    Harness {
        ui,
        host,
        haptics,
        prev_clicks,
        next_clicks,
    }
}

/// Locate the mini-player play button by its accent-filled circle and return its bounding box
/// and centre.
fn locate_play(ui: &AppWindow, accent: Color) -> (i32, i32, i32, i32) {
    let s = shot(ui);
    let w = s.w as i32;
    let h = s.h as i32;
    let bb = bbox(&s, w / 2 - 27, h - 84, w / 2 + 27, h, rgb(accent), 26)
        .expect("accent play button must be visible in the mini-player transport row");
    bb
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

fn play_pause_press_expands_pushes_neighbours_morphs_shape_and_contour() {
    let h = new_harness();
    let ui = &h.ui;
    let accent = ui.global::<Theme>().get_primary();
    let accent_rgb = rgb(accent);
    let w = 1280i32;
    let bar_y = 780 - 84;

    let rest = shot(ui);
    let (x0, y0, x1, y1) = locate_play(ui, accent);
    let rest_w = x1 - x0 + 1;
    let rest_h = y1 - y0 + 1;
    assert!(
        (38..=42).contains(&rest_w) && (38..=42).contains(&rest_h),
        "rest play button should be a 40px circle, got {rest_w}x{rest_h}"
    );
    let cx = (x0 + x1) / 2;
    let cy = (y0 + y1) / 2;
    // A circle leaves its bounding-box corner transparent; a rounded square fills it.
    assert!(
        !close(rest.at(x0 + 4, y0 + 4), accent_rgb, 26),
        "rest shape must be a circle"
    );
    assert!(!h.host.is_animating(), "clock must be idle at rest");
    save_evidence("01-play-rest", &rest, 0, bar_y as u32, w as u32, 84);

    // --- Press & hold: outward expansion + circle -> rounded square + clipped ripple + halo ---
    pointer_down(ui, cx as f32, cy as f32);
    advance(240);
    let pressed = shot(ui);
    let (px0, py0, px1, py1) = locate_play(ui, accent);
    let pressed_w = px1 - px0 + 1;
    let pressed_h = py1 - py0 + 1;
    assert!(
        pressed_w >= rest_w + 4 && pressed_h >= rest_h + 4,
        "press must grow the button outward: rest {rest_w}x{rest_h}, pressed {pressed_w}x{pressed_h}"
    );
    assert!(
        pressed_w <= rest_w + 12,
        "growth must stay subtle for the 40px mini play button, got +{}",
        pressed_w - rest_w
    );
    assert!(
        close(pressed.at(px0 + 4, py0 + 4), accent_rgb, 26),
        "pressed button must have morphed toward a rounded square (corner filled)"
    );
    // Neighbours really moved: pixels around prev/next changed relative to rest.
    let neighbours_changed = diff_pixels(&rest, &pressed, cx - 84, bar_y, cx - 28, 780)
        + diff_pixels(&rest, &pressed, cx + 28, bar_y, cx + 84, 780);
    assert!(
        neighbours_changed > 40,
        "neighbours must animate apart to make room (changed px: {neighbours_changed})"
    );
    // Ripple + haptic state.
    let motion = ui.global::<Motion>();
    assert!(motion.get_ripple_active(), "touch-down starts the ripple");
    assert_eq!(motion.get_ripple_slot(), 2, "mini-player slot");
    assert_eq!(motion.get_ripple_control(), 1, "play control");
    assert!(
        motion.get_ripple_radius() > 12.0,
        "ripple expands from the touch point"
    );
    assert!(motion.get_ripple_alpha() < 1.0 && motion.get_ripple_alpha() > 0.0);
    assert_eq!(
        h.haptics.borrow().as_slice(),
        &[HapticKind::TouchDown],
        "haptic fires on touch-down"
    );
    assert_eq!(h.host.haptic_ticks(), 1);
    save_evidence(
        "02-play-pressed-expanded",
        &pressed,
        0,
        bar_y as u32,
        w as u32,
        84,
    );

    // --- Release: springs back, click toggles play, contour morphs triangle -> pause bars ---
    pointer_up(ui, cx as f32, cy as f32);
    assert_eq!(
        h.haptics.borrow().len(),
        1,
        "release must never tick haptics again"
    );
    advance(80);
    let mid = shot(ui);
    let m = ui.global::<Motion>();
    let morph_mid = m.get_play_morph();
    assert!(
        morph_mid > 0.05 && morph_mid < 0.99,
        "play morph should be in flight 80ms after the click, got {morph_mid}"
    );
    let path_mid = m.get_play_icon_path().to_string();
    assert_ne!(
        path_mid, PLAY_ICON_PATH,
        "mid-morph contour is not the static play triangle"
    );
    assert_ne!(
        path_mid, PAUSE_ICON_PATH,
        "mid-morph contour is not the static pause bars"
    );
    assert_eq!(path_mid.matches('M').count(), 2, "two morphing halves");
    assert!(
        diff_pixels(&rest, &mid, 0, bar_y, w, 780) > 30,
        "mid-morph frame differs from rest"
    );
    save_evidence("03-play-morph-mid", &mid, 0, bar_y as u32, w as u32, 84);

    advance(900);
    let done = shot(ui);
    let m = ui.global::<Motion>();
    assert!(
        (m.get_play_morph() - 1.0).abs() < 1e-3,
        "morph settles on pause, got {}",
        m.get_play_morph()
    );
    assert_eq!(
        m.get_play_icon_path().as_str(),
        PAUSE_ICON_PATH,
        "final contour is the two pause bars"
    );
    assert!(!m.get_ripple_active(), "ripple finished");
    assert!(!h.host.is_animating(), "clock stopped once settled");
    let (dx0, _, dx1, _) = locate_play(ui, accent);
    assert!(
        ((dx1 - dx0 + 1) - rest_w).abs() <= 1,
        "button returned to its rest size ({} vs {rest_w})",
        dx1 - dx0 + 1
    );
    // Pause bars: the middle column between the two bars must show the accent background
    // (the play triangle used to cover the centre), while both bars are painted in on-primary.
    let fg = rgb(ui.global::<Theme>().get_on_primary());
    let bar_center = done.at(cx, cy);
    assert!(
        close(bar_center, accent_rgb, 30),
        "pause icon leaves the centre column as background, got {:?}",
        (bar_center.r, bar_center.g, bar_center.b)
    );
    let left_bar = done.at(cx - 6, cy);
    let right_bar = done.at(cx + 6, cy);
    assert!(
        close(left_bar, fg, 60),
        "left pause bar painted in on-primary"
    );
    assert!(
        close(right_bar, fg, 60),
        "right pause bar painted in on-primary"
    );
    assert!(
        diff_pixels(&rest, &done, cx - 28, bar_y, cx + 28, 780) > 40,
        "pause frame differs from play frame"
    );
    save_evidence(
        "04-play-paused-settled",
        &done,
        0,
        bar_y as u32,
        w as u32,
        84,
    );

    // --- Idle: no timer ticks and no property writes while nothing animates ---
    let ticks = h.host.tick_count();
    advance(800);
    assert_eq!(h.host.tick_count(), ticks, "no clock ticks while idle");
    assert!(!h.host.is_animating());
    let idle = shot(ui);
    assert_eq!(
        diff_pixels(&done, &idle, 0, bar_y, w, 780),
        0,
        "idle frames are identical"
    );

    // --- Click again: contour morphs back to the play triangle ---
    let (cx2, cy2) = ((dx0 + dx1) / 2, cy);
    click(ui, cx2 as f32, cy2 as f32);
    advance(900);
    let m = ui.global::<Motion>();
    assert!(!ui.get_is_playing());
    assert!(
        m.get_play_morph().abs() < 1e-3,
        "morph back to play, got {}",
        m.get_play_morph()
    );
    assert_eq!(m.get_play_icon_path().as_str(), PLAY_ICON_PATH);
    assert!(!h.host.is_animating());
}

fn ripple_is_clipped_inside_button_and_halo_sits_outside() {
    let h = new_harness();
    let ui = &h.ui;
    let accent = ui.global::<Theme>().get_primary();
    let accent_rgb = rgb(accent);
    let (x0, y0, x1, y1) = locate_play(ui, accent);
    let cy = (y0 + y1) / 2;
    let bg = shot(ui).at(x0 - 12, y0 - 12);
    let bg_rgb = (bg.r, bg.g, bg.b);

    // Touch near the top-left edge so the ripple is strongly asymmetric.
    pointer_down(ui, (x0 + 9) as f32, (y0 + 9) as f32);
    advance(64);
    let s = shot(ui);
    let m = ui.global::<Motion>();
    assert!(m.get_ripple_active());
    let r = m.get_ripple_radius();
    assert!(r > 10.0, "ripple radius {r}");
    let _ripple_rgb = rgb(ui.global::<Theme>().get_on_primary());
    // Inside the circle, along the diagonal from the touch point: ripple tint over accent.
    let inside = s.at(x0 + 14, y0 + 14);
    // The button's clipped container keeps the ripple off the circle's corner: the bounding-box
    // corner pixel stays dark (background / faint halo), never the bright ripple ink that is
    // visible inside the button.
    let corner = s.at(x0 + 1, y0 + 1);
    assert!(
        corner.r < 130 && corner.g < 130 && corner.b < 130,
        "corner outside the clipped circle must not receive bright ripple ink: {:?}",
        (corner.r, corner.g, corner.b)
    );
    // The pixel just outside the circle's right edge shows the faint halo (a blend of the accent
    // and the bar background), proving the outer halo renders behind the button unclipped.
    let halo = s.at(x1 + 6, cy);
    let halo_tinted = (halo.r as i32 - bg_rgb.0 as i32).abs()
        + (halo.g as i32 - bg_rgb.1 as i32).abs()
        + (halo.b as i32 - bg_rgb.2 as i32).abs()
        > 4;
    assert!(
        halo_tinted,
        "halo should tint the pixels just outside the button: {:?} vs bg {:?}",
        (halo.r, halo.g, halo.b),
        bg_rgb
    );
    assert!(
        !close(halo, accent_rgb, 24),
        "halo is a faint blend, not a solid accent overflow: {:?}",
        (halo.r, halo.g, halo.b)
    );
    assert!(m.get_ripple_halo_alpha() > 0.0);
    // Inside pixel differs from the pure accent (ripple state layer ink is on top).
    let inside_tinted = (inside.r as i32 - accent_rgb.0 as i32).abs()
        + (inside.g as i32 - accent_rgb.1 as i32).abs()
        + (inside.b as i32 - accent_rgb.2 as i32).abs()
        > 3;
    assert!(
        inside_tinted,
        "ripple ink must be visible inside the button: {:?} vs accent {:?}",
        (inside.r, inside.g, inside.b),
        accent_rgb
    );
    save_evidence("05-ripple-clipped-halo", &s, 0, 696, 1280, 84);
    pointer_up(ui, (x0 + 9) as f32, (y0 + 9) as f32);
    // The release also clicks Play (state morph starts); wait for ripple + morph tail to settle.
    advance(1400);
    assert!(!ui.global::<Motion>().get_ripple_active());
    assert!(!h.host.is_animating());
}

fn prev_next_directional_push_and_click_callbacks_still_fire() {
    let h = new_harness();
    let ui = &h.ui;
    let accent = ui.global::<Theme>().get_primary();
    let (x0, _, x1, _) = locate_play(ui, accent);
    let cx = (x0 + x1) / 2;
    // locate_play returns the bbox; recover the vertical centre from it.
    let (_, py0, _, py1) = locate_play(ui, accent);
    let cy = (py0 + py1) / 2;
    let prev_x = cx - 40;
    let next_x = cx + 40;
    let rest = shot(ui);

    // Press prev: glyph shifts left by ~3.5px and the button grows; release still triggers prev.
    pointer_down(ui, prev_x as f32, cy as f32);
    advance(240);
    let pressed_prev = shot(ui);
    assert!(
        diff_pixels(
            &rest,
            &pressed_prev,
            prev_x - 26,
            cy - 26,
            prev_x + 26,
            cy + 26
        ) > 25
    );
    assert_eq!(h.haptics.borrow().len(), 1);
    let m = ui.global::<Motion>();
    assert_eq!(m.get_ripple_control(), 2, "prev control id");
    assert_eq!(m.get_ripple_slot(), 2);
    save_evidence("06-prev-pressed-push", &pressed_prev, 0, 696, 1280, 84);
    pointer_up(ui, prev_x as f32, cy as f32);
    advance(64);
    assert_eq!(
        h.prev_clicks.get(),
        1,
        "prev callback still fires after press expansion"
    );

    pointer_down(ui, next_x as f32, cy as f32);
    advance(240);
    assert_eq!(
        ui.global::<Motion>().get_ripple_control(),
        3,
        "next control id"
    );
    pointer_up(ui, next_x as f32, cy as f32);
    advance(600);
    assert_eq!(
        h.next_clicks.get(),
        1,
        "next callback still fires after press expansion"
    );
    assert!(
        !h.host.is_animating(),
        "idle again after prev/next feedback"
    );
}

fn like_pops_bursts_theme_coloured_particles_and_unlike_is_gentle() {
    let h = new_harness();
    let ui = &h.ui;
    let w = 1280i32;
    let accent = ui.global::<Theme>().get_primary();
    let _ = accent;
    let rest = shot(ui);
    // Like / dislike are the first two 36px controls in the right-aligned five-button
    // cluster of Zone 3 at width 1280: content ends at x=1264, cluster width=188.
    let like_x = w - 186;
    let like_y = 780 - 42;
    let dislike_x = w - 148;
    // Normal (unliked) state shows the crossed-out heart: the neutral slash passes through the
    // empty centre of the outline heart, so the centre is much brighter than the bar surface.
    let rest_centre = rest.at(dislike_x, like_y);
    assert!(
        rest_centre.r as u32 + rest_centre.g as u32 + rest_centre.b as u32 > 200,
        "normal dislike button must render the crossed-out heart slash at its centre: {:?}",
        (rest_centre.r, rest_centre.g, rest_centre.b)
    );

    click(ui, like_x as f32, like_y as f32);
    assert!(ui.get_liked(), "like callback toggled the state");
    let m = ui.global::<Motion>();
    assert!(m.get_like_color() > 0.0, "accent fill starts fading in");
    advance(48);
    let pop = shot(ui);
    let m = ui.global::<Motion>();
    let scale_peak_window = m.get_like_scale();
    assert!(
        scale_peak_window > 1.05,
        "heart pops outward, got {scale_peak_window}"
    );
    // Run until the particle burst starts at the pop peak (engine emits it when velocity flips).
    let mut burst_seen = m.get_like_burst() >= 0.0;
    let mut burst_progress = 0.0_f32;
    let mut burst_shot = None;
    let mut pop_peak = scale_peak_window;
    let mut max_hide = 0.0_f32;
    let mut tucked_shot = None;
    for _ in 0..30 {
        advance(16);
        let m = ui.global::<Motion>();
        pop_peak = pop_peak.max(m.get_like_scale());
        let hide = m.get_dislike_hide();
        max_hide = max_hide.max(hide);
        if tucked_shot.is_none() && hide >= 0.97 {
            tucked_shot = Some(shot(ui));
        }
        let b = m.get_like_burst();
        if b >= 0.0 {
            burst_seen = true;
            burst_progress = burst_progress.max(b);
            if burst_shot.is_none() && b > 0.02 {
                burst_shot = Some(shot(ui));
            }
        }
    }
    assert!(
        max_hide >= 0.99,
        "liking a track tucks the dislike button fully away, peak {max_hide}"
    );
    let tucked_frame = tucked_shot.expect("tucked dislike frame captured");
    assert!(
        diff_pixels(
            &rest,
            &tucked_frame,
            dislike_x - 17,
            like_y - 19,
            dislike_x + 18,
            like_y + 19
        ) > 25,
        "tucked-away dislike button must visibly disappear during the like feedback"
    );
    assert!(burst_seen, "particles emit at the pop peak");
    assert!(
        burst_progress > 0.1,
        "burst must animate, got {burst_progress}"
    );
    assert!(
        pop_peak > 1.18 && pop_peak < 1.32,
        "pop peak near 1.25, got {pop_peak}"
    );
    let burst_frame = burst_shot.expect("burst frame captured");
    assert!(
        diff_pixels(&rest, &pop, like_x - 40, 696, like_x + 40, 780) > 20,
        "like pop visibly changes the button region"
    );
    assert!(
        diff_pixels(&rest, &burst_frame, like_x - 40, 696, like_x + 40, 780) > 30,
        "particle burst frame differs from rest"
    );
    save_evidence("07-like-pop-burst", &burst_frame, 0, 696, 1280, 84);
    advance(900);
    let settled = shot(ui);
    let m = ui.global::<Motion>();
    assert!(
        (m.get_like_scale() - 1.0).abs() < 1e-3,
        "heart settles at 1.0, got {}",
        m.get_like_scale()
    );
    assert_eq!(m.get_like_burst(), -1.0, "particles finished");
    assert!((m.get_like_color() - 1.0).abs() < 1e-4);
    assert!(
        m.get_dislike_hide() >= 0.999,
        "dislike button must STAY hidden while the track is liked, got {}",
        m.get_dislike_hide()
    );
    assert!(
        diff_pixels(
            &settled,
            &rest,
            dislike_x - 17,
            like_y - 19,
            dislike_x + 18,
            like_y + 19
        ) > 25,
        "dislike button stays tucked away for as long as the track is liked"
    );
    assert!(
        !h.host.is_animating(),
        "clock settles while the dislike button remains hidden"
    );
    save_evidence("08-like-settled-dislike-hidden", &settled, 0, 696, 1280, 84);

    // The reserved hidden slot is not an invisible click target: clicking it changes nothing.
    click(ui, dislike_x as f32, like_y as f32);
    advance(64);
    assert!(
        ui.get_liked(),
        "track is still liked after clicking the hidden slot"
    );
    assert!(
        !ui.get_disliked(),
        "hidden dislike button must not toggle dislike"
    );
    assert!(ui.global::<Motion>().get_dislike_hide() >= 0.999);

    // Unlike: gentle shrink, no particles; the dislike button animates back in smoothly.
    click(ui, like_x as f32, like_y as f32);
    assert!(!ui.get_liked());
    advance(64);
    let hide_mid = ui.global::<Motion>().get_dislike_hide();
    assert!(
        hide_mid > 0.05 && hide_mid < 0.999,
        "dislike button animates back in after unlike, mid hide progress {hide_mid}"
    );
    let mut saw_burst = false;
    let mut max_scale = 0.0_f32;
    for _ in 0..50 {
        advance(16);
        let m = ui.global::<Motion>();
        if m.get_like_burst() >= 0.0 {
            saw_burst = true;
        }
        max_scale = max_scale.max(m.get_like_scale());
    }
    assert!(!saw_burst, "unliking must never emit particle confetti");
    assert!(
        max_scale <= 1.02,
        "unlike only gently shrinks, peak {max_scale}"
    );
    let m = ui.global::<Motion>();
    assert!(
        m.get_like_color().abs() < 1e-4,
        "accent fill faded back to outline"
    );
    assert_eq!(
        m.get_dislike_hide(),
        0.0,
        "dislike button returns to visible after unlike"
    );
    assert!(!h.host.is_animating());
    // The heart region returns from filled accent to the neutral outline (the button keeps its
    // hover state layer because the pointer is still over it, so compare against the liked frame).
    let after_unlike = shot(ui);
    assert!(
        diff_pixels(
            &settled,
            &after_unlike,
            like_x - 16,
            like_y - 16,
            like_x + 16,
            like_y + 16
        ) > 5,
        "unlike must visibly return the heart to the neutral outline"
    );
    assert!(
        diff_pixels(
            &settled,
            &after_unlike,
            dislike_x - 17,
            like_y - 19,
            dislike_x + 18,
            like_y + 19
        ) > 25,
        "dislike button visibly returns after unlike"
    );
    assert!(
        diff_pixels(
            &rest,
            &after_unlike,
            dislike_x - 17,
            like_y - 19,
            dislike_x + 18,
            like_y + 19
        ) <= 8,
        "dislike button returns to its original crossed-heart resting look"
    );

    // Dislike: compress, micro-jiggle, muted error tint, no particles. The crossed-out heart
    // glyph remains visible in both normal and disliked states.
    click(ui, dislike_x as f32, like_y as f32);
    assert!(ui.get_disliked());
    advance(64);
    let slash_mid = shot(ui);
    let m = ui.global::<Motion>();
    assert_eq!(
        m.get_dislike_slash(),
        1.0,
        "crossed-out heart stays fully drawn while disliking"
    );
    let tint = m.get_dislike_color();
    assert!(
        tint > 0.05 && tint < 1.0,
        "dislike error tint fades in progressively, got {tint}"
    );
    assert!(
        diff_pixels(
            &rest,
            &slash_mid,
            dislike_x - 26,
            like_y - 26,
            dislike_x + 26,
            like_y + 26
        ) > 15
    );
    save_evidence("09-dislike-tint-mid", &slash_mid, 0, 696, 1280, 84);
    advance(900);
    let m = ui.global::<Motion>();
    assert_eq!(m.get_dislike_slash(), 1.0, "crossed-out heart fully drawn");
    assert!(
        (m.get_dislike_color() - 1.0).abs() < 1e-4,
        "muted error tint active"
    );
    assert!(
        (m.get_dislike_scale() - 1.0).abs() < 1e-3,
        "heart returns to normal"
    );
    assert!((m.get_dislike_jiggle()).abs() < 1e-3, "jiggle decayed");
    assert_eq!(m.get_like_burst(), -1.0, "dislike never emits confetti");
    assert!(!h.host.is_animating());
    let disliked = shot(ui);
    save_evidence("10-dislike-settled", &disliked, 0, 696, 1280, 84);
    // The slash crosses the heart centre: the centre pixel is tinted by the error colour.
    let err = rgb(ui.global::<Theme>().get_error());
    let centre = disliked.at(dislike_x, like_y);
    let err_dist = (centre.r as i32 - err.0 as i32).abs()
        + (centre.g as i32 - err.1 as i32).abs()
        + (centre.b as i32 - err.2 as i32).abs();
    assert!(
        err_dist < 140,
        "diagonal slash (error tone) passes through the heart centre: {:?} vs {:?}",
        (centre.r, centre.g, centre.b),
        err
    );

    // Remove dislike: colour fades back to neutral, crossed heart remains, no jiggle.
    click(ui, dislike_x as f32, like_y as f32);
    assert!(!ui.get_disliked());
    advance(96);
    let m = ui.global::<Motion>();
    assert_eq!(
        m.get_dislike_slash(),
        1.0,
        "crossed-out heart remains in the normal state"
    );
    assert!(
        m.get_dislike_color() < 0.8 && m.get_dislike_color() > 0.0,
        "error tint fades out, got {}",
        m.get_dislike_color()
    );
    advance(700);
    let m = ui.global::<Motion>();
    assert_eq!(m.get_dislike_slash(), 1.0);
    assert_eq!(m.get_dislike_color(), 0.0);
    assert!(!h.host.is_animating());
    let normalized = shot(ui);
    let centre = normalized.at(dislike_x, like_y);
    assert!(
        centre.r as u32 + centre.g as u32 + centre.b as u32 > 200,
        "crossed-out heart slash remains visible in normal state: {:?}",
        (centre.r, centre.g, centre.b)
    );
}

fn repeat_cycles_with_badge_pop_and_shuffle_scatters_without_breaking_callbacks() {
    let h = new_harness();
    let ui = &h.ui;
    let accent = ui.global::<Theme>().get_primary();
    let (x0, y0, x1, y1) = locate_play(ui, accent);
    let cx = (x0 + x1) / 2;
    let cy = (y0 + y1) / 2;
    let shuffle_x = cx - 78;
    let repeat_x = cx + 78;
    let rest = shot(ui);

    // Shuffle on: click -> state toggles -> scatter + accent.
    click(ui, shuffle_x as f32, cy as f32);
    assert!(ui.get_shuffle_on(), "shuffle callback toggled the state");
    advance(96);
    let m = ui.global::<Motion>();
    let t_mid = m.get_shuffle_t();
    assert!(
        t_mid > 0.1 && t_mid < 1.0,
        "shuffle scatter in flight, got {t_mid}"
    );
    let scatter_mid = shot(ui);
    assert!(
        diff_pixels(
            &rest,
            &scatter_mid,
            shuffle_x - 24,
            cy - 24,
            shuffle_x + 24,
            cy + 24
        ) > 10
    );
    save_evidence("11-shuffle-mid", &scatter_mid, 0, 696, 1280, 84);
    advance(600);
    let m = ui.global::<Motion>();
    assert!(
        (m.get_shuffle_t() - 1.0).abs() < 1e-3,
        "shuffle scatter target 1.0"
    );
    assert!(
        (m.get_shuffle_scale() - 1.0).abs() < 1e-3,
        "toggle impulse settled"
    );
    assert!(!h.host.is_animating());
    let shuffled = shot(ui);
    assert!(
        diff_pixels(
            &rest,
            &shuffled,
            shuffle_x - 24,
            cy - 24,
            shuffle_x + 24,
            cy + 24
        ) > 15,
        "active shuffle differs from neutral"
    );
    save_evidence("12-shuffle-on", &shuffled, 0, 696, 1280, 84);

    // Shuffle off again: geometry returns.
    click(ui, shuffle_x as f32, cy as f32);
    assert!(!ui.get_shuffle_on());
    advance(700);
    let m = ui.global::<Motion>();
    assert!(m.get_shuffle_t().abs() < 1e-3);
    assert!(!h.host.is_animating());

    // Repeat: off -> all (accent, no badge) -> one (badge pops 0 -> >1.05 -> 1) -> off.
    click(ui, repeat_x as f32, cy as f32);
    assert_eq!(ui.get_repeat_mode().as_str(), "all");
    advance(600);
    let m = ui.global::<Motion>();
    assert!((m.get_repeat_accent() - 1.0).abs() < 1e-3);
    assert!(
        m.get_repeat_badge().abs() < 1e-3,
        "Repeat All has no '1' badge"
    );
    let all_shot = shot(ui);
    assert!(
        diff_pixels(
            &rest,
            &all_shot,
            repeat_x - 24,
            cy - 24,
            repeat_x + 24,
            cy + 24
        ) > 10
    );
    save_evidence("13-repeat-all", &all_shot, 0, 696, 1280, 84);

    click(ui, repeat_x as f32, cy as f32);
    assert_eq!(ui.get_repeat_mode().as_str(), "one");
    let mut badge_peak = 0.0_f32;
    let mut badge_first = None;
    let mut badge_frame = None;
    for i in 0..50 {
        advance(16);
        let m = ui.global::<Motion>();
        let b = m.get_repeat_badge();
        if badge_first.is_none() {
            badge_first = Some(b);
        }
        if b > badge_peak {
            badge_peak = b;
        }
        if i == 5 {
            badge_frame = Some(shot(ui));
        }
    }
    assert!(
        badge_peak > 1.05 && badge_peak < 1.3,
        "badge pops in with overshoot, peak {badge_peak}"
    );
    assert!(
        badge_first.unwrap() < 0.6,
        "badge starts small: {:?}",
        badge_first
    );
    let m = ui.global::<Motion>();
    assert!(
        (m.get_repeat_badge() - 1.0).abs() < 1e-3,
        "badge settles at 1.0"
    );
    assert!((m.get_repeat_accent() - 1.0).abs() < 1e-3);
    assert!(!h.host.is_animating());
    let one_shot = shot(ui);
    assert!(
        diff_pixels(
            &all_shot,
            &one_shot,
            repeat_x - 20,
            cy - 20,
            repeat_x + 20,
            cy + 20
        ) > 4,
        "Repeat One shows the '1' badge on top of Repeat All"
    );
    if let Some(f) = badge_frame {
        save_evidence("14-repeat-one-badge-pop", &f, 0, 696, 1280, 84);
    }
    save_evidence("15-repeat-one-settled", &one_shot, 0, 696, 1280, 84);

    click(ui, repeat_x as f32, cy as f32);
    assert_eq!(ui.get_repeat_mode().as_str(), "off");
    advance(1200);
    let m = ui.global::<Motion>();
    assert!(m.get_repeat_accent().abs() < 1e-3);
    assert!(m.get_repeat_badge().abs() < 1e-3);
    assert!(!h.host.is_animating());
}

fn every_theme_uses_its_own_tokens_for_play_button_and_like_particles() {
    let h = new_harness();
    let ui = &h.ui;
    // A clearly non-default theme: teal primary, dark on-primary, lime accent gradient.
    let teal = Color::from_rgb_u8(0x22, 0xC8, 0x9A);
    let ink = Color::from_rgb_u8(0x06, 0x14, 0x10);
    let lime = Color::from_rgb_u8(0xC8, 0xF0, 0x3A);
    {
        let theme = ui.global::<Theme>();
        theme.set_primary(teal);
        theme.set_on_primary(ink);
        theme.set_secondary(teal);
        theme.set_tertiary(lime);
        theme.set_accent_gradient_start(teal);
        theme.set_accent_gradient_end(lime);
        theme.set_inverse_primary(lime);
    }
    ui.set_mini_player_accent(teal);
    advance(64);
    let (x0, y0, x1, y1) = locate_play(ui, teal);
    assert!((x0, y0, x1, y1).0 < 1280);
    let s = shot(ui);
    let cx = (x0 + x1) / 2;
    let cy = (y0 + y1) / 2;
    let centre = s.at(cx + 4, cy); // on the play triangle ink
    assert!(
        close(centre, rgb(ink), 70),
        "play icon uses Theme.on-primary: {:?}",
        (centre.r, centre.g, centre.b)
    );
    let body = s.at(cx - 15, cy);
    assert!(
        close(body, rgb(teal), 30),
        "play container uses Theme.primary: {:?}",
        (body.r, body.g, body.b)
    );

    // Like burst dots must come from theme tokens (teal / lime family), not hardcoded rainbow.
    ui.set_liked(true);
    for _ in 0..20 {
        advance(16);
        if ui.global::<Motion>().get_like_burst() >= 0.0 {
            break;
        }
    }
    assert!(
        ui.global::<Motion>().get_like_burst() >= 0.0,
        "like burst must be running"
    );
    advance(16);
    let burst = shot(ui);
    let like_x = 1280 - 186;
    let like_y = 780 - 42;
    let mut teal_family = 0;
    let mut foreign = 0;
    for y in like_y - 34..like_y + 34 {
        for x in like_x - 34..like_x + 34 {
            let p = burst.at(x, y);
            if p.g as i32 > p.r as i32 + 40 && p.g > 120 {
                teal_family += 1;
            }
            // Saturated magenta/blue confetti would have b >> g.
            if p.b as i32 > p.g as i32 + 60 && p.b > 150 {
                foreign += 1;
            }
        }
    }
    assert!(
        teal_family > 5,
        "theme-coloured particles visible during burst ({teal_family})"
    );
    assert_eq!(foreign, 0, "no hardcoded off-theme confetti colours");
    save_evidence("16-custom-theme-like-burst", &burst, 0, 696, 1280, 84);
    advance(900);
    assert!(!h.host.is_animating());
}

fn host_clock_only_runs_while_active_and_reduced_motion_snaps() {
    let h = new_harness();
    let ui = &h.ui;

    // Idle: no ticks at all.
    assert!(!h.host.is_animating());
    let t0 = h.host.tick_count();
    advance(1600);
    assert_eq!(h.host.tick_count(), t0, "idle host clock must not tick");
    assert!(!ui.global::<Motion>().get_animating());

    // State change -> clock runs for a bounded burst, then stops by itself.
    ui.set_is_playing(true);
    advance(16);
    assert!(h.host.is_animating(), "clock starts for the play morph");
    assert!(ui.global::<Motion>().get_animating());
    advance(1200);
    assert!(!h.host.is_animating(), "clock stops after settling");
    let t1 = h.host.tick_count();
    assert!(
        t1 > t0 && t1 - t0 < 70,
        "play morph used a bounded number of ticks: {}",
        t1 - t0
    );
    advance(1600);
    assert_eq!(h.host.tick_count(), t1, "clock stays stopped once idle");

    // Reduced motion: everything snaps, no ticks, no ripple.
    let ui2 = AppWindow::new().expect("second AppWindow");
    ui2.window().set_size(LogicalSize::new(1280.0, 780.0));
    ui2.set_now_title("Reduced".into());
    ui2.set_now_track_id("motion-track-r".into());
    // Reduced motion is selected through the environment (AIRA_REDUCED_MOTION) at host creation.
    std::env::set_var("AIRA_REDUCED_MOTION", "1");
    let host2 = MotionHost::new();
    std::env::remove_var("AIRA_REDUCED_MOTION");
    host2.attach_app(&ui2);
    host2.sync_state(ControlState {
        is_playing: true,
        repeat: RepeatMode::One,
        shuffle: true,
        liked: true,
        disliked: false,
        track_id: "motion-track-r".into(),
    });
    let m2 = ui2.global::<Motion>();
    assert!((m2.get_play_morph() - 1.0).abs() < 1e-3);
    assert!((m2.get_repeat_badge() - 1.0).abs() < 1e-3);
    assert!((m2.get_shuffle_t() - 1.0).abs() < 1e-3);
    assert_eq!(m2.get_play_icon_path().as_str(), PAUSE_ICON_PATH);
    assert!(
        host2.pointer_down(2, 1, 20.0, 20.0, 40.0),
        "haptic hook still fires"
    );
    assert!(
        !m2.get_ripple_active(),
        "reduced motion suppresses the ripple"
    );
    assert!(
        !host2.is_animating(),
        "reduced motion never starts the clock"
    );
}

// ---------------------------------------------------------------------------
// Single test entry point: Slint's testing backend binds to the thread that installs it, and
// libtest runs each #[test] on its own thread, so every scenario runs sequentially on one thread.
// ---------------------------------------------------------------------------

#[test]
fn motion_controls_headless_suite() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    init_platform();
    play_pause_press_expands_pushes_neighbours_morphs_shape_and_contour();
    ripple_is_clipped_inside_button_and_halo_sits_outside();
    prev_next_directional_push_and_click_callbacks_still_fire();
    like_pops_bursts_theme_coloured_particles_and_unlike_is_gentle();
    repeat_cycles_with_badge_pop_and_shuffle_scatters_without_breaking_callbacks();
    every_theme_uses_its_own_tokens_for_play_button_and_like_particles();
    host_clock_only_runs_while_active_and_reduced_motion_snaps();
}

// ---------------------------------------------------------------------------
// Dependency-free PNG writer (stored DEFLATE blocks) for evidence frames.
// ---------------------------------------------------------------------------

fn write_png(path: &str, width: u32, height: u32, rgba: &[Rgba8Pixel]) -> std::io::Result<()> {
    let row_bytes = width as usize * 4;
    let mut raw = Vec::with_capacity((row_bytes + 1) * height as usize);
    for y in 0..height as usize {
        raw.push(0u8);
        for px in &rgba[y * width as usize..(y + 1) * width as usize] {
            raw.extend_from_slice(&[px.r, px.g, px.b, px.a]);
        }
    }
    let mut zlib = Vec::with_capacity(raw.len() + raw.len() / 65535 * 5 + 16);
    zlib.extend_from_slice(&[0x78, 0x01]);
    let mut chunks = raw.chunks(65535).peekable();
    if raw.is_empty() {
        zlib.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
    }
    while let Some(chunk) = chunks.next() {
        let final_block = chunks.peek().is_none();
        zlib.push(if final_block { 0x01 } else { 0x00 });
        let len = chunk.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(chunk);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    push_png_chunk(&mut png, b"IDAT", &zlib);
    push_png_chunk(&mut png, b"IEND", &[]);
    std::fs::write(path, png)
}

fn push_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}
