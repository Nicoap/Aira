//! Custom app background: static photo and animated GIF support.
//!
//! Slint's `Image` renders whatever RGBA buffer we hand it, so the host decodes the selected
//! file once (keeping the raw frames), applies brightness/blur with a fast CPU box blur, and
//! pushes frames into `AppWindow.background-image`. Animated GIFs are advanced from the main
//! UI timer, which keeps the whole pipeline independent of renderer-specific GIF support.
//!
//! The module is UI-framework-light on purpose: the pure image-processing helpers are unit
//! tested without creating a Slint window.

use std::path::Path;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use aira_core::settings::AppearanceSettings;
use image::codecs::gif::GifDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage, RgbaImage};

/// Maximum stored edge for a static photo (larger images are downscaled before upload).
pub const MAX_STATIC_EDGE: u32 = 1920;
/// Animated GIFs are capped harder: frames are stored uncompressed in RAM.
pub const MAX_ANIMATED_EDGE: u32 = 360;
/// Hard cap on decoded GIF frames. Excess frames are ignored rather than exhausting memory.
pub const MAX_GIF_FRAMES: usize = 120;
/// Minimum display time per kept GIF frame. Very fast GIFs are subsampled by folding skipped
/// frame delays into the previous frame so loop duration stays identical while full-window
/// repaints and decoded-frame memory are reduced.
pub const ANIMATED_MIN_FRAME_MS: u32 = 70;
/// Hard cap on raw decoded GIF bytes (~64 MB; processed frames roughly double that).
pub const MAX_ANIMATED_RAW_BYTES: usize = 64 * 1024 * 1024;
/// Largest accepted source file (bytes). Aira backgrounds are photos, not video.
pub const MAX_BACKGROUND_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Supported file extensions (lower-case, without dot).
pub const SUPPORTED_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "gif", "bmp"];

/// Raw decoded RGBA frame, before brightness/blur processing.
#[derive(Clone)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub delay_ms: u32,
}

/// Decoded background file (one frame for photos, one or more for GIFs).
#[derive(Clone)]
pub struct RawBackground {
    pub frames: Vec<RawFrame>,
    pub animated: bool,
}

/// A processed Slint image ready to upload, with its display duration.
pub struct BackgroundFrame {
    pub image: slint::Image,
    pub delay: Duration,
}

/// Result of [`BackgroundState::tick`].
pub enum TickResult {
    /// Animation advanced to the given frame.
    Frame(slint::Image),
    /// Nothing changed.
    Idle,
}

/// Raw processed RGBA frame that can be sent from the worker thread (`slint::Image`
/// itself is not `Send`); the UI thread wraps it into an `Image` without copying pixels.
pub struct ProcessedFrame {
    pub buffer: slint::SharedPixelBuffer<slint::Rgba8Pixel>,
    pub delay: Duration,
}

/// Request sent to the dedicated background decode/process worker.
pub struct BackgroundRequest {
    pub seq: u64,
    pub path: String,
    pub brightness: f32,
    pub blur: f32,
    pub mirror_x: bool,
    pub mirror_y: bool,
}

/// Decoded and processed frames produced off the UI thread.
pub struct ProcessedBackground {
    pub frames: Vec<ProcessedFrame>,
    pub aspect: Option<f32>,
    pub animated: bool,
}

/// Worker reply; stale replies are ignored by comparing `seq` with the latest request.
pub struct BackgroundResponse {
    pub seq: u64,
    pub path: String,
    pub params: (f32, f32),
    pub mirror: (bool, bool),
    pub result: Result<ProcessedBackground, String>,
}

/// Static photos keep their decoded raw frame cached in the worker so brightness/blur slider
/// changes stay instant. Animated GIFs can hold tens of megabytes of raw RGBA frames, so they
/// are re-decoded from the (small) compressed file only when parameters actually change.
fn retains_raw_cache(raw: &RawBackground) -> bool {
    !raw.animated
}

/// Dedicated worker loop: caches the last decoded static file so brightness/blur slider
/// changes re-process the cached frame instead of blocking the UI thread on file IO and box
/// blur. Animated GIFs are processed without retaining a second raw copy of every frame.
/// Only one request is processed at a time.
pub fn run_worker(rx: Receiver<BackgroundRequest>, tx: Sender<BackgroundResponse>) {
    let mut cached_path = String::new();
    let mut raw: Option<RawBackground> = None;
    while let Ok(req) = rx.recv() {
        let params = (req.brightness.clamp(0.25, 1.75), req.blur.clamp(0.0, 40.0));
        let mirror = (req.mirror_x, req.mirror_y);
        if req.path != cached_path || raw.is_none() {
            cached_path = req.path.clone();
            raw = None;
            match load_raw_background(Path::new(&req.path)) {
                Ok(loaded) => raw = Some(loaded),
                Err(error) => {
                    let _ = tx.send(BackgroundResponse {
                        seq: req.seq,
                        path: req.path,
                        params,
                        mirror,
                        result: Err(error),
                    });
                    continue;
                }
            }
        }
        let (frames, aspect, animated, keep_raw) = {
            let Some(frames_raw) = raw.as_ref() else {
                continue;
            };
            let frames =
                process_background_buffers(frames_raw, params.0, params.1, mirror.0, mirror.1);
            if frames.is_empty() {
                let _ = tx.send(BackgroundResponse {
                    seq: req.seq,
                    path: req.path,
                    params,
                    mirror,
                    result: Err("background produced no frames".to_string()),
                });
                continue;
            }
            let aspect = frames_raw
                .frames
                .first()
                .map(|frame| frame.width as f32 / frame.height.max(1) as f32)
                .filter(|ratio| ratio.is_finite() && *ratio > 0.0);
            let animated = frames_raw.animated && frames.len() > 1;
            (frames, aspect, animated, retains_raw_cache(frames_raw))
        };
        if !keep_raw {
            raw = None;
        }
        let _ = tx.send(BackgroundResponse {
            seq: req.seq,
            path: req.path,
            params,
            mirror,
            result: Ok(ProcessedBackground {
                frames,
                aspect,
                animated,
            }),
        });
    }
}

/// Loaded background plus animation cursor. Kept in `AppState`.
pub struct BackgroundState {
    pub path: String,
    raw: Option<RawBackground>,
    aspect: Option<f32>,
    params: (f32, f32),
    mirror: (bool, bool),
    frames: Vec<BackgroundFrame>,
    current: usize,
    frame_started: Instant,
    pub error: Option<String>,
    pub is_animated: bool,
}

impl Default for BackgroundState {
    fn default() -> Self {
        Self {
            path: String::new(),
            raw: None,
            aspect: None,
            params: (f32::NAN, f32::NAN),
            mirror: (false, false),
            frames: Vec::new(),
            current: 0,
            frame_started: Instant::now(),
            error: None,
            is_animated: false,
        }
    }
}

impl BackgroundState {
    /// True when a usable image is loaded and can be rendered behind the UI.
    pub fn is_active(&self) -> bool {
        !self.frames.is_empty()
    }

    /// True while there is more than one processed frame to cycle through. The host
    /// only runs the 16 ms background timer while this is true and the window is visible.
    pub fn should_animate(&self) -> bool {
        self.is_animated && self.frames.len() > 1
    }

