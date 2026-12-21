//! Original-style browser sign-in for YouTube Music.
//!
//! The old Compose client opened an embedded Chromium view on music.youtube.com,
//! let the user complete Google's normal web sign-in, then copied the session
//! cookies into the HTTP client and closed the view. We do the same with the
//! Chromium-based browser already installed on the machine (Edge/Chrome):
//!
//! 1. launch it in app mode with a dedicated temporary profile and a loopback
//!    DevTools port;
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

static LOGIN_CANCEL: OnceLock<Mutex<Option<Arc<AtomicBool>>>> = OnceLock::new();

/// Abort an in-progress embedded browser sign-in (back button, switching to
/// manual cookies, closing the window). Safe to call when none is running.
pub fn cancel_browser_login() {
    if let Some(lock) = LOGIN_CANCEL.get() {
        if let Ok(guard) = lock.lock() {
            if let Some(flag) = guard.as_ref() {
                flag.store(true, Ordering::SeqCst);
            }
        }
    }
}

fn register_cancel(flag: Arc<AtomicBool>) {
    let lock = LOGIN_CANCEL.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = Some(flag);
    }
}

fn clear_cancel() {
    if let Some(lock) = LOGIN_CANCEL.get() {
        if let Ok(mut guard) = lock.lock() {
            *guard = None;
        }
    }
}

pub fn find_browser() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("AIRA_BROWSER") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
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

