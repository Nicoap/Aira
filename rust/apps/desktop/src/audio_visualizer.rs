//! Real-audio capture for the Dynamic Island visualizer.
//!
//! The original Kotlin `AudioVisualizer.kt` only read the per-process `IAudioMeterInformation`
//! peak value (no waveform, peak only) and then invented the 4 bands and 48 waveform points
//! synthetically from that peak. On Windows 11 / Server 2022 (build 20348+) WASAPI exposes
//! `ActivateAudioInterfaceAsync` with `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`, which
//! captures the rendered audio of one process tree as real PCM.
//!
//! This module implements that process loopback with raw COM vtable calls (same approach as
//! `platform_win.rs`, no new crates): the target process is our own PID, so only Aira's
//! playback (libmpv runs in-process) is captured — other applications' system output is not.
//! The worker thread publishes a smoothed [`VisualFrame`] every ~33 ms; the UI blends and
//! renders it. If activation/capture fails (older Windows, no render endpoint, service
//! stopped) the status turns `Unavailable`, frames decay to silence and the island simply
//! stays flat — nothing is faked.

use aira_ui::visualizer::{AudioAnalyzer, VisualFrame, VisualizerSensitivity, CAPTURE_SAMPLE_RATE};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Requested process-loopback format: 44.1 kHz stereo signed 16-bit PCM (the format used by
/// Microsoft's ApplicationLoopback sample for this API).
pub const CAPTURE_CHANNELS: usize = 2;
/// Frames published to the UI per second (~30 fps).
pub const PUBLISH_INTERVAL_MS: u64 = 33;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CaptureStatus {
    Starting = 0,
    Capturing = 1,
    Unavailable = 2,
}

impl CaptureStatus {
    #[allow(dead_code)]
    fn from_u8(v: u8) -> Self {
        match v {
            1 => CaptureStatus::Capturing,
            2 => CaptureStatus::Unavailable,
            _ => CaptureStatus::Starting,
        }
    }
}

struct Shared {
    frame: Mutex<VisualFrame>,
    status: AtomicU8,
    error: Mutex<Option<String>>,
    published: AtomicU64,
    /// True while the capture worker thread is alive (including its own retry loop).
    alive: AtomicBool,
    /// Live master + per-frequency sensitivity read by the worker before each analysis.
    sensitivity: Mutex<VisualizerSensitivity>,
}

impl Shared {
    fn new() -> Self {
        Self {
            frame: Mutex::new(VisualFrame::default()),
            status: AtomicU8::new(CaptureStatus::Starting as u8),
            error: Mutex::new(None),
            published: AtomicU64::new(0),
            alive: AtomicBool::new(true),
            sensitivity: Mutex::new(VisualizerSensitivity::default()),
        }
    }

    fn sensitivity(&self) -> VisualizerSensitivity {
        self.sensitivity
            .lock()
            .map(|s| *s)
            .unwrap_or_default()
            .clamped()
    }

    fn publish(&self, frame: VisualFrame) {
        if let Ok(mut slot) = self.frame.lock() {
            *slot = frame;
        }
        self.published.fetch_add(1, Ordering::Relaxed);
    }

    fn zero_frame(&self) {
        if let Ok(mut slot) = self.frame.lock() {
            *slot = VisualFrame::default();
        }
    }

    fn latest(&self) -> VisualFrame {
        self.frame
            .lock()
            .map(|f| *f)
            .unwrap_or_else(|e| *e.into_inner())
    }

    fn set_status(&self, status: CaptureStatus, error: Option<String>) {
        self.status.store(status as u8, Ordering::Relaxed);
        if let Ok(mut slot) = self.error.lock() {
            *slot = error;
        }
    }

    #[allow(dead_code)]
    fn status(&self) -> CaptureStatus {
        CaptureStatus::from_u8(self.status.load(Ordering::Relaxed))
    }

    #[allow(dead_code)]
    fn last_error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|e| e.clone())
    }
}