    /// Current frame image (also used immediately after a reload).
    pub fn current_image(&self) -> Option<slint::Image> {
        self.frames.get(self.current).map(|f| f.image.clone())
    }

    /// Aspect ratio (`width / height`) of the decoded source frame, used by the Slint
    /// `BackgroundPhoto` component to reproduce cover-fit sizing before applying zoom/offsets.
    pub fn aspect_ratio(&self) -> Option<f32> {
        self.aspect.or_else(|| {
            self.raw
                .as_ref()
                .and_then(|raw| raw.frames.first())
                .map(|frame| frame.width as f32 / frame.height.max(1) as f32)
        })
    }

    /// Install frames decoded/processed on the background worker thread.
    pub fn install_loaded(
        &mut self,
        path: String,
        params: (f32, f32),
        mirror: (bool, bool),
        frames: Vec<BackgroundFrame>,
        aspect: Option<f32>,
        animated: bool,
    ) {
        self.path = path;
        self.raw = None;
        self.params = params;
        self.mirror = mirror;
        self.frames = frames;
        self.current = 0;
        self.frame_started = Instant::now();
        self.error = None;
        self.is_animated = animated && self.frames.len() > 1;
        self.aspect = aspect;
    }

    /// Install a load/decode failure from the worker, discarding stale frames.
    pub fn install_error(&mut self, path: String, error: String) {
        self.path = path;
        self.raw = None;
        self.aspect = None;
        self.frames.clear();
        self.current = 0;
        self.is_animated = false;
        self.params = (f32::NAN, f32::NAN);
        self.mirror = (false, false);
        self.error = Some(error);
    }

    /// Clear the active background (empty path).
    pub fn clear(&mut self) {
        self.path.clear();
        self.raw = None;
        self.aspect = None;
        self.frames.clear();
        self.current = 0;
        self.is_animated = false;
        self.params = (f32::NAN, f32::NAN);
        self.mirror = (false, false);
        self.error = None;
        self.frame_started = Instant::now();
    }

    #[cfg(test)]
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }

    #[cfg(test)]
    pub fn current_index(&self) -> usize {
        self.current
    }

    /// Synchronise with persisted appearance settings.
    ///
    /// Returns `true` when the image/frames changed (the caller should push `current_image()` to
    /// the UI). Reparameterising brightness/blur reuses the decoded raw frames; only a path change
    /// re-reads the file. Returns `false` and keeps the previous good image if loading fails, while
    /// `error` is populated for the caller to surface.
    #[allow(dead_code)]
    pub fn apply(&mut self, settings: &AppearanceSettings) -> bool {
        let path = settings.background_image.trim().to_string();
        let params = (
            settings.background_brightness.clamp(0.25, 1.75),
            settings.background_blur.clamp(0.0, 40.0),
        );
        let mirror = (settings.background_mirror_x, settings.background_mirror_y);
        let path_changed = path != self.path;
        if path_changed {
            self.path = path.clone();
            self.raw = None;
            self.aspect = None;
            self.frames.clear();
            self.current = 0;
            self.is_animated = false;
            self.error = None;
            self.params = (f32::NAN, f32::NAN);
            self.mirror = (false, false);
        }
        if path.is_empty() {
            return path_changed;
        }
        if self.raw.is_none() {
            // Either the path changed or a previous load failed (for example the picked file was
            // temporarily missing). Retry loading on every apply so a restored file recovers
            // without requiring the user to pick it again.
            match load_raw_background(Path::new(&path)) {
                Ok(raw) => {
                    self.is_animated = raw.animated;
                    self.aspect = raw
                        .frames
                        .first()
                        .map(|frame| frame.width as f32 / frame.height.max(1) as f32)
                        .filter(|ratio| ratio.is_finite() && *ratio > 0.0);
                    self.raw = Some(raw);
                    self.error = None;
                }
                Err(e) => {
                    self.error = Some(e);
                    if path_changed || self.frames.is_empty() {
                        eprintln!(
                            "[background] failed to load {path}: {}",
                            self.error.as_deref().unwrap_or("")
                        );
                    }
                    return path_changed || !self.frames.is_empty();
                }
            }
        }
        if self.raw.is_none() {
            return false;
        }
        if (params.0 - self.params.0).abs() < 0.0001
            && (params.1 - self.params.1).abs() < 0.0001
            && mirror == self.mirror
            && !self.frames.is_empty()
        {
            return false;
        }
        self.params = params;
        self.mirror = mirror;
        let raw = self.raw.as_ref().expect("checked above");
        self.frames = process_background(raw, params.0, params.1, mirror.0, mirror.1);
        self.current = 0;
        self.frame_started = Instant::now();
        !self.frames.is_empty()
    }

    /// Advance the GIF animation if the current frame's delay elapsed.
    pub fn tick(&mut self, now: Instant) -> TickResult {
        if self.frames.len() <= 1 {
            return TickResult::Idle;
        }
        let delay = self.frames[self.current].delay;
        let elapsed = now.saturating_duration_since(self.frame_started);
        if elapsed < delay {
            return TickResult::Idle;
        }
        self.current = (self.current + 1) % self.frames.len();
        // Preserve the animation phase for normal ticks (16 ms UI timer vs 20-100 ms GIF delays)
        // instead of quantising to the timer period; after a long pause (hidden window, sleep)
        // restart the clock so playback doesn't fast-forward to catch up.
        if elapsed >= delay.saturating_mul(2) {
            self.frame_started = now;
        } else {
            self.frame_started += delay;
        }
        TickResult::Frame(self.frames[self.current].image.clone())
    }
}

/// Copy a picked photo/GIF into the app data `backgrounds` directory under a stable content
/// hash name, so deleting or moving the original file later does not break the saved setting.
pub fn import_background_file(
    source: &Path,
    dest_dir: &Path,
) -> Result<std::path::PathBuf, String> {
    let meta = std::fs::metadata(source).map_err(|e| format!("file not found: {e}"))?;
    if !meta.is_file() {
        return Err("not a file".to_string());
    }
    if meta.len() > MAX_BACKGROUND_FILE_BYTES {
        return Err(format!(
            "file is too large ({:.1} MB, maximum {} MB)",
            meta.len() as f64 / (1024.0 * 1024.0),
            MAX_BACKGROUND_FILE_BYTES / (1024 * 1024)
        ));
    }
    let bytes = std::fs::read(source).map_err(|e| format!("cannot read file: {e}"))?;
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| !e.is_empty() && e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or_else(|| {
            if is_gif_bytes(&bytes) {
                "gif".to_string()
            } else if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
                "png".to_string()
            } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
                "jpg".to_string()
            } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
                "webp".to_string()
            } else if bytes.starts_with(b"BM") {
                "bmp".to_string()
            } else {
                "img".to_string()
            }
        });
    store_background_bytes(&bytes, &ext, dest_dir)
}

