//! Material You wave progress bar: geometry/clock unit tests plus headless Skia render tests.
//!
//! Run: `cargo test -p aira-ui --offline --test wave_seekbar`
//! Set `AIRA_WAVE_SEEK_DUMP=<dir>` to write cropped PNG evidence snapshots.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::{Duration, Instant};

use aira_ui::wave::{
    end_taper_secs, envelope_scale, parse_path_points, start_envelope_secs, wave_layout,
    wave_seek_path, BarMetrics, WaveClock, WaveStyle, END_TAPER_MAX_SECS, END_TAPER_MIN_SECS,
    FADE_SECS, MAX_WAVE_POINTS, SAMPLES_PER_CYCLE, SCRUB_AMPLITUDE_FACTOR, START_ENV_MAX_SECS,
    START_ENV_MIN_SECS, THUMB_GAP_PX,
};
use aira_ui::{island_bottom_edge_path, island_silhouette_path, AppWindow, IslandWindow};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, Image, LogicalPosition, LogicalSize, Rgba8Pixel, SharedPixelBuffer};

// ---------------------------------------------------------------------------
// Pure geometry tests
// ---------------------------------------------------------------------------

fn ms(base: Instant, millis: u64) -> Instant {
    base + Duration::from_millis(millis)
}

#[test]
fn flat_when_paused_zero_amplitude() {
    let m = BarMetrics::new(320.0, 24.0);
    let layout = wave_layout(m, 0.42);
    for phase in [0.0_f32, 0.7, 2.5, 9.1] {
        let path = wave_seek_path(m, 0.42, phase, 0.0);
        let pts = parse_path_points(&path);
        assert!(!pts.is_empty());
        assert!((pts[0].0 - layout.track_x0).abs() < 0.02);
        assert_eq!(pts[0].1, layout.center_y);
        for (x, y) in &pts {
            assert_eq!(*y, layout.center_y, "zero amplitude must be perfectly flat");
            assert!(*x >= layout.track_x0 - 0.02 && *x <= layout.wave_end + 0.02);
        }
        assert!((pts.last().unwrap().0 - layout.wave_end).abs() < 0.05);
    }
    // Empty played span => empty path (track + thumb are drawn natively by Slint).
    assert!(wave_seek_path(m, 0.0, 1.0, 5.5).is_empty());
}

#[test]
fn playing_wave_follows_sinusoid_with_bounded_points() {
    let m = BarMetrics::new(320.0, 24.0);
    let style = m.style();
    let layout = wave_layout(m, 0.6);
    let phase = 1.37_f32;
    let amp = 5.5_f32;
    let path = wave_seek_path(m, 0.6, phase, amp);
    let pts = parse_path_points(&path);
    assert!(pts.len() >= 6);
    assert!(pts.len() <= MAX_WAVE_POINTS);
    let k = std::f32::consts::TAU / style.wavelength;
    let ramp_len = style.wavelength * 0.75;
    let mut saw_above = false;
    let mut saw_below = false;
    for (x, y) in &pts {
        let u = x - layout.track_x0;
        let t = (u / ramp_len).clamp(0.0, 1.0);
        let ramp = t * t * (3.0 - 2.0 * t);
        let expected = layout.center_y + amp * ramp * (k * u - phase).sin();
        assert!(
            (y - expected).abs() < 0.03,
            "sample ({x},{y}) != sinusoid {expected}"
        );
        let off = y - layout.center_y;
        assert!(off.abs() <= amp + 0.02, "wave exceeds amplitude: {off}");
        if *y < layout.center_y - 2.5 {
            saw_above = true;
        }
        if *y > layout.center_y + 2.5 {
            saw_below = true;
        }
    }
    assert!(
        saw_above && saw_below,
        "wave must oscillate on both sides of center"
    );
    // Regular wavelength: consecutive same-direction peaks are one lambda apart even though the
    // sample spacing is lambda / SAMPLES_PER_CYCLE.
    let step = style.wavelength / SAMPLES_PER_CYCLE;
    assert!((step - 36.0 / 7.0).abs() < 0.01);
    // Phase changes the shape (running wave), not the anchor.
    let other = parse_path_points(&wave_seek_path(m, 0.6, phase + 0.8, amp));
    assert!(pts
        .iter()
        .zip(other.iter())
        .any(|(a, b)| (a.1 - b.1).abs() > 0.5));
    assert_eq!(other[0].1, layout.center_y);
}

#[test]
fn start_envelope_is_anchored_zero_and_fades_in() {
    // Sample density & anchor: first sample sits exactly on the baseline for any phase.
    // Wide bar + 6% keeps a real played span after the thumb gap.
    let m = BarMetrics::new(900.0, 24.0);
    let layout = wave_layout(m, 0.06);
    assert!(layout.wave_end - layout.track_x0 > 30.0);
    for phase in [0.0_f32, 1.1, 3.9] {
        let pts = parse_path_points(&wave_seek_path(m, 0.06, phase, 5.5));
        assert_eq!(pts[0].1, layout.center_y);
        assert!((pts[0].0 - layout.track_x0).abs() < 0.02);
        // Within the first 4 px the wave has barely left the baseline (no clipped edge).
        for (x, y) in &pts {
            if *x - layout.track_x0 <= 4.0 {
                assert!((y - layout.center_y).abs() < 1.2);
            }
        }
    }
    // Envelope bounds: 5% of duration clamped to 0.8..2.0 s.
    assert_eq!(start_envelope_secs(5.0), START_ENV_MIN_SECS);
    assert_eq!(start_envelope_secs(0.0), START_ENV_MIN_SECS);
    assert_eq!(start_envelope_secs(f64::NAN), START_ENV_MIN_SECS);
    assert!((start_envelope_secs(30.0) - 1.5).abs() < 1e-9);
    assert_eq!(start_envelope_secs(200.0), START_ENV_MAX_SECS);
    // 200 s track => 2 s ramp-in.
    let dur = 200.0;
    assert_eq!(envelope_scale(0.0, dur), 0.0);
    assert!((envelope_scale(0.5, dur) - 0.15625).abs() < 1e-4); // smoothstep(0.25)
    assert!((envelope_scale(1.0, dur) - 0.5).abs() < 1e-4); // smoothstep(0.5)
    assert!((envelope_scale(2.0, dur) - 1.0).abs() < 1e-4);
    assert_eq!(envelope_scale(100.0, dur), 1.0);
    // Monotonic non-decreasing over the whole ramp.
    let mut prev = 0.0_f32;
    let mut t = 0.0_f64;
    while t <= 2.0 {
        let e = envelope_scale(t, dur);
        assert!(e + 1e-6 >= prev, "envelope must not dip at {t}s");
        prev = e;
        t += 0.05;
    }
    // Short track uses the 0.8 s floor.
    assert_eq!(start_envelope_secs(5.0), 0.8);
    assert!((envelope_scale(0.4, 5.0) - 0.5).abs() < 1e-4);
}

#[test]
fn end_taper_and_side_padding_never_clip() {
    assert_eq!(end_taper_secs(5.0), END_TAPER_MIN_SECS);
    assert_eq!(end_taper_secs(200.0), END_TAPER_MAX_SECS);
    assert_eq!(end_taper_secs(0.0), END_TAPER_MIN_SECS);
    let dur = 240.0; // 4% = 9.6 s -> clamped to the 1.0 s max
    assert_eq!(end_taper_secs(dur), 1.0);
    assert_eq!(envelope_scale(dur, dur), 0.0);
    assert_eq!(envelope_scale(dur + 5.0, dur), 0.0);
    assert!((envelope_scale(dur - 0.5, dur) - 0.5).abs() < 1e-4);
    assert!((envelope_scale(dur - 0.25, dur) - 0.15625).abs() < 1e-4);
    // Gentle: amplitude still ~0.5 one half-second before the end, flat exactly at the end.
    let mut prev = 1.0_f32;
    let mut remaining = 2.0_f64;
    while remaining >= 0.0 {
        let e = envelope_scale(dur - remaining, dur);
        assert!(e <= prev + 1e-6, "end taper must decrease monotonically");
        prev = e;
        remaining -= 0.05;
    }
    // Geometry bounds for every value, including compact heights.
    for &(w, h) in &[
        (96.0_f32, 18.0_f32),
        (310.0, 18.0),
        (320.0, 24.0),
        (1244.0, 24.0),
        (1600.0, 28.0),
    ] {
        let m = BarMetrics::new(w, h);
        let style = m.style();
        for &v in &[0.0_f32, 0.001, 0.25, 0.5, 0.95, 0.999, 0.9999, 1.0] {
            let l = wave_layout(m, v);
            // Side padding keeps the thumb (even grown on hover/drag) and stroke caps inside.
            let grown_r = style.thumb * 0.5 + 1.25;
            assert!(
                l.thumb_cx - grown_r >= 0.3,
                "left thumb clip at v={v}: {}",
                l.thumb_cx - grown_r
            );
            assert!(l.thumb_cx + grown_r <= w - 0.3, "right thumb clip at v={v}");
            assert!(l.track_x0 - style.stroke * 0.5 >= 0.0);
            assert!(l.track_x1 + style.stroke * 0.5 <= w);
            assert!(l.wave_end <= l.track_x1 + 1e-4);
            let gap_edge = (l.thumb_cx - style.thumb * 0.5 - THUMB_GAP_PX).max(l.track_x0);
            assert!(l.wave_end <= gap_edge + 1e-4);
            for (x, y) in parse_path_points(&wave_seek_path(m, v, 0.6, style.amplitude)) {
                assert!(x >= l.track_x0 - 0.02 && x <= l.track_x1 + 0.02);
                assert!(x <= gap_edge + 0.02);
                assert!((y - l.center_y).abs() <= style.amplitude + 0.02);
                assert!(y - style.stroke * 0.5 >= 0.0 && y + style.stroke * 0.5 <= h);
            }
        }
        assert!(wave_layout(m, 1.0).wave_end <= w - style.side_padding);
        // At 100% the tail is fully tapered (envelope 0), so the wave is flat before the thumb.
        let tail = envelope_scale(dur, dur);
        assert_eq!(tail, 0.0);
    }
    // At 99.9% the taper is already strongly reduced vs full amplitude.
    assert!(envelope_scale(dur * 0.999, dur) < 0.2);
}

