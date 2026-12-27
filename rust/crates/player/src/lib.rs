pub mod dsp;
pub mod queue;

use anyhow::{anyhow, bail, Context, Result};
use libloading::Library;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::{Path, PathBuf};

type MpvHandle = c_void;
type FnCreate = unsafe extern "C" fn() -> *mut MpvHandle;
type FnInit = unsafe extern "C" fn(*mut MpvHandle) -> c_int;
type FnSetStr = unsafe extern "C" fn(*mut MpvHandle, *const c_char, *const c_char) -> c_int;
type FnGetProp = unsafe extern "C" fn(*mut MpvHandle, *const c_char, c_int, *mut c_void) -> c_int;
type FnCommand = unsafe extern "C" fn(*mut MpvHandle, *mut *const c_char) -> c_int;
type FnTerminate = unsafe extern "C" fn(*mut MpvHandle);
type FnErrorString = unsafe extern "C" fn(c_int) -> *const c_char;
type FnRenderCreate =
    unsafe extern "C" fn(*mut *mut c_void, *mut MpvHandle, *mut MpvRenderParam) -> c_int;
type FnRenderSetCallback =
    unsafe extern "C" fn(*mut c_void, Option<unsafe extern "C" fn(*mut c_void)>, *mut c_void);
type FnRenderUpdate = unsafe extern "C" fn(*mut c_void) -> u64;
type FnRender = unsafe extern "C" fn(*mut c_void, *mut MpvRenderParam) -> c_int;
type FnRenderFree = unsafe extern "C" fn(*mut c_void);

const MPV_FORMAT_FLAG: c_int = 3;
const MPV_FORMAT_INT64: c_int = 4;
const MPV_FORMAT_DOUBLE: c_int = 5;

// libmpv render.h constants (MPV_RENDER_API_TYPE_SW).
const MPV_RENDER_PARAM_API_TYPE: c_int = 1;
const MPV_RENDER_PARAM_SW_SIZE: c_int = 17;
const MPV_RENDER_PARAM_SW_FORMAT: c_int = 18;
const MPV_RENDER_PARAM_SW_STRIDE: c_int = 19;
const MPV_RENDER_PARAM_SW_POINTER: c_int = 20;
const MPV_RENDER_UPDATE_FRAME: u64 = 1;
const MAX_VIDEO_FRAME_DIM: u32 = 1280;

/// ffmpeg/libavformat HTTP keep-alive/reconnect options passed through mpv's
/// `stream-lavf-o`. Transient connection resets, EOF before the expected size and
/// retryable HTTP statuses are retried internally instead of surfacing as an abrupt
/// mid-playback stop. `reconnect_at_eof` is intentionally NOT set: it would fight the
/// normal end-of-file handling for finite tracks. Unknown options are ignored by
/// ffmpeg/mpv, so this is safe on older builds.
const LAVF_RECONNECT_OPTIONS: &str =
    "reconnect=1,reconnect_streamed=1,reconnect_delay_max=2,reconnect_on_network_error=1,reconnect_on_http_error=403,408,429,500,502,503,504";

/// Lower than mpv's 60s default so dead connections fail over to the recovery path promptly.
const NETWORK_TIMEOUT_SECS: &str = "15";

#[repr(C)]
struct MpvRenderParam {
    kind: c_int,
    data: *mut c_void,
}

/// One decoded video frame in RGBA8 (alpha 255), ready to upload into Slint's `Image`.
/// Mirrors Kotlin's `VlcVideoFrameSurface` (BGRA frames scaled to max 1280 px, rendered by
/// Compose/Skia inside the Native UI instead of a separate native child window).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Scale a decoded video size so its longest side is at most `max_dim`, preserving aspect.
pub fn scaled_frame_size(width: u32, height: u32, max_dim: u32) -> (u32, u32) {
    if width == 0 || height == 0 || max_dim == 0 {
        return (0, 0);
    }
    let longest = width.max(height);
    if longest <= max_dim {
        return (width, height);
    }
    let scale = max_dim as f64 / longest as f64;
    (
        ((width as f64 * scale).round() as u32).max(1),
        ((height as f64 * scale).round() as u32).max(1),
    )
}

/// Software-render output state for `vo=libmpv` + `MPV_RENDER_API_TYPE_SW`.
struct SoftwareRender {
    ctx: *mut c_void,
    f_update: FnRenderUpdate,
    f_render: FnRender,
    f_free: FnRenderFree,
    storage: Vec<u8>,
    offset: usize,
    rgba: Vec<u8>,
}