/// Copy raw image/GIF bytes (file picker, drag & drop, clipboard) into the app data
/// `backgrounds` directory under a stable content hash name. Returns the copied asset path.
pub fn import_background_bytes(
    bytes: &[u8],
    ext: &str,
    dest_dir: &Path,
) -> Result<std::path::PathBuf, String> {
    if bytes.is_empty() {
        return Err("empty image data".to_string());
    }
    if bytes.len() as u64 > MAX_BACKGROUND_FILE_BYTES {
        return Err(format!(
            "image is too large ({:.1} MB, maximum {} MB)",
            bytes.len() as f64 / (1024.0 * 1024.0),
            MAX_BACKGROUND_FILE_BYTES / (1024 * 1024)
        ));
    }
    // Trust the magic bytes over a missing/wrong extension so GIFs stay animated.
    let ext = if is_gif_bytes(bytes) {
        "gif".to_string()
    } else {
        let cleaned: String = ext
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(8)
            .collect();
        if cleaned.is_empty() {
            "png".to_string()
        } else {
            cleaned
        }
    };
    store_background_bytes(bytes, &ext, dest_dir)
}

pub fn is_gif_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a")
}

/// True when raw bytes look like a decodable image (PNG/JPEG/WebP/GIF/BMP magic).
pub fn is_supported_image_bytes(bytes: &[u8]) -> bool {
    is_gif_bytes(bytes)
        || bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
        || bytes.starts_with(&[0xFF, 0xD8, 0xFF])
        || (bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP")
        || bytes.starts_with(b"BM")
}

fn store_background_bytes(
    bytes: &[u8],
    ext: &str,
    dest_dir: &Path,
) -> Result<std::path::PathBuf, String> {
    let hash = fnv1a64(bytes);
    std::fs::create_dir_all(dest_dir)
        .map_err(|e| format!("cannot create background folder: {e}"))?;
    let dest = dest_dir.join(format!("bg-{hash:016x}.{ext}"));
    if dest.is_file() {
        return Ok(dest);
    }
    let tmp = dest.with_extension(format!("{ext}.tmp"));
    std::fs::write(&tmp, bytes).map_err(|e| format!("cannot copy background: {e}"))?;
    if let Err(e) = std::fs::rename(&tmp, &dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot store background: {e}"));
    }
    Ok(dest)
}

/// Decode a small first-frame thumbnail (used for wallpaper library tiles) on the UI thread.
/// Only the first GIF frame is decoded (lazy frame iterator) so animated wallpapers do not
/// pay for their whole frame list just to draw a tile. Returns `None` for missing/undecodable
/// files so the tile can show a placeholder.
pub fn decode_wallpaper_thumbnail(path: &Path, max_edge: u32) -> Option<slint::Image> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_BACKGROUND_FILE_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let (rgba, w, h): (Vec<u8>, u32, u32) = if is_gif_bytes(&bytes) {
        let decoder = GifDecoder::new(std::io::Cursor::new(&bytes)).ok()?;
        let first = decoder.into_frames().next()?.ok()?;
        let buffer = first.into_buffer();
        (buffer.as_raw().clone(), buffer.width(), buffer.height())
    } else {
        let img = image::load_from_memory(&bytes).ok()?.to_rgba8();
        (img.as_raw().clone(), img.width(), img.height())
    };
    let w = w.max(1);
    let h = h.max(1);
    // Nearest-box downsample to the thumbnail bound without pulling in heavier processing.
    let step = ((w.max(h) + max_edge - 1) / max_edge.max(1)).max(1);
    if step <= 1 {
        return Some(rgba_to_slint_image(&rgba, w, h));
    }
    let nw = (w / step).max(1);
    let nh = (h / step).max(1);
    let mut out = vec![0u8; (nw * nh * 4) as usize];
    for y in 0..nh {
        for x in 0..nw {
            let sx = (x * step).min(w - 1);
            let sy = (y * step).min(h - 1);
            let si = ((sy * w + sx) * 4) as usize;
            let di = ((y * nw + x) * 4) as usize;
            out[di..di + 4].copy_from_slice(&rgba[si..si + 4]);
        }
    }
    Some(rgba_to_slint_image(&out, nw, nh))
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for b in bytes {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Decode an image/GIF file from disk into raw RGBA frames.
pub fn load_raw_background(path: &Path) -> Result<RawBackground, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("file not found: {e}"))?;
    if !meta.is_file() {
        return Err("not a file".to_string());
    }
    if meta.len() > MAX_BACKGROUND_FILE_BYTES {
        return Err(format!(
            "file is too large ({:.1} MB, maximum {} MB)",
            meta.len() as f64 / (1024.0 * 1024.0),
            MAX_BACKGROUND_FILE_BYTES / (1024 * 1024)
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read file: {e}"))?;
    decode_background_bytes(&bytes)
}

/// Decode bytes (GIF if the magic matches, otherwise a still image). Extension is irrelevant:
/// some browsers save GIFs/photos without one.
pub fn decode_background_bytes(bytes: &[u8]) -> Result<RawBackground, String> {
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        decode_gif(bytes)
    } else {
        decode_still(bytes)
    }
}

fn decode_still(bytes: &[u8]) -> Result<RawBackground, String> {
    let img = image::load_from_memory(bytes).map_err(|e| format!("unsupported image: {e}"))?;
    let img = fit_within(img, MAX_STATIC_EDGE);
    let (width, height) = img.dimensions();
    if width == 0 || height == 0 {
        return Err("image has zero size".to_string());
    }
    Ok(RawBackground {
        frames: vec![RawFrame {
            width,
            height,
            rgba: img.into_raw(),
            delay_ms: 0,
        }],
        animated: false,
    })
}

fn decode_gif(bytes: &[u8]) -> Result<RawBackground, String> {
    let decoder =
        GifDecoder::new(std::io::Cursor::new(bytes)).map_err(|e| format!("invalid GIF: {e}"))?;
    let mut frames: Vec<RawFrame> = Vec::new();
    let mut total_raw_bytes = 0usize;
    for (idx, frame) in decoder.into_frames().enumerate() {
        if idx >= MAX_GIF_FRAMES || total_raw_bytes >= MAX_ANIMATED_RAW_BYTES {
            break;
        }
        let frame = frame.map_err(|e| format!("GIF frame {idx}: {e}"))?;
        let (numer, denom) = frame.delay().numer_denom_ms();
        let mut delay_ms = if denom > 0 { numer / denom } else { 100 };
        if delay_ms < 20 {
            delay_ms = 100; // Browsers treat 0-10ms GIF delays as ~100ms.
        }
        if let Some(last) = frames.last_mut() {
            if last.delay_ms < ANIMATED_MIN_FRAME_MS {
                last.delay_ms = last.delay_ms.saturating_add(delay_ms);
                continue;
            }
        }
        let buffer: RgbaImage = frame.into_buffer();
        let (width, height) = buffer.dimensions();
        if width == 0 || height == 0 {
            continue;
        }
        let (width, height, rgba) = if width.max(height) > MAX_ANIMATED_EDGE {
            let scale = MAX_ANIMATED_EDGE as f32 / width.max(height) as f32;
            let nw = ((width as f32 * scale).round() as u32).max(1);
            let nh = ((height as f32 * scale).round() as u32).max(1);
            let small = resize_rgba_premultiplied(&buffer, nw, nh);
            (nw, nh, small.into_raw())
        } else {
            (width, height, buffer.into_raw())
        };
        if total_raw_bytes + rgba.len() > MAX_ANIMATED_RAW_BYTES {
            break;
        }
        total_raw_bytes += rgba.len();
        frames.push(RawFrame {
            width,
            height,
            rgba,
            delay_ms,
        });
    }
    if frames.is_empty() {
        return Err("GIF has no frames".to_string());
    }
    let animated = frames.len() > 1;
    Ok(RawBackground { frames, animated })
}

fn fit_within(img: DynamicImage, max_edge: u32) -> RgbaImage {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 || w.max(h) <= max_edge {
        return rgba;
    }
    let scale = max_edge as f32 / w.max(h) as f32;
    let nw = ((w as f32 * scale).round() as u32).max(1);
    let nh = ((h as f32 * scale).round() as u32).max(1);
    // `image`'s resize filters assume alpha-premultiplied input whenever alpha is not constant.
    resize_rgba_premultiplied(&rgba, nw, nh)
}

/// Resize straight-alpha RGBA while filtering in premultiplied-alpha space so transparent
/// pixels cannot bleed dark fringes into partially covered edge pixels.
fn resize_rgba_premultiplied(src: &RgbaImage, width: u32, height: u32) -> RgbaImage {
    let mut premultiplied = src.clone();
    premultiply_rgba_in_place(premultiplied.as_mut());
    let mut resized = image::imageops::resize(&premultiplied, width, height, FilterType::Triangle);
    unpremultiply_rgba_in_place(resized.as_mut());
    resized
}

fn premultiply_rgba_in_place(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        let alpha = px[3] as u32;
        if alpha == 255 {
            continue;
        }
        for channel in 0..3 {
            px[channel] = ((px[channel] as u32 * alpha + 127) / 255) as u8;
        }
    }
}

fn unpremultiply_rgba_in_place(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        let alpha = px[3] as u32;
        if alpha == 255 {
            continue;
        }
        if alpha == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
            continue;
        }
        let half = alpha / 2;
        for channel in 0..3 {
            px[channel] = ((px[channel] as u32 * 255 + half) / alpha).min(255) as u8;
        }
    }
}

