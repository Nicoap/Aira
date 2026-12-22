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
//! reserved 8 px wave margin, in both compact (264x44) and expanded (424x186) layouts.
//!
//! Visualizer methods offered to the user (`VisualizerStyle`):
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

/// All visualizer methods in menu order (Stereo, Mountain, Mirror, Wave, Breathe).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VisualizerStyle {
    Stereo,
    Mountain,
    Mirror,
    Wave,
    Breathe,
}

impl VisualizerStyle {
    pub const ALL: [VisualizerStyle; 5] = [
        VisualizerStyle::Stereo,
        VisualizerStyle::Mountain,
        VisualizerStyle::Mirror,
        VisualizerStyle::Wave,
        VisualizerStyle::Breathe,
    ];

    /// Default style for fresh installs (first entry in the menu).
    pub const DEFAULT: VisualizerStyle = VisualizerStyle::Stereo;

    /// Stable persisted setting value.
    pub fn code(self) -> &'static str {
        match self {
            VisualizerStyle::Stereo => "stereo",
            VisualizerStyle::Mountain => "mountain",
            VisualizerStyle::Mirror => "mirror",
            VisualizerStyle::Wave => "wave",
            VisualizerStyle::Breathe => "breathe",
        }
    }

    /// Parse a persisted setting. Legacy values from the removed Bars / Pulse / Off methods
    /// (`bars`, `spectrum`, `pulse`, `halo`, `ring`, `off`, `none`, `disabled`) migrate to
    /// Wave; empty or unknown values fall back to the default Stereo.
    pub fn from_code(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "stereo" => VisualizerStyle::Stereo,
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
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Current track-adaptive gain (`> 1` lifts quiet tracks, `< 1` gently tames loud ones).
    pub fn adaptive_gain(&self) -> f32 {
        self.gain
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

        let level_raw = (raw_level * gain).clamp(0.0, 1.0);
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
        let tr_target = (onset * 2.4).clamp(0.0, 1.0);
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
                // Track-adaptive gain lifts quiet tracks' bands, clamped to 0..1.
                let raw = (((db + 58.0 + tilt_db) / 52.0) * gain).clamp(0.0, 1.0);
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
        // A pure sub-bass tone lights one band; bass follows the strongest low band.
        let bass_raw = self.bands[..5].iter().copied().fold(0.0f32, f32::max);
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
const MARGIN: f32 = 8.0;
const STEPS: usize = 48;
const KAPPA: f32 = 0.552_284_8;
/// Maximum downward bend of the silhouette waveform at full level (fits the 8 px margin).
pub const WAVE_BEND_MAX: f32 = 6.0;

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
    let bass = clean01(frame.bass);
    let bend = match style {
        VisualizerStyle::Stereo => {
            if level < 0.004 {
                return 0.0;
            }
            let balance = clean_bipolar(frame.balance);
            let (raw, channel) = if s < 0.5 {
                (
                    wave_linear(&frame.wave_left, s * 2.0),
                    (1.0 - 0.80 * balance.max(0.0)).clamp(0.15, 1.0),
                )
            } else {
                (
                    wave_linear(&frame.wave_right, (s - 0.5) * 2.0),
                    (1.0 + 0.80 * balance.min(0.0)).clamp(0.15, 1.0),
                )
            };
            let shape = 0.5 + 0.5 * raw; // 0..1
            WAVE_BEND_MAX * taper * level * channel * (0.20 + 0.80 * shape)
        }
        VisualizerStyle::Mountain => {
            if level < 0.004 {
                return 0.0;
            }
            let h = mountain_height(frame, s);
            WAVE_BEND_MAX * taper.powf(0.72) * level * (0.04 + 0.96 * h)
        }
        VisualizerStyle::Mirror => {
            if level < 0.004 {
                return 0.0;
            }
            let u = (2.0 * s - 1.0).abs();
            let raw = wave_linear(&frame.wave, u);
            let shape = 0.5 + 0.5 * raw;
            WAVE_BEND_MAX * taper * level * (0.72 + 0.28 * bass) * (0.22 + 0.78 * shape)
        }
        VisualizerStyle::Wave => {
            if level < 0.004 {
                return 0.0;
            }
            // Bass shifts the waveform horizontally (flowing shape); low/high spectral balance
            // tilts the amplitude between the left and right halves; loudness and bass set gain.
            let warp = (s + 0.07 * bass * (2.0 * s - 1.0)).clamp(0.0, 1.0);
            let raw = wave_smooth(&frame.wave, warp);
            let shape = 0.5 + 0.5 * raw;
            let low = band_avg(&frame.bands, 0..8);
            let high = band_avg(&frame.bands, 16..SPECTRUM_BANDS);
            let tilt = (0.5 + 0.5 * (low - high)).clamp(0.0, 1.0);
            let env = 0.82 + 0.18 * (tilt * (1.0 - s) + (1.0 - tilt) * s);
            WAVE_BEND_MAX
                * taper.powf(1.10)
                * level
                * (0.68 + 0.32 * bass)
                * env
                * (0.24 + 0.76 * shape)
        }
        VisualizerStyle::Breathe => {
            let breath = clean01(frame.breath);
            if breath < 0.004 && level < 0.004 && bass < 0.004 {
                return 0.0;
            }
            let body = (0.70 * breath + 0.30 * bass).clamp(0.0, 1.0);
            let e = body * (0.70 + 0.30 * level);
            WAVE_BEND_MAX * taper.powf(1.55) * e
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
    let base = (height - MARGIN).max(CORNER + 1.0);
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
    let mut out = String::with_capacity(1400);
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
    let mut out = String::with_capacity(1400);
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
    fn style_codes_round_trip_and_legacy_values_migrate_to_wave() {
        assert_eq!(
            VisualizerStyle::ALL,
            [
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
        assert_eq!(VisualizerStyle::DEFAULT, VisualizerStyle::Stereo);
        assert_eq!(VisualizerStyle::from_code(""), VisualizerStyle::Stereo);
        assert_eq!(
            VisualizerStyle::from_code("unknown"),
            VisualizerStyle::Stereo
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
                island_silhouette(style, 264.0, 44.0, &state, true),
                island_flat_silhouette(264.0, 44.0),
                "silent {style:?} compact must equal the flat idle capsule"
            );
            assert_eq!(
                island_silhouette(style, 424.0, 186.0, &state, true),
                island_flat_silhouette(424.0, 186.0),
                "silent {style:?} expanded must equal the flat idle capsule"
            );
            assert_eq!(
                island_edge(style, 264.0, 44.0, &state, true),
                island_flat_edge(264.0, 44.0)
            );
            assert!(island_silhouette(style, 264.0, 44.0, &state, true).ends_with("Z"));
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
        for (w, h) in [(264.0f32, 44.0f32), (424.0, 186.0)] {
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
                // Every bottom point bends downward only, within the 8 px margin (max 6 px).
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
                        *y <= h - MARGIN + WAVE_BEND_MAX + 0.01 && *y < h - 1.0,
                        "{style:?} y {y} leaves the wave band in height {h}"
                    );
                    max_bend = max_bend.max(bend);
                }
                assert!(
                    max_bend > 1.0,
                    "{style:?} {w}x{h} should visibly bend, max={max_bend}"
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
        let h = 44.0f32;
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
        let h = 44.0f32;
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

    #[test]
    fn mirror_style_is_symmetric_about_the_bottom_centre() {
        let w = 264.0f32;
        let h = 44.0f32;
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
        let h = 44.0f32;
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
        let h = 44.0f32;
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
        let c = (264.0f32, 44.0f32);
        let e = (424.0f32, 186.0f32);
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
        let c = (264.0f32, 44.0f32);
        let e = (424.0f32, 186.0f32);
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
}
