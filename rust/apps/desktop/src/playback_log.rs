//! Rolling playback diagnostics log.
//!
//! The GUI build hides stderr, so playback failures (expired stream URLs, HTTP 403,
//! HLS/segment errors, abrupt EOF, reconnect attempts) were previously invisible.
//! This module appends one line per event to `%LOCALAPPDATA%/Aira/logs/playback.log`
//! and rotates the file once it reaches `MAX_LOG_BYTES` (keeping one `.1` backup).
//! Only URL hosts are logged, never full signed URLs or cookies.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Roll over to `playback.log.1` once the active file reaches this size.
pub const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

static LOG_LOCK: Mutex<()> = Mutex::new(());

/// `%LOCALAPPDATA%/Aira/logs/playback.log`, falling back to `$HOME/.aira/logs/`
/// and finally the temp directory when no home is available.
pub fn log_path() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.trim().is_empty() {
            return PathBuf::from(local)
                .join("Aira")
                .join("logs")
                .join("playback.log");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home)
                .join(".aira")
                .join("logs")
                .join("playback.log");
        }
    }
    std::env::temp_dir().join("aira-logs").join("playback.log")
}

/// UTC `YYYY-MM-DDTHH:MM:SS.mmmZ` timestamp for epoch milliseconds.
pub fn format_timestamp_ms(epoch_ms: u64) -> String {
    let total_secs = (epoch_ms / 1000) as i64;
    let millis = epoch_ms % 1000;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    // Civil-from-days (Howard Hinnant), days since 1970-01-01.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn now_timestamp() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    format_timestamp_ms(ms)
}

/// Host portion of a URL (`host` or `host:port`), or `<local>` for local files and
/// `<invalid>` when the URL has no `scheme://authority` prefix. Never returns query/path.
pub fn url_host(url: &str) -> String {
    let trimmed = url.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return "<local>".to_string();
    };
    if scheme.is_empty() {
        return "<invalid>".to_string();
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    // Strip userinfo (`user:pass@host`) without logging credentials.
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if host_port.is_empty() {
        "<invalid>".to_string()
    } else {
        host_port.to_string()
    }
}

/// Collapse newlines/tabs so a log entry always stays on one line.
pub fn sanitize_text(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

fn rotate_if_needed(path: &Path) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if meta.len() < MAX_LOG_BYTES {
        return;
    }
    let rotated = rotated_path(path);
    let _ = fs::remove_file(&rotated);
    let _ = fs::rename(path, &rotated);
}

fn rotated_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("playback.log");
    path.with_file_name(format!("{name}.1"))
}

/// Append a line to the default playback log. Logging is best-effort and never panics
/// or propagates I/O errors into playback.
pub fn log(event: &str, message: &str) {
    log_to_path(&log_path(), event, message);
}

/// Append a line to a specific log path (used by unit tests and the default logger).
pub fn log_to_path(path: &Path, event: &str, message: &str) {
    let Ok(_guard) = LOG_LOCK.lock() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    rotate_if_needed(path);
    let line = format!(
        "{} {:<16} {}\n",
        now_timestamp(),
        sanitize_text(event),
        sanitize_text(message)
    );
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(line.as_bytes());
    }
    // Best-effort cap: if a single caller flooded the log past the threshold already,
    // rotate on the next write; the file never grows unbounded because every write checks.
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() >= MAX_LOG_BYTES {
            let rotated = rotated_path(path);
            let _ = fs::remove_file(&rotated);
            let _ = fs::rename(path, &rotated);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_formats_known_epoch_values() {
        assert_eq!(format_timestamp_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_timestamp_ms(1_700_000_000_123),
            "2023-11-14T22:13:20.123Z"
        );
        assert_eq!(
            format_timestamp_ms(1_735_689_599_999),
            "2024-12-31T23:59:59.999Z"
        );
    }

    #[test]
    fn url_host_extracts_only_authority_host() {
        assert_eq!(
            url_host("https://rr1---sn.googlevideo.com/videoplayback?id=secret&sig=abc"),
            "rr1---sn.googlevideo.com"
        );
        assert_eq!(
            url_host("http://127.0.0.1:8765/stream?x=1"),
            "127.0.0.1:8765"
        );
        assert_eq!(
            url_host("https://user:pass@example.com/path"),
            "example.com"
        );
        assert_eq!(url_host("C:/music/track.m4a"), "<local>");
        assert_eq!(url_host(""), "<local>");
        assert_eq!(url_host("https:///nohost"), "<invalid>");
    }

    #[test]
    fn log_appends_sanitized_lines_and_rotates_at_size_cap() {
        let dir = std::env::temp_dir().join(format!(
            "aira-playback-log-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let path = dir.join("playback.log");
        log_to_path(&path, "test.event", "first line\nwith newline");
        let content = fs::read_to_string(&path).expect("log file written");
        assert!(content.contains("test.event"), "{content}");
        assert!(content.contains("first line with newline"), "{content}");
        assert_eq!(content.lines().count(), 1, "newlines must be sanitized");

        // Force the file over the cap, then the next write must rotate it.
        let big = vec![b'x'; MAX_LOG_BYTES as usize + 16];
        fs::write(&path, &big).unwrap();
        log_to_path(&path, "test.rotate", "after cap");
        let current = fs::read_to_string(&path).expect("fresh log after rotation");
        assert!(current.contains("after cap"), "{current}");
        assert!(fs::metadata(&path).unwrap().len() < MAX_LOG_BYTES);
        let rotated = rotated_path(&path);
        assert!(rotated.is_file(), "rotated backup must exist");
        assert_eq!(fs::metadata(&rotated).unwrap().len(), big.len() as u64);
        let _ = fs::remove_dir_all(&dir);
    }
}
