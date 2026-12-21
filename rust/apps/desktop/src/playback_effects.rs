//! Runtime application of persisted playback preferences.
//!
//! `MpvPlayer` exposes a single libavfilter graph via `set_audio_filter`. This module builds the
//! combined graph for:
//! * 10-band equalizer + preamp (existing behaviour)
//! * `normalize_volume` (dynamic loudness normalisation)
//! * `skip_silent` (trim leading/inter-track silence)
//! * `pitch` semitone shift (sample-rate resample + tempo compensation)
//! * DJ-mode low-pass/high-pass sweep during crossfade/fade-in
//! and computes equal-power fade gains used by `poll_player` when crossfade/AutoMix is enabled.
//!
//! Pure string/maths helpers are unit tested without libmpv.

use aira_core::settings::{EqualizerSettings, PlaybackSettings};
use aira_player::dsp;

/// Fallback fade duration for AutoMix when BPM metadata is unavailable.
pub const AUTOMIX_FALLBACK_MS: u32 = 8000;
/// Fade-in applied to an incoming track after a crossfade step.
pub const CROSSFADE_FADE_IN_MS: u32 = 700;
/// Maximum fade duration we allow, regardless of configured/AutoMix value.
pub const MAX_CROSSFADE_MS: u32 = 15_000;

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

    // ---- Pitch shift (semitones) ----
    let semitones = playback.pitch_semitones.clamp(-12, 12);
    if semitones != 0 {
        let factor = 2.0_f32.powf(semitones as f32 / 12.0);
        let resampled_rate = (48_000.0 * factor).round() as u32;
        let tempo = (1.0 / factor).clamp(0.25, 4.0);
        // Resample to a known rate first so the asetrate shift is deterministic for every source,
        // then compensate tempo so only pitch changes, not duration.
        filters.push(format!(
            "aformat=sample_rates=48000,asetrate={resampled_rate},aresample=48000,atempo={tempo:.6}"
        ));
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
    fn master_gain_respects_mute_and_fade() {
        assert_eq!(master_gain(0.8, true, FadeStage::None), 0.0);
        assert!((master_gain(0.8, false, FadeStage::None) - 0.8).abs() < 1e-4);
        let g = master_gain(0.5, false, FadeStage::FadeOut { progress: 0.0 });
        assert!((g - 0.5).abs() < 1e-4);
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
