//! In-app notification center: local events (downloads, sync/login errors, updates) merged with
//! maintainer announcements fetched from the static `announcements.json` file in the repository.
//!
//! State (local notifications, read/dismiss markers and the last successfully fetched
//! announcements cache) lives in `<app_data_dir>/notifications.json` and is best-effort: a corrupt
//! or missing file starts clean, a failed fetch keeps the cached announcements and never crashes.

use std::path::{Path, PathBuf};
use std::time::Duration;

use aira_core::network;
use aira_core::settings::NetworkSettings;
use aira_ui::NotificationItem;
use serde::{Deserialize, Serialize};

use crate::localization;

/// Raw URL for the maintainer-maintained announcements feed. `announcements.json` must be committed
/// and pushed to `main` for live clients to see new items.
pub const ANNOUNCEMENTS_URL: &str =
    "https://raw.githubusercontent.com/Nicoap/Aira/main/announcements.json";
/// How long a successfully fetched announcements cache is considered fresh.
pub const ANNOUNCEMENTS_REFRESH_SECS: i64 = 6 * 3600;
const STATE_FILE: &str = "notifications.json";
const STATE_VERSION: u32 = 1;
const MAX_LOCAL: usize = 100;
const MAX_ANNOUNCEMENTS: usize = 50;
/// Repeated identical local errors inside this window keep their existing read state instead of
/// re-alerting on every periodic sync attempt.
const DEDUPE_QUIET_SECS: i64 = 3600;

fn default_true() -> bool {
    true
}

fn default_version() -> u32 {
    STATE_VERSION
}

/// One announcement entry from `announcements.json`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Announcement {
    pub id: String,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub date: String,
    #[serde(default = "default_true")]
    pub published: bool,
    #[serde(default)]
    pub severity: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub pinned: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct AnnouncementFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    items: Vec<Announcement>,
}

/// Local notification persisted with its already-localized title/body snapshot.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct LocalNotification {
    id: String,
    kind: String,
    title: String,
    body: String,
    timestamp: i64,
    #[serde(default)]
    read: bool,
    #[serde(default)]
    action_url: Option<String>,
    #[serde(default)]
    pinned: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StateFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    notifications: Vec<LocalNotification>,
    #[serde(default)]
    read_announcements: Vec<String>,
    #[serde(default)]
    dismissed: Vec<String>,
    #[serde(default)]
    announcements: Vec<Announcement>,
    #[serde(default)]
    announcements_fetched_at: i64,
}

impl Default for StateFile {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            notifications: Vec::new(),
            read_announcements: Vec::new(),
            dismissed: Vec::new(),
            announcements: Vec::new(),
            announcements_fetched_at: 0,
        }
    }
}

/// Parse the maintainer announcements JSON (`{"version": 1, "items": [...]}`).
pub fn parse_announcements(text: &str) -> Result<Vec<Announcement>, String> {
    let file: AnnouncementFile =
        serde_json::from_str(text).map_err(|e| format!("invalid announcements JSON: {e}"))?;
    if file.version != STATE_VERSION {
        return Err(format!(
            "unsupported announcements version {} (expected {STATE_VERSION})",
            file.version
        ));
    }
    let mut seen = std::collections::HashSet::new();
    let items: Vec<Announcement> = file
        .items
        .into_iter()
        .filter(|a| a.published)
        .filter_map(|mut a| {
            a.id = a.id.trim().to_string();
            a.title = a.title.trim().to_string();
            a.body = a.body.trim().to_string();
            a.date = a.date.trim().to_string();
            a.url = a.url.take().map(|u| u.trim().to_string()).filter(|u| !u.is_empty());
            a.severity = a
                .severity
                .take()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
            if a.id.is_empty() || a.title.is_empty() || !seen.insert(a.id.clone()) {
                return None;
            }
            Some(a)
        })
        .take(MAX_ANNOUNCEMENTS)
        .collect();
    Ok(items)
}

