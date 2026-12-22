//! Real-audio visualizer for the Dynamic Island: PCM analysis + host-side geometry.
//!
//! The desktop host's WASAPI process-loopback capture thread feeds interleaved PCM into
//! [`AudioAnalyzer`]; the UI tick blends the snapshots with a fast attack / slow release
//! envelope ([`VisualFrame::blend`]) and turns them into Slint path commands with
//! [`island_wave_silhouette`], [`island_wave_edge`] and [`island_bars_path`].
//!
//! Everything in this module is deterministic, allocation-free per frame and independent of
//! the operating system, so the analyzer and geometry can be unit tested without an audio
//! device.
//!
//! Visualizer methods offered to the user (`VisualizerStyle`):
//! * `wave`  – the island's lower silhouette edge itself follows the live waveform (max 6 px
//!   downward bend into the 8 px margin, flat when paused/silent);
//! * `bars`  – 24 log-spaced spectrum bars hang from the bottom edge into the same margin;
//! * `pulse` – two concentric accent halos around the spinning vinyl swell with overall level
//!   and bass energy;
//! * `off`   – static flat silhouette, no capture thread is started.

use std::f32::consts::PI;

/// Number of log-spaced spectrum bands (bars in `bars` mode).
pub const SPECTRUM_BANDS: usize = 24;
/// Number of waveform points sampled from the latest ~23 ms for the `wave` mode.
pub const WAVE_POINTS: usize = 32;
/// Sample rate requested from the WASAPI process-loopback client (matches the Windows sample).
pub const CAPTURE_SAMPLE_RATE: u32 = 44_100;

/// All visualizer methods in menu order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VisualizerStyle {
    Wave,
    Bars,
    Pulse,
    Off,
}

impl VisualizerStyle {
    pub const ALL: [VisualizerStyle; 4] = [
        VisualizerStyle::Wave,
        VisualizerStyle::Bars,
        VisualizerStyle::Pulse,
        VisualizerStyle::Off,
    ];

    /// Stable persisted setting value.
    pub fn code(self) -> &'static str {
        match self {
            VisualizerStyle::Wave => "wave",
            VisualizerStyle::Bars => "bars",
            VisualizerStyle::Pulse => "pulse",
            VisualizerStyle::Off => "off",
        }
    }

    /// Parse a persisted setting; unknown or empty values fall back to the default `wave`.
    pub fn from_code(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "bars" | "spectrum" => VisualizerStyle::Bars,
            "pulse" | "halo" | "ring" => VisualizerStyle::Pulse,
            "off" | "none" | "disabled" => VisualizerStyle::Off,
            _ => VisualizerStyle::Wave,
        }
    }

    /// Whether this method needs audio capture and per-frame geometry updates.
    pub fn is_reactive(self) -> bool {
        !matches!(self, VisualizerStyle::Off)
    }
}

/// One smoothed analysis frame for the island visualizer. All fields are normalized to `0..=1`
/// except `wave`, which is `-1..=1`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VisualFrame {
    /// Overall loudness envelope (RMS mapped from dBFS).
    pub level: f32,
    /// Low-frequency energy (average of the first spectrum bands) used by the pulse halo.
    pub bass: f32,
    /// Log-spaced spectrum, low -> high.
    pub bands: [f32; SPECTRUM_BANDS],
    /// Latest waveform snapshot, oldest -> newest, normalized to the recent peak.
    pub wave: [f32; WAVE_POINTS],
}

impl Default for VisualFrame {
    fn default() -> Self {
        Self {
            level: 0.0,
            bass: 0.0,
            bands: [0.0; SPECTRUM_BANDS],
            wave: [0.0; WAVE_POINTS],
        }
    }
}

impl VisualFrame {
    /// True when nothing audible has been observed (flat idle island).
    pub fn is_silent(&self) -> bool {
        self.level < 1e-4
            && self.bass < 1e-4
            && self.wave.iter().all(|v| v.abs() < 1e-4)
            && self.bands.iter().all(|v| v.abs() < 1e-4)
    }