#[test]
fn bounds_point_budget_and_style_defaults() {
    // Suggested defaults: A ~5.5 px, lambda 32..38 px, stroke ~3..3.5 px, 12 px thumb.
    let d = WaveStyle::for_bar(320.0, 24.0);
    assert!((d.amplitude - 5.5).abs() < 1e-4);
    assert_eq!(d.wavelength, 36.0);
    assert!((d.stroke - 3.48).abs() < 1e-3);
    assert_eq!(d.thumb, 12.0);
    assert_eq!(d.side_padding, 9.0);
    // Compact bars shrink amplitude/stroke/thumb proportionally.
    let tiny = WaveStyle::for_bar(140.0, 18.0);
    assert!(tiny.amplitude < d.amplitude && tiny.amplitude >= 2.2);
    assert!(tiny.stroke < d.stroke && tiny.stroke >= 2.6);
    assert!(tiny.thumb < d.thumb && tiny.thumb >= 8.0);
    assert!(tiny.wavelength >= 24.0 && tiny.wavelength <= 36.0);
    // Point budget: <= 220 points for any bar width, at least the natural density up to budget.
    for &w in &[60.0_f32, 140.0, 320.0, 800.0, 1600.0, 4000.0] {
        let m = BarMetrics::new(w, 24.0);
        let path = wave_seek_path(m, 0.8, 2.0, 5.5);
        let pts = parse_path_points(&path);
        assert!(pts.len() >= 2, "w={w}");
        assert!(
            pts.len() <= MAX_WAVE_POINTS,
            "w={w} -> {} points",
            pts.len()
        );
        let span = wave_layout(m, 0.8).wave_end - wave_layout(m, 0.8).track_x0;
        let natural = (span / (36.0 / SAMPLES_PER_CYCLE)).ceil() as usize + 1;
        if natural <= MAX_WAVE_POINTS {
            assert!(
                pts.len() >= natural.min(MAX_WAVE_POINTS) - 1,
                "w={w}: {} vs {natural}",
                pts.len()
            );
        }
        // No NaN/inf tokens ever reach the path string.
        assert!(!path.contains("NaN") && !path.contains("inf"));
    }
    // Garbage in => safe flat/zero output, never NaN.
    let m = BarMetrics::new(f32::NAN, f32::NAN);
    let path = wave_seek_path(m, f32::NAN, f32::NAN, f32::NAN);
    assert!(!path.contains("NaN") && !path.contains("inf"));
    let path = wave_seek_path(BarMetrics::new(320.0, 24.0), 0.5, f32::INFINITY, -3.0);
    assert!(!path.contains("NaN") && !path.contains("inf"));
    let layout = wave_layout(BarMetrics::new(320.0, 24.0), 5.0);
    assert!(layout.thumb_cx <= layout.track_x1 + 1e-3);
    let layout = wave_layout(BarMetrics::new(320.0, 24.0), -5.0);
    assert!(layout.thumb_cx >= layout.track_x0 - 1e-3);
    // Very tiny bars do not panic or produce inverted ranges.
    let tiny = wave_layout(BarMetrics::new(6.0, 6.0), 0.5);
    assert!(tiny.track_x0 <= tiny.track_x1);
    assert!(wave_seek_path(BarMetrics::new(6.0, 6.0), 0.5, 0.0, 2.0).is_empty());
}

// ---------------------------------------------------------------------------
// Clock: interpolation, fade, scrub, gating
// ---------------------------------------------------------------------------

fn advance(c: &mut WaveClock, start: Instant, ticks: u64) -> Instant {
    let mut t = start;
    for _ in 0..ticks {
        t += Duration::from_millis(16);
        c.tick(t);
    }
    t
}

#[test]
fn amplitude_fades_over_180ms_on_pause_and_resume() {
    assert!((FADE_SECS - 0.18).abs() < 1e-6);
    let t0 = Instant::now();
    let mut c = WaveClock::new(t0);
    c.sync(10.0, true, 1.0, 200.0, t0);
    assert!(c.needs_tick(true));
    let t = advance(&mut c, t0, 150); // 2.4 s
    assert!((c.visual_amp() - 1.0).abs() < 1e-4);
    assert!(c.phase() > 0.1);

    // Pause: phase freezes immediately, amplitude ramps down linearly in 180 ms.
    let pause_t = t;
    let paused_at = c.displayed_time(pause_t);
    c.sync(paused_at, false, 1.0, 200.0, pause_t);
    let phase_at_pause = c.phase();
    c.tick(ms(pause_t, 90));
    assert!(
        (c.visual_amp() - 0.5).abs() < 0.01,
        "amp@90ms={}",
        c.visual_amp()
    );
    assert_eq!(c.phase(), phase_at_pause);
    assert!(c.needs_tick(true), "timer must stay on during the fade");
    c.tick(ms(pause_t, 180));
    assert!(c.visual_amp().abs() < 1e-4, "flat after 180ms");
    assert!(!c.needs_tick(true), "timer sleeps once paused and flat");
    assert!(!c.needs_tick(false));
    // Long pause: still flat, still frozen, still no ticks needed.
    let late = ms(pause_t, 5_000);
    c.tick(late);
    assert_eq!(c.phase(), phase_at_pause);
    assert_eq!(c.visual_amp(), 0.0);
    assert_eq!(c.displayed_time(late), paused_at);
    assert!(!c.needs_tick(true));

    // Resume: fades back in over 180 ms; phase continues from the frozen value.
    c.sync(paused_at, true, 1.0, 200.0, late);
    let phase_resume = c.phase();
    assert!(c.needs_tick(true));
    c.tick(ms(late, 90));
    assert!((c.visual_amp() - 0.5).abs() < 0.01);
    let moved = (c.phase() - phase_resume).rem_euclid(std::f32::consts::TAU);
    assert!(moved > 0.1, "phase resumes on play: moved {moved}");
    c.tick(ms(late, 180));
    assert!((c.visual_amp() - 1.0).abs() < 1e-4);
    // Tick dt is clamped so a stalled UI thread cannot fling phase or fade.
    let p = c.phase();
    c.tick(ms(late, 10_180));
    let expected = (p + std::f32::consts::TAU * 1.25 * 0.10).rem_euclid(std::f32::consts::TAU);
    assert!((c.phase() - expected).abs() < 1e-3);
}

