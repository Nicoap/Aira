//! Pure-std DSP/audio helpers ported from the legacy Kotlin players.
//!
//! Sources of truth:
//! * Equal-power crossfade gain curves and integer-volume step loop:
//!   `VlcPlayerAdapter.performCrossfade` / `CrossfadeExoPlayerAdapter.performCrossfade`.
//! * DJ-mode filter sweeps (sigmoid time curve + exponential frequency
//!   interpolation, LPF 20 kHz -> 200 Hz outgoing, HPF 2 kHz -> 20 Hz incoming):
//!   `CrossfadeExoPlayerAdapter` constants/`performCrossfade`, and the 4th-order
//!   cascaded biquad from `core/media/media3/audio/BiquadFilter.kt`.
//! * AutoMix crossfade duration from BPM/Camelot compatibility:
//!   `VlcPlayerAdapter.resolveAutoCrossfadeDurationMs` and
//!   `CrossfadeExoPlayerAdapter.resolveAutoCrossfadeDurationMs` (identical math).
//! * 10-band equalizer frequencies, curated presets and custom-slot rules:
//!   `VlcPlayerAdapter.curatedPresets` / `setEqualizer*` / `loadEqualizer*`.
//!
//! No third-party dependencies are used. The module can be compiled and tested
//! on its own (`rustc --test dsp.rs`) before `lib.rs` declares it.

use std::fmt;

// ===========================================================================
// Crossfade gain curves
// ===========================================================================

/// Number of animation steps used by the legacy crossfade loop (`0..=50`).
pub const CROSSFADE_STEPS: u32 = 50;

/// Progress value that means "AutoMix" in the persisted `crossfade_duration`
/// setting (old `DataStoreManager.CROSSFADE_DURATION_AUTO`).
pub const CROSSFADE_DURATION_AUTO_MS: u32 = 0;

/// Minimum effective crossfade duration enforced by the legacy adapter.
pub const CROSSFADE_MIN_EFFECTIVE_MS: u32 = 1000;

/// Outgoing/incoming linear gain pair for a crossfade at one progress point.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CrossfadeGains {
    /// Gain applied to the outgoing (old) track, in `0.0..=1.0`.
    pub outgoing: f32,
    /// Gain applied to the incoming (new) track, in `0.0..=1.0`.
    pub incoming: f32,
}

impl CrossfadeGains {
    /// Equal-power gains for `progress` in `0.0..=1.0`.
    ///
    /// `outgoing = cos(progress * PI/2)`, `incoming = sin(progress * PI/2)`,
    /// so `outgoing² + incoming² == 1` (constant acoustic power).
    /// Out-of-range progress is clamped; NaN is treated as `0.0`.
    #[must_use]
    pub fn from_progress(progress: f32) -> Self {
        let progress = sanitize_progress(progress);
        if progress <= 0.0 {
            return Self {
                outgoing: 1.0,
                incoming: 0.0,
            };
        }
        if progress >= 1.0 {
            return Self {
                outgoing: 0.0,
                incoming: 1.0,
            };
        }
        let angle = progress * std::f32::consts::FRAC_PI_2;
        Self {
            outgoing: angle.cos().max(0.0),
            incoming: angle.sin().max(0.0),
        }
    }

    /// Multiplies both gains by `target_volume` (clamped to `>= 0`).
    #[must_use]
    pub fn apply_to_volume(self, target_volume: f32) -> (f32, f32) {
        let volume = if target_volume.is_nan() {
            0.0
        } else {
            target_volume.max(0.0)
        };
        (volume * self.outgoing, volume * self.incoming)
    }
}

/// Equal-power crossfade gains at `progress` (`0.0` = all outgoing,
/// `1.0` = all incoming).
#[must_use]
pub fn equal_power_gains(progress: f32) -> CrossfadeGains {
    CrossfadeGains::from_progress(progress)
}

/// Convenience tuple form of [`equal_power_gains`]:
/// `(outgoing_gain, incoming_gain)`.
#[must_use]
pub fn equal_power_crossfade(progress: f32) -> (f32, f32) {
    let gains = equal_power_gains(progress);
    (gains.outgoing, gains.incoming)
}

/// Gains for the legacy step loop (`step in 0..=total_steps`, with
/// `total_steps = CROSSFADE_STEPS` by default). `total_steps == 0` is treated
/// as an already completed transition (progress 1.0).
#[must_use]
pub fn crossfade_step_gains(step: u32, total_steps: u32) -> CrossfadeGains {
    if total_steps == 0 {
        return CrossfadeGains::from_progress(1.0);
    }
    let progress = (step.min(total_steps) as f32) / (total_steps as f32);
    CrossfadeGains::from_progress(progress)
}

/// Clamps the configured crossfade duration against the actual remaining time
/// of the outgoing track (`min(configured, remaining)` with a 1000 ms floor),
/// matching `VlcPlayerAdapter`'s `effectiveCrossfadeDurationMs`.
///
/// `actual_remaining_ms == None` means the track length/position was unknown
/// and the configured duration is used, as in the legacy fallback.
#[must_use]
pub fn effective_crossfade_duration_ms(
    configured_ms: u32,
    actual_remaining_ms: Option<i64>,
) -> u32 {
    let resolved = i64::from(configured_ms);
    let remaining = actual_remaining_ms.map_or(resolved, |remaining| remaining.max(0));
    resolved
        .min(remaining)
        .max(i64::from(CROSSFADE_MIN_EFFECTIVE_MS)) as u32
}

// ===========================================================================
// DJ-mode filter sweep (low-pass / high-pass cutoffs)
// ===========================================================================

/// Steepness of the legacy DJ filter timing sigmoid (`DJ_FILTER_SIGMOID_K`).
pub const DJ_FILTER_SIGMOID_K: f32 = 6.0;

/// Outgoing low-pass sweep start cutoff in Hz (wide open).
pub const DJ_LPF_START_HZ: f32 = 20_000.0;
/// Outgoing low-pass sweep end cutoff in Hz (muffled).
pub const DJ_LPF_END_HZ: f32 = 200.0;
/// Incoming high-pass sweep start cutoff in Hz.
pub const DJ_HPF_START_HZ: f32 = 2_000.0;
/// Incoming high-pass sweep end cutoff in Hz (wide open).
pub const DJ_HPF_END_HZ: f32 = 20.0;

/// Low-pass/high-pass cutoffs for one point of the DJ crossfade sweep.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DjFilterCutoffs {
    /// Cutoff for the outgoing track's low-pass filter, in Hz.
    pub low_pass_hz: f32,
    /// Cutoff for the incoming track's high-pass filter, in Hz.
    pub high_pass_hz: f32,
}

/// Logistic S-curve used on the time axis by the legacy DJ filter sweep:
/// `1 / (1 + exp(-k * (t - 0.5)))`.
///
/// Note: the legacy implementation deliberately does not normalize the
/// sigmoid, so at `t = 0` it is ~0.0474 and at `t = 1` it is ~0.9526. This
/// function reproduces that exact behaviour.
#[must_use]
pub fn sigmoid_curve(t: f32, k: f32) -> f32 {
    1.0 / (1.0 + (-k * (t - 0.5)).exp())
}

/// Exponential (log-frequency) interpolation between two positive frequencies:
/// `exp(ln(start) + (ln(end) - ln(start)) * t)`.
///
/// Mirrors the legacy helper: if either bound is `<= 0`, `end` is returned.
/// `t` is clamped to `0.0..=1.0` (NaN -> `0.0`).
#[must_use]
pub fn exponential_interpolate(start: f32, end: f32, t: f32) -> f32 {
    if start <= 0.0 || end <= 0.0 {
        return end;
    }
    let t = sanitize_progress(t);
    (start.ln() + (end.ln() - start.ln()) * t).exp()
}

/// DJ filter cutoffs for crossfade `progress` in `0.0..=1.0`.
///
/// The time axis is mapped through `sigmoid(t, 6.0)` and frequencies are
/// interpolated exponentially between the legacy bounds:
/// * outgoing LPF: `20_000 Hz -> 200 Hz`
/// * incoming HPF: `2_000 Hz -> 20 Hz`
///
/// At `progress = 0.5` the cutoffs are the geometric means (`2000 Hz` LPF,
/// `200 Hz` HPF); due to the unnormalized sigmoid, progress 0 and 1 stop at
/// ~0.047 / ~0.953 of the frequency range, exactly as the old adapter did.
#[must_use]
pub fn dj_filter_cutoffs(progress: f32) -> DjFilterCutoffs {
    let progress = sanitize_progress(progress);
    dj_filter_cutoffs_with(
        progress,
        DJ_FILTER_SIGMOID_K,
        DJ_LPF_START_HZ,
        DJ_LPF_END_HZ,
        DJ_HPF_START_HZ,
        DJ_HPF_END_HZ,
    )
}

/// Same as [`dj_filter_cutoffs`] with explicit curve constants (exposed for
/// hosts that want to tweak the sweep without duplicating the math).
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn dj_filter_cutoffs_with(
    progress: f32,
    sigmoid_k: f32,
    lpf_start_hz: f32,
    lpf_end_hz: f32,
    hpf_start_hz: f32,
    hpf_end_hz: f32,
) -> DjFilterCutoffs {
    let progress = sanitize_progress(progress);
    let filter_progress = sigmoid_curve(progress, sigmoid_k);
    DjFilterCutoffs {
        low_pass_hz: exponential_interpolate(lpf_start_hz, lpf_end_hz, filter_progress),
        high_pass_hz: exponential_interpolate(hpf_start_hz, hpf_end_hz, filter_progress),
    }
}

// ===========================================================================
// Biquad filter (4th order = two cascaded identical biquad stages)
// ===========================================================================

/// Filter response type (old `BiquadFilter.FilterType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterType {
    LowPass,
    HighPass,
}

/// Butterworth Q used per stage by the legacy filter (`0.707f`).
pub const BUTTERWORTH_Q: f32 = 0.707;

/// Normalized biquad coefficients (`a0` is always 1.0).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BiquadCoefficients {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a1: f64,
    pub a2: f64,
}

