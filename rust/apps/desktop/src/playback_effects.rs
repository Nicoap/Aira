//! Runtime application of persisted playback preferences.
//!
//! `MpvPlayer` exposes a single libavfilter graph via `set_audio_filter`. This module builds the
//! combined graph for:
//! * 10-band equalizer + preamp (existing behaviour)
//! * `normalize_volume` (dynamic loudness normalisation)
//! * `skip_silent` (trim leading/inter-track silence)
//! * effective pitch shift (manual pitch + remix presets; sample-rate resample + tempo
//!   compensation)
//! * remix preset tone/space chains (reverb, 8D/16D auto-pan, low/high-pass, bass, lo-fi, ...)
//! * DJ-mode low-pass/high-pass sweep during crossfade/fade-in
//! and computes equal-power fade gains used by `poll_player` when crossfade/AutoMix is enabled.
//!
//! Effective speed (manual speed x remix preset speed multipliers) is applied separately through
//! `MpvPlayer::set_rate`; see [`effective_speed`] and [`crate::remix::compose`].
//!
//! Pure string/maths helpers are unit tested without libmpv.

use std::time::{Duration, Instant};

use aira_core::settings::{EqualizerSettings, PlaybackSettings};
use aira_player::dsp;

use crate::remix;

/// Fallback fade duration for AutoMix when BPM metadata is unavailable.
pub const AUTOMIX_FALLBACK_MS: u32 = 8000;
/// Fade-in applied to an incoming track after a crossfade step.
pub const CROSSFADE_FADE_IN_MS: u32 = 700;
/// Maximum fade duration we allow, regardless of configured/AutoMix value.
pub const MAX_CROSSFADE_MS: u32 = 15_000;

/// Minimum spacing between live audio-filter rewrites while an EQ/preamp fader is dragged.
///
/// Every mpv `af` write tears down and rebuilds the whole libavfilter graph; doing that on each
/// pointer-move callback (often >60 Hz) stutters both audio and the UI thread. The gate lets one
/// latest-wins apply through per window and always performs a trailing apply after the drag.
pub const LIVE_AUDIO_APPLY_COALESCE_MS: u64 = 70;
/// Quiet period after the last EQ/preamp fader move before persisting settings to SQLite.
pub const LIVE_EQ_SAVE_DEBOUNCE_MS: u64 = 260;

/// Latest-wins coalescing gate for live EQ/preamp drags.
///
/// Callers keep updating the in-memory [`EqualizerSettings`] and the slider UI on every pointer
/// event, then call [`Self::mark`]. The first change opens a [`LIVE_AUDIO_APPLY_COALESCE_MS`]
/// window; further changes inside the window are folded into the pending apply, which reads the
/// latest settings when [`Self::take_due`] fires. A final call after the pointer pauses/releases
/// guarantees the last value is audible.
#[derive(Debug, Default, Clone)]
pub struct LiveAudioApplyGate {
    due_at: Option<Instant>,
}

impl LiveAudioApplyGate {
    /// Record an in-memory effects change at `now`. Returns `true` when this armed a new pending
    /// apply (the caller should make sure its timer is running), `false` when coalesced into the
    /// already pending apply.
    pub fn mark(&mut self, now: Instant) -> bool {
        if self.due_at.is_none() {
            self.due_at = Some(now + Duration::from_millis(LIVE_AUDIO_APPLY_COALESCE_MS));
            true
        } else {
            false
        }
    }

    /// Returns `true` once the coalescing window elapsed, clearing the pending mark.
    pub fn take_due(&mut self, now: Instant) -> bool {
        match self.due_at {
            Some(at) if now >= at => {
                self.due_at = None;
                true
            }
            _ => false,
        }
    }

    /// True while a coalesced apply waits for its deadline.
    pub fn is_pending(&self) -> bool {
        self.due_at.is_some()
    }

    /// Earliest instant at which the pending apply may run (test/helper inspection).
    #[cfg(test)]
    pub fn due_at(&self) -> Option<Instant> {
        self.due_at
    }

    /// Drop any pending coalesced apply (an immediate full apply already pushed current settings).
    pub fn cancel(&mut self) {
        self.due_at = None;
    }
}

/// Equalizer frequencies must match `MpvPlayer::set_equalizer`.
const EQ_FREQS: [f32; 10] = [
    31.25, 62.5, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

/// Effective crossfade duration in ms, or `0` when crossfade/AutoMix is off.
pub fn effective_crossfade_ms(playback: &PlaybackSettings) -> u32 {
    if !playback.crossfade_enabled && !playback.automix_enabled {
        return 0;
    }
    let configured = playback.effective_crossfade_duration_ms();
    let duration = if configured == dsp::CROSSFADE_DURATION_AUTO_MS {
        AUTOMIX_FALLBACK_MS
    } else {
        configured
    };
    duration.clamp(dsp::CROSSFADE_MIN_EFFECTIVE_MS, MAX_CROSSFADE_MS)
}

/// Fade stage currently applied to the player.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FadeStage {
    None,
    /// Outgoing track fading out: `progress` 0..1 through the crossfade window.
    FadeOut {
        progress: f32,
    },
    /// Incoming track fading in: `progress` 0..1 over [`CROSSFADE_FADE_IN_MS`].
    FadeIn {
        progress: f32,
    },
}