/// Fetch and parse the announcements feed. Network failures return `Err`; callers keep the cache.
pub async fn fetch_announcements(settings: &NetworkSettings) -> Result<Vec<Announcement>, String> {
    let client = network::client_builder(settings)
        .map_err(|e| e.to_string())?
        .user_agent(concat!("AiraRust/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get(ANNOUNCEMENTS_URL)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let text = resp.text().await.map_err(|e| e.to_string())?;
    parse_announcements(&text)
}

/// Howard Hinnant's civil-from-days conversion (UTC date for a unix timestamp).
fn civil_date(unix_secs: i64) -> (i64, u32, u32) {
    let days = unix_secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn format_date(unix_secs: i64) -> String {
    let (y, m, d) = civil_date(unix_secs);
    format!("{y:04}-{m:02}-{d:02}")
}

fn date_sort_key(date: &str) -> i64 {
    let mut parts = date.split('-');
    let y: i64 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(1970);
    let m: i64 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(1).clamp(1, 12);
    let d: i64 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(1).clamp(1, 31);
    // Civil date -> days since epoch (inverse of civil_date, good enough for ordering).
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era * 146_097 + doe - 719_468) * 86_400
}

fn relative_time(locale: &str, timestamp: i64, now: i64) -> String {
    let diff = now.saturating_sub(timestamp).max(0);
    if diff < 60 {
        localization::host_text(locale, "notif_just_now")
    } else if diff < 3600 {
        localization::host_format(locale, "notif_minutes_ago", &[&(diff / 60).to_string()])
    } else if diff < 86_400 {
        localization::host_format(locale, "notif_hours_ago", &[&(diff / 3600).to_string()])
    } else {
        format_date(timestamp)
    }
}

/// Persisted notification center owned by the desktop app state.
pub struct NotificationCenter {
    path: PathBuf,
    state: StateFile,
}

impl NotificationCenter {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join(STATE_FILE);
        let state = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<StateFile>(&text).ok())
            .map(|mut s| {
                s.version = STATE_VERSION;
                s
            })
            .unwrap_or_default();
        Self { path, state }
    }

    fn save(&self) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match serde_json::to_string_pretty(&self.state) {
            Ok(json) => {
                let tmp = self.path.with_extension("json.tmp");
                if let Err(e) = std::fs::write(&tmp, json).and_then(|_| std::fs::rename(&tmp, &self.path)) {
                    eprintln!("[notifications] save failed: {e}");
                }
            }
            Err(e) => eprintln!("[notifications] serialize failed: {e}"),
        }
    }

    /// Add (or refresh) a local notification. Returns `true` when the visible list changed.
    #[allow(clippy::too_many_arguments)]
    pub fn add_local(
        &mut self,
        id: &str,
        kind: &str,
        title: String,
        body: String,
        action_url: Option<String>,
        pinned: bool,
        now: i64,
    ) -> bool {
        if let Some(existing) = self.state.notifications.iter_mut().find(|n| n.id == id) {
            let quiet = now.saturating_sub(existing.timestamp) < DEDUPE_QUIET_SECS;
            let mut changed = existing.title != title || existing.body != body;
            existing.title = title;
            existing.body = body;
            if !quiet {
                if existing.read {
                    changed = true;
                }
                existing.timestamp = now;
                existing.read = false;
            }
            if action_url.is_some() && existing.action_url != action_url {
                existing.action_url = action_url;
                changed = true;
            }
            if changed {
                self.save();
            }
            return changed;
        }
        self.state.notifications.push(LocalNotification {
            id: id.to_string(),
            kind: kind.to_string(),
            title,
            body,
            timestamp: now,
            read: false,
            action_url,
            pinned,
        });
        // Trim oldest non-pinned entries beyond the cap.
        while self.state.notifications.len() > MAX_LOCAL {
            let oldest = self
                .state
                .notifications
                .iter()
                .enumerate()
                .filter(|(_, n)| !n.pinned)
                .min_by_key(|(_, n)| n.timestamp)
                .map(|(i, _)| i);
            match oldest {
                Some(i) => {
                    self.state.notifications.remove(i);
                }
                None => break,
            }
        }
        self.save();
        true
    }

    /// Mark every local notification and every cached announcement as read.
    pub fn mark_all_read(&mut self) -> bool {
        let mut changed = false;
        for n in &mut self.state.notifications {
            if !n.read {
                n.read = true;
                changed = true;
            }
        }
        for a in &self.state.announcements {
            if !self.state.read_announcements.iter().any(|id| id == &a.id) {
                self.state.read_announcements.push(a.id.clone());
                changed = true;
            }
        }
        if changed {
            self.save();
        }
        changed
    }

    /// Dismiss (hide) one notification from the popover. Announcement dismissals persist so the
    /// item does not come back on the next fetch; local notifications are removed.
    pub fn dismiss(&mut self, view_id: &str) -> bool {
        if let Some(local_id) = view_id.strip_prefix("local:") {
            let before = self.state.notifications.len();
            self.state.notifications.retain(|n| n.id != local_id);
            if self.state.notifications.len() != before {
                self.save();
                return true;
            }
            return false;
        }
        if self.state.announcements.iter().any(|a| a.id == view_id)
            && !self.state.dismissed.iter().any(|id| id == view_id)
        {
            self.state.dismissed.push(view_id.to_string());
            self.save();
            return true;
        }
        false
    }

    /// Replace the cached announcements after a successful fetch.
    pub fn set_announcements(&mut self, mut items: Vec<Announcement>, now: i64) -> bool {
        items.truncate(MAX_ANNOUNCEMENTS);
        let changed = items != self.state.announcements;
        self.state.announcements = items;
        self.state.announcements_fetched_at = now;
        // Drop stale read/dismiss markers for items no longer present.
        let live: std::collections::HashSet<&str> =
            self.state.announcements.iter().map(|a| a.id.as_str()).collect();
        self.state.read_announcements.retain(|id| live.contains(id.as_str()));
        self.state.dismissed.retain(|id| live.contains(id.as_str()));
        self.save();
        changed
    }

    pub fn needs_announcements_refresh(&self, now: i64) -> bool {
        let at = self.state.announcements_fetched_at;
        at <= 0 || now < at || now.saturating_sub(at) >= ANNOUNCEMENTS_REFRESH_SECS
    }

    pub fn unread_count(&self) -> usize {
        let local = self.state.notifications.iter().filter(|n| !n.read).count();
        let remote = self
            .state
            .announcements
            .iter()
            .filter(|a| {
                a.published
                    && !self.state.dismissed.iter().any(|id| id == &a.id)
                    && !self.state.read_announcements.iter().any(|id| id == &a.id)
            })
            .count();
        local + remote
    }

    /// Build the popover model: pinned announcements/notifications first, then newest first.
    pub fn view(&self, locale: &str, now: i64) -> Vec<NotificationItem> {
        let mut entries: Vec<(bool, i64, NotificationItem)> = Vec::new();
        for a in &self.state.announcements {
            if !a.published || self.state.dismissed.iter().any(|id| id == &a.id) {
                continue;
            }
            let read = self.state.read_announcements.iter().any(|id| id == &a.id);
            let severity = a.severity.clone().unwrap_or_default();
            let kind = if matches!(severity.as_str(), "warning" | "critical" | "error") {
                "announcement-alert"
            } else {
                "announcement"
            };
            entries.push((
                a.pinned,
                date_sort_key(&a.date),
                NotificationItem {
                    id: a.id.clone().into(),
                    kind: kind.into(),
                    title: a.title.clone().into(),
                    body: a.body.clone().into(),
                    time: a.date.clone().into(),
                    read,
                    pinned: a.pinned,
                    action_url: a.url.clone().unwrap_or_default().into(),
                    severity: severity.into(),
                },
            ));
        }
        for n in &self.state.notifications {
            entries.push((
                n.pinned,
                n.timestamp,
                NotificationItem {
                    id: format!("local:{}", n.id).into(),
                    kind: n.kind.clone().into(),
                    title: n.title.clone().into(),
                    body: n.body.clone().into(),
                    time: relative_time(locale, n.timestamp, now).into(),
                    read: n.read,
                    pinned: n.pinned,
                    action_url: n.action_url.clone().unwrap_or_default().into(),
                    severity: "".into(),
                },
            ));
        }
        entries.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.id.cmp(&b.2.id))
        });
        entries.into_iter().map(|(_, _, item)| item).collect()
    }

    /// Resolve the click action for a popover row: `(kind, action_url)`.
    pub fn open_target(&self, view_id: &str) -> Option<(String, String)> {
        if let Some(local_id) = view_id.strip_prefix("local:") {
            let n = self.state.notifications.iter().find(|n| n.id == local_id)?;
            return Some((n.kind.clone(), n.action_url.clone().unwrap_or_default()));
        }
        let a = self.state.announcements.iter().find(|a| a.id == view_id)?;
        Some(("announcement".to_string(), a.url.clone().unwrap_or_default()))
    }

    /// Hook for followed-artist release notifications. The current client only stores locally
    /// followed artists (no fetched per-artist release feed), so nothing fabricates releases yet;
    /// when a release feed is added it should call this with a stable `release:<id>` key.
    #[allow(dead_code)]
    pub fn add_release_notification(
        &mut self,
        release_id: &str,
        artist: &str,
        release_title: &str,
        action_url: Option<String>,
        locale: &str,
        now: i64,
    ) -> bool {
        let title = localization::host_text(locale, "notif_release_title");
        let body = localization::host_format(locale, "notif_release_body", &[artist, release_title]);
        self.add_local(
            &format!("release:{release_id}"),
            "release",
            title,
            body,
            action_url,
            false,
            now,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "aira-notifications-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_announcements_filters_unpublished_and_invalid() {
        let raw = r#"{
            "version": 1,
            "items": [
                {"id":"a1","title":"Hello","body":"World","date":"2026-12-20","published":true,"pinned":true},
                {"id":"a2","title":"Draft","body":"Hidden","date":"2026-12-21","published":false},
                {"id":"","title":"No id","body":"x","date":"2026-12-21","published":true},
                {"id":"a1","title":"Duplicate","body":"x","date":"2026-12-21","published":true}
            ]
        }"#;
        let items = parse_announcements(raw).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "a1");
        assert!(items[0].pinned);
        assert!(parse_announcements(r#"{"version":99,"items":[]}"#).is_err());
        assert!(parse_announcements("not json").is_err());
    }

    #[test]
    fn state_persists_read_and_dismiss_and_orders_pinned_first() {
        let dir = temp_dir("state");
        let mut center = NotificationCenter::load(&dir);
        let ann = Announcement {
            id: "ann-1".into(),
            title: "Maintenance".into(),
            body: "Tonight".into(),
            date: "2026-12-20".into(),
            published: true,
            severity: None,
            url: Some("https://example.com".into()),
            pinned: true,
        };
        center.set_announcements(vec![ann], 1_000);
        center.add_local(
            "download:t1",
            "download",
            "Download complete".into(),
            "Track t1 is available offline".into(),
            None,
            false,
            2_000,
        );
        assert_eq!(center.unread_count(), 2);
        let view = center.view("en-US", 2_100);
        assert_eq!(view.len(), 2);
        assert_eq!(view[0].id.as_str(), "ann-1", "pinned announcement first");
        assert_eq!(view[1].id.as_str(), "local:download:t1");

        assert!(center.mark_all_read());
        assert_eq!(center.unread_count(), 0);

        let mut reloaded = NotificationCenter::load(&dir);
        assert_eq!(reloaded.unread_count(), 0);
        assert_eq!(reloaded.view("en-US", 2_100).len(), 2);

        assert!(reloaded.dismiss("local:download:t1"));
        assert!(reloaded.dismiss("ann-1"));
        assert!(reloaded.view("en-US", 2_100).is_empty());
        let reloaded = NotificationCenter::load(&dir);
        assert!(reloaded.view("en-US", 2_100).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dedupe_keeps_quiet_state_and_rejects_bad_network_fetch_shape() {
        let dir = temp_dir("dedupe");
        let mut center = NotificationCenter::load(&dir);
        center.add_local("sync", "sync-error", "Sync failed".into(), "a".into(), None, false, 100);
        center.mark_all_read();
        // Within the quiet window a repeat does not re-alert.
        assert!(!center.add_local("sync", "sync-error", "Sync failed".into(), "a".into(), None, false, 200));
        // Updating the visible body changes the list but keeps the read state.
        assert!(center.add_local("sync", "sync-error", "Sync failed".into(), "b".into(), None, false, 201));
        assert_eq!(center.unread_count(), 0);
        // After the quiet window it alerts again.
        assert!(center.add_local("sync", "sync-error", "Sync failed".into(), "c".into(), None, false, 100 + DEDUPE_QUIET_SECS + 1));
        assert_eq!(center.unread_count(), 1);
        assert!(center.needs_announcements_refresh(100));
        center.set_announcements(Vec::new(), 500);
        assert!(!center.needs_announcements_refresh(600));
        assert!(center.needs_announcements_refresh(500 + ANNOUNCEMENTS_REFRESH_SECS));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn date_sort_key_orders_iso_dates() {
        assert!(date_sort_key("2026-12-21") > date_sort_key("2026-12-20"));
        assert!(date_sort_key("2027-01-01") > date_sort_key("2026-12-31"));
        assert_eq!(format_date(0), "1970-01-01");
    }
}