impl BiquadCoefficients {
    /// Passthrough coefficients.
    #[must_use]
    pub const fn identity() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
        }
    }

    /// Designs low-pass or high-pass coefficients using the legacy
    /// Audio-EQ-Cookbook formulas:
    ///
    /// * cutoff clamped to `[20, sample_rate / 2 - 1]` Hz,
    /// * `omega = 2 * PI * cutoff / sample_rate`,
    /// * `alpha = sin(omega) / (2 * q)`,
    /// * LP `b0 = b2 = (1 - cos) / 2`, `b1 = 1 - cos`,
    /// * HP `b0 = b2 = (1 + cos) / 2`, `b1 = -(1 + cos)`,
    /// * `a1 = -2 * cos`, `a2 = 1 - alpha`, all divided by `a0 = 1 + alpha`.
    ///
    /// `sample_rate == 0` returns passthrough coefficients. Non-finite or
    /// non-positive `q` falls back to [`BUTTERWORTH_Q`].
    #[must_use]
    pub fn design(cutoff_hz: f32, sample_rate: u32, q: f32, filter_type: FilterType) -> Self {
        if sample_rate == 0 {
            return Self::identity();
        }
        let sample_rate_f64 = f64::from(sample_rate);
        let nyquist_limit = (sample_rate_f64 / 2.0 - 1.0).max(20.0);
        let cutoff = if cutoff_hz.is_finite() {
            f64::from(cutoff_hz)
        } else {
            20.0
        }
        .clamp(20.0, nyquist_limit);
        let q = if q.is_finite() && q > 0.0 {
            f64::from(q)
        } else {
            f64::from(BUTTERWORTH_Q)
        };

        let omega = 2.0 * std::f64::consts::PI * cutoff / sample_rate_f64;
        let sin_omega = omega.sin();
        let cos_omega = omega.cos();
        let alpha = sin_omega / (2.0 * q);
        let raw_a0 = 1.0 + alpha;

        let (b0, b1, b2) = match filter_type {
            FilterType::LowPass => {
                let v = (1.0 - cos_omega) / 2.0;
                (v, 1.0 - cos_omega, v)
            }
            FilterType::HighPass => {
                let v = (1.0 + cos_omega) / 2.0;
                (v, -(1.0 + cos_omega), v)
            }
        };
        Self {
            b0: b0 / raw_a0,
            b1: b1 / raw_a0,
            b2: b2 / raw_a0,
            a1: (-2.0 * cos_omega) / raw_a0,
            a2: (1.0 - alpha) / raw_a0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct BiquadState {
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

impl BiquadState {
    fn process(&mut self, c: &BiquadCoefficients, input: f64) -> f64 {
        let output =
            c.b0 * input + c.b1 * self.x1 + c.b2 * self.x2 - c.a1 * self.y1 - c.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = input;
        self.y2 = self.y1;
        self.y1 = output;
        output
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Stereo 4th-order biquad filter: two cascaded identical biquad stages
/// (24 dB/octave nominal roll-off), with independent state per channel.
///
/// Port of `com.wavora.media3.audio.BiquadFilter`. Used as the incoming HPF and
/// outgoing LPF of the DJ crossfade; drive its cutoffs with
/// [`dj_filter_cutoffs`] and update it once per animation step.
#[derive(Clone, Debug)]
pub struct BiquadFilter {
    cutoff_hz: f32,
    sample_rate: u32,
    q: f32,
    filter_type: FilterType,
    coefficients: BiquadCoefficients,
    left: [BiquadState; 2],
    right: [BiquadState; 2],
}

impl BiquadFilter {
    /// Creates a filter with default Butterworth Q.
    #[must_use]
    pub fn new(cutoff_hz: f32, sample_rate: u32, filter_type: FilterType) -> Self {
        Self::with_q(cutoff_hz, sample_rate, BUTTERWORTH_Q, filter_type)
    }

    /// Creates a filter with an explicit per-stage Q.
    #[must_use]
    pub fn with_q(cutoff_hz: f32, sample_rate: u32, q: f32, filter_type: FilterType) -> Self {
        let coefficients = BiquadCoefficients::design(cutoff_hz, sample_rate, q, filter_type);
        Self {
            cutoff_hz,
            sample_rate,
            q,
            filter_type,
            coefficients,
            left: [BiquadState::default(); 2],
            right: [BiquadState::default(); 2],
        }
    }

    /// Current (unclamped) requested cutoff in Hz.
    #[must_use]
    pub fn cutoff_hz(&self) -> f32 {
        self.cutoff_hz
    }

    /// Sample rate in Hz.
    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Current filter type.
    #[must_use]
    pub fn filter_type(&self) -> FilterType {
        self.filter_type
    }

    /// Current normalized coefficients (shared by both stages).
    #[must_use]
    pub fn coefficients(&self) -> BiquadCoefficients {
        self.coefficients
    }

    /// Updates the cutoff and recomputes coefficients without clearing state
    /// (smooth parameter sweep, matching the legacy `updateCoefficients`).
    pub fn set_cutoff_hz(&mut self, cutoff_hz: f32) {
        self.cutoff_hz = cutoff_hz;
        self.recompute();
    }

    /// Changes the filter type and recomputes coefficients kept on the same state.
    pub fn set_filter_type(&mut self, filter_type: FilterType) {
        if self.filter_type != filter_type {
            self.filter_type = filter_type;
            self.recompute();
        }
    }

    /// Changes the sample rate and recomputes coefficients.
    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        if self.sample_rate != sample_rate {
            self.sample_rate = sample_rate;
            self.recompute();
        }
    }

    fn recompute(&mut self) {
        self.coefficients =
            BiquadCoefficients::design(self.cutoff_hz, self.sample_rate, self.q, self.filter_type);
    }

    /// Processes one mono sample through both cascaded stages (uses left state,
    /// matching the legacy `processSampleMono`).
    pub fn process_mono(&mut self, input: f64) -> f64 {
        let mid = self.left[0].process(&self.coefficients, input);
        self.left[1].process(&self.coefficients, mid)
    }

    /// Processes one stereo sample pair with independent per-channel state.
    pub fn process_stereo(&mut self, left: f64, right: f64) -> (f64, f64) {
        let left_mid = self.left[0].process(&self.coefficients, left);
        let left_out = self.left[1].process(&self.coefficients, left_mid);
        let right_mid = self.right[0].process(&self.coefficients, right);
        let right_out = self.right[1].process(&self.coefficients, right_mid);
        (left_out, right_out)
    }

    /// Clears all delay-line state (both stages, both channels).
    pub fn reset(&mut self) {
        for state in &mut self.left {
            state.reset();
        }
        for state in &mut self.right {
            state.reset();
        }
    }
}

// ===========================================================================
// AutoMix duration (BPM + Camelot key compatibility)
// ===========================================================================

/// Fallback AutoMix duration when BPM metadata is missing/invalid.
pub const AUTO_FALLBACK_DURATION_MS: u32 = 30_000;
/// Minimum AutoMix duration.
pub const AUTO_MIN_DURATION_MS: u32 = 20_000;
/// Maximum AutoMix duration.
pub const AUTO_MAX_DURATION_MS: u32 = 45_000;
/// Beat-count options the adjusted target is snapped to.
pub const AUTO_BEAT_COUNT_OPTIONS: [u32; 9] = [8, 16, 24, 32, 40, 48, 64, 80, 96];
/// Beat count used if snapping somehow finds nothing.
pub const AUTO_DEFAULT_BEAT_COUNT: u32 = 32;
/// BPM gap -> duration scale (`0% -> 1.0x`, `25% -> 1.5x`).
pub const BPM_GAP_DURATION_SCALE: f64 = 2.0;
/// Key gap factor when key metadata is missing.
pub const UNKNOWN_GAP_DEFAULT_FACTOR: f64 = 1.25;

/// Audio analysis metadata for one track (from TIDAL via `new_format`:
/// `bpm`, `musicKey`, `keyScale`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SongAudioMeta {
    pub bpm: Option<i32>,
    pub key: Option<String>,
    pub key_scale: Option<String>,
}

impl SongAudioMeta {
    /// Convenience constructor accepting optional string slices.
    #[must_use]
    pub fn new(bpm: Option<i32>, key: Option<&str>, key_scale: Option<&str>) -> Self {
        Self {
            bpm,
            key: key.map(str::to_owned),
            key_scale: key_scale.map(str::to_owned),
        }
    }

    /// Convenience constructor for metadata without a key.
    #[must_use]
    pub fn from_bpm(bpm: Option<i32>) -> Self {
        Self {
            bpm,
            key: None,
            key_scale: None,
        }
    }
}

/// Camelot wheel position (number 1..=12, `A` = minor / `B` = major).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CamelotCode {
    pub number: u8,
    pub is_minor: bool,
}

impl fmt::Display for CamelotCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}{}",
            self.number,
            if self.is_minor { 'A' } else { 'B' }
        )
    }
}

/// Maps a key name to its chromatic semitone (`C=0, C#/Db=1, ... B=11`),
/// returning `None` for unknown keys (legacy `keyToSemitone`).
#[must_use]
pub fn key_to_semitone(key: &str) -> Option<u8> {
    match key.trim() {
        "C" => Some(0),
        "C#" | "Db" => Some(1),
        "D" => Some(2),
        "D#" | "Eb" => Some(3),
        "E" => Some(4),
        "F" => Some(5),
        "F#" | "Gb" => Some(6),
        "G" => Some(7),
        "G#" | "Ab" => Some(8),
        "A" => Some(9),
        "A#" | "Bb" => Some(10),
        "B" => Some(11),
        _ => None,
    }
}