impl FadeStage {
    /// Linear gain multiplier applied on top of the user volume.
    pub fn gain(self) -> f32 {
        match self {
            FadeStage::None => 1.0,
            FadeStage::FadeOut { progress } => dsp::equal_power_gains(progress).outgoing,
            FadeStage::FadeIn { progress } => dsp::equal_power_gains(progress).incoming,
        }
    }

    /// Optional DJ filter (low-pass for outgoing, high-pass for incoming).
    pub fn dj_cutoffs(self, dj_mode: bool) -> Option<(f32, f32)> {
        if !dj_mode {
            return None;
        }
        // Quantise progress into ~1/12 steps so the mpv audio filter property is only rewritten a
        // handful of times during a fade instead of on every 100ms UI tick.
        let quantize = |p: f32| ((p.clamp(0.0, 1.0) * 12.0).round() / 12.0).clamp(0.0, 1.0);
        match self {
            FadeStage::None => None,
            FadeStage::FadeOut { progress } => {
                let c = dsp::dj_filter_cutoffs(quantize(progress));
                Some((0.0, c.low_pass_hz))
            }
            FadeStage::FadeIn { progress } => {
                let c = dsp::dj_filter_cutoffs(quantize(progress));
                Some((c.high_pass_hz, 0.0))
            }
        }
    }
}

/// Decide the fade stage for a playing track.
///
/// `crossfade_ms` is [`effective_crossfade_ms`]; `duration`/`position` are seconds.
pub fn fade_stage(
    position: f64,
    duration: f64,
    crossfade_ms: u32,
    fade_in: Option<f32>,
) -> FadeStage {
    if let Some(progress) = fade_in {
        return FadeStage::FadeIn {
            progress: progress.clamp(0.0, 1.0),
        };
    }
    if crossfade_ms == 0 || duration <= 0.5 {
        return FadeStage::None;
    }
    let remaining_ms = ((duration - position).max(0.0) * 1000.0) as f32;
    let xf = crossfade_ms as f32;
    if remaining_ms < xf {
        let progress = (1.0 - remaining_ms / xf).clamp(0.0, 1.0);
        FadeStage::FadeOut { progress }
    } else {
        FadeStage::None
    }
}

/// Effective playback speed applied to mpv: manual speed multiplied by all active remix preset
/// speed factors and clamped to mpv's `0.25..4.0` rate range.
pub fn effective_speed(playback: &PlaybackSettings) -> f32 {
    remix::compose(
        playback.playback_speed,
        playback.pitch_semitones,
        &playback.remix_effects,
    )
    .effective_speed
}

/// Tone/space DSP chain (comma-separated lavfi audio filters) for one remix preset ID.
///
/// Speed/pitch contributions are intentionally not here: they are composed numerically by
/// [`remix::compose`] and applied as mpv `speed` + the asetrate/atempo pitch block. Every preset
/// that carries tone/space DSP has a deterministic chain of long-standing FFmpeg filters
/// (`equalizer`, `lowpass`, `highpass`, `aecho`, `apulsator`, `extrastereo`, `tremolo`,
/// `vibrato`, `acrusher`, `acompressor`, `alimiter`, `volume`). Pure tempo/pitch presets return
/// an empty string.
pub fn remix_effect_dsp(id: &str) -> &'static str {
    match id {
        // Pure tempo/pitch presets: handled by remix::compose (mpv speed + pitch chain).
        "slowed" | "super-slowed" | "ultra-slowed" | "sped-up" | "ultra-sped-up" => "",
        "nightcore" => {
            "equalizer=f=8000:t=q:w=0.8:g=2.50,equalizer=f=15000:t=q:w=0.8:g=2.00"
        }
        "nightcore-plus" => {
            "equalizer=f=120:t=q:w=1.0:g=2.00,equalizer=f=8000:t=q:w=0.8:g=3.00,equalizer=f=14000:t=q:w=0.8:g=2.00"
        }
        "daycore" => "equalizer=f=80:t=q:w=0.9:g=2.00,equalizer=f=10000:t=q:w=0.9:g=-1.50",
        "daycore-plus" => {
            "equalizer=f=80:t=q:w=0.9:g=3.00,equalizer=f=12000:t=q:w=0.9:g=-2.00,lowpass=f=14000:poles=2"
        }
        "reverb" => "aecho=in_gain=0.8:out_gain=0.5:delays=60|120|180|240:decays=0.45|0.32|0.22|0.15",
        "8d-audio" => "apulsator=hz=0.125:mode=sine:amount=1:width=1:timing=hz,extrastereo=m=1.6:c=true",
        "16d-audio" => {
            "apulsator=hz=0.3:mode=triangle:amount=1:width=0.8:timing=hz,apulsator=hz=0.07:mode=sine:amount=0.5:width=1:timing=hz,extrastereo=m=2.2:c=true,aecho=in_gain=0.8:out_gain=0.5:delays=24|48:decays=0.2|0.12"
        }
        "chopped-and-screwed" => {
            "equalizer=f=50:t=q:w=0.9:g=5.00,equalizer=f=120:t=q:w=0.9:g=3.00,lowpass=f=9500:poles=2,tremolo=f=0.55:d=0.12"
        }
        "muffled" => "lowpass=f=650:poles=2,equalizer=f=180:t=q:w=1.0:g=2.00",
        "vaporwave" => {
            "lowpass=f=5500:poles=2,equalizer=f=70:t=q:w=0.9:g=2.50,equalizer=f=400:t=q:w=1.0:g=-1.50,aecho=in_gain=0.8:out_gain=0.5:delays=90|180:decays=0.35|0.22"
        }
        "bass-boosted" => {
            "equalizer=f=45:t=q:w=0.8:g=7.00,equalizer=f=110:t=q:w=0.8:g=4.50,equalizer=f=250:t=q:w=1.0:g=1.50,alimiter=limit=0.95:level=false:attack=5:release=50"
        }
        "earrape" => {
            "volume=9.00dB,acompressor=threshold=0.03:ratio=20:attack=1:release=30:makeup=4.0:knee=1.0,equalizer=f=45:t=q:w=0.9:g=8.00,equalizer=f=6000:t=q:w=0.8:g=4.00,acrusher=bits=5:mix=0.35:mode=log:aa=0.3,alimiter=limit=0.98:level=false:attack=1:release=30"
        }
        "lofi" => {
            "highpass=f=140:poles=2,lowpass=f=3400:poles=2,equalizer=f=300:t=q:w=1.0:g=2.00,vibrato=f=0.35:d=0.07,acrusher=bits=10:mix=0.25:mode=log:aa=0.35,aecho=in_gain=0.8:out_gain=0.5:delays=18|36:decays=0.16|0.08"
        }
        "underwater" => {
            "lowpass=f=480:poles=2,equalizer=f=250:t=q:w=1.2:g=2.50,aecho=in_gain=0.8:out_gain=0.5:delays=160|320:decays=0.35|0.22,tremolo=f=0.35:d=0.10"
        }
        "radio" => {
            "highpass=f=480:poles=2,lowpass=f=3200:poles=2,equalizer=f=1900:t=q:w=1.2:g=4.00,acompressor=threshold=0.1:ratio=6:attack=5:release=80:makeup=2.0:knee=2.0,volume=2.50dB,alimiter=limit=0.95:level=false:attack=5:release=50"
        }
        _ => "",
    }
}