    /// Smoothly approach `target` from the current frame: quick attack while the music gets
    /// louder, relaxed release when it drops (mirrors Kotlin's attack/release smoothing but
    /// driven by real PCM instead of the peak meter + synthetic phase).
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

        for b in 0..SPECTRUM_BANDS {
            let t = norm(target.bands[b]);
            let a = if t > self.bands[b] { attack } else { release };
            self.bands[b] += (t - self.bands[b]) * a;
        }
        for (i, w) in self.wave.iter_mut().enumerate() {
            let t = target.wave[i].clamp(-1.0, 1.0);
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

/// Streaming PCM analyzer: downmixes to mono, keeps a ring buffer, computes RMS level,
/// a 1024-point Hann-windowed FFT mapped onto [`SPECTRUM_BANDS`] log bands, and a
/// [`WAVE_POINTS`]-sample oscilloscope snapshot. All scratch memory lives in the struct.
pub struct AudioAnalyzer {
    sample_rate: u32,
    ring: [f32; RING_SIZE],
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
    wave: [f32; WAVE_POINTS],
    wave_env: f32,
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
            wave: [0.0; WAVE_POINTS],
            wave_env: 0.0,
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Clear audio history and smoothed values (e.g. when capture restarts).
    pub fn reset(&mut self) {
        self.ring.fill(0.0);
        self.write = 0;
        self.filled = 0;
        self.bands.fill(0.0);
        self.level = 0.0;
        self.bass = 0.0;
        self.wave.fill(0.0);
        self.wave_env = 0.0;
    }

    /// Push mono samples in `-1..=1`.
    pub fn push_mono(&mut self, samples: &[f32]) {
        for &s in samples {
            let v = if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            self.ring[self.write] = v;
            self.write = (self.write + 1) % RING_SIZE;
            if self.filled < RING_SIZE {
                self.filled += 1;
            }
        }
    }

    /// Downmix interleaved signed 16-bit PCM (the WASAPI process-loopback format) to mono.
    pub fn push_interleaved_i16(&mut self, samples: &[i16], channels: usize) {
        let channels = channels.max(1);
        let frames = samples.len() / channels;
        for f in 0..frames {
            let base = f * channels;
            let mut sum = 0.0f32;
            for c in 0..channels {
                sum += samples[base + c] as f32 / 32768.0;
            }
            let v = (sum / channels as f32).clamp(-1.0, 1.0);
            self.ring[self.write] = v;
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
    /// Updates `level`, `bass`, `bands` (attack/release) and `wave`; returns a copy.
    pub fn analyze(&mut self) -> VisualFrame {
        let avail = self.filled.min(RING_SIZE);

        // ---- RMS loudness over the latest ~46 ms ----
        let n_rms = avail.min(RMS_WINDOW);
        let mut sum_sq = 0.0f32;
        if n_rms > 0 {
            let start = (self.write + RING_SIZE - n_rms) % RING_SIZE;
            for i in 0..n_rms {
                let v = self.ring[(start + i) % RING_SIZE];
                sum_sq += v * v;
            }
        }
        let rms = if n_rms > 0 {
            (sum_sq / n_rms as f32).sqrt()
        } else {
            0.0
        };
        let rms_db = if rms > 1e-5 {
            20.0 * rms.log10()
        } else {
            -120.0
        };
        let level_raw = ((rms_db + 52.0) / 46.0).clamp(0.0, 1.0);
        if level_raw > self.level {
            self.level = self.level * 0.35 + level_raw * 0.65;
        } else {
            self.level = self.level * 0.88 + level_raw * 0.12;
        }
        if self.level < 0.0015 {
            self.level = 0.0;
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
                let db = if amp > 1e-5 {
                    20.0 * amp.log10()
                } else {
                    -120.0
                };
                // Gentle high-frequency tilt compensates for musical spectra falling off with
                // frequency so cymbals and hi-hats still move the right-hand bars.
                let tilt_db = 11.0 * (b as f32 / (SPECTRUM_BANDS - 1) as f32);
                let raw = ((db + 58.0 + tilt_db) / 52.0).clamp(0.0, 1.0);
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

        // ---- Oscilloscope snapshot of the last ~23 ms, peak-normalized with a gate ----
        let wave = if avail == 0 || rms_db < -55.0 {
            [0.0f32; WAVE_POINTS]
        } else {
            let span = avail.min(FFT_SIZE);
            let start = (self.write + RING_SIZE - span) % RING_SIZE;
            let mut peak = 0.0f32;
            for i in 0..span {
                let a = self.ring[(start + i) % RING_SIZE].abs();
                if a > peak {
                    peak = a;
                }
            }
            self.wave_env = peak.max(self.wave_env * 0.88);
            let denom = self.wave_env.max(0.025);
            let gate = ((rms_db + 50.0) / 24.0).clamp(0.0, 1.0);
            let mut out = [0.0f32; WAVE_POINTS];
            for (i, w) in out.iter_mut().enumerate() {
                let pos = if WAVE_POINTS > 1 {
                    i as f32 / (WAVE_POINTS - 1) as f32
                } else {
                    0.0
                };
                let idx = ((pos * (span.saturating_sub(1)) as f32).round() as usize).min(span - 1);
                let s = self.ring[(start + idx) % RING_SIZE];
                *w = ((s / denom) * gate).clamp(-1.0, 1.0);
            }
            out
        };
        self.wave = wave;
        VisualFrame {
            level: self.level,
            bass: self.bass,
            bands: self.bands,
            wave: self.wave,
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
// Geometry for the Slint island window
// ---------------------------------------------------------------------------

const CORNER: f32 = 24.0;
const MARGIN: f32 = 8.0;
const STEPS: usize = 40;
const KAPPA: f32 = 0.552_284_8;
/// Maximum downward bend of the silhouette waveform at full level (fits the 8 px margin).
pub const WAVE_BEND_MAX: f32 = 6.0;
const BASE_X: f32 = 30.0;
const BAR_MAX_HEIGHT: f32 = 6.8;

fn wave_sample_at(frame: &VisualFrame, s: f32) -> f32 {
    let s = s.clamp(0.0, 1.0) * (WAVE_POINTS - 1) as f32;
    let i0 = s.floor() as usize;
    let i1 = (i0 + 1).min(WAVE_POINTS - 1);
    let frac = s - i0 as f32;
    let v = frame.wave[i0] * (1.0 - frac) + frame.wave[i1] * frac;
    if v.is_finite() {
        v.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Downward bend (logical px) at horizontal fraction `s` (0 = left, 1 = right) across the
/// straight span between the bottom corners. Tapered to zero at both corners so the contour
/// always joins the rounded corners exactly; zero when paused or silent.
fn wave_bend(frame: &VisualFrame, s: f32, playing: bool) -> f32 {
    if !playing {
        return 0.0;
    }
    let level = if frame.level.is_finite() {
        frame.level.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if level < 0.004 {
        return 0.0;
    }
    let taper = (PI * s.clamp(0.0, 1.0)).sin();
    let shape = 0.5 + 0.5 * wave_sample_at(frame, s);
    WAVE_BEND_MAX * taper * level * (0.25 + 0.75 * shape)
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

/// Closed island silhouette whose bottom edge is the live waveform from `frame`.
/// Replaces the old synthetic-phase [`crate::island_silhouette_path`] for the real-audio host:
/// silent, paused or `playing == false` frames produce the exact flat capsule edge.
pub fn island_wave_silhouette(
    width: f32,
    height: f32,
    frame: &VisualFrame,
    playing: bool,
) -> String {
    use std::fmt::Write as _;
    let (width, base, radius, span) = contour_geometry(width, height);
    let mut out = String::with_capacity(1200);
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
        let y = base + wave_bend(frame, s, playing);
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

/// Open accent contour matching the bottom edge of [`island_wave_silhouette`].
pub fn island_wave_edge(width: f32, height: f32, frame: &VisualFrame, playing: bool) -> String {
    use std::fmt::Write as _;
    let (width, base, radius, span) = contour_geometry(width, height);
    let mut out = String::with_capacity(1200);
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
        let y = base + wave_bend(frame, s, playing);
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

/// Flat silhouette (Bars / Pulse / Off modes): identical to the idle Wave edge.
pub fn island_flat_silhouette(width: f32, height: f32) -> String {
    island_wave_silhouette(width, height, &VisualFrame::default(), false)
}

/// Flat accent edge (Bars / Pulse / Off modes).
pub fn island_flat_edge(width: f32, height: f32) -> String {
    island_wave_edge(width, height, &VisualFrame::default(), false)
}

/// Spectrum bars hanging from the bottom edge into the 8 px wave margin.
/// One axis-aligned rectangle per audible band (empty string while paused/silent).
pub fn island_bars_path(width: f32, height: f32, frame: &VisualFrame, playing: bool) -> String {
    use std::fmt::Write as _;
    if !playing {
        return String::new();
    }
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
    let base = (height - MARGIN + 0.4).max(1.0);
    let usable = (width - BASE_X * 2.0).max(10.0);
    let pitch = usable / SPECTRUM_BANDS as f32;
    let bar_w = (pitch * 0.52).clamp(2.0, 8.0);
    let mut out = String::with_capacity(SPECTRUM_BANDS * 48);
    for b in 0..SPECTRUM_BANDS {
        let v = if frame.bands[b].is_finite() {
            frame.bands[b].clamp(0.0, 1.0)
        } else {
            0.0
        };
        let h = BAR_MAX_HEIGHT * v.powf(1.15);
        if h < 0.4 {
            continue;
        }
        let x0 = BASE_X + pitch * b as f32 + (pitch - bar_w) * 0.5;
        let x1 = x0 + bar_w;
        let y0 = base;
        let y1 = (base + h).min(height - 0.5);
        if y1 - y0 < 0.35 {
            continue;
        }
        let _ = write!(
            out,
            "M {x0:.2} {y0:.2} L {x1:.2} {y0:.2} L {x1:.2} {y1:.2} L {x0:.2} {y1:.2} Z "
        );
    }
    out.trim_end().to_string()
}

/// `(level, bass)` driving the Pulse halo rings around the vinyl; zero while paused.
pub fn pulse_levels(frame: &VisualFrame, playing: bool) -> (f32, f32) {
    if !playing {
        return (0.0, 0.0);
    }
    let clean = |v: f32| {
        if v.is_finite() {
            v.clamp(0.0, 1.0)
        } else {
            0.0
        }
    };
    let level = clean(frame.level);
    let bass = clean(frame.bass);
    if level < 0.01 && bass < 0.01 {
        (0.0, 0.0)
    } else {
        (level, bass)
    }
}

/// Render one complete island visual update for a style, returning the Slint property values
/// the host should push. Keeping the dispatch here makes every mode testable headlessly.
#[derive(Clone, Debug, PartialEq)]
pub struct IslandVisualProps {
    pub silhouette_compact: String,
    pub silhouette_expanded: String,
    pub edge_compact: String,
    pub edge_expanded: String,
    pub bars_compact: String,
    pub bars_expanded: String,
    pub pulse_level: f32,
    pub pulse_bass: f32,
}

pub fn island_visual_props(
    style: VisualizerStyle,
    compact: (f32, f32),
    expanded: (f32, f32),
    frame: &VisualFrame,
    playing: bool,
) -> IslandVisualProps {
    let silent = VisualFrame::default();
    let active = if playing { frame } else { &silent };
    match style {
        VisualizerStyle::Wave => IslandVisualProps {
            silhouette_compact: island_wave_silhouette(compact.0, compact.1, active, playing),
            silhouette_expanded: island_wave_silhouette(expanded.0, expanded.1, active, playing),
            edge_compact: island_wave_edge(compact.0, compact.1, active, playing),
            edge_expanded: island_wave_edge(expanded.0, expanded.1, active, playing),
            bars_compact: String::new(),
            bars_expanded: String::new(),
            pulse_level: 0.0,
            pulse_bass: 0.0,
        },
        VisualizerStyle::Bars => IslandVisualProps {
            silhouette_compact: island_flat_silhouette(compact.0, compact.1),
            silhouette_expanded: island_flat_silhouette(expanded.0, expanded.1),
            edge_compact: island_flat_edge(compact.0, compact.1),
            edge_expanded: island_flat_edge(expanded.0, expanded.1),
            bars_compact: island_bars_path(compact.0, compact.1, active, playing),
            bars_expanded: island_bars_path(expanded.0, expanded.1, active, playing),
            pulse_level: 0.0,
            pulse_bass: 0.0,
        },
        VisualizerStyle::Pulse => {
            let (level, bass) = pulse_levels(active, playing);
            IslandVisualProps {
                silhouette_compact: island_flat_silhouette(compact.0, compact.1),
                silhouette_expanded: island_flat_silhouette(expanded.0, expanded.1),
                edge_compact: island_flat_edge(compact.0, compact.1),
                edge_expanded: island_flat_edge(expanded.0, expanded.1),
                bars_compact: String::new(),
                bars_expanded: String::new(),
                pulse_level: level,
                pulse_bass: bass,
            }
        }
        VisualizerStyle::Off => IslandVisualProps {
            silhouette_compact: island_flat_silhouette(compact.0, compact.1),
            silhouette_expanded: island_flat_silhouette(expanded.0, expanded.1),
            edge_compact: island_flat_edge(compact.0, compact.1),
            edge_expanded: island_flat_edge(expanded.0, expanded.1),
            bars_compact: String::new(),
            bars_expanded: String::new(),
            pulse_level: 0.0,
            pulse_bass: 0.0,
        },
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

    #[test]
    fn style_codes_round_trip_and_default_to_wave() {
        for style in VisualizerStyle::ALL {
            assert_eq!(VisualizerStyle::from_code(style.code()), style);
        }
        assert_eq!(VisualizerStyle::from_code(" Bars "), VisualizerStyle::Bars);
        assert_eq!(VisualizerStyle::from_code("unknown"), VisualizerStyle::Wave);
        assert_eq!(VisualizerStyle::from_code(""), VisualizerStyle::Wave);
        assert!(VisualizerStyle::Bars.is_reactive());
        assert!(!VisualizerStyle::Off.is_reactive());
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
        assert!(island_wave_silhouette(264.0, 44.0, &state, true).ends_with("Z"));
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
            frame.wave.iter().all(|v| v.abs() < 0.05),
            "wave={:?}",
            frame.wave
        );
        assert!(frame.bands.iter().all(|v| *v < 0.05));
    }

    #[test]
    fn visual_frame_blend_attacks_fast_and_releases_slowly() {
        let mut state = VisualFrame::default();
        let target = VisualFrame {
            level: 1.0,
            bass: 0.8,
            bands: [0.6; SPECTRUM_BANDS],
            wave: [0.5; WAVE_POINTS],
        };
        state.blend(&target, 0.033);
        assert!(state.level > 0.4, "fast attack: {}", state.level);
        let attack_level = state.level;
        let zero = VisualFrame::default();
        state.blend(&zero, 0.033);
        let released = attack_level - state.level;
        assert!(
            released > 0.0 && released < attack_level * 0.5,
            "slow release: {released}"
        );
        for _ in 0..100 {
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
    fn waveform_frame_bends_silhouette_downward_and_flat_when_idle() {
        let flat = island_wave_silhouette(264.0, 44.0, &VisualFrame::default(), true);
        let idle = island_wave_silhouette(264.0, 44.0, &VisualFrame::default(), false);
        assert_eq!(
            flat, idle,
            "silent playing island must render as flat idle capsule"
        );
        let flat_edge = island_wave_edge(264.0, 44.0, &VisualFrame::default(), true);
        assert_eq!(flat_edge, island_flat_edge(264.0, 44.0));

        let mut frame = VisualFrame::default();
        frame.level = 1.0;
        for (i, w) in frame.wave.iter_mut().enumerate() {
            *w = if i % 2 == 0 { 1.0 } else { -1.0 };
        }
        let a = island_wave_silhouette(264.0, 44.0, &frame, true);
        let b = island_wave_silhouette(424.0, 186.0, &frame, true);
        assert_ne!(a, flat);
        assert_ne!(b, flat);
        let ys: Vec<f32> = a
            .split(" L ")
            .skip(1)
            .filter_map(|p| {
                let mut it = p.split_whitespace();
                let x: f32 = it.next()?.parse().ok()?;
                let y: f32 = it.next()?.parse().ok()?;
                (x > 24.5 && x < 239.5).then_some(y)
            })
            .collect();
        assert!(ys.len() > 30);
        let max_y = ys.iter().copied().fold(f32::MIN, f32::max);
        let min_y = ys.iter().copied().fold(f32::MAX, f32::min);
        assert!(min_y >= 35.99, "never bends up above baseline: {min_y}");
        assert!(
            max_y > 40.0 && max_y <= 42.2,
            "downward bend within margin: {max_y}"
        );
        // Paused the same frame must stay flat.
        let paused = island_wave_silhouette(264.0, 44.0, &frame, false);
        assert_eq!(paused, flat);
        // A different real waveform gives a different contour.
        let mut other = frame;
        other.wave.reverse();
        assert_ne!(
            island_wave_silhouette(264.0, 44.0, &other, true),
            a,
            "waveform shape must drive the silhouette"
        );
        // The accent edge follows the same points as the silhouette.
        let edge = island_wave_edge(264.0, 44.0, &frame, true);
        let edge_y: Vec<&str> = edge
            .split(" L ")
            .skip(1)
            .filter_map(|p| {
                let mut it = p.split_whitespace();
                let x: f32 = it.next()?.parse().ok()?;
                (x > 24.5 && x < 239.5).then(|| it.next())
            })
            .flatten()
            .collect();
        let sil_y: Vec<&str> = a
            .split(" L ")
            .skip(1)
            .filter_map(|p| {
                let mut it = p.split_whitespace();
                let x: f32 = it.next()?.parse().ok()?;
                (x > 24.5 && x < 239.5).then(|| it.next())
            })
            .flatten()
            .collect();
        assert_eq!(
            edge_y, sil_y,
            "edge and silhouette must share the same waveform"
        );
    }

    #[test]
    fn bars_path_uses_spectrum_bands_and_is_empty_when_idle() {
        let silent = VisualFrame::default();
        assert!(island_bars_path(264.0, 44.0, &silent, true).is_empty());
        let mut frame = VisualFrame::default();
        frame.level = 0.8;
        for b in 0..SPECTRUM_BANDS {
            frame.bands[b] = 0.10 + 0.90 * (b as f32 / (SPECTRUM_BANDS - 1) as f32);
        }
        let path = island_bars_path(264.0, 44.0, &frame, true);
        assert_eq!(path.matches('M').count(), SPECTRUM_BANDS);
        assert_eq!(path.matches('Z').count(), SPECTRUM_BANDS);
        // Parse rectangles: heights must grow with the band index and stay inside the margin.
        let mut heights = Vec::new();
        for sub in path.split(" Z ").filter(|s| !s.trim().is_empty()) {
            let nums: Vec<f32> = sub
                .split(|c: char| c == 'M' || c == 'L' || c.is_whitespace())
                .filter(|t| !t.is_empty())
                .filter_map(|t| t.parse::<f32>().ok())
                .collect();
            assert_eq!(nums.len(), 8, "rect points: {sub}");
            let (y0, y1) = (nums[1], nums[5]);
            assert!(
                y0 >= 36.0 && y1 <= 43.6,
                "bar outside the 8px margin: {y0}..{y1}"
            );
            heights.push(y1 - y0);
        }
        assert_eq!(heights.len(), SPECTRUM_BANDS);
        for pair in heights.windows(2) {
            assert!(
                pair[1] > pair[0],
                "heights should follow bands: {heights:?}"
            );
        }
        assert!(
            island_bars_path(424.0, 186.0, &frame, true)
                .matches('M')
                .count()
                == SPECTRUM_BANDS
        );
        assert!(island_bars_path(264.0, 44.0, &frame, false).is_empty());
        let mut frame_low = VisualFrame::default();
        frame_low.bands[0] = 0.9;
        let one = island_bars_path(264.0, 44.0, &frame_low, true);
        assert_eq!(one.matches('M').count(), 1, "only audible bands draw bars");
    }

    #[test]
    fn pulse_levels_gate_on_playback_and_follow_bass() {
        let mut frame = VisualFrame::default();
        frame.level = 0.8;
        frame.bass = 0.5;
        assert_eq!(pulse_levels(&frame, true), (0.8, 0.5));
        assert_eq!(pulse_levels(&frame, false), (0.0, 0.0));
        assert_eq!(pulse_levels(&VisualFrame::default(), true), (0.0, 0.0));
    }

    #[test]
    fn island_visual_props_dispatch_each_style() {
        let mut frame = VisualFrame::default();
        frame.level = 0.9;
        frame.bass = 0.7;
        for b in 0..SPECTRUM_BANDS {
            frame.bands[b] = 0.4 + 0.02 * b as f32;
        }
        frame.wave = [0.6; WAVE_POINTS];
        let c = (264.0f32, 44.0f32);
        let e = (424.0f32, 186.0f32);

        let wave = island_visual_props(VisualizerStyle::Wave, c, e, &frame, true);
        assert!(wave.bars_compact.is_empty() && wave.bars_expanded.is_empty());
        assert_eq!((wave.pulse_level, wave.pulse_bass), (0.0, 0.0));
        assert_ne!(wave.silhouette_compact, island_flat_silhouette(c.0, c.1));

        let bars = island_visual_props(VisualizerStyle::Bars, c, e, &frame, true);
        assert_eq!(bars.silhouette_compact, island_flat_silhouette(c.0, c.1));
        assert_eq!(bars.silhouette_expanded, island_flat_silhouette(e.0, e.1));
        assert!(!bars.bars_compact.is_empty() && !bars.bars_expanded.is_empty());
        assert_ne!(bars.bars_compact, bars.bars_expanded);
        assert_eq!((bars.pulse_level, bars.pulse_bass), (0.0, 0.0));

        let pulse = island_visual_props(VisualizerStyle::Pulse, c, e, &frame, true);
        assert_eq!(pulse.silhouette_compact, island_flat_silhouette(c.0, c.1));
        assert!(pulse.bars_compact.is_empty() && pulse.bars_expanded.is_empty());
        assert_eq!((pulse.pulse_level, pulse.pulse_bass), (0.9, 0.7));

        let off = island_visual_props(VisualizerStyle::Off, c, e, &frame, true);
        assert_eq!(off.silhouette_compact, island_flat_silhouette(c.0, c.1));
        assert!(off.bars_compact.is_empty() && off.bars_expanded.is_empty());
        assert_eq!((off.pulse_level, off.pulse_bass), (0.0, 0.0));

        // Paused: every reactive style collapses to flat idle geometry.
        for style in VisualizerStyle::ALL {
            let paused = island_visual_props(style, c, e, &frame, false);
            assert_eq!(paused.silhouette_compact, island_flat_silhouette(c.0, c.1));
            assert!(paused.bars_compact.is_empty() && paused.bars_expanded.is_empty());
            assert_eq!((paused.pulse_level, paused.pulse_bass), (0.0, 0.0));
            let silent = island_visual_props(style, c, e, &VisualFrame::default(), true);
            assert_eq!(silent.silhouette_compact, island_flat_silhouette(c.0, c.1));
            assert!(silent.bars_compact.is_empty() && silent.bars_expanded.is_empty());
            assert_eq!((silent.pulse_level, silent.pulse_bass), (0.0, 0.0));
        }
    }
}