/// Process all raw frames with the current brightness/blur/mirror parameters into plain RGBA
/// buffers (no `slint::Image`), suitable for handing from the worker to the UI thread.
pub fn process_background_buffers(
    raw: &RawBackground,
    brightness: f32,
    blur: f32,
    mirror_x: bool,
    mirror_y: bool,
) -> Vec<ProcessedFrame> {
    let blur = blur.clamp(0.0, 40.0);
    let brightness = brightness.clamp(0.25, 1.75);
    // Large blurs are computed at reduced resolution and upscaled by the renderer; this is both
    // much faster and visually smoother than a full-res box blur.
    let (strong_blur, scale_div) = if blur > 0.0 {
        let div = if raw.animated { 2.0 } else { 1.0 };
        (true, div)
    } else {
        (false, 1.0)
    };
    raw.frames
        .iter()
        .map(|frame| {
            let (mut w, mut h) = (frame.width, frame.height);
            let mut rgba = frame.rgba.clone();
            if strong_blur && scale_div > 1.0 {
                // Manual 2x box downsample keeps raw frame ownership simple.
                let (nw, nh) = ((w / 2).max(1), (h / 2).max(1));
                rgba = downsample_2x(&rgba, w, h, nw, nh);
                w = nw;
                h = nh;
            }
            let reference = (w.max(h) as f32 / 1280.0).max(0.35);
            let radius = ((blur * reference * scale_div).round() as usize).clamp(0, 96);
            if radius >= 1 {
                box_blur_rgba(&mut rgba, w as usize, h as usize, radius, 3);
            }
            if (brightness - 1.0).abs() > 0.001 {
                apply_brightness(&mut rgba, brightness);
            }
            // Keep straight-alpha RGBA (including transparent PNG/GIF regions); Slint's
            // `Image::from_rgba8` consumes straight alpha. Mirroring is a cheap in-place pixel
            // flip on the worker thread; the Slint layout
            // (aspect, fit, scale, offsets, tile grid) stays untouched and the Settings preview
            // reuses the same flipped frame buffer.
            if mirror_x {
                flip_rgba_horizontal(&mut rgba, w as usize, h as usize);
            }
            if mirror_y {
                flip_rgba_vertical(&mut rgba, w as usize, h as usize);
            }
            let buffer =
                slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&rgba, w, h);
            ProcessedFrame {
                buffer,
                delay: Duration::from_millis(frame.delay_ms.max(20) as u64),
            }
        })
        .collect()
}

/// Insert all raw frames with the current brightness/blur/mirror parameters as Slint images.
#[allow(dead_code)]
pub fn process_background(
    raw: &RawBackground,
    brightness: f32,
    blur: f32,
    mirror_x: bool,
    mirror_y: bool,
) -> Vec<BackgroundFrame> {
    process_background_buffers(raw, brightness, blur, mirror_x, mirror_y)
        .into_iter()
        .map(|frame| BackgroundFrame {
            image: slint::Image::from_rgba8(frame.buffer),
            delay: frame.delay,
        })
        .collect()
}

/// Flip RGBA pixels left-to-right in place (rows stay in place).
pub fn flip_rgba_horizontal(rgba: &mut [u8], width: usize, height: usize) {
    if width < 2 || rgba.len() < width * height * 4 {
        return;
    }
    for y in 0..height {
        let row = &mut rgba[y * width * 4..(y + 1) * width * 4];
        for x in 0..width / 2 {
            let a = x * 4;
            let b = (width - 1 - x) * 4;
            for c in 0..4 {
                row.swap(a + c, b + c);
            }
        }
    }
}

/// Flip RGBA pixels top-to-bottom in place (columns stay in place).
pub fn flip_rgba_vertical(rgba: &mut [u8], width: usize, height: usize) {
    if height < 2 || rgba.len() < width * height * 4 {
        return;
    }
    let stride = width * 4;
    for y in 0..height / 2 {
        let (upper, lower) = rgba.split_at_mut((height - 1 - y) * stride);
        upper[y * stride..(y + 1) * stride].swap_with_slice(&mut lower[..stride]);
    }
}

fn downsample_2x(src: &[u8], w: u32, h: u32, nw: u32, nh: u32) -> Vec<u8> {
    let mut out = vec![0u8; (nw * nh * 4) as usize];
    for y in 0..nh {
        let sy = (y * 2).min(h.saturating_sub(1));
        let sy1 = (sy + 1).min(h.saturating_sub(1));
        for x in 0..nw {
            let sx = (x * 2).min(w.saturating_sub(1));
            let sx1 = (sx + 1).min(w.saturating_sub(1));
            // Weight RGB by alpha so averaging never pulls transparent black into visible edges.
            let mut sum_alpha = 0u32;
            let mut sum_rgb = [0u32; 3];
            for (px, py) in [(sx, sy), (sx1, sy), (sx, sy1), (sx1, sy1)] {
                let i = ((py * w + px) * 4) as usize;
                let alpha = src[i + 3] as u32;
                sum_alpha += alpha;
                for c in 0..3 {
                    sum_rgb[c] += src[i + c] as u32 * alpha;
                }
            }
            let o = ((y * nw + x) * 4) as usize;
            out[o + 3] = ((sum_alpha + 2) / 4) as u8;
            if sum_alpha > 0 {
                for c in 0..3 {
                    out[o + c] = ((sum_rgb[c] + sum_alpha / 2) / sum_alpha).min(255) as u8;
                }
            }
        }
    }
    out
}