/// Launch the browser, wait for the user to sign in to YouTube Music and
/// return the Cookie header for youtube.com. The browser profile is private to
/// this sign-in attempt and is removed afterwards.
pub fn run_browser_login(
    profile_dir: &Path,
    timeout: Duration,
    host_hwnd: Option<isize>,
) -> Result<String, String> {
    let browser = find_browser().ok_or_else(|| {
        "Microsoft Edge or Google Chrome was not found. Install one of them or set AIRA_BROWSER.".to_string()
    })?;
    if profile_dir.exists() {
        let _ = std::fs::remove_dir_all(profile_dir);
    }
    std::fs::create_dir_all(profile_dir)
        .map_err(|e| format!("cannot create browser profile: {e}"))?;
    let port = free_loopback_port()?;
    let profile_arg = format!("--user-data-dir={}", profile_dir.display());
    let port_arg = format!("--remote-debugging-port={port}");
    let start_arg = format!("--app={START_URL}");

    let mut child = Command::new(&browser)
        .arg("--kiosk")
        .arg("--disable-gpu")
        .arg("--disable-direct-composition")
        .arg(&start_arg)
        .arg(&profile_arg)
        .arg(&port_arg)
        .args([
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-sync",
            "--disable-background-mode",
            "--disable-extensions",
            "--window-size=1040,780",
            "--lang=ru",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start browser: {e}"))?;

    let cancel = Arc::new(AtomicBool::new(false));
    register_cancel(cancel.clone());
    let mut embedded = None;
    let mut browser_pid = None;
    let mut top_inset = 0;
    if let Some(host) = host_hwnd {
        if host != 0 && cfg!(target_os = "windows") {
            top_inset = embed::top_inset(host);
            let seen = embed::visible_browser_windows();
            if let Some(edge_hwnd) =
                wait_for_browser_window(child.id(), &seen, Duration::from_secs(15), &cancel)
            {
                browser_pid = Some(embed::window_pid(edge_hwnd));
                if !cancel.load(Ordering::SeqCst)
                    && embed::embed_browser_window(edge_hwnd, host, top_inset)
                {
                    embedded = Some(edge_hwnd);
                }
            }
        }
    }
    let result = wait_for_login(
        port, &mut child, timeout, host_hwnd, embedded, top_inset, &cancel,
    );
    cleanup_browser(&mut child, profile_dir, embedded, host_hwnd, browser_pid);
    clear_cancel();
    result
}

#[cfg(target_os = "windows")]
fn wait_for_browser_window(
    pid: u32,
    seen: &std::collections::HashSet<isize>,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Option<isize> {
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return None;
        }
        if let Some(hwnd) = embed::find_window_for_pid(pid, seen) {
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
    _pid: u32,
    _seen: &std::collections::HashSet<isize>,
    _timeout: Duration,
    _cancel: &AtomicBool,
) -> Option<isize> {
    None
}

fn wait_for_login(
    port: u16,
    child: &mut Child,
    timeout: Duration,
    host_hwnd: Option<isize>,
    embedded: Option<isize>,
    top_inset: i32,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(3))
        .no_proxy()
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;
    let deadline = Instant::now() + timeout;
    let list_url = format!("http://127.0.0.1:{port}/json");
    let mut last_status = Instant::now();
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err("browser sign-in cancelled".to_string());
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!(
                "browser window was closed before sign-in completed ({status})"
            ));
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for sign-in in the browser".to_string());
        }
        if let (Some(host), Some(edge_hwnd)) = (host_hwnd, embedded) {
            if !embed::resize_browser_window(edge_hwnd, host, top_inset) {
                return Err("browser sign-in window was closed".to_string());
            }
        }
        std::thread::sleep(Duration::from_millis(260));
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
        if last_status.elapsed() > Duration::from_secs(15) {
            last_status = Instant::now();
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
    child: &mut Child,
    profile_dir: &Path,
    embedded: Option<isize>,
    host_hwnd: Option<isize>,
    browser_pid: Option<u32>,
) {
    // If Browser.close already shut it down this returns immediately.
    let _ = child.kill();
    if let Some(pid) = browser_pid {
        embed::terminate_process(pid);
    }
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) if start.elapsed() > Duration::from_secs(2) => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    if embedded.is_some() {
        if let Some(host) = host_hwnd {
            embed::focus_host(host);
        }
    }
    // Give Chromium's helper processes a moment to release profile files.
    for _ in 0..20 {
        if std::fs::remove_dir_all(profile_dir).is_ok() || !profile_dir.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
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
    use std::ffi::c_void;
    type Hwnd = *mut c_void;

    #[repr(C)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn TerminateProcess(handle: *mut c_void, code: u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(
            lp_enum_func: Option<unsafe extern "system" fn(Hwnd, isize) -> i32>,
            lparam: isize,
        ) -> i32;
        fn GetWindowThreadProcessId(hwnd: Hwnd, pid: *mut u32) -> u32;
        fn IsWindowVisible(hwnd: Hwnd) -> i32;
        fn IsWindow(hwnd: Hwnd) -> i32;
        fn GetClassNameW(hwnd: Hwnd, buf: *mut u16, max: i32) -> i32;
        fn GetWindowRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
        fn GetClientRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
        fn GetWindowLongW(hwnd: Hwnd, index: i32) -> i32;
        fn SetWindowLongW(hwnd: Hwnd, index: i32, value: i32) -> i32;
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
        fn GetDpiForWindow(hwnd: Hwnd) -> u32;
    }

    const GWL_STYLE: i32 = -16;
    const WS_CHILD: i32 = 0x4000_0000;
    const WS_VISIBLE: i32 = 0x1000_0000;
    const WS_BORDER: i32 = 0x0080_0000;
    const WS_DLGFRAME: i32 = 0x0040_0000;
    const WS_CAPTION: i32 = WS_BORDER | WS_DLGFRAME;
    const WS_THICKFRAME: i32 = 0x0004_0000;
    const WS_MINIMIZEBOX: i32 = 0x0002_0000;
    const WS_MAXIMIZEBOX: i32 = 0x0001_0000;
    const WS_SYSMENU: i32 = 0x0008_0000;
    const WS_POPUP: i32 = 0x8000_0000u32 as i32;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;
    const SWP_SHOWWINDOW: u32 = 0x0040;
    const SW_SHOW: i32 = 5;

    struct EnumCtx<'a> {
        pid: u32,
        seen: &'a std::collections::HashSet<isize>,
        best: isize,
        best_area: i64,
        best_other: isize,
        best_other_area: i64,
        collect_all: bool,
        windows: std::collections::HashSet<isize>,
    }

    unsafe extern "system" fn enum_proc(hwnd: Hwnd, lparam: isize) -> i32 {
        let ctx = &mut *(lparam as *mut EnumCtx);
        if hwnd.is_null() || IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let mut class_buf = [0u16; 64];
        let n = GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
        if n <= 0 {
            return 1;
        }
        let class_name = String::from_utf16_lossy(&class_buf[..n as usize]);
        if class_name != "Chrome_WidgetWin_1" && class_name != "Chrome_WidgetWin_0" {
            return 1;
        }
        let hwnd_i = hwnd as isize;
        if ctx.collect_all {
            ctx.windows.insert(hwnd_i);
            return 1;
        }
        if ctx.seen.contains(&hwnd_i) {
            return 1;
        }
        let mut rect = Rect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        GetWindowRect(hwnd, &mut rect);
        let area =
            ((rect.right - rect.left).max(0) as i64) * ((rect.bottom - rect.top).max(0) as i64);
        if area <= 40_000 {
            return 1;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == ctx.pid && area > ctx.best_area {
            ctx.best_area = area;
            ctx.best = hwnd_i;
        }
        // Edge/Chrome may hand the visible app window to another browser
        // process than the launcher PID; a window that did not exist before the
        // dedicated browser launch belongs to this sign-in session.
        if area > ctx.best_other_area {
            ctx.best_other_area = area;
            ctx.best_other = hwnd_i;
        }
        1
    }

    pub fn visible_browser_windows() -> std::collections::HashSet<isize> {
        let empty = std::collections::HashSet::new();
        let mut ctx = EnumCtx {
            pid: 0,
            seen: &empty,
            best: 0,
            best_area: 0,
            best_other: 0,
            best_other_area: 0,
            collect_all: true,
            windows: std::collections::HashSet::new(),
        };
        unsafe {
            EnumWindows(Some(enum_proc), &mut ctx as *mut EnumCtx as isize);
        }
        ctx.windows
    }

    pub fn find_window_for_pid(pid: u32, seen: &std::collections::HashSet<isize>) -> Option<isize> {
        let mut ctx = EnumCtx {
            pid,
            seen,
            best: 0,
            best_area: 0,
            best_other: 0,
            best_other_area: 0,
            collect_all: false,
            windows: std::collections::HashSet::new(),
        };
        unsafe {
            EnumWindows(Some(enum_proc), &mut ctx as *mut EnumCtx as isize);
        }
        if ctx.best != 0 {
            Some(ctx.best)
        } else if ctx.best_other != 0 {
            Some(ctx.best_other)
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

    pub fn terminate_process(pid: u32) {
        if pid == 0 {
            return;
        }
        unsafe {
            let handle = OpenProcess(0x0001, 0, pid);
            if !handle.is_null() {
                let _ = TerminateProcess(handle, 1);
                let _ = CloseHandle(handle);
            }
        }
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
        (crate::browser_login::LOGIN_TOP_INSET_LOGICAL * dpi as f64 / 96.0).round() as i32
    }

    pub fn embed_browser_window(edge_hwnd: isize, host_hwnd: isize, top_inset: i32) -> bool {
        let child = edge_hwnd as Hwnd;
        let host = host_hwnd as Hwnd;
        unsafe {
            if IsWindow(child) == 0 || IsWindow(host) == 0 {
                return false;
            }
            if SetParent(child, host).is_null() {
                return false;
            }
            let style = GetWindowLongW(child, GWL_STYLE) as u32;
            let style = (style
                & !(WS_CAPTION as u32
                    | WS_THICKFRAME as u32
                    | WS_MINIMIZEBOX as u32
                    | WS_MAXIMIZEBOX as u32
                    | WS_SYSMENU as u32
                    | WS_POPUP as u32))
                | WS_CHILD as u32
                | WS_VISIBLE as u32;
            SetWindowLongW(child, GWL_STYLE, style as i32);
            SetWindowPos(
                child,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOZORDER | SWP_NOMOVE | SWP_NOSIZE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
            );
            resize_browser_window(edge_hwnd, host_hwnd, top_inset)
        }
    }

    pub fn resize_browser_window(edge_hwnd: isize, host_hwnd: isize, top_inset: i32) -> bool {
        let child = edge_hwnd as Hwnd;
        let host = host_hwnd as Hwnd;
        unsafe {
            if IsWindow(child) == 0 || IsWindow(host) == 0 {
                return false;
            }
            let mut rect = Rect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetClientRect(host, &mut rect) == 0 {
                return false;
            }
            let w = (rect.right - rect.left).max(1);
            let total_h = (rect.bottom - rect.top).max(1);
            let top = top_inset.max(0).min(total_h.saturating_sub(1));
            let h = (total_h - top).max(1);
            SetWindowPos(
                child,
                std::ptr::null_mut(),
                0,
                top,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            true
        }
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
    pub fn visible_browser_windows() -> std::collections::HashSet<isize> {
        std::collections::HashSet::new()
    }
    pub fn top_inset(_host_hwnd: isize) -> i32 {
        0
    }
    pub fn resize_browser_window(_edge_hwnd: isize, _host_hwnd: isize, _top_inset: i32) -> bool {
        true
    }
    pub fn focus_host(_host_hwnd: isize) {}
    pub fn window_pid(_hwnd: isize) -> u32 {
        0
    }
    pub fn terminate_process(_pid: u32) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
}