/// Handle to the Aira-only audio capture worker. Dropping (or `stop_island_capture`) signals
/// the worker and joins it; the worker only exists while the island is visible and playing.
pub struct AudioCapture {
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl AudioCapture {
    /// Start with default (1.0x master, 1.0x each frequency range) sensitivity.
    #[allow(dead_code)]
    pub fn start() -> Self {
        Self::start_with_sensitivity(VisualizerSensitivity::default())
    }

    /// Start the capture worker with live master + per-frequency band sensitivity.
    pub fn start_with_sensitivity(sensitivity: VisualizerSensitivity) -> Self {
        let shared = Arc::new(Shared::new());
        if let Ok(mut slot) = shared.sensitivity.lock() {
            *slot = sensitivity.clamped();
        }
        let stop = Arc::new(AtomicBool::new(false));
        let shared_thread = Arc::clone(&shared);
        let stop_thread = Arc::clone(&stop);
        let join = std::thread::Builder::new()
            .name("aira-island-visualizer".into())
            .spawn(move || capture_thread_main(shared_thread, stop_thread));
        let join = match join {
            Ok(j) => Some(j),
            Err(e) => {
                shared.alive.store(false, Ordering::Relaxed);
                shared.set_status(
                    CaptureStatus::Unavailable,
                    Some(format!("failed to spawn capture thread: {e}")),
                );
                None
            }
        };
        Self { shared, stop, join }
    }

    /// Latest analyzed frame published by the capture worker (zeroes while silent).
    pub fn latest(&self) -> VisualFrame {
        self.shared.latest()
    }

    /// Update master + per-frequency sensitivity live; applied on the next analysis frame.
    pub fn set_sensitivity(&self, sensitivity: VisualizerSensitivity) {
        if let Ok(mut slot) = self.shared.sensitivity.lock() {
            *slot = sensitivity.clamped();
        }
    }

    #[allow(dead_code)]
    pub fn status(&self) -> CaptureStatus {
        self.shared.status()
    }

    /// Human-readable reason of the last capture failure (diagnostics / tests).
    #[allow(dead_code)]
    pub fn last_error(&self) -> Option<String> {
        self.shared.last_error()
    }

    /// Number of frames published so far (diagnostics / tests).
    #[allow(dead_code)]
    pub fn published_frames(&self) -> u64 {
        self.shared.published.load(Ordering::Relaxed)
    }

    /// True while the capture worker thread (or its internal retry loop) is still alive.
    /// The host replaces a handle whose worker died so the visualizer self-heals.
    pub fn is_alive(&self) -> bool {
        self.shared.alive.load(Ordering::Relaxed)
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        self.shared.zero_frame();
    }
}

fn capture_thread_main(shared: Arc<Shared>, stop: Arc<AtomicBool>) {
    struct AliveGuard(Arc<Shared>);
    impl Drop for AliveGuard {
        fn drop(&mut self) {
            self.0.alive.store(false, Ordering::Relaxed);
        }
    }
    let _alive = AliveGuard(Arc::clone(&shared));
    let mut last_logged_error: Option<String> = None;
    while !stop.load(Ordering::Relaxed) {
        let result = run_capture_session(&shared, &stop);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let message = match result {
            Ok(()) => "capture session ended".to_string(),
            Err(e) => e,
        };
        shared.set_status(CaptureStatus::Unavailable, Some(message.clone()));
        shared.zero_frame();
        if last_logged_error.as_deref() != Some(message.as_str()) {
            eprintln!("[island-visualizer] Aira process loopback unavailable: {message}");
            last_logged_error = Some(message);
        }
        // Short interruptible retry backoff: if playback/stream activation races the first
        // capture attempt (or a device change recreates the stream) recover within ~0.4 s
        // instead of leaving the island silent for 1.5 s. Repeated failures keep retrying
        // while the worker is alive.
        for _ in 0..4 {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    shared.zero_frame();
}

/// One activation + capture session for Aira's own process tree. Returns `Ok(())` when `stop`
/// was requested, `Err` when the session failed and should be retried later.
#[cfg(windows)]
fn run_capture_session(shared: &Shared, stop: &AtomicBool) -> Result<(), String> {
    let com = wasapi::ComGuard::init()?;
    let mut session = wasapi::open_session(stop)?;
    shared.set_status(CaptureStatus::Capturing, None);
    static LOGGED_ACTIVE: AtomicBool = AtomicBool::new(false);
    if !LOGGED_ACTIVE.swap(true, Ordering::Relaxed) {
        eprintln!(
            "[island-visualizer] capturing Aira process audio via WASAPI process loopback ({} Hz stereo PCM16)",
            CAPTURE_SAMPLE_RATE
        );
    }

    let debug = std::env::var_os("AIRA_ISLAND_DEBUG").is_some();
    let mut last_debug = Instant::now();
    let mut last_publish = Instant::now();
    let mut got_audio = false;
    while !stop.load(Ordering::Relaxed) {
        let drained = unsafe { wasapi::drain_packets(&session.capture, &mut session.analyzer) }?;
        got_audio |= drained;
        let now = Instant::now();
        let elapsed = now.duration_since(last_publish);
        if elapsed >= Duration::from_millis(PUBLISH_INTERVAL_MS) {
            if !got_audio {
                // Process loopback delivers no packets while the process is silent; feed the
                // ring digital silence so envelopes decay to the exact idle frame.
                let frames = ((elapsed.as_secs_f32() * CAPTURE_SAMPLE_RATE as f32).ceil() as usize)
                    .clamp(1, 4096);
                session.analyzer.push_silence(frames);
            }
            session.analyzer.set_sensitivity(shared.sensitivity());
            let frame = session.analyzer.analyze();
            if debug && now.duration_since(last_debug) >= Duration::from_millis(1000) {
                last_debug = now;
                let bands_max = frame.bands.iter().copied().fold(0.0f32, f32::max);
                let wave_peak = frame
                    .wave
                    .iter()
                    .chain(frame.wave_left.iter())
                    .chain(frame.wave_right.iter())
                    .fold(0.0f32, |m, v| m.max(v.abs()));
                eprintln!(
                    "[island-visualizer] capture tick={} level={:.3} bass={:.3} breath={:.3} bands_max={:.3} wave_peak={:.3} got_audio={}",
                    shared.published.load(Ordering::Relaxed),
                    frame.level,
                    frame.bass,
                    frame.breath,
                    bands_max,
                    wave_peak,
                    got_audio
                );
            }
            shared.publish(frame);
            got_audio = false;
            last_publish = now;
        }
        unsafe { wasapi::wait_packet(session.event, 8) };
    }
    // LoopbackSession::drop stops the client and releases capture before the audio client.
    drop(session);
    drop(com);
    Ok(())
}

#[cfg(not(windows))]
fn run_capture_session(_shared: &Shared, _stop: &AtomicBool) -> Result<(), String> {
    Err("WASAPI process loopback is only available on Windows 11 / Server 2022+".into())
}

// ---------------------------------------------------------------------------
// Windows COM / WASAPI process loopback (raw FFI, no extra crates)
// ---------------------------------------------------------------------------

#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[cfg(windows)]
impl Guid {
    const fn new(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Self {
        Self {
            data1,
            data2,
            data3,
            data4,
        }
    }
}

#[cfg(windows)]
mod wasapi {
    use super::*;
    use std::ffi::c_void;
    use std::ptr;

    type Handle = *mut c_void;
    type Hr = i32;

    const S_OK: Hr = 0;
    const E_NOINTERFACE: Hr = 0x8000_4002u32 as i32;
    const E_POINTER: Hr = 0x8000_4003u32 as i32;
    const COINIT_MULTITHREADED: u32 = 0x0;
    const WAIT_OBJECT_0: u32 = 0x0;

    // AudioClient / AudioCaptureClient constants (audioclient.h).
    const AUDCLNT_SHAREMODE_SHARED: i32 = 0;
    const AUDCLNT_STREAMFLAGS_LOOPBACK: u32 = 0x0002_0000;
    const AUDCLNT_STREAMFLAGS_EVENTCALLBACK: u32 = 0x0004_0000;
    // Required to let the process-loopback virtual device convert its mix to the explicit PCM
    // format we pass to Initialize (same flag set as Microsoft's ApplicationLoopback sample).
    const AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM: u32 = 0x8000_0000;
    const AUDCLNT_BUFFERFLAGS_SILENT: u32 = 0x2;
    const PROCESS_LOOPBACK_DEVICE: &str = "VAD\\Process_Loopback";
    const VT_BLOB: u16 = 0x41;
    const ACTIVATION_TYPE_PROCESS_LOOPBACK: u32 = 1;
    const PROCESS_LOOPBACK_MODE_INCLUDE_TREE: u32 = 0;

    // IID_IAudioClient {1CB9AD4C-DBFA-4C32-B178-C2F568A703B2}
    const IID_IAUDIO_CLIENT: Guid = Guid::new(
        0x1CB9_AD4C,
        0xDBFA,
        0x4C32,
        [0xB1, 0x78, 0xC2, 0xF5, 0x68, 0xA7, 0x03, 0xB2],
    );
    // IID_IAudioCaptureClient {C8ADBD64-E71E-48A0-A4DE-185C395CD317}
    const IID_IAUDIO_CAPTURE_CLIENT: Guid = Guid::new(
        0xC8AD_BD64,
        0xE71E,
        0x48A0,
        [0xA4, 0xDE, 0x18, 0x5C, 0x39, 0x5C, 0xD3, 0x17],
    );
    // IID_IActivateAudioInterfaceCompletionHandler {41D949AB-994A-4582-804F-FA2603459F95}
    const IID_IAUDIO_COMPLETION_HANDLER: Guid = Guid::new(
        0x41D9_49AB,
        0x994A,
        0x4582,
        [0x80, 0x4F, 0xFA, 0x26, 0x03, 0x45, 0x9F, 0x95],
    );

    #[repr(C)]
    struct WaveFormatEx {
        w_format_tag: u16,
        n_channels: u16,
        n_samples_per_sec: u32,
        n_avg_bytes_per_sec: u32,
        n_block_align: u16,
        w_bits_per_sample: u16,
        cb_size: u16,
    }

    #[repr(C)]
    struct AudioClientActivationParams {
        activation_type: u32,
        target_process_id: u32,
        process_loopback_mode: u32,
    }

    #[repr(C)]
    struct PropVariantBlob {
        vt: u16,
        w_reserved1: u16,
        w_reserved2: u16,
        w_reserved3: u16,
        cb_size: u32,
        blob: *mut u8,
    }

    type FnRelease = unsafe extern "system" fn(Handle) -> u32;
    type FnQueryInterface = unsafe extern "system" fn(Handle, *const Guid, *mut Handle) -> Hr;
    type FnAddRef = unsafe extern "system" fn(Handle) -> u32;
    type FnActivateCompleted = unsafe extern "system" fn(Handle, Handle) -> Hr;

    #[repr(C)]
    struct ActivationHandlerVtbl {
        query_interface: FnQueryInterface,
        add_ref: FnAddRef,
        release: FnRelease,
        activate_completed: FnActivateCompleted,
    }

    #[repr(C)]
    struct ActivationHandler {
        vtbl: *const ActivationHandlerVtbl,
        refs: std::sync::atomic::AtomicU32,
        done_event: Handle,
    }

    unsafe extern "system" fn handler_query_interface(
        this: Handle,
        riid: *const Guid,
        out: *mut Handle,
    ) -> Hr {
        if riid.is_null() || out.is_null() {
            return E_POINTER;
        }
        let iid = *riid;
        // IUnknown {00000000-0000-0000-C000-000000000046}, the completion handler itself and
        // IAgileObject {94EA2B94-E9CC-49E0-C0FF-EE64CA8F5B90} are all the same free-threaded
        // object; everything else is unsupported.
        let matches = |g: Guid| {
            g.data1 == iid.data1
                && g.data2 == iid.data2
                && g.data3 == iid.data3
                && g.data4 == iid.data4
        };
        let iunknown = Guid::new(0, 0, 0, [0xC0, 0, 0, 0, 0, 0, 0, 0x46]);
        let iagile = Guid::new(
            0x94EA_2B94,
            0xE9CC,
            0x49E0,
            [0xC0, 0xFF, 0xEE, 0x64, 0xCA, 0x8F, 0x5B, 0x90],
        );
        if matches(iunknown) || matches(IID_IAUDIO_COMPLETION_HANDLER) || matches(iagile) {
            *out = this;
            handler_add_ref(this);
            S_OK
        } else {
            *out = ptr::null_mut();
            E_NOINTERFACE
        }
    }

    unsafe extern "system" fn handler_add_ref(this: Handle) -> u32 {
        let refs = &(*(this as *const ActivationHandler)).refs;
        refs.fetch_add(1, Ordering::SeqCst) + 1
    }

    unsafe extern "system" fn handler_release(this: Handle) -> u32 {
        let refs = &(*(this as *const ActivationHandler)).refs;
        let previous = refs.fetch_sub(1, Ordering::SeqCst);
        if previous == 1 {
            let boxed = Box::from_raw(this as *mut ActivationHandler);
            CloseHandle(boxed.done_event);
            return 0;
        }
        previous - 1
    }

    unsafe extern "system" fn handler_activate_completed(this: Handle, _operation: Handle) -> Hr {
        let event = (*(this as *const ActivationHandler)).done_event;
        if !event.is_null() {
            SetEvent(event);
        }
        S_OK
    }

    static HANDLER_VTABLE: ActivationHandlerVtbl = ActivationHandlerVtbl {
        query_interface: handler_query_interface,
        add_ref: handler_add_ref,
        release: handler_release,
        activate_completed: handler_activate_completed,
    };

    type FnInitialize = unsafe extern "system" fn(
        Handle,
        i32,
        u32,
        i64,
        i64,
        *const WaveFormatEx,
        *const Guid,
    ) -> Hr;
    type FnGetService = unsafe extern "system" fn(Handle, *const Guid, *mut Handle) -> Hr;
    type FnSetEventHandle = unsafe extern "system" fn(Handle, Handle) -> Hr;
    type FnStart = unsafe extern "system" fn(Handle) -> Hr;
    type FnStop = unsafe extern "system" fn(Handle) -> Hr;
    type FnGetBuffer = unsafe extern "system" fn(
        Handle,
        *mut *mut u8,
        *mut u32,
        *mut u32,
        *mut u64,
        *mut u64,
    ) -> Hr;
    type FnReleaseBuffer = unsafe extern "system" fn(Handle, u32) -> Hr;
    type FnGetNextPacketSize = unsafe extern "system" fn(Handle, *mut u32) -> Hr;
    type FnGetActivateResult = unsafe extern "system" fn(Handle, *mut Hr, *mut Handle) -> Hr;

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(reserved: *mut c_void, co_init: u32) -> Hr;
        fn CoUninitialize();
    }

    #[link(name = "mmdevapi")]
    extern "system" {
        fn ActivateAudioInterfaceAsync(
            device_interface_path: *const u16,
            riid: *const Guid,
            activation_params: *mut PropVariantBlob,
            completion_handler: Handle,
            activation_operation: *mut Handle,
        ) -> Hr;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcessId() -> u32;
        fn CreateEventW(
            attrs: *mut c_void,
            manual_reset: i32,
            initial_state: i32,
            name: *const u16,
        ) -> Handle;
        fn SetEvent(event: Handle) -> i32;
        fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    /// COM apartment guard: uninitializes on drop even when opening the stream fails.
    pub(crate) struct ComGuard {
        active: bool,
    }

    impl ComGuard {
        pub fn init() -> Result<Self, String> {
            let hr = unsafe { CoInitializeEx(ptr::null_mut(), COINIT_MULTITHREADED) };
            if hr < 0 {
                return Err(format!("CoInitializeEx(MTA) failed 0x{:08X}", hr as u32));
            }
            Ok(Self { active: true })
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.active {
                self.active = false;
                unsafe { CoUninitialize() };
            }
        }
    }

    pub(crate) struct ComPtr(Handle);

    impl Drop for ComPtr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { release_com(self.0) };
            }
        }
    }

    unsafe fn vtable_slot<F: Copy>(this: Handle, slot: usize) -> F {
        let vtbl = *(this as *const *const *const c_void);
        let entry = *vtbl.add(slot);
        std::mem::transmute_copy(&entry)
    }

    unsafe fn release_com(this: Handle) {
        if this.is_null() {
            return;
        }
        let f: FnRelease = vtable_slot(this, 2);
        let _ = f(this);
    }

    /// Stream returned by a successful process-loopback activation. Field order matters:
    /// `capture` is released before `client`; `Drop` stops the client first.
    pub struct LoopbackSession {
        pub capture: ComPtr,
        pub client: ComPtr,
        pub event: Handle,
        pub analyzer: Box<AudioAnalyzer>,
    }

    impl Drop for LoopbackSession {
        fn drop(&mut self) {
            if !self.client.0.is_null() {
                unsafe {
                    let stop: FnStop = vtable_slot(self.client.0, 11);
                    let _ = stop(self.client.0);
                }
            }
            if !self.event.is_null() {
                unsafe {
                    CloseHandle(self.event);
                }
                self.event = ptr::null_mut();
            }
        }
    }

    fn capture_wave_format() -> WaveFormatEx {
        WaveFormatEx {
            w_format_tag: 1, // WAVE_FORMAT_PCM
            n_channels: CAPTURE_CHANNELS as u16,
            n_samples_per_sec: CAPTURE_SAMPLE_RATE,
            n_avg_bytes_per_sec: CAPTURE_SAMPLE_RATE * CAPTURE_CHANNELS as u32 * 2,
            n_block_align: CAPTURE_CHANNELS as u16 * 2,
            w_bits_per_sample: 16,
            cb_size: 0,
        }
    }

    /// Activate an `IAudioClient` bound to our own process tree's rendered audio via
    /// `ActivateAudioInterfaceAsync("VAD\\Process_Loopback", ...)`. Polls the completion event
    /// in short slices so the capture thread can stop promptly.
    unsafe fn activate_audio_client(stop: &AtomicBool) -> Result<ComPtr, String> {
        let done = CreateEventW(ptr::null_mut(), 0, 0, ptr::null());
        if done.is_null() {
            return Err("CreateEventW failed".into());
        }
        let handler = Box::into_raw(Box::new(ActivationHandler {
            vtbl: &HANDLER_VTABLE,
            refs: std::sync::atomic::AtomicU32::new(1),
            done_event: done,
        })) as Handle;
        // Box::into_raw never returns null for a sized struct.
        let mut params = AudioClientActivationParams {
            activation_type: ACTIVATION_TYPE_PROCESS_LOOPBACK,
            target_process_id: GetCurrentProcessId(),
            process_loopback_mode: PROCESS_LOOPBACK_MODE_INCLUDE_TREE,
        };
        let mut activation_params = PropVariantBlob {
            vt: VT_BLOB,
            w_reserved1: 0,
            w_reserved2: 0,
            w_reserved3: 0,
            cb_size: std::mem::size_of::<AudioClientActivationParams>() as u32,
            blob: &mut params as *mut AudioClientActivationParams as *mut u8,
        };
        let device: Vec<u16> = PROCESS_LOOPBACK_DEVICE
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut operation: Handle = ptr::null_mut();
        let hr = ActivateAudioInterfaceAsync(
            device.as_ptr(),
            &IID_IAUDIO_CLIENT,
            &mut activation_params,
            handler,
            &mut operation,
        );
        if hr < 0 {
            release_com(handler);
            return Err(format!(
                "ActivateAudioInterfaceAsync failed 0x{:08X}",
                hr as u32
            ));
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut signalled = false;
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            // WAIT_OBJECT_0 == 0; with 25 ms slices a user pause never blocks on activation.
            let r = WaitForSingleObject(done, 25);
            if r == WAIT_OBJECT_0 {
                signalled = true;
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        let mut activate_hr: Hr = -1;
        let mut activated: Handle = ptr::null_mut();
        let mut op_hr: Hr = -1;
        if !operation.is_null() {
            let get_result: FnGetActivateResult = vtable_slot(operation, 3);
            op_hr = get_result(operation, &mut activate_hr, &mut activated);
            release_com(operation);
        }
        release_com(handler);
        if !signalled {
            if !activated.is_null() {
                release_com(activated);
            }
            return Err("process loopback activation was cancelled or timed out".into());
        }
        if op_hr < 0 {
            if !activated.is_null() {
                release_com(activated);
            }
            return Err(format!("GetActivateResult failed 0x{:08X}", op_hr as u32));
        }
        if activate_hr < 0 || activated.is_null() {
            if !activated.is_null() {
                release_com(activated);
            }
            return Err(format!(
                "process loopback activation failed 0x{:08X}",
                activate_hr as u32
            ));
        }
        Ok(ComPtr(activated))
    }

    /// Open shared-mode process loopback for this process tree, event-driven, at 44.1 kHz
    /// stereo PCM16.
    pub fn open_session(stop: &AtomicBool) -> Result<LoopbackSession, String> {
        unsafe {
            let client = activate_audio_client(stop)?;
            let format = capture_wave_format();
            let init: FnInitialize = vtable_slot(client.0, 3);
            let hr = init(
                client.0,
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                0,
                0,
                &format,
                ptr::null(),
            );
            if hr < 0 {
                return Err(format!(
                    "IAudioClient::Initialize(process loopback) failed 0x{:08X}",
                    hr as u32
                ));
            }
            let mut capture_ptr: Handle = ptr::null_mut();
            let get_service: FnGetService = vtable_slot(client.0, 14);
            let hr = get_service(client.0, &IID_IAUDIO_CAPTURE_CLIENT, &mut capture_ptr);
            if hr < 0 || capture_ptr.is_null() {
                return Err(format!(
                    "GetService(IAudioCaptureClient) failed 0x{:08X}",
                    hr as u32
                ));
            }
            let capture = ComPtr(capture_ptr);
            let event = CreateEventW(ptr::null_mut(), 0, 0, ptr::null());
            if event.is_null() {
                return Err("CreateEventW for packet notifications failed".into());
            }
            let set_event: FnSetEventHandle = vtable_slot(client.0, 13);
            let hr = set_event(client.0, event);
            if hr < 0 {
                CloseHandle(event);
                return Err(format!("SetEventHandle failed 0x{:08X}", hr as u32));
            }
            let start: FnStart = vtable_slot(client.0, 10);
            let hr = start(client.0);
            if hr < 0 {
                CloseHandle(event);
                return Err(format!("IAudioClient::Start failed 0x{:08X}", hr as u32));
            }
            Ok(LoopbackSession {
                capture,
                client,
                event,
                analyzer: Box::new(AudioAnalyzer::new(CAPTURE_SAMPLE_RATE)),
            })
        }
    }

    /// Drain all pending loopback packets into the analyzer. Returns true if any real (non
    /// silent-flag) audio frames were consumed.
    pub unsafe fn drain_packets(
        capture: &ComPtr,
        analyzer: &mut AudioAnalyzer,
    ) -> Result<bool, String> {
        let mut got_audio = false;
        loop {
            let mut next: u32 = 0;
            let get_next: FnGetNextPacketSize = vtable_slot(capture.0, 5);
            let hr = get_next(capture.0, &mut next);
            if hr < 0 {
                return Err(format!("GetNextPacketSize failed 0x{:08X}", hr as u32));
            }
            if next == 0 {
                break;
            }
            let mut data: *mut u8 = ptr::null_mut();
            let mut frames: u32 = 0;
            let mut flags: u32 = 0;
            let get_buffer: FnGetBuffer = vtable_slot(capture.0, 3);
            let hr = get_buffer(
                capture.0,
                &mut data,
                &mut frames,
                &mut flags,
                ptr::null_mut(),
                ptr::null_mut(),
            );
            if hr < 0 {
                return Err(format!(
                    "IAudioCaptureClient::GetBuffer failed 0x{:08X}",
                    hr as u32
                ));
            }
            if frames > 0 {
                if flags & AUDCLNT_BUFFERFLAGS_SILENT != 0
                    || data.is_null()
                    || (data as usize) % std::mem::align_of::<i16>() != 0
                {
                    analyzer.push_silence(frames as usize);
                } else {
                    let sample_count = frames as usize * CAPTURE_CHANNELS;
                    let pcm = std::slice::from_raw_parts(data as *const i16, sample_count);
                    analyzer.push_interleaved_i16(pcm, CAPTURE_CHANNELS);
                    got_audio = true;
                }
            }
            let release: FnReleaseBuffer = vtable_slot(capture.0, 4);
            let hr = release(capture.0, frames);
            if hr < 0 {
                return Err(format!(
                    "IAudioCaptureClient::ReleaseBuffer failed 0x{:08X}",
                    hr as u32
                ));
            }
        }
        Ok(got_audio)
    }

    /// Wait for the next packet event (or the short poll timeout).
    pub unsafe fn wait_packet(event: Handle, timeout_ms: u32) {
        if !event.is_null() {
            WaitForSingleObject(event, timeout_ms);
        }
    }

    #[cfg(test)]
    mod abi_tests {
        use super::*;

        #[test]
        fn ffi_struct_layouts_match_windows_abi() {
            // PROPVARIANT: 8-byte header, ULONG cbSize, pointer -> 24 bytes on x64.
            #[cfg(target_pointer_width = "64")]
            {
                assert_eq!(std::mem::size_of::<PropVariantBlob>(), 24);
                assert_eq!(std::mem::align_of::<PropVariantBlob>(), 8);
            }
            assert_eq!(std::mem::size_of::<AudioClientActivationParams>(), 12);
            // Same field offsets as the 18-byte WAVEFORMATEX; repr(C) adds two trailing
            // alignment-padding bytes (20 total) that Initialize never reads.
            assert_eq!(std::mem::size_of::<WaveFormatEx>(), 20);
            assert_eq!(std::mem::offset_of!(WaveFormatEx, w_format_tag), 0);
            assert_eq!(std::mem::offset_of!(WaveFormatEx, n_channels), 2);
            assert_eq!(std::mem::offset_of!(WaveFormatEx, n_samples_per_sec), 4);
            assert_eq!(std::mem::offset_of!(WaveFormatEx, n_avg_bytes_per_sec), 8);
            assert_eq!(std::mem::offset_of!(WaveFormatEx, n_block_align), 12);
            assert_eq!(std::mem::offset_of!(WaveFormatEx, w_bits_per_sample), 14);
            assert_eq!(std::mem::offset_of!(WaveFormatEx, cb_size), 16);
            let fmt = capture_wave_format();
            assert_eq!(fmt.w_format_tag, 1);
            assert_eq!(fmt.n_channels, 2);
            assert_eq!(fmt.n_samples_per_sec, 44_100);
            assert_eq!(fmt.n_block_align, 4);
            assert_eq!(fmt.n_avg_bytes_per_sec, 44_100 * 4);
            assert_eq!(fmt.w_bits_per_sample, 16);
            assert_eq!(fmt.cb_size, 0);
            assert_eq!(PROCESS_LOOPBACK_DEVICE.encode_utf16().count(), 20);
        }

        #[test]
        fn loopback_guids_match_sdk_values() {
            assert_eq!(IID_IAUDIO_CLIENT.data1, 0x1CB9_AD4C);
            assert_eq!(IID_IAUDIO_CLIENT.data4[7], 0xB2);
            assert_eq!(IID_IAUDIO_CAPTURE_CLIENT.data1, 0xC8AD_BD64);
            assert_eq!(IID_IAUDIO_CAPTURE_CLIENT.data4[0], 0xA4);
            assert_eq!(IID_IAUDIO_COMPLETION_HANDLER.data1, 0x41D9_49AB);
            assert_eq!(IID_IAUDIO_COMPLETION_HANDLER.data4[7], 0x95);
        }
    }
}

// ---------------------------------------------------------------------------
// Tests: frame storage + opt-in hardware-in-the-loop probe
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use aira_ui::visualizer::{SPECTRUM_BANDS, WAVE_POINTS};

    #[test]
    fn shared_frame_publishes_and_zeroes() {
        let shared = Shared::new();
        assert_eq!(shared.status(), CaptureStatus::Starting);
        assert_eq!(shared.latest(), VisualFrame::default());
        let frame = VisualFrame {
            level: 0.7,
            bass: 0.4,
            breath: 0.3,
            transient: 0.5,
            balance: -0.25,
            bands: [0.2; SPECTRUM_BANDS],
            wave: [0.1; WAVE_POINTS],
            ..VisualFrame::default()
        };
        shared.publish(frame);
        assert_eq!(shared.latest(), frame);
        shared.zero_frame();
        assert_eq!(shared.latest(), VisualFrame::default());
        shared.set_status(CaptureStatus::Unavailable, Some("no device".into()));
        assert_eq!(shared.status(), CaptureStatus::Unavailable);
        assert_eq!(shared.last_error().as_deref(), Some("no device"));
    }

    #[test]
    fn shared_sensitivity_clamps_and_updates_live() {
        let shared = Shared::new();
        assert_eq!(shared.sensitivity(), VisualizerSensitivity::default());
        shared.sensitivity.lock().unwrap().master = 9.0;
        shared.sensitivity.lock().unwrap().bands = [-1.0, 0.5, 1.5, 2.0, 3.5];
        let live = shared.sensitivity();
        assert_eq!(live.master, 3.0);
        assert_eq!(live.bands, [0.2, 0.5, 1.5, 2.0, 3.0]);
        assert_eq!(live.group_gain(0), 3.0 * 0.2);
        assert_eq!(live.group_gain(4), 3.0 * 3.0);
    }

    #[test]
    fn capture_status_round_trips_through_u8() {
        for s in [
            CaptureStatus::Starting,
            CaptureStatus::Capturing,
            CaptureStatus::Unavailable,
        ] {
            assert_eq!(CaptureStatus::from_u8(s as u8), s);
        }
        assert_eq!(CaptureStatus::from_u8(200), CaptureStatus::Starting);
    }

    #[test]
    fn dropping_capture_stops_worker_quickly() {
        let started = Instant::now();
        let capture = AudioCapture::start();
        std::thread::sleep(Duration::from_millis(60));
        drop(capture);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "capture worker must join promptly, took {:?}",
            started.elapsed()
        );
    }
}

#[cfg(all(test, windows))]
mod hardware_probe {
    use super::*;
    use aira_player::MpvPlayer;
    use aira_ui::visualizer::SPECTRUM_BANDS;
    use std::path::Path;

