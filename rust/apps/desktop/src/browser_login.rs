//! Original-style browser sign-in for YouTube Music.
//!
//! The old Compose client opened an embedded Chromium view on music.youtube.com,
//! let the user complete Google's normal web sign-in, then copied the session
//! cookies into the HTTP client and closed the view. We do the same with the
//! Chromium-based browser already installed on the machine (Edge/Chrome):
//!
//! 1. launch it hidden/offscreen in app mode with a dedicated per-attempt
//!    temporary profile and a loopback DevTools port;
//! 2. wait until the user lands back on music.youtube.com with a logged-in
//!    Google session;
//! 3. read the cookies over the loopback DevTools connection;
//! 4. close the browser so the captured session is not rotated afterwards.
//!
//! Only std + reqwest (already used by the desktop binary) are needed. The
//! DevTools transport is a tiny loopback-only RFC 6455 client.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

// Original Kotlin Config.LOG_IN_URL: open Google's account sign-in directly
// instead of landing on the YouTube Music home page first.
const START_URL: &str = "https://accounts.google.com/ServiceLogin?ltmpl=music&service=youtube&uilel=3&passive=true&continue=https%3A%2F%2Fwww.youtube.com%2Fsignin%3Faction_handle_signin%3Dtrue%26app%3Ddesktop%26hl%3Den%26next%3Dhttps%253A%252F%252Fmusic.youtube.com%252F%26feature%3D__FEATURE__&hl=en";
// Header (56) + original sign-in hint strip (64) in logical pixels; the
// embedded Chromium page is positioned inside the Rust login screen below
// these two rows, like the original Compose WebView below its TopAppBar/hint.
const LOGIN_TOP_INSET_LOGICAL: f64 = 120.0;

struct CancelEntry {
    id: u64,
    flag: Arc<AtomicBool>,
}

static LOGIN_CANCELS: OnceLock<Mutex<Vec<CancelEntry>>> = OnceLock::new();
static NEXT_ATTEMPT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static LOGIN_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct CancelGuard {
    id: u64,
    seq: u64,
    flag: Arc<AtomicBool>,
}

impl CancelGuard {
    fn new(seq: u64) -> Self {
        let id = NEXT_ATTEMPT_ID.fetch_add(1, Ordering::SeqCst);
        // If a newer attempt/close already bumped the epoch before this task
        // even reached CancelGuard::new, it is stale from the very start.
        let stale = seq < LOGIN_EPOCH.load(Ordering::SeqCst);
        let flag = Arc::new(AtomicBool::new(stale));
        if !stale {
            let lock = LOGIN_CANCELS.get_or_init(|| Mutex::new(Vec::new()));
            if let Ok(mut guard) = lock.lock() {
                guard.push(CancelEntry {
                    id,
                    flag: flag.clone(),
                });
            }
        }
        Self { id, seq, flag }
    }

    fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst) || self.seq < LOGIN_EPOCH.load(Ordering::SeqCst)
    }
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if let Some(lock) = LOGIN_CANCELS.get() {
            if let Ok(mut guard) = lock.lock() {
                guard.retain(|entry| entry.id != self.id);
            }
        }
    }
}

/// Abort any in-progress embedded browser sign-in (back button, switching to
/// manual cookies, closing the window, retrying a stalled launch). Safe to
/// call when none is running. Each attempt owns its own token, so an old
/// attempt finishing later can never clear or cancel a newer one.
pub fn cancel_browser_login() {
    if let Some(lock) = LOGIN_CANCELS.get() {
        if let Ok(guard) = lock.lock() {
            for entry in guard.iter() {
                entry.flag.store(true, Ordering::SeqCst);
            }
        }
    }
}

/// Monotonic login-attempt epoch owned by the UI. Calling this cancels every
/// currently registered attempt and invalidates any earlier attempt whose
/// background task has not started yet (closing a race between rapid clicks).
pub fn set_login_attempt_epoch(seq: u64) {
    LOGIN_EPOCH.fetch_max(seq, Ordering::SeqCst);
    cancel_browser_login();
}

/// Chromium-based executables supported for embedded sign-in (CDP + `--app` + `--user-data-dir`).
const SUPPORTED_CHROMIUM_EXES: &[&str] = &[
    "msedge.exe",
    "chrome.exe",
    "chromium.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
    "browser.exe", // Yandex Browser
];

fn is_supported_chromium_exe(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| {
            SUPPORTED_CHROMIUM_EXES
                .iter()
                .any(|known| name.eq_ignore_ascii_case(known))
        })
        .unwrap_or(false)
}

/// Read the `ProgId` value stored under Windows `UrlAssociations\<scheme>\UserChoice`.
fn prog_id_from_user_choice(raw: &str) -> Option<&str> {
    let trimmed = raw.trim().trim_matches('"').trim();
    if trimmed.is_empty() || trimmed.contains('\\') || trimmed.contains('/') {
        return None;
    }
    trimmed.split_whitespace().next()
}