/// Maps `(key, key_scale)` to a Camelot code.
///
/// Minor is detected with the legacy rule
/// `key_scale.uppercase().contains("MIN")`; anything else (including missing
/// or `"MAJOR"`) is treated as major.
#[must_use]
pub fn key_to_camelot(key: &str, key_scale: Option<&str>) -> Option<CamelotCode> {
    let semitone = usize::from(key_to_semitone(key)?);
    let is_minor = key_scale
        .map(|scale| scale.to_ascii_uppercase().contains("MIN"))
        .unwrap_or(false);
    //                                C  C# D  D# E  F  F# G  G# A  A# B
    const MINOR_CAMELOT_BY_PITCH: [u8; 12] = [5, 12, 7, 2, 9, 4, 11, 6, 1, 8, 3, 10];
    const MAJOR_CAMELOT_BY_PITCH: [u8; 12] = [8, 3, 10, 5, 12, 7, 2, 9, 4, 11, 6, 1];
    let number = if is_minor {
        MINOR_CAMELOT_BY_PITCH[semitone]
    } else {
        MAJOR_CAMELOT_BY_PITCH[semitone]
    };
    Some(CamelotCode { number, is_minor })
}

/// Camelot wheel distance: circular number distance (0..=6) plus 1 when the
/// minor/major type differs.
#[must_use]
pub fn camelot_distance(a: CamelotCode, b: CamelotCode) -> u8 {
    let number_diff = u16::from(a.number.abs_diff(b.number));
    let circular = number_diff.min(12u16.saturating_sub(number_diff));
    let type_diff = u16::from(a.is_minor != b.is_minor);
    (circular + type_diff) as u8
}

/// Base AutoMix target duration for the current BPM: linear interpolation
/// `70 BPM -> 30 s`, `170 BPM -> 7 s`, clamped to the 70..170 range.
#[must_use]
pub fn bpm_target_duration_ms(bpm: i32) -> f64 {
    let clamped = bpm.clamp(70, 170);
    30_000.0 - f64::from(clamped - 70) * 230.0
}

/// BPM gap -> duration multiplier, normalizing half-time/double-time tempos
/// (`ratio` folded into `0.67..=1.5`): `1.0 + |1 - ratio| * 2.0`.
#[must_use]
pub fn bpm_gap_duration_factor(current_bpm: i32, next_bpm: i32) -> f64 {
    if current_bpm <= 0 || next_bpm <= 0 {
        return 1.0;
    }
    let mut ratio = f64::from(next_bpm) / f64::from(current_bpm);
    while ratio > 1.5 {
        ratio /= 2.0;
    }
    while ratio < 0.67 {
        ratio *= 2.0;
    }
    let gap_percent = (1.0 - ratio).abs();
    1.0 + gap_percent * BPM_GAP_DURATION_SCALE
}

/// Key (Camelot distance) -> duration multiplier.
///
/// Missing key metadata returns `1.25`; unparseable key names return `1.0`
/// (or `1.0` when either Camelot mapping fails), matching the legacy code.
#[must_use]
pub fn key_gap_duration_factor(current: &SongAudioMeta, next: &SongAudioMeta) -> f64 {
    let Some(current_key) = current.key.as_deref() else {
        return UNKNOWN_GAP_DEFAULT_FACTOR;
    };
    let Some(next_key) = next.key.as_deref() else {
        return UNKNOWN_GAP_DEFAULT_FACTOR;
    };
    let Some(current_camelot) = key_to_camelot(current_key, current.key_scale.as_deref()) else {
        return 1.0;
    };
    let Some(next_camelot) = key_to_camelot(next_key, next.key_scale.as_deref()) else {
        return 1.0;
    };
    match camelot_distance(current_camelot, next_camelot) {
        0 | 1 => 1.0,
        2 => 1.1,
        3 | 4 => 1.25,
        _ => 1.4,
    }
}

/// Resolves the AutoMix crossfade duration in milliseconds for a
/// current -> next transition.
///
/// Algorithm (identical in VLC and Media3 adapters):
/// 1. Missing or non-positive BPM for either track -> 30 000 ms fallback.
/// 2. Base target from current BPM (`70 -> 30 s`, `170 -> 7 s`).
/// 3. Multiply by BPM gap factor (tempo compatibility) and key gap factor
///    (Camelot wheel compatibility).
/// 4. Snap to the beat-count option in `[8,16,24,32,40,48,64,80,96]` whose
///    duration (`count * 60000 / current_bpm`) is closest to the adjusted target.
/// 5. Truncate to integer ms and clamp to `20_000..=45_000`.
#[must_use]
pub fn auto_crossfade_duration_ms(current: &SongAudioMeta, next: &SongAudioMeta) -> u32 {
    let (Some(current_bpm), Some(next_bpm)) = (current.bpm, next.bpm) else {
        return AUTO_FALLBACK_DURATION_MS;
    };
    if current_bpm <= 0 || next_bpm <= 0 {
        return AUTO_FALLBACK_DURATION_MS;
    }

    let beat_ms = 60_000.0 / f64::from(current_bpm);
    let base_target_ms = bpm_target_duration_ms(current_bpm);
    let bpm_gap_factor = bpm_gap_duration_factor(current_bpm, next_bpm);
    let key_gap_factor = key_gap_duration_factor(current, next);
    let adjusted_target_ms = base_target_ms * bpm_gap_factor * key_gap_factor;

    let mut best_beat_count = AUTO_DEFAULT_BEAT_COUNT;
    let mut best_diff = f64::INFINITY;
    for &option in &AUTO_BEAT_COUNT_OPTIONS {
        let diff = (f64::from(option) * beat_ms - adjusted_target_ms).abs();
        if diff < best_diff {
            best_diff = diff;
            best_beat_count = option;
        }
    }
    let duration = (f64::from(best_beat_count) * beat_ms) as i64;
    duration.clamp(
        i64::from(AUTO_MIN_DURATION_MS),
        i64::from(AUTO_MAX_DURATION_MS),
    ) as u32
}

// ===========================================================================
// 10-band equalizer
// ===========================================================================

/// Number of bands in the legacy VLC desktop equalizer.
pub const EQUALIZER_BAND_COUNT: usize = 10;
/// Center frequencies (Hz) of the 10 legacy VLC equalizer bands.
pub const EQUALIZER_BAND_FREQS: [f32; EQUALIZER_BAND_COUNT] = [
    31.25, 62.5, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];
/// Minimum preamp/band gain in dB.
pub const EQ_MIN_GAIN_DB: f32 = -20.0;
/// Maximum preamp/band gain in dB.
pub const EQ_MAX_GAIN_DB: f32 = 20.0;
/// Name of the flat curated preset.
pub const EQ_PRESET_FLAT: &str = "Flat";
/// Name of user custom slot 1 (persisted as `equalizer_custom1_*`).
pub const EQ_CUSTOM_1_NAME: &str = "Custom 1";
/// Name of user custom slot 2 (persisted as `equalizer_custom2_*`).
pub const EQ_CUSTOM_2_NAME: &str = "Custom 2";

/// A curated equalizer preset (preamp + 10 band gains in dB).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EqPreset {
    pub name: &'static str,
    pub preamp_db: f32,
    pub bands_db: [f32; EQUALIZER_BAND_COUNT],
}

/// Curated presets in the exact order/values of `VlcPlayerAdapter.curatedPresets`
/// (replaces libVLC's built-in Winamp-era presets).
pub const EQUALIZER_PRESETS: [EqPreset; 10] = [
    EqPreset {
        name: "Flat",
        preamp_db: 0.0,
        bands_db: [0.0; 10],
    },
    EqPreset {
        name: "Bass Boost",
        preamp_db: -2.0,
        bands_db: [6.0, 5.0, 3.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    },
    EqPreset {
        name: "Vocal Boost",
        preamp_db: 0.0,
        bands_db: [-2.0, -1.0, 0.0, 2.0, 4.0, 4.0, 2.0, 0.0, -1.0, -1.0],
    },
    EqPreset {
        name: "Treble Boost",
        preamp_db: -2.0,
        bands_db: [0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 3.0, 5.0, 6.0, 6.0],
    },
    EqPreset {
        name: "V-Shape",
        preamp_db: -2.0,
        bands_db: [5.0, 4.0, 2.0, 0.0, -3.0, -3.0, 0.0, 2.0, 4.0, 5.0],
    },
    EqPreset {
        name: "Podcast",
        preamp_db: 2.0,
        bands_db: [-6.0, -4.0, -2.0, 0.0, 3.0, 4.0, 3.0, 0.0, -2.0, -4.0],
    },
    EqPreset {
        name: "Rock",
        preamp_db: -1.0,
        bands_db: [4.0, 3.0, 1.0, 0.0, -1.0, 0.0, 1.0, 3.0, 4.0, 4.0],
    },
    EqPreset {
        name: "Pop",
        preamp_db: 0.0,
        bands_db: [-1.0, 0.0, 2.0, 4.0, 4.0, 2.0, 0.0, -1.0, -1.0, -1.0],
    },
    EqPreset {
        name: "Electronic",
        preamp_db: -2.0,
        bands_db: [5.0, 4.0, 1.0, 0.0, -2.0, -1.0, 0.0, 2.0, 4.0, 5.0],
    },
    EqPreset {
        name: "Acoustic",
        preamp_db: 0.0,
        bands_db: [3.0, 2.0, 1.0, 0.0, 0.0, 1.0, 2.0, 2.0, 1.0, 0.0],
    },
];

/// All curated presets in legacy order.
#[must_use]
pub fn equalizer_presets() -> &'static [EqPreset] {
    &EQUALIZER_PRESETS
}

/// Names of all curated presets in legacy order.
#[must_use]
pub fn equalizer_preset_names() -> Vec<&'static str> {
    EQUALIZER_PRESETS.iter().map(|preset| preset.name).collect()
}

/// Finds a curated preset by exact (case-sensitive) name.
#[must_use]
pub fn find_equalizer_preset(name: &str) -> Option<&'static EqPreset> {
    EQUALIZER_PRESETS.iter().find(|preset| preset.name == name)
}

/// Errors from equalizer preset/custom-slot validation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EqError {
    /// Unknown curated preset name (legacy behavior: warn and leave state alone).
    UnknownPreset(String),
    /// Custom slot must be 1 or 2 (old `require(slot == 1 || slot == 2)`).
    InvalidCustomSlot(i32),
    /// Equalizer band index outside `0..10`.
    BandIndexOutOfBounds { index: usize, band_count: usize },
}