impl SoftwareRender {
    fn ensure_buffer(&mut self, width: u32, height: u32) -> usize {
        let len = width as usize * height as usize * 4;
        if self.storage.len() < len + 64 {
            self.storage = vec![0u8; len + 64];
        }
        let base = self.storage.as_ptr() as usize;
        // mpv recommends a 64-byte aligned surface pointer for its fast SIMD paths.
        self.offset = (64 - (base % 64)) % 64;
        len
    }

    fn buf_ptr_mut(&mut self) -> *mut u8 {
        unsafe { self.storage.as_mut_ptr().add(self.offset) }
    }
}

impl Drop for SoftwareRender {
    fn drop(&mut self) {
        unsafe {
            (self.f_free)(self.ctx);
        }
    }
}

unsafe extern "C" fn render_update_noop(_ctx: *mut c_void) {}

#[derive(Clone, Debug, Default)]
pub struct PlaybackState {
    pub time: f64,
    pub duration: f64,
    pub paused: bool,
    pub idle: bool,
    pub buffering: bool,
    pub eof: bool,
    pub volume: f64,
}

pub struct MpvPlayer {
    ctx: *mut MpvHandle,
    f_set_property: FnSetStr,
    f_get_prop: FnGetProp,
    f_command: FnCommand,
    f_terminate: FnTerminate,
    f_error_string: FnErrorString,
    render: Option<SoftwareRender>,
    // Loaded library must outlive the function pointers.
    _lib: Library,
    _not_send_sync: std::marker::PhantomData<*const ()>,
}

// The player is only used from the UI thread. Keeping the marker explicit documents that.
impl MpvPlayer {
    /// Creates an audio-only player (`vo=null`, video track disabled).
    pub fn new() -> Result<Self> {
        Self::new_with_mode(false, None, None)
    }

    /// Creates a player that renders video in its own mpv window (fallback only; the desktop
    /// embeds video in Slint via [`MpvPlayer::new_video_rendered`]).
    pub fn new_video() -> Result<Self> {
        Self::new_with_mode(true, None, None)
    }

    /// Creates a video player whose output is attached to `window_id` (on Windows an HWND).
    /// libmpv creates its video child window inside that window, scaled with black bars to
    /// preserve the video aspect ratio. Legacy fallback path; the desktop prefers
    /// [`MpvPlayer::new_video_rendered`] so video is composed by Slint with UI on top.
    pub fn new_video_embedded(window_id: isize) -> Result<Self> {
        Self::new_with_mode(true, Some(window_id), None)
    }

    /// Creates a video player that renders decoded frames into CPU memory through libmpv's
    /// software render API (`vo=libmpv`). [`MpvPlayer::next_video_frame`] returns RGBA frames
    /// for Slint, matching Kotlin's `VlcVideoFrameSurface` -> Compose canvas pipeline (no
    /// native child HWND, so clipping, rounded corners, z-order and controls work normally).
    pub fn new_video_rendered() -> Result<Self> {
        Self::new_with_mode(true, None, Some(()))
    }