/// Build the combined `af` property value (mpv `lavfi=[...]` syntax), or `None` if all effects are
/// neutral and the filter should be cleared.
///
/// `dj` is `(high_pass_hz, low_pass_hz)`; pass `0.0` for the unused side.
pub fn build_audio_filter(
    playback: &PlaybackSettings,
    eq: &EqualizerSettings,
    dj: Option<(f32, f32)>,
) -> Option<String> {
    let mut filters: Vec<String> = Vec::new();
    let composition = remix::compose(
        playback.playback_speed,
        playback.pitch_semitones,
        &playback.remix_effects,
    );

    // ---- Equalizer + preamp ----
    if eq.enabled {
        if eq.preamp.abs() > 0.01 {
            filters.push(format!("volume={:.2}dB", eq.preamp));
        }
        for (i, gain) in eq.band_amps.iter().enumerate() {
            if gain.abs() > 0.01 {
                filters.push(format!(
                    "equalizer=f={:.2}:t=q:w=1.0:g={:.2}",
                    EQ_FREQS[i], gain
                ));
            }
        }
    }

    // ---- Volume normalisation ----
    if playback.normalize_volume {
        // dynaudnorm keeps a short analysis window and follows loudness changes faster than
        // single-pass loudnorm; it also works identically on arbitrary stream lengths.
        filters.push("dynaudnorm=framelen=200:gausssize=31:peak=0.85:maxgain=10".to_string());
    }

    // ---- Skip silence ----
    if playback.skip_silent {
        filters.push(
            "silenceremove=start_periods=1:start_duration=0.3:start_threshold=-50dB:detection=peak:stop_periods=-1:stop_duration=0.5:stop_threshold=-50dB:detection=peak"
                .to_string(),
        );
    }

    // ---- Pitch shift (manual pitch + remix presets, in semitones) ----
    let semitones = composition.effective_pitch;
    if semitones.abs() > 0.001 {
        let factor = 2.0_f32.powf(semitones / 12.0);
        let resampled_rate = (48_000.0 * factor).round() as u32;
        let tempo = (1.0 / factor).clamp(0.25, 4.0);
        // Resample to a known rate first so the asetrate shift is deterministic for every source,
        // then compensate tempo so only pitch changes, not duration.
        filters.push(format!(
            "aformat=sample_rates=48000,asetrate={resampled_rate},aresample=48000,atempo={tempo:.6}"
        ));
    }

    // ---- Remix preset tone/space chains (catalog order, deterministic) ----
    for id in &composition.active_ids {
        for fragment in remix_effect_dsp(id)
            .split(',')
            .filter(|fragment| !fragment.is_empty())
        {
            filters.push(fragment.to_string());
        }
    }

    // ---- DJ-mode sweep ----
    if let Some((hp, lp)) = dj {
        if hp.is_finite() && hp > 25.0 && hp < 19_000.0 {
            filters.push(format!("highpass=f={hp:.1}:poles=2"));
        }
        if lp.is_finite() && lp > 25.0 && lp < 19_500.0 {
            filters.push(format!("lowpass=f={lp:.1}:poles=2"));
        }
    }

    if filters.is_empty() {
        None
    } else {
        Some(format!("lavfi=[{}]", filters.join(",")))
    }
}

/// Linear output gain that also respects manual mute.
pub fn master_gain(user_volume: f32, muted: bool, stage: FadeStage) -> f32 {
    if muted {
        0.0
    } else {
        user_volume.clamp(0.0, 1.0) * stage.gain()
    }
}

