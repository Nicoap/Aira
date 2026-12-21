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

const MPV_FORMAT_FLAG: c_int = 3;
const MPV_FORMAT_DOUBLE: c_int = 5;

#[derive(Clone, Debug, Default)]
pub struct PlaybackState {
    pub time: f64,
    pub duration: f64,
    pub paused: bool,
    pub idle: bool,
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
    // Loaded library must outlive the function pointers.
    _lib: Library,
    _not_send_sync: std::marker::PhantomData<*const ()>,
}

// The player is only used from the UI thread. Keeping the marker explicit documents that.
impl MpvPlayer {
    /// Creates an audio-only player (`vo=null`, video track disabled).
    pub fn new() -> Result<Self> {
        Self::new_with_video(false)
    }

    /// Creates a player that renders video in its own mpv window.
    pub fn new_video() -> Result<Self> {
        Self::new_with_video(true)
    }

    fn new_with_video(video: bool) -> Result<Self> {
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

            let ctx = f_create();
            if ctx.is_null() {
                bail!("mpv_create вернул NULL");
            }

            let player = Self {
                ctx,
                f_set_property,
                f_get_prop,
                f_command,
                f_terminate,
                f_error_string,
                _lib: lib,
                _not_send_sync: std::marker::PhantomData,
            };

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
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
            if video {
                opts.push(("vo".into(), "gpu".into()));
                opts.push(("vid".into(), "auto".into()));
                opts.push(("force-window".into(), "yes".into()));
                opts.push(("title".into(), "Aira Video".into()));
                opts.push(("geometry".into(), "960x540".into()));
                opts.push(("keepaspect".into(), "yes".into()));
            } else {
                opts.push(("vo".into(), "null".into()));
                opts.push(("vid".into(), "no".into()));
                opts.push(("force-window".into(), "no".into()));
                // Older googlevideo responses reject missing/open-ended Range with HTTP 403.
                // Format-local URLs are fetched through mpv's own seekable curl stream; the
                // resolver appends `range=0-<clen>` where the API format exposes a length.
            }

            // Opt-in diagnostic logging: AIRA_MPV_LOG=<path> makes libmpv write its log there.
            if let Ok(path) = std::env::var("AIRA_MPV_LOG") {
                if !path.trim().is_empty() {
                    opts.push(("log-file".into(), path));
                    opts.push(("msg-level".into(), "all=v".into()));
                }
            }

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
        if options.is_empty() {
            return self.load(video_url);
        }
        let joined = options.join(",");
        self.command(&["loadfile", video_url, "replace", "-1", &joined])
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

    pub fn state(&self) -> PlaybackState {
        PlaybackState {
            time: self.get_double("time-pos").unwrap_or(0.0),
            duration: self.get_double("duration").unwrap_or(0.0),
            paused: self.get_flag("pause").unwrap_or(true),
            idle: self.get_flag("core-idle").unwrap_or(true),
            eof: self.get_flag("eof-reached").unwrap_or(false),
            volume: self.get_double("volume").unwrap_or(100.0),
        }
    }
}

impl Drop for MpvPlayer {
    fn drop(&mut self) {
        unsafe {
            (self.f_terminate)(self.ctx);
        }
    }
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