impl fmt::Display for EqError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownPreset(name) => write!(f, "unknown equalizer preset '{name}'"),
            Self::InvalidCustomSlot(slot) => {
                write!(f, "custom equalizer slot must be 1 or 2, got {slot}")
            }
            Self::BandIndexOutOfBounds { index, band_count } => {
                write!(
                    f,
                    "equalizer band index {index} out of bounds (count {band_count})"
                )
            }
        }
    }
}

impl std::error::Error for EqError {}

/// Validated custom-slot selector (`Custom 1` = 1, `Custom 2` = 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CustomSlot {
    One,
    Two,
}

impl CustomSlot {
    /// Validates a numeric slot id; only `1` and `2` are valid.
    pub fn from_number(slot: i32) -> Result<Self, EqError> {
        match slot {
            1 => Ok(Self::One),
            2 => Ok(Self::Two),
            other => Err(EqError::InvalidCustomSlot(other)),
        }
    }

    /// Numeric slot id (`1` or `2`) as used by the old `loadEqualizerCustomSlot`.
    #[must_use]
    pub fn number(self) -> u8 {
        match self {
            Self::One => 1,
            Self::Two => 2,
        }
    }

    /// Legacy persisted/display name (`"Custom 1"` / `"Custom 2"`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::One => EQ_CUSTOM_1_NAME,
            Self::Two => EQ_CUSTOM_2_NAME,
        }
    }

    /// Resolves `"Custom 1"` / `"Custom 2"` back to a slot.
    #[must_use]
    pub fn from_preset_name(name: &str) -> Option<Self> {
        match name {
            EQ_CUSTOM_1_NAME => Some(Self::One),
            EQ_CUSTOM_2_NAME => Some(Self::Two),
            _ => None,
        }
    }

    fn index(self) -> usize {
        match self {
            Self::One => 0,
            Self::Two => 1,
        }
    }
}

/// Clamps a preamp/band gain to `-20..=20 dB`. NaN is sanitized to `0.0`.
#[must_use]
pub fn clamp_eq_gain_db(gain_db: f32) -> f32 {
    if gain_db.is_nan() {
        0.0
    } else {
        gain_db.clamp(EQ_MIN_GAIN_DB, EQ_MAX_GAIN_DB)
    }
}

/// Validates a preamp value (`-20..=20 dB`).
#[must_use]
pub fn validate_equalizer_preamp(preamp_db: f32) -> f32 {
    clamp_eq_gain_db(preamp_db)
}

/// Validates a band list into exactly 10 clamped dB values.
///
/// Missing entries are padded with `0.0` (legacy `getEqualizerBandAmps` pads
/// with zeros); extra entries beyond 10 are ignored.
#[must_use]
pub fn validate_equalizer_bands(bands: &[f32]) -> [f32; EQUALIZER_BAND_COUNT] {
    let mut validated = [0.0; EQUALIZER_BAND_COUNT];
    for (index, slot) in validated.iter_mut().enumerate() {
        if let Some(&gain) = bands.get(index) {
            *slot = clamp_eq_gain_db(gain);
        }
    }
    validated
}

/// Parses the comma-separated `equalizer_band_amps` DataStore value.
///
/// Mirrors legacy `parseBandAmps`: blank -> empty list; otherwise split on `,`,
/// trim, parse each token as `f32`, skip unparseable tokens (which, as in the
/// old code, compacts the list rather than preserving holes).
#[must_use]
pub fn parse_band_amps(raw: &str) -> Vec<f32> {
    if raw.trim().is_empty() {
        return Vec::new();
    }
    raw.split(',')
        .filter_map(|part| part.trim().parse::<f32>().ok())
        .collect()
}

/// Formats band gains for DataStore (`amps.joinToString(",")`).
#[must_use]
pub fn format_band_amps(bands: &[f32]) -> String {
    bands
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// Validated preamp + 10-band settings (copyable value object).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EqValues {
    pub preamp_db: f32,
    pub bands_db: [f32; EQUALIZER_BAND_COUNT],
}

impl EqValues {
    /// Flat response: 0 dB preamp, all bands 0 dB.
    pub const FLAT: Self = Self {
        preamp_db: 0.0,
        bands_db: [0.0; EQUALIZER_BAND_COUNT],
    };

    /// Builds validated values from a raw preamp and band slice.
    #[must_use]
    pub fn from_raw(preamp_db: f32, bands: &[f32]) -> Self {
        Self {
            preamp_db: validate_equalizer_preamp(preamp_db),
            bands_db: validate_equalizer_bands(bands),
        }
    }

    /// Builds validated values from a curated preset.
    #[must_use]
    pub fn from_preset(preset: &EqPreset) -> Self {
        Self::from_raw(preset.preamp_db, &preset.bands_db)
    }
}

impl Default for EqValues {
    fn default() -> Self {
        Self::FLAT
    }
}

/// Persisted equalizer fields as stored in DataStore
/// (`equalizer_enabled`, `equalizer_preamp`, `equalizer_band_amps`,
/// `equalizer_preset_name`, `equalizer_custom1_*`, `equalizer_custom2_*`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PersistedEqualizer {
    pub enabled: bool,
    pub preamp_db: f32,
    pub band_amps: String,
    pub preset_name: String,
    pub custom1_preamp_db: f32,
    pub custom1_band_amps: String,
    pub custom2_preamp_db: f32,
    pub custom2_band_amps: String,
}

/// Stateful 10-band equalizer mirroring `VlcPlayerAdapter`'s preset/custom-slot
/// semantics.
///
/// * Editing preamp/bands while a custom slot is selected persists the edit
///   into that slot and keeps the slot selected.
/// * Editing while a curated preset or manual state is selected clears
///   `preset_name` to `None` (manual).
/// * `reset_to_default`: custom slot -> flat (slot stays selected and is
///   reset); curated preset -> reload that preset; manual/unknown -> load Flat.
#[derive(Clone, Debug, PartialEq)]
pub struct EqualizerState {
    enabled: bool,
    values: EqValues,
    preset_name: Option<String>,
    custom_slots: [EqValues; 2],
}

impl Default for EqualizerState {
    fn default() -> Self {
        Self::new()
    }
}

impl EqualizerState {
    /// Creates disabled, flat, manual equalizer state with two flat custom slots.
    #[must_use]
    pub fn new() -> Self {
        Self {
            enabled: false,
            values: EqValues::FLAT,
            preset_name: None,
            custom_slots: [EqValues::FLAT; 2],
        }
    }

    /// Restores state from persisted DataStore values, clamping invalid gains
    /// and padding missing band values with zeros.
    #[must_use]
    pub fn from_persisted(persisted: &PersistedEqualizer) -> Self {
        let parse_values = |preamp_db: f32, raw: &str| {
            let parsed = parse_band_amps(raw);
            EqValues::from_raw(preamp_db, &parsed)
        };
        Self {
            enabled: persisted.enabled,
            values: parse_values(persisted.preamp_db, &persisted.band_amps),
            preset_name: if persisted.preset_name.trim().is_empty() {
                None
            } else {
                Some(persisted.preset_name.clone())
            },
            custom_slots: [
                parse_values(persisted.custom1_preamp_db, &persisted.custom1_band_amps),
                parse_values(persisted.custom2_preamp_db, &persisted.custom2_band_amps),
            ],
        }
    }

    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    #[must_use]
    pub fn preamp_db(&self) -> f32 {
        self.values.preamp_db
    }

    /// Current band gains in dB (always 10 bands).
    #[must_use]
    pub fn bands_db(&self) -> [f32; EQUALIZER_BAND_COUNT] {
        self.values.bands_db
    }

    /// Current validated values.
    #[must_use]
    pub fn values(&self) -> EqValues {
        self.values
    }

    /// Current selected preset name: curated name, `"Custom 1"` / `"Custom 2"`,
    /// or `None` for manual.
    #[must_use]
    pub fn preset_name(&self) -> Option<&str> {
        self.preset_name.as_deref()
    }

    /// Reads the stored values of a custom slot (validated).
    #[must_use]
    pub fn custom_slot(&self, slot: CustomSlot) -> EqValues {
        self.custom_slots[slot.index()]
    }

    fn commit_edit(&mut self) {
        match self.preset_name.as_deref() {
            Some(EQ_CUSTOM_1_NAME) => self.custom_slots[0] = self.values,
            Some(EQ_CUSTOM_2_NAME) => self.custom_slots[1] = self.values,
            _ => self.preset_name = None,
        }
    }

    /// Sets the preamp (clamped) and applies the legacy persist/edit rule.
    pub fn set_preamp_db(&mut self, preamp_db: f32) {
        self.values.preamp_db = validate_equalizer_preamp(preamp_db);
        self.commit_edit();
    }

    /// Sets one band gain (clamped) and applies the legacy persist/edit rule.
    pub fn set_band_db(&mut self, index: usize, gain_db: f32) -> Result<(), EqError> {
        if index >= EQUALIZER_BAND_COUNT {
            return Err(EqError::BandIndexOutOfBounds {
                index,
                band_count: EQUALIZER_BAND_COUNT,
            });
        }
        self.values.bands_db[index] = clamp_eq_gain_db(gain_db);
        self.commit_edit();
        Ok(())
    }

    /// Loads a curated preset by name. Unknown names return
    /// [`EqError::UnknownPreset`] and leave state unchanged (legacy no-op).
    pub fn load_preset(&mut self, name: &str) -> Result<(), EqError> {
        let Some(preset) = find_equalizer_preset(name) else {
            return Err(EqError::UnknownPreset(name.to_owned()));
        };
        self.values = EqValues::from_preset(preset);
        self.preset_name = Some(preset.name.to_owned());
        Ok(())
    }

    /// Loads a custom slot's stored values and selects it by name.
    pub fn load_custom_slot(&mut self, slot: CustomSlot) {
        self.values = self.custom_slots[slot.index()];
        self.preset_name = Some(slot.name().to_owned());
    }

    /// Numeric variant of [`Self::load_custom_slot`]; validates `slot` is 1 or 2.
    pub fn load_custom_slot_number(&mut self, slot: i32) -> Result<(), EqError> {
        let slot = CustomSlot::from_number(slot)?;
        self.load_custom_slot(slot);
        Ok(())
    }