#[test]
fn scrub_freezes_phase_and_reduces_amplitude_smoothly() {
    assert!((SCRUB_AMPLITUDE_FACTOR - 0.52).abs() < 1e-6);
    let t0 = Instant::now();
    let dur = 200.0;
    let mut c = WaveClock::new(t0);
    c.sync(20.0, true, 1.0, dur, t0);
    let t = advance(&mut c, t0, 200); // 3.2 s, amp 1
    let phase_frozen = c.phase();
    assert!((c.visual_amp() - 1.0).abs() < 1e-4);

    c.begin_scrub(t);
    assert!(c.scrubbing());
    c.scrub_preview(0.65);
    // Some moves before the amplitude settles: phase must never advance under the cursor.
    let mut tt = t;
    for _ in 0..8 {
        tt += Duration::from_millis(16);
        c.tick(tt);
        assert_eq!(c.phase(), phase_frozen, "phase must freeze while scrubbing");
    }
    assert!((c.visual_amp() - SCRUB_AMPLITUDE_FACTOR).abs() < 1e-4);
    assert_eq!(c.displayed_fraction(tt), 0.65);
    assert!((c.displayed_time(tt) - 130.0).abs() < 1e-4);
    assert!((c.displayed_time(tt) - 0.65 * dur).abs() < 1e-4);
    let d = c.display(tt);
    assert!((d.amplitude_scale - SCRUB_AMPLITUDE_FACTOR).abs() < 1e-4);
    assert_eq!(d.phase, phase_frozen);

    // Authoritative mpv reports are ignored while scrubbing.
    c.sync(25.0, true, 1.0, dur, tt);
    assert_eq!(c.displayed_fraction(tt), 0.65);

    // Release: amplitude recovers smoothly (~86 ms from 0.52 to 1), phase resumes from frozen.
    c.end_scrub(130.0, tt);
    assert!(!c.scrubbing());
    assert!((c.displayed_time(tt) - 130.0).abs() < 1e-4);
    c.tick(ms(tt, 43));
    assert!(c.visual_amp() > 0.70 && c.visual_amp() < 0.80);
    let mut t2 = ms(tt, 43);
    for _ in 0..10 {
        t2 += Duration::from_millis(16);
        c.tick(t2);
    }
    assert!((c.visual_amp() - 1.0).abs() < 1e-4);
    let resumed = (c.phase() - phase_frozen).rem_euclid(std::f32::consts::TAU);
    assert!(
        resumed > 0.5,
        "phase resumes from the frozen value: moved {resumed}"
    );
    // Stale mpv report during the post-seek hold is ignored; clock interpolates from 130 s.
    let stale_at = ms(t2, 50);
    c.sync(21.0, true, 1.0, dur, stale_at);
    let expected = 130.0 + stale_at.saturating_duration_since(tt).as_secs_f64();
    assert!((c.displayed_time(stale_at) - expected).abs() < 0.05);
    // After the hold expires a mismatched report snaps.
    let after_hold = ms(tt, 800);
    c.sync(180.0, true, 1.0, dur, after_hold);
    assert!((c.displayed_time(after_hold) - 180.0).abs() < 1e-4);

    // Scrubbing while paused keeps the bar flat (amplitude target 0).
    let mut p = WaveClock::new(t0);
    p.sync(30.0, false, 1.0, dur, t0);
    p.begin_scrub(t0);
    p.scrub_preview(0.25);
    let tp = ms(t0, 200);
    p.tick(tp);
    assert_eq!(p.visual_amp(), 0.0);
    assert!(
        p.needs_tick(true),
        "scrubbing keeps the ticker on for path updates"
    );
    assert_eq!(p.displayed_fraction(tp), 0.25);
    p.end_scrub(50.0, tp);
    assert_eq!(p.displayed_time(tp), 50.0);
    p.tick(ms(tp, 250));
    assert!(
        !p.needs_tick(true),
        "paused + flat + not scrubbing => timer sleeps"
    );
}

#[test]
fn interpolation_soft_correction_snap_and_rate_changes() {
    let t0 = Instant::now();
    let dur = 200.0;
    let mut c = WaveClock::new(t0);
    c.sync(10.0, true, 1.0, dur, t0);
    // Pure interpolation between polls.
    assert!((c.displayed_time(ms(t0, 1_000)) - 11.0).abs() < 1e-4);
    assert!((c.displayed_fraction(ms(t0, 1_000)) - (11.0 / dur) as f32).abs() < 1e-6);

    // Small error (0.2 s < 0.35 s snap threshold): only 26% is corrected, no jump.
    c.sync(11.2, true, 1.0, dur, ms(t0, 1_000));
    let after = c.displayed_time(ms(t0, 1_000));
    assert!((after - 11.052).abs() < 1e-3, "soft correction got {after}");
    // Error converges over consecutive polls: next predicted at +1.1 s: 11.152, report 11.35.
    c.sync(11.35, true, 1.0, dur, ms(t0, 1_100));
    let second = c.displayed_time(ms(t0, 1_100));
    assert!(
        second > 11.152 && second < 11.22,
        "second soft correction {second}"
    );

    // Large error => snap (seek from elsewhere / track changed).
    let snap_t = ms(t0, 1_100);
    c.sync(80.0, true, 1.0, dur, snap_t);
    assert!((c.displayed_time(snap_t) - 80.0).abs() < 1e-4);

    // Rate change mid-play (manual speed x1.5): continuous at the switch, then 1.5x faster.
    c.set_rate(1.5, snap_t);
    assert!((c.displayed_time(snap_t) - 80.0).abs() < 1e-4);
    assert!((c.displayed_time(ms(snap_t, 1_000)) - 81.5).abs() < 1e-4);
    // A sync with the new effective rate (remix composition: 1.5 * 0.85 = 1.275) is smooth.
    c.sync(81.5, true, 1.5 * 0.85, dur, ms(snap_t, 1_000));
    assert!((c.displayed_time(ms(snap_t, 2_000)) - (81.5 + 1.275)).abs() < 1e-3);
    // Remix slow-down 0.516511 (from playback_effects tests) keeps working.
    let t2 = ms(snap_t, 1_000);
    c.sync(81.5, true, 0.516511, dur, t2);
    assert!((c.displayed_time(ms(t2, 2_000)) - (81.5 + 2.0 * 0.516511)).abs() < 1e-3);
    // Rate is sanitized (NaN => 1.0, clamped to 0.25..4.0).
    c.sync(81.5, true, f32::NAN, dur, t2);
    assert_eq!(c.rate(), 1.0);
    c.sync(81.5, true, 99.0, dur, t2);
    assert_eq!(c.rate(), 4.0);
    c.sync(81.5, true, 0.01, dur, t2);
    assert_eq!(c.rate(), 0.25);

    // Pause: position freezes; resume snaps to the newly reported mpv time.
    let t3 = ms(t2, 100);
    c.sync(81.6, false, 1.0, dur, t3);
    assert!((c.displayed_time(ms(t3, 3_000)) - 81.6).abs() < 1e-4);
    // Paused reports drift-free anchor.
    c.sync(81.6, false, 1.0, dur, ms(t3, 3_000));
    assert!((c.displayed_time(ms(t3, 4_000)) - 81.6).abs() < 1e-4);
    c.sync(90.0, true, 1.0, dur, ms(t3, 4_000));
    assert!((c.displayed_time(ms(t3, 4_000)) - 90.0).abs() < 1e-4);
    assert!((c.displayed_time(ms(t3, 5_000)) - 91.0).abs() < 1e-4);

    // Clamped to [0, duration].
    c.sync(199.5, true, 2.0, dur, ms(t3, 5_000));
    assert!((c.displayed_time(ms(t3, 6_000)) - dur).abs() < 1e-4);
    assert_eq!(c.displayed_fraction(ms(t3, 6_000)), 1.0);
    // Non-finite reports are ignored.
    let before = c.displayed_time(ms(t3, 6_000));
    c.sync(f64::NAN, true, 1.0, dur, ms(t3, 6_000));
    assert_eq!(c.displayed_time(ms(t3, 6_000)), before);
}

#[test]
fn seek_reset_track_reset_and_scrub_cancel() {
    let t0 = Instant::now();
    let dur = 240.0;
    let mut c = WaveClock::new(t0);
    c.sync(0.0, true, 1.0, dur, t0);
    advance(&mut c, t0, 250);
    assert!(c.phase() > 0.0);

    // Explicit seek snaps and holds off stale reports.
    let t = ms(t0, 5_000);
    c.seek(120.0, t);
    assert!((c.displayed_time(t) - 120.0).abs() < 1e-4);
    assert!((c.displayed_time(ms(t, 250)) - 120.25).abs() < 1e-4);
    c.sync(100.0, true, 1.0, dur, ms(t, 100)); // stale, inside hold
    assert!((c.displayed_time(ms(t, 100)) - 120.1).abs() < 1e-4);
    c.sync(120.6, true, 1.0, dur, ms(t, 700)); // after hold: error -0.1 s => soft convergence
    let tt = ms(t, 700);
    assert!((c.displayed_time(tt) - (120.7 - 0.1 * 0.26)).abs() < 0.02);

    // Track reset: position 0, phase 0, not initialized until the next mpv report.
    let rt = ms(t, 1_000);
    c.reset_for_track(rt, 180.0);
    assert_eq!(c.duration(), 180.0);
    assert_eq!(c.phase(), 0.0);
    assert_eq!(c.displayed_time(rt), 0.0);
    assert_eq!(c.displayed_fraction(rt), 0.0);
    assert!(!c.playing());
    c.sync(0.05, true, 1.0, 180.0, ms(rt, 100));
    assert!((c.displayed_time(ms(rt, 100)) - 0.05).abs() < 1e-4);
    // Start envelope is zero at 0 s, so the first frame after reset is flat even at full fade.
    let d = c.display(rt);
    assert!(d.amplitude_scale < 0.01);

    // Cancel scrub returns to the drag origin.
    let origin = c.displayed_time(ms(rt, 100));
    let ct = ms(rt, 100);
    c.begin_scrub(ct);
    c.scrub_preview(0.8);
    assert_eq!(c.displayed_fraction(ct), 0.8);
    let back = c.cancel_scrub(ms(ct, 50));
    assert!((back - origin).abs() < 1e-6);
    assert!(!c.scrubbing());
    assert!((c.displayed_time(ms(ct, 50)) - origin).abs() < 1e-4);
}