/// Multiply RGB channels by `brightness` (alpha untouched).
pub fn apply_brightness(rgba: &mut [u8], brightness: f32) {
    let b = brightness.clamp(0.0, 4.0);
    if (b - 1.0).abs() < f32::EPSILON {
        return;
    }
    for px in rgba.chunks_exact_mut(4) {
        for c in 0..3 {
            px[c] = ((px[c] as f32 * b).round()).clamp(0.0, 255.0) as u8;
        }
    }
}

/// Separable box blur over RGBA pixels (keeps straight-alpha RGBA in and out). Filtering happens
/// in premultiplied-alpha space so transparent pixels do not create dark halos around opaque
/// edges. `passes` repeated 3x approximates a Gaussian blur closely enough for a backdrop.
pub fn box_blur_rgba(rgba: &mut [u8], width: usize, height: usize, radius: usize, passes: usize) {
    if radius == 0 || width == 0 || height == 0 || rgba.len() < width * height * 4 {
        return;
    }
    let radius = radius.min(width.max(1)).min(height.max(1)).min(96);
    premultiply_rgba_in_place(rgba);
    let mut tmp = vec![0u8; rgba.len()];
    let window = (radius * 2 + 1) as u32;
    for _ in 0..passes.max(1) {
        // Horizontal pass.
        for y in 0..height {
            let row = y * width * 4;
            let mut sum = [0u32; 4];
            for i in 0..4 {
                sum[i] = rgba[row + i] as u32 * (radius as u32 + 1);
            }
            for x in 1..=radius.min(width - 1) {
                let idx = row + x * 4;
                for c in 0..4 {
                    sum[c] += rgba[idx + c] as u32;
                }
            }
            for x in 0..width {
                let out = row + x * 4;
                for c in 0..4 {
                    tmp[out + c] = (sum[c] / window) as u8;
                }
                let add_x = (x + radius + 1).min(width - 1);
                let sub_x = x.saturating_sub(radius);
                let add = row + add_x * 4;
                let sub = row + sub_x * 4;
                for c in 0..4 {
                    sum[c] = sum[c].saturating_add(rgba[add + c] as u32);
                    sum[c] = sum[c].saturating_sub(rgba[sub + c] as u32);
                }
            }
        }
        // Vertical pass from tmp back into rgba.
        let stride = width * 4;
        for x in 0..width {
            let mut sum = [0u32; 4];
            for c in 0..4 {
                sum[c] = tmp[x * 4 + c] as u32 * (radius as u32 + 1);
            }
            for y in 1..=radius.min(height - 1) {
                let idx = y * stride + x * 4;
                for c in 0..4 {
                    sum[c] += tmp[idx + c] as u32;
                }
            }
            for y in 0..height {
                let out = y * stride + x * 4;
                for c in 0..4 {
                    rgba[out + c] = (sum[c] / window) as u8;
                }
                let add_y = (y + radius + 1).min(height - 1);
                let sub_y = y.saturating_sub(radius);
                let add = add_y * stride + x * 4;
                let sub = sub_y * stride + x * 4;
                for c in 0..4 {
                    sum[c] = sum[c].saturating_add(tmp[add + c] as u32);
                    sum[c] = sum[c].saturating_sub(tmp[sub + c] as u32);
                }
            }
        }
    }
    unpremultiply_rgba_in_place(rgba);
}

/// Upload an RGBA8 buffer to Slint.
#[allow(dead_code)]
pub fn rgba_to_slint_image(rgba: &[u8], width: u32, height: u32) -> slint::Image {
    let buffer =
        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba, width, height);
    slint::Image::from_rgba8(buffer)
}