    fn new_with_mode(video: bool, wid: Option<isize>, rendered: Option<()>) -> Result<Self> {
        let software_render = rendered.is_some();
        let path = find_libmpv().context(
            "libmpv-2.dll не найден. Запустите rust/scripts/fetch-mpv.ps1 или задайте AIRA_MPV_DLL",
        )?;
        let lib = unsafe { Library::new(&path) }
            .with_context(|| format!("Не удалось загрузить {}", path.display()))?;

        unsafe {
            let f_create: FnCreate = *lib.get(b"mpv_create\0")?;
            let f_init: FnInit = *lib.get(b"mpv_initialize\0")?;
            let f_set_option: FnSetStr = *lib.get(b"mpv_set_option_string\0")?;
            let f_set_property: FnSetStr = *lib.get(b"mpv_set_property_string\0")?;
            let f_get_prop: FnGetProp = *lib.get(b"mpv_get_property\0")?;
            let f_command: FnCommand = *lib.get(b"mpv_command\0")?;
            let f_terminate: FnTerminate = *lib.get(b"mpv_terminate_destroy\0")?;
            let f_error_string: FnErrorString = *lib.get(b"mpv_error_string\0")?;
            let render_fns = if software_render {
                Some((
                    *lib.get::<FnRenderCreate>(b"mpv_render_context_create\0")?,
                    *lib.get::<FnRenderSetCallback>(b"mpv_render_context_set_update_callback\0")?,
                    *lib.get::<FnRenderUpdate>(b"mpv_render_context_update\0")?,
                    *lib.get::<FnRender>(b"mpv_render_context_render\0")?,
                    *lib.get::<FnRenderFree>(b"mpv_render_context_free\0")?,
                ))
            } else {
                None
            };

            let ctx = f_create();
            if ctx.is_null() {
                bail!("mpv_create вернул NULL");
            }

            let mut player = Self {
                ctx,
                f_set_property,
                f_get_prop,
                f_command,
                f_terminate,
                f_error_string,
                render: None,
                _lib: lib,
                _not_send_sync: std::marker::PhantomData,
            };

            let log_path = std::env::var("AIRA_MPV_LOG")
                .ok()
                .filter(|path| !path.trim().is_empty());
            let opts = if software_render {
                player_options_rendered(log_path)
            } else {
                player_options(video, wid, log_path)
            };

            for (k, v) in &opts {
                let ck = CString::new(k.as_str()).unwrap();
                let cv = CString::new(v.as_str()).unwrap();
                let rc = f_set_option(ctx, ck.as_ptr(), cv.as_ptr());
                if rc < 0 {
                    // Non-fatal: some builds may not know every option.
                    eprintln!("[mpv] option {k}={v} rejected: {}", player.err(rc));
                }
            }

            let rc = f_init(ctx);
            if rc < 0 {
                let msg = player.err(rc);
                f_terminate(ctx);
                bail!("mpv_initialize: {msg}");
            }
            if let Some((f_render_create, f_render_set_cb, f_update, f_render, f_free)) = render_fns
            {
                let api = b"sw\0";
                let mut params = [
                    MpvRenderParam {
                        kind: MPV_RENDER_PARAM_API_TYPE,
                        data: api.as_ptr() as *mut c_void,
                    },
                    MpvRenderParam {
                        kind: 0,
                        data: std::ptr::null_mut(),
                    },
                ];
                let mut rctx: *mut c_void = std::ptr::null_mut();
                let rc = f_render_create(&mut rctx, ctx, params.as_mut_ptr());
                if rc < 0 {
                    let msg = player.err(rc);
                    f_terminate(ctx);
                    bail!("mpv_render_context_create(sw): {msg}");
                }
                f_render_set_cb(rctx, Some(render_update_noop), std::ptr::null_mut());
                player.render = Some(SoftwareRender {
                    ctx: rctx,
                    f_update,
                    f_render,
                    f_free,
                    storage: Vec::new(),
                    offset: 0,
                    rgba: Vec::new(),
                });
            }
            let _ = player.set_volume(100.0);
            Ok(player)
        }
    }

