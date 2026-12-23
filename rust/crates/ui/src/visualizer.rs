//! Real-audio visualizer for the Dynamic Island: PCM analysis + host-side geometry.
//!
//! The desktop host's WASAPI process-loopback capture thread feeds interleaved stereo PCM into
//! [`AudioAnalyzer`]; the UI tick blends the snapshots with a fast attack / slow release
//! envelope ([`VisualFrame::blend`]) and turns them into Slint path commands with
//! [`island_silhouette`] / [`island_edge`] (published through [`island_visual_props`]).
//!
//! Everything in this module is deterministic, allocation-free per frame and independent of
//! the operating system, so the analyzer and geometry can be unit tested without an audio
//! device.
//!
//! The visualizer is always the island's own lower silhouette edge (the filled capsule edge
//! with the accent contour on top of it). There are no separate bars, halos or "off" modes and
//! no synthetic fallback animation: every style deforms that bottom edge downward inside the
//! reserved 24 px wave margin (up to 20 px bend), in both compact (264x60 = 36 px content +
//! margin) and expanded (424x202 = 178 px content + margin) layouts.
//!
//! Visualizer methods offered to the user (`VisualizerStyle`):
//! * `liquid`   – default primary style modelled on the "edge as an equaliser" reference:
//!   a smooth continuous ferrofluid lower edge where every log spectrum band forms a rounded
//!   downward spike / protrusion at its frequency position; low frequencies on the left,
//!   high frequencies on the right;
//! * `stereo`   – the left half follows Aira's left channel, the right half its right channel;
//!   per-channel waveforms plus pan (`balance`) expose stereo width and panning;
//! * `mountain` – jagged spectral ridge: one peak per log spectrum band with a valley between
//!   neighbours, boosted by bass energy and detected transients;
//! * `mirror`   – the oscilloscope snapshot reflected symmetrically around the bottom centre;
//! * `wave`     – smoothly interpolated waveform whose amplitude, horizontal flow and left /
//!   right tilt follow loudness, bass and the low/high spectral balance;
//! * `breathe`  – one slow, calm bulge driven by a slowly smoothed bass + RMS envelope.
//!
//! All styles share track-adaptive normalization (a slow per-track loudness envelope boosts
//! quiet tracks and gently tames loud ones) and attack/release smoothing.

use std::f32::consts::PI;

/// Number of log-spaced spectrum bands (spectrum used by Mountain/Wave).
pub const SPECTRUM_BANDS: usize = 24;
/// Number of waveform points sampled from the latest ~23 ms oscilloscope window.
pub const WAVE_POINTS: usize = 32;
/// Sample rate requested from the WASAPI process-loopback client (matches the Windows sample).
pub const CAPTURE_SAMPLE_RATE: u32 = 44_100;

/// Number of independent frequency sensitivity ranges (Bass, Low-mid, Mid, High-mid, Treble).
pub const SENSITIVITY_BANDS: usize = 5;
pub const SENSITIVITY_MIN: f32 = 0.2;
pub const SENSITIVITY_MAX: f32 = 3.0;
pub const SENSITIVITY_DEFAULT: f32 = 1.0;
/// Persisted/settings codes for the five frequency ranges in menu order.
pub const SENSITIVITY_BAND_CODES: [&str; SENSITIVITY_BANDS] =
    ["bass", "low_mid", "mid", "high_mid", "treble"];
/// Inclusive frequency ranges (Hz) covered by each sensitivity band.
pub const SENSITIVITY_BAND_RANGES_HZ: [(u16, u16); SENSITIVITY_BANDS] = [
    (20, 120),
    (120, 400),
    (400, 1_200),
    (1_200, 4_000),
    (4_000, 16_000),
];

fn clamp_sensitivity(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(SENSITIVITY_MIN, SENSITIVITY_MAX)
    } else {
        SENSITIVITY_DEFAULT
    }
}

/// Frequency-range selector for the five independent sensitivity multipliers.
/// The master multiplier scales the overall response; each band multiplier scales only the
/// spectrum/bass energy in its frequency range. Effective spectrum gain is
/// `master * bands[group]`, so the per-band controls work independently of the master slider.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VisualizerSensitivity {
    /// Global multiplier `0.2..=3.0` (default `1.0`).
    pub master: f32,
    /// Independent multipliers for Bass / Low-mid / Mid / High-mid / Treble (`0.2..=3.0`).
    pub bands: [f32; SENSITIVITY_BANDS],
}

impl Default for VisualizerSensitivity {
    fn default() -> Self {
        Self {
            master: SENSITIVITY_DEFAULT,
            bands: [SENSITIVITY_DEFAULT; SENSITIVITY_BANDS],
        }
    }
}

impl VisualizerSensitivity {
    pub fn new(master: f32, bands: [f32; SENSITIVITY_BANDS]) -> Self {
        Self { master, bands }.clamped()
    }

    /// Heal non-finite values and clamp master + all five bands to `0.2..=3.0`.
    pub fn clamped(mut self) -> Self {
        self.master = clamp_sensitivity(self.master);
        self.bands = self.bands.map(clamp_sensitivity);
        self
    }

    pub fn band_code(group: usize) -> &'static str {
        SENSITIVITY_BAND_CODES
            .get(group)
            .copied()
            .unwrap_or(SENSITIVITY_BAND_CODES[0])
    }

    pub fn band_index(code: &str) -> Option<usize> {
        SENSITIVITY_BAND_CODES
            .iter()
            .position(|c| c.eq_ignore_ascii_case(code.trim()))
    }

    /// Map a frequency in Hz to one of the five sensitivity ranges.
    pub fn band_index_for_hz(hz: f32) -> usize {
        if !hz.is_finite() || hz < 120.0 {
            0
        } else if hz < 400.0 {
            1
        } else if hz < 1_200.0 {
            2
        } else if hz < 4_000.0 {
            3
        } else {
            4
        }
    }

    /// Center frequency (Hz) of log spectrum band `band` (40 Hz..16 kHz, 24 bands).
    pub fn spectrum_band_center_hz(band: usize) -> f32 {
        let ratio = BAND_MAX_HZ / BAND_MIN_HZ;
        BAND_MIN_HZ * ratio.powf((band as f32 + 0.5) / SPECTRUM_BANDS as f32)
    }

    /// Sensitivity range group (0..5) containing log spectrum band `band`.
    pub fn spectrum_band_group(band: usize) -> usize {
        Self::band_index_for_hz(Self::spectrum_band_center_hz(band))
    }

    /// Effective gain for member `group` (master * that band's multiplier).
    pub fn group_gain(&self, group: usize) -> f32 {
        let master = clamp_sensitivity(self.master);
        let band = self
            .bands
            .get(group)
            .copied()
            .map(clamp_sensitivity)
            .unwrap_or(SENSITIVITY_DEFAULT);
        (master * band).clamp(
            SENSITIVITY_MIN * SENSITIVITY_MIN,
            SENSITIVITY_MAX * SENSITIVITY_MAX,
        )
    }

    /// Effective gain for one of the 24 log spectrum bands (master * range multiplier).
    pub fn spectrum_gain(&self, band: usize) -> f32 {
        self.group_gain(Self::spectrum_band_group(band))
    }
}

/// All visualizer methods in menu order (Liquid, Stereo, Mountain, Mirror, Wave, Breathe).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VisualizerStyle {
    Liquid,
    Stereo,
    Mountain,
    Mirror,
    Wave,
    Breathe,
}

impl VisualizerStyle {
    pub const ALL: [VisualizerStyle; 6] = [
        VisualizerStyle::Liquid,
        VisualizerStyle::Stereo,
        VisualizerStyle::Mountain,
        VisualizerStyle::Mirror,
        VisualizerStyle::Wave,
        VisualizerStyle::Breathe,
    ];

    /// Default style for fresh installs (first entry in the menu): the reference-like liquid
    /// spectral equalizer edge (low frequencies left, high frequencies right).
    pub const DEFAULT: VisualizerStyle = VisualizerStyle::Liquid;

    /// Stable persisted setting value. `Stereo` (the channel-waveform style) uses the explicit
    /// `channels` code because the historical `stereo` code was the previous default and now
    /// migrates existing configs to the new primary `liquid` mode.
    pub fn code(self) -> &'static str {
        match self {
            VisualizerStyle::Liquid => "liquid",
            VisualizerStyle::Stereo => "channels",
            VisualizerStyle::Mountain => "mountain",
            VisualizerStyle::Mirror => "mirror",
            VisualizerStyle::Wave => "wave",
            VisualizerStyle::Breathe => "breathe",
        }
    }

    /// Parse a persisted setting. The previous default `stereo` migrates to the new primary
    /// `liquid` equalizer so existing installs adopt the reference behavior; the preserved
    /// left/right channel Stereo style is selected with `channels`. Legacy values from the
    /// removed Bars / Pulse / Off methods (`bars`, `spectrum`, `pulse`, `halo`, `ring`, `off`,
    /// `none`, `disabled`) migrate to Wave; empty or unknown values fall back to the default
    /// Liquid.
    pub fn from_code(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "liquid" | "island" | "stereo" => VisualizerStyle::Liquid,
            "channels" | "stereo_channels" => VisualizerStyle::Stereo,
            "mountain" => VisualizerStyle::Mountain,
            "mirror" => VisualizerStyle::Mirror,
            "wave" => VisualizerStyle::Wave,
            "breathe" => VisualizerStyle::Breathe,
            "bars" | "spectrum" | "pulse" | "halo" | "ring" | "off" | "none" | "disabled" => {
                VisualizerStyle::Wave
            }
            _ => VisualizerStyle::DEFAULT,
        }
    }

    /// Whether this method needs audio capture and per-frame geometry updates. Every style
    /// reacts to real Aira audio, so this is always true (kept for the host lifecycle gate).
    pub fn is_reactive(self) -> bool {
        true
    }
}

/// One smoothed analysis frame for the island visualizer. All fields are normalized to `0..=1`
/// except `wave*` and `balance`, which are `-1..=1`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VisualFrame {
    /// Overall loudness envelope (adaptive-gain RMS mapped from dBFS).
    pub level: f32,
    /// Low-frequency energy (strongest of the first spectrum bands).
    pub bass: f32,
    /// Slow calm bass + RMS envelope driving the Breathe bulge.
    pub breath: f32,
    /// Fast onset envelope (positive loudness jumps), decayed quickly.
    pub transient: f32,
    /// Stereo pan: `-1` = left channel only, `0` = centred, `+1` = right channel only.
    pub balance: f32,
    /// Log-spaced spectrum, low -> high.
    pub bands: [f32; SPECTRUM_BANDS],
    /// Latest mono waveform snapshot, oldest -> newest, normalized to the recent peak.
    pub wave: [f32; WAVE_POINTS],
    /// Latest left-channel waveform snapshot.
    pub wave_left: [f32; WAVE_POINTS],
    /// Latest right-channel waveform snapshot.
    pub wave_right: [f32; WAVE_POINTS],
}

impl Default for VisualFrame {
    fn default() -> Self {
        Self {
            level: 0.0,
            bass: 0.0,
            breath: 0.0,
            transient: 0.0,
            balance: 0.0,
            bands: [0.0; SPECTRUM_BANDS],
            wave: [0.0; WAVE_POINTS],
            wave_left: [0.0; WAVE_POINTS],
            wave_right: [0.0; WAVE_POINTS],
        }
    }
}

impl VisualFrame {
    /// True when nothing audible has been observed (flat idle island).
    pub fn is_silent(&self) -> bool {
        self.level < 1e-4
            && self.bass < 1e-4
            && self.breath < 1e-4
            && self.transient < 1e-4
            && self.balance.abs() < 1e-4
            && self.wave.iter().all(|v| v.abs() < 1e-4)
            && self.wave_left.iter().all(|v| v.abs() < 1e-4)
            && self.wave_right.iter().all(|v| v.abs() < 1e-4)
            && self.bands.iter().all(|v| v.abs() < 1e-4)
    }