#[test]
fn timer_idle_gating_sleeps_only_when_paused_flat_or_hidden() {
    let t0 = Instant::now();
    let mut c = WaveClock::new(t0);
    assert!(!c.needs_tick(true), "fresh clock is idle");
    assert!(!c.needs_tick(false));

    // Playing => ticker on; hidden window => ticker off even while playing.
    c.sync(0.0, true, 1.0, 100.0, t0);
    assert!(c.needs_tick(true));
    assert!(!c.needs_tick(false));

    // Simulate the shared ticker loop for 0.5 s of playback.
    let mut t = t0;
    let mut on_ticks = 0u32;
    for _ in 0..31 {
        if !c.needs_tick(true) {
            break;
        }
        t += Duration::from_millis(16);
        c.tick(t);
        on_ticks += 1;
    }
    assert_eq!(on_ticks, 31);

    // Pause: ticker stays on only for the 180 ms fade-out (ceil(180/16) = 12 ticks).
    let paused_at = c.displayed_time(t);
    c.sync(paused_at, false, 1.0, 100.0, t);
    let mut fade_ticks = 0u32;
    while c.needs_tick(true) {
        t += Duration::from_millis(16);
        c.tick(t);
        fade_ticks += 1;
        assert!(fade_ticks < 40, "fade did not settle");
    }
    assert_eq!(fade_ticks, 12);
    assert_eq!(c.visual_amp(), 0.0);
    // Idle: no ticks for minutes of wall time.
    let far = ms(t, 120_000);
    assert!(!c.needs_tick(true));
    c.tick(far);
    assert!(!c.needs_tick(true));

    // Scrubbing from idle switches the ticker on for live preview path updates.
    let st = ms(t, 130_000);
    c.begin_scrub(st);
    assert!(c.needs_tick(true));
    c.scrub_preview(0.4);
    c.end_scrub(40.0, ms(st, 100));
    t = advance(&mut c, ms(st, 100), 1);
    assert!(!c.needs_tick(true), "paused after scrub => sleeps again");
    // Hidden while scrubbing also gates the ticker off.
    c.begin_scrub(ms(t, 10));
    assert!(!c.needs_tick(false));

    // Resume playback: ticker wakes immediately.
    c.end_scrub(40.0, ms(t, 100));
    c.sync(40.0, true, 1.0, 100.0, ms(t, 100));
    assert!(c.needs_tick(true));
}

// ---------------------------------------------------------------------------
// Headless Skia render tests
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Px {
    r: u8,
    g: u8,
    b: u8,
    a: u8,
}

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

fn solid_image(w: u32, h: u32, r: u8, g: u8, b: u8) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    for (i, px) in buffer.make_mut_slice().iter_mut().enumerate() {
        let t = (i as u32 % w) as f32 / w as f32;
        *px = Rgba8Pixel {
            r: (r as f32 * (0.65 + 0.35 * t)) as u8,
            g: (g as f32 * (0.75 + 0.25 * (1.0 - t))) as u8,
            b: (b as f32 * (0.7 + 0.3 * t)) as u8,
            a: 255,
        };
    }
    Image::from_rgba8(buffer)
}

fn format_duration(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

fn snapshot(ui: &AppWindow) -> (u32, u32, Vec<Px>) {
    let shot = ui.window().take_snapshot().expect("render app snapshot");
    let px = shot
        .as_slice()
        .iter()
        .map(|p| Px {
            r: p.r,
            g: p.g,
            b: p.b,
            a: p.a,
        })
        .collect();
    (shot.width(), shot.height(), px)
}

fn snapshot_island(island: &IslandWindow) -> (u32, u32, Vec<Px>) {
    let shot = island
        .window()
        .take_snapshot()
        .expect("render island snapshot");
    let px = shot
        .as_slice()
        .iter()
        .map(|p| Px {
            r: p.r,
            g: p.g,
            b: p.b,
            a: p.a,
        })
        .collect();
    (shot.width(), shot.height(), px)
}

fn wave_dump_dir() -> Option<PathBuf> {
    std::env::var_os("AIRA_WAVE_SEEK_DUMP").map(PathBuf::from)
}

/// Accent-like pixels (default theme primary #FDC5E2 and its antialiased blends over a dark
/// background / black Zen scrim). Deliberately excludes white/gray text and track colors.
fn is_accent(p: Px) -> bool {
    let r = p.r as i32;
    let g = p.g as i32;
    let b = p.b as i32;
    r > 110 && r - g > 22 && b - g > 10
}

fn accent_points(px: &[Px], w: u32, h: u32, region: (u32, u32, u32, u32)) -> Vec<(u32, u32)> {
    let (x0, y0, x1, y1) = region;
    let mut pts = Vec::new();
    for y in y0.min(h)..y1.min(h) {
        for x in x0.min(w)..x1.min(w) {
            if is_accent(px[(y * w + x) as usize]) {
                pts.push((x, y));
            }
        }
    }
    pts
}

fn mean_y(pts: &[(u32, u32)]) -> f32 {
    pts.iter().map(|p| p.1 as f32).sum::<f32>() / pts.len().max(1) as f32
}

fn max_dev(pts: &[(u32, u32)], cy: f32) -> f32 {
    pts.iter()
        .map(|p| (p.1 as f32 - cy).abs())
        .fold(0.0, f32::max)
}

fn x_extent(pts: &[(u32, u32)]) -> (u32, u32) {
    let mut min_x = u32::MAX;
    let mut max_x = 0u32;
    for (x, _) in pts {
        min_x = min_x.min(*x);
        max_x = max_x.max(*x);
    }
    (min_x, max_x)
}

fn white_pixels_in_band(px: &[Px], w: u32, region: (u32, u32, u32, u32)) -> usize {
    let (x0, y0, x1, y1) = region;
    let mut count = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            let p = px[(y * w + x) as usize];
            if p.r > 235 && p.g > 235 && p.b > 235 && p.a > 200 {
                count += 1;
            }
        }
    }
    count
}

fn push_main(
    ui: &AppWindow,
    metrics: &std::cell::RefCell<HashMap<String, BarMetrics>>,
    clock: &WaveClock,
    now: Instant,
) {
    let d = clock.display(now);
    ui.set_position(d.fraction);
    ui.set_position_text(format_duration(d.time_secs.max(0.0) as u32).into());
    // Let text-dependent layout publish fresh bar metrics before generating paths.
    // Do not hold a metrics borrow while rendering: the callback updates this cell.
    let _ = snapshot(ui);
    let metrics = metrics.borrow();
    if let Some(m) = metrics.get("mini") {
        ui.set_wave_path_mini(clock.render_path(*m, now).into());
    }
    if let Some(m) = metrics.get("np") {
        ui.set_wave_path_np(clock.render_path(*m, now).into());
    }
    if let Some(m) = metrics.get("zen") {
        ui.set_wave_path_zen(clock.render_path(*m, now).into());
    }
    if let Some(m) = metrics.get("fs") {
        ui.set_wave_path_fs(clock.render_path(*m, now).into());
    }
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
}

/// Deterministic "currently playing at `target_time` with full fade and phase N seconds in".
fn playing_clock(target_time: f64, dur: f64, ticks: u64) -> (WaveClock, Instant) {
    let base = Instant::now();
    let elapsed = ticks as f64 * 0.016;
    let mut c = WaveClock::new(base);
    c.sync(target_time - elapsed, true, 1.0, dur, base);
    let mut t = base;
    for _ in 0..ticks {
        t += Duration::from_millis(16);
        c.tick(t);
    }
    (c, t)
}

fn paused_clock(time: f64, dur: f64) -> (WaveClock, Instant) {
    let base = Instant::now();
    let mut c = WaveClock::new(base);
    c.sync(time, false, 1.0, dur, base);
    c.tick(base);
    (c, base)
}

fn scrubbing_clock(target_time: f64, dur: f64, ticks: u64, preview: f32) -> (WaveClock, Instant) {
    let (mut c, mut t) = playing_clock(target_time, dur, ticks);
    c.begin_scrub(t);
    c.scrub_preview(preview);
    for _ in 0..8 {
        t += Duration::from_millis(16);
        c.tick(t);
    }
    (c, t)
}

fn dump_crop(
    dir: &Option<PathBuf>,
    name: &str,
    px: &[Px],
    w: u32,
    h: u32,
    crop: (u32, u32, u32, u32),
) {
    let Some(dir) = dir else { return };
    let _ = h;
    let (x0, y0, x1, y1) = crop;
    let cw = x1.saturating_sub(x0);
    let ch = y1.saturating_sub(y0);
    let mut out = Vec::with_capacity((cw * ch) as usize);
    for y in y0..y1 {
        for x in x0..x1 {
            out.push(px[(y * w + x) as usize]);
        }
    }
    fs::create_dir_all(dir).expect("create wave evidence dir");
    write_png(&dir.join(name), cw, ch, &out).expect("write wave snapshot png");
}