    /// Stores validated values into a custom slot without changing the current
    /// selection (equivalent to persisting `equalizer_customN_*`).
    pub fn set_custom_slot(&mut self, slot: CustomSlot, preamp_db: f32, bands: &[f32]) {
        self.custom_slots[slot.index()] = EqValues::from_raw(preamp_db, bands);
    }

    /// Numeric variant of [`Self::set_custom_slot`]; validates `slot` is 1 or 2
    /// and clamps preamp/bands to `-20..=20 dB`.
    pub fn set_custom_slot_number(
        &mut self,
        slot: i32,
        preamp_db: f32,
        bands: &[f32],
    ) -> Result<(), EqError> {
        let slot = CustomSlot::from_number(slot)?;
        self.set_custom_slot(slot, preamp_db, bands);
        Ok(())
    }

    /// Legacy `resetEqualizerToDefault` behaviour.
    pub fn reset_to_default(&mut self) {
        match self.preset_name.clone().as_deref() {
            Some(EQ_CUSTOM_1_NAME) => {
                self.values = EqValues::FLAT;
                self.custom_slots[0] = EqValues::FLAT;
            }
            Some(EQ_CUSTOM_2_NAME) => {
                self.values = EqValues::FLAT;
                self.custom_slots[1] = EqValues::FLAT;
            }
            Some(current) if find_equalizer_preset(current).is_some() => {
                if let Some(preset) = find_equalizer_preset(current) {
                    self.values = EqValues::from_preset(preset);
                }
            }
            _ => {
                if let Some(flat) = find_equalizer_preset(EQ_PRESET_FLAT) {
                    self.values = EqValues::from_preset(flat);
                    self.preset_name = Some(EQ_PRESET_FLAT.to_owned());
                }
            }
        }
    }
}

// ===========================================================================
// Internal helpers
// ===========================================================================