    /// Smoothly approach `target` from the current frame: quick attack while the music gets
    /// louder, relaxed release when it drops (mirrors Kotlin's attack/release smoothing but
    /// driven by real PCM instead of the peak meter + synthetic phase). `breath` uses much
    /// slower time constants so the Breathe style inhales/exhales calmly; `transient` is fast.
    pub fn blend(&mut self, target: &VisualFrame, dt_secs: f32) {
        let dt = if dt_secs.is_finite() {
            dt_secs.clamp(0.0, 0.25)
        } else {
            0.0
        };
        if dt <= 0.0 {
            return;
        }
        let attack = 1.0 - (-dt / 0.032).exp();
        let release = 1.0 - (-dt / 0.130).exp();
        let wave_alpha = 1.0 - (-dt / 0.045).exp();
        let breath_attack = 1.0 - (-dt / 0.240).exp();
        let breath_release = 1.0 - (-dt / 0.460).exp();
        let transient_attack = 1.0 - (-dt / 0.012).exp();
        let transient_release = 1.0 - (-dt / 0.070).exp();
        let norm = |v: f32| {
            if v.is_finite() {
                v.clamp(0.0, 1.0)
            } else {
                0.0
            }
        };

        let target_level = norm(target.level);
        let a = if target_level > self.level {
            attack
        } else {
            release
        };
        self.level += (target_level - self.level) * a;

        let target_bass = norm(target.bass);
        let a = if target_bass > self.bass {
            attack
        } else {
            release
        };
        self.bass += (target_bass - self.bass) * a;

        let target_breath = norm(target.breath);
        let a = if target_breath > self.breath {
            breath_attack
        } else {
            breath_release
        };
        self.breath += (target_breath - self.breath) * a;

        let target_transient = norm(target.transient);
        let a = if target_transient > self.transient {
            transient_attack
        } else {
            transient_release
        };
        self.transient += (target_transient - self.transient) * a;

        let target_balance = if target.balance.is_finite() {
            target.balance.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        self.balance += (target_balance - self.balance) * wave_alpha;
        self.balance = self.balance.clamp(-1.0, 1.0);

        for b in 0..SPECTRUM_BANDS {
            let t = norm(target.bands[b]);
            let a = if t > self.bands[b] { attack } else { release };
            self.bands[b] += (t - self.bands[b]) * a;
        }
        for (i, w) in self.wave.iter_mut().enumerate() {
            let t = target.wave[i].clamp(-1.0, 1.0);
            *w += (t - *w) * wave_alpha;
        }
        for (i, w) in self.wave_left.iter_mut().enumerate() {
            let t = if target.wave_left[i].is_finite() {
                target.wave_left[i].clamp(-1.0, 1.0)
            } else {
                0.0
            };
            *w += (t - *w) * wave_alpha;
        }
        for (i, w) in self.wave_right.iter_mut().enumerate() {
            let t = if target.wave_right[i].is_finite() {
                target.wave_right[i].clamp(-1.0, 1.0)
            } else {
                0.0
            };
            *w += (t - *w) * wave_alpha;
        }
        self.prune();
    }

    /// Force sub-perceptual values to exact zero so idle frames hash and render identically.
    pub fn prune(&mut self) {
        if self.level < 0.0025 {
            self.level = 0.0;
        }
        if self.bass < 0.0025 {
            self.bass = 0.0;
        }
        if self.breath < 0.0025 {
            self.breath = 0.0;
        }
        if self.transient < 0.0025 {
            self.transient = 0.0;
        }
        if self.balance.abs() < 0.004 || self.level == 0.0 {
            self.balance = 0.0;
        }
        for b in &mut self.bands {
            if *b < 0.003 {
                *b = 0.0;
            }
        }
        for w in &mut self.wave {
            if w.abs() < 0.002 {
                *w = 0.0;
            }
        }
        for w in &mut self.wave_left {
            if w.abs() < 0.002 {
                *w = 0.0;
            }
        }
        for w in &mut self.wave_right {
            if w.abs() < 0.002 {
                *w = 0.0;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// PCM analyzer (no allocations per frame)
// ---------------------------------------------------------------------------

const FFT_SIZE: usize = 1024;
const FFT_LOG2: usize = 10;
const RING_SIZE: usize = 8192;
const RMS_WINDOW: usize = 2048;
const BAND_MIN_HZ: f32 = 40.0;
const BAND_MAX_HZ: f32 = 16_000.0;
/// Floor of the adaptive track gain (loud tracks are only gently compressed).
const ADAPTIVE_GAIN_MIN: f32 = 0.85;
/// Ceiling of the adaptive track gain (quiet tracks are lifted noticeably).
const ADAPTIVE_GAIN_MAX: f32 = 1.65;
/// Reference loudness the adaptive gain aims to keep sustained tracks near.
const ADAPTIVE_TARGET_LEVEL: f32 = 0.72;

/// Oscilloscope snapshot of the newest `span = min(avail, FFT_SIZE)` samples in `ring`,
/// normalized to a peak-hold envelope (divided by the adaptive `gain`) and gated so silence
/// is exactly zero. Updates `env` in place.
fn osc_snapshot(
    ring: &[f32; RING_SIZE],
    write: usize,
    avail: usize,
    env: &mut f32,
    rms_db: f32,
    gain: f32,
    active: bool,
) -> [f32; WAVE_POINTS] {
    if !active || avail == 0 || rms_db < -55.0 {
        *env *= 0.9;
        if *env < 1e-4 {
            *env = 0.0;
        }
        return [0.0; WAVE_POINTS];
    }
    let span = avail.min(FFT_SIZE);
    let start = (write + RING_SIZE - span) % RING_SIZE;
    let mut peak = 0.0f32;
    for i in 0..span {
        let a = ring[(start + i) % RING_SIZE].abs();
        if a > peak {
            peak = a;
        }
    }
    *env = peak.max(*env * 0.88);
    let denom = (*env / gain.max(0.5)).max(0.02);
    let norm_db = rms_db + 20.0 * gain.max(0.5).log10();
    let gate = ((norm_db + 50.0) / 24.0).clamp(0.0, 1.0);
    let mut out = [0.0f32; WAVE_POINTS];
    for (i, w) in out.iter_mut().enumerate() {
        let pos = if WAVE_POINTS > 1 {
            i as f32 / (WAVE_POINTS - 1) as f32
        } else {
            0.0
        };
        let idx = ((pos * (span - 1) as f32).round() as usize).min(span - 1);
        let s = ring[(start + idx) % RING_SIZE];
        *w = ((s / denom) * gate).clamp(-1.0, 1.0);
    }
    out
}

fn ring_rms(ring: &[f32; RING_SIZE], write: usize, n: usize) -> f32 {
    if n == 0 {
        return 0.0;
    }
    let start = (write + RING_SIZE - n) % RING_SIZE;
    let mut sum_sq = 0.0f32;
    for i in 0..n {
        let v = ring[(start + i) % RING_SIZE];
        sum_sq += v * v;
    }
    (sum_sq / n as f32).sqrt()
}

/// Streaming PCM analyzer: keeps separate left / right / mono ring buffers, computes stereo
/// RMS + pan balance, a 1024-point Hann-windowed FFT mapped onto [`SPECTRUM_BANDS`] log bands,
/// a [`WAVE_POINTS`]-sample oscilloscope snapshot per channel, a fast transient envelope, a
/// slow breathing envelope and a track-adaptive gain. All scratch memory lives in the struct.
pub struct AudioAnalyzer {
    sample_rate: u32,
    ring: [f32; RING_SIZE],
    ring_left: [f32; RING_SIZE],
    ring_right: [f32; RING_SIZE],
    write: usize,
    filled: usize,
    re: [f32; FFT_SIZE],
    im: [f32; FFT_SIZE],
    hann: [f32; FFT_SIZE],
    twiddle_re: [f32; FFT_SIZE / 2],
    twiddle_im: [f32; FFT_SIZE / 2],
    bitrev: [u16; FFT_SIZE],
    band_lo: [u16; SPECTRUM_BANDS],
    band_hi: [u16; SPECTRUM_BANDS],
    bands: [f32; SPECTRUM_BANDS],
    level: f32,
    bass: f32,
    breath: f32,
    transient: f32,
    balance: f32,
    track_env: f32,
    gain: f32,
    prev_raw_level: f32,
    wave: [f32; WAVE_POINTS],
    wave_left: [f32; WAVE_POINTS],
    wave_right: [f32; WAVE_POINTS],
    wave_env: f32,
    wave_env_left: f32,
    wave_env_right: f32,
    sensitivity: VisualizerSensitivity,
    band_group: [u8; SPECTRUM_BANDS],
}

impl AudioAnalyzer {
    pub fn new(sample_rate: u32) -> Self {
        let sample_rate = if sample_rate == 0 {
            CAPTURE_SAMPLE_RATE
        } else {
            sample_rate
        };
        let mut hann = [0.0f32; FFT_SIZE];
        for (i, h) in hann.iter_mut().enumerate() {
            *h = 0.5 - 0.5 * (2.0 * PI * i as f32 / (FFT_SIZE - 1) as f32).cos();
        }
        let mut twiddle_re = [0.0f32; FFT_SIZE / 2];
        let mut twiddle_im = [0.0f32; FFT_SIZE / 2];
        for (k, (re, im)) in twiddle_re.iter_mut().zip(twiddle_im.iter_mut()).enumerate() {
            let angle = -2.0 * PI * k as f32 / FFT_SIZE as f32;
            *re = angle.cos();
            *im = angle.sin();
        }
        let mut bitrev = [0u16; FFT_SIZE];
        for (i, rev) in bitrev.iter_mut().enumerate() {
            let mut v = i;
            let mut r = 0usize;
            for _ in 0..FFT_LOG2 {
                r = (r << 1) | (v & 1);
                v >>= 1;
            }
            *rev = r as u16;
        }
        let mut band_lo = [0u16; SPECTRUM_BANDS];
        let mut band_hi = [0u16; SPECTRUM_BANDS];
        let mut band_group = [0u8; SPECTRUM_BANDS];
        let nyquist = sample_rate as f32 * 0.5;
        let max_hz = BAND_MAX_HZ.min(nyquist * 0.94);
        let ratio = max_hz / BAND_MIN_HZ;
        for b in 0..SPECTRUM_BANDS {
            let f_lo = BAND_MIN_HZ * ratio.powf(b as f32 / SPECTRUM_BANDS as f32);
            let f_hi = BAND_MIN_HZ * ratio.powf((b + 1) as f32 / SPECTRUM_BANDS as f32);
            let lo = ((f_lo * FFT_SIZE as f32 / sample_rate as f32).floor() as usize).max(1);
            let hi = ((f_hi * FFT_SIZE as f32 / sample_rate as f32).ceil() as usize)
                .max(lo + 1)
                .min(FFT_SIZE / 2);
            band_lo[b] = lo as u16;
            band_hi[b] = hi as u16;
            let center_hz = if sample_rate == CAPTURE_SAMPLE_RATE {
                VisualizerSensitivity::spectrum_band_center_hz(b)
            } else {
                (f_lo * f_hi).sqrt()
            };
            band_group[b] = VisualizerSensitivity::band_index_for_hz(center_hz) as u8;
        }
        Self {
            sample_rate,
            ring: [0.0; RING_SIZE],
            ring_left: [0.0; RING_SIZE],
            ring_right: [0.0; RING_SIZE],
            write: 0,
            filled: 0,
            re: [0.0; FFT_SIZE],
            im: [0.0; FFT_SIZE],
            hann,
            twiddle_re,
            twiddle_im,
            bitrev,
            band_lo,
            band_hi,
            bands: [0.0; SPECTRUM_BANDS],
            level: 0.0,
            bass: 0.0,
            breath: 0.0,
            transient: 0.0,
            balance: 0.0,
            track_env: 0.0,
            gain: 1.0,
            prev_raw_level: 0.0,
            wave: [0.0; WAVE_POINTS],
            wave_left: [0.0; WAVE_POINTS],
            wave_right: [0.0; WAVE_POINTS],
            wave_env: 0.0,
            wave_env_left: 0.0,
            wave_env_right: 0.0,
            sensitivity: VisualizerSensitivity::default(),
            band_group,
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Current track-adaptive gain (`> 1` lifts quiet tracks, `< 1` gently tames loud ones).
    pub fn adaptive_gain(&self) -> f32 {
        self.gain
    }

    /// Update the live master + per-frequency visualizer sensitivity (takes effect on the
    /// next `analyze()` call; adaptive track normalization itself stays unchanged).
    pub fn set_sensitivity(&mut self, sensitivity: VisualizerSensitivity) {
        self.sensitivity = sensitivity.clamped();
    }

    pub fn sensitivity(&self) -> VisualizerSensitivity {
        self.sensitivity
    }

    /// Clear audio history and smoothed values (e.g. when capture restarts).
    pub fn reset(&mut self) {
        self.ring.fill(0.0);
        self.ring_left.fill(0.0);
        self.ring_right.fill(0.0);
        self.write = 0;
        self.filled = 0;
        self.bands.fill(0.0);
        self.level = 0.0;
        self.bass = 0.0;
        self.breath = 0.0;
        self.transient = 0.0;
        self.balance = 0.0;
        self.track_env = 0.0;
        self.gain = 1.0;
        self.prev_raw_level = 0.0;
        self.wave.fill(0.0);
        self.wave_left.fill(0.0);
        self.wave_right.fill(0.0);
        self.wave_env = 0.0;
        self.wave_env_left = 0.0;
        self.wave_env_right = 0.0;
    }

    fn push_frame(&mut self, left: f32, right: f32) {
        let mid = ((left + right) * 0.5).clamp(-1.0, 1.0);
        let l = if left.is_finite() {
            left.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let r = if right.is_finite() {
            right.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        self.ring[self.write] = mid;
        self.ring_left[self.write] = l;
        self.ring_right[self.write] = r;
        self.write = (self.write + 1) % RING_SIZE;
        if self.filled < RING_SIZE {
            self.filled += 1;
        }
    }

    /// Push mono samples in `-1..=1` (identical left and right channels, centred).
    pub fn push_mono(&mut self, samples: &[f32]) {
        for &s in samples {
            let v = if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            self.push_frame(v, v);
        }
    }

    /// Push interleaved signed 16-bit PCM (the WASAPI process-loopback format): channel 0 is
    /// left, channel 1 (when present) is right; extra channels are folded into the mono
    /// downmix like before.
    pub fn push_interleaved_i16(&mut self, samples: &[i16], channels: usize) {
        let channels = channels.max(1);
        let frames = samples.len() / channels;
        for f in 0..frames {
            let base = f * channels;
            let mut sum = 0.0f32;
            for c in 0..channels {
                sum += samples[base + c] as f32 / 32768.0;
            }
            let mid = (sum / channels as f32).clamp(-1.0, 1.0);
            let left = samples[base] as f32 / 32768.0;
            let right = if channels >= 2 {
                samples[base + 1] as f32 / 32768.0
            } else {
                left
            };
            self.ring[self.write] = mid;
            self.ring_left[self.write] = left.clamp(-1.0, 1.0);
            self.ring_right[self.write] = right.clamp(-1.0, 1.0);
            self.write = (self.write + 1) % RING_SIZE;
            if self.filled < RING_SIZE {
                self.filled += 1;
            }
        }
    }

    /// Append digital silence (used when the process loopback delivers no packets).
    pub fn push_silence(&mut self, frames: usize) {
        let frames = frames.min(RING_SIZE);
        for _ in 0..frames {
            self.ring[self.write] = 0.0;
            self.ring_left[self.write] = 0.0;
            self.ring_right[self.write] = 0.0;
            self.write = (self.write + 1) % RING_SIZE;
            if self.filled < RING_SIZE {
                self.filled += 1;
            }
        }
    }

    /// Run the radix-2 FFT in place on `self.re`/`self.im` (forward transform, no scaling).
    fn fft(&mut self) {
        for i in 0..FFT_SIZE {
            let j = self.bitrev[i] as usize;
            if j > i {
                self.re.swap(i, j);
                self.im.swap(i, j);
            }
        }
        let mut len = 2usize;
        while len <= FFT_SIZE {
            let half = len / 2;
            let step = FFT_SIZE / len;
            let mut start = 0usize;
            while start < FFT_SIZE {
                for j in 0..half {
                    let wr = self.twiddle_re[j * step];
                    let wi = self.twiddle_im[j * step];
                    let a = start + j;
                    let b = a + half;
                    let tr = self.re[b] * wr - self.im[b] * wi;
                    let ti = self.re[b] * wi + self.im[b] * wr;
                    self.re[b] = self.re[a] - tr;
                    self.im[b] = self.im[a] - ti;
                    self.re[a] += tr;
                    self.im[a] += ti;
                }
                start += len;
            }
            len <<= 1;
        }
    }

    /// Analyze the latest ring-buffer content and return the smoothed frame.
    /// Updates `level`, `bass`, `breath`, `transient`, `balance`, `bands` (attack/release) and
    /// the mono/left/right `wave` snapshots; returns a copy.
    pub fn analyze(&mut self) -> VisualFrame {
        let avail = self.filled.min(RING_SIZE);

        // ---- RMS loudness over the latest ~46 ms (stereo channel energy; an anti-phase side
        // signal still has energy even though the mono downmix cancels it) ----
        let n_rms = avail.min(RMS_WINDOW);
        let rms_l = ring_rms(&self.ring_left, self.write, n_rms);
        let rms_r = ring_rms(&self.ring_right, self.write, n_rms);
        let rms = ((rms_l * rms_l + rms_r * rms_r) * 0.5).sqrt();
        let db_of = |v: f32| {
            if v > 1e-5 {
                20.0 * v.log10()
            } else {
                -120.0
            }
        };
        let rms_db = db_of(rms);
        let raw_level = ((rms_db + 52.0) / 46.0).clamp(0.0, 1.0);

        // ---- Track-adaptive normalization: slow per-track loudness envelope -> gain ----
        let te_alpha = if raw_level > self.track_env {
            0.045
        } else {
            0.010
        };
        self.track_env += (raw_level - self.track_env) * te_alpha;
        let target_gain = if self.track_env > 0.03 {
            (ADAPTIVE_TARGET_LEVEL / self.track_env).clamp(ADAPTIVE_GAIN_MIN, ADAPTIVE_GAIN_MAX)
        } else {
            1.0
        };
        self.gain += (target_gain - self.gain) * 0.06;
        let gain = self.gain.clamp(0.5, ADAPTIVE_GAIN_MAX);
        let sensitivity = self.sensitivity.clamped();
        let master = sensitivity.master;

        // Sensitivity is applied after track-adaptive normalization so the master slider
        // scales the final response instead of being cancelled by the adaptive gain.
        let level_raw = ((raw_level * gain).clamp(0.0, 1.0) * master).clamp(0.0, 1.0);
        if level_raw > self.level {
            self.level = self.level * 0.35 + level_raw * 0.65;
        } else {
            self.level = self.level * 0.88 + level_raw * 0.12;
        }
        if self.level < 0.0015 {
            self.level = 0.0;
        }

        // ---- Transient envelope: positive loudness jumps only, quick decay ----
        let onset = (raw_level - self.prev_raw_level).max(0.0);
        self.prev_raw_level = raw_level;
        let tr_target = (onset * 2.4 * master).clamp(0.0, 1.0);
        if tr_target > self.transient {
            self.transient = self.transient * 0.25 + tr_target * 0.75;
        } else {
            self.transient *= 0.72;
        }
        if self.transient < 0.002 {
            self.transient = 0.0;
        }

        // ---- Stereo pan balance: -1 left only ... +1 right only ----
        let balance_raw = if rms_l + rms_r > 1e-4 {
            ((rms_r - rms_l) / (rms_r + rms_l)).clamp(-1.0, 1.0)
        } else {
            0.0
        };
        self.balance += (balance_raw - self.balance) * 0.10;
        if self.level == 0.0 || self.balance.abs() < 0.004 {
            self.balance = 0.0;
        }

        // ---- Spectrum (Hann + 1024-point FFT), only when we have enough history ----
        if avail >= FFT_SIZE / 2 {
            let start = (self.write + RING_SIZE - FFT_SIZE) % RING_SIZE;
            for i in 0..FFT_SIZE {
                let s = if i < avail {
                    self.ring[(start + i) % RING_SIZE]
                } else {
                    0.0
                };
                self.re[i] = s * self.hann[i];
                self.im[i] = 0.0;
            }
            self.fft();
            let norm = 4.0 / FFT_SIZE as f32; // Hann coherent gain 0.5, one-sided spectrum
            for b in 0..SPECTRUM_BANDS {
                let lo = self.band_lo[b] as usize;
                let hi = (self.band_hi[b] as usize).min(FFT_SIZE / 2);
                let mut peak = 0.0f32;
                for k in lo..hi.max(lo + 1).min(FFT_SIZE / 2 + 1) {
                    let mag = (self.re[k] * self.re[k] + self.im[k] * self.im[k]).sqrt();
                    if mag > peak {
                        peak = mag;
                    }
                }
                let amp = peak * norm;
                let db = db_of(amp);
                // Gentle high-frequency tilt compensates for musical spectra falling off with
                // frequency so cymbals and hi-hats still move the right-hand bars.
                let tilt_db = 11.0 * (b as f32 / (SPECTRUM_BANDS - 1) as f32);
                // Track-adaptive gain lifts quiet tracks' bands, clamped to 0..1, then the
                // master and that frequency range's independent sensitivity scale the band.
                // Wider dB span (56 dB floor / 64 dB range) leaves headroom for sensitivity
                // boosts on normal music instead of pinning bass/treble at 1.0.
                let group = self.band_group[b] as usize;
                let band_gain = sensitivity.group_gain(group);
                let raw = (((db + 56.0 + tilt_db) / 64.0) * gain * band_gain).clamp(0.0, 1.0);
                if raw > self.bands[b] {
                    self.bands[b] = self.bands[b] * 0.38 + raw * 0.62;
                } else {
                    self.bands[b] = self.bands[b] * 0.86 + raw * 0.14;
                }
                if self.bands[b] < 0.002 {
                    self.bands[b] = 0.0;
                }
            }
        } else {
            for b in &mut self.bands {
                *b *= 0.8;
                if *b < 0.002 {
                    *b = 0.0;
                }
            }
        }
        // Bass follows the strongest log band whose center is below 120 Hz (the Bass
        // sensitivity range), so the independent Bass slider always scales `bass` fully while
        // the 123 Hz band on the 120 Hz boundary belongs to Low-mid.
        let bass_raw = self.bands[..5]
            .iter()
            .zip(self.band_group[..5].iter())
            .filter(|(_, group)| **group == 0)
            .map(|(value, _)| *value)
            .fold(0.0f32, f32::max);
        if bass_raw > self.bass {
            self.bass = self.bass * 0.35 + bass_raw * 0.65;
        } else {
            self.bass = self.bass * 0.88 + bass_raw * 0.12;
        }
        if self.bass < 0.0015 {
            self.bass = 0.0;
        }

        // ---- Slow breathing envelope for the Breathe style (bass + overall RMS) ----
        let breath_target = (0.62 * self.bass + 0.55 * self.level).clamp(0.0, 1.0);
        let breath_alpha = if breath_target > self.breath {
            0.085
        } else {
            0.040
        };
        self.breath += (breath_target - self.breath) * breath_alpha;
        if self.breath < 0.0015 {
            self.breath = 0.0;
        }

        // ---- Oscilloscope snapshots of the last ~23 ms, per channel + mono ----
        let active = avail > 0 && rms_db >= -55.0;
        self.wave = osc_snapshot(
            &self.ring,
            self.write,
            avail,
            &mut self.wave_env,
            rms_db,
            gain,
            active,
        );
        self.wave_left = osc_snapshot(
            &self.ring_left,
            self.write,
            avail,
            &mut self.wave_env_left,
            rms_db,
            gain,
            active,
        );
        self.wave_right = osc_snapshot(
            &self.ring_right,
            self.write,
            avail,
            &mut self.wave_env_right,
            rms_db,
            gain,
            active,
        );
        VisualFrame {
            level: self.level,
            bass: self.bass,
            breath: self.breath,
            transient: self.transient,
            balance: self.balance,
            bands: self.bands,
            wave: self.wave,
            wave_left: self.wave_left,
            wave_right: self.wave_right,
        }
    }

    /// Most recent raw mono samples (oldest -> newest), for diagnostics and hardware probes.
    pub fn waveform_snapshot(&self, n: usize) -> Vec<f32> {
        let len = self.filled.min(RING_SIZE);
        let count = n.min(len);
        let start = (self.write + RING_SIZE - count) % RING_SIZE;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            out.push(self.ring[(start + i) % RING_SIZE]);
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Geometry for the Slint island window (bottom silhouette edge only)
// ---------------------------------------------------------------------------

const CORNER: f32 = 24.0;
/// Transparent space below the content baseline reserved for the downward waveform + accent
/// glow stroke. The island window heights include this margin (compact content 36 + 24 = 60,
/// expanded content 178 + 24 = 202); content itself stays top-aligned and unchanged.
pub const WAVE_MARGIN: f32 = 24.0;
const STEPS: usize = 96;
const KAPPA: f32 = 0.552_284_8;
/// Maximum downward bend of the silhouette waveform at full drive (fits the 24 px margin
/// together with the 5.5 px accent glow stroke). Normal music uses most of this 20 px range.
pub const WAVE_BEND_MAX: f32 = 20.0;

/// Horizontal inset (fraction of the straight span) of the first / last liquid equalizer band
/// centre: keeps bass spikes clear of the rounded left corner and treble spikes clear of the
/// rounded right corner while preserving the left -> right spectral order.
const LIQUID_INSET: f32 = 0.05;
/// Width (in log-band units) of each band's Gaussian liquid lobe. Wide enough for a smooth
/// ferrofluid protrusion, narrow enough that one tone forms a distinct spike and adjacent
/// bands keep visible peaks/valleys.
const LIQUID_SIGMA: f32 = 0.50;
/// Fraction of the straight span at each end over which the liquid spikes fade into the
/// rounded corner arc (smoothstep, so the contour joins the capsule tangentially).
const LIQUID_EDGE_FADE: f32 = 0.04;
/// Contrast / loudness-shaping constants for the liquid equalizer edge.
const LIQUID_POWER: f32 = 0.84;
const LIQUID_BASS_BOOST: f32 = 0.20;
const LIQUID_TRANSIENT_BOOST: f32 = 0.14;

fn clean01(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn clean_bipolar(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

fn wave_linear(buf: &[f32; WAVE_POINTS], s: f32) -> f32 {
    let s = clean01(s) * (WAVE_POINTS - 1) as f32;
    let i0 = s.floor() as usize;
    let i1 = (i0 + 1).min(WAVE_POINTS - 1);
    let frac = s - i0 as f32;
    clean_bipolar(buf[i0] * (1.0 - frac) + buf[i1] * frac)
}

fn wave_smooth(buf: &[f32; WAVE_POINTS], s: f32) -> f32 {
    let s = clean01(s) * (WAVE_POINTS - 1) as f32;
    let i0 = s.floor() as usize;
    let i1 = (i0 + 1).min(WAVE_POINTS - 1);
    let t = s - i0 as f32;
    let t = t * t * (3.0 - 2.0 * t);
    clean_bipolar(buf[i0] * (1.0 - t) + buf[i1] * t)
}

fn band_avg(bands: &[f32; SPECTRUM_BANDS], range: std::ops::Range<usize>) -> f32 {
    let mut sum = 0.0f32;
    let mut n = 0usize;
    for b in &bands[range] {
        sum += clean01(*b);
        n += 1;
    }
    if n > 0 {
        sum / n as f32
    } else {
        0.0
    }
}

/// Smooth continuous spectral field (0..1) for the liquid ferrofluid edge at horizontal
/// fraction `s` (0 = left = low frequencies, 1 = right = high frequencies). The 24 log
/// spectrum bands are mapped in order across the straight span (slightly inset from the
/// rounded corners) and each band contributes a Gaussian lobe in log-band space; a normalized
/// local average produces smooth rounded spikes/protrusions with shallow liquid valleys
/// instead of separate bars or hard mountain teeth.
fn liquid_spectrum(frame: &VisualFrame, s: f32) -> f32 {
    let u = ((clean01(s) - LIQUID_INSET) / (1.0 - 2.0 * LIQUID_INSET)).clamp(0.0, 1.0);
    let x = u * (SPECTRUM_BANDS - 1) as f32;
    let inv = 1.0 / (2.0 * LIQUID_SIGMA * LIQUID_SIGMA);
    let mut weighted = 0.0f32;
    let mut weight_sum = 0.0f32;
    for (b, value) in frame.bands.iter().enumerate() {
        let d = x - b as f32;
        let w = (-d * d * inv).exp();
        if w > 1e-4 {
            weighted += clean01(*value) * w;
            weight_sum += w;
        }
    }
    if weight_sum > 0.0 {
        (weighted / weight_sum).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn smoothstep01(x: f32) -> f32 {
    let t = clean01(x);
    t * t * (3.0 - 2.0 * t)
}

/// Mountain ridge height (0..1) at horizontal fraction `s`: each log spectrum band forms a
/// peak at its centre with a deep valley where neighbouring bands meet, so harmonically rich
/// or percussive spectra produce many sharp peaks while a single tone forms one tall peak.
fn mountain_height(frame: &VisualFrame, s: f32) -> f32 {
    let pos = clean01(s) * SPECTRUM_BANDS as f32;
    let b = (pos.floor() as usize).min(SPECTRUM_BANDS - 1);
    let local = (pos - b as f32).clamp(0.0, 1.0);
    let here = clean01(frame.bands[b]);
    let (valley, t) = if local < 0.5 {
        let prev = if b > 0 {
            clean01(frame.bands[b - 1])
        } else {
            here
        };
        (0.20 * here.min(prev), (local * 2.0).clamp(0.0, 1.0))
    } else {
        let next = if b + 1 < SPECTRUM_BANDS {
            clean01(frame.bands[b + 1])
        } else {
            here
        };
        (0.20 * here.min(next), ((1.0 - local) * 2.0).clamp(0.0, 1.0))
    };
    let t = t * t * (3.0 - 2.0 * t);
    let h = valley + (here - valley) * t;
    let bass = clean01(frame.bass);
    let tr = clean01(frame.transient);
    let boost = (1.0 + 0.28 * bass + 0.22 * tr).min(1.45);
    (h * boost).clamp(0.0, 1.0)
}

/// Perceptual drive for loudness envelopes: lifts the normal-music 0.35..0.75 range toward
/// most of the 20 px bend range so real tracks are clearly visible even at moderate volume.
fn drive_level(level: f32) -> f32 {
    (clean01(level) * 1.20).min(1.0).powf(0.78)
}

/// Map a bipolar oscilloscope sample (-1..=1) to downward-only bend factor (0.08..=1.0).
/// The power curve widens the visible peaks while keeping a small positive floor so the edge
/// always bows downward instead of ever rising above the flat capsule baseline.
fn shape_curve(raw: f32) -> f32 {
    let shape = 0.5 + 0.5 * clean_bipolar(raw); // 0..1
    (0.08 + 0.92 * shape.powf(0.80)).clamp(0.0, 1.0)
}

/// Downward bend (logical px, 0..=[`WAVE_BEND_MAX`]) at horizontal fraction `s` (0 = left,
/// 1 = right) across the straight span between the bottom corners. Tapered to zero at both
/// corners so the contour always joins the rounded corners exactly; zero when paused or silent.
fn style_bend(style: VisualizerStyle, frame: &VisualFrame, s: f32, playing: bool) -> f32 {
    if !playing {
        return 0.0;
    }
    let s = clean01(s);
    let taper = (PI * s).sin();
    if taper <= 0.0 {
        return 0.0;
    }
    let level = clean01(frame.level);
    let drive = drive_level(level);
    let bass = clean01(frame.bass);
    let bend = match style {
        VisualizerStyle::Liquid => {
            if level < 0.004 || frame.bands.iter().all(|v| clean01(*v) <= 0.0) {
                return 0.0;
            }
            // Reference "edge as an equaliser": continuous liquid contour, low frequencies on
            // the left, high frequencies on the right. Each active log band forms a rounded
            // downward spike; bass and transients add a modest overall swell, while loudness
            // and the track-adaptive analyzer output drive how deep the spikes hang.
            let h = liquid_spectrum(frame, s);
            let edge =
                smoothstep01(s / LIQUID_EDGE_FADE) * smoothstep01((1.0 - s) / LIQUID_EDGE_FADE);
            let boost = (1.0
                + LIQUID_BASS_BOOST * bass
                + LIQUID_TRANSIENT_BOOST * clean01(frame.transient))
            .min(1.35);
            let protrusion = h.powf(LIQUID_POWER);
            WAVE_BEND_MAX
                * edge
                * drive
                * boost
                * (0.02 + 0.98 * protrusion)
                * (0.45 + 0.55 * drive)
        }
        VisualizerStyle::Stereo => {
            if level < 0.004 {
                return 0.0;
            }
            let balance = clean_bipolar(frame.balance);
            let (raw, channel) = if s < 0.5 {
                (
                    wave_linear(&frame.wave_left, s * 2.0),
                    (1.0 - 0.95 * balance.max(0.0)).clamp(0.05, 1.0),
                )
            } else {
                (
                    wave_linear(&frame.wave_right, (s - 0.5) * 2.0),
                    (1.0 + 0.95 * balance.min(0.0)).clamp(0.05, 1.0),
                )
            };
            WAVE_BEND_MAX
                * taper.powf(0.92)
                * drive
                * (0.70 + 0.30 * bass)
                * channel
                * shape_curve(raw)
        }
        VisualizerStyle::Mountain => {
            if level < 0.004 {
                return 0.0;
            }
            let h = mountain_height(frame, s);
            WAVE_BEND_MAX * taper.powf(0.65) * drive * (0.03 + 0.97 * h.powf(0.86))
        }
        VisualizerStyle::Mirror => {
            if level < 0.004 {
                return 0.0;
            }
            let u = (2.0 * s - 1.0).abs();
            let raw = wave_linear(&frame.wave, u);
            WAVE_BEND_MAX * taper.powf(0.92) * drive * (0.68 + 0.32 * bass) * shape_curve(raw)
        }
        VisualizerStyle::Wave => {
            if level < 0.004 {
                return 0.0;
            }
            // Bass shifts the waveform horizontally (flowing shape); low/high spectral balance
            // tilts the amplitude between the left and right halves; loudness and bass set gain.
            let warp = (s + 0.11 * bass * (2.0 * s - 1.0)).clamp(0.0, 1.0);
            let raw = wave_smooth(&frame.wave, warp);
            let low = band_avg(&frame.bands, 0..8);
            let high = band_avg(&frame.bands, 16..SPECTRUM_BANDS);
            let tilt = (0.5 + 0.5 * (low - high)).clamp(0.0, 1.0);
            let env = 0.78 + 0.22 * (tilt * (1.0 - s) + (1.0 - tilt) * s);
            WAVE_BEND_MAX * taper.powf(0.95) * drive * (0.68 + 0.32 * bass) * env * shape_curve(raw)
        }
        VisualizerStyle::Breathe => {
            let breath = clean01(frame.breath);
            if breath < 0.004 && level < 0.004 && bass < 0.004 {
                return 0.0;
            }
            let body = (0.72 * breath + 0.28 * bass).clamp(0.0, 1.0);
            let e = body.powf(0.82) * (0.78 + 0.22 * drive);
            WAVE_BEND_MAX * taper.powf(1.42) * e
        }
    };
    if bend.is_finite() {
        bend.clamp(0.0, WAVE_BEND_MAX)
    } else {
        0.0
    }
}

fn contour_geometry(width: f32, height: f32) -> (f32, f32, f32, f32) {
    let width = if width.is_finite() {
        width.max(1.0)
    } else {
        1.0
    };
    let height = if height.is_finite() {
        height.max(1.0)
    } else {
        1.0
    };
    let base = (height - WAVE_MARGIN).max(CORNER + 1.0);
    let radius = CORNER.min(base - 1.0).min(width / 2.0);
    (width, base, radius, width - radius * 2.0)
}

/// Closed island silhouette whose bottom edge is the live real-audio reaction for `style`.
/// Silent, paused or `playing == false` frames produce the exact flat capsule edge.
pub fn island_silhouette(
    style: VisualizerStyle,
    width: f32,
    height: f32,
    frame: &VisualFrame,
    playing: bool,
) -> String {
    use std::fmt::Write as _;
    let (width, base, radius, span) = contour_geometry(width, height);
    let mut out = String::with_capacity(2600);
    let _ = write!(
        out,
        "M 0 0 L {width:.2} 0 L {width:.2} {:.2}",
        base - radius
    );
    let _ = write!(
        out,
        " C {width:.2} {:.2} {:.2} {base:.2} {:.2} {base:.2}",
        base - radius + KAPPA * radius,
        width - radius + KAPPA * radius,
        width - radius
    );
    for i in 1..=STEPS {
        let t = i as f32 / STEPS as f32;
        let x = (width - radius) - span * t;
        // The contour is emitted right-to-left; the waveform is stored oldest -> newest.
        let s = 1.0 - t;
        let y = base + style_bend(style, frame, s, playing);
        let _ = write!(out, " L {x:.2} {y:.2}");
    }
    let _ = write!(
        out,
        " C {:.2} {base:.2} 0 {:.2} 0 {:.2} Z",
        radius - KAPPA * radius,
        base - radius + KAPPA * radius,
        base - radius
    );
    out
}

/// Open accent contour matching the bottom edge of [`island_silhouette`].
pub fn island_edge(
    style: VisualizerStyle,
    width: f32,
    height: f32,
    frame: &VisualFrame,
    playing: bool,
) -> String {
    use std::fmt::Write as _;
    let (width, base, radius, span) = contour_geometry(width, height);
    let mut out = String::with_capacity(2600);
    let _ = write!(
        out,
        "M {width:.2} {:.2} C {width:.2} {:.2} {:.2} {base:.2} {:.2} {base:.2}",
        base - radius,
        base - radius + KAPPA * radius,
        width - radius + KAPPA * radius,
        width - radius
    );
    for i in 1..=STEPS {
        let t = i as f32 / STEPS as f32;
        let x = (width - radius) - span * t;
        let s = 1.0 - t;
        let y = base + style_bend(style, frame, s, playing);
        let _ = write!(out, " L {x:.2} {y:.2}");
    }
    let _ = write!(
        out,
        " C {:.2} {base:.2} 0 {:.2} 0 {:.2}",
        radius - KAPPA * radius,
        base - radius + KAPPA * radius,
        base - radius
    );
    out
}

/// Wave-style silhouette helper (kept for callers that only need the Wave contour).
pub fn island_wave_silhouette(
    width: f32,
    height: f32,
    frame: &VisualFrame,
    playing: bool,
) -> String {
    island_silhouette(VisualizerStyle::Wave, width, height, frame, playing)
}

/// Wave-style accent edge helper.
pub fn island_wave_edge(width: f32, height: f32, frame: &VisualFrame, playing: bool) -> String {
    island_edge(VisualizerStyle::Wave, width, height, frame, playing)
}

/// Flat idle silhouette (exact capsule edge, no deformation).
pub fn island_flat_silhouette(width: f32, height: f32) -> String {
    island_silhouette(
        VisualizerStyle::Wave,
        width,
        height,
        &VisualFrame::default(),
        false,
    )
}

/// Flat idle accent edge.
pub fn island_flat_edge(width: f32, height: f32) -> String {
    island_edge(
        VisualizerStyle::Wave,
        width,
        height,
        &VisualFrame::default(),
        false,
    )
}

/// Render one complete island visual update for a style, returning the Slint property values
/// the host should push. Keeping the dispatch here makes every style testable headlessly.
/// Only the silhouette and its accent edge exist: every style reacts on the bottom edge.
#[derive(Clone, Debug, PartialEq)]
pub struct IslandVisualProps {
    pub silhouette_compact: String,
    pub silhouette_expanded: String,
    pub edge_compact: String,
    pub edge_expanded: String,
}

pub fn island_visual_props(
    style: VisualizerStyle,
    compact: (f32, f32),
    expanded: (f32, f32),
    frame: &VisualFrame,
    playing: bool,
) -> IslandVisualProps {
    IslandVisualProps {
        silhouette_compact: island_silhouette(style, compact.0, compact.1, frame, playing),
        silhouette_expanded: island_silhouette(style, expanded.0, expanded.1, frame, playing),
        edge_compact: island_edge(style, compact.0, compact.1, frame, playing),
        edge_expanded: island_edge(style, expanded.0, expanded.1, frame, playing),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_pcm(freq: f32, amplitude: f32, seconds: f32, sample_rate: u32) -> Vec<i16> {
        let frames = (seconds * sample_rate as f32) as usize;
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f32 / sample_rate as f32;
            let s = (2.0 * PI * freq * t).sin();
            let left = (s * amplitude * 32767.0).round() as i16;
            let right = (s * amplitude * 0.5 * 32767.0).round() as i16;
            out.push(left);
            out.push(right);
        }
        out
    }

    /// Stereo PCM where each channel has its own frequency, amplitude and phase.
    fn stereo_pcm(
        left: (f32, f32, f32),
        right: (f32, f32, f32),
        seconds: f32,
        sample_rate: u32,
    ) -> Vec<i16> {
        let frames = (seconds * sample_rate as f32) as usize;
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f32 / sample_rate as f32;
            let l = (2.0 * PI * left.0 * t + left.2).sin() * left.1;
            let r = (2.0 * PI * right.0 * t + right.2).sin() * right.1;
            out.push((l.clamp(-1.0, 1.0) * 32767.0).round() as i16);
            out.push((r.clamp(-1.0, 1.0) * 32767.0).round() as i16);
        }
        out
    }

    fn analyze_stereo(sample_rate: u32, pcm: &[i16]) -> VisualFrame {
        let mut a = AudioAnalyzer::new(sample_rate);
        // Feed in ~10 ms chunks and publish every 33 ms like the capture worker does.
        let chunk = (sample_rate / 100) as usize * 2;
        let mut since = 0usize;
        for part in pcm.chunks(chunk.max(2)) {
            a.push_interleaved_i16(part, 2);
            since += part.len() / 2;
            if since >= (sample_rate / 30) as usize {
                let _ = a.analyze();
                since = 0;
            }
        }
        a.analyze()
    }

    /// Run PCM through the real analyzer and blend it for `ticks` 30 fps UI ticks.
    fn blended_frame(sample_rate: u32, pcm: &[i16], ticks: usize) -> VisualFrame {
        let raw = analyze_stereo(sample_rate, pcm);
        let mut state = VisualFrame::default();
        for _ in 0..ticks {
            state.blend(&raw, 0.033);
        }
        state
    }

    /// Run PCM through the analyzer with explicit live sensitivity (same 30 fps publish cadence
    /// as the capture worker) and blend for `ticks` 30 fps UI ticks.
    fn blended_frame_with_sensitivity(
        sample_rate: u32,
        pcm: &[i16],
        sensitivity: VisualizerSensitivity,
        ticks: usize,
    ) -> VisualFrame {
        let mut a = AudioAnalyzer::new(sample_rate);
        a.set_sensitivity(sensitivity);
        let chunk = (sample_rate / 100) as usize * 2;
        let mut since = 0usize;
        for part in pcm.chunks(chunk.max(2)) {
            a.push_interleaved_i16(part, 2);
            since += part.len() / 2;
            if since >= (sample_rate / 30) as usize {
                let _ = a.analyze();
                since = 0;
            }
        }
        let raw = a.analyze();
        let mut state = VisualFrame::default();
        for _ in 0..ticks {
            state.blend(&raw, 0.033);
        }
        state
    }

    /// Music-like stereo PCM: bass + mids + highs, slightly different per channel.
    fn music_pcm(amplitude: f32, seconds: f32, sample_rate: u32) -> Vec<i16> {
        let frames = (seconds * sample_rate as f32) as usize;
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f32 / sample_rate as f32;
            let l = 0.42 * (2.0 * PI * 90.0 * t).sin()
                + 0.30 * (2.0 * PI * 360.0 * t + 0.4).sin()
                + 0.20 * (2.0 * PI * 1_500.0 * t).sin()
                + 0.12 * (2.0 * PI * 6_500.0 * t + 0.9).sin();
            let r = 0.36 * (2.0 * PI * 90.0 * t + 0.2).sin()
                + 0.32 * (2.0 * PI * 440.0 * t).sin()
                + 0.22 * (2.0 * PI * 2_200.0 * t + 0.7).sin()
                + 0.14 * (2.0 * PI * 8_000.0 * t).sin();
            out.push((l.clamp(-1.0, 1.0) * amplitude * 32767.0).round() as i16);
            out.push((r.clamp(-1.0, 1.0) * amplitude * 32767.0).round() as i16);
        }
        out
    }

    fn max_bend_of(style: VisualizerStyle, frame: &VisualFrame) -> f32 {
        bend_of(style, frame, 264.0, 60.0)
            .into_iter()
            .fold(0.0f32, f32::max)
    }

    fn dominant_band(frame: &VisualFrame) -> usize {
        let mut best = 0;
        for b in 1..SPECTRUM_BANDS {
            if frame.bands[b] > frame.bands[best] {
                best = b;
            }
        }
        best
    }

    fn band_center_hz(b: usize, sample_rate: u32) -> f32 {
        let nyquist = sample_rate as f32 * 0.5;
        let max_hz = BAND_MAX_HZ.min(nyquist * 0.94);
        let ratio = max_hz / BAND_MIN_HZ;
        BAND_MIN_HZ * ratio.powf((b as f32 + 0.5) / SPECTRUM_BANDS as f32)
    }

    fn rich_frame() -> VisualFrame {
        let mut frame = VisualFrame::default();
        frame.level = 0.9;
        frame.bass = 0.72;
        frame.breath = 0.8;
        frame.transient = 0.55;
        frame.balance = 0.25;
        for b in 0..SPECTRUM_BANDS {
            frame.bands[b] = (0.25 + 0.65 * ((b * 7 + 3) % 11) as f32 / 10.0).clamp(0.0, 1.0);
        }
        for i in 0..WAVE_POINTS {
            let t = i as f32 / (WAVE_POINTS - 1) as f32;
            frame.wave[i] = (2.0 * PI * 3.0 * t).sin() * 0.85;
            frame.wave_left[i] = (2.0 * PI * 2.0 * t).sin() * 0.9;
            frame.wave_right[i] = (2.0 * PI * 5.0 * t + 0.7).cos() * 0.8;
        }
        frame
    }

    /// Bottom-edge points `(x, y)` of an island path (straight span, excluding the corners).
    fn bottom_points(path: &str, width: f32, height: f32) -> Vec<(f32, f32)> {
        let (_, base, radius, _) = contour_geometry(width, height);
        let _ = base;
        let lo = radius + 0.01;
        let hi = width - radius - 0.01;
        path.split(" L ")
            .skip(1)
            .filter_map(|p| {
                let mut it = p.split_whitespace();
                let x: f32 = it.next()?.parse().ok()?;
                let y: f32 = it.next()?.parse().ok()?;
                (x > lo && x < hi).then_some((x, y))
            })
            .collect()
    }

    /// Bottom-edge bends ordered left -> right (the contour itself is emitted right-to-left).
    fn bend_of(style: VisualizerStyle, frame: &VisualFrame, width: f32, height: f32) -> Vec<f32> {
        let (_, base, _, _) = contour_geometry(width, height);
        let mut out: Vec<f32> = bottom_points(
            &island_silhouette(style, width, height, frame, true),
            width,
            height,
        )
        .into_iter()
        .map(|(_, y)| y - base)
        .collect();
        out.reverse();
        out
    }

    fn bend_at_center(style: VisualizerStyle, frame: &VisualFrame, width: f32) -> f32 {
        let pts = bend_of(style, frame, width, width * 0.4);
        let mid = pts.len() / 2;
        pts[mid]
    }

    fn local_maxima(values: &[f32]) -> usize {
        let mut count = 0;
        for i in 1..values.len().saturating_sub(1) {
            if values[i] > values[i - 1] && values[i] >= values[i + 1] && values[i] > 0.05 {
                count += 1;
            }
        }
        count
    }

    #[test]
    fn style_codes_round_trip_and_legacy_values_migrate() {
        assert_eq!(
            VisualizerStyle::ALL,
            [
                VisualizerStyle::Liquid,
                VisualizerStyle::Stereo,
                VisualizerStyle::Mountain,
                VisualizerStyle::Mirror,
                VisualizerStyle::Wave,
                VisualizerStyle::Breathe,
            ]
        );
        for style in VisualizerStyle::ALL {
            assert_eq!(VisualizerStyle::from_code(style.code()), style);
            assert!(style.is_reactive());
        }
        // Removed Bars / Pulse / Off methods must never come back; legacy values map to Wave.
        for legacy in [
            "bars", "spectrum", "pulse", "halo", "ring", "off", "none", "disabled", " Bars ",
        ] {
            assert_eq!(
                VisualizerStyle::from_code(legacy),
                VisualizerStyle::Wave,
                "legacy style {legacy:?} should migrate to Wave"
            );
        }
        // The historical default `stereo` migrates to the new primary Liquid equalizer so
        // existing configs pick up the reference edge; the preserved channel style is `channels`.
        assert_eq!(
            VisualizerStyle::from_code("stereo"),
            VisualizerStyle::Liquid
        );
        assert_eq!(
            VisualizerStyle::from_code("channels"),
            VisualizerStyle::Stereo
        );
        assert_eq!(
            VisualizerStyle::from_code("island"),
            VisualizerStyle::Liquid
        );
        assert_eq!(
            VisualizerStyle::from_code("liquid"),
            VisualizerStyle::Liquid
        );
        assert_eq!(VisualizerStyle::DEFAULT, VisualizerStyle::Liquid);
        assert_eq!(VisualizerStyle::from_code(""), VisualizerStyle::Liquid);
        assert_eq!(
            VisualizerStyle::from_code("unknown"),
            VisualizerStyle::Liquid
        );
    }

    #[test]
    fn silence_stays_exactly_idle() {
        let mut a = AudioAnalyzer::new(CAPTURE_SAMPLE_RATE);
        a.push_silence(4096);
        let frame = a.analyze();
        assert_eq!(frame, VisualFrame::default());
        assert!(frame.is_silent());
        let mut state = VisualFrame::default();
        state.blend(&frame, 0.033);
        assert!(state.is_silent());
        for style in VisualizerStyle::ALL {
            assert_eq!(
                island_silhouette(style, 264.0, 60.0, &state, true),
                island_flat_silhouette(264.0, 60.0),
                "silent {style:?} compact must equal the flat idle capsule"
            );
            assert_eq!(
                island_silhouette(style, 424.0, 202.0, &state, true),
                island_flat_silhouette(424.0, 202.0),
                "silent {style:?} expanded must equal the flat idle capsule"
            );
            assert_eq!(
                island_edge(style, 264.0, 60.0, &state, true),
                island_flat_edge(264.0, 60.0)
            );
            assert!(island_silhouette(style, 264.0, 60.0, &state, true).ends_with("Z"));
        }
    }

    #[test]
    fn analyzer_detects_sine_frequency_in_expected_log_band() {
        let sr = CAPTURE_SAMPLE_RATE;
        for freq in [80.0f32, 440.0, 2_000.0, 8_000.0] {
            let pcm = sine_pcm(freq, 0.5, 0.5, sr);
            let frame = analyze_stereo(sr, &pcm);
            assert!(frame.level > 0.45, "freq {freq}: level={}", frame.level);
            let dom = dominant_band(&frame);
            let center = band_center_hz(dom, sr);
            // Log bands are ~25 % wide, allow +-35 % around the band center.
            assert!(
                center > freq * 0.62 && center < freq * 1.62,
                "freq {freq}: dominant band {dom} center {center} (bands={:?})",
                frame.bands
            );
            assert!(
                frame.bands[dom] > 0.55,
                "freq {freq}: band strength {}",
                frame.bands[dom]
            );
            // A real stereo capture yields non-flat per-channel oscilloscope snapshots too.
            assert!(frame.wave_left.iter().any(|v| v.abs() > 0.3));
            assert!(frame.wave_right.iter().any(|v| v.abs() > 0.3));
        }
    }

    #[test]
    fn analyzer_spectrum_changes_with_frequency_not_synthetic() {
        let sr = CAPTURE_SAMPLE_RATE;
        let low = analyze_stereo(sr, &sine_pcm(100.0, 0.5, 0.4, sr));
        let high = analyze_stereo(sr, &sine_pcm(6_000.0, 0.5, 0.4, sr));
        let low_dom = dominant_band(&low);
        let high_dom = dominant_band(&high);
        assert!(
            low_dom < 5,
            "low sine should light bass bands, got {low_dom}"
        );
        assert!(
            high_dom > 15,
            "high sine should light treble bands, got {high_dom}"
        );
        assert!(low.bass > 0.5, "low sine bass={}", low.bass);
        assert!(
            high.bass < 0.2,
            "high sine must not energize bass: {}",
            high.bass
        );
        assert!(low.bands[low_dom] > 0.5 && high.bands[high_dom] > 0.5);
    }

    #[test]
    fn louder_audio_produces_higher_level_and_wave_reacts_to_waveform() {
        let sr = CAPTURE_SAMPLE_RATE;
        let quiet = analyze_stereo(sr, &sine_pcm(440.0, 0.05, 0.4, sr));
        let loud = analyze_stereo(sr, &sine_pcm(440.0, 0.9, 0.4, sr));
        assert!(
            loud.level > quiet.level + 0.2,
            "loud={} quiet={}",
            loud.level,
            quiet.level
        );
        let peak = loud.wave.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!(
            peak > 0.7,
            "wave snapshot should be normalized and non-flat, peak={peak}"
        );
        assert!(loud.wave.iter().any(|v| *v < -0.5) && loud.wave.iter().any(|v| *v > 0.5));
        // A different waveform (two-tone) yields a visibly different oscilloscope snapshot.
        let mut a = AudioAnalyzer::new(sr);
        let mut pcm = Vec::new();
        for i in 0..(sr as usize / 2) {
            let t = i as f32 / sr as f32;
            let s = 0.55 * (2.0 * PI * 440.0 * t).sin() + 0.35 * (2.0 * PI * 1320.0 * t).sin();
            pcm.push((s * 32767.0 * 0.8) as i16);
            pcm.push((s * 32767.0 * 0.8) as i16);
        }
        a.push_interleaved_i16(&pcm, 2);
        let two_tone = a.analyze();
        let diff: f32 = two_tone
            .wave
            .iter()
            .zip(loud.wave.iter())
            .map(|(a, b)| (a - b).abs())
            .sum();
        assert!(diff > 2.0, "waveforms should differ, diff={diff}");
    }

    #[test]
    fn analyzer_tracks_stereo_pan_and_per_channel_waveforms() {
        let sr = CAPTURE_SAMPLE_RATE;
        // Left channel only: balance goes negative, right oscilloscope is silent.
        let left_only = analyze_stereo(
            sr,
            &stereo_pcm((440.0, 0.6, 0.0), (440.0, 0.0, 0.0), 0.6, sr),
        );
        assert!(
            left_only.balance < -0.3,
            "left-only pan expected, balance={}",
            left_only.balance
        );
        assert!(left_only.wave_left.iter().any(|v| v.abs() > 0.4));
        assert!(
            left_only.wave_right.iter().all(|v| v.abs() < 0.01),
            "silent right channel must stay flat"
        );

        // Right channel only: mirror image.
        let right_only = analyze_stereo(
            sr,
            &stereo_pcm((440.0, 0.0, 0.0), (440.0, 0.6, 0.0), 0.6, sr),
        );
        assert!(
            right_only.balance > 0.3,
            "right-only pan expected, balance={}",
            right_only.balance
        );
        assert!(right_only.wave_right.iter().any(|v| v.abs() > 0.4));
        assert!(right_only.wave_left.iter().all(|v| v.abs() < 0.01));

        // Centred mono: balanced and identical channels.
        let mono = analyze_stereo(
            sr,
            &stereo_pcm((440.0, 0.6, 0.0), (440.0, 0.6, 0.0), 0.6, sr),
        );
        assert!(
            mono.balance.abs() < 0.05,
            "centred signal expected, balance={}",
            mono.balance
        );
        let max_lr_diff = mono
            .wave_left
            .iter()
            .zip(mono.wave_right.iter())
            .map(|(l, r)| (l - r).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_lr_diff < 1e-3,
            "centred channels should match: {max_lr_diff}"
        );

        // Wide/decorrelated stereo: opposite-phase channels cancel in mono-located balance but
        // the per-channel waveforms differ in shape.
        let wide = analyze_stereo(
            sr,
            &stereo_pcm((440.0, 0.6, 0.0), (440.0, 0.6, PI), 0.6, sr),
        );
        assert!(wide.balance.abs() < 0.05);
        let max_wide_diff = wide
            .wave_left
            .iter()
            .zip(wide.wave_right.iter())
            .map(|(l, r)| (l - r).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_wide_diff > 1.0,
            "opposite-phase stereo should differ between channels: {max_wide_diff}"
        );
    }

    #[test]
    fn adaptive_gain_lifts_quiet_tracks_and_tames_loud_ones() {
        let sr = CAPTURE_SAMPLE_RATE;
        let run = |freq: f32, amp: f32, seconds: f32| {
            let mut a = AudioAnalyzer::new(sr);
            let pcm = sine_pcm(freq, amp, seconds, sr);
            let chunk = (sr / 100) as usize * 2;
            let mut since = 0usize;
            let mut last = VisualFrame::default();
            for part in pcm.chunks(chunk.max(2)) {
                a.push_interleaved_i16(part, 2);
                since += part.len() / 2;
                if since >= (sr / 30) as usize {
                    last = a.analyze();
                    since = 0;
                }
            }
            let _ = last;
            (a.adaptive_gain(), a.analyze())
        };
        let (quiet_gain, quiet_frame) = run(440.0, 0.06, 2.0);
        let (loud_gain, loud_frame) = run(440.0, 0.9, 2.0);
        assert!(
            quiet_gain > 1.15,
            "quiet track should get lifted, gain={quiet_gain}"
        );
        assert!(
            loud_gain < quiet_gain,
            "loud track gain {} should be below quiet track gain {}",
            loud_gain,
            quiet_gain
        );
        // The quiet track is normalized toward the adaptive target instead of staying tiny.
        assert!(
            quiet_frame.level > 0.55,
            "quiet track normalized level={}",
            quiet_frame.level
        );
        assert!(loud_frame.level > quiet_frame.level);
    }

    #[test]
    fn transient_and_breath_envelopes_follow_real_audio() {
        let sr = CAPTURE_SAMPLE_RATE;
        let mut a = AudioAnalyzer::new(sr);
        a.push_silence(4096);
        let idle = a.analyze();
        assert_eq!(idle.transient, 0.0);
        assert_eq!(idle.breath, 0.0);
        // Sudden loud onset -> transient spikes immediately.
        let pcm = sine_pcm(120.0, 0.8, 0.2, sr);
        a.push_interleaved_i16(&pcm, 2);
        let onset = a.analyze();
        assert!(onset.transient > 0.3, "onset transient={}", onset.transient);
        assert!(onset.breath > 0.0 && onset.breath < onset.level);
        // Feed steady frames (same loudness) and publish ~1.2 s: transient decays, breath rises
        // slowly toward the sustained bass/RMS target.
        let steady = sine_pcm(120.0, 0.8, 1.2, sr);
        let chunk = (sr / 30) as usize * 2;
        let mut max_breath = onset.breath;
        let mut last = onset;
        for part in steady.chunks(chunk) {
            a.push_interleaved_i16(part, 2);
            last = a.analyze();
            max_breath = max_breath.max(last.breath);
        }
        assert!(
            last.transient < 0.05,
            "steady tone transient should decay, got {}",
            last.transient
        );
        assert!(
            max_breath > onset.breath + 0.2,
            "breath should swell slowly over ~1 s: onset={} max={}",
            onset.breath,
            max_breath
        );
        assert!(
            max_breath > 0.45,
            "sustained bass should breathe: {max_breath}"
        );
    }

    #[test]
    fn analyzer_decays_to_idle_after_audio_stops() {
        let sr = CAPTURE_SAMPLE_RATE;
        let mut a = AudioAnalyzer::new(sr);
        let mut pcm = Vec::new();
        for i in 0..(sr as usize * 3 / 10) {
            let t = i as f32 / sr as f32;
            let s = 0.30 * (2.0 * PI * 60.0 * t).sin()
                + 0.22 * (2.0 * PI * 120.0 * t).sin()
                + 0.18 * (2.0 * PI * 190.0 * t).sin()
                + 0.18 * (2.0 * PI * 440.0 * t).sin();
            pcm.push((s * 32767.0) as i16);
            pcm.push((s * 32767.0) as i16);
        }
        a.push_interleaved_i16(&pcm, 2);
        let loud = a.analyze();
        assert!(
            loud.level > 0.5 && loud.bass > 0.2,
            "loud={} bass={}",
            loud.level,
            loud.bass
        );
        for _ in 0..70 {
            a.push_silence(((sr / 30) as usize).min(RING_SIZE));
            let _ = a.analyze();
        }
        let frame = a.analyze();
        assert!(
            frame.level < 0.01,
            "level should decay, got {}",
            frame.level
        );
        assert!(frame.bass < 0.01);
        assert!(
            frame.wave.iter().all(|v| v.abs() < 0.05)
                && frame.wave_left.iter().all(|v| v.abs() < 0.05)
                && frame.wave_right.iter().all(|v| v.abs() < 0.05),
            "wave={:?} left={:?} right={:?}",
            frame.wave,
            frame.wave_left,
            frame.wave_right
        );
        assert!(frame.bands.iter().all(|v| *v < 0.05));
        // Breath and balance release more slowly, but must still reach exact idle.
        for _ in 0..200 {
            a.push_silence(((sr / 30) as usize).min(RING_SIZE));
            let _ = a.analyze();
        }
        let idle = a.analyze();
        assert!(idle.level < 0.001 && idle.bass < 0.001, "idle={idle:?}");
        assert!(idle.breath < 0.01, "breath should decay: {}", idle.breath);
        assert_eq!(idle.balance, 0.0);
    }

    #[test]
    fn visual_frame_blend_attacks_fast_and_releases_slowly() {
        let mut state = VisualFrame::default();
        let target = VisualFrame {
            level: 1.0,
            bass: 0.8,
            breath: 1.0,
            transient: 1.0,
            balance: 0.5,
            bands: [0.6; SPECTRUM_BANDS],
            wave: [0.5; WAVE_POINTS],
            wave_left: [0.4; WAVE_POINTS],
            wave_right: [-0.4; WAVE_POINTS],
        };
        state.blend(&target, 0.033);
        assert!(state.level > 0.4, "fast attack: {}", state.level);
        // Breath uses a much slower attack than level (calm inhale).
        assert!(
            state.breath > 0.05 && state.breath < state.level * 0.6,
            "breath attack should be slower than level: breath={} level={}",
            state.breath,
            state.level
        );
        // Transient attacks fastest.
        assert!(
            state.transient > state.level,
            "transient should lead: {}",
            state.transient
        );
        let attack_level = state.level;
        let attack_breath = state.breath;
        let attack_transient = state.transient;
        let zero = VisualFrame::default();
        state.blend(&zero, 0.033);
        let released_level = (attack_level - state.level) / attack_level;
        let released_breath = (attack_breath - state.breath) / attack_breath;
        let released_transient = (attack_transient - state.transient) / attack_transient;
        assert!(
            released_level > 0.0 && released_level < 0.5,
            "slow release: {released_level}"
        );
        assert!(
            released_breath < released_level,
            "breath must release slower than level: breath={released_breath} level={released_level}"
        );
        assert!(
            released_transient > released_level,
            "transient must decay faster than level: transient={released_transient} level={released_level}"
        );
        for _ in 0..200 {
            state.blend(&zero, 0.033);
        }
        assert!(
            state.is_silent(),
            "eventually returns to exact idle: {state:?}"
        );
        // Zero dt or NaN dt must not change anything.
        let before = state;
        state.blend(&target, 0.0);
        state.blend(&target, f32::NAN);
        assert_eq!(state, before);
    }

    #[test]
    fn all_styles_bend_downward_clamped_and_flat_when_idle() {
        let frame = rich_frame();
        for (w, h) in [(264.0f32, 60.0f32), (424.0, 202.0)] {
            let (_, base, _, _) = contour_geometry(w, h);
            let flat = island_flat_silhouette(w, h);
            let flat_edge = island_flat_edge(w, h);
            for style in VisualizerStyle::ALL {
                // Idle/silent and paused frames are the exact flat capsule.
                assert_eq!(
                    island_silhouette(style, w, h, &VisualFrame::default(), true),
                    flat,
                    "{style:?} silent"
                );
                assert_eq!(island_silhouette(style, w, h, &frame, false), flat);
                let sil = island_silhouette(style, w, h, &frame, true);
                assert_ne!(sil, flat, "{style:?} {w}x{h} must bend the bottom edge");
                // Every bottom point bends downward only, within the 24 px margin (max 20 px).
                let pts = bottom_points(&sil, w, h);
                // The last emitted point sits exactly on the left corner arc (x == radius)
                // and is filtered out by the straight-span helper.
                assert_eq!(pts.len(), STEPS - 1);
                let mut max_bend = 0.0f32;
                for (_, y) in &pts {
                    let bend = y - base;
                    assert!(
                        bend >= -0.01 && bend <= WAVE_BEND_MAX + 0.01,
                        "{style:?} bend {bend} outside 0..={WAVE_BEND_MAX} at {w}x{h}"
                    );
                    assert!(
                        *y <= h - WAVE_MARGIN + WAVE_BEND_MAX + 0.01 && *y < h - 1.0,
                        "{style:?} y {y} leaves the wave band in height {h}"
                    );
                    max_bend = max_bend.max(bend);
                }
                assert!(
                    max_bend > 8.0,
                    "{style:?} {w}x{h} should visibly bend (20 px range), max={max_bend}"
                );
                // The accent contour shares the exact same bottom points as the silhouette.
                let edge = island_edge(style, w, h, &frame, true);
                let edge_pts = bottom_points(&edge, w, h);
                assert_eq!(edge_pts, pts, "{style:?} edge must match silhouette");
                assert_ne!(edge, flat_edge);
            }
        }
    }

    #[test]
    fn stereo_style_uses_left_right_channels_and_pan() {
        let w = 264.0f32;
        let h = 60.0f32;
        let mut base = VisualFrame::default();
        base.level = 1.0;
        // Left channel positive half, right channel negative half -> left half bulges more.
        let mut frame = base;
        frame.wave_left = [0.8; WAVE_POINTS];
        frame.wave_right = [-0.8; WAVE_POINTS];
        let bend = bend_of(VisualizerStyle::Stereo, &frame, w, h);
        let left_half: f32 = bend[..bend.len() / 2].iter().sum();
        let right_half: f32 = bend[bend.len() / 2..].iter().sum();
        assert!(
            left_half > right_half * 1.6,
            "left={left_half} right={right_half}"
        );
        // Swapping channel content swaps the left/right contour.
        let mut swapped = frame;
        swapped.wave_left = frame.wave_right;
        swapped.wave_right = frame.wave_left;
        let swapped_bend = bend_of(VisualizerStyle::Stereo, &swapped, w, h);
        let swapped_left: f32 = swapped_bend[..bend.len() / 2].iter().sum();
        let swapped_right: f32 = swapped_bend[bend.len() / 2..].iter().sum();
        assert!(swapped_left < swapped_right * 0.7);

        // Pan balance attenuates the quieter side even with identical channel waveforms.
        let mut centred = base;
        centred.wave_left = [0.4; WAVE_POINTS];
        centred.wave_right = [0.4; WAVE_POINTS];
        let centred_bend = bend_of(VisualizerStyle::Stereo, &centred, w, h);
        let centred_left: f32 = centred_bend[..bend.len() / 2].iter().sum();
        // Identical channels give a contour symmetric about the centre (u on the left half
        // mirrors u on the right half).
        for i in 0..centred_bend.len() / 2 {
            let mirror = centred_bend[centred_bend.len() - 1 - i];
            assert!(
                (centred_bend[i] - mirror).abs() < 1e-3,
                "identical channels should mirror: i={i} left={} right={mirror}",
                centred_bend[i]
            );
        }
        let mut right_heavy = centred;
        right_heavy.balance = 0.9;
        let panned = bend_of(VisualizerStyle::Stereo, &right_heavy, w, h);
        let panned_left: f32 = panned[..bend.len() / 2].iter().sum();
        let panned_right: f32 = panned[bend.len() / 2..].iter().sum();
        assert!(
            panned_left < centred_left * 0.75 && panned_right > panned_left * 2.0,
            "pan should attenuate the left half: centred={centred_left} panned_left={panned_left} panned_right={panned_right}"
        );

        // Mono (identical channels) produces symmetric halves, decorrelated channels do not.
        let mut mono = base;
        mono.wave_left = [0.6; WAVE_POINTS];
        mono.wave_right = [0.6; WAVE_POINTS];
        let mono_bend = bend_of(VisualizerStyle::Stereo, &mono, w, h);
        for i in 0..mono_bend.len() / 2 {
            let mirror = mono_bend[mono_bend.len() - 1 - i];
            assert!((mono_bend[i] - mirror).abs() < 1e-3);
        }
        assert_ne!(
            island_silhouette(VisualizerStyle::Stereo, w, h, &frame, true),
            island_silhouette(VisualizerStyle::Stereo, w, h, &mono, true)
        );
    }

    #[test]
    fn mountain_style_builds_jagged_spectral_peaks() {
        let w = 264.0f32;
        let h = 60.0f32;
        // Rich broadband frame: many bands lit -> many peaks with valleys between them.
        let frame = rich_frame();
        let bend = bend_of(VisualizerStyle::Mountain, &frame, w, h);
        assert!(
            local_maxima(&bend) >= 6,
            "mountain should be jagged with many peaks: {bend:?}"
        );
        // A single lit band forms one dominant peak near its centre and a deep valley beside it.
        let mut single = VisualFrame::default();
        single.level = 1.0;
        single.bass = 0.2;
        single.bands = [0.03; SPECTRUM_BANDS];
        let target_band = 6usize;
        single.bands[target_band] = 0.6;
        let sil = island_silhouette(VisualizerStyle::Mountain, w, h, &single, true);
        let pts = bottom_points(&sil, w, h);
        let (_, base, radius, span) = contour_geometry(w, h);
        let (peak_x, peak_bend) = pts
            .iter()
            .max_by(|a, b| (a.1 - base).partial_cmp(&(b.1 - base)).unwrap())
            .map(|(x, y)| (*x, *y - base))
            .unwrap();
        // Horizontal fraction s maps to x = radius + span * s (s = 0 left, 1 right).
        let expected_x = radius + span * ((target_band as f32 + 0.5) / SPECTRUM_BANDS as f32);
        assert!(
            (peak_x - expected_x).abs() < 12.0,
            "peak at x={peak_x}, expected near {expected_x}"
        );
        assert!(peak_bend > 1.2, "peak bend={peak_bend}");
        // Valley between the lit band and its silent neighbour is much lower than the peak.
        let valley_x = radius + span * ((target_band + 1) as f32 / SPECTRUM_BANDS as f32);
        let valley = pts
            .iter()
            .min_by(|a, b| {
                (a.0 - valley_x)
                    .abs()
                    .partial_cmp(&(b.0 - valley_x).abs())
                    .unwrap()
            })
            .unwrap();
        assert!(
            valley.1 - base < peak_bend * 0.45,
            "valley bend={} should be much lower than peak {peak_bend}",
            valley.1 - base
        );
        // Bass energy and transients boost the ridge, so the same bands react stronger.
        let mut boosted = single;
        boosted.bass = 0.95;
        boosted.transient = 0.9;
        let peak_of = |frame: &VisualFrame| {
            bend_of(VisualizerStyle::Mountain, frame, w, h)
                .into_iter()
                .fold(0.0f32, f32::max)
        };
        assert!(
            peak_of(&boosted) > peak_of(&single) * 1.05,
            "bass/transient should boost the ridge: {} vs {}",
            peak_of(&boosted),
            peak_of(&single)
        );
        // A low-only spectrum peaks on the left side; a high-only spectrum peaks on the right.
        let mut low = VisualFrame::default();
        low.level = 1.0;
        low.bands[4] = 1.0;
        let mut high = VisualFrame::default();
        high.level = 1.0;
        high.bands[19] = 1.0;
        let low_bend = bend_of(VisualizerStyle::Mountain, &low, w, h);
        let high_bend = bend_of(VisualizerStyle::Mountain, &high, w, h);
        let half = low_bend.len() / 2;
        let argmax = |v: &[f32]| {
            v.iter()
                .enumerate()
                .max_by(|a, b| a.1.partial_cmp(b.1).unwrap())
                .map(|(i, _)| i)
                .unwrap()
        };
        assert!(
            argmax(&low_bend) < half,
            "low band peak should be on the left half, index {}",
            argmax(&low_bend)
        );
        assert!(
            argmax(&high_bend) >= half,
            "high band peak should be on the right half, index {}",
            argmax(&high_bend)
        );
        assert!(low_bend[argmax(&low_bend)] > 1.5 && high_bend[argmax(&high_bend)] > 1.5);
    }

    fn liquid_band_fraction(b: usize) -> f32 {
        LIQUID_INSET + (1.0 - 2.0 * LIQUID_INSET) * b as f32 / (SPECTRUM_BANDS - 1) as f32
    }

    fn bend_argmax(values: &[f32]) -> usize {
        values
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap())
            .map(|(i, _)| i)
            .unwrap()
    }

    fn horizontal_fraction(index: usize, len: usize) -> f32 {
        (index as f32 + 0.5) / len as f32
    }

    #[test]
    fn liquid_style_is_a_smooth_ferrofluid_equalizer_low_left_high_right() {
        let w = 264.0f32;
        let h = 60.0f32;

        // ---- Geometry from a single active band: one smooth rounded spike at that band's
        // log-frequency position, shallow liquid valleys beside it, no jagged bar comb. ----
        let mut single = VisualFrame::default();
        single.level = 1.0;
        single.bass = 0.3;
        single.bands = [0.0; SPECTRUM_BANDS];
        let target_band = 5usize;
        single.bands[target_band] = 0.85;
        let bend = bend_of(VisualizerStyle::Liquid, &single, w, h);
        assert_eq!(bend.len(), STEPS - 1);
        let peak_index = bend_argmax(&bend);
        let peak = bend[peak_index];
        let significant_peaks = (1..bend.len() - 1)
            .filter(|&i| bend[i] > bend[i - 1] && bend[i] >= bend[i + 1] && bend[i] > peak * 0.25)
            .count();
        assert_eq!(
            significant_peaks, 1,
            "one band should form one spike: {bend:?}"
        );
        let expected = liquid_band_fraction(target_band);
        let actual = horizontal_fraction(peak_index, bend.len());
        assert!(
            (actual - expected).abs() < 0.05,
            "spike at {actual} should sit at band {target_band} position {expected}"
        );
        assert!(peak > 5.0, "single-band spike should be visible: {peak}px");
        // Gaussian lobe is smooth: adjacent samples change gradually, no step/bar edges.
        let mut max_step = 0.0f32;
        let mut max_curvature = 0.0f32;
        for i in 1..bend.len() {
            max_step = max_step.max((bend[i] - bend[i - 1]).abs());
        }
        for i in 1..bend.len() - 1 {
            max_curvature = max_curvature.max((bend[i - 1] - 2.0 * bend[i] + bend[i + 1]).abs());
        }
        assert!(
            max_step < peak * 0.35,
            "liquid contour must not jump like separate bars: step={max_step} peak={peak}"
        );
        assert!(
            max_curvature < peak * 0.25,
            "liquid contour should be rounded/smooth: curvature={max_curvature} peak={peak}"
        );

        // ---- A quiet/distant frequency band lights the left or right side independently. ----
        let mut low_only = VisualFrame::default();
        low_only.level = 0.9;
        low_only.bands[2] = 0.9;
        let mut high_only = VisualFrame::default();
        high_only.level = 0.9;
        high_only.bands[20] = 0.9;
        let low_bend = bend_of(VisualizerStyle::Liquid, &low_only, w, h);
        let high_bend = bend_of(VisualizerStyle::Liquid, &high_only, w, h);
        let half = low_bend.len() / 2;
        assert!(
            bend_argmax(&low_bend) < half / 2,
            "low band spike must be on the left"
        );
        assert!(
            bend_argmax(&high_bend) > low_bend.len() - half / 2,
            "high band spike must be on the right"
        );
        assert!(low_bend[half..].iter().sum::<f32>() < low_bend[..half].iter().sum::<f32>() * 0.5);
        assert!(
            high_bend[..half].iter().sum::<f32>() < high_bend[half..].iter().sum::<f32>() * 0.5
        );

        // ---- Real synthetic PCM through the actual analyzer + UI blend: a 75 Hz tone forms
        // a spike on the left, a 6 kHz tone forms a spike on the right, and increasing tones
        // march monotonically from left to right. This is the reference "edge as equalizer". ----
        let sr = CAPTURE_SAMPLE_RATE;
        let analyze_tone = |freq: f32| {
            let pcm = sine_pcm(freq, 0.62, 0.8, sr);
            let frame = blended_frame(sr, &pcm, 12);
            assert!(frame.level > 0.4, "{freq}Hz level={}", frame.level);
            let dom = dominant_band(&frame);
            let bend = bend_of(VisualizerStyle::Liquid, &frame, w, h);
            (dom, bend, frame)
        };
        let (low_dom, low_pcm_bend, low_frame) = analyze_tone(75.0);
        let (high_dom, high_pcm_bend, high_frame) = analyze_tone(6_000.0);
        assert!(low_dom <= 4, "75 Hz should be a bass band, got {low_dom}");
        assert!(
            high_dom >= 18,
            "6 kHz should be a treble band, got {high_dom}"
        );
        let low_peak_index = bend_argmax(&low_pcm_bend);
        let high_peak_index = bend_argmax(&high_pcm_bend);
        let low_peak_s = horizontal_fraction(low_peak_index, low_pcm_bend.len());
        let high_peak_s = horizontal_fraction(high_peak_index, high_pcm_bend.len());
        let fmt_bend = |values: &[f32]| {
            values
                .iter()
                .map(|v| format!("{v:.1}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        eprintln!(
            "liquid_real_pcm_75hz: dom_band={low_dom} peak_s={low_peak_s:.3} left_sum={:.2} right_sum={:.2} profile_px=[{}]",
            low_pcm_bend[..low_pcm_bend.len() / 2].iter().sum::<f32>(),
            low_pcm_bend[low_pcm_bend.len() / 2..].iter().sum::<f32>(),
            fmt_bend(&low_pcm_bend)
        );
        eprintln!(
            "liquid_real_pcm_6khz: dom_band={high_dom} peak_s={high_peak_s:.3} left_sum={:.2} right_sum={:.2} profile_px=[{}]",
            high_pcm_bend[..high_pcm_bend.len() / 2].iter().sum::<f32>(),
            high_pcm_bend[high_pcm_bend.len() / 2..].iter().sum::<f32>(),
            fmt_bend(&high_pcm_bend)
        );
        assert!(
            low_peak_s < 0.28,
            "75 Hz real PCM spike must be on the left (s={low_peak_s}, dom={low_dom}, bands={:?})",
            low_frame.bands
        );
        assert!(
            high_peak_s > 0.72,
            "6 kHz real PCM spike must be on the right (s={high_peak_s}, dom={high_dom}, bands={:?})",
            high_frame.bands
        );
        assert!(
            (low_peak_s - liquid_band_fraction(low_dom)).abs() < 0.08,
            "75 Hz spike s={low_peak_s} should follow dominant band {low_dom} at {}",
            liquid_band_fraction(low_dom)
        );
        assert!(
            (high_peak_s - liquid_band_fraction(high_dom)).abs() < 0.08,
            "6 kHz spike s={high_peak_s} should follow dominant band {high_dom} at {}",
            liquid_band_fraction(high_dom)
        );
        assert!(
            low_pcm_bend[..low_pcm_bend.len() / 2].iter().sum::<f32>()
                > low_pcm_bend[low_pcm_bend.len() / 2..].iter().sum::<f32>() * 1.8,
            "75 Hz must dominate the left half of the bottom edge"
        );
        assert!(
            high_pcm_bend[high_pcm_bend.len() / 2..].iter().sum::<f32>()
                > high_pcm_bend[..high_pcm_bend.len() / 2].iter().sum::<f32>() * 1.8,
            "6 kHz must dominate the right half of the bottom edge"
        );
        // Broad PCM range marches monotonically left -> right.
        let mut last_peak = 0usize;
        for freq in [70.0f32, 180.0, 520.0, 1_400.0, 4_000.0, 7_500.0] {
            let (_, bend, _) = analyze_tone(freq);
            let peak_index = bend_argmax(&bend);
            let peak = bend[peak_index];
            assert!(
                peak > 4.0,
                "{freq} Hz tone should form a clearly visible spike, got {peak}px"
            );
            assert!(
                peak_index > last_peak,
                "{freq} Hz spike index {peak_index} should be right of previous {last_peak}"
            );
            last_peak = peak_index;
        }

        // ---- Sensitivity: master scales the whole edge; Bass left / Treble right multipliers
        // act on the matching side of the liquid spectrum. ----
        let normal = VisualizerSensitivity::default();
        let bass_boost = VisualizerSensitivity::new(1.0, [2.6, 1.0, 1.0, 1.0, 1.0]);
        let treble_boost = VisualizerSensitivity::new(1.0, [1.0, 1.0, 1.0, 1.0, 2.8]);
        let master_low = VisualizerSensitivity::new(0.35, [1.0; 5]);
        let master_high = VisualizerSensitivity::new(1.8, [1.0; 5]);
        let mix_pcm = music_pcm(0.30, 1.2, sr);
        let mix_normal = blended_frame_with_sensitivity(sr, &mix_pcm, normal, 12);
        let mix_bass = blended_frame_with_sensitivity(sr, &mix_pcm, bass_boost, 12);
        let mix_treble = blended_frame_with_sensitivity(sr, &mix_pcm, treble_boost, 12);
        let third_sums = |frame: &VisualFrame| {
            let bend = bend_of(VisualizerStyle::Liquid, frame, w, h);
            let n = bend.len();
            let third = n / 3;
            (
                bend[..third].iter().sum::<f32>(),
                bend[third..n - third].iter().sum::<f32>(),
                bend[n - third..].iter().sum::<f32>(),
            )
        };
        let (n_l, _, n_r) = third_sums(&mix_normal);
        let (b_l, _, b_r) = third_sums(&mix_bass);
        let (t_l, _, t_r) = third_sums(&mix_treble);
        eprintln!(
            "liquid_sensitivity_third_sums_px: normal=({n_l:.2},{n_r:.2}) bass_boost=({b_l:.2},{b_r:.2}) treble_boost=({t_l:.2},{t_r:.2})"
        );
        assert!(
            b_l > n_l + 0.8 && b_l > b_r * 1.15,
            "Bass sensitivity must deepen the left liquid spikes: normal_left={n_l} bass_left={b_l} bass_right={b_r}"
        );
        assert!(
            t_r > n_r + 10.0 && t_l >= n_l - 1.0,
            "Treble sensitivity must deepen only the right liquid spikes: normal_right={n_r} treble_right={t_r} normal_left={n_l} treble_left={t_l}"
        );
        assert!(
            t_r / t_l > n_r / n_l + 0.02,
            "Treble sensitivity must bias the liquid spectrum to the right: normal={n_l}/{n_r} treble={t_l}/{t_r}"
        );
        let (_, _, mix_high) = third_sums(&blended_frame_with_sensitivity(
            sr,
            &mix_pcm,
            master_high,
            12,
        ));
        let (_, _, mix_low) = third_sums(&blended_frame_with_sensitivity(
            sr, &mix_pcm, master_low, 12,
        ));
        assert!(
            mix_high > mix_low + 2.0,
            "Master sensitivity must scale the whole liquid edge: low={mix_low} high={mix_high}"
        );

        // ---- Per-frame variation + smooth attack/release to exact flat. ----
        let mut analyzer = AudioAnalyzer::new(sr);
        let chunk = (sr / 30) as usize * 2;
        let mut state = VisualFrame::default();
        let mut paths = Vec::new();
        let mut bends = Vec::new();
        for part in mix_pcm.chunks(chunk) {
            analyzer.push_interleaved_i16(part, 2);
            let raw = analyzer.analyze();
            state.blend(&raw, 0.033);
            paths.push(island_silhouette(
                VisualizerStyle::Liquid,
                w,
                h,
                &state,
                true,
            ));
            bends.push(bend_of(VisualizerStyle::Liquid, &state, w, h));
        }
        let unique = paths.iter().collect::<std::collections::HashSet<_>>().len();
        assert!(
            unique > paths.len() / 2,
            "liquid edge should update every frame: unique={unique}/{}",
            paths.len()
        );
        let mut max_delta = 0.0f32;
        for pair in bends.windows(2) {
            for (a, b) in pair[0].iter().zip(pair[1].iter()) {
                max_delta = max_delta.max((a - b).abs());
            }
        }
        assert!(
            max_delta > 1.0,
            "liquid spikes should visibly move frame to frame: {max_delta}px"
        );
        let held = bends.last().unwrap();
        let before = held.iter().copied().fold(0.0f32, f32::max);
        state.blend(&VisualFrame::default(), 0.033);
        let first_release = bend_of(VisualizerStyle::Liquid, &state, w, h)
            .into_iter()
            .fold(0.0f32, f32::max);
        assert!(
            first_release < before && first_release > 0.0,
            "release must ease down smoothly: before={before} after={first_release}"
        );
        for _ in 0..220 {
            state.blend(&VisualFrame::default(), 0.033);
        }
        assert_eq!(
            island_silhouette(VisualizerStyle::Liquid, w, h, &state, true),
            island_flat_silhouette(w, h),
            "silence must return the liquid edge to exact flat idle"
        );
    }

    #[test]
    fn mirror_style_is_symmetric_about_the_bottom_centre() {
        let w = 264.0f32;
        let h = 60.0f32;
        let mut frame = VisualFrame::default();
        frame.level = 0.9;
        frame.bass = 0.4;
        for i in 0..WAVE_POINTS {
            frame.wave[i] = ((i * 37 % 19) as f32 / 9.0 - 1.0).clamp(-1.0, 1.0);
            frame.wave_left[i] = 0.9;
            frame.wave_right[i] = -0.9;
        }
        let bend = bend_of(VisualizerStyle::Mirror, &frame, w, h);
        assert_eq!(bend.len(), STEPS - 1);
        for i in 0..bend.len() / 2 {
            let mirrored = bend[bend.len() - 1 - i];
            assert!(
                (bend[i] - mirrored).abs() < 1e-3,
                "mirror must be symmetric: i={i} left={} right={mirrored}",
                bend[i]
            );
        }
        assert!(bend.iter().copied().fold(0.0f32, f32::max) > 1.0);
        // Mirror differs from Stereo when the channels are asymmetric.
        assert_ne!(
            island_silhouette(VisualizerStyle::Mirror, w, h, &frame, true),
            island_silhouette(VisualizerStyle::Stereo, w, h, &frame, true)
        );
        // Bass modulates the mirrored amplitude.
        let mut deeper = frame;
        deeper.bass = 1.0;
        let deeper_bend = bend_of(VisualizerStyle::Mirror, &deeper, w, h);
        assert!(deeper_bend.iter().sum::<f32>() > bend.iter().sum::<f32>() * 1.05);
    }

    #[test]
    fn wave_style_flows_with_bass_loudness_and_spectrum() {
        let w = 264.0f32;
        let h = 60.0f32;
        let mut frame = rich_frame();
        frame.wave_left = [0.0; WAVE_POINTS];
        frame.wave_right = [0.0; WAVE_POINTS];
        let wave_a = bend_of(VisualizerStyle::Wave, &frame, w, h);
        assert!(wave_a.iter().copied().fold(0.0f32, f32::max) > 1.0);

        let mut louder = frame;
        louder.level = 0.45;
        let wave_quieter = bend_of(VisualizerStyle::Wave, &louder, w, h);
        assert!(
            wave_a.iter().sum::<f32>() > wave_quieter.iter().sum::<f32>() * 1.3,
            "loudness must scale the wave"
        );

        let mut bassy = frame;
        bassy.bass = 0.0;
        let wave_no_bass = bend_of(VisualizerStyle::Wave, &bassy, w, h);
        // Bass shifts the horizontal flow (warp) and scales the amplitude.
        let max_shift = wave_a
            .iter()
            .zip(wave_no_bass.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(max_shift > 0.2, "bass should change the wave: {max_shift}");

        // Spectral balance tilts the left/right envelope: lows-left vs highs-left differ.
        let mut low_left = frame;
        low_left.bass = 0.0;
        low_left.bands = [0.02; SPECTRUM_BANDS];
        for b in 0..8 {
            low_left.bands[b] = 0.95;
        }
        let mut low_right = low_left;
        low_right.bands = [0.02; SPECTRUM_BANDS];
        for b in 16..SPECTRUM_BANDS {
            low_right.bands[b] = 0.95;
        }
        let left_tilt = bend_of(VisualizerStyle::Wave, &low_left, w, h);
        let right_tilt = bend_of(VisualizerStyle::Wave, &low_right, w, h);
        assert_ne!(left_tilt, right_tilt);
        let half = left_tilt.len() / 2;
        let lt_l: f32 = left_tilt[..half].iter().sum();
        let lt_r: f32 = left_tilt[half..].iter().sum();
        let rt_l: f32 = right_tilt[..half].iter().sum();
        let rt_r: f32 = right_tilt[half..].iter().sum();
        assert!(
            lt_l / lt_r > rt_l / rt_r,
            "low bands should tilt left: {lt_l}/{lt_r} vs {rt_l}/{rt_r}"
        );

        // Smooth interpolation: waveform is sampled smoothly (not a linear mirrored copy).
        assert_ne!(
            island_silhouette(VisualizerStyle::Wave, w, h, &frame, true),
            island_silhouette(VisualizerStyle::Mirror, w, h, &frame, true)
        );
    }

    #[test]
    fn breathe_style_is_a_single_slow_bulge() {
        let w = 264.0f32;
        let h = 60.0f32;
        let mut frame = VisualFrame::default();
        frame.level = 0.9;
        frame.bass = 0.85;
        frame.breath = 0.9;
        // Rich oscilloscope content must not add ripples: Breathe is one calm bulge.
        frame.wave = [0.9; WAVE_POINTS];
        for i in 0..WAVE_POINTS {
            frame.wave[i] = if i % 2 == 0 { 0.9 } else { -0.9 };
        }
        let bend = bend_of(VisualizerStyle::Breathe, &frame, w, h);
        assert_eq!(
            local_maxima(&bend),
            1,
            "breathe should have one bulge: {bend:?}"
        );
        let mid = bend[bend.len() / 2];
        let quarter = bend[bend.len() / 4];
        assert!(mid > quarter * 1.5, "mid={mid} quarter={quarter}");
        assert!(bend[0] < quarter * 0.35 && bend[bend.len() - 1] < quarter * 0.35);
        assert!(mid > 2.0);

        // Breath envelope controls the bulge: same loudness/bass without breath is much smaller.
        let mut no_breath = frame;
        no_breath.breath = 0.0;
        let calm = bend_at_center(VisualizerStyle::Breathe, &no_breath, w);
        assert!(
            mid > calm * 1.8,
            "slow breath envelope should dominate the bulge: mid={mid} calm={calm}"
        );
        // The oscilloscope content does not change Breathe (only envelopes do).
        let mut different_wave = frame;
        different_wave.wave = [0.0; WAVE_POINTS];
        assert_eq!(
            bend,
            bend_of(VisualizerStyle::Breathe, &different_wave, w, h)
        );

        // Slow attack/release is visible through the frame blend too.
        let mut state = VisualFrame::default();
        let target = VisualFrame {
            breath: 1.0,
            level: 1.0,
            bass: 1.0,
            ..VisualFrame::default()
        };
        state.blend(&target, 0.033);
        assert!(state.breath < state.level * 0.6);
        let held = state.breath;
        state.blend(&VisualFrame::default(), 0.033);
        let breath_drop = (held - state.breath) / held;
        assert!(
            breath_drop > 0.0 && breath_drop < 0.1,
            "slow exhale: {breath_drop}"
        );
    }

    #[test]
    fn five_styles_render_distinct_contours_for_the_same_frame() {
        let frame = rich_frame();
        let c = (264.0f32, 60.0f32);
        let e = (424.0f32, 202.0f32);
        for (w, h) in [c, e] {
            let mut paths = Vec::new();
            for style in VisualizerStyle::ALL {
                paths.push((
                    style,
                    island_silhouette(style, w, h, &frame, true),
                    island_edge(style, w, h, &frame, true),
                ));
            }
            for i in 0..paths.len() {
                for j in (i + 1)..paths.len() {
                    assert_ne!(
                        paths[i].1, paths[j].1,
                        "{:?} and {:?} must differ at {w}x{h}",
                        paths[i].0, paths[j].0
                    );
                    assert_ne!(paths[i].2, paths[j].2);
                }
            }
        }
    }

    #[test]
    fn island_visual_props_dispatch_each_style() {
        let frame = rich_frame();
        let c = (264.0f32, 60.0f32);
        let e = (424.0f32, 202.0f32);
        let flat_c = island_flat_silhouette(c.0, c.1);
        let flat_e = island_flat_silhouette(e.0, e.1);
        let flat_ec = island_flat_edge(c.0, c.1);
        let flat_ee = island_flat_edge(e.0, e.1);
        for style in VisualizerStyle::ALL {
            let props = island_visual_props(style, c, e, &frame, true);
            assert_ne!(props.silhouette_compact, flat_c, "{style:?} compact");
            assert_ne!(props.silhouette_expanded, flat_e, "{style:?} expanded");
            assert_ne!(props.edge_compact, flat_ec, "{style:?} compact edge");
            assert_ne!(props.edge_expanded, flat_ee, "{style:?} expanded edge");
            assert_ne!(props.silhouette_compact, props.silhouette_expanded);
            assert_eq!(
                props.silhouette_compact,
                island_silhouette(style, c.0, c.1, &frame, true)
            );
            // Paused: every style collapses to flat idle geometry.
            let paused = island_visual_props(style, c, e, &frame, false);
            assert_eq!(paused.silhouette_compact, flat_c);
            assert_eq!(paused.silhouette_expanded, flat_e);
            assert_eq!(paused.edge_compact, flat_ec);
            assert_eq!(paused.edge_expanded, flat_ee);
            // Silent: flat too (no synthetic animation).
            let silent = island_visual_props(style, c, e, &VisualFrame::default(), true);
            assert_eq!(silent.silhouette_compact, flat_c);
            assert_eq!(silent.silhouette_expanded, flat_e);
        }
        // Legacy codes resolve to the same Wave props as the real Wave style.
        let wave = island_visual_props(VisualizerStyle::Wave, c, e, &frame, true);
        for legacy in ["bars", "pulse", "off"] {
            let migrated =
                island_visual_props(VisualizerStyle::from_code(legacy), c, e, &frame, true);
            assert_eq!(migrated, wave, "legacy {legacy} must render as Wave");
        }
        // Real analyzed stereo PCM drives every style differently.
        let sr = CAPTURE_SAMPLE_RATE;
        let pcm = stereo_pcm((220.0, 0.55, 0.0), (660.0, 0.35, 0.8), 0.6, sr);
        let real = blended_frame(sr, &pcm, 8);
        assert!(real.level > 0.4, "real level={}", real.level);
        let mut rendered = Vec::new();
        for style in VisualizerStyle::ALL {
            let props = island_visual_props(style, c, e, &real, true);
            assert_ne!(props.silhouette_compact, flat_c);
            assert_ne!(props.silhouette_expanded, flat_e);
            rendered.push(props.silhouette_compact);
        }
        for i in 0..rendered.len() {
            for j in (i + 1)..rendered.len() {
                assert_ne!(
                    rendered[i],
                    rendered[j],
                    "real PCM styles {:?} and {:?} must differ",
                    VisualizerStyle::ALL[i],
                    VisualizerStyle::ALL[j]
                );
            }
        }
    }

    #[test]
    fn sensitivity_ranges_map_and_clamp_independently() {
        assert_eq!(
            SENSITIVITY_BAND_CODES,
            ["bass", "low_mid", "mid", "high_mid", "treble"]
        );
        assert_eq!(SENSITIVITY_BAND_RANGES_HZ[0], (20, 120));
        assert_eq!(SENSITIVITY_BAND_RANGES_HZ[4], (4_000, 16_000));
        for (hz, expected) in [
            (40.0, 0),
            (119.0, 0),
            (120.0, 1),
            (399.0, 1),
            (400.0, 2),
            (1_199.0, 2),
            (1_200.0, 3),
            (3_999.0, 3),
            (4_000.0, 4),
            (12_000.0, 4),
        ] {
            assert_eq!(
                VisualizerSensitivity::band_index_for_hz(hz),
                expected,
                "hz={hz}"
            );
        }
        for b in 0..SPECTRUM_BANDS {
            let group = VisualizerSensitivity::spectrum_band_group(b);
            assert!(group < SENSITIVITY_BANDS);
        }
        assert_eq!(VisualizerSensitivity::spectrum_band_group(0), 0);
        assert_eq!(VisualizerSensitivity::spectrum_band_group(23), 4);
        for (idx, code) in SENSITIVITY_BAND_CODES.iter().enumerate() {
            assert_eq!(VisualizerSensitivity::band_index(code), Some(idx));
            assert_eq!(VisualizerSensitivity::band_code(idx), *code);
        }
        assert_eq!(VisualizerSensitivity::band_index("unknown"), None);

        let default = VisualizerSensitivity::default();
        assert_eq!(default.master, 1.0);
        assert_eq!(default.bands, [1.0; 5]);
        assert_eq!(default.group_gain(0), 1.0);
        assert_eq!(default.spectrum_gain(10), 1.0);

        // Master and a band multiply independently; one band leaves the others at master.
        let bias = VisualizerSensitivity::new(1.5, [2.0, 0.5, 1.0, 0.75, 3.0]);
        assert!((bias.group_gain(0) - 3.0).abs() < 1e-6);
        assert!((bias.group_gain(1) - 0.75).abs() < 1e-6);
        assert!((bias.group_gain(4) - 4.5).abs() < 1e-6);
        // Out-of-range and non-finite inputs are healed to 0.2..=3.0 / default.
        let wild = VisualizerSensitivity::new(f32::NAN, [-5.0, 0.01, 99.0, 1.5, f32::INFINITY]);
        assert_eq!(wild.master, SENSITIVITY_DEFAULT);
        assert_eq!(wild.bands, [0.2, 0.2, 3.0, 1.5, 1.0]);
    }

    #[test]
    fn sensitivity_controls_change_real_pcm_frames_and_geometry_per_mode() {
        let sr = CAPTURE_SAMPLE_RATE;
        let default = VisualizerSensitivity::default();
        let bass_boost = VisualizerSensitivity::new(1.0, [2.6, 1.0, 1.0, 1.0, 1.0]);
        let treble_boost = VisualizerSensitivity::new(1.0, [1.0, 1.0, 1.0, 1.0, 2.8]);
        let master_low = VisualizerSensitivity::new(0.35, [1.0; 5]);
        let master_high = VisualizerSensitivity::new(1.8, [1.0; 5]);

        let bass_pcm = music_pcm(0.25, 1.0, sr);
        let bass_default = blended_frame_with_sensitivity(sr, &bass_pcm, default, 12);
        let bass_boosted = blended_frame_with_sensitivity(sr, &bass_pcm, bass_boost, 12);
        let bass_treble = blended_frame_with_sensitivity(sr, &bass_pcm, treble_boost, 12);
        let band_max = |frame: &VisualFrame, group: usize| {
            (0..SPECTRUM_BANDS)
                .filter(|&b| VisualizerSensitivity::spectrum_band_group(b) == group)
                .map(|b| frame.bands[b])
                .fold(0.0f32, f32::max)
        };
        assert!(
            bass_boosted.bass > bass_default.bass + 0.06,
            "bass slider must lift real bass: default={} boosted={}",
            bass_default.bass,
            bass_boosted.bass
        );
        assert!(
            (bass_treble.bass - bass_default.bass).abs() < 0.02,
            "treble slider must not alter bass response: {} vs {}",
            bass_treble.bass,
            bass_default.bass
        );
        // Breathe follows Bass independently of the master slider (cut vs boosted spans clearly).
        let bass_cut = VisualizerSensitivity::new(1.0, [0.3, 1.0, 1.0, 1.0, 1.0]);
        let bass_cut_frame = blended_frame_with_sensitivity(sr, &bass_pcm, bass_cut, 12);
        let breathe_default = bend_at_center(VisualizerStyle::Breathe, &bass_default, 264.0);
        let breathe_cut = bend_at_center(VisualizerStyle::Breathe, &bass_cut_frame, 264.0);
        let breathe_boosted = bend_at_center(VisualizerStyle::Breathe, &bass_boosted, 264.0);
        assert!(
            breathe_boosted > breathe_cut + 2.0 && breathe_default > breathe_cut,
            "Bass sensitivity must modulate Breathe: cut={breathe_cut} default={breathe_default} boosted={breathe_boosted}"
        );
        // Treble sensitivity lifts only the upper frequency range and Mountain/Wave spectral
        // response, leaving Bass-range bands untouched.
        assert!(
            band_max(&bass_boosted, 4) <= band_max(&bass_default, 4) + 0.02,
            "bass slider must leave treble bands unchanged"
        );
        assert!(
            band_max(&bass_treble, 4) > band_max(&bass_default, 4) + 0.05,
            "treble slider must lift real treble bands: default={} boosted={}",
            band_max(&bass_default, 4),
            band_max(&bass_treble, 4)
        );
        assert!(
            (band_max(&bass_treble, 0) - band_max(&bass_default, 0)).abs() < 0.03,
            "treble slider must not lift bass-range bands"
        );
        // Compare the right-hand (treble) quarter of the Mountain ridge: the global maximum
        // is normally the bass peak, while Treble raises only its own frequency-range peaks.
        let mountain_high = |frame: &VisualFrame| {
            let bend = bend_of(VisualizerStyle::Mountain, frame, 264.0, 60.0);
            let start = bend.len() * 3 / 4;
            bend[start..].iter().sum::<f32>()
        };
        let mountain_default = mountain_high(&bass_default);
        let mountain_treble = mountain_high(&bass_treble);
        assert!(
            mountain_treble > mountain_default + 1.0,
            "Treble sensitivity must raise high-side Mountain peaks: default={mountain_default} boosted={mountain_treble}"
        );
        let stereo_default = max_bend_of(VisualizerStyle::Stereo, &bass_default);
        let stereo_boosted = max_bend_of(VisualizerStyle::Stereo, &bass_boosted);
        assert!(
            stereo_boosted > stereo_default + 0.5,
            "Bass sensitivity must modulate Stereo: default={stereo_default} boosted={stereo_boosted}"
        );

        // Master slider scales the overall real-audio response for every mode.
        let music = music_pcm(0.30, 1.2, sr);
        let low = blended_frame_with_sensitivity(sr, &music, master_low, 12);
        let normal = blended_frame_with_sensitivity(sr, &music, default, 12);
        let high = blended_frame_with_sensitivity(sr, &music, master_high, 12);
        assert!(
            low.level < normal.level - 0.15,
            "low={} normal={}",
            low.level,
            normal.level
        );
        // Normal music can already have loudness level near 1.0; the boost side must still
        // raise real spectral/bass response (headroom in the 24 log bands).
        assert!(
            high.bass > normal.bass + 0.03,
            "boost master should raise normal-music bass: high={} normal={}",
            high.bass,
            normal.bass
        );
        for style in VisualizerStyle::ALL {
            let low_bend = max_bend_of(style, &low);
            let normal_bend = max_bend_of(style, &normal);
            let high_bend = max_bend_of(style, &high);
            assert!(
                high_bend > low_bend + 1.5,
                "{style:?}: master sensitivity must scale bend: low={low_bend} normal={normal_bend} high={high_bend}"
            );
        }
    }

    #[test]
    fn normal_music_pcm_bends_visibly_and_changes_every_frame_then_fades_flat() {
        let sr = CAPTURE_SAMPLE_RATE;
        let normal = VisualizerSensitivity::default();
        // Moderate-volume real-style mix: every style must use a clearly visible part of the
        // 20 px range (not sub-pixel/tiny 0.5 px ripples).
        let moderate_pcm = music_pcm(0.28, 1.2, sr);
        let moderate = blended_frame_with_sensitivity(sr, &moderate_pcm, normal, 10);
        assert!(moderate.level > 0.5, "moderate level={}", moderate.level);
        let mut peaks = Vec::new();
        for style in VisualizerStyle::ALL {
            let peak = max_bend_of(style, &moderate);
            peaks.push(peak);
            assert!(
                peak > 7.0,
                "{style:?}: moderate music peak bend {peak} should be clearly visible (>7 px)"
            );
            assert!(peak <= WAVE_BEND_MAX + 0.01);
        }
        eprintln!("visible_peak_bends_px={peaks:?}");

        // Quiet track: adaptive gain + perceptual drive still moves the edge noticeably.
        let quiet_pcm = music_pcm(0.07, 2.0, sr);
        let quiet = blended_frame_with_sensitivity(sr, &quiet_pcm, normal, 12);
        let quiet_peak = max_bend_of(VisualizerStyle::Wave, &quiet);
        assert!(
            quiet_peak > 3.0,
            "quiet track should still be visible (>3 px), got {quiet_peak}"
        );
        eprintln!("quiet_wave_peak_bend_px={quiet_peak:.2}");

        // Consecutive 33 ms analysis snapshots of a real modulated waveform produce different
        // paths with multi-pixel changes (the edge actually animates with audio, live). Use the
        // default Liquid spectral equalizer edge.
        let mut analyzer = AudioAnalyzer::new(sr);
        let mut frames = Vec::new();
        let chunk = (sr / 30) as usize * 2;
        let pcm = music_pcm(0.28, 1.2, sr);
        for part in pcm.chunks(chunk) {
            analyzer.push_interleaved_i16(part, 2);
            frames.push(analyzer.analyze());
        }
        let mut blended = VisualFrame::default();
        let mut paths = Vec::new();
        let mut bends = Vec::new();
        for raw in &frames {
            blended.blend(raw, 0.033);
            let path = island_silhouette(VisualizerStyle::Liquid, 264.0, 60.0, &blended, true);
            bends.push(bend_of(VisualizerStyle::Liquid, &blended, 264.0, 60.0));
            paths.push(path);
        }
        let unique_paths = paths.iter().collect::<std::collections::HashSet<_>>().len();
        assert!(
            unique_paths > frames.len() / 2,
            "live frames should update paths: unique={unique_paths} total={}",
            frames.len()
        );
        let mut max_frame_delta = 0.0f32;
        for pair in bends.windows(2) {
            for (a, b) in pair[0].iter().zip(pair[1].iter()) {
                max_frame_delta = max_frame_delta.max((a - b).abs());
            }
        }
        assert!(
            max_frame_delta > 1.5,
            "consecutive frames should visibly move the edge, max_delta={max_frame_delta} px"
        );
        eprintln!("live_frame_max_delta_px={max_frame_delta:.2} unique_paths={unique_paths}");

        // Pause/silence: smooth release first, then exact flat capsule for all styles.
        let active = moderate;
        let mut releasing = active;
        releasing.blend(&VisualFrame::default(), 0.033);
        let after_one = max_bend_of(VisualizerStyle::Wave, &releasing);
        let before = max_bend_of(VisualizerStyle::Wave, &active);
        assert!(
            after_one < before && after_one > 0.0,
            "first release frame should ease down smoothly: before={before} after={after_one}"
        );
        for _ in 0..220 {
            releasing.blend(&VisualFrame::default(), 0.033);
        }
        for style in VisualizerStyle::ALL {
            assert_eq!(
                island_silhouette(style, 264.0, 60.0, &releasing, true),
                island_flat_silhouette(264.0, 60.0),
                "{style:?} must return to exact flat after silence"
            );
        }
    }
}