    /// Minimal RIFF/WAVE PCM16 stereo 44.1 kHz file (mpv decodes this header reliably).
    fn write_tone_wav(path: &Path, freq: f32, secs: f32) {
        let sr = CAPTURE_SAMPLE_RATE;
        let frames = (sr as f32 * secs) as usize;
        let data_len = (frames * 4) as u32;
        let mut out = Vec::with_capacity(44 + data_len as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&sr.to_le_bytes());
        out.extend_from_slice(&(sr * 4).to_le_bytes());
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for i in 0..frames {
            let t = i as f32 / sr as f32;
            let s = ((2.0 * std::f32::consts::PI * freq * t).sin() * 0.35 * 32767.0) as i16;
            out.extend_from_slice(&s.to_le_bytes());
            out.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(path, out).expect("write probe wav");
    }

    /// Opt-in hardware probe of the production path: libmpv (the same in-process player Aira
    /// uses) plays a 1 kHz WAV, the WASAPI process-loopback worker captures our own PID, the
    /// analyzer must find the 1 kHz band and a non-flat waveform, and the level must decay to
    /// idle after playback stops. Run with:
    /// `AIRA_MPV_DLL=<path to libmpv-2.dll> cargo test -p aira-desktop --bin aira-desktop
    ///  wasapi_probe -- --ignored --nocapture`
    #[test]
    #[ignore = "requires a Windows audio render endpoint and libmpv (set AIRA_MPV_DLL); hardware probe"]
    fn wasapi_probe_process_loopback_captures_mpv_playback() {
        let dir = std::env::temp_dir().join(format!("aira-vis-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create probe dir");
        let wav = dir.join("tone-1k.wav");
        write_tone_wav(&wav, 1_000.0, 7.0);
        let player = match MpvPlayer::new() {
            Ok(p) => p,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                panic!("libmpv unavailable for the hardware probe (set AIRA_MPV_DLL): {e:#}");
            }
        };
        let capture = AudioCapture::start();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match capture.status() {
                CaptureStatus::Capturing => break,
                CaptureStatus::Unavailable => {
                    let err = capture.last_error();
                    drop(capture);
                    drop(player);
                    let _ = std::fs::remove_dir_all(&dir);
                    panic!("process loopback activation failed: {err:?}");
                }
                CaptureStatus::Starting => {
                    if Instant::now() > deadline {
                        panic!("process loopback activation timed out");
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        let url = wav.to_string_lossy().replace('\\', "/");
        player.load(&url).expect("mpv loadfile probe tone");
        let mut best: Option<VisualFrame> = None;
        let mut playback_started = false;
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(15));
            let f = capture.latest();
            if best.map_or(true, |b| f.level > b.level) {
                best = Some(f);
            }
            if !playback_started {
                let s = player.state();
                playback_started = !s.paused && !s.idle && s.time > 0.15;
            }
            if playback_started && best.map_or(false, |b| b.level > 0.25) {
                break;
            }
        }
        let _ = player.stop();
        drop(player);

        let best = best.expect("captured frames");
        eprintln!(
            "wasapi_probe: frames={} level={:.3} bass={:.3} playback_started={} bands={:?}",
            capture.published_frames(),
            best.level,
            best.bass,
            playback_started,
            best.bands
        );
        assert!(
            playback_started,
            "mpv playback never started within the probe window"
        );
        assert!(
            best.level > 0.2,
            "expected real captured mpv audio level, got {:?} (status {:?}, err {:?})",
            best.level,
            capture.status(),
            capture.last_error()
        );
        let dom = (0..SPECTRUM_BANDS)
            .max_by(|&a, &b| best.bands[a].partial_cmp(&best.bands[b]).unwrap())
            .unwrap();
        eprintln!(
            "wasapi_probe: dominant band={dom} value={:.3} wave_peak={:.3}",
            best.bands[dom],
            best.wave.iter().fold(0.0f32, |m, v| m.max(v.abs()))
        );
        assert!(
            (11..=15).contains(&dom),
            "1 kHz tone should dominate the ~1 kHz band, dominant={dom} bands={:?}",
            best.bands
        );
        assert!(
            best.bands[dom] > 0.35,
            "dominant band too weak: {}",
            best.bands[dom]
        );
        let low_leak = best.bands[..3].iter().copied().fold(0.0f32, f32::max);
        assert!(
            low_leak < 0.08,
            "a clean 1 kHz tone must not light bass bands (leak={low_leak} bands={:?})",
            best.bands
        );
        let wave_peak = best.wave.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!(
            wave_peak > 0.5,
            "captured 1 kHz waveform should be real/non-flat, peak={wave_peak}"
        );

        // After playback stops the capture worker publishes decaying silence.
        let mut decayed = false;
        let stop_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < stop_deadline {
            std::thread::sleep(Duration::from_millis(40));
            let f = capture.latest();
            if f.level < 0.03 && f.bands[dom] < 0.05 {
                decayed = true;
                break;
            }
        }
        eprintln!("wasapi_probe: decayed_after_stop={decayed}");
        assert!(
            decayed,
            "captured level must decay to idle after playback stops"
        );
        drop(capture);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