/// Validate an extension against [`SUPPORTED_EXTENSIONS`] (used by tests/settings UI).
pub fn is_supported_extension(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| SUPPORTED_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_rgba(w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
        let mut v = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..w * h {
            v.extend_from_slice(&color);
        }
        v
    }

    #[test]
    fn brightness_scales_rgb_and_keeps_alpha() {
        let mut px = vec![100, 50, 200, 128, 255, 10, 0, 255];
        apply_brightness(&mut px, 0.5);
        assert_eq!(&px[0..4], &[50, 25, 100, 128]);
        assert_eq!(&px[4..8], &[128, 5, 0, 255]);
        apply_brightness(&mut px, 1.5);
        assert_eq!(px[3], 128);
    }

    #[test]
    fn box_blur_smooths_a_hard_edge_and_keeps_alpha() {
        let (w, h) = (16u32, 4u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _y in 0..h {
            for x in 0..w {
                if x < 8 {
                    rgba.extend_from_slice(&[0, 0, 0, 255]);
                } else {
                    rgba.extend_from_slice(&[255, 255, 255, 255]);
                }
            }
        }
        box_blur_rgba(&mut rgba, w as usize, h as usize, 2, 2);
        // Pixels near the edge are now intermediate values rather than pure black/white.
        let at = |x: u32, y: u32| rgba[((y * w + x) * 4) as usize];
        assert!(at(7, 0) > 0 && at(7, 0) < 255, "edge pixel {}", at(7, 0));
        assert!(at(8, 0) > 0 && at(8, 0) < 255, "edge pixel {}", at(8, 0));
        assert!(rgba.chunks_exact(4).all(|p| p[3] == 255));
    }

    #[test]
    fn box_blur_keeps_transparent_edges_clean_and_keeps_partial_alpha() {
        let (w, h) = (16u32, 4u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _y in 0..h {
            for x in 0..w {
                if x < 8 {
                    rgba.extend_from_slice(&[0, 0, 0, 0]);
                } else {
                    rgba.extend_from_slice(&[255, 255, 255, 255]);
                }
            }
        }
        box_blur_rgba(&mut rgba, w as usize, h as usize, 2, 2);
        let mut partial = 0;
        for px in rgba.chunks_exact(4) {
            if px[3] == 0 {
                continue;
            }
            assert!(
                px[0] >= 230 && px[1] >= 230 && px[2] >= 230,
                "blurred white edge must not pick up dark RGB from transparent pixels: {px:?}"
            );
            if px[3] < 255 {
                partial += 1;
            }
        }
        assert!(partial > 0, "edge should have partially transparent pixels");
        assert!(rgba.chunks_exact(4).any(|p| p[3] == 0));
    }

    #[test]
    fn alpha_weighted_downsample_avoids_dark_halo() {
        // Three transparent pixels and one opaque white pixel in a 2x2 cell.
        let src = vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255];
        let out = downsample_2x(&src, 2, 2, 1, 1);
        assert_eq!(out[3], 64);
        assert!(
            out[0] >= 250 && out[1] >= 250 && out[2] >= 250,
            "downsampled straight RGB should stay white, got {:?}",
            &out[..4]
        );
    }

    #[test]
    fn fit_within_resizes_transparent_images_without_dark_fringes() {
        let (w, h) = (40u32, 20u32);
        let mut img = RgbaImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let px = if x < 20 {
                    [0, 0, 0, 0]
                } else {
                    [255, 255, 255, 255]
                };
                img.put_pixel(x, y, image::Rgba(px));
            }
        }
        let resized = fit_within(DynamicImage::ImageRgba8(img), 20);
        assert_eq!(resized.dimensions(), (20, 10));
        let mut partial = 0;
        for px in resized.pixels() {
            if px[3] == 0 {
                continue;
            }
            assert!(
                px[0] >= 230 && px[1] >= 230 && px[2] >= 230,
                "resized white edge must not darken next to transparency: {px:?}"
            );
            if px[3] < 255 {
                partial += 1;
            }
        }
        assert!(
            partial > 0,
            "downscale should interpolate across the alpha edge"
        );
        assert!(resized.pixels().any(|p| p[3] == 0));
        assert!(resized.pixels().any(|p| p[3] == 255));
    }

    fn transparent_sample_png() -> Vec<u8> {
        let mut img = RgbaImage::new(4, 2);
        for y in 0..2 {
            for x in 0..4 {
                let px = match x {
                    0 | 1 => [0, 0, 0, 0],
                    2 => [200, 100, 50, 128],
                    _ => [200, 100, 50, 255],
                };
                img.put_pixel(x, y, image::Rgba(px));
            }
        }
        let mut out = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut out);
        DynamicImage::ImageRgba8(img)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn png_alpha_survives_decode_and_processing() {
        let raw = decode_background_bytes(&transparent_sample_png()).unwrap();
        assert_eq!((raw.frames[0].width, raw.frames[0].height), (4, 2));
        let rgba = &raw.frames[0].rgba;
        assert_eq!(&rgba[0..4], &[0, 0, 0, 0]);
        assert_eq!(rgba[2 * 4 + 3], 128);
        assert_eq!(rgba[3 * 4 + 3], 255);

        let frames = process_background_buffers(&raw, 1.0, 0.0, false, false);
        let out = frames[0].buffer.as_slice();
        assert_eq!(out[0].a, 0);
        assert_eq!(out[2].a, 128);
        assert_eq!((out[2].r, out[2].g, out[2].b), (200, 100, 50));
        assert_eq!(out[3].a, 255);

        // Brightness changes RGB but never forces alpha to opaque.
        let frames = process_background_buffers(&raw, 0.5, 0.0, false, false);
        let dim = frames[0].buffer.as_slice();
        assert_eq!(dim[2].a, 128);
        assert_eq!(dim[0].a, 0);
        assert_eq!(dim[2].r, 100);
    }

    #[test]
    fn box_blur_radius_zero_is_noop() {
        let mut rgba = solid_rgba(4, 4, [10, 20, 30, 255]);
        let before = rgba.clone();
        box_blur_rgba(&mut rgba, 4, 4, 0, 3);
        assert_eq!(rgba, before);
    }

    #[test]
    fn supported_extensions_case_insensitive() {
        assert!(is_supported_extension("C:/pics/a.PNG"));
        assert!(is_supported_extension("C:/pics/a.gif"));
        assert!(is_supported_extension("a.jpeg"));
        assert!(!is_supported_extension("a.txt"));
        assert!(!is_supported_extension("noext"));
    }

    fn sample_png() -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(4, 2, image::Rgba([200, 100, 50, 255]));
        let mut out = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut out);
        DynamicImage::ImageRgba8(img)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn decodes_still_and_respects_brightness() {
        let bytes = sample_png();
        let raw = decode_background_bytes(&bytes).unwrap();
        assert!(!raw.animated);
        assert_eq!(raw.frames.len(), 1);
        assert_eq!((raw.frames[0].width, raw.frames[0].height), (4, 2));
        let frames = process_background(&raw, 0.5, 0.0, false, false);
        assert_eq!(frames.len(), 1);
        // Verify processing via the pure brightness helper path already covered; the slint image
        // cannot be read back portably, so just check metadata/size sanity here.
        assert_eq!(raw.frames[0].rgba.len(), 4 * 2 * 4);
    }

    fn sample_gif() -> Vec<u8> {
        // Build a tiny two-frame GIF using the image crate encoder.
        let mut gif_bytes = Vec::new();
        {
            let mut cursor = std::io::Cursor::new(&mut gif_bytes);
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut cursor);
            encoder
                .set_repeat(image::codecs::gif::Repeat::Infinite)
                .unwrap();
            for color in [[255u8, 0, 0, 255], [0u8, 0, 255, 255]] {
                let frame = image::RgbaImage::from_pixel(6, 6, image::Rgba(color));
                encoder
                    .encode_frame(image::Frame::from_parts(
                        frame,
                        0,
                        0,
                        image::Delay::from_numer_denom_ms(80, 1),
                    ))
                    .unwrap();
            }
        }
        gif_bytes
    }

    #[test]
    fn worker_processes_animated_backgrounds_off_the_ui_thread() {
        let dir = std::env::temp_dir().join(format!("aira-bg-worker-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("anim.gif");
        std::fs::write(&path, sample_gif()).unwrap();
        let (req_tx, req_rx) = std::sync::mpsc::channel::<BackgroundRequest>();
        let (res_tx, res_rx) = std::sync::mpsc::channel::<BackgroundResponse>();
        let worker = std::thread::spawn(move || run_worker(req_rx, res_tx));
        req_tx
            .send(BackgroundRequest {
                seq: 1,
                path: path.to_string_lossy().into_owned(),
                brightness: 1.0,
                blur: 0.0,
                mirror_x: false,
                mirror_y: false,
            })
            .unwrap();
        let response = res_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker response");
        assert_eq!(response.seq, 1);
        let processed = response.result.expect("GIF processed");
        assert!(processed.animated);
        assert_eq!(processed.frames.len(), 2);
        assert!((processed.aspect.unwrap() - 1.0).abs() < 0.001);

        // Animated backgrounds re-decode on a rare brightness/blur change instead of retaining
        // a second raw copy; static photos keep the cached raw frame.
        req_tx
            .send(BackgroundRequest {
                seq: 2,
                path: path.to_string_lossy().into_owned(),
                brightness: 0.75,
                blur: 2.0,
                mirror_x: true,
                mirror_y: false,
            })
            .unwrap();
        let response = res_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker reprocess response");
        assert_eq!(response.seq, 2);
        assert_eq!(response.params, (0.75, 2.0));
        assert_eq!(response.mirror, (true, false));
        assert!(response.result.is_ok());

        // Missing path reports an error instead of panicking the worker.
        req_tx
            .send(BackgroundRequest {
                seq: 3,
                path: dir.join("missing.png").to_string_lossy().into_owned(),
                brightness: 1.0,
                blur: 0.0,
                mirror_x: false,
                mirror_y: false,
            })
            .unwrap();
        let response = res_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker error response");
        assert_eq!(response.seq, 3);
        assert!(response.result.is_err());

        drop(req_tx);
        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn installed_processed_frames_expose_aspect_and_animation_state() {
        let dir = std::env::temp_dir().join(format!("aira-bg-install-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("anim.gif");
        std::fs::write(&path, sample_gif()).unwrap();
        let raw = load_raw_background(&path).unwrap();
        let frames = process_background(&raw, 1.0, 0.0, false, false);
        let mut state = BackgroundState::default();
        assert!(!state.is_active());
        assert!(!state.should_animate());
        state.install_loaded(
            path.to_string_lossy().into_owned(),
            (1.0, 0.0),
            (false, false),
            frames,
            Some(1.0),
            true,
        );
        assert!(state.is_active());
        assert!(state.should_animate());
        assert_eq!(state.frame_count(), 2);
        assert_eq!(state.aspect_ratio(), Some(1.0));
        assert!(state.error.is_none());
        state.clear();
        assert!(!state.is_active());
        assert!(!state.should_animate());
        assert!(state.aspect_ratio().is_none());
        state.install_error("missing.png".into(), "file not found".into());
        assert!(!state.is_active());
        assert_eq!(state.error.as_deref(), Some("file not found"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn animated_state_advances_frames_on_delay() {
        let dir = std::env::temp_dir().join(format!("aira-bg-gif-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("anim.gif");
        std::fs::write(&path, sample_gif()).unwrap();
        let mut settings = AppearanceSettings::default();
        settings.background_image = path.to_string_lossy().into_owned();
        settings.background_opacity = 0.9;
        let mut state = BackgroundState::default();
        assert!(state.apply(&settings));
        assert!(state.is_animated);
        assert_eq!(state.frame_count(), 2);
        assert_eq!(state.current_index(), 0);
        // Not enough time elapsed -> stays on frame 0.
        assert!(matches!(
            state.tick(Instant::now() + Duration::from_millis(20)),
            TickResult::Idle
        ));
        // After the 80ms frame delay the tick advances and wraps around.
        let later = Instant::now() + Duration::from_millis(120);
        assert!(matches!(state.tick(later), TickResult::Frame(_)));
        assert_eq!(state.current_index(), 1);
        let later2 = later + Duration::from_millis(120);
        assert!(matches!(state.tick(later2), TickResult::Frame(_)));
        assert_eq!(state.current_index(), 0);
        // Re-parameterising brightness reuses decoded frames and resets to frame 0.
        settings.background_brightness = 1.3;
        assert!(state.apply(&settings));
        assert_eq!(state.frame_count(), 2);
        assert_eq!(state.current_index(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decodes_animated_gif_frames_and_delays() {
        let gif_bytes = sample_gif();
        assert_eq!(&gif_bytes[..6], b"GIF89a");
        let raw = decode_background_bytes(&gif_bytes).unwrap();
        assert!(raw.animated);
        assert_eq!(raw.frames.len(), 2);
        assert!(raw.frames.iter().all(|f| f.delay_ms == 80));
        let frames = process_background(&raw, 1.0, 5.0, false, false);
        assert_eq!(frames.len(), 2);
    }

    #[test]
    fn mirror_flips_pixels_horizontally_vertically_and_combines() {
        // 3x2 image with pixel color encoding (x, y): r = 10 + x, g = 20 + y, b = 30, a = 255.
        let make = |w: u32, h: u32| {
            let mut px = Vec::new();
            for y in 0..h {
                for x in 0..w {
                    px.extend_from_slice(&[(10 + x) as u8, (20 + y) as u8, 30, 255]);
                }
            }
            px
        };
        let px_at = |rgba: &[u8], w: usize, x: usize, y: usize| {
            let i = (y * w + x) * 4;
            (rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3])
        };
        let original = make(3, 2);
        let mut h = original.clone();
        flip_rgba_horizontal(&mut h, 3, 2);
        assert_eq!(px_at(&h, 3, 0, 0), (12, 20, 30, 255));
        assert_eq!(px_at(&h, 3, 2, 0), (10, 20, 30, 255));
        assert_eq!(px_at(&h, 3, 0, 1), (12, 21, 30, 255));
        assert_eq!(px_at(&h, 3, 1, 0), (11, 20, 30, 255));
        // Symmetric for 3 columns: flipping twice restores the source.
        flip_rgba_horizontal(&mut h, 3, 2);
        assert_eq!(h, original);

        let mut v = original.clone();
        flip_rgba_vertical(&mut v, 3, 2);
        assert_eq!(px_at(&v, 3, 0, 0), (10, 21, 30, 255));
        assert_eq!(px_at(&v, 3, 0, 1), (10, 20, 30, 255));
        flip_rgba_vertical(&mut v, 3, 2);
        assert_eq!(v, original);

        let mut both = original.clone();
        flip_rgba_horizontal(&mut both, 3, 2);
        flip_rgba_vertical(&mut both, 3, 2);
        assert_eq!(px_at(&both, 3, 0, 0), (12, 21, 30, 255));
        assert_eq!(px_at(&both, 3, 2, 1), (10, 20, 30, 255));
        // Degenerate dimensions are no-ops rather than out-of-bounds reads.
        let mut tiny = vec![1, 2, 3, 4];
        flip_rgba_horizontal(&mut tiny, 1, 1);
        flip_rgba_vertical(&mut tiny, 1, 1);
        assert_eq!(tiny, vec![1, 2, 3, 4]);
    }

    #[test]
    fn processed_buffers_honour_mirror_flags() {
        let raw = RawBackground {
            frames: vec![RawFrame {
                width: 2,
                height: 1,
                // Left pixel red, right pixel blue.
                rgba: vec![255, 0, 0, 255, 0, 0, 255, 255],
                delay_ms: 0,
            }],
            animated: false,
        };
        let normal = process_background_buffers(&raw, 1.0, 0.0, false, false);
        let buf = normal[0].buffer.as_slice();
        assert_eq!((buf[0].r, buf[0].b), (255, 0));
        assert_eq!((buf[1].r, buf[1].b), (0, 255));

        let flipped = process_background_buffers(&raw, 1.0, 0.0, true, false);
        let buf = flipped[0].buffer.as_slice();
        assert_eq!((buf[0].r, buf[0].b), (0, 255));
        assert_eq!((buf[1].r, buf[1].b), (255, 0));

        let flipped_v = process_background_buffers(&raw, 1.0, 0.0, false, true);
        let buf = flipped_v[0].buffer.as_slice();
        // One row: vertical mirror is a no-op for a 2x1 image, aspect unchanged.
        assert_eq!((buf[0].r, buf[0].b), (255, 0));
    }

    #[test]
    fn background_state_reprocesses_when_mirror_toggles_change() {
        let dir = std::env::temp_dir().join(format!("aira-bg-mirror-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("photo.png");
        std::fs::write(&path, sample_png()).unwrap();
        let mut settings = AppearanceSettings::default();
        settings.background_image = path.to_string_lossy().into_owned();
        let mut state = BackgroundState::default();
        assert!(state.apply(&settings));
        // Unchanged mirror flags do not reprocess or prompt a UI push.
        assert!(!state.apply(&settings));
        settings.background_mirror_x = true;
        assert!(state.apply(&settings));
        assert!(!state.apply(&settings));
        settings.background_mirror_y = true;
        assert!(state.apply(&settings));
        assert!(!state.apply(&settings));
        // Both axes together with brightness/blur still produce a valid frame.
        settings.background_brightness = 1.25;
        settings.background_blur = 4.0;
        assert!(state.apply(&settings));
        assert!(state.is_active());
        assert!((state.aspect_ratio().unwrap() - 2.0).abs() < 0.001);
        // Clearing resets the loaded mirror state; re-picking with the saved flags loads again.
        settings.background_image.clear();
        assert!(state.apply(&settings));
        assert!(!state.is_active());
        settings.background_image = path.to_string_lossy().into_owned();
        assert!(state.apply(&settings));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_applies_settings_reparameterises_and_clears() {
        let dir = std::env::temp_dir().join(format!("aira-bg-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("photo.png");
        std::fs::write(&path, sample_png()).unwrap();
        let mut settings = AppearanceSettings::default();
        settings.background_image = path.to_string_lossy().into_owned();
        settings.background_brightness = 1.0;
        settings.background_blur = 0.0;
        let mut state = BackgroundState::default();
        assert!(state.apply(&settings));
        assert!(state.is_active());
        assert_eq!(state.frame_count(), 1);
        assert!(state.error.is_none());
        // Same params -> no work.
        assert!(!state.apply(&settings));
        assert!((state.aspect_ratio().unwrap() - 2.0).abs() < 0.001);
        // Zoom/position are applied by the Slint layer; they must not re-decode or re-blur
        // frames on every slider tick.
        settings.background_scale = 2.5;
        settings.background_offset_x = 0.75;
        settings.background_offset_y = -0.5;
        assert!(!state.apply(&settings));
        assert_eq!(state.frame_count(), 1);
        // Brightness change re-processes without failing.
        settings.background_brightness = 1.4;
        assert!(state.apply(&settings));
        assert!(state.is_active());
        assert!(
            matches!(
                state.tick(Instant::now() + Duration::from_secs(1)),
                TickResult::Idle
            ),
            "single-frame background must not animate"
        );
        // Missing file keeps error and leaves no stale image.
        settings.background_image = dir.join("missing.png").to_string_lossy().into_owned();
        assert!(state.apply(&settings));
        assert!(!state.is_active());
        assert!(state.error.is_some());
        // Re-applying the same path retries loading once the file appears again.
        std::fs::write(dir.join("missing.png"), sample_png()).unwrap();
        assert!(state.apply(&settings));
        assert!(state.is_active());
        assert!(state.error.is_none());
        settings.background_image.clear();
        assert!(state.apply(&settings));
        assert!(!state.is_active());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gif_tick_preserves_phase_on_fast_ticks_and_resets_after_long_pause() {
        let dir = std::env::temp_dir().join(format!("aira-bg-phase-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("anim.gif");
        std::fs::write(&path, sample_gif()).unwrap();
        let mut settings = AppearanceSettings::default();
        settings.background_image = path.to_string_lossy().into_owned();
        let mut state = BackgroundState::default();
        assert!(state.apply(&settings));
        let start = Instant::now();
        let mut advances = 0;
        // 16 ms UI ticks over one second should yield ~1000/80 = 12 frame advances, not the
        // ~10 fps quantised result of resetting the phase to `now`.
        for step in 1..=63 {
            if matches!(
                state.tick(start + Duration::from_millis(step * 16)),
                TickResult::Frame(_)
            ) {
                advances += 1;
            }
        }
        assert!(
            (11..=13).contains(&advances),
            "advances over ~1s: {advances}"
        );
        // A long pause (hidden window/sleep) restarts the clock instead of fast-forwarding.
        let paused = start + Duration::from_secs(10);
        assert!(matches!(state.tick(paused), TickResult::Frame(_)));
        assert!(matches!(
            state.tick(paused + Duration::from_millis(16)),
            TickResult::Idle
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gif_frame_count_and_raw_memory_are_bounded() {
        let mut gif_bytes = Vec::new();
        {
            let mut cursor = std::io::Cursor::new(&mut gif_bytes);
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut cursor);
            encoder
                .set_repeat(image::codecs::gif::Repeat::Infinite)
                .unwrap();
            for i in 0..(MAX_GIF_FRAMES + 20) {
                let color = [(i % 256) as u8, ((i * 3) % 256) as u8, 20, 255];
                let frame = image::RgbaImage::from_pixel(8, 8, image::Rgba(color));
                encoder
                    .encode_frame(image::Frame::from_parts(
                        frame,
                        0,
                        0,
                        image::Delay::from_numer_denom_ms(40, 1),
                    ))
                    .unwrap();
            }
        }
        let raw = decode_background_bytes(&gif_bytes).unwrap();
        assert!(raw.frames.len() <= MAX_GIF_FRAMES);
        let total: usize = raw.frames.iter().map(|f| f.rgba.len()).sum();
        assert!(total <= MAX_ANIMATED_RAW_BYTES);
        // Fast 40 ms frames are folded into ~70 ms display slots, preserving loop duration.
        assert!(raw.frames.len() < MAX_GIF_FRAMES);
        let total_delay: u32 = raw.frames.iter().map(|f| f.delay_ms).sum();
        assert_eq!(total_delay, MAX_GIF_FRAMES as u32 * 40);
        assert_eq!(raw.frames[0].delay_ms, 80);
    }

    #[test]
    fn worker_retains_raw_cache_for_static_photos_only() {
        let still = decode_background_bytes(&sample_png()).unwrap();
        assert!(retains_raw_cache(&still));
        let gif = decode_background_bytes(&sample_gif()).unwrap();
        assert!(!retains_raw_cache(&gif));
    }

    #[test]
    fn fast_gif_frames_preserve_loop_duration_when_subsampled() {
        let mut gif_bytes = Vec::new();
        {
            let mut cursor = std::io::Cursor::new(&mut gif_bytes);
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut cursor);
            encoder
                .set_repeat(image::codecs::gif::Repeat::Infinite)
                .unwrap();
            for i in 0..6 {
                let frame = image::RgbaImage::from_pixel(4, 4, image::Rgba([i * 40, 0, 0, 255]));
                encoder
                    .encode_frame(image::Frame::from_parts(
                        frame,
                        0,
                        0,
                        image::Delay::from_numer_denom_ms(60, 1),
                    ))
                    .unwrap();
            }
        }
        let raw = decode_background_bytes(&gif_bytes).unwrap();
        assert!(raw.animated);
        assert!(raw.frames.len() < 6);
        let total_delay: u32 = raw.frames.iter().map(|f| f.delay_ms).sum();
        assert_eq!(total_delay, 6 * 60);
        assert!(raw
            .frames
            .iter()
            .all(|f| f.delay_ms >= ANIMATED_MIN_FRAME_MS));
    }

    #[test]
    fn import_background_copies_into_app_data_and_survives_source_removal() {
        let dir = std::env::temp_dir().join(format!("aira-bg-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let src_dir = dir.join("picked");
        let dest_dir = dir.join("app-data").join("backgrounds");
        std::fs::create_dir_all(&src_dir).unwrap();
        let source = src_dir.join("My Photo.PNG");
        std::fs::write(&source, sample_png()).unwrap();
        let imported = import_background_file(&source, &dest_dir).unwrap();
        assert_eq!(imported.parent(), Some(dest_dir.as_path()));
        let name = imported.file_name().unwrap().to_string_lossy().to_string();
        assert!(
            name.starts_with("bg-") && name.ends_with(".png"),
            "name: {name}"
        );
        assert_eq!(std::fs::read(&imported).unwrap(), sample_png());
        // Same content maps to the same stable file (no duplicate copies).
        assert_eq!(
            import_background_file(&source, &dest_dir).unwrap(),
            imported
        );
        // Removing the original picked file does not break the copied background.
        std::fs::remove_dir_all(&src_dir).unwrap();
        let raw = load_raw_background(&imported).unwrap();
        assert_eq!(raw.frames.len(), 1);
        // Missing source surfaces an error instead of storing a broken path.
        assert!(import_background_file(&source, &dest_dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