// Minimal dependency-free PNG writer (stored zlib blocks) for optional evidence dumps.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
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

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn write_png(path: &Path, w: u32, h: u32, px: &[Px]) -> std::io::Result<()> {
    let mut raw = Vec::with_capacity(((w as usize) * 4 + 1) * h as usize);
    for y in 0..h {
        raw.push(0);
        for x in 0..w {
            let p = px[(y * w + x) as usize];
            raw.extend_from_slice(&[p.r, p.g, p.b, p.a]);
        }
    }
    let mut zlib = vec![0x78, 0x01];
    let mut chunks = raw.chunks(65535).peekable();
    while let Some(chunk) = chunks.next() {
        let last = chunks.peek().is_none();
        zlib.push(if last { 1 } else { 0 });
        let len = chunk.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(chunk);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut out = Vec::new();
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    png_chunk(&mut out, b"IHDR", &ihdr);
    png_chunk(&mut out, b"IDAT", &zlib);
    png_chunk(&mut out, b"IEND", &[]);
    fs::write(path, out)
}

fn build_app(metrics: &std::rc::Rc<std::cell::RefCell<HashMap<String, BarMetrics>>>) -> AppWindow {
    let ui = AppWindow::new().expect("create AppWindow");
    let sink = metrics.clone();
    ui.on_wave_metrics(move |id, width, height| {
        if let Ok(mut m) = sink.try_borrow_mut() {
            m.insert(id.as_str().to_string(), BarMetrics::new(width, height));
        }
    });
    ui.set_now_visible(true);
    ui.set_now_track_id("track-wave".into());
    ui.set_now_title("Midnight Wave".into());
    ui.set_now_subtitle("Aira Sound System".into());
    ui.set_now_artist("Aira Sound System".into());
    ui.set_now_album("Streaming Sessions".into());
    ui.set_now_cover(solid_image(96, 96, 40, 150, 170));
    ui.set_np_tab("queue".into());
    ui.set_is_playing(true);
    ui.set_position(0.42);
    ui.set_position_text("1:40".into());
    ui.set_duration_text("4:00".into());
    ui.set_volume(0.6);
    ui.set_shuffle_on(false);
    ui.show().expect("show AppWindow");
    ui.window().set_size(LogicalSize::new(1300.0, 818.0));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    ui
}

#[derive(Clone, Copy)]
struct BarGeom {
    x0: f32,
    w: f32,
    pad: f32,
    thumb_r: f32,
    gap: f32,
}

impl BarGeom {
    fn new(metrics: BarMetrics, x0: f32) -> Self {
        let s = metrics.style();
        Self {
            x0,
            w: metrics.width,
            pad: s.side_padding,
            thumb_r: s.thumb * 0.5,
            gap: THUMB_GAP_PX,
        }
    }
    fn thumb_cx(&self, frac: f32) -> f32 {
        self.x0 + self.pad + (self.w - 2.0 * self.pad) * frac
    }
    fn wave_end(&self, frac: f32) -> f32 {
        (self.thumb_cx(frac) - self.thumb_r - self.gap).max(self.x0 + self.pad)
    }
    fn bar_right(&self) -> f32 {
        self.x0 + self.w
    }
}

/// Locate the left-end thumb by comparing two otherwise identical endpoint frames.
/// Text and reaction buttons now share the row, so font metrics determine the bar's x.
fn locate_bar(
    zero: &[Px],
    end: &[Px],
    w: u32,
    h: u32,
    search: (u32, u32, u32, u32),
    metrics: BarMetrics,
) -> (BarGeom, (u32, u32, u32, u32)) {
    let points: Vec<_> = accent_points(zero, w, h, search)
        .into_iter()
        .filter(|&(x, y)| !is_accent(end[(y * w + x) as usize]))
        .collect();
    assert!(
        points.len() > 15,
        "left endpoint thumb missing in {search:?}"
    );
    let (left, right) = x_extent(&points);
    let top = points.iter().map(|p| p.1).min().unwrap();
    let bottom = points.iter().map(|p| p.1).max().unwrap();
    let style = metrics.style();
    assert!(
        (right - left) as f32 <= style.thumb + 2.0,
        "unexpected endpoint width"
    );
    assert!(
        (bottom - top) as f32 <= style.thumb + 2.0,
        "unexpected endpoint height"
    );
    let cx = (left + right + 1) as f32 / 2.0;
    let cy = (top + bottom + 1) as f32 / 2.0;
    let geom = BarGeom::new(metrics, cx - style.side_padding);
    assert!(geom.x0 >= 0.0 && geom.bar_right() <= w as f32);
    let region = (
        geom.x0.floor() as u32,
        (cy - metrics.height / 2.0).floor().max(0.0) as u32,
        geom.bar_right().ceil() as u32,
        (cy + metrics.height / 2.0).ceil().min(h as f32) as u32,
    );
    (geom, region)
}

fn locate_mini(
    ui: &AppWindow,
    metrics: &std::cell::RefCell<HashMap<String, BarMetrics>>,
    clock: &WaveClock,
    now: Instant,
) -> (BarGeom, (u32, u32, u32, u32)) {
    ui.set_wave_path_mini("".into());
    ui.set_position(0.0);
    let (w, h, zero) = snapshot(ui);
    ui.set_position(1.0);
    let (_, _, end) = snapshot(ui);
    let geometry = locate_bar(
        &zero,
        &end,
        w,
        h,
        (430, 734, 880, 818),
        metrics.borrow()["mini"],
    );
    push_main(ui, metrics, clock, now);
    geometry
}

/// Accent pixels of the played wave only (thumb columns excluded).
fn wave_band(
    px: &[Px],
    w: u32,
    h: u32,
    region: (u32, u32, u32, u32),
    geom: &BarGeom,
    frac: f32,
) -> Vec<(u32, u32)> {
    let end = geom.wave_end(frac);
    let start = geom.x0 + geom.pad - 3.0;
    let mut pts = accent_points(px, w, h, region);
    pts.retain(|(x, _)| {
        let xf = *x as f32;
        xf >= start && xf <= end + 1.0
    });
    pts
}

/// Accent pixels of the round thumb only.
fn thumb_band(
    px: &[Px],
    w: u32,
    h: u32,
    region: (u32, u32, u32, u32),
    geom: &BarGeom,
    frac: f32,
) -> Vec<(u32, u32)> {
    let cx = geom.thumb_cx(frac);
    let mut pts = accent_points(px, w, h, region);
    pts.retain(|(x, _)| {
        let xf = *x as f32;
        xf >= cx - geom.thumb_r - 2.0 && xf <= cx + geom.thumb_r + 2.0
    });
    pts
}

/// Measure the flat played line: (center_y, max deviation, accent pixel count).
fn flat_measure(
    px: &[Px],
    w: u32,
    h: u32,
    region: (u32, u32, u32, u32),
    geom: &BarGeom,
    frac: f32,
) -> (f32, f32, usize) {
    let pts = wave_band(px, w, h, region, geom, frac);
    assert!(
        pts.len() > 50,
        "flat played line has too few accent pixels: {}",
        pts.len()
    );
    let cy = mean_y(&pts);
    let dev = max_dev(&pts, cy);
    (cy, dev, pts.len())
}

/// Check the round thumb is centered on `frac`, has the expected radius and is accent-colored.
fn check_thumb(
    px: &[Px],
    w: u32,
    h: u32,
    region: (u32, u32, u32, u32),
    geom: &BarGeom,
    frac: f32,
    center: f32,
) {
    let mut pts = thumb_band(px, w, h, region, geom, frac);
    // The bar region may include other accent controls below/above (e.g. the Play FAB);
    // restrict to the thumb's own vertical band around the wave baseline.
    pts.retain(|(_, y)| (*y as f32 - center).abs() <= geom.thumb_r + 2.4);
    assert!(pts.len() > 30, "thumb accent pixels: {}", pts.len());
    let (min_x, max_x) = x_extent(&pts);
    let cx = geom.thumb_cx(frac);
    let exp_min = cx - geom.thumb_r;
    let exp_max = cx + geom.thumb_r;
    assert!(
        (min_x as f32 - exp_min).abs() <= 2.6,
        "thumb left edge {min_x} vs {exp_min}"
    );
    assert!(
        (max_x as f32 - exp_max).abs() <= 2.6,
        "thumb right edge {max_x} vs {exp_max}"
    );
    let dev = max_dev(&pts, center);
    let min_y = pts.iter().map(|p| p.1).min().unwrap_or(0);
    let max_y = pts.iter().map(|p| p.1).max().unwrap_or(0);
    assert!(
        dev >= geom.thumb_r - 1.8 && dev <= geom.thumb_r + 2.4,
        "thumb radius {dev} vs {} at cx={cx} y=[{min_y}..{max_y}] center={center} region={region:?}",
        geom.thumb_r
    );
}

fn accent_max_x_all(px: &[Px], w: u32, h: u32, region: (u32, u32, u32, u32)) -> u32 {
    x_extent(&accent_points(px, w, h, region)).1
}

#[test]
fn wave_seekbar_headless_render_and_pointer_states() {
    init_backend();
    let dump = wave_dump_dir();
    let metrics = std::rc::Rc::new(std::cell::RefCell::new(HashMap::new()));
    let ui = build_app(&metrics);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    let mini_metrics = {
        let m = metrics.borrow();
        *m.get("mini")
            .unwrap_or_else(|| panic!("mini metrics missing: {m:?}"))
    };
    assert!(
        (mini_metrics.height - 18.0).abs() < 0.01,
        "mini bar height {mini_metrics:?}"
    );
    assert!(
        mini_metrics.width > 240.0 && mini_metrics.width < 340.0,
        "mini bar width {mini_metrics:?}"
    );

    let dur = 240.0_f64;
    ui.set_position(0.0);
    let (w, h, zero) = snapshot(&ui);
    ui.set_position(1.0);
    let (_, _, end) = snapshot(&ui);
    let (mini_geom, mini_region) =
        locate_bar(&zero, &end, w, h, (430, 734, 880, 818), mini_metrics);
    let mini_x0 = mini_geom.x0;

    // --- Mini player timeline: paused => perfectly flat played line + round thumb at 42% ---
    let (flat, t_flat) = paused_clock(100.8, dur);
    push_main(&ui, &metrics, &flat, t_flat);
    let (w, h, flat_px) = snapshot(&ui);
    assert_eq!((w, h), (1300, 818));
    dump_crop(
        &dump,
        "mini_paused_flat.png",
        &flat_px,
        w,
        h,
        (430, 782, 880, 818),
    );
    dump_crop(
        &dump,
        "mini_bar_paused_flat.png",
        &flat_px,
        w,
        h,
        (0, 734, 1300, 818),
    );
    let (mini_center, mini_flat_dev, mini_flat_count) =
        flat_measure(&flat_px, w, h, mini_region, &mini_geom, 0.42);
    assert!(
        mini_center > 760.0 && mini_center < 810.0,
        "mini bar center {mini_center}"
    );
    assert!(
        mini_flat_dev <= 3.2,
        "paused mini bar must be flat: dev {mini_flat_dev}"
    );
    assert!(mini_flat_count > 70);
    check_thumb(&flat_px, w, h, mini_region, &mini_geom, 0.42, mini_center);
    let flat_wave = wave_band(&flat_px, w, h, mini_region, &mini_geom, 0.42);
    let (flat_min_x, flat_max_x) = x_extent(&flat_wave);
    assert!(
        (flat_min_x as f32 - (mini_x0 + mini_geom.pad - 1.8)).abs() <= 2.6,
        "played line start {flat_min_x}"
    );
    assert!(
        (flat_max_x as f32 - mini_geom.wave_end(0.42)).abs() <= 2.6,
        "played line end {flat_max_x} vs {}",
        mini_geom.wave_end(0.42)
    );

    // --- Playing: sinusoid with visible crests/troughs, anchored at zero on the left ---
    let (playing, t_play) = playing_clock(100.8, dur, 220);
    assert_eq!(playing.display(t_play).fraction, 0.42);
    push_main(&ui, &metrics, &playing, t_play);
    let (w, h, play_px) = snapshot(&ui);
    dump_crop(
        &dump,
        "mini_playing.png",
        &play_px,
        w,
        h,
        (430, 782, 880, 818),
    );
    dump_crop(
        &dump,
        "mini_bar_playing.png",
        &play_px,
        w,
        h,
        (0, 734, 1300, 818),
    );
    let play_wave = wave_band(&play_px, w, h, mini_region, &mini_geom, 0.42);
    assert!(
        play_wave.len() > 120,
        "wave accent pixels: {}",
        play_wave.len()
    );
    let play_dev = max_dev(&play_wave, mini_center);
    assert!(
        play_dev >= 4.5 && play_dev <= 9.6,
        "playing wave amplitude out of range: {play_dev}"
    );
    assert!(
        play_wave
            .iter()
            .any(|(_, y)| (*y as f32) < mini_center - 4.0),
        "no crest above center"
    );
    assert!(
        play_wave
            .iter()
            .any(|(_, y)| (*y as f32) > mini_center + 4.0),
        "no trough below center"
    );
    check_thumb(&play_px, w, h, mini_region, &mini_geom, 0.42, mini_center);

    // Regression: the flat unplayed track must never paint behind the played wave. Render a
    // 0%-progress reference frame (track spans the whole bar) and compare each played column
    // where the wave is away from the center line: the center pixel must show the bar
    // background, not the grey track color.
    ui.set_position(0.0);
    ui.set_wave_path_mini("".into());
    let (_, _, ref_px) = snapshot(&ui);
    let cyi = mini_center.round() as i32;
    let x_play_start = (mini_x0 + mini_geom.pad + 8.0).ceil() as u32;
    let x_play_end = (mini_geom.wave_end(0.42) - 4.0).floor() as u32;
    let mut inspected = 0u32;
    let mut dirty = 0u32;
    for x in x_play_start..=x_play_end {
        let stroke_at_center = ((cyi - 1)..=(cyi + 1)).any(|y| {
            let p = play_px[(y as u32 * w + x) as usize];
            is_accent(p)
        });
        if stroke_at_center {
            continue;
        }
        let center_px = play_px[(cyi as u32 * w + x) as usize];
        let track_px = ref_px[(cyi as u32 * w + x) as usize];
        let bg_px = ref_px[((cyi - 8) as u32 * w + x) as usize];
        let dist = |a: Px, b: Px| {
            (a.r as i32 - b.r as i32).abs()
                + (a.g as i32 - b.g as i32).abs()
                + (a.b as i32 - b.b as i32).abs()
        };
        inspected += 1;
        let looks_like_track =
            dist(track_px, bg_px) >= 12 && dist(center_px, track_px) < dist(center_px, bg_px);
        if looks_like_track || dist(center_px, bg_px) > 10 {
            dirty += 1;
        }
    }
    assert!(
        inspected >= 12,
        "expected at least 12 wave-separated played columns, inspected {inspected}"
    );
    assert_eq!(
        dirty, 0,
        "flat track shows through the played wave region in {dirty}/{inspected} columns"
    );
    push_main(&ui, &metrics, &playing, t_play);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));

    // Left edge: first sample anchored on the baseline, no clipped half-amplitude start.
    let play_all = accent_points(&play_px, w, h, mini_region);
    let (_, play_max_x) = x_extent(&play_all);
    let exp_thumb_right = mini_geom.thumb_cx(0.42) + mini_geom.thumb_r;
    assert!(
        (play_max_x as f32 - exp_thumb_right).abs() <= 2.8,
        "thumb right edge {play_max_x} vs {exp_thumb_right}"
    );
    // Left edge: first sample anchored on the baseline, no clipped half-amplitude start.
    let anchor_pts: Vec<(u32, u32)> = play_wave
        .iter()
        .copied()
        .filter(|(x, _)| (*x as f32) <= mini_x0 + mini_geom.pad + 5.0)
        .collect();
    assert!(
        !anchor_pts.is_empty(),
        "no accent pixels at the wave anchor"
    );
    let anchor_dev = max_dev(&anchor_pts, mini_center);
    assert!(
        anchor_dev <= 3.8,
        "wave must start on the baseline at the left edge: dev {anchor_dev}"
    );
    assert!(
        anchor_dev + 1.5 < play_dev,
        "anchor ({anchor_dev}) vs crests ({play_dev})"
    );
    // Unplayed tail: flat track with no accent, remaining inside the right padding.
    let cyi = mini_center.round() as u32;
    let track_like = ((play_max_x + 12)..(mini_geom.bar_right() as u32 - 10))
        .filter(|x| {
            let p = play_px[(cyi * w + *x) as usize];
            p.r > 45 && p.r < 150 && (p.r as i32 - p.g as i32).abs() < 25 && p.b >= p.r
        })
        .count();
    assert!(track_like > 60, "unplayed flat track missing: {track_like}");

    // --- Scrubbing: frozen phase, ~52% amplitude, thumb follows the preview cursor ---
    let (scrub, t_scrub) = scrubbing_clock(100.8, dur, 220, 0.66);
    assert_eq!(
        scrub.phase(),
        playing.phase(),
        "scrub preview must not drift the phase"
    );
    push_main(&ui, &metrics, &scrub, t_scrub);
    let (mini_geom, mini_region) = locate_mini(&ui, &metrics, &scrub, t_scrub);
    let (w, h, scrub_px) = snapshot(&ui);
    dump_crop(
        &dump,
        "mini_scrubbing.png",
        &scrub_px,
        w,
        h,
        (430, 782, 880, 818),
    );
    let scrub_wave = wave_band(&scrub_px, w, h, mini_region, &mini_geom, 0.66);
    let scrub_dev = max_dev(&scrub_wave, mini_center);
    assert!(
        scrub_dev >= 2.4 && scrub_dev <= 6.4,
        "scrub amplitude must be reduced (~52%): {scrub_dev}"
    );
    assert!(
        scrub_dev + 0.8 < play_dev,
        "scrub ({scrub_dev}) must be visibly smaller than playing ({play_dev})"
    );
    check_thumb(&scrub_px, w, h, mini_region, &mini_geom, 0.66, mini_center);
    let scrub_all = accent_points(&scrub_px, w, h, mini_region);
    let (_, scrub_max_x) = x_extent(&scrub_all);
    let exp_scrub_right = mini_geom.thumb_cx(0.66) + mini_geom.thumb_r;
    assert!(
        (scrub_max_x as f32 - exp_scrub_right).abs() <= 2.8,
        "thumb must follow cursor: {scrub_max_x} vs {exp_scrub_right}"
    );
    assert!(
        scrub_max_x > play_max_x + 50,
        "preview thumb did not move right"
    );

    // --- End of track: gentle taper toward flat, thumb inside the padded bar ---
    let (tail, t_tail) = playing_clock(dur * 0.999, dur, 220);
    assert!(
        tail.display(t_tail).amplitude_scale < 0.2,
        "end taper scale {}",
        tail.display(t_tail).amplitude_scale
    );
    push_main(&ui, &metrics, &tail, t_tail);
    let (mini_geom, mini_region) = locate_mini(&ui, &metrics, &tail, t_tail);
    let (w, h, tail_px) = snapshot(&ui);
    dump_crop(
        &dump,
        "mini_end_taper.png",
        &tail_px,
        w,
        h,
        (520, 782, 880, 818),
    );
    let tail_wave = wave_band(&tail_px, w, h, mini_region, &mini_geom, 0.999);
    let tail_dev = max_dev(&tail_wave, mini_center);
    assert!(
        tail_dev <= 4.2,
        "end taper should be nearly flat: {tail_dev}"
    );
    check_thumb(&tail_px, w, h, mini_region, &mini_geom, 0.999, mini_center);
    let tail_max_x = accent_max_x_all(&tail_px, w, h, mini_region);
    assert!(
        tail_max_x as f32 <= mini_geom.bar_right() + 1.0,
        "thumb clipped at the right edge: {tail_max_x} > {}",
        mini_geom.bar_right()
    );

    // --- Exactly 100%: completely flat tail, thumb still 3 px inside the right edge ---
    let (done, t_done) = playing_clock(dur, dur, 220);
    assert_eq!(done.display(t_done).fraction, 1.0);
    push_main(&ui, &metrics, &done, t_done);
    let (mini_geom, mini_region) = locate_mini(&ui, &metrics, &done, t_done);
    let (w, h, done_px) = snapshot(&ui);
    dump_crop(
        &dump,
        "mini_end_100.png",
        &done_px,
        w,
        h,
        (520, 782, 880, 818),
    );
    let done_region = mini_region;
    let done_wave = wave_band(&done_px, w, h, done_region, &mini_geom, 1.0);
    let done_dev = max_dev(&done_wave, mini_center);
    assert!(
        done_dev <= 3.2,
        "at 100% the played line must be flat: {done_dev}"
    );
    check_thumb(&done_px, w, h, done_region, &mini_geom, 1.0, mini_center);
    let done_max_x = accent_max_x_all(&done_px, w, h, done_region);
    assert!(
        done_max_x as f32 <= mini_geom.bar_right() + 1.0,
        "100% thumb clipped: {done_max_x} vs {}",
        mini_geom.bar_right()
    );
    assert!(
        done_max_x as f32 >= mini_geom.bar_right() - 4.5,
        "100% thumb should sit at the right padding: {done_max_x} vs {}",
        mini_geom.bar_right()
    );

    // --- Pointer interaction on the real Slint TouchArea (press / drag / release) ---
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    {
        let e = events.clone();
        ui.on_seek_start(move || e.borrow_mut().push("start".into()));
    }
    {
        let e = events.clone();
        ui.on_seek_preview(move |v| e.borrow_mut().push(format!("preview:{v:.3}")));
    }
    {
        let e = events.clone();
        ui.on_seek_end(move |v| e.borrow_mut().push(format!("end:{v:.3}")));
    }
    let press_x = mini_geom.thumb_cx(0.5);
    let y = mini_center;
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: LogicalPosition::new(press_x, y),
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    let drag_x = press_x + 80.0;
    ui.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(drag_x, y + 10.0),
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: LogicalPosition::new(drag_x, y + 10.0),
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    let ev = events.borrow().clone();
    assert_eq!(
        ev.len(),
        4,
        "expected start, preview, preview, end; got {ev:?}"
    );
    assert_eq!(ev[0], "start");
    let parse_v = |s: &str| s.split(':').nth(1).unwrap().parse::<f32>().unwrap();
    let p1 = parse_v(&ev[1]);
    let p2 = parse_v(&ev[2]);
    let p3 = parse_v(&ev[3]);
    assert!(
        (p1 - 0.5).abs() < 0.02,
        "click-to-seek preview at cursor: {p1}"
    );
    assert!(p2 > p1 + 0.2, "drag preview must follow the cursor: {p2}");
    assert!(
        (p3 - p2).abs() < 0.02,
        "release commits the final drag position: {p3}"
    );
    assert!(p3 < 0.95);

    // --- Maximized Now Playing panel bar (theme tokens, 24 px) ---
    ui.set_now_maximized(true);
    ui.set_position_text("1:40".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(260));
    let _ = snapshot(&ui);
    let np_metrics = {
        let m = metrics.borrow();
        *m.get("np")
            .unwrap_or_else(|| panic!("np metrics missing: {m:?}"))
    };
    assert!(
        (np_metrics.height - 24.0).abs() < 0.01,
        "np bar height {np_metrics:?}"
    );
    assert!(
        np_metrics.width > 280.0 && np_metrics.width < 420.0,
        "np bar width {np_metrics:?}"
    );
    ui.set_position(0.0);
    ui.set_wave_path_np("".into());
    let (w, h, zero) = snapshot(&ui);
    ui.set_position(1.0);
    let (_, _, end) = snapshot(&ui);
    let (np_geom, np_region) = locate_bar(&zero, &end, w, h, (30, 400, 570, 780), np_metrics);
    push_main(&ui, &metrics, &flat, t_flat);
    let (w, h, np_flat_px) = snapshot(&ui);
    dump_crop(
        &dump,
        "np_max_paused.png",
        &np_flat_px,
        w,
        h,
        (30, 560, 570, 734),
    );
    let (np_center, np_flat_dev, _) = flat_measure(&np_flat_px, w, h, np_region, &np_geom, 0.42);
    assert!(
        np_center > 400.0 && np_center < 780.0,
        "np bar center {np_center}"
    );
    assert!(np_flat_dev <= 3.2, "np paused bar flat: {np_flat_dev}");
    check_thumb(&np_flat_px, w, h, np_region, &np_geom, 0.42, np_center);

    push_main(&ui, &metrics, &playing, t_play);
    let (w, h, np_play_px) = snapshot(&ui);
    dump_crop(
        &dump,
        "np_max_playing.png",
        &np_play_px,
        w,
        h,
        (30, 560, 570, 734),
    );
    let np_wave = wave_band(&np_play_px, w, h, np_region, &np_geom, 0.42);
    let np_play_dev = max_dev(&np_wave, np_center);
    assert!(
        np_play_dev >= 4.5 && np_play_dev <= 9.6,
        "np wave spread {np_play_dev}"
    );
    check_thumb(&np_play_px, w, h, np_region, &np_geom, 0.42, np_center);
    ui.set_now_maximized(false);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(240));

    // --- Zen fullscreen player: theme accent wave over the dark backdrop ---
    ui.set_app_fullscreen(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));
    let zen_metrics = {
        let m = metrics.borrow();
        *m.get("zen")
            .unwrap_or_else(|| panic!("zen metrics missing: {m:?}"))
    };
    assert!(
        (zen_metrics.height - 24.0).abs() < 0.01,
        "zen bar height {zen_metrics:?}"
    );
    assert!(
        zen_metrics.width > 1000.0 && zen_metrics.width < 1120.0,
        "zen bar width {zen_metrics:?}"
    );
    ui.set_position(0.0);
    ui.set_wave_path_zen("".into());
    let (w, h, zero) = snapshot(&ui);
    ui.set_position(1.0);
    let (_, _, end) = snapshot(&ui);
    let (zen_geom, zen_region) = locate_bar(&zero, &end, w, h, (20, 500, 1280, 818), zen_metrics);
    push_main(&ui, &metrics, &flat, t_flat);
    let (w, h, zen_flat_px) = snapshot(&ui);
    dump_crop(
        &dump,
        "zen_paused.png",
        &zen_flat_px,
        w,
        h,
        (28, 604, 1272, 684),
    );
    let (zen_center, zen_flat_dev, zen_flat_count) =
        flat_measure(&zen_flat_px, w, h, zen_region, &zen_geom, 0.42);
    assert!(
        zen_flat_count > 250,
        "zen flat accent pixels: {zen_flat_count} (wrong colors or bar missing)"
    );
    assert!(zen_flat_dev <= 3.3, "zen paused flat: {zen_flat_dev}");
    check_thumb(&zen_flat_px, w, h, zen_region, &zen_geom, 0.42, zen_center);

    push_main(&ui, &metrics, &playing, t_play);
    let (w, h, zen_play_px) = snapshot(&ui);
    dump_crop(
        &dump,
        "zen_playing.png",
        &zen_play_px,
        w,
        h,
        (28, 604, 1272, 684),
    );
    let zen_wave = wave_band(&zen_play_px, w, h, zen_region, &zen_geom, 0.42);
    let zen_play_dev = max_dev(&zen_wave, zen_center);
    assert!(
        zen_play_dev >= 4.5 && zen_play_dev <= 9.8,
        "zen wave spread {zen_play_dev}"
    );
    check_thumb(&zen_play_px, w, h, zen_region, &zen_geom, 0.42, zen_center);
    ui.set_app_fullscreen(false);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));

    // --- Fullscreen lyrics overlay: theme primary / outline-variant, no white constants ---
    ui.set_show_fullscreen_lyrics(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));
    let fs_metrics = {
        let m = metrics.borrow();
        *m.get("fs")
            .unwrap_or_else(|| panic!("fs metrics missing: {m:?}"))
    };
    assert!(
        (fs_metrics.height - 22.0).abs() < 0.01,
        "fs bar height {fs_metrics:?}"
    );
    assert!(
        fs_metrics.width > 1040.0 && fs_metrics.width < 1140.0,
        "fs bar width {fs_metrics:?}"
    );
    ui.set_position(0.0);
    ui.set_wave_path_fs("".into());
    let (w, h, zero) = snapshot(&ui);
    ui.set_position(1.0);
    let (_, _, end) = snapshot(&ui);
    let (fs_geom, fs_region) = locate_bar(&zero, &end, w, h, (30, 600, 1270, 800), fs_metrics);
    push_main(&ui, &metrics, &flat, t_flat);
    let (w, h, fs_flat_px) = snapshot(&ui);
    dump_crop(
        &dump,
        "fs_lyrics_paused.png",
        &fs_flat_px,
        w,
        h,
        (40, 672, 1260, 768),
    );
    let (fs_center, fs_flat_dev, fs_flat_count) =
        flat_measure(&fs_flat_px, w, h, fs_region, &fs_geom, 0.42);
    assert!(
        fs_flat_count > 250,
        "fs flat accent pixels: {fs_flat_count}"
    );
    assert!(fs_flat_dev <= 3.3, "fs paused flat: {fs_flat_dev}");
    let fs_band = (
        (fs_geom.x0 + 4.0) as u32,
        (fs_center - 11.0) as u32,
        (fs_geom.bar_right() - 4.0) as u32,
        (fs_center + 11.0) as u32,
    );
    assert_eq!(
        white_pixels_in_band(&fs_flat_px, w, fs_band),
        0,
        "fullscreen bar band must use theme colors, not white constants"
    );
    check_thumb(&fs_flat_px, w, h, fs_region, &fs_geom, 0.42, fs_center);

    push_main(&ui, &metrics, &playing, t_play);
    let (w, h, fs_play_px) = snapshot(&ui);
    dump_crop(
        &dump,
        "fs_lyrics_playing.png",
        &fs_play_px,
        w,
        h,
        (40, 672, 1260, 768),
    );
    let fs_wave = wave_band(&fs_play_px, w, h, fs_region, &fs_geom, 0.42);
    let fs_play_dev = max_dev(&fs_wave, fs_center);
    assert!(
        fs_play_dev >= 4.2 && fs_play_dev <= 9.2,
        "fs wave spread {fs_play_dev}"
    );
    check_thumb(&fs_play_px, w, h, fs_region, &fs_geom, 0.42, fs_center);
    assert_eq!(
        white_pixels_in_band(&fs_play_px, w, fs_band),
        0,
        "fullscreen wave band must use theme colors, not white constants"
    );
    ui.set_show_fullscreen_lyrics(false);

    // --- Dynamic Island expanded seek row: adaptive compact bar between timecodes ---
    let island = IslandWindow::new().expect("create IslandWindow");
    let island_metrics = std::rc::Rc::new(std::cell::RefCell::new(HashMap::new()));
    {
        let sink = island_metrics.clone();
        island.on_wave_metrics(move |id, width, height| {
            sink.borrow_mut()
                .insert(id.as_str().to_string(), BarMetrics::new(width, height));
        });
    }
    let island_events = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    {
        let e = island_events.clone();
        island.on_seek_start(move || e.borrow_mut().push("start".into()));
    }
    {
        let e = island_events.clone();
        island.on_seek_preview(move |v| e.borrow_mut().push(format!("preview:{v:.3}")));
    }
    {
        let e = island_events.clone();
        island.on_seek_end(move |v| e.borrow_mut().push(format!("end:{v:.3}")));
    }
    island.set_shown(true);
    island.set_has_track(true);
    island.set_track_title("Midnight Wave".into());
    island.set_track_subtitle("Aira Sound System".into());
    island.set_is_playing(true);
    island.set_position(0.42);
    island.set_position_text("1:40".into());
    island.set_duration_text("4:00".into());
    island.set_volume(0.7);
    island.set_hover_mode(true);
    island.set_cover(solid_image(64, 64, 40, 150, 170));
    let phase = 0.8_f32;
    island
        .set_silhouette_path_compact(island_silhouette_path(264.0, 60.0, phase, true, true).into());
    island.set_silhouette_path_expanded(
        island_silhouette_path(424.0, 202.0, phase, true, true).into(),
    );
    island.set_edge_path_compact(island_bottom_edge_path(264.0, 60.0, phase, true, true).into());
    island.set_edge_path_expanded(island_bottom_edge_path(424.0, 202.0, phase, true, true).into());
    island.set_window_expanded(true);
    island.set_expanded(true);
    island.show().expect("show island");
    island.window().set_size(LogicalSize::new(424.0, 202.0));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(500));
    let isl_metrics = {
        let m = island_metrics.borrow();
        *m.get("island")
            .unwrap_or_else(|| panic!("island metrics missing: {m:?}"))
    };
    assert!(
        (isl_metrics.height - 18.0).abs() < 0.01,
        "island bar height {isl_metrics:?}"
    );
    assert!(
        isl_metrics.width > 220.0 && isl_metrics.width < 285.0,
        "island bar width {isl_metrics:?}"
    );
    island.set_position(0.0);
    let (iw, ih, zero) = snapshot_island(&island);
    island.set_position(1.0);
    let (_, _, end) = snapshot_island(&island);
    let (isl_geom, isl_region) = locate_bar(&zero, &end, iw, ih, (20, 72, 404, 112), isl_metrics);
    island.set_position(0.42);
    assert_eq!((iw, ih), (424, 202));

    island.set_wave_path(flat.render_path(isl_metrics, t_flat).into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    let (w, h, isl_flat_px) = snapshot_island(&island);
    dump_crop(
        &dump,
        "island_paused_flat.png",
        &isl_flat_px,
        w,
        h,
        (40, 76, 420, 114),
    );
    dump_crop(
        &dump,
        "island_expanded_paused_flat.png",
        &isl_flat_px,
        w,
        h,
        (0, 0, 424, 202),
    );
    let (isl_center, isl_flat_dev, isl_flat_count) =
        flat_measure(&isl_flat_px, w, h, isl_region, &isl_geom, 0.42);
    assert!(
        (isl_center - 86.0).abs() <= 2.5,
        "island bar center {isl_center}"
    );
    assert!(
        isl_flat_count > 55,
        "island flat accent pixels: {isl_flat_count}"
    );
    assert!(isl_flat_dev <= 2.8, "island paused flat: {isl_flat_dev}");
    check_thumb(&isl_flat_px, w, h, isl_region, &isl_geom, 0.42, isl_center);

    island.set_wave_path(playing.render_path(isl_metrics, t_play).into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    let (w, h, isl_play_px) = snapshot_island(&island);
    dump_crop(
        &dump,
        "island_playing.png",
        &isl_play_px,
        w,
        h,
        (40, 76, 420, 114),
    );
    dump_crop(
        &dump,
        "island_expanded_playing.png",
        &isl_play_px,
        w,
        h,
        (0, 0, 424, 202),
    );
    let isl_wave = wave_band(&isl_play_px, w, h, isl_region, &isl_geom, 0.42);
    let isl_play_dev = max_dev(&isl_wave, isl_center);
    // Compact style: A = 4.14 px + half stroke 1.3 + antialias => <= ~6.6 px deviation.
    assert!(
        isl_play_dev >= 2.8 && isl_play_dev <= 7.6,
        "island wave spread {isl_play_dev}"
    );
    check_thumb(&isl_play_px, w, h, isl_region, &isl_geom, 0.42, isl_center);
    // Island seek row pointer interaction (drag beyond the bar edge clamps to 1.0).
    let iy = isl_center;
    let ix = isl_geom.thumb_cx(0.5);
    island.window().dispatch_event(WindowEvent::PointerPressed {
        position: LogicalPosition::new(ix, iy),
        button: PointerEventButton::Left,
    });
    island.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(ix + 60.0, iy),
    });
    island
        .window()
        .dispatch_event(WindowEvent::PointerReleased {
            position: LogicalPosition::new(ix + 400.0, iy),
            button: PointerEventButton::Left,
        });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    let iev = island_events.borrow().clone();
    assert_eq!(iev.len(), 4, "island events: {iev:?}");
    assert_eq!(iev[0], "start");
    let ip1 = iev[1].split(':').nth(1).unwrap().parse::<f32>().unwrap();
    let ip2 = iev[2].split(':').nth(1).unwrap().parse::<f32>().unwrap();
    let ip3 = iev[3].split(':').nth(1).unwrap().parse::<f32>().unwrap();
    assert!((ip1 - 0.5).abs() < 0.03, "island press preview {ip1}");
    assert!(ip2 > ip1 + 0.15, "island drag preview {ip2}");
    assert!(
        (ip3 - 1.0).abs() < 1e-3,
        "island release past right edge clamps to 1.0: {ip3}"
    );
}
