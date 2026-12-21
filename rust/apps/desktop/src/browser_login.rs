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
use std::time::{Duration, Instant};

const START_URL: &str = "https://music.youtube.com/";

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
pub fn run_browser_login(profile_dir: &Path, timeout: Duration) -> Result<String, String> {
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

    let result = wait_for_login(port, &mut child, timeout);
    cleanup_browser(&mut child, profile_dir);
    result
}

fn wait_for_login(port: u16, child: &mut Child, timeout: Duration) -> Result<String, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(3))
        .no_proxy()
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;
    let deadline = Instant::now() + timeout;
    let list_url = format!("http://127.0.0.1:{port}/json");
    let mut last_status = Instant::now();
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!(
                "browser window was closed before sign-in completed ({status})"
            ));
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for sign-in in the browser".to_string());
        }
        std::thread::sleep(Duration::from_millis(400));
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

fn cleanup_browser(child: &mut Child, profile_dir: &Path) {
    // If Browser.close already shut it down this returns immediately.
    let _ = child.kill();
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) if start.elapsed() > Duration::from_secs(2) => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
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
    has("LOGIN_INFO")
        && (has("SAPISID") || has("__Secure-3PAPISID") || has("__Secure-1PAPISID") || has("APISID"))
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
        assert!(!cookies_logged_in(&[login.clone()]));
        assert!(cookies_logged_in(&[login.clone(), sapi.clone()]));
        assert!(!cookies_logged_in(&[sapi]));
    }

    #[test]
    fn find_installed_browser() {
        assert!(find_browser().is_some(), "Edge/Chrome should be installed");
    }
}