fn sanitize_progress(progress: f32) -> f32 {
    if progress.is_nan() {
        0.0
    } else {
        progress.clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_close_f32(actual: f32, expected: f32, epsilon: f32) {
        assert!(
            (actual - expected).abs() <= epsilon,
            "expected {expected}, got {actual} (epsilon {epsilon})"
        );
    }

    fn assert_close_f64(actual: f64, expected: f64, epsilon: f64) {
        assert!(
            (actual - expected).abs() <= epsilon,
            "expected {expected}, got {actual} (epsilon {epsilon})"
        );
    }

    // ---------------- Crossfade ----------------

    #[test]
    fn equal_power_endpoints_and_midpoint() {
        let start = equal_power_gains(0.0);
        assert_eq!((start.outgoing, start.incoming), (1.0, 0.0));
        let end = equal_power_gains(1.0);
        assert_eq!((end.outgoing, end.incoming), (0.0, 1.0));
        let mid = equal_power_gains(0.5);
        let expected = 0.5f32.sqrt();
        assert_close_f32(mid.outgoing, expected, 1e-6);
        assert_close_f32(mid.incoming, expected, 1e-6);
        assert_eq!(equal_power_crossfade(0.5), (mid.outgoing, mid.incoming));
    }

    #[test]
    fn equal_power_constant_power_and_monotonicity() {
        let mut previous_out = 1.0f32;
        let mut previous_in = 0.0f32;
        for step in 0..=100 {
            let progress = step as f32 / 100.0;
            let gains = equal_power_gains(progress);
            let power = gains.outgoing * gains.outgoing + gains.incoming * gains.incoming;
            assert_close_f32(power, 1.0, 1e-5);
            assert!(gains.outgoing <= previous_out + 1e-6);
            assert!(gains.incoming >= previous_in - 1e-6);
            if step == 0 {
                assert_eq!(gains.outgoing, 1.0);
                assert_eq!(gains.incoming, 0.0);
            }
            previous_out = gains.outgoing;
            previous_in = gains.incoming;
        }
    }

    #[test]
    fn equal_power_clamps_progress_and_handles_nan() {
        assert_eq!(
            equal_power_gains(-1.0),
            CrossfadeGains {
                outgoing: 1.0,
                incoming: 0.0
            }
        );
        assert_eq!(
            equal_power_gains(2.5),
            CrossfadeGains {
                outgoing: 0.0,
                incoming: 1.0
            }
        );
        assert_eq!(
            equal_power_gains(f32::NAN),
            CrossfadeGains {
                outgoing: 1.0,
                incoming: 0.0
            }
        );
        assert_eq!(
            equal_power_gains(f32::INFINITY),
            CrossfadeGains {
                outgoing: 0.0,
                incoming: 1.0
            }
        );
        assert_eq!(
            equal_power_gains(f32::NEG_INFINITY),
            CrossfadeGains {
                outgoing: 1.0,
                incoming: 0.0
            }
        );
    }

    #[test]
    fn crossfade_volume_scaling_and_steps() {
        let gains = equal_power_gains(0.5);
        let (out, incoming) = gains.apply_to_volume(0.8);
        assert_close_f32(out, 0.8 * gains.outgoing, 1e-6);
        assert_close_f32(incoming, 0.8 * gains.incoming, 1e-6);
        assert_eq!(gains.apply_to_volume(-5.0), (0.0, 0.0));

        assert_eq!(
            crossfade_step_gains(0, CROSSFADE_STEPS),
            equal_power_gains(0.0)
        );
        assert_eq!(
            crossfade_step_gains(CROSSFADE_STEPS / 2, CROSSFADE_STEPS),
            equal_power_gains(0.5)
        );
        assert_eq!(
            crossfade_step_gains(CROSSFADE_STEPS, CROSSFADE_STEPS),
            equal_power_gains(1.0)
        );
        assert_eq!(
            crossfade_step_gains(999, CROSSFADE_STEPS),
            equal_power_gains(1.0)
        );
        assert_eq!(
            crossfade_step_gains(0, 0),
            CrossfadeGains {
                outgoing: 0.0,
                incoming: 1.0
            }
        );
    }

    #[test]
    fn effective_crossfade_duration_floor_and_clamp() {
        assert_eq!(effective_crossfade_duration_ms(5000, Some(3000)), 3000);
        assert_eq!(effective_crossfade_duration_ms(5000, Some(8000)), 5000);
        assert_eq!(effective_crossfade_duration_ms(5000, Some(200)), 1000);
        assert_eq!(effective_crossfade_duration_ms(5000, Some(-50)), 1000);
        assert_eq!(effective_crossfade_duration_ms(5000, None), 5000);
        assert_eq!(effective_crossfade_duration_ms(300, None), 1000);
    }

    // ---------------- DJ filter ----------------

    #[test]
    fn sigmoid_and_exponential_helpers_match_legacy() {
        assert_close_f32(sigmoid_curve(0.5, DJ_FILTER_SIGMOID_K), 0.5, 1e-6);
        let at_zero = sigmoid_curve(0.0, DJ_FILTER_SIGMOID_K);
        let at_one = sigmoid_curve(1.0, DJ_FILTER_SIGMOID_K);
        assert_close_f32(at_zero, 1.0 / (1.0 + 3.0f32.exp()), 1e-6);
        assert_close_f32(at_zero + at_one, 1.0, 1e-6);
        assert_close_f32(at_zero, 0.04742587, 1e-5);

        assert_close_f32(exponential_interpolate(100.0, 400.0, 0.0), 100.0, 1e-4);
        assert_close_f32(exponential_interpolate(100.0, 400.0, 1.0), 400.0, 1e-3);
        assert_close_f32(exponential_interpolate(100.0, 400.0, 0.5), 200.0, 1e-3);
        assert_close_f32(exponential_interpolate(0.0, 400.0, 0.5), 400.0, 1e-6);
        assert_close_f32(exponential_interpolate(100.0, -1.0, 0.5), -1.0, 1e-6);
        assert_close_f32(exponential_interpolate(100.0, 400.0, 2.0), 400.0, 1e-3);
    }

    #[test]
    fn dj_filter_cutoffs_midpoint_and_bounds() {
        let mid = dj_filter_cutoffs(0.5);
        assert_close_f32(mid.low_pass_hz, 2000.0, 0.5);
        assert_close_f32(mid.high_pass_hz, 200.0, 0.05);

        let start = dj_filter_cutoffs(0.0);
        let end = dj_filter_cutoffs(1.0);
        assert!(start.low_pass_hz < DJ_LPF_START_HZ);
        assert!(start.low_pass_hz > DJ_LPF_END_HZ);
        assert!(end.low_pass_hz > DJ_LPF_END_HZ);
        assert!(end.low_pass_hz < start.low_pass_hz);
        assert!(start.high_pass_hz < DJ_HPF_START_HZ);
        assert!(start.high_pass_hz > DJ_HPF_END_HZ);
        assert!(end.high_pass_hz > DJ_HPF_END_HZ);
        assert!(end.high_pass_hz < start.high_pass_hz);

        // Exact legacy formula at progress 0 and 1 (unnormalized sigmoid).
        let expected_start_lpf =
            exponential_interpolate(DJ_LPF_START_HZ, DJ_LPF_END_HZ, sigmoid_curve(0.0, 6.0));
        assert_close_f32(start.low_pass_hz, expected_start_lpf, 1e-3);
        assert_close_f32(dj_filter_cutoffs(-1.0).low_pass_hz, start.low_pass_hz, 1e-4);
        assert_close_f32(dj_filter_cutoffs(2.0).high_pass_hz, end.high_pass_hz, 1e-4);

        // Monotonic sweep across progress.
        let mut previous = dj_filter_cutoffs(0.0);
        for step in 1..=20 {
            let current = dj_filter_cutoffs(step as f32 / 20.0);
            assert!(current.low_pass_hz <= previous.low_pass_hz + 1e-3);
            assert!(current.high_pass_hz <= previous.high_pass_hz + 1e-3);
            previous = current;
        }
    }

    #[test]
    fn dj_filter_custom_bounds_work() {
        let cutoffs = dj_filter_cutoffs_with(0.5, 6.0, 8000.0, 800.0, 1000.0, 100.0);
        assert_close_f32(cutoffs.low_pass_hz, (8000.0f32 * 800.0).sqrt(), 0.5);
        assert_close_f32(cutoffs.high_pass_hz, (1000.0f32 * 100.0).sqrt(), 0.05);
    }

    // ---------------- Biquad ----------------

    #[test]
    fn biquad_coefficients_dc_gain() {
        let lp = BiquadCoefficients::design(1000.0, 48_000, BUTTERWORTH_Q, FilterType::LowPass);
        let lp_dc_gain = (lp.b0 + lp.b1 + lp.b2) / (1.0 + lp.a1 + lp.a2);
        assert_close_f64(lp_dc_gain, 1.0, 1e-9);

        let hp = BiquadCoefficients::design(1000.0, 48_000, BUTTERWORTH_Q, FilterType::HighPass);
        let hp_dc_gain = (hp.b0 + hp.b1 + hp.b2) / (1.0 + hp.a1 + hp.a2);
        assert_close_f64(hp_dc_gain, 0.0, 1e-9);
        assert_close_f64(hp.b0, hp.b2, 1e-12);
        assert_close_f64(hp.b1, -2.0 * hp.b0, 1e-9);
    }

    #[test]
    fn biquad_cutoff_and_sample_rate_clamping() {
        let low = BiquadCoefficients::design(1.0, 44_100, BUTTERWORTH_Q, FilterType::LowPass);
        let at_min = BiquadCoefficients::design(20.0, 44_100, BUTTERWORTH_Q, FilterType::LowPass);
        assert_eq!(low, at_min);
        let high =
            BiquadCoefficients::design(100_000.0, 44_100, BUTTERWORTH_Q, FilterType::LowPass);
        let at_max =
            BiquadCoefficients::design(22_049.0, 44_100, BUTTERWORTH_Q, FilterType::LowPass);
        assert_eq!(high, at_max);
        assert_eq!(
            BiquadCoefficients::design(1000.0, 0, BUTTERWORTH_Q, FilterType::LowPass),
            BiquadCoefficients::identity()
        );
        let bad_q = BiquadCoefficients::design(1000.0, 44_100, 0.0, FilterType::LowPass);
        let good_q = BiquadCoefficients::design(1000.0, 44_100, BUTTERWORTH_Q, FilterType::LowPass);
        assert_eq!(bad_q, good_q);
    }

    #[test]
    fn biquad_lowpass_passes_dc_and_attenuates_high_frequency() {
        let sample_rate = 48_000.0f64;
        let mut lp = BiquadFilter::new(500.0, 48_000, FilterType::LowPass);
        let mut dc = 0.0;
        for _ in 0..8_000 {
            dc = lp.process_mono(1.0);
        }
        assert_close_f64(dc, 1.0, 1e-4);

        // 8 kHz sine is far in the stopband of a 500 Hz 4th-order LP.
        lp.reset();
        let mut lp_peak = 0.0f64;
        for n in 0..4_800 {
            let input = (2.0 * std::f64::consts::PI * 8_000.0 * n as f64 / sample_rate).sin();
            let output = lp.process_mono(input);
            if n > 2_400 {
                lp_peak = lp_peak.max(output.abs());
            }
        }
        assert!(lp_peak < 0.02, "expected strong attenuation, got {lp_peak}");

        // 100 Hz sine passes with roughly unity gain (stages peaking aside).
        lp.reset();
        let mut lp_100_peak = 0.0f64;
        for n in 0..24_000 {
            let input = (2.0 * std::f64::consts::PI * 100.0 * n as f64 / sample_rate).sin();
            let output = lp.process_mono(input);
            if n > 12_000 {
                lp_100_peak = lp_100_peak.max(output.abs());
            }
        }
        assert_close_f64(lp_100_peak, 1.0, 0.05);
    }

    #[test]
    fn biquad_highpass_blocks_dc_and_passes_high_frequency() {
        let sample_rate = 48_000.0f64;
        let mut hp = BiquadFilter::new(2_000.0, 48_000, FilterType::HighPass);
        let mut dc = 0.0;
        for _ in 0..8_000 {
            dc = hp.process_mono(1.0);
        }
        assert!(dc.abs() < 1e-4, "HPF should reject DC, got {dc}");

        hp.reset();
        let mut low_peak = 0.0f64;
        for n in 0..24_000 {
            let input = (2.0 * std::f64::consts::PI * 100.0 * n as f64 / sample_rate).sin();
            let output = hp.process_mono(input);
            if n > 12_000 {
                low_peak = low_peak.max(output.abs());
            }
        }
        assert!(
            low_peak < 0.02,
            "expected low-frequency rejection, got {low_peak}"
        );

        hp.reset();
        let mut high_peak = 0.0f64;
        for n in 0..4_800 {
            let input = (2.0 * std::f64::consts::PI * 6_000.0 * n as f64 / sample_rate).sin();
            let output = hp.process_mono(input);
            if n > 2_400 {
                high_peak = high_peak.max(output.abs());
            }
        }
        assert_close_f64(high_peak, 1.0, 0.1);
    }

    #[test]
    fn biquad_stereo_channels_are_independent_and_reset_works() {
        let mut stereo = BiquadFilter::new(1_000.0, 44_100, FilterType::LowPass);
        let mut mono = BiquadFilter::new(1_000.0, 44_100, FilterType::LowPass);
        for n in 0..100 {
            let input = ((n as f64) * 0.1).sin();
            let (left, right) = stereo.process_stereo(input, 0.0);
            let mono_out = mono.process_mono(input);
            assert_close_f64(left, mono_out, 1e-12);
            assert_eq!(right, 0.0);
        }
        stereo.reset();
        let mut fresh = BiquadFilter::new(1_000.0, 44_100, FilterType::LowPass);
        for n in 0..10 {
            let input = ((n as f64) * 0.2).cos();
            let (left, right) = stereo.process_stereo(input, input);
            let (fresh_l, fresh_r) = fresh.process_stereo(input, input);
            assert_close_f64(left, fresh_l, 1e-12);
            assert_close_f64(right, fresh_r, 1e-12);
        }
    }

    #[test]
    fn biquad_cutoff_update_keeps_state_and_changes_response() {
        let mut filter = BiquadFilter::new(1_000.0, 44_100, FilterType::LowPass);
        let c1 = filter.coefficients();
        filter.set_cutoff_hz(4_000.0);
        assert_eq!(filter.cutoff_hz(), 4_000.0);
        assert_ne!(filter.coefficients(), c1);
        let _ = filter.process_mono(0.5);
        filter.set_filter_type(FilterType::HighPass);
        assert_eq!(filter.filter_type(), FilterType::HighPass);
        filter.set_sample_rate(48_000);
        assert_eq!(filter.sample_rate(), 48_000);
        // Same-type set is a no-op but still valid.
        let before = filter.coefficients();
        filter.set_filter_type(FilterType::HighPass);
        assert_eq!(filter.coefficients(), before);
    }

    // ---------------- AutoMix ----------------

    fn meta(bpm: Option<i32>, key: Option<&str>, scale: Option<&str>) -> SongAudioMeta {
        SongAudioMeta::new(bpm, key, scale)
    }

    #[test]
    fn automix_base_target_curve() {
        assert_eq!(bpm_target_duration_ms(70), 30_000.0);
        assert_eq!(bpm_target_duration_ms(170), 7_000.0);
        assert_eq!(bpm_target_duration_ms(120), 18_500.0);
        assert_eq!(bpm_target_duration_ms(50), 30_000.0);
        assert_eq!(bpm_target_duration_ms(200), 7_000.0);
    }

    #[test]
    fn automix_bpm_gap_factor_normalizes_halftime() {
        assert_eq!(bpm_gap_duration_factor(120, 120), 1.0);
        assert_close_f64(bpm_gap_duration_factor(80, 160), 1.0, 1e-12);
        assert_close_f64(bpm_gap_duration_factor(160, 80), 1.0, 1e-12);
        assert_close_f64(bpm_gap_duration_factor(100, 120), 1.4, 1e-9);
        assert_close_f64(bpm_gap_duration_factor(100, 40), 1.4, 1e-9);
        assert_eq!(bpm_gap_duration_factor(0, 120), 1.0);
        assert_eq!(bpm_gap_duration_factor(120, -1), 1.0);
    }

    #[test]
    fn camelot_mapping_and_distance() {
        assert_eq!(key_to_semitone("C"), Some(0));
        assert_eq!(key_to_semitone(" C# "), Some(1));
        assert_eq!(key_to_semitone("Db"), Some(1));
        assert_eq!(key_to_semitone("B"), Some(11));
        assert_eq!(key_to_semitone("H"), None);

        assert_eq!(
            key_to_camelot("C", Some("MAJOR")),
            Some(CamelotCode {
                number: 8,
                is_minor: false
            })
        );
        assert_eq!(
            key_to_camelot("C", None),
            Some(CamelotCode {
                number: 8,
                is_minor: false
            })
        );
        assert_eq!(
            key_to_camelot("A", Some("MINOR")),
            Some(CamelotCode {
                number: 8,
                is_minor: true
            })
        );
        assert_eq!(
            key_to_camelot("A", Some("minor")),
            Some(CamelotCode {
                number: 8,
                is_minor: true
            })
        );
        assert_eq!(
            key_to_camelot("Ab", Some("MINOR")),
            Some(CamelotCode {
                number: 1,
                is_minor: true
            })
        );
        assert_eq!(
            key_to_camelot("B", Some("MAJOR")),
            Some(CamelotCode {
                number: 1,
                is_minor: false
            })
        );
        assert_eq!(
            key_to_camelot("G#", Some("MIN")),
            Some(CamelotCode {
                number: 1,
                is_minor: true
            })
        );
        assert_eq!(key_to_camelot("X", Some("MAJOR")), None);
        assert_eq!(
            key_to_camelot("C#", Some("MAJOR")).unwrap().to_string(),
            "3B"
        );
        assert_eq!(
            key_to_camelot("C", Some("MINOR")).unwrap().to_string(),
            "5A"
        );

        let a8 = CamelotCode {
            number: 8,
            is_minor: true,
        };
        let b8 = CamelotCode {
            number: 8,
            is_minor: false,
        };
        let a9 = CamelotCode {
            number: 9,
            is_minor: true,
        };
        let a10 = CamelotCode {
            number: 10,
            is_minor: true,
        };
        let b11 = CamelotCode {
            number: 11,
            is_minor: false,
        };
        assert_eq!(camelot_distance(a8, a8), 0);
        assert_eq!(camelot_distance(a8, a9), 1);
        assert_eq!(camelot_distance(a8, b8), 1);
        assert_eq!(camelot_distance(a8, a10), 2);
        assert_eq!(camelot_distance(a8, b11), 4);
        assert_eq!(
            camelot_distance(
                CamelotCode {
                    number: 1,
                    is_minor: true
                },
                CamelotCode {
                    number: 12,
                    is_minor: true
                }
            ),
            1
        );
        assert_eq!(
            camelot_distance(
                CamelotCode {
                    number: 1,
                    is_minor: true
                },
                CamelotCode {
                    number: 7,
                    is_minor: false
                }
            ),
            7
        );
    }

    #[test]
    fn key_gap_factor_matches_legacy() {
        // Missing key on either side -> 1.25.
        let current = meta(Some(120), Some("C"), Some("MAJOR"));
        let next_missing = meta(Some(120), None, None);
        assert_eq!(key_gap_duration_factor(&current, &next_missing), 1.25);
        assert_eq!(
            key_gap_duration_factor(&meta(Some(120), None, None), &current),
            1.25
        );
        // Unparseable key -> 1.0.
        let current_unknown = meta(Some(120), Some("Z"), None);
        assert_eq!(key_gap_duration_factor(&current_unknown, &current), 1.0);
        // Compatible (same / adjacent / relative) -> 1.0.
        assert_eq!(key_gap_duration_factor(&current, &current), 1.0);
        let next_adjacent = meta(Some(120), Some("G"), Some("MAJOR")); // 9B vs 8B dist 1
        assert_eq!(key_gap_duration_factor(&current, &next_adjacent), 1.0);
        let next_relative = meta(Some(120), Some("A"), Some("MINOR")); // 8A vs 8B dist 1
        assert_eq!(key_gap_duration_factor(&current, &next_relative), 1.0);
        // Distance 2 -> 1.1 (8B -> 10B).
        let next_far2 = meta(Some(120), Some("D"), Some("MAJOR")); // 10B
        assert_eq!(key_gap_duration_factor(&current, &next_far2), 1.1);
        // A# major is 6B -> distance 2.
        let next_a_sharp = meta(Some(120), Some("A#"), Some("MAJOR"));
        assert_eq!(key_gap_duration_factor(&current, &next_a_sharp), 1.1);
        // Distance 3..=4 -> 1.25 (8B -> 11B = A major is dist 3).
        let next_far3 = meta(Some(120), Some("A"), Some("MAJOR")); // 11B
        assert_eq!(key_gap_duration_factor(&current, &next_far3), 1.25);
        let next_far4 = meta(Some(120), Some("G#"), Some("MINOR")); // 1A: circular 5 + type 1? 8->1 dist 5+1=6
        let next_far4b = meta(Some(120), Some("F"), Some("MINOR")); // 4A: circular 4 + 1 = 5
        assert_eq!(key_gap_duration_factor(&current, &next_far4), 1.4);
        assert_eq!(key_gap_duration_factor(&current, &next_far4b), 1.4);
        // Explicit distance 4 same type: 8B -> 12B? circular 4 -> 1.25.
        let next_dist4 = meta(Some(120), Some("E"), Some("MAJOR")); // 12B
        assert_eq!(key_gap_duration_factor(&current, &next_dist4), 1.25);
    }

    #[test]
    fn automix_fallback_durations() {
        let missing_both =
            auto_crossfade_duration_ms(&SongAudioMeta::default(), &SongAudioMeta::default());
        assert_eq!(missing_both, AUTO_FALLBACK_DURATION_MS);
        assert_eq!(
            auto_crossfade_duration_ms(&meta(Some(120), None, None), &SongAudioMeta::default()),
            AUTO_FALLBACK_DURATION_MS
        );
        assert_eq!(
            auto_crossfade_duration_ms(&meta(None, None, None), &meta(Some(120), None, None)),
            AUTO_FALLBACK_DURATION_MS
        );
        assert_eq!(
            auto_crossfade_duration_ms(&meta(Some(0), None, None), &meta(Some(120), None, None)),
            AUTO_FALLBACK_DURATION_MS
        );
        assert_eq!(
            auto_crossfade_duration_ms(&meta(Some(120), None, None), &meta(Some(-5), None, None)),
            AUTO_FALLBACK_DURATION_MS
        );
    }

    #[test]
    fn automix_duration_examples() {
        // 120 BPM, compatible key: base 18.5 s -> snap to 40 beats (20 s), clamp min 20 s.
        let d120 = auto_crossfade_duration_ms(
            &meta(Some(120), Some("C"), Some("MAJOR")),
            &meta(Some(120), Some("C"), Some("MAJOR")),
        );
        assert_eq!(d120, 20_000);

        // 90 BPM compatible: base 25.4 s, beat 666.67 ms -> 40 beats = 26666 ms.
        let d90 = auto_crossfade_duration_ms(
            &meta(Some(90), Some("C"), Some("MAJOR")),
            &meta(Some(90), Some("G"), Some("MAJOR")),
        );
        assert_eq!(d90, 26_666);

        // 110 BPM compatible key: base 20.8 s, beat 545.45 ms -> 40 beats = 21818 ms.
        let d110 = auto_crossfade_duration_ms(
            &meta(Some(110), Some("A"), Some("MINOR")),
            &meta(Some(110), Some("A"), Some("MINOR")),
        );
        assert_eq!(d110, 21_818);

        // 110 BPM missing keys -> key factor 1.25 -> adjusted 26 s -> 48 beats = 26181 ms.
        let d110_unknown =
            auto_crossfade_duration_ms(&meta(Some(110), None, None), &meta(Some(110), None, None));
        assert_eq!(d110_unknown, 26_181);

        // Fast tracks clamp to min 20 s; slow/incompatible clamp to max 45 s.
        let fast = auto_crossfade_duration_ms(
            &meta(Some(170), Some("C"), Some("MAJOR")),
            &meta(Some(170), Some("C"), Some("MAJOR")),
        );
        assert_eq!(fast, AUTO_MIN_DURATION_MS);
        // 70 BPM base 30 s * BPM gap factor 2.0 (70 -> 105) * key factor 1.4
        // (8B -> 2B, dist 6) = 84 s -> snapped 96 beats = 82 285 ms -> clamp max.
        let very_far = auto_crossfade_duration_ms(
            &meta(Some(70), Some("C"), Some("MAJOR")),
            &meta(Some(105), Some("F#"), Some("MAJOR")),
        );
        assert_eq!(very_far, AUTO_MAX_DURATION_MS);
    }

    #[test]
    fn automix_result_is_beat_quantized_and_bounded() {
        for current_bpm in [70, 80, 90, 100, 110, 120, 130, 140, 160, 170] {
            for next_bpm in [70, 90, 110, 130, 170] {
                let current = meta(Some(current_bpm), Some("C"), Some("MAJOR"));
                let next = meta(Some(next_bpm), Some("F"), Some("MINOR"));
                let duration = auto_crossfade_duration_ms(&current, &next);
                assert!((AUTO_MIN_DURATION_MS..=AUTO_MAX_DURATION_MS).contains(&duration));
                let beat_ms = 60_000.0 / f64::from(current_bpm);
                let quantized = AUTO_BEAT_COUNT_OPTIONS
                    .iter()
                    .any(|&count| (count as f64 * beat_ms) as i64 == i64::from(duration));
                // If not quantized it must be at a clamp boundary.
                assert!(
                    quantized
                        || duration == AUTO_MIN_DURATION_MS
                        || duration == AUTO_MAX_DURATION_MS
                );
            }
        }
    }

    // ---------------- Equalizer ----------------

    #[test]
    fn equalizer_presets_match_legacy_table() {
        assert_eq!(
            equalizer_preset_names(),
            vec![
                "Flat",
                "Bass Boost",
                "Vocal Boost",
                "Treble Boost",
                "V-Shape",
                "Podcast",
                "Rock",
                "Pop",
                "Electronic",
                "Acoustic"
            ]
        );
        assert_eq!(EQUALIZER_BAND_FREQS[0], 31.25);
        assert_eq!(EQUALIZER_BAND_FREQS[9], 16_000.0);
        let bass = find_equalizer_preset("Bass Boost").unwrap();
        assert_eq!(bass.preamp_db, -2.0);
        assert_eq!(
            bass.bands_db,
            [6.0, 5.0, 3.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
        );
        let flat = find_equalizer_preset(EQ_PRESET_FLAT).unwrap();
        assert_eq!(flat.preamp_db, 0.0);
        assert_eq!(flat.bands_db, [0.0; 10]);
        assert!(find_equalizer_preset("flat").is_none());
        assert!(find_equalizer_preset("Winamp").is_none());
        for preset in equalizer_presets() {
            assert!(preset.preamp_db >= EQ_MIN_GAIN_DB && preset.preamp_db <= EQ_MAX_GAIN_DB);
            for &band in &preset.bands_db {
                assert!(band >= EQ_MIN_GAIN_DB && band <= EQ_MAX_GAIN_DB);
            }
        }
        let vshape = find_equalizer_preset("V-Shape").unwrap();
        assert_eq!(vshape.preamp_db, -2.0);
        assert_eq!(
            vshape.bands_db,
            [5.0, 4.0, 2.0, 0.0, -3.0, -3.0, 0.0, 2.0, 4.0, 5.0]
        );
        let podcast = find_equalizer_preset("Podcast").unwrap();
        assert_eq!(podcast.preamp_db, 2.0);
        assert_eq!(
            podcast.bands_db,
            [-6.0, -4.0, -2.0, 0.0, 3.0, 4.0, 3.0, 0.0, -2.0, -4.0]
        );
    }

    #[test]
    fn custom_slot_validation() {
        assert_eq!(CustomSlot::from_number(1), Ok(CustomSlot::One));
        assert_eq!(CustomSlot::from_number(2), Ok(CustomSlot::Two));
        assert_eq!(
            CustomSlot::from_number(0),
            Err(EqError::InvalidCustomSlot(0))
        );
        assert_eq!(
            CustomSlot::from_number(3),
            Err(EqError::InvalidCustomSlot(3))
        );
        assert_eq!(
            CustomSlot::from_number(-1),
            Err(EqError::InvalidCustomSlot(-1))
        );
        assert_eq!(CustomSlot::One.number(), 1);
        assert_eq!(CustomSlot::Two.number(), 2);
        assert_eq!(CustomSlot::One.name(), "Custom 1");
        assert_eq!(CustomSlot::Two.name(), "Custom 2");
        assert_eq!(
            CustomSlot::from_preset_name("Custom 1"),
            Some(CustomSlot::One)
        );
        assert_eq!(
            CustomSlot::from_preset_name("Custom 2"),
            Some(CustomSlot::Two)
        );
        assert_eq!(CustomSlot::from_preset_name("Custom 3"), None);
        assert_eq!(CustomSlot::from_preset_name("Flat"), None);

        let mut state = EqualizerState::new();
        assert_eq!(
            state.set_custom_slot_number(0, 0.0, &[1.0]),
            Err(EqError::InvalidCustomSlot(0))
        );
        assert_eq!(
            state.set_custom_slot_number(3, 0.0, &[1.0]),
            Err(EqError::InvalidCustomSlot(3))
        );
        assert_eq!(
            state.load_custom_slot_number(3),
            Err(EqError::InvalidCustomSlot(3))
        );
        assert_eq!(
            state.preset_name(),
            None,
            "failed slot load must not change state"
        );
    }

    #[test]
    fn eq_gain_validation_and_parsing() {
        assert_eq!(clamp_eq_gain_db(5.0), 5.0);
        assert_eq!(clamp_eq_gain_db(100.0), 20.0);
        assert_eq!(clamp_eq_gain_db(-100.0), -20.0);
        assert_eq!(clamp_eq_gain_db(f32::NAN), 0.0);
        assert_eq!(validate_equalizer_preamp(f32::INFINITY), 20.0);
        assert_eq!(validate_equalizer_preamp(f32::NEG_INFINITY), -20.0);

        let padded = validate_equalizer_bands(&[1.0, -50.0]);
        assert_eq!(padded.len(), 10);
        assert_eq!(padded[0], 1.0);
        assert_eq!(padded[1], -20.0);
        assert_eq!(padded[2], 0.0);
        assert_eq!(validate_equalizer_bands(&[0.0; 15])[9], 0.0);

        assert!(parse_band_amps("").is_empty());
        assert!(parse_band_amps("   ").is_empty());
        assert_eq!(parse_band_amps("1, -2.5, 3"), vec![1.0, -2.5, 3.0]);
        assert_eq!(parse_band_amps("1, bad, 3"), vec![1.0, 3.0]);
        let formatted = format_band_amps(&[1.0, -2.5, 3.0]);
        assert_eq!(parse_band_amps(&formatted), vec![1.0, -2.5, 3.0]);
    }

    #[test]
    fn equalizer_state_preset_and_manual_edit_flow() {
        let mut state = EqualizerState::new();
        assert!(!state.enabled());
        assert_eq!(state.preset_name(), None);
        assert_eq!(state.bands_db(), [0.0; 10]);
        state.set_enabled(true);
        assert!(state.enabled());

        state.load_preset("Rock").unwrap();
        assert_eq!(state.preset_name(), Some("Rock"));
        assert_eq!(state.preamp_db(), -1.0);
        assert_eq!(
            state.bands_db(),
            [4.0, 3.0, 1.0, 0.0, -1.0, 0.0, 1.0, 3.0, 4.0, 4.0]
        );
        // Unknown preset leaves state unchanged.
        assert_eq!(
            state.load_preset("Nope"),
            Err(EqError::UnknownPreset("Nope".into()))
        );
        assert_eq!(state.preset_name(), Some("Rock"));

        // Editing after a curated preset clears preset_name (manual).
        state.set_band_db(0, 100.0).unwrap();
        assert_eq!(state.preset_name(), None);
        assert_eq!(state.bands_db()[0], 20.0);
        assert_eq!(
            state.set_band_db(10, 1.0),
            Err(EqError::BandIndexOutOfBounds {
                index: 10,
                band_count: 10
            })
        );
        state.set_preamp_db(-3.5);
        assert_eq!(state.preamp_db(), -3.5);
        assert_eq!(state.preset_name(), None);

        // Editing from manual keeps manual and clamps.
        state.set_preamp_db(-99.0);
        assert_eq!(state.preamp_db(), -20.0);
        assert_eq!(state.preset_name(), None);
    }

    #[test]
    fn equalizer_custom_slots_persist_on_edit() {
        let mut state = EqualizerState::new();
        assert_eq!(state.custom_slot(CustomSlot::One), EqValues::FLAT);
        assert_eq!(state.custom_slot(CustomSlot::Two), EqValues::FLAT);

        // Write slot 1 via validation API (clamped / padded).
        state.set_custom_slot_number(1, 5.0, &[1.0, 2.0]).unwrap();
        assert_eq!(state.custom_slot(CustomSlot::One).preamp_db, 5.0);
        assert_eq!(state.custom_slot(CustomSlot::One).bands_db[1], 2.0);
        assert_eq!(state.custom_slot(CustomSlot::One).bands_db[2], 0.0);
        // Current selection is untouched by storing a slot.
        assert_eq!(state.preset_name(), None);
        assert_eq!(state.preamp_db(), 0.0);

        // Load slot by number, then edits go into the slot and keep it selected.
        state.load_custom_slot_number(1).unwrap();
        assert_eq!(state.preset_name(), Some("Custom 1"));
        assert_eq!(state.preamp_db(), 5.0);
        state.set_band_db(2, 7.0).unwrap();
        state.set_preamp_db(-1.0);
        assert_eq!(state.preset_name(), Some("Custom 1"));
        assert_eq!(state.custom_slot(CustomSlot::One).preamp_db, -1.0);
        assert_eq!(state.custom_slot(CustomSlot::One).bands_db[2], 7.0);
        assert_eq!(state.custom_slot(CustomSlot::Two), EqValues::FLAT);

        // Reset while custom selected resets slot and values to flat, keeps name.
        state.reset_to_default();
        assert_eq!(state.preset_name(), Some("Custom 1"));
        assert_eq!(state.values(), EqValues::FLAT);
        assert_eq!(state.custom_slot(CustomSlot::One), EqValues::FLAT);

        // Slot 2 independent.
        state.load_custom_slot(CustomSlot::Two);
        assert_eq!(state.preset_name(), Some("Custom 2"));
        state.set_band_db(9, -8.0).unwrap();
        assert_eq!(state.custom_slot(CustomSlot::Two).bands_db[9], -8.0);
        assert_eq!(state.custom_slot(CustomSlot::One), EqValues::FLAT);
        state.reset_to_default();
        assert_eq!(state.preset_name(), Some("Custom 2"));
        assert_eq!(state.custom_slot(CustomSlot::Two), EqValues::FLAT);
    }

    #[test]
    fn equalizer_reset_rules_for_presets_and_manual() {
        let mut state = EqualizerState::new();
        // Manual flat -> reset loads Flat preset.
        state.set_band_db(0, 9.0).unwrap();
        assert_eq!(state.preset_name(), None);
        state.reset_to_default();
        assert_eq!(state.preset_name(), Some("Flat"));
        assert_eq!(state.values(), EqValues::FLAT);

        // Curated preset with edits -> reset reloads that preset.
        state.load_preset("Podcast").unwrap();
        state.set_band_db(0, 10.0).unwrap();
        assert_eq!(state.preset_name(), None);
        state.load_preset("Podcast").unwrap();
        let podcast = find_equalizer_preset("Podcast").unwrap();
        state.reset_to_default();
        assert_eq!(state.preset_name(), Some("Podcast"));
        assert_eq!(state.values(), EqValues::from_preset(podcast));

        // Unknown persisted name with reset -> falls back to Flat.
        state.load_preset("Flat").unwrap();
        state.set_band_db(1, 3.0).unwrap();
        state.reset_to_default();
        assert_eq!(state.preset_name(), Some("Flat"));
        assert_eq!(state.values(), EqValues::FLAT);
    }

    #[test]
    fn equalizer_restore_from_persisted() {
        let persisted = PersistedEqualizer {
            enabled: true,
            preamp_db: 25.0,
            band_amps: "1, -2, bad, 100, 4".to_string(),
            preset_name: "Rock".to_string(),
            custom1_preamp_db: -30.0,
            custom1_band_amps: "".to_string(),
            custom2_preamp_db: 3.0,
            custom2_band_amps: "5,6".to_string(),
        };
        let state = EqualizerState::from_persisted(&persisted);
        assert!(state.enabled());
        assert_eq!(state.preamp_db(), 20.0);
        assert_eq!(state.preset_name(), Some("Rock"));
        // Old parser skips bad token: [1, -2, 100, 4] -> clamped [1, -2, 20, 4], padded zeros.
        assert_eq!(
            state.bands_db(),
            [1.0, -2.0, 20.0, 4.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
        );
        assert_eq!(
            state.custom_slot(CustomSlot::One),
            EqValues {
                preamp_db: -20.0,
                bands_db: [0.0; 10],
            }
        );
        assert_eq!(state.custom_slot(CustomSlot::Two).preamp_db, 3.0);
        assert_eq!(state.custom_slot(CustomSlot::Two).bands_db[0], 5.0);
        assert_eq!(state.custom_slot(CustomSlot::Two).bands_db[1], 6.0);

        let blank_name = EqualizerState::from_persisted(&PersistedEqualizer {
            preset_name: "   ".to_string(),
            ..PersistedEqualizer::default()
        });
        assert_eq!(blank_name.preset_name(), None);
        assert_eq!(blank_name.values(), EqValues::FLAT);
    }
}