fn expand_env_vars_with<F: Fn(&str) -> Option<String>>(input: &str, lookup: F) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if let Some(rel_end) = input[i + 1..].find('%') {
                let end = i + 1 + rel_end;
                let name = &input[i + 1..end];
                if !name.is_empty() {
                    if let Some(value) = lookup(name) {
                        out.push_str(&value);
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn expand_env_vars(input: &str) -> String {
    expand_env_vars_with(input, |name| std::env::var(name).ok())
}

/// Extract the executable path from a shell `open\command` string such as
/// `"C:\Program Files\...\msedge.exe" --single-argument %1` (quoted or unquoted).
fn exe_from_shell_command(command: &str) -> Option<PathBuf> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw = if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        &rest[..end]
    } else {
        let lower = trimmed.to_ascii_lowercase();
        match lower.find(".exe") {
            Some(idx) => {
                let end = idx + 4;
                let boundary_ok = trimmed[end..]
                    .chars()
                    .next()
                    .map(|c| c.is_whitespace() || c == ',' || c == '"')
                    .unwrap_or(true);
                if boundary_ok {
                    &trimmed[..end]
                } else {
                    trimmed.split_whitespace().next()?
                }
            }
            None => trimmed.split_whitespace().next()?,
        }
    };
    let expanded = expand_env_vars(raw.trim());
    if expanded.is_empty() {
        None
    } else {
        Some(PathBuf::from(expanded))
    }
}

#[cfg(target_os = "windows")]
mod browser_registry {
    use std::ffi::c_void;
    type Hkey = *mut c_void;

    const HKEY_CLASSES_ROOT: isize = 0x8000_0000u32 as i32 as isize;
    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const KEY_READ: u32 = 0x20019;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(
            hkey: Hkey,
            subkey: *const u16,
            options: u32,
            sam: u32,
            result: *mut Hkey,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: Hkey,
            value_name: *const u16,
            reserved: *mut u32,
            ty: *mut u32,
            data: *mut u8,
            cb_data: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: Hkey) -> i32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn read_string(root: Hkey, subkey: &str, value_name: &str) -> Option<String> {
        let sub = wide(subkey);
        let mut key: Hkey = std::ptr::null_mut();
        if unsafe { RegOpenKeyExW(root, sub.as_ptr(), 0, KEY_READ, &mut key) } != 0 {
            return None;
        }
        let name = wide(value_name);
        let name_ptr = if value_name.is_empty() {
            std::ptr::null()
        } else {
            name.as_ptr()
        };
        let mut ty: u32 = 0;
        let mut size: u32 = 0;
        let rc = unsafe {
            RegQueryValueExW(
                key,
                name_ptr,
                std::ptr::null_mut(),
                &mut ty,
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if rc != 0 || size == 0 || size > 64 * 1024 {
            unsafe {
                RegCloseKey(key);
            }
            return None;
        }
        let mut buf = vec![0u8; size as usize + 2];
        let mut cb = buf.len() as u32;
        let rc = unsafe {
            RegQueryValueExW(
                key,
                name_ptr,
                std::ptr::null_mut(),
                &mut ty,
                buf.as_mut_ptr(),
                &mut cb,
            )
        };
        unsafe {
            RegCloseKey(key);
        }
        if rc != 0 {
            return None;
        }
        let units: Vec<u16> = buf
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .take_while(|&unit| unit != 0)
            .collect();
        String::from_utf16(&units).ok()
    }

    pub fn read_hkcu(subkey: &str, value_name: &str) -> Option<String> {
        read_string(HKEY_CURRENT_USER as Hkey, subkey, value_name)
    }

    pub fn read_hkcr(subkey: &str, value_name: &str) -> Option<String> {
        read_string(HKEY_CLASSES_ROOT as Hkey, subkey, value_name)
    }
}

/// Executable of the user's default HTTP/HTTPS browser, when it is a Chromium browser that
/// supports CDP and our isolated `--user-data-dir` sign-in. Non-Chromium defaults (Firefox etc.)
/// return None so callers fall back to Edge/Chrome. Only the executable path is used; the
/// default browser's real profile is never read or modified.
#[cfg(target_os = "windows")]
fn default_chromium_browser_exe() -> Option<PathBuf> {
    let prog_id = browser_registry::read_hkcu(
        r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\https\UserChoice",
        "ProgId",
    )
    .or_else(|| {
        browser_registry::read_hkcu(
            r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\http\UserChoice",
            "ProgId",
        )
    })?;
    let prog_id = prog_id_from_user_choice(&prog_id)?;
    let command = browser_registry::read_hkcr(&format!(r"{prog_id}\shell\open\command"), "")?;
    let exe = exe_from_shell_command(&command)?;
    (is_supported_chromium_exe(&exe) && exe.is_file()).then_some(exe)
}

#[cfg(not(target_os = "windows"))]
fn default_chromium_browser_exe() -> Option<PathBuf> {
    None
}

/// Minimal profile preferences written into each attempt's private profile before Chromium
/// starts. Disables password saving/autofill/notifications/translate at the profile level in
/// addition to command-line flags, while keeping cookies/JavaScript for Google sign-in intact.
fn minimal_profile_preferences() -> serde_json::Value {
    serde_json::json!({
        "credentials_enable_service": false,
        "credentials_enable_autosignin": false,
        "autofill": {
            "enabled": false,
            "profile_enabled": false,
            "credit_card_enabled": false
        },
        "profile": {
            "password_manager_enabled": false,
            "password_manager_leak_detection": false,
            "default_content_setting_values": {
                "notifications": 2
            },
            "exit_type": "Normal",
            "exited_cleanly": true
        },
        "translate": {
            "enabled": false
        },
        "browser": {
            "has_seen_welcome_page": true,
            "check_default_browser": false
        }
    })
}

fn seed_minimal_profile_prefs(profile_dir: &Path) -> std::io::Result<()> {
    let default_dir = profile_dir.join("Default");
    std::fs::create_dir_all(&default_dir)?;
    let prefs_path = default_dir.join("Preferences");
    if prefs_path.exists() {
        return Ok(());
    }
    let bytes = serde_json::to_vec(&minimal_profile_preferences())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
    std::fs::write(prefs_path, bytes)
}

pub fn find_browser() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("AIRA_BROWSER") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    // Prefer the user's default Chromium browser when it supports our embedded sign-in.
    if let Some(default_exe) = default_chromium_browser_exe() {
        return Some(default_exe);
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "windows") {
        if let Ok(pf86) = std::env::var("ProgramFiles(x86)") {
            candidates.push(Path::new(&pf86).join("Microsoft/Edge/Application/msedge.exe"));
            candidates.push(Path::new(&pf86).join("Google/Chrome/Application/chrome.exe"));
        }
        if let Ok(pf) = std::env::var("ProgramFiles") {
            candidates.push(Path::new(&pf).join("Microsoft/Edge/Application/msedge.exe"));
            candidates.push(Path::new(&pf).join("Google/Chrome/Application/chrome.exe"));
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            candidates.push(Path::new(&local).join("Microsoft/Edge/Application/msedge.exe"));
            candidates.push(Path::new(&local).join("Google/Chrome/Application/chrome.exe"));
        }
    } else if cfg!(target_os = "macos") {
        candidates.push(PathBuf::from(
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        ));
        candidates.push(PathBuf::from(
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        ));
        candidates.push(PathBuf::from(
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
        ));
    } else {
        for name in [
            "google-chrome",
            "chromium",
            "chromium-browser",
            "microsoft-edge",
        ] {
            candidates.push(PathBuf::from(name));
        }
    }
    candidates.into_iter().find(|p| {
        if p.components().count() > 1 {
            p.is_file()
        } else {
            // Bare command name on Unix: let the OS resolve it.
            Command::new(p)
                .arg("--version")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        }
    })
}

fn free_loopback_port() -> Result<u16, String> {
    let listener =
        TcpListener::bind(("127.0.0.1", 0)).map_err(|e| format!("no free local port: {e}"))?;
    listener
        .local_addr()
        .map(|a| a.port())
        .map_err(|e| format!("no local port address: {e}"))
}

enum BrowserProcess {
    Std(Child),
    #[cfg(target_os = "windows")]
    Win(embed::WinProcess),
}

impl BrowserProcess {
    fn launch(browser: &Path, args: &[String], hidden_offscreen: bool) -> Result<Self, String> {
        #[cfg(target_os = "windows")]
        if hidden_offscreen {
            return embed::WinProcess::launch(browser, args).map(BrowserProcess::Win);
        }
        let _ = hidden_offscreen;
        let mut cmd = Command::new(browser);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn()
            .map(BrowserProcess::Std)
            .map_err(|e| format!("cannot start browser: {e}"))
    }

    fn pid(&self) -> u32 {
        match self {
            BrowserProcess::Std(child) => child.id(),
            #[cfg(target_os = "windows")]
            BrowserProcess::Win(proc) => proc.pid,
        }
    }

    fn has_exited(&mut self) -> bool {
        match self {
            BrowserProcess::Std(child) => matches!(child.try_wait(), Ok(Some(_)) | Err(_)),
            #[cfg(target_os = "windows")]
            BrowserProcess::Win(proc) => proc.has_exited(),
        }
    }

    fn terminate_tree(&mut self) {
        match self {
            BrowserProcess::Std(child) => {
                let _ = child.kill();
            }
            #[cfg(target_os = "windows")]
            BrowserProcess::Win(proc) => proc.terminate_tree(),
        }
    }

    fn wait_exit(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if self.has_exited() {
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Create a private profile directory for this attempt under `profile_base`.
/// Never deletes an existing profile directory owned by another attempt.
fn create_attempt_profile(profile_base: &Path, attempt_id: u64) -> Result<PathBuf, String> {
    std::fs::create_dir_all(profile_base)
        .map_err(|e| format!("cannot create browser profile base: {e}"))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let dir = profile_base.join(format!(
        "browser-login-session-{}-{}-{}",
        std::process::id(),
        attempt_id,
        stamp
    ));
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create browser profile: {e}"))?;
    Ok(dir)
}

/// Launch the browser, wait for the user to sign in to YouTube Music and
/// return the Cookie header for youtube.com. Each sign-in attempt uses a
/// private profile directory created under `profile_base` and is removed
/// afterwards together with every process of the launched browser.
pub fn run_browser_login(
    profile_base: &Path,
    timeout: Duration,
    host_hwnd: Option<isize>,
    attempt_seq: u64,
) -> Result<String, String> {
    let cancel = CancelGuard::new(attempt_seq);
    if cancel.is_cancelled() {
        return Err("browser sign-in cancelled".to_string());
    }
    let browser = find_browser().ok_or_else(|| {
        "Microsoft Edge or Google Chrome was not found. Install one of them or set AIRA_BROWSER.".to_string()
    })?;
    eprintln!("[login] embedded browser: {}", browser.display());

    let attempt_id = cancel.id;
    let profile_dir = create_attempt_profile(profile_base, attempt_id)?;

    let result = run_browser_login_attempt(
        &browser,
        &profile_dir,
        profile_base,
        timeout,
        host_hwnd,
        &cancel,
        attempt_id,
    );

    // Give browser helper processes a moment to release profile files. Only
    // this attempt's own session directory is removed.
    for _ in 0..25 {
        if std::fs::remove_dir_all(&profile_dir).is_ok() || !profile_dir.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    // Best-effort: remove the base folder only when it is empty; never delete
    // any other attempt's profile.
    let _ = std::fs::remove_dir(profile_base);
    result
}

/// Feature list disabled in the embedded sign-in browser: translations, Edge sidebar/Copilot/
/// shopping/collections/import/sync promos, media router, password manager onboarding, autofill
/// server traffic and feed suggestions. `CalculateNativeWinOcclusion` stays disabled because
/// the window is reparented from an offscreen position and would otherwise defer rendering.
const DISABLED_BROWSER_FEATURES: &[&str] = &[
    "CalculateNativeWinOcclusion",
    "Translate",
    "TranslateUI",
    "msEdgeTranslate",
    "msEdgeTranslateEnabled",
    "msEdgeSidebar",
    "msEdgeSidebarV2",
    "EdgeSidebar",
    "msEdgeCopilot",
    "msEdgeDiscover",
    "msEdgeDiscoverHub",
    "msEdgeShopping",
    "msEdgeShoppingAssistant",
    "msEdgeShoppingAssist",
    "msEdgeCollections",
    "msEdgeOnRampXL",
    "msEdgeWebView2Promotions",
    "msEdgeImportPromo",
    "msEdgeSyncPromo",
    "msEdgeDefaultBrowserPrompt",
    "msImplicitSignin",
    "msEdgeIdentityFRE",
    "MediaRouter",
    "msEdgeMediaRouter",
    "GlobalMediaControls",
    "msEdgeImmersiveReader",
    "msEdgeReadAloud",
    "ExploreSites",
    "InterestFeedContentSuggestions",
    "WebFeed",
    "PasswordManagerOnboarding",
    "PasswordManagerRedesign",
    "PasswordGeneration",
    "AutofillServerCommunication",
    "AutofillEnableAccountWalletStorage",
    "AutofillEnablePayments",
    "OfferNotifications",
];

/// Command-line switches for the minimal embedded sign-in browser. Keeps `--app`, isolated
/// profile, loopback CDP port and offscreen/reparent priming intact; only strips unrelated
/// browser features (passwords, autofill, translate, sync, extensions, promotions, sidebars).
fn browser_args(port: u16, profile_dir: &Path, embed_host: bool) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if embed_host {
        // Keep the app window far offscreen and hidden from the taskbar until
        // it has been reparented into Aira; no separate-window open animation
        // or flicker is ever shown on a monitor.
        args.push("--window-position=-32000,-32000".to_string());
        args.push("--disable-gpu".to_string());
        args.push("--disable-direct-composition".to_string());
    }
    // Hidden/offscreen Chromium windows are otherwise treated as occluded and
    // may defer rendering/navigation by many seconds.
    args.push(format!(
        "--disable-features={}",
        DISABLED_BROWSER_FEATURES.join(",")
    ));
    args.push("--disable-backgrounding-occluded-windows".to_string());
    args.push("--disable-renderer-backgrounding".to_string());
    args.push("--disable-background-timer-throttling".to_string());
    args.push("--disable-translate".to_string());
    args.push(format!("--app={START_URL}"));
    args.push(format!("--user-data-dir={}", profile_dir.display()));
    args.push(format!("--remote-debugging-port={port}"));
    // Strip unrelated browser services; cookies/JS stay on for Google sign-in.
    args.push("--no-first-run".to_string());
    args.push("--no-default-browser-check".to_string());
    args.push("--disable-sync".to_string());
    args.push("--disable-background-mode".to_string());
    args.push("--disable-extensions".to_string());
    args.push("--disable-component-update".to_string());
    args.push("--disable-default-apps".to_string());
    args.push("--disable-background-networking".to_string());
    args.push("--disable-client-side-phishing-detection".to_string());
    args.push("--disable-suggestions-service".to_string());
    args.push("--disable-search-engine-choice-screen".to_string());
    args.push("--disable-save-password-bubble".to_string());
    args.push("--disable-notifications".to_string());
    args.push("--disable-session-crashed-bubble".to_string());
    args.push("--hide-crash-restore-bubble".to_string());
    args.push("--no-service-autorun".to_string());
    args.push("--no-pings".to_string());
    args.push("--metrics-recording-only".to_string());
    args.push("--disable-domain-reliability".to_string());
    args.push("--noerrdialogs".to_string());
    args.push("--window-size=1040,780".to_string());
    args.push("--lang=en".to_string());
    args
}

fn run_browser_login_attempt(
    browser: &Path,
    profile_dir: &Path,
    _profile_base: &Path,
    timeout: Duration,
    host_hwnd: Option<isize>,
    cancel: &CancelGuard,
    attempt_id: u64,
) -> Result<String, String> {
    let port = free_loopback_port()?;
    let embed_host = host_hwnd
        .filter(|&h| h != 0)
        .filter(|_| cfg!(target_os = "windows"));
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(3))
        .no_proxy()
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    if let Err(e) = seed_minimal_profile_prefs(profile_dir) {
        eprintln!("[login] could not seed minimal browser profile prefs: {e}");
    }
    let args = browser_args(port, profile_dir, embed_host.is_some());

    let mut process = BrowserProcess::launch(browser, &args, embed_host.is_some())?;

    let mut tracked_pids = std::collections::HashSet::new();
    tracked_pids.insert(process.pid());
    #[cfg(target_os = "windows")]
    {
        for _ in 0..20 {
            for pid in embed::process_tree(process.pid()) {
                tracked_pids.insert(pid);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    let mut embedded: Option<embed::EmbedState> = None;
    let mut browser_pid: Option<u32> = None;

    let outcome = (|| -> Result<String, String> {
        if let Some(host) = embed_host {
            let hwnd = wait_for_browser_window(
                process.pid(),
                &mut tracked_pids,
                Duration::from_secs(20),
                cancel,
            )
            .ok_or_else(|| {
                if cancel.is_cancelled() {
                    "browser sign-in cancelled".to_string()
                } else {
                    "browser sign-in window did not appear".to_string()
                }
            })?;
            let wpid = embed::window_pid(hwnd);
            browser_pid = Some(wpid);
            tracked_pids.insert(wpid);
            #[cfg(target_os = "windows")]
            for pid in embed::process_tree(wpid) {
                tracked_pids.insert(pid);
            }
            if cancel.is_cancelled() {
                return Err("browser sign-in cancelled".to_string());
            }

            wait_for_cdp_target(port, &client, cancel, Duration::from_secs(20))?;
            if cancel.is_cancelled() {
                return Err("browser sign-in cancelled".to_string());
            }

            // Let Chromium initialize its compositor while the window is still
            // completely offscreen, then reparent, align and only then show
            // the embedded child.
            if !embed::prime_window_offscreen(hwnd) {
                return Err("browser sign-in window was closed".to_string());
            }
            std::thread::sleep(Duration::from_millis(300));
            embed::pump_thread_messages();
            if cancel.is_cancelled() {
                return Err("browser sign-in cancelled".to_string());
            }
            let state = embed::embed_browser_window(hwnd, host, cancel)?;
            embedded = Some(state);
            if cancel.is_cancelled() {
                return Err("browser sign-in cancelled".to_string());
            }
        }

        let root_pid = process.pid();
        wait_for_login(
            port,
            &client,
            &mut process,
            timeout,
            cancel,
            &mut embedded,
            &mut tracked_pids,
            root_pid,
            browser_pid,
            attempt_id,
        )
    })();

    cleanup_browser(
        &mut process,
        &profile_dir,
        embedded.take(),
        host_hwnd.filter(|&h| h != 0),
        &tracked_pids,
        browser_pid,
    );
    outcome
}

#[cfg(target_os = "windows")]
fn wait_for_browser_window(
    root_pid: u32,
    tracked: &mut std::collections::HashSet<u32>,
    timeout: Duration,
    cancel: &CancelGuard,
) -> Option<isize> {
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_cancelled() {
            return None;
        }
        for pid in embed::process_tree(root_pid) {
            tracked.insert(pid);
        }
        if let Some(hwnd) = embed::find_window_for_pids(tracked) {
            return Some(hwnd);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(60));
    }
}

#[cfg(not(target_os = "windows"))]
fn wait_for_browser_window(
    _root_pid: u32,
    _tracked: &mut std::collections::HashSet<u32>,
    _timeout: Duration,
    _cancel: &CancelGuard,
) -> Option<isize> {
    None
}

fn wait_for_cdp_target(
    port: u16,
    client: &reqwest::blocking::Client,
    cancel: &CancelGuard,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let list_url = format!("http://127.0.0.1:{port}/json");
    loop {
        if cancel.is_cancelled() {
            return Err("browser sign-in cancelled".to_string());
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for the browser sign-in page".to_string());
        }
        if let Ok(response) = client.get(&list_url).send() {
            if let Ok(targets) = response.json::<serde_json::Value>() {
                if let Some(list) = targets.as_array() {
                    if list.iter().any(|t| {
                        t.get("type").and_then(|v| v.as_str()) == Some("page")
                            && t.get("webSocketDebuggerUrl")
                                .and_then(|v| v.as_str())
                                .is_some()
                    }) {
                        return Ok(());
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(120));
    }
}

#[allow(clippy::too_many_arguments)]
fn wait_for_login(
    port: u16,
    client: &reqwest::blocking::Client,
    process: &mut BrowserProcess,
    timeout: Duration,
    cancel: &CancelGuard,
    embedded: &mut Option<embed::EmbedState>,
    tracked_pids: &mut std::collections::HashSet<u32>,
    root_pid: u32,
    browser_pid: Option<u32>,
    _attempt_id: u64,
) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    let list_url = format!("http://127.0.0.1:{port}/json");
    loop {
        if cancel.is_cancelled() {
            return Err("browser sign-in cancelled".to_string());
        }
        if embedded.is_none() && process.has_exited() {
            return Err("browser window was closed before sign-in completed".to_string());
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for sign-in in the browser".to_string());
        }
        #[cfg(target_os = "windows")]
        {
            for pid in embed::process_tree(root_pid) {
                tracked_pids.insert(pid);
            }
            if let Some(bp) = browser_pid {
                for pid in embed::process_tree(bp) {
                    tracked_pids.insert(pid);
                }
            }
            embed::pump_thread_messages();
            if let Some(state) = embedded.as_mut() {
                if !state.layout() {
                    return Err("browser sign-in window was closed".to_string());
                }
                state.ensure_focus();
            }
        }
        for _ in 0..5 {
            if cancel.is_cancelled() {
                return Err("browser sign-in cancelled".to_string());
            }
            std::thread::sleep(Duration::from_millis(50));
            #[cfg(target_os = "windows")]
            {
                embed::pump_thread_messages();
                if let Some(state) = embedded.as_mut() {
                    if !state.layout() {
                        return Err("browser sign-in window was closed".to_string());
                    }
                    state.ensure_focus();
                }
            }
        }
        let targets: serde_json::Value = match client.get(&list_url).send().and_then(|r| r.json()) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let Some(page) = find_music_page(&targets) else {
            continue;
        };
        let Some(ws_url) = page.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) else {
            continue;
        };
        let cookies = match cdp_get_cookies(ws_url) {
            Ok(c) => c,
            Err(_) => continue,
        };
        if cookies_logged_in(&cookies) {
            let header = cookie_header(&cookies);
            if !header.is_empty() {
                // Politely ask Chromium to close every process of this profile.
                let _ = cdp_browser_close(ws_url);
                return Ok(header);
            }
        }
    }
}

fn find_music_page(targets: &serde_json::Value) -> Option<&serde_json::Value> {
    targets.as_array()?.iter().find(|t| {
        t.get("type").and_then(|v| v.as_str()) == Some("page")
            && t.get("url")
                .and_then(|v| v.as_str())
                .map(|u| u.starts_with("https://music.youtube.com"))
                .unwrap_or(false)
            && t.get("webSocketDebuggerUrl")
                .and_then(|v| v.as_str())
                .is_some()
    })
}

fn cleanup_browser(
    process: &mut BrowserProcess,
    _profile_dir: &Path,
    embedded: Option<embed::EmbedState>,
    host_hwnd: Option<isize>,
    tracked_pids: &std::collections::HashSet<u32>,
    browser_pid: Option<u32>,
) {
    #[cfg(target_os = "windows")]
    if let Some(state) = embedded.as_ref() {
        state.detach_focus();
    }

    // Kill the entire process tree: Job Object first, then every tracked
    // descendant / the window owner as a belt-and-suspenders fallback.
    process.terminate_tree();
    #[cfg(target_os = "windows")]
    {
        let own_pid = std::process::id();
        let mut pids: Vec<u32> = tracked_pids.iter().copied().collect();
        if let Some(pid) = browser_pid {
            pids.push(pid);
            for p in embed::process_tree(pid) {
                pids.push(p);
            }
        }
        for pid in pids {
            if pid != 0 && pid != own_pid {
                embed::terminate_pid(pid);
            }
        }
    }
    // Remove the embedded container immediately so closing/cancelling the
    // browser sign-in never leaves the browser covering the manual form.
    #[cfg(target_os = "windows")]
    if let Some(state) = embedded {
        embed::destroy_embed_state(state);
    }
    #[cfg(not(target_os = "windows"))]
    let _ = embedded;

    process.wait_exit(Duration::from_secs(2));

    #[cfg(target_os = "windows")]
    embed::pump_thread_messages();

    if let Some(host) = host_hwnd {
        embed::focus_host(host);
    }
}

fn cookie_field<'a>(cookie: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    cookie.get(name).and_then(|v| v.as_str())
}

fn is_youtube_cookie(cookie: &serde_json::Value) -> bool {
    let Some(domain) = cookie_field(cookie, "domain") else {
        return false;
    };
    let domain = domain.trim_start_matches('.').to_ascii_lowercase();
    domain == "youtube.com" || domain.ends_with(".youtube.com")
}

fn safe_cookie_part(value: &str) -> bool {
    !value.is_empty()
        && !value
            .chars()
            .any(|c| c == ';' || c == '\r' || c == '\n' || c == '\0' || (c as u32) < 0x20)
}

pub fn cookies_logged_in(cookies: &[serde_json::Value]) -> bool {
    let has = |name: &str| {
        cookies.iter().any(|c| {
            cookie_field(c, "name") == Some(name)
                && cookie_field(c, "value")
                    .map(|v| !v.is_empty())
                    .unwrap_or(false)
        })
    };
    has("LOGIN_INFO") && (has("SAPISID") || has("__Secure-3PAPISID") || has("__Secure-1PAPISID"))
}

pub fn cookie_header(cookies: &[serde_json::Value]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for cookie in cookies.iter().filter(|c| is_youtube_cookie(c)) {
        let (Some(name), Some(value)) =
            (cookie_field(cookie, "name"), cookie_field(cookie, "value"))
        else {
            continue;
        };
        if !safe_cookie_part(name) || !safe_cookie_part(value) {
            continue;
        }
        let pair = format!("{name}={value}");
        if !parts.iter().any(|p| p == &pair) {
            parts.push(pair);
        }
    }
    parts.join("; ")
}

fn cdp_get_cookies(ws_url: &str) -> Result<Vec<serde_json::Value>, String> {
    let mut ws = WsClient::connect(ws_url)?;
    let response = ws
        .command(1, "Storage.getCookies", serde_json::json!({}))
        .and_then(|r| {
            if let Some(cookies) = r
                .get("result")
                .and_then(|v| v.get("cookies"))
                .and_then(|v| v.as_array())
            {
                return Ok(cookies.clone());
            }
            Err("Storage.getCookies returned no cookies".to_string())
        })
        .or_else(|_| {
            let mut ws = WsClient::connect(ws_url)?;
            let r = ws.command(1, "Network.getAllCookies", serde_json::json!({}))?;
            r.get("result")
                .and_then(|v| v.get("cookies"))
                .and_then(|v| v.as_array())
                .cloned()
                .ok_or_else(|| "Network.getAllCookies returned no cookies".to_string())
        })?;
    Ok(response)
}

fn cdp_browser_close(ws_url: &str) -> Result<(), String> {
    let mut ws = WsClient::connect(ws_url)?;
    let _ = ws.command(99, "Browser.close", serde_json::json!({}));
    Ok(())
}

struct WsClient {
    stream: TcpStream,
    buffered: Vec<u8>,
}

impl WsClient {
    fn connect(ws_url: &str) -> Result<Self, String> {
        let rest = ws_url
            .strip_prefix("ws://")
            .ok_or_else(|| "unsupported DevTools URL".to_string())?;
        let (authority, path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) => (
                h,
                p.parse::<u16>()
                    .map_err(|_| "bad DevTools port".to_string())?,
            ),
            None => (authority, 80u16),
        };
        if host != "127.0.0.1" && host != "localhost" && host != "[::1]" {
            return Err("DevTools endpoint is not loopback".to_string());
        }
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
            .map_err(|e| format!("DevTools connect failed: {e}"))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_nodelay(true);
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .map_err(|e| format!("DevTools handshake write failed: {e}"))?;
        let mut header = Vec::with_capacity(256);
        let mut byte = [0u8; 1];
        while header.len() < 16 * 1024 {
            match stream.read(&mut byte) {
                Ok(1) => {
                    header.push(byte[0]);
                    if header.ends_with(b"\r\n\r\n") {
                        break;
                    }
                }
                Ok(_) => return Err("DevTools handshake closed".to_string()),
                Err(e) => return Err(format!("DevTools handshake read failed: {e}")),
            }
        }
        let header_text = String::from_utf8_lossy(&header);
        if !header_text.starts_with("HTTP/1.1 101") {
            return Err(format!(
                "DevTools upgrade rejected: {}",
                header_text.lines().next().unwrap_or("")
            ));
        }
        Ok(Self {
            stream,
            buffered: Vec::new(),
        })
    }

    fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send_frame(0x1, text.as_bytes())
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | (opcode & 0x0f));
        let len = payload.len();
        if len <= 125 {
            frame.push(0x80 | len as u8);
        } else if len <= 0xffff {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u32)
            .unwrap_or(0x1234_5678);
        let mask = seed.to_le_bytes();
        frame.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        self.stream
            .write_all(&frame)
            .map_err(|e| format!("DevTools frame write failed: {e}"))
    }

    fn read_exact(&mut self, n: usize) -> Result<Vec<u8>, String> {
        let mut out = vec![0u8; n];
        let mut filled = 0;
        if !self.buffered.is_empty() {
            let take = self.buffered.len().min(n);
            out[..take].copy_from_slice(&self.buffered[..take]);
            self.buffered.drain(..take);
            filled = take;
        }
        while filled < n {
            match self.stream.read(&mut out[filled..]) {
                Ok(0) => return Err("DevTools connection closed".to_string()),
                Ok(k) => filled += k,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("DevTools frame read failed: {e}")),
            }
        }
        Ok(out)
    }

    fn read_text(&mut self) -> Result<String, String> {
        let mut message = Vec::new();
        loop {
            let head = self.read_exact(2)?;
            let fin = head[0] & 0x80 != 0;
            let opcode = head[0] & 0x0f;
            let masked = head[1] & 0x80 != 0;
            let mut len = (head[1] & 0x7f) as usize;
            if len == 126 {
                let ext = self.read_exact(2)?;
                len = u16::from_be_bytes([ext[0], ext[1]]) as usize;
            } else if len == 127 {
                let ext = self.read_exact(8)?;
                let mut arr = [0u8; 8];
                arr.copy_from_slice(&ext);
                len = u64::from_be_bytes(arr) as usize;
            }
            if len > 32 * 1024 * 1024 {
                return Err("DevTools frame too large".to_string());
            }
            let mask = if masked {
                Some(self.read_exact(4)?)
            } else {
                None
            };
            let mut payload = if len == 0 {
                Vec::new()
            } else {
                self.read_exact(len)?
            };
            if let Some(mask) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i % 4];
                }
            }
            match opcode {
                0x9 => {
                    // Ping -> Pong with same payload.
                    self.send_frame(0xA, &payload)?;
                    continue;
                }
                0xA => continue,
                0x8 => return Err("DevTools connection closed by browser".to_string()),
                0x1 | 0x2 | 0x0 => {
                    message.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(message)
                            .map_err(|_| "DevTools response was not UTF-8".to_string());
                    }
                }
                _ => continue,
            }
        }
    }

    fn command(
        &mut self,
        id: u64,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let request = serde_json::json!({"id": id, "method": method, "params": params});
        self.send_text(&request.to_string())?;
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            if Instant::now() >= deadline {
                return Err(format!("DevTools command timed out: {method}"));
            }
            let text = self.read_text()?;
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            if value.get("id").and_then(|v| v.as_u64()) != Some(id) {
                continue;
            }
            if let Some(error) = value.get("error") {
                return Err(format!("DevTools {method} failed: {error}"));
            }
            return Ok(value);
        }
    }
}