    fn err(&self, rc: c_int) -> String {
        unsafe {
            let p = (self.f_error_string)(rc);
            if p.is_null() {
                format!("error {rc}")
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }

    fn set_property(&self, name: &str, value: &str) -> Result<()> {
        let cn = CString::new(name).unwrap();
        let cv = CString::new(value).map_err(|_| anyhow!("invalid property value"))?;
        let rc = unsafe { (self.f_set_property)(self.ctx, cn.as_ptr(), cv.as_ptr()) };
        if rc < 0 {
            bail!("mpv set {name}={value}: {}", self.err(rc));
        }
        Ok(())
    }

    fn command(&self, args: &[&str]) -> Result<()> {
        let cstrings: Vec<CString> = args
            .iter()
            .map(|a| CString::new(*a).map_err(|_| anyhow!("invalid command arg")))
            .collect::<Result<_>>()?;
        let mut ptrs: Vec<*const c_char> = cstrings.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        let rc = unsafe { (self.f_command)(self.ctx, ptrs.as_mut_ptr()) };
        if rc < 0 {
            bail!("mpv command {:?}: {}", args.first(), self.err(rc));
        }
        Ok(())
    }

    fn get_double(&self, name: &str) -> Option<f64> {
        let cn = CString::new(name).unwrap();
        let mut value: f64 = 0.0;
        let rc = unsafe {
            (self.f_get_prop)(
                self.ctx,
                cn.as_ptr(),
                MPV_FORMAT_DOUBLE,
                &mut value as *mut f64 as *mut c_void,
            )
        };
        if rc < 0 {
            None
        } else {
            Some(value)
        }
    }

    fn get_int64(&self, name: &str) -> Option<i64> {
        let cn = CString::new(name).unwrap();
        let mut value: i64 = 0;
        let rc = unsafe {
            (self.f_get_prop)(
                self.ctx,
                cn.as_ptr(),
                MPV_FORMAT_INT64,
                &mut value as *mut i64 as *mut c_void,
            )
        };
        if rc < 0 {
            None
        } else {
            Some(value)
        }
    }

    fn get_flag(&self, name: &str) -> Option<bool> {
        let cn = CString::new(name).unwrap();
        let mut value: c_int = 0;
        let rc = unsafe {
            (self.f_get_prop)(
                self.ctx,
                cn.as_ptr(),
                MPV_FORMAT_FLAG,
                &mut value as *mut c_int as *mut c_void,
            )
        };
        if rc < 0 {
            None
        } else {
            Some(value != 0)
        }
    }

    pub fn load(&self, url: &str) -> Result<()> {
        self.command(&["loadfile", url, "replace"])
    }

    /// Loads a URL with an optional finite `Range: bytes=0-<end>` header. Some googlevideo
    /// WEB_REMIX URLs reject requests without a finite Range header (HTTP 403).
    pub fn load_with_range(&self, url: &str, range_end: Option<u64>) -> Result<()> {
        let options = range_end.map(|end| format!("http-header-fields=Range: bytes=0-{end}"));
        match options.as_deref() {
            Some(opts) => self.command(&["loadfile", url, "replace", "-1", opts]),
            None => self.load(url),
        }
    }

    /// Loads a video URL together with a separate audio-only URL (YouTube adaptive DASH
    /// formats). When `audio_url` is `None` or equals `video_url`, only the video file
    /// (already muxed) is loaded.
    pub fn load_with_audio(&self, video_url: &str, audio_url: Option<&str>) -> Result<()> {
        self.load_with_audio_range(video_url, None, audio_url, None)
    }

    pub fn load_with_audio_range(
        &self,
        video_url: &str,
        video_range_end: Option<u64>,
        audio_url: Option<&str>,
        audio_range_end: Option<u64>,
    ) -> Result<()> {
        self.load_with_audio_range_from(
            video_url,
            video_range_end,
            audio_url,
            audio_range_end,
            None,
        )
    }

    /// Like [`MpvPlayer::load_with_audio_range`], optionally starting playback at `start_secs`.
    /// Used by mid-track recovery so a reloaded stream resumes at the last known position
    /// instead of flashing/restarting from zero. The `Range` header and external audio file
    /// are preserved unchanged.
    pub fn load_with_audio_range_from(
        &self,
        video_url: &str,
        video_range_end: Option<u64>,
        audio_url: Option<&str>,
        audio_range_end: Option<u64>,
        start_secs: Option<f64>,
    ) -> Result<()> {
        match loadfile_option_string(
            video_url,
            video_range_end,
            audio_url,
            audio_range_end,
            start_secs,
        ) {
            Some(joined) => self.command(&["loadfile", video_url, "replace", "-1", &joined]),
            None => self.load(video_url),
        }
    }

    pub fn stop(&self) -> Result<()> {
        let _ = self.command(&["stop"]);
        Ok(())
    }

    pub fn toggle_pause(&self) -> Result<()> {
        self.command(&["cycle", "pause"])
    }

    pub fn set_paused(&self, paused: bool) -> Result<()> {
        self.set_property("pause", if paused { "yes" } else { "no" })
    }

    pub fn seek_absolute(&self, secs: f64) -> Result<()> {
        let pos = format!("{:.3}", secs.max(0.0));
        self.command(&["seek", &pos, "absolute", "exact"])
    }

    pub fn set_volume(&self, volume_0_100: f64) -> Result<()> {
        let v = format!("{:.1}", volume_0_100.clamp(0.0, 100.0));
        self.set_property("volume", &v)
    }

    pub fn set_mute(&self, muted: bool) -> Result<()> {
        self.set_property("mute", if muted { "yes" } else { "no" })
    }

    pub fn set_rate(&self, rate: f64) -> Result<()> {
        let r = rate.clamp(0.25, 4.0);
        self.set_property("speed", &format!("{r:.3}"))
    }

    /// Show a one-line subtitle/caption over embedded video via mpv's OSD layer. An empty
    /// string clears it. Used for synced lyrics on video tracks, mirroring Kotlin's
    /// `MediaPlayerViewWithSubtitle`.
    pub fn show_subtitle(&self, text: &str) -> Result<()> {
        let cleaned = text.replace(['\r', '\n'], " ");
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            let _ = self.command(&["show-text", "", "1"]);
            Ok(())
        } else {
            self.command(&["show-text", trimmed, "600000"])
        }
    }

    pub fn set_audio_filter(&self, filter: &str) -> Result<()> {
        self.set_property("af", filter)
    }

    pub fn clear_audio_filter(&self) -> Result<()> {
        self.set_property("af", "")
    }

    /// Apply a 10-band graphic equalizer with preamp using mpv's libavfilter graph.
    pub fn set_equalizer(&self, enabled: bool, preamp_db: f32, bands: &[f32; 10]) -> Result<()> {
        const FREQS: [f32; 10] = [
            31.25, 62.5, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
        ];
        if !enabled || (preamp_db.abs() < 0.01 && bands.iter().all(|g| g.abs() < 0.01)) {
            return self.clear_audio_filter();
        }
        let mut filters = Vec::new();
        if preamp_db.abs() > 0.01 {
            filters.push(format!("volume={:.2}dB", preamp_db));
        }
        for (i, gain) in bands.iter().enumerate() {
            if gain.abs() > 0.01 {
                filters.push(format!(
                    "equalizer=f={:.2}:t=q:w=1.0:g={:.2}",
                    FREQS[i], gain
                ));
            }
        }
        if filters.is_empty() {
            self.clear_audio_filter()
        } else {
            self.set_audio_filter(&format!("lavfi=[{}]", filters.join(",")))
        }
    }

    /// Decoded display size of the current video (rotation/aspect applied), if known.
    fn video_display_size(&self) -> Option<(u32, u32)> {
        for (w_key, h_key) in [
            ("dwidth", "dheight"),
            ("video-params/w", "video-params/h"),
            ("width", "height"),
        ] {
            if let (Some(w), Some(h)) = (self.get_int64(w_key), self.get_int64(h_key)) {
                if w > 0 && h > 0 {
                    let rotate = self.get_int64("video-params/rotate").unwrap_or(0).abs() % 180;
                    if rotate == 90 {
                        return Some((h as u32, w as u32));
                    }
                    return Some((w as u32, h as u32));
                }
            }
        }
        None
    }

    /// Render the next decoded video frame to RGBA for Slint when libmpv signals a new frame.
    /// Returns `None` when no new frame is pending or no video is configured yet. Only the
    /// player created with [`MpvPlayer::new_video_rendered`] produces frames here.
    pub fn next_video_frame(&mut self) -> Option<VideoFrame> {
        // `mpv_render_context_update` must be polled every UI tick even before video dimensions
        // are available, otherwise libmpv's core blocks waiting for the render API consumer.
        let (rctx, f_update) = {
            let render = self.render.as_ref()?;
            (render.ctx, render.f_update)
        };
        let flags = unsafe { f_update(rctx) };
        if flags & MPV_RENDER_UPDATE_FRAME == 0 {
            return None;
        }
        let (src_w, src_h) = self.video_display_size()?;
        let render = self.render.as_mut()?;
        let (width, height) = scaled_frame_size(src_w, src_h, MAX_VIDEO_FRAME_DIM);
        if width < 2 || height < 2 {
            return None;
        }
        let len = render.ensure_buffer(width, height);
        let stride = width as usize * 4;
        let size = [width as c_int, height as c_int];
        let mut format = *b"rgb0\0";
        let mut stride_val: usize = stride;
        let buf_ptr = render.buf_ptr_mut();
        let mut params = [
            MpvRenderParam {
                kind: MPV_RENDER_PARAM_SW_SIZE,
                data: size.as_ptr() as *mut c_void,
            },
            MpvRenderParam {
                kind: MPV_RENDER_PARAM_SW_FORMAT,
                data: format.as_mut_ptr() as *mut c_void,
            },
            MpvRenderParam {
                kind: MPV_RENDER_PARAM_SW_STRIDE,
                data: &mut stride_val as *mut usize as *mut c_void,
            },
            MpvRenderParam {
                kind: MPV_RENDER_PARAM_SW_POINTER,
                data: buf_ptr as *mut c_void,
            },
            MpvRenderParam {
                kind: 0,
                data: std::ptr::null_mut(),
            },
        ];
        let rc = unsafe { (render.f_render)(render.ctx, params.as_mut_ptr()) };
        if rc < 0 {
            return None;
        }
        let raw = &render.storage[render.offset..render.offset + len];
        let mut rgba = std::mem::take(&mut render.rgba);
        rgba.clear();
        rgba.extend_from_slice(raw);
        // libmpv "rgb0" leaves the 4th byte undefined; Slint RGBA needs opaque alpha.
        for alpha in rgba.iter_mut().skip(3).step_by(4) {
            *alpha = 255;
        }
        Some(VideoFrame {
            width,
            height,
            rgba,
        })
    }

    /// Return the frame's pixel buffer for reuse on the next render call. Without this every
    /// video frame allocates and frees a full-resolution RGBA buffer (several MB at 720p).
    pub fn recycle_video_frame(&mut self, frame: VideoFrame) {
        if let Some(render) = self.render.as_mut() {
            if frame.rgba.capacity() > render.rgba.capacity() {
                render.rgba = frame.rgba;
            }
        }
    }

    pub fn state(&self) -> PlaybackState {
        let idle = self.get_flag("core-idle").unwrap_or(true);
        PlaybackState {
            time: self.get_double("time-pos").unwrap_or(0.0),
            duration: self.get_double("duration").unwrap_or(0.0),
            paused: self.get_flag("pause").unwrap_or(true),
            idle,
            buffering: idle && self.get_flag("paused-for-cache").unwrap_or(false),
            eof: self.get_flag("eof-reached").unwrap_or(false),
            volume: self.get_double("volume").unwrap_or(100.0),
        }
    }
}

impl Drop for MpvPlayer {
    fn drop(&mut self) {
        // The render context must be freed before the mpv core is destroyed.
        self.render = None;
        unsafe {
            (self.f_terminate)(self.ctx);
        }
    }
}

/// Build the per-file `loadfile` option string (range header, external audio, start offset).
fn loadfile_option_string(
    video_url: &str,
    video_range_end: Option<u64>,
    audio_url: Option<&str>,
    audio_range_end: Option<u64>,
    start_secs: Option<f64>,
) -> Option<String> {
    let external_audio = audio_url.filter(|a| !a.is_empty() && *a != video_url);
    let range_end = match (video_range_end, audio_range_end) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let mut options: Vec<String> = Vec::new();
    if let Some(end) = range_end {
        options.push(format!("http-header-fields=Range: bytes=0-{end}"));
    }
    if let Some(audio) = external_audio {
        let escaped = audio.replace('\\', "\\\\").replace(',', "\\,");
        options.push(format!("audio-file={escaped}"));
    }
    if let Some(start) = start_secs.filter(|s| s.is_finite() && *s >= 0.0) {
        options.push(format!("start={start:.3}"));
    }
    if options.is_empty() {
        None
    } else {
        Some(options.join(","))
    }
}

/// libmpv options for one player instance. Split out so option wiring (wid/audio-only/video
/// OSD) can be unit-tested without loading the DLL.
fn player_options(
    video: bool,
    wid: Option<isize>,
    log_path: Option<String>,
) -> Vec<(String, String)> {
    let mut opts: Vec<(String, String)> = [
        ("config", "no"),
        ("terminal", "no"),
        ("input-default-bindings", "no"),
        ("input-vo-keyboard", "no"),
        ("osc", "no"),
        ("load-scripts", "no"),
        ("ytdl", "no"),
        ("osd-level", "0"),
        ("audio-display", "no"),
        ("idle", "yes"),
        ("keep-open", "no"),
        ("cache", "yes"),
        ("demuxer-max-bytes", "16MiB"),
        ("demuxer-max-back-bytes", "8MiB"),
        ("audio-client-name", "Aira"),
        ("hwdec", "no"),
        ("stream-lavf-o", LAVF_RECONNECT_OPTIONS),
        ("network-timeout", NETWORK_TIMEOUT_SECS),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    if video {
        opts.push(("vo".into(), "gpu".into()));
        opts.push(("vid".into(), "auto".into()));
        opts.push(("force-window".into(), "yes".into()));
        opts.push(("keepaspect".into(), "yes".into()));
        // `osd-level=1` lets explicit `show-text` captions render; the base option above is 0
        // for audio-only players (no OSD at all).
        opts.push(("osd-level".into(), "1".into()));
        // Subtitles over video: synced lyrics are pushed with `show-text`, rendered by the
        // embedded video window itself (same idea as Kotlin's MediaPlayerViewWithSubtitle).
        opts.push(("osd-align-x".into(), "center".into()));
        opts.push(("osd-align-y".into(), "bottom".into()));
        opts.push(("osd-margin-y".into(), "36".into()));
        opts.push(("osd-font-size".into(), "34".into()));
        opts.push(("osd-color".into(), "#FFFFFF".into()));
        opts.push(("osd-border-color".into(), "#000000".into()));
        opts.push(("osd-border-size".into(), "2.5".into()));
        opts.push(("osd-shadow-color".into(), "#000000".into()));
        opts.push(("osd-shadow-offset".into(), "1.5".into()));
        if let Some(hwnd) = wid {
            // On win32 mpv interprets wid as the HWND cast to uint32_t and creates its own
            // child window with that parent, covering it completely (black bars keep aspect).
            // No separate top-level window is created in this mode.
            opts.push(("wid".into(), ((hwnd as usize) as u32).to_string()));
        } else {
            // Fallback detached window (non-Windows or missing main-window handle).
            opts.push(("title".into(), "Aira Video".into()));
            opts.push(("geometry".into(), "960x540".into()));
        }
    } else {
        opts.push(("vo".into(), "null".into()));
        opts.push(("vid".into(), "no".into()));
        opts.push(("force-window".into(), "no".into()));
        // Older googlevideo responses reject missing/open-ended Range with HTTP 403.
        // Format-local URLs are fetched through mpv's own seekable curl stream; the
        // resolver appends `range=0-<clen>` where the API format exposes a length.
    }
    // Opt-in diagnostic logging: AIRA_MPV_LOG=<path> makes libmpv write its log there.
    if let Some(path) = log_path {
        opts.push(("log-file".into(), path));
        opts.push(("msg-level".into(), "all=v".into()));
    }
    opts
}

/// Software-rendered inline video options: libmpv output goes to the render API instead of a
/// native window/child HWND. `video-timing-offset=0` keeps render calls non-blocking; the host
/// UI tick throttles frame uploads instead (Kotlin: max 30 fps).
fn player_options_rendered(log_path: Option<String>) -> Vec<(String, String)> {
    let mut opts: Vec<(String, String)> = [
        ("config", "no"),
        ("terminal", "no"),
        ("input-default-bindings", "no"),
        ("input-vo-keyboard", "no"),
        ("osc", "no"),
        ("load-scripts", "no"),
        ("ytdl", "no"),
        ("osd-level", "0"),
        ("audio-display", "no"),
        ("idle", "yes"),
        ("keep-open", "no"),
        ("cache", "yes"),
        ("demuxer-max-bytes", "16MiB"),
        ("demuxer-max-back-bytes", "8MiB"),
        ("audio-client-name", "Aira"),
        ("hwdec", "no"),
        ("stream-lavf-o", LAVF_RECONNECT_OPTIONS),
        ("network-timeout", NETWORK_TIMEOUT_SECS),
        ("vo", "libmpv"),
        ("vid", "auto"),
        ("sws-fast", "yes"),
        ("video-timing-offset", "0"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    // Opt-in test/CI hook: headless agents often have no WASAPI endpoint, where mpv's audio
    // output init can stall before the first video frame. `AIRA_MPV_AO=null` keeps the full
    // video/audio decode+sync path while discarding audio; production leaves it unset.
    if let Ok(ao) = std::env::var("AIRA_MPV_AO") {
        if !ao.trim().is_empty() {
            opts.push(("ao".into(), ao.trim().to_string()));
        }
    }
    if let Some(path) = log_path {
        opts.push(("log-file".into(), path));
        opts.push(("msg-level".into(), "all=v".into()));
    }
    opts
}

fn find_libmpv() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("AIRA_MPV_DLL") {
        let path = PathBuf::from(p);
        if path.is_file() {
            return Some(path);
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("libmpv-2.dll"));
            candidates.push(dir.join("mpv").join("libmpv-2.dll"));
            // rust/target/debug/aira-desktop.exe -> rust/vendor/mpv/windows-x64/libmpv-2.dll
            if let Some(root) = dir.parent().and_then(|p| p.parent()) {
                candidates.push(root.join("vendor/mpv/windows-x64/libmpv-2.dll"));
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("vendor/mpv/windows-x64/libmpv-2.dll"));
        candidates.push(cwd.join("rust/vendor/mpv/windows-x64/libmpv-2.dll"));
    }
    candidates.into_iter().find(|p| Path::new(p).is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn option<'a>(opts: &'a [(String, String)], key: &str) -> Option<&'a str> {
        opts.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    #[test]
    fn audio_player_disables_video_and_windows() {
        let opts = player_options(false, None, None);
        assert_eq!(option(&opts, "vo"), Some("null"));
        assert_eq!(option(&opts, "vid"), Some("no"));
        assert_eq!(option(&opts, "force-window"), Some("no"));
        assert_eq!(option(&opts, "wid"), None);
    }

    #[test]
    fn embedded_video_passes_wid_as_u32_and_has_no_detached_title() {
        let opts = player_options(true, Some(0x1234_5678), None);
        assert_eq!(option(&opts, "vo"), Some("gpu"));
        assert_eq!(option(&opts, "vid"), Some("auto"));
        assert_eq!(
            option(&opts, "wid"),
            Some("305419896"),
            "win32 wid is the HWND cast to uint32_t"
        );
        assert_eq!(
            option(&opts, "title"),
            None,
            "embedded mode must not configure a separate top-level mpv window"
        );
        assert_eq!(option(&opts, "geometry"), None);
        assert_eq!(option(&opts, "osd-align-x"), Some("center"));
        assert_eq!(option(&opts, "osd-align-y"), Some("bottom"));
    }

    #[test]
    fn detached_video_keeps_window_fallback_options() {
        let opts = player_options(true, None, None);
        assert_eq!(option(&opts, "wid"), None);
        assert_eq!(option(&opts, "title"), Some("Aira Video"));
        assert_eq!(option(&opts, "geometry"), Some("960x540"));
    }

    #[test]
    fn log_path_is_opt_in() {
        let opts = player_options(false, None, Some("C:/tmp/mpv.log".into()));
        assert_eq!(option(&opts, "log-file"), Some("C:/tmp/mpv.log"));
        assert_eq!(option(&opts, "msg-level"), Some("all=v"));
        let opts = player_options(false, None, None);
        assert_eq!(option(&opts, "log-file"), None);
    }

    #[test]
    fn software_rendered_video_has_no_native_window() {
        let opts = player_options_rendered(None);
        assert_eq!(option(&opts, "vo"), Some("libmpv"));
        assert_eq!(option(&opts, "vid"), Some("auto"));
        assert_eq!(option(&opts, "wid"), None);
        assert_eq!(option(&opts, "title"), None);
        assert_eq!(option(&opts, "geometry"), None);
        assert_eq!(option(&opts, "force-window"), None);
        assert_eq!(option(&opts, "sws-fast"), Some("yes"));
        assert_eq!(option(&opts, "video-timing-offset"), Some("0"));
        assert_eq!(option(&opts, "osd-level"), Some("0"));
    }

    #[test]
    fn frame_size_keeps_aspect_and_caps_longest_side() {
        assert_eq!(scaled_frame_size(1920, 1080, 1280), (1280, 720));
        assert_eq!(scaled_frame_size(1080, 1920, 1280), (720, 1280));
        assert_eq!(scaled_frame_size(720, 720, 1280), (720, 720));
        assert_eq!(scaled_frame_size(640, 360, 1280), (640, 360));
        assert_eq!(scaled_frame_size(1000, 500, 1280), (1000, 500));
        assert_eq!(scaled_frame_size(0, 500, 1280), (0, 0));
        assert_eq!(scaled_frame_size(500, 500, 0), (0, 0));
    }

    #[test]
    fn streaming_options_enable_http_reconnect_for_audio_and_video_players() {
        let audio = player_options(false, None, None);
        assert_eq!(option(&audio, "stream-lavf-o"), Some(LAVF_RECONNECT_OPTIONS));
        assert_eq!(option(&audio, "network-timeout"), Some(NETWORK_TIMEOUT_SECS));
        let video = player_options(true, None, None);
        assert_eq!(option(&video, "stream-lavf-o"), Some(LAVF_RECONNECT_OPTIONS));
        let rendered = player_options_rendered(None);
        assert_eq!(option(&rendered, "stream-lavf-o"), Some(LAVF_RECONNECT_OPTIONS));
        assert_eq!(
            option(&rendered, "network-timeout"),
            Some(NETWORK_TIMEOUT_SECS)
        );
        assert!(LAVF_RECONNECT_OPTIONS.contains("reconnect=1"));
        assert!(LAVF_RECONNECT_OPTIONS.contains("reconnect_streamed=1"));
        assert!(
            !LAVF_RECONNECT_OPTIONS.contains("reconnect_at_eof"),
            "reconnect_at_eof would replay completed finite tracks"
        );
    }

    #[test]
    fn loadfile_options_keep_range_audio_and_add_resume_start() {
        let opts = loadfile_option_string(
            "https://x/video",
            Some(1000),
            Some("https://x/audio?a=1,b=2"),
            None,
            Some(42.5),
        )
        .expect("options present");
        assert!(opts.contains("http-header-fields=Range: bytes=0-1000"), "{opts}");
        assert!(opts.contains("audio-file=https://x/audio?a=1\\,b=2"), "{opts}");
        assert!(opts.contains("start=42.500"), "{opts}");

        let resume_only =
            loadfile_option_string("https://x/audio", None, None, None, Some(12.0)).unwrap();
        assert_eq!(resume_only, "start=12.000");

        assert_eq!(
            loadfile_option_string("https://x/audio", None, Some("https://x/audio"), None, None),
            None
        );
        assert_eq!(
            loadfile_option_string("https://x/audio", None, None, None, Some(f64::NAN)),
            None
        );
        assert_eq!(
            loadfile_option_string("https://x/audio", None, None, None, Some(-1.0)),
            None
        );
    }
}