/// Best-effort explicit-content marker, since InnerTube metadata in `Track` does not carry the
/// `musicVideoType`/explicit flag. Matches common title annotations and `[EXPLICIT]` tags.
pub fn looks_explicit(title: &str, album: Option<&str>) -> bool {
    let hay = format!("{} {}", title, album.unwrap_or("")).to_lowercase();
    hay.contains("[explicit]")
        || hay.contains("(explicit)")
        || hay.contains("explicit version")
        || hay.contains("explicit content")
        || hay.starts_with("explicit:")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playback() -> PlaybackSettings {
        PlaybackSettings::default()
    }

    #[test]
    fn neutral_settings_produce_no_filter() {
        let p = playback();
        let eq = EqualizerSettings::default();
        assert_eq!(build_audio_filter(&p, &eq, None), None);
    }

    #[test]
    fn equalizer_preamp_and_bands_are_combined() {
        let p = playback();
        let mut eq = EqualizerSettings::default();
        eq.enabled = true;
        eq.preamp = -3.0;
        eq.band_amps[0] = 4.5;
        eq.band_amps[9] = -2.0;
        let f = build_audio_filter(&p, &eq, None).unwrap();
        assert!(f.starts_with("lavfi=["));
        assert!(f.contains("volume=-3.00dB"));
        assert!(f.contains("equalizer=f=31.25:t=q:w=1.0:g=4.50"));
        assert!(f.contains("equalizer=f=16000.00:t=q:w=1.0:g=-2.00"));
    }

    #[test]
    fn normalize_skip_silent_and_pitch_are_applied() {
        let mut p = playback();
        p.normalize_volume = true;
        p.skip_silent = true;
        p.pitch_semitones = 12;
        let eq = EqualizerSettings::default();
        let f = build_audio_filter(&p, &eq, None).unwrap();
        assert!(f.contains("dynaudnorm="));
        assert!(f.contains("silenceremove="));
        // Octave up doubles the rate and halves tempo.
        assert!(f.contains("asetrate=96000"));
        assert!(f.contains("atempo=0.500000"));
        // Negative semitones clamp to -12 (factor 0.5, rate 24000, tempo 2).
        p.pitch_semitones = -30;
        let f = build_audio_filter(&p, &eq, None).unwrap();
        assert!(f.contains("asetrate=24000"));
        assert!(f.contains("atempo=2.000000"));
        // Zero semitones removes the pitch chain.
        p.pitch_semitones = 0;
        let f = build_audio_filter(&p, &eq, None).unwrap();
        assert!(!f.contains("asetrate"));
    }

    #[test]
    fn dj_filters_only_added_when_cutoffs_active() {
        let p = playback();
        let eq = EqualizerSettings::default();
        let f = build_audio_filter(&p, &eq, Some((0.0, 800.0))).unwrap();
        assert!(f.contains("lowpass=f=800.0:poles=2"));
        assert!(!f.contains("highpass"));
        let f = build_audio_filter(&p, &eq, Some((1500.0, 0.0))).unwrap();
        assert!(f.contains("highpass=f=1500.0:poles=2"));
        assert!(!f.contains("lowpass"));
        // Wide-open cutoffs add nothing and yield None.
        assert_eq!(build_audio_filter(&p, &eq, Some((20.0, 20_000.0))), None);
    }

    #[test]
    fn crossfade_duration_requires_enabled_flag() {
        let mut p = playback();
        p.crossfade_enabled = false;
        p.crossfade_duration_ms = 5000;
        assert_eq!(effective_crossfade_ms(&p), 0);
        p.crossfade_enabled = true;
        assert_eq!(effective_crossfade_ms(&p), 5000);
        // Too small durations are clamped to the 1s minimum.
        p.crossfade_duration_ms = 100;
        assert_eq!(effective_crossfade_ms(&p), 1000);
        // Legacy duration=0 / automix sentinel uses the fallback.
        p.crossfade_duration_ms = 0;
        assert_eq!(effective_crossfade_ms(&p), AUTOMIX_FALLBACK_MS);
        p.crossfade_duration_ms = 99_000;
        assert_eq!(effective_crossfade_ms(&p), MAX_CROSSFADE_MS);
        // Explicit automix flag with crossfade disabled still counts.
        p.automix_enabled = true;
        p.crossfade_enabled = false;
        assert_eq!(effective_crossfade_ms(&p), AUTOMIX_FALLBACK_MS);
    }

    #[test]
    fn fade_stage_reports_progress_and_gain() {
        assert_eq!(fade_stage(10.0, 200.0, 0, None), FadeStage::None);
        // 2s before the end of a 5s crossfade => progress 0.6.
        let stage = fade_stage(198.0, 200.0, 5000, None);
        assert!(matches!(stage, FadeStage::FadeOut { progress } if (progress - 0.6).abs() < 1e-4));
        assert!(stage.gain() < 0.62 && stage.gain() > 0.55);
        // Before the crossfade window -> no fade.
        assert_eq!(fade_stage(150.0, 200.0, 5000, None), FadeStage::None);
        // Fade-in wins over fade-out while it is active.
        let stage = fade_stage(195.0, 200.0, 5000, Some(0.5));
        assert!(matches!(stage, FadeStage::FadeIn { progress } if (progress - 0.5).abs() < 1e-4));
        assert!((stage.gain() - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-4);
    }

    #[test]
    fn dj_mode_maps_outgoing_to_lowpass_and_incoming_to_highpass() {
        let out = FadeStage::FadeOut { progress: 0.5 }
            .dj_cutoffs(true)
            .unwrap();
        assert_eq!(out.0, 0.0);
        assert!(out.1 > 200.0 && out.1 < 20_000.0);
        let inc = FadeStage::FadeIn { progress: 0.5 }
            .dj_cutoffs(true)
            .unwrap();
        assert!(inc.0 > 20.0 && inc.0 < 2000.0);
        assert_eq!(inc.1, 0.0);
        assert!(FadeStage::FadeOut { progress: 0.5 }
            .dj_cutoffs(false)
            .is_none());
    }

    #[test]
    fn live_audio_gate_coalesces_a_high_rate_preamp_drag_and_applies_final_value() {
        let t0 = Instant::now();
        let mut gate = LiveAudioApplyGate::default();
        let mut eq = EqualizerSettings::default();
        eq.enabled = true;
        let mut applied = Vec::new();
        let mut now = t0;
        // 100 pointer moves at 4 ms spacing (250 Hz drag over ~0.4 s), each changing preamp.
        for step in 0..100 {
            let unit = step as f32 / 99.0;
            eq.set_preamp_db(-20.0 + unit * 40.0);
            gate.mark(now);
            if gate.take_due(now) {
                applied.push(eq.preamp);
            }
            now += Duration::from_millis(4);
        }
        // 70 ms window over ~400 ms => ~5-6 live rewrites instead of 100 af rebuilds.
        assert!(
            (5..=6).contains(&applied.len()),
            "expected coalesced applies, got {} ({applied:?})",
            applied.len()
        );
        // The final pointer value (+20 dB) is still pending and arrives as a trailing apply.
        assert!(
            gate.is_pending(),
            "trailing apply must remain armed after last move"
        );
        assert!(gate.take_due(now + Duration::from_millis(LIVE_AUDIO_APPLY_COALESCE_MS)));
        applied.push(eq.preamp);
        assert!((applied.last().copied().unwrap() - 20.0).abs() < 0.001);
        assert!((applied.last().copied().unwrap() - eq.preamp).abs() < 0.001);
        // Nothing else fires once the drag stopped.
        assert!(!gate.take_due(now + Duration::from_millis(500)));
    }

    #[test]
    fn live_audio_gate_arms_once_and_cancels_when_an_immediate_apply_supersedes_it() {
        let t0 = Instant::now();
        let mut gate = LiveAudioApplyGate::default();
        assert!(gate.mark(t0));
        assert_eq!(
            gate.due_at(),
            Some(t0 + Duration::from_millis(LIVE_AUDIO_APPLY_COALESCE_MS))
        );
        assert!(!gate.mark(t0 + Duration::from_millis(16)));
        assert!(!gate.take_due(t0 + Duration::from_millis(LIVE_AUDIO_APPLY_COALESCE_MS - 1)));
        assert!(gate.is_pending());
        // A later unrelated immediate apply (e.g. speed/remix toggle) already pushes latest EQ.
        gate.cancel();
        assert!(!gate.is_pending());
        assert!(!gate.take_due(t0 + Duration::from_millis(1_000)));
        // A new drag re-arms the window from its own first event.
        let restart = t0 + Duration::from_millis(2_000);
        assert!(gate.mark(restart));
        assert!(gate.take_due(restart + Duration::from_millis(LIVE_AUDIO_APPLY_COALESCE_MS)));
    }

    #[test]
    fn final_coalesced_preamp_keeps_bands_pitch_and_normalisation_in_the_filter() {
        let mut playback = playback();
        playback.normalize_volume = true;
        playback.pitch_semitones = 2;
        let mut eq = EqualizerSettings::default();
        eq.enabled = true;
        eq.preamp = -1.0;
        eq.band_amps[0] = 3.5;
        eq.band_amps[9] = -1.5;
        // Simulate a drag ending at -4.5 dB; the pending apply reads this final in-memory value.
        let t0 = Instant::now();
        let mut gate = LiveAudioApplyGate::default();
        for i in 0..40 {
            eq.set_preamp_db(-1.0 - (i as f32 / 39.0) * 3.5);
            gate.mark(t0 + Duration::from_millis(i * 5));
        }
        assert!(gate.take_due(t0 + Duration::from_millis(400)));
        let filter = build_audio_filter(&playback, &eq, None).expect("effects active");
        assert!(filter.contains("volume=-4.50dB"), "{filter}");
        assert!(
            filter.contains("equalizer=f=31.25:t=q:w=1.0:g=3.50"),
            "{filter}"
        );
        assert!(
            filter.contains("equalizer=f=16000.00:t=q:w=1.0:g=-1.50"),
            "{filter}"
        );
        assert!(filter.contains("dynaudnorm="), "{filter}");
        assert!(
            filter.contains("asetrate="),
            "pitch chain must survive: {filter}"
        );
        // Preamp-only move does not mutate bands or other playback effects.
        assert_eq!(eq.band_amps[0], 3.5);
        assert_eq!(eq.band_amps[9], -1.5);
        assert_eq!(eq.preamp, -4.5);
    }

    #[test]
    fn master_gain_respects_mute_and_fade() {
        assert_eq!(master_gain(0.8, true, FadeStage::None), 0.0);
        assert!((master_gain(0.8, false, FadeStage::None) - 0.8).abs() < 1e-4);
        let g = master_gain(0.5, false, FadeStage::FadeOut { progress: 0.0 });
        assert!((g - 0.5).abs() < 1e-4);
    }

    fn with_remix(ids: &[&str]) -> PlaybackSettings {
        let mut p = playback();
        p.remix_effects = ids.iter().map(|id| id.to_string()).collect();
        p
    }

    fn filter_for(p: &PlaybackSettings) -> String {
        build_audio_filter(p, &EqualizerSettings::default(), None)
            .expect("active remix preset must produce a filter chain")
    }

    #[test]
    fn every_catalog_effect_maps_to_a_valid_lavfi_fragment() {
        // Every non-empty DSP fragment must use only known, long-standing FFmpeg audio filter
        // names and balanced/escaped-safe option syntax (no commas/brackets/quotes inside values).
        const ALLOWED: &[&str] = &[
            "equalizer",
            "lowpass",
            "highpass",
            "aecho",
            "apulsator",
            "extrastereo",
            "tremolo",
            "vibrato",
            "acrusher",
            "acompressor",
            "alimiter",
            "volume",
        ];
        let mut dsp_count = 0usize;
        for effect in remix::REMIX_EFFECTS {
            let dsp = remix_effect_dsp(effect.id);
            if dsp.is_empty() {
                assert!(effect.pitch_semitones.abs() > 0.0 || (effect.speed - 1.0).abs() > 0.0);
                continue;
            }
            dsp_count += 1;
            for fragment in dsp.split(',') {
                let name = fragment.split('=').next().unwrap_or("");
                assert!(
                    ALLOWED.contains(&name),
                    "effect {} uses unexpected filter {name:?}",
                    effect.id
                );
                let mut parts = fragment.split(':');
                let first = parts.next().unwrap_or("");
                let first_eq = first.matches('=').count();
                assert!(
                    (1..=2).contains(&first_eq),
                    "malformed filter head in {fragment:?}"
                );
                for part in parts {
                    assert_eq!(
                        part.matches('=').count(),
                        1,
                        "malformed key:value option {part:?} in {fragment:?}"
                    );
                    assert!(
                        !part.starts_with('=') && !part.ends_with('='),
                        "empty key/value in {part:?}"
                    );
                }
                assert!(
                    fragment
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "=:._-|".contains(c)),
                    "unsafe character in {fragment:?}"
                );
            }
        }
        // 5 pure tempo/pitch presets, 15 presets with tone/space DSP.
        assert_eq!(dsp_count, 15);
        assert_eq!(remix_effect_dsp("not-an-effect"), "");
    }

    #[test]
    fn tempo_pitch_presets_compose_speed_and_asetrate_chain() {
        // Slowed: x0.85 speed, -2 semitones.
        let p = with_remix(&["slowed"]);
        assert!((effective_speed(&p) - 0.85).abs() < 1e-6);
        let f = filter_for(&p);
        assert!(
            f.starts_with(
                "lavfi=[aformat=sample_rates=48000,asetrate=42763,aresample=48000,atempo=1.122462]"
            ),
            "{f}"
        );
        assert!(!f.contains("aecho") && !f.contains("lowpass"));

        let cases: &[(&str, f32, &str, &str)] = &[
            ("super-slowed", 0.78, "asetrate=40363", "atempo=1.189207"),
            ("ultra-slowed", 0.68, "asetrate=38098", "atempo=1.259921"),
            ("sped-up", 1.25, "asetrate=53878", "atempo=0.890899"),
            ("ultra-sped-up", 1.5, "asetrate=60476", "atempo=0.793701"),
            ("nightcore", 1.3, "asetrate=57082", "atempo=0.840896"),
            ("nightcore-plus", 1.5, "asetrate=64072", "atempo=0.749154"),
            ("daycore", 0.8, "asetrate=40363", "atempo=1.189207"),
            ("daycore-plus", 0.68, "asetrate=35959", "atempo=1.334840"),
        ];
        for (id, speed, rate, tempo) in cases {
            let p = with_remix(&[id]);
            assert!(
                (effective_speed(&p) - speed).abs() < 1e-5,
                "{id} speed {} != {speed}",
                effective_speed(&p)
            );
            let f = filter_for(&p);
            assert!(f.contains(rate), "{id}: missing {rate} in {f}");
            assert!(f.contains(tempo), "{id}: missing {tempo} in {f}");
        }

        // Tone tilts for the speed family.
        assert!(
            filter_for(&with_remix(&["nightcore"])).contains("equalizer=f=8000:t=q:w=0.8:g=2.50")
        );
        assert!(filter_for(&with_remix(&["nightcore-plus"]))
            .contains("equalizer=f=14000:t=q:w=0.8:g=2.00"));
        assert!(
            filter_for(&with_remix(&["daycore"])).contains("equalizer=f=10000:t=q:w=0.9:g=-1.50")
        );
        assert!(filter_for(&with_remix(&["daycore-plus"])).contains("lowpass=f=14000:poles=2"));
    }

    #[test]
    fn space_and_tone_presets_emit_real_dsp_filters() {
        let reverb = filter_for(&with_remix(&["reverb"]));
        assert_eq!(
            reverb,
            "lavfi=[aecho=in_gain=0.8:out_gain=0.5:delays=60|120|180|240:decays=0.45|0.32|0.22|0.15]"
        );

        let d8 = filter_for(&with_remix(&["8d-audio"]));
        assert!(d8.contains("apulsator=hz=0.125:mode=sine:amount=1:width=1:timing=hz"));
        assert!(d8.contains("extrastereo=m=1.6:c=true"));
        assert!(!d8.contains("asetrate"));

        let d16 = filter_for(&with_remix(&["16d-audio"]));
        assert!(d16.contains("apulsator=hz=0.3:mode=triangle:amount=1:width=0.8:timing=hz"));
        assert!(d16.contains("apulsator=hz=0.07:mode=sine:amount=0.5:width=1:timing=hz"));
        assert!(d16.contains("extrastereo=m=2.2:c=true"));
        assert!(d16.contains("aecho=in_gain=0.8:out_gain=0.5:delays=24|48:decays=0.2|0.12"));

        let chopped = with_remix(&["chopped-and-screwed"]);
        assert!((effective_speed(&chopped) - 0.72).abs() < 1e-6);
        let chopped_f = filter_for(&chopped);
        assert!(chopped_f.contains("equalizer=f=50:t=q:w=0.9:g=5.00"));
        assert!(chopped_f.contains("equalizer=f=120:t=q:w=0.9:g=3.00"));
        assert!(chopped_f.contains("lowpass=f=9500:poles=2"));
        assert!(chopped_f.contains("tremolo=f=0.55:d=0.12"));
        assert!(chopped_f.contains("asetrate=40363"), "{chopped_f}");

        let muffled = filter_for(&with_remix(&["muffled"]));
        assert!(muffled.contains("lowpass=f=650:poles=2"));
        assert!(muffled.contains("equalizer=f=180:t=q:w=1.0:g=2.00"));

        let vaporwave = with_remix(&["vaporwave"]);
        assert!((effective_speed(&vaporwave) - 0.8).abs() < 1e-6);
        let vap_f = filter_for(&vaporwave);
        assert!(vap_f.contains("asetrate=38098"));
        assert!(vap_f.contains("lowpass=f=5500:poles=2"));
        assert!(vap_f.contains("equalizer=f=70:t=q:w=0.9:g=2.50"));
        assert!(vap_f.contains("aecho=in_gain=0.8:out_gain=0.5:delays=90|180:decays=0.35|0.22"));

        let bass = filter_for(&with_remix(&["bass-boosted"]));
        assert!(bass.contains("equalizer=f=45:t=q:w=0.8:g=7.00"));
        assert!(bass.contains("equalizer=f=110:t=q:w=0.8:g=4.50"));
        assert!(bass.contains("equalizer=f=250:t=q:w=1.0:g=1.50"));
        assert!(bass.contains("alimiter=limit=0.95:level=false:attack=5:release=50"));

        let earrape = filter_for(&with_remix(&["earrape"]));
        assert!(earrape.contains("volume=9.00dB"));
        assert!(earrape.contains(
            "acompressor=threshold=0.03:ratio=20:attack=1:release=30:makeup=4.0:knee=1.0"
        ));
        assert!(earrape.contains("acrusher=bits=5:mix=0.35:mode=log:aa=0.3"));
        assert!(earrape.contains("alimiter=limit=0.98:level=false:attack=1:release=30"));

        let lofi = filter_for(&with_remix(&["lofi"]));
        assert!(lofi.contains("highpass=f=140:poles=2"));
        assert!(lofi.contains("lowpass=f=3400:poles=2"));
        assert!(lofi.contains("vibrato=f=0.35:d=0.07"));
        assert!(lofi.contains("acrusher=bits=10:mix=0.25:mode=log:aa=0.35"));
        assert!(lofi.contains("aecho=in_gain=0.8:out_gain=0.5:delays=18|36:decays=0.16|0.08"));

        let underwater = filter_for(&with_remix(&["underwater"]));
        assert!(underwater.contains("lowpass=f=480:poles=2"));
        assert!(
            underwater.contains("aecho=in_gain=0.8:out_gain=0.5:delays=160|320:decays=0.35|0.22")
        );
        assert!(underwater.contains("tremolo=f=0.35:d=0.10"));

        let radio = filter_for(&with_remix(&["radio"]));
        assert!(radio.contains("highpass=f=480:poles=2"));
        assert!(radio.contains("lowpass=f=3200:poles=2"));
        assert!(radio.contains("equalizer=f=1900:t=q:w=1.2:g=4.00"));
        assert!(radio
            .contains("acompressor=threshold=0.1:ratio=6:attack=5:release=80:makeup=2.0:knee=2.0"));
        assert!(radio.contains("alimiter=limit=0.95:level=false:attack=5:release=50"));
    }

    #[test]
    fn remix_effects_combine_with_manual_speed_pitch_eq_and_dj_sweep() {
        let mut p = playback();
        p.playback_speed = 1.2;
        p.pitch_semitones = 3;
        p.remix_effects = vec![
            "slowed".to_string(),
            "reverb".to_string(),
            "8d-audio".to_string(),
        ];
        let mut eq = EqualizerSettings::default();
        eq.enabled = true;
        eq.preamp = -2.0;
        eq.band_amps[0] = 4.5;
        assert!((effective_speed(&p) - 1.2 * 0.85).abs() < 1e-5);
        let f = build_audio_filter(&p, &eq, Some((0.0, 800.0))).unwrap();
        assert!(f.starts_with("lavfi=["));
        assert!(f.ends_with("]"));
        // EQ/preamp -> effective pitch (3 - 2 = +1 semitone) -> remix chains -> DJ sweep.
        let pos = |needle: &str| {
            f.find(needle)
                .unwrap_or_else(|| panic!("missing {needle} in {f}"))
        };
        assert!(pos("volume=-2.00dB") < pos("equalizer=f=31.25:t=q:w=1.0:g=4.50"));
        assert!(pos("equalizer=f=31.25:t=q:w=1.0:g=4.50") < pos("asetrate=50854"));
        assert!(pos("asetrate=50854") < pos("atempo=0.943874"));
        assert!(pos("atempo=0.943874") < pos("aecho=in_gain=0.8:out_gain=0.5:delays=60|120|180|240:decays=0.45|0.32|0.22|0.15"));
        assert!(
            pos("aecho=in_gain=0.8:out_gain=0.5:delays=60|120|180|240") < pos("apulsator=hz=0.125")
        );
        assert!(pos("apulsator=hz=0.125") < pos("lowpass=f=800.0:poles=2"));

        // Another layered combination: nightcore + bass boost + reverb.
        let p = with_remix(&["nightcore", "reverb", "bass-boosted"]);
        let f = filter_for(&p);
        assert!((effective_speed(&p) - 1.3).abs() < 1e-6);
        assert!(f.contains("asetrate=57082"));
        assert!(f.contains("equalizer=f=8000:t=q:w=0.8:g=2.50"));
        assert!(f.contains(
            "aecho=in_gain=0.8:out_gain=0.5:delays=60|120|180|240:decays=0.45|0.32|0.22|0.15"
        ));
        assert!(f.contains("equalizer=f=45:t=q:w=0.8:g=7.00"));
        assert!(f.contains("alimiter=limit=0.95:level=false:attack=5:release=50"));
        // Catalog order keeps reverb before bass boost before limiter.
        assert!(f.find("aecho").unwrap() < f.find("equalizer=f=45").unwrap());
        assert!(f.find("equalizer=f=45").unwrap() < f.find("alimiter").unwrap());
    }

    #[test]
    fn all_effects_enabled_produce_one_deterministic_valid_chain() {
        let p = with_remix(
            &remix::REMIX_EFFECTS
                .iter()
                .map(|e| e.id)
                .collect::<Vec<_>>(),
        );
        let f = filter_for(&p);
        assert!(f.starts_with("lavfi=[") && f.ends_with(']'));
        for effect in remix::REMIX_EFFECTS {
            let dsp = remix_effect_dsp(effect.id);
            for fragment in dsp.split(',').filter(|fragment| !fragment.is_empty()) {
                // Bass-boosted and Radio share the same limiter fragment, so the expected count
                // is the number of catalog presets that emit this exact fragment.
                let expected = remix::REMIX_EFFECTS
                    .iter()
                    .filter(|candidate| {
                        remix_effect_dsp(candidate.id)
                            .split(',')
                            .any(|part| part == fragment)
                    })
                    .count();
                assert_eq!(
                    f.matches(fragment).count(),
                    expected,
                    "fragment {fragment:?} from {} must appear once per contributing preset",
                    effect.id
                );
            }
        }
        // Only one pitch block even with many speed presets active.
        assert_eq!(f.matches("asetrate=").count(), 1);
        // Product of all speed factors = 0.516511; pitch sum = -10 semitones (within range).
        let comp = remix::compose(1.0, 0, &p.remix_effects);
        assert!((comp.effective_speed - 0.516511).abs() < 1e-4);
        assert!((comp.effective_pitch + 10.0).abs() < 1e-5);
        assert!(!comp.clipped_speed && !comp.clipped_pitch);
        assert!(f.contains("asetrate=26939") && f.contains("atempo=1.781797"));
        assert_eq!(comp.active_count, 20);
    }

    #[test]
    fn remix_clamps_combined_pitch_and_speed_and_ignores_unknown_ids() {
        let mut p = with_remix(&["nightcore-plus", "ultra-sped-up"]);
        p.playback_speed = 2.0;
        p.pitch_semitones = 12;
        assert_eq!(effective_speed(&p), remix::MAX_EFFECTIVE_SPEED);
        let f = filter_for(&p);
        assert!(f.contains("asetrate=96000"));
        assert!(f.contains("atempo=0.500000"));

        let mut p = with_remix(&["slowed"]);
        p.playback_speed = 0.2;
        p.pitch_semitones = -12;
        assert_eq!(effective_speed(&p), remix::MIN_EFFECTIVE_SPEED);
        let f = filter_for(&p);
        assert!(f.contains("asetrate=24000"));
        assert!(f.contains("atempo=2.000000"));

        // Unknown / duplicate IDs are ignored (no crash, no double-applied speed).
        let p = with_remix(&["made-up", "reverb", "reverb"]);
        assert_eq!(effective_speed(&p), 1.0);
        let f = filter_for(&p);
        assert_eq!(f.matches("aecho").count(), 1);
        assert_eq!(
            build_audio_filter(&with_remix(&["bogus"]), &EqualizerSettings::default(), None),
            None
        );
        assert_eq!(effective_speed(&with_remix(&["bogus"])), 1.0);
    }

    #[test]
    fn explicit_markers_are_detected() {
        assert!(looks_explicit("Song (Explicit)", None));
        assert!(looks_explicit("Track [EXPLICIT]", None));
        assert!(looks_explicit(
            "Regular Title",
            Some("Album (Explicit Version)")
        ));
        assert!(!looks_explicit("Normal Song", Some("Normal Album")));
    }
}