#[cfg(target_os = "windows")]
mod embed {
    use super::LOGIN_TOP_INSET_LOGICAL;
    use std::collections::HashSet;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::path::Path;
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    type Hwnd = *mut c_void;
    type Handle = *mut c_void;

    #[repr(C)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: Hwnd,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        pt: Point,
        lprivate: u32,
    }

    #[repr(C)]
    struct GuiThreadInfo {
        cb_size: u32,
        flags: u32,
        hwnd_active: Hwnd,
        hwnd_focus: Hwnd,
        hwnd_capture: Hwnd,
        hwnd_menu_owner: Hwnd,
        hwnd_move_size: Hwnd,
        hwnd_caret: Hwnd,
        rc_caret: Rect,
    }

    #[repr(C)]
    struct WndClassW {
        style: u32,
        lpfn_wnd_proc: Option<unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize>,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: Handle,
        h_icon: Handle,
        h_cursor: Handle,
        hbr_background: Handle,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
    }

    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        lp_reserved: *mut u16,
        lp_desktop: *mut u16,
        lp_title: *mut u16,
        dw_x: i32,
        dw_y: i32,
        dw_x_size: i32,
        dw_y_size: i32,
        dw_x_count_chars: i32,
        dw_y_count_chars: i32,
        dw_fill_attribute: u32,
        dw_flags: u32,
        w_show_window: u16,
        cb_reserved2: u16,
        lp_reserved2: *mut u8,
        h_std_input: Handle,
        h_std_output: Handle,
        h_std_error: Handle,
    }

    #[repr(C)]
    struct ProcessInformation {
        h_process: Handle,
        h_thread: Handle,
        dw_process_id: u32,
        dw_thread_id: u32,
    }

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> Handle;
        fn GetCurrentThreadId() -> u32;
        fn SetLastError(code: u32);
        fn GetLastError() -> u32;
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
        fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn TerminateProcess(handle: Handle, code: u32) -> i32;
        fn WaitForSingleObject(handle: Handle, ms: u32) -> u32;
        fn CreateJobObjectW(attrs: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: i32, info: *mut c_void, len: u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, code: u32) -> i32;
        fn ResumeThread(thread: Handle) -> u32;
        fn CreateProcessW(
            app_name: *const u16,
            command_line: *mut u16,
            proc_attrs: *mut c_void,
            thread_attrs: *mut c_void,
            inherit_handles: i32,
            creation_flags: u32,
            environment: *mut c_void,
            current_dir: *const u16,
            startup_info: *const StartupInfoW,
            process_info: *mut ProcessInformation,
        ) -> i32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn DefWindowProcW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn RegisterClassW(class: *const WndClassW) -> u16;
        fn CreateWindowExW(
            ex_style: u32,
            class_name: *const u16,
            window_name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: Hwnd,
            menu: Handle,
            instance: Handle,
            param: *mut c_void,
        ) -> Hwnd;
        fn DestroyWindow(hwnd: Hwnd) -> i32;
        fn EnumWindows(
            callback: Option<unsafe extern "system" fn(Hwnd, isize) -> i32>,
            lparam: isize,
        ) -> i32;
        fn EnumChildWindows(
            parent: Hwnd,
            callback: Option<unsafe extern "system" fn(Hwnd, isize) -> i32>,
            lparam: isize,
        ) -> i32;
        fn GetWindowThreadProcessId(hwnd: Hwnd, pid: *mut u32) -> u32;
        fn IsWindow(hwnd: Hwnd) -> i32;
        fn IsChild(parent: Hwnd, child: Hwnd) -> i32;
        fn GetClassNameW(hwnd: Hwnd, buf: *mut u16, max: i32) -> i32;
        fn GetWindowRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
        fn GetClientRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
        fn GetWindowLongW(hwnd: Hwnd, index: i32) -> i32;
        fn SetWindowLongW(hwnd: Hwnd, index: i32, value: i32) -> i32;
        fn GetParent(hwnd: Hwnd) -> Hwnd;
        fn GetAncestor(hwnd: Hwnd, flags: u32) -> Hwnd;
        fn GetForegroundWindow() -> Hwnd;
        fn GetGUIThreadInfo(thread: u32, info: *mut GuiThreadInfo) -> i32;
        fn SetParent(child: Hwnd, parent: Hwnd) -> Hwnd;
        fn SetWindowPos(
            hwnd: Hwnd,
            insert_after: Hwnd,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> i32;
        fn ShowWindow(hwnd: Hwnd, cmd: i32) -> i32;
        fn SetForegroundWindow(hwnd: Hwnd) -> i32;
        fn SetFocus(hwnd: Hwnd) -> Hwnd;
        fn AttachThreadInput(attach: u32, attach_to: u32, do_attach: i32) -> i32;
        fn GetDpiForWindow(hwnd: Hwnd) -> u32;
        fn PeekMessageW(msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32, remove: u32) -> i32;
        fn TranslateMessage(msg: *const Msg) -> i32;
        fn DispatchMessageW(msg: *const Msg) -> isize;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn CreateSolidBrush(color: u32) -> Handle;
    }

    const GWL_STYLE: i32 = -16;
    const GWL_EXSTYLE: i32 = -20;
    const GA_ROOT: u32 = 2;
    const WS_CHILD: u32 = 0x4000_0000;
    const WS_VISIBLE: u32 = 0x1000_0000;
    const WS_CLIPSIBLINGS: u32 = 0x0400_0000;
    const WS_CLIPCHILDREN: u32 = 0x0200_0000;
    const WS_BORDER: u32 = 0x0080_0000;
    const WS_DLGFRAME: u32 = 0x0040_0000;
    const WS_CAPTION: u32 = WS_BORDER | WS_DLGFRAME;
    const WS_THICKFRAME: u32 = 0x0004_0000;
    const WS_MINIMIZEBOX: u32 = 0x0002_0000;
    const WS_MAXIMIZEBOX: u32 = 0x0001_0000;
    const WS_SYSMENU: u32 = 0x0008_0000;
    const WS_POPUP: u32 = 0x8000_0000;
    const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;
    const SWP_SHOWWINDOW: u32 = 0x0040;
    const SW_SHOWNOACTIVATE: i32 = 4;
    const SW_SHOW: i32 = 5;

    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const CREATE_SUSPENDED: u32 = 0x0000_0004;
    const STARTF_USESHOWWINDOW: u32 = 0x0000_0001;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    const PM_REMOVE: u32 = 0x0001;

    pub struct WinProcess {
        handle: Handle,
        job: Handle,
        pub pid: u32,
    }

    impl WinProcess {
        pub fn launch(browser: &Path, args: &[String]) -> Result<Self, String> {
            let mut parts: Vec<String> = Vec::new();
            parts.push(quote_windows_arg(&browser.to_string_lossy()));
            for arg in args {
                parts.push(quote_windows_arg(arg));
            }
            let mut cmdline: Vec<u16> = parts
                .join(" ")
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut startup: StartupInfoW = unsafe { std::mem::zeroed() };
            startup.cb = size_of::<StartupInfoW>() as u32;
            startup.dw_flags = STARTF_USESHOWWINDOW;
            startup.w_show_window = 0; // SW_HIDE: never show a separate top-level window
            let mut info: ProcessInformation = unsafe { std::mem::zeroed() };
            unsafe {
                let created = CreateProcessW(
                    std::ptr::null(),
                    cmdline.as_mut_ptr(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    0,
                    CREATE_SUSPENDED,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    &startup,
                    &mut info,
                );
                if created == 0 {
                    return Err(format!(
                        "cannot start browser: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
                if !job.is_null() {
                    let mut limits = JobObjectExtendedLimitInformation::default();
                    limits.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                    let _ = SetInformationJobObject(
                        job,
                        JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                        &mut limits as *mut _ as *mut c_void,
                        size_of::<JobObjectExtendedLimitInformation>() as u32,
                    );
                    let _ = AssignProcessToJobObject(job, info.h_process);
                }
                let _ = ResumeThread(info.h_thread);
                let _ = CloseHandle(info.h_thread);
                Ok(Self {
                    handle: info.h_process,
                    job,
                    pid: info.dw_process_id,
                })
            }
        }

        pub fn has_exited(&self) -> bool {
            unsafe { WaitForSingleObject(self.handle, 0) == 0 }
        }

        pub fn terminate_tree(&mut self) {
            unsafe {
                if !self.job.is_null() {
                    let _ = TerminateJobObject(self.job, 1);
                }
                if !self.handle.is_null() {
                    let _ = TerminateProcess(self.handle, 1);
                }
            }
        }
    }

    impl Drop for WinProcess {
        fn drop(&mut self) {
            unsafe {
                if !self.handle.is_null() {
                    let _ = CloseHandle(self.handle);
                    self.handle = std::ptr::null_mut();
                }
                if !self.job.is_null() {
                    let _ = CloseHandle(self.job);
                    self.job = std::ptr::null_mut();
                }
            }
        }
    }

    fn quote_windows_arg(arg: &str) -> String {
        if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
            return arg.to_string();
        }
        let mut out = String::from("\"");
        let mut backslashes = 0usize;
        for ch in arg.chars() {
            if ch == '\\' {
                backslashes += 1;
            } else if ch == '"' {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            } else {
                out.push_str(&"\\".repeat(backslashes));
                backslashes = 0;
                out.push(ch);
            }
        }
        out.push_str(&"\\".repeat(backslashes * 2));
        out.push('"');
        out
    }

    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;

    pub fn process_tree(root_pid: u32) -> HashSet<u32> {
        let mut entries: Vec<(u32, u32)> = Vec::new();
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot.is_null() || snapshot == INVALID_HANDLE_VALUE {
                let mut single = HashSet::new();
                single.insert(root_pid);
                return single;
            }
            let mut entry: ProcessEntry32W = std::mem::zeroed();
            entry.dw_size = size_of::<ProcessEntry32W>() as u32;
            let mut ok = Process32FirstW(snapshot, &mut entry) != 0;
            while ok {
                entries.push((entry.th32_process_id, entry.th32_parent_process_id));
                ok = Process32NextW(snapshot, &mut entry) != 0;
            }
            let _ = CloseHandle(snapshot);
        }
        let mut result = HashSet::new();
        result.insert(root_pid);
        let mut changed = true;
        while changed {
            changed = false;
            for (pid, ppid) in &entries {
                if result.contains(ppid) && result.insert(*pid) {
                    changed = true;
                }
            }
        }
        result
    }

    pub fn terminate_pid(pid: u32) {
        if pid == 0 {
            return;
        }
        unsafe {
            let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !handle.is_null() {
                let _ = TerminateProcess(handle, 1);
                let _ = CloseHandle(handle);
            }
        }
    }

    fn class_name(hwnd: Hwnd) -> String {
        let mut buf = [0u16; 64];
        let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if n <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..n as usize])
    }

    struct FindWindowCtx<'a> {
        pids: &'a HashSet<u32>,
        best: isize,
        best_area: i64,
    }

    unsafe extern "system" fn find_window_proc(hwnd: Hwnd, lparam: isize) -> i32 {
        let ctx = &mut *(lparam as *mut FindWindowCtx);
        if hwnd.is_null() || !class_name(hwnd).eq("Chrome_WidgetWin_1") {
            return 1;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if !ctx.pids.contains(&pid) {
            return 1;
        }
        let mut rect = Rect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        GetWindowRect(hwnd, &mut rect);
        let width = (rect.right - rect.left).max(0);
        let height = (rect.bottom - rect.top).max(0);
        if width < 200 || height < 200 {
            return 1;
        }
        let area = width as i64 * height as i64;
        if area > ctx.best_area {
            ctx.best_area = area;
            ctx.best = hwnd as isize;
        }
        1
    }

    /// Find the main Chrome/Edge app window belonging to exactly our spawned
    /// process tree (including hidden windows used for the offscreen launch).
    pub fn find_window_for_pids(pids: &HashSet<u32>) -> Option<isize> {
        let mut ctx = FindWindowCtx {
            pids,
            best: 0,
            best_area: 0,
        };
        unsafe {
            EnumWindows(Some(find_window_proc), &mut ctx as *mut _ as isize);
        }
        if ctx.best != 0 {
            Some(ctx.best)
        } else {
            None
        }
    }

    pub fn window_pid(hwnd: isize) -> u32 {
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd as Hwnd, &mut pid);
        }
        pid
    }

    pub fn top_inset(host_hwnd: isize) -> i32 {
        let dpi = unsafe {
            let d = GetDpiForWindow(host_hwnd as Hwnd);
            if d == 0 {
                96
            } else {
                d
            }
        };
        (LOGIN_TOP_INSET_LOGICAL * dpi as f64 / 96.0).round() as i32
    }

    pub fn pump_thread_messages() {
        unsafe {
            let mut msg: Msg = std::mem::zeroed();
            let mut processed = 0;
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
                processed += 1;
                if processed > 200 {
                    break;
                }
            }
        }
    }

    /// Show the already offscreen window with SW_SHOWNOACTIVATE and hide it
    /// from the taskbar so Chromium initializes its compositor before the
    /// reparenting step. The window remains at -32000,-32000, off every monitor.
    pub fn prime_window_offscreen(hwnd: isize) -> bool {
        let hwnd = hwnd as Hwnd;
        unsafe {
            if IsWindow(hwnd) == 0 {
                return false;
            }
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            SetWindowLongW(hwnd, GWL_EXSTYLE, (ex | WS_EX_TOOLWINDOW) as i32);
            // Belt-and-suspenders: force the window far offscreen before showing.
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                -32000,
                -32000,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            true
        }
    }

    #[derive(Clone, Copy)]
    struct FocusLinks {
        worker_tid: u32,
        host_tid: u32,
        browser_tid: u32,
    }

    pub struct EmbedState {
        host: isize,
        browser: isize,
        outer: isize,
        inner: isize,
        links: Option<FocusLinks>,
        last_layout: Option<(i32, i32, i32, i32, i32, i32, i32)>,
    }

    static CONTAINER_CLASS: OnceLock<Vec<u16>> = OnceLock::new();
    static CLASS_REGISTERED: OnceLock<()> = OnceLock::new();

    fn ensure_container_class() -> *const u16 {
        let name = CONTAINER_CLASS.get_or_init(|| {
            "AiraLoginEmbedContainer\0"
                .encode_utf16()
                .collect::<Vec<u16>>()
        });
        CLASS_REGISTERED.get_or_init(|| unsafe {
            let hinst = GetModuleHandleW(std::ptr::null());
            let brush = CreateSolidBrush(0x0014_1414);
            let class = WndClassW {
                style: 0,
                lpfn_wnd_proc: Some(DefWindowProcW),
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance: hinst,
                h_icon: std::ptr::null_mut(),
                h_cursor: std::ptr::null_mut(),
                hbr_background: brush,
                lpsz_menu_name: std::ptr::null(),
                lpsz_class_name: name.as_ptr(),
            };
            let _ = RegisterClassW(&class);
        });
        name.as_ptr()
    }

    fn client_size(host: isize) -> (i32, i32) {
        let mut rect = Rect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        unsafe {
            if GetClientRect(host as Hwnd, &mut rect) == 0 {
                return (1, 1);
            }
        }
        (
            (rect.right - rect.left).max(1),
            (rect.bottom - rect.top).max(1),
        )
    }

    struct FindChildCtx {
        needle: Vec<u16>,
        found: isize,
    }

    unsafe extern "system" fn find_child_proc(hwnd: Hwnd, lparam: isize) -> i32 {
        let ctx = &mut *(lparam as *mut FindChildCtx);
        let mut buf = [0u16; 64];
        let n = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if n > 0 {
            let len = ctx.needle.len().saturating_sub(1);
            if n as usize == len && buf[..len] == ctx.needle[..len] {
                ctx.found = hwnd as isize;
                return 0;
            }
        }
        1
    }

    fn find_render_widget(browser: isize) -> Option<isize> {
        let needle: Vec<u16> = "Chrome_RenderWidgetHostHWND\0".encode_utf16().collect();
        let mut ctx = FindChildCtx { needle, found: 0 };
        unsafe {
            EnumChildWindows(
                browser as Hwnd,
                Some(find_child_proc),
                &mut ctx as *mut _ as isize,
            );
        }
        if ctx.found != 0 {
            Some(ctx.found)
        } else {
            None
        }
    }

    fn window_rect(hwnd: isize) -> Rect {
        let mut rect = Rect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        unsafe {
            GetWindowRect(hwnd as Hwnd, &mut rect);
        }
        rect
    }

    /// Content insets inside the reparented Chromium app window. Measuring the
    /// real Chrome_RenderWidgetHostHWND child gives exact DPI/theme/variant
    /// independent bounds for the app-window titlebar and frame borders.
    fn render_insets(browser: isize) -> Option<(i32, i32, i32, i32)> {
        let render = find_render_widget(browser)?;
        let br = window_rect(browser);
        let rr = window_rect(render);
        if rr.right <= rr.left || rr.bottom <= rr.top {
            return None;
        }
        if rr.left < br.left || rr.top < br.top || rr.right > br.right || rr.bottom > br.bottom {
            return None;
        }
        let left = rr.left - br.left;
        let top = rr.top - br.top;
        let right = br.right - rr.right;
        let bottom = br.bottom - rr.bottom;
        if left < 0
            || top < 0
            || right < 0
            || bottom < 0
            || left > 400
            || top > 400
            || right > 400
            || bottom > 400
        {
            return None;
        }
        Some((left, top, right, bottom))
    }

    pub fn embed_browser_window(
        hwnd: isize,
        host: isize,
        cancel: &super::CancelGuard,
    ) -> Result<EmbedState, String> {
        let browser = hwnd as Hwnd;
        let host_hwnd = host as Hwnd;
        let class_name = ensure_container_class();
        let hinst = unsafe { GetModuleHandleW(std::ptr::null()) };
        let (width, total_height) = client_size(host);
        let top = top_inset(host);
        let height = (total_height - top.max(0).min(total_height.saturating_sub(1))).max(1);
        let width = width.max(1);

        let outer = unsafe {
            CreateWindowExW(
                0,
                class_name,
                std::ptr::null(),
                WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                0,
                top,
                width,
                height,
                host_hwnd,
                std::ptr::null_mut(),
                hinst,
                std::ptr::null_mut(),
            )
        };
        if outer.is_null() {
            return Err("cannot create embedded browser container".to_string());
        }
        let inner = unsafe {
            CreateWindowExW(
                0,
                class_name,
                std::ptr::null(),
                WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                0,
                0,
                width,
                height,
                outer,
                std::ptr::null_mut(),
                hinst,
                std::ptr::null_mut(),
            )
        };
        if inner.is_null() {
            unsafe {
                let _ = DestroyWindow(outer);
            }
            return Err("cannot create embedded browser clip container".to_string());
        }

        unsafe {
            // SetParent does not update the window style. GetParent treats a
            // window without WS_CHILD as top-level and returns NULL even after
            // a successful SetParent (documented Win32 behavior), so apply the
            // child style first and verify the resulting parent afterwards.
            SetLastError(0);
            let previous_parent = SetParent(browser, inner);
            let parent_err = GetLastError();
            let style = GetWindowLongW(browser, GWL_STYLE) as u32;
            let style = (style
                & !(WS_CAPTION
                    | WS_THICKFRAME
                    | WS_MINIMIZEBOX
                    | WS_MAXIMIZEBOX
                    | WS_SYSMENU
                    | WS_POPUP))
                | WS_CHILD
                | WS_VISIBLE;
            SetWindowLongW(browser, GWL_STYLE, style as i32);
            SetWindowPos(
                browser,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOZORDER | SWP_NOMOVE | SWP_NOSIZE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
            );
            let actual_parent = GetParent(browser);
            if actual_parent != inner {
                let verify_err = GetLastError();
                let code = if parent_err != 0 {
                    parent_err
                } else if verify_err != 0 {
                    verify_err
                } else {
                    0
                };
                let _ = previous_parent;
                let _ = DestroyWindow(outer);
                return Err(format!(
                    "cannot reparent browser window into Aira (win32 error {code}, parent={:p})",
                    actual_parent
                ));
            }
        }
        pump_thread_messages();

        let mut state = EmbedState {
            host,
            browser: hwnd,
            outer: outer as isize,
            inner: inner as isize,
            links: None,
            last_layout: None,
        };

        // Wait briefly until Chromium exposes its render widget so the first
        // visible frame already has the exact viewport aligned (no titlebar or
        // border flash inside Aira).
        let render_deadline = Instant::now() + Duration::from_millis(900);
        while render_insets(hwnd).is_none() && Instant::now() < render_deadline {
            if cancel.is_cancelled() {
                break;
            }
            pump_thread_messages();
            std::thread::sleep(Duration::from_millis(30));
        }
        state.layout();
        unsafe {
            ShowWindow(outer, SW_SHOWNOACTIVATE);
            ShowWindow(inner, SW_SHOWNOACTIVATE);
            ShowWindow(browser, SW_SHOWNOACTIVATE);
        }
        pump_thread_messages();
        state.layout();

        state.links = attach_thread_inputs(host, hwnd);
        // Only focus the browser when Aira is already the foreground window;
        // do not steal activation if the user switched to another app while
        // Edge was starting. wait_for_login re-checks this continuously.
        focus_browser_if_host_foreground(host, hwnd);
        Ok(state)
    }

    fn attach_thread_inputs(host: isize, browser: isize) -> Option<FocusLinks> {
        unsafe {
            let worker_tid = GetCurrentThreadId();
            let host_tid = GetWindowThreadProcessId(host as Hwnd, std::ptr::null_mut());
            let browser_tid = GetWindowThreadProcessId(browser as Hwnd, std::ptr::null_mut());
            if host_tid == 0 || browser_tid == 0 {
                return None;
            }
            let a1 = AttachThreadInput(worker_tid, host_tid, 1) != 0;
            let a2 = AttachThreadInput(worker_tid, browser_tid, 1) != 0;
            if a1 || a2 {
                Some(FocusLinks {
                    worker_tid,
                    host_tid,
                    browser_tid,
                })
            } else {
                None
            }
        }
    }

    fn host_is_foreground(host: isize) -> bool {
        unsafe {
            let fg = GetForegroundWindow();
            if fg.is_null() {
                return false;
            }
            GetAncestor(fg, GA_ROOT) == GetAncestor(host as Hwnd, GA_ROOT)
        }
    }

    fn focus_browser_if_host_foreground(host: isize, browser: isize) {
        unsafe {
            if !host_is_foreground(host) {
                return;
            }
            // Never steal focus once Chromium owns it. Clicking the Google page
            // focuses Chrome_RenderWidgetHostHWND (a descendant of the app
            // window), while the previous check only accepted the top-level
            // browser HWND and called SetFocus on every 50 ms tick. That
            // repeatedly pulled focus out of the email/password inputs, so
            // clicks appeared to do nothing and typed keys never reached the
            // page. Leave any focus inside the browser window alone.
            let browser_hwnd = browser as Hwnd;
            let browser_tid = GetWindowThreadProcessId(browser_hwnd, std::ptr::null_mut());
            if browser_tid != 0 {
                let mut info: GuiThreadInfo = std::mem::zeroed();
                info.cb_size = std::mem::size_of::<GuiThreadInfo>() as u32;
                if GetGUIThreadInfo(browser_tid, &mut info) != 0 {
                    let focus = info.hwnd_focus;
                    if !focus.is_null()
                        && (focus == browser_hwnd || IsChild(browser_hwnd, focus) != 0)
                    {
                        return;
                    }
                }
            }
            let _ = SetFocus(browser_hwnd);
        }
    }

    impl EmbedState {
        /// Keep real OS keyboard focus on the embedded Chromium window while
        /// the Aira window owns the foreground. Slint/winit restores focus to
        /// the host HWND on activation (or after the browser window is
        /// reparented), and without this the mouse focuses Google fields in
        /// the DOM while typed keys still go to Aira. Never steals focus from
        /// another foreground application.
        pub fn ensure_focus(&mut self) {
            if self.links.is_none() {
                self.links = attach_thread_inputs(self.host, self.browser);
            }
            if self.links.is_none() {
                return;
            }
            focus_browser_if_host_foreground(self.host, self.browser);
        }

        pub fn detach_focus(&self) {
            if let Some(links) = self.links {
                unsafe {
                    let _ = AttachThreadInput(links.worker_tid, links.host_tid, 0);
                    let _ = AttachThreadInput(links.worker_tid, links.browser_tid, 0);
                }
            }
        }

        /// Resize the outer clip container to the host content area below the
        /// header/hint and align the browser's real web viewport to it exactly.
        /// Returns false if the host or browser window has gone away.
        pub fn layout(&mut self) -> bool {
            unsafe {
                if IsWindow(self.host as Hwnd) == 0
                    || IsWindow(self.browser as Hwnd) == 0
                    || IsWindow(self.outer as Hwnd) == 0
                    || IsWindow(self.inner as Hwnd) == 0
                {
                    return false;
                }
            }
            let (w, total_h) = client_size(self.host);
            let top_inset = top_inset(self.host).max(0);
            let top = top_inset.min(total_h.saturating_sub(1));
            let h = (total_h - top).max(1);
            let (left, top_in, right, bottom) = render_insets(self.browser).unwrap_or((0, 0, 0, 0));
            let cw = (w + left + right).max(1);
            let ch = (h + top_in + bottom).max(1);
            let key = (top, w, h, left, top_in, cw, ch);
            if self.last_layout == Some(key) {
                return true;
            }
            self.last_layout = Some(key);
            unsafe {
                SetWindowPos(
                    self.outer as Hwnd,
                    std::ptr::null_mut(),
                    0,
                    top,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                SetWindowPos(
                    self.inner as Hwnd,
                    std::ptr::null_mut(),
                    -left,
                    -top_in,
                    cw,
                    ch,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                SetWindowPos(
                    self.browser as Hwnd,
                    std::ptr::null_mut(),
                    0,
                    0,
                    cw,
                    ch,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
            true
        }
    }

    pub fn destroy_embed_state(state: EmbedState) {
        state.detach_focus();
        unsafe {
            if state.outer != 0 && IsWindow(state.outer as Hwnd) != 0 {
                let _ = DestroyWindow(state.outer as Hwnd);
            } else if state.inner != 0 && IsWindow(state.inner as Hwnd) != 0 {
                let _ = DestroyWindow(state.inner as Hwnd);
            }
        }
        pump_thread_messages();
    }

    pub fn focus_host(host_hwnd: isize) {
        let host = host_hwnd as Hwnd;
        unsafe {
            if IsWindow(host) != 0 {
                ShowWindow(host, SW_SHOW);
                SetForegroundWindow(host);
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod embed {
    pub struct EmbedState;

    impl EmbedState {
        pub fn detach_focus(&self) {}
        pub fn ensure_focus(&mut self) {}
        pub fn layout(&mut self) -> bool {
            true
        }
    }

    pub fn prime_window_offscreen(_hwnd: isize) -> bool {
        false
    }

    pub fn embed_browser_window(
        _hwnd: isize,
        _host: isize,
        _cancel: &super::CancelGuard,
    ) -> Result<EmbedState, String> {
        Err("embedded browser sign-in is only available on Windows".to_string())
    }

    pub fn destroy_embed_state(_state: EmbedState) {}
    pub fn pump_thread_messages() {}
    pub fn process_tree(root_pid: u32) -> std::collections::HashSet<u32> {
        let mut set = std::collections::HashSet::new();
        set.insert(root_pid);
        set
    }
    pub fn terminate_pid(_pid: u32) {}
    pub fn focus_host(_host_hwnd: isize) {}
    pub fn find_window_for_pids(_pids: &std::collections::HashSet<u32>) -> Option<isize> {
        None
    }
    pub fn window_pid(_hwnd: isize) -> u32 {
        0
    }
    pub fn top_inset(_host_hwnd: isize) -> i32 {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::{Path, PathBuf};

    #[test]
    fn cookie_header_keeps_only_youtube_cookies() {
        let cookies = vec![
            json!({"domain": ".youtube.com", "name": "LOGIN_INFO", "value": "abc"}),
            json!({"domain": "music.youtube.com", "name": "SAPISID", "value": "def"}),
            json!({"domain": ".google.com", "name": "SID", "value": "secret"}),
            json!({"domain": ".youtube.com", "name": "bad;name", "value": "x"}),
            json!({"domain": ".youtube.com", "name": "LOGIN_INFO", "value": "abc"}),
        ];
        assert_eq!(cookie_header(&cookies), "LOGIN_INFO=abc; SAPISID=def");
    }

    #[test]
    fn logged_in_requires_login_info_and_sapisid() {
        let login = json!({"domain": ".youtube.com", "name": "LOGIN_INFO", "value": "x"});
        let sapi = json!({"domain": ".youtube.com", "name": "__Secure-3PAPISID", "value": "y"});
        let apisid = json!({"domain": ".youtube.com", "name": "APISID", "value": "z"});
        assert!(!cookies_logged_in(&[login.clone()]));
        assert!(cookies_logged_in(&[login.clone(), sapi.clone()]));
        assert!(!cookies_logged_in(&[sapi]));
        // APISID cannot sign SAPISIDHASH requests, so it must not end browser login.
        assert!(!cookies_logged_in(&[login, apisid]));
    }

    #[test]
    fn find_installed_browser() {
        assert!(find_browser().is_some(), "Edge/Chrome should be installed");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn default_browser_is_preferred_when_it_is_a_supported_chromium() {
        if let Some(default_exe) = default_chromium_browser_exe() {
            assert!(default_exe.is_file(), "detected default browser must exist");
            assert!(
                is_supported_chromium_exe(&default_exe),
                "only Chromium browsers with CDP support are selected"
            );
            if std::env::var_os("AIRA_BROWSER").is_none() {
                assert_eq!(find_browser().as_deref(), Some(default_exe.as_path()));
            }
        }
    }

    #[test]
    fn browser_args_keep_embedded_signin_but_disable_extra_browser_features() {
        let args = browser_args(9222, Path::new("C:/tmp/aira-profile"), true);
        let has = |needle: &str| args.iter().any(|a| a == needle);
        let has_prefix = |prefix: &str| args.iter().any(|a| a.starts_with(prefix));
        // Must stay intact for embedded Google sign-in + cookie capture.
        assert!(has_prefix(&format!("--app={START_URL}")));
        assert!(has("--user-data-dir=C:/tmp/aira-profile"));
        assert!(has("--remote-debugging-port=9222"));
        assert!(has("--window-position=-32000,-32000"));
        assert!(has("--disable-gpu"));
        assert!(has("--disable-direct-composition"));
        assert!(has("--disable-backgrounding-occluded-windows"));
        // Minimized browser surface.
        for flag in [
            "--disable-translate",
            "--disable-sync",
            "--disable-background-mode",
            "--disable-extensions",
            "--disable-component-update",
            "--disable-default-apps",
            "--disable-background-networking",
            "--disable-save-password-bubble",
            "--disable-notifications",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-search-engine-choice-screen",
            "--disable-session-crashed-bubble",
        ] {
            assert!(has(flag), "missing minimizer flag {flag}");
        }
        let features = args
            .iter()
            .find(|a| a.starts_with("--disable-features="))
            .expect("--disable-features present");
        for feature in [
            "CalculateNativeWinOcclusion",
            "Translate",
            "msEdgeSidebar",
            "msEdgeShopping",
            "msEdgeCollections",
            "msEdgeTranslate",
            "msEdgeImportPromo",
            "msEdgeSyncPromo",
            "MediaRouter",
            "GlobalMediaControls",
            "PasswordManagerOnboarding",
            "AutofillServerCommunication",
        ] {
            assert!(
                features
                    .split(',')
                    .any(|f| f == feature || f.contains(feature)),
                "missing disabled feature {feature}: {features}"
            );
        }
        assert_eq!(
            args.iter()
                .filter(|a| a.starts_with("--disable-features="))
                .count(),
            1,
            "Chromium only honors the last --disable-features switch"
        );
        assert!(!args
            .iter()
            .any(|a| a == "--disable-cookies" || a == "--disable-javascript"));
    }

    #[test]
    fn shell_command_progid_and_exe_parsing() {
        assert_eq!(
            exe_from_shell_command(
                r#""C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe" --single-argument %1"#
            ),
            Some(PathBuf::from(
                r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"
            ))
        );
        assert_eq!(
            exe_from_shell_command(
                r"C:\Program Files\Google\Chrome\Application\chrome.exe --single-argument %1"
            ),
            Some(PathBuf::from(
                r"C:\Program Files\Google\Chrome\Application\chrome.exe"
            ))
        );
        // Env expansion is exercised through the closure-based helper so the test never mutates
        // process environment variables.
        let parsed = exe_from_shell_command(
            r#""%AIRA_TEST_LOCALAPPDATA%\BraveSoftware\Brave-Browser\Application\brave.exe" %1"#,
        )
        .expect("parse env-var command");
        assert_eq!(
            parsed,
            PathBuf::from(
                r"%AIRA_TEST_LOCALAPPDATA%\BraveSoftware\Brave-Browser\Application\brave.exe"
            )
        );
        assert_eq!(
            expand_env_vars_with(
                r"%LOCALAPPDATA%\BraveSoftware\Brave-Browser\Application\brave.exe",
                |name| {
                    (name == "LOCALAPPDATA").then(|| r"C:\Users\test\AppData\Local".to_string())
                },
            ),
            r"C:\Users\test\AppData\Local\BraveSoftware\Brave-Browser\Application\brave.exe"
        );
        assert_eq!(
            expand_env_vars_with("pre-%A%-post-%B%%C%", |name| match name {
                "A" => Some("1".into()),
                "B" => Some("2".into()),
                _ => None,
            }),
            "pre-1-post-2%C%"
        );
        assert_eq!(prog_id_from_user_choice("ChromeHTML"), Some("ChromeHTML"));
        assert_eq!(
            prog_id_from_user_choice("  MSEdgeHTM \r\n"),
            Some("MSEdgeHTM")
        );
        assert_eq!(prog_id_from_user_choice(""), None);
        assert_eq!(prog_id_from_user_choice("bad\\path"), None);
        assert!(is_supported_chromium_exe(Path::new(
            r"C:\Program Files\Google\Chrome\Application\chrome.exe"
        )));
        assert!(is_supported_chromium_exe(Path::new(
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"
        )));
        assert!(!is_supported_chromium_exe(Path::new(
            r"C:\Program Files\Mozilla Firefox\firefox.exe"
        )));
        assert!(!is_supported_chromium_exe(Path::new(
            r"C:\Windows\System32\iexplore.exe"
        )));
    }

    #[test]
    fn minimal_profile_prefs_disable_passwords_autofill_translate_and_notifications() {
        let prefs = minimal_profile_preferences();
        assert_eq!(
            prefs["credentials_enable_service"],
            serde_json::json!(false)
        );
        assert_eq!(
            prefs["credentials_enable_autosignin"],
            serde_json::json!(false)
        );
        assert_eq!(
            prefs["autofill"]["profile_enabled"],
            serde_json::json!(false)
        );
        assert_eq!(
            prefs["autofill"]["credit_card_enabled"],
            serde_json::json!(false)
        );
        assert_eq!(
            prefs["profile"]["password_manager_enabled"],
            serde_json::json!(false)
        );
        assert_eq!(
            prefs["profile"]["password_manager_leak_detection"],
            serde_json::json!(false)
        );
        assert_eq!(
            prefs["profile"]["default_content_setting_values"]["notifications"],
            serde_json::json!(2)
        );
        assert_eq!(prefs["translate"]["enabled"], serde_json::json!(false));
        assert_eq!(
            prefs["browser"]["check_default_browser"],
            serde_json::json!(false)
        );
        // No setting may disable cookies or JavaScript needed by Google sign-in.
        let text = prefs.to_string();
        assert!(!text.contains("cookies") && !text.contains("javascript"));
    }

    #[test]
    fn seed_profile_prefs_creates_once_and_preserves_existing() {
        let dir = std::env::temp_dir().join(format!(
            "aira-login-prefs-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        seed_minimal_profile_prefs(&dir).expect("seed prefs");
        let prefs_path = dir.join("Default").join("Preferences");
        let first = std::fs::read_to_string(&prefs_path).expect("prefs written");
        let parsed: serde_json::Value = serde_json::from_str(&first).expect("valid json");
        assert_eq!(
            parsed["credentials_enable_service"],
            serde_json::json!(false)
        );
        std::fs::write(&prefs_path, b"{\"kept\":true}").unwrap();
        seed_minimal_profile_prefs(&dir).expect("second seed is a no-op");
        assert_eq!(
            std::fs::read_to_string(&prefs_path).unwrap(),
            "{\"kept\":true}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unique_profile_dirs_do_not_collide_or_delete_base() {
        let base = std::env::temp_dir().join(format!(
            "aira-login-profile-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let a = create_attempt_profile(&base, 1).expect("create a");
        let b = create_attempt_profile(&base, 2).expect("create b");
        assert_ne!(a, b);
        assert!(a.is_dir() && b.is_dir());
        let _ = std::fs::remove_dir_all(&base);
    }
}
