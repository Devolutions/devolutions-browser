//! Per-profile persistent storage: bookmarks, browsing history, saved tab sessions, site preferences, and clear-data
//! helpers.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use now_browser_pdu::{NowBrowserPermission, NowBrowserPermissionRequest};
use serde_json::{Value, json};

use crate::launch;
use crate::settings::{read_json_or_quarantine, write_json_atomic};

const MAX_BOOKMARKS: usize = 2_000;
const MAX_HISTORY_ENTRIES: usize = 5_000;
const MAX_DOWNLOAD_RECORDS: usize = 500;
const MAX_CLOSED_TABS: usize = 20;
const MAX_SITE_PREF_ORIGINS: usize = 1_000;
const MIN_ZOOM_PERCENT: u16 = 25;
const MAX_ZOOM_PERCENT: u16 = 500;
const DEFAULT_ZOOM_PERCENT: u16 = 100;

fn now_unix_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn is_recordable_url(url: &str) -> bool {
    let trimmed = url.trim();
    !trimmed.is_empty()
        && !trimmed.starts_with("about:")
        && !trimmed.starts_with("data:")
        && !trimmed.starts_with("javascript:")
}

/// A saved bookmark entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bookmark {
    pub url: String,
    pub title: String,
    /// Optional folder name (`""` means top-level / Bookmarks bar).
    pub folder: String,
    pub added_at: u64,
}

/// Per-profile bookmarks stored in `bookmarks.json`.
#[derive(Debug, Clone, Default)]
pub struct BookmarksStore {
    items: Vec<Bookmark>,
}

impl BookmarksStore {
    pub fn path(profile_dir: &Path) -> PathBuf {
        profile_dir.join("bookmarks.json")
    }

    pub fn load(path: &Path) -> Self {
        let Some(Value::Array(array)) = read_json_or_quarantine(path) else {
            return Self::default();
        };
        let mut items = Vec::with_capacity(array.len().min(MAX_BOOKMARKS));
        for entry in array {
            let Some(obj) = entry.as_object() else { continue };
            let Some(url) = obj.get("url").and_then(Value::as_str).filter(|u| !u.is_empty()) else {
                continue;
            };
            let title = obj.get("title").and_then(Value::as_str).unwrap_or(url).to_owned();
            let folder = obj
                .get("folder")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_owned();
            let added_at = obj.get("added_at").and_then(Value::as_u64).unwrap_or(0);
            if !items.iter().any(|existing: &Bookmark| existing.url == url) {
                items.push(Bookmark {
                    url: url.to_owned(),
                    title,
                    folder,
                    added_at,
                });
            }
            if items.len() >= MAX_BOOKMARKS {
                break;
            }
        }
        Self { items }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let array: Vec<Value> = self
            .items
            .iter()
            .map(|b| {
                json!({
                    "url": b.url,
                    "title": b.title,
                    "folder": b.folder,
                    "added_at": b.added_at,
                })
            })
            .collect();
        write_json_atomic(path, &Value::Array(array))
    }

    pub fn items(&self) -> &[Bookmark] {
        &self.items
    }

    pub fn get(&self, url: &str) -> Option<&Bookmark> {
        self.items.iter().find(|b| b.url == url)
    }

    pub fn is_bookmarked(&self, url: &str) -> bool {
        self.items.iter().any(|b| b.url == url)
    }

    /// Distinct non-empty folder names sorted alphabetically.
    pub fn folders(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .items
            .iter()
            .map(|b| b.folder.trim())
            .filter(|f| !f.is_empty())
            .map(str::to_owned)
            .collect();
        names.sort_by_key(|a| a.to_ascii_lowercase());
        names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        names
    }

    /// Inserts or updates a bookmark's title and folder.
    pub fn upsert(&mut self, url: &str, title: &str, folder: &str) {
        let url = url.trim();
        if !is_recordable_url(url) {
            return;
        }
        let label = if title.trim().is_empty() {
            url.to_owned()
        } else {
            title.trim().to_owned()
        };
        let folder = folder.trim().to_owned();
        if let Some(existing) = self.items.iter_mut().find(|b| b.url == url) {
            existing.title = label;
            existing.folder = folder;
            return;
        }
        if self.items.len() >= MAX_BOOKMARKS {
            self.items.pop();
        }
        self.items.push(Bookmark {
            url: url.to_owned(),
            title: label,
            folder,
            added_at: now_unix_secs(),
        });
    }

    pub fn remove(&mut self, url: &str) -> bool {
        let before = self.items.len();
        self.items.retain(|b| b.url != url);
        self.items.len() != before
    }

    pub fn search(&self, query: &str) -> Vec<&Bookmark> {
        let needle = query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return self.items.iter().collect();
        }
        self.items
            .iter()
            .filter(|b| {
                b.title.to_ascii_lowercase().contains(&needle)
                    || b.url.to_ascii_lowercase().contains(&needle)
                    || b.folder.to_ascii_lowercase().contains(&needle)
            })
            .collect()
    }
}

/// A visited URL entry in browsing history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    pub url: String,
    pub title: String,
    pub last_visited: u64,
    pub visit_count: u64,
}

/// Per-profile browsing history stored in `history.json`, ordered most-recently visited first.
#[derive(Debug, Clone, Default)]
pub struct HistoryStore {
    items: Vec<HistoryEntry>,
}

impl HistoryStore {
    pub fn path(profile_dir: &Path) -> PathBuf {
        profile_dir.join("history.json")
    }

    pub fn load(path: &Path) -> Self {
        let Some(Value::Array(array)) = read_json_or_quarantine(path) else {
            return Self::default();
        };
        let mut items = Vec::with_capacity(array.len().min(MAX_HISTORY_ENTRIES));
        for entry in array {
            let Some(obj) = entry.as_object() else { continue };
            let Some(url) = obj.get("url").and_then(Value::as_str).filter(|u| is_recordable_url(u)) else {
                continue;
            };
            let title = obj.get("title").and_then(Value::as_str).unwrap_or("").to_owned();
            let last_visited = obj.get("last_visited").and_then(Value::as_u64).unwrap_or(0);
            let visit_count = obj.get("visit_count").and_then(Value::as_u64).unwrap_or(1).max(1);
            items.push(HistoryEntry {
                url: url.to_owned(),
                title,
                last_visited,
                visit_count,
            });
            if items.len() >= MAX_HISTORY_ENTRIES {
                break;
            }
        }
        items.sort_by(|a, b| b.last_visited.cmp(&a.last_visited));
        Self { items }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let array: Vec<Value> = self
            .items
            .iter()
            .map(|h| {
                json!({
                    "url": h.url,
                    "title": h.title,
                    "last_visited": h.last_visited,
                    "visit_count": h.visit_count,
                })
            })
            .collect();
        write_json_atomic(path, &Value::Array(array))
    }

    pub fn items(&self) -> &[HistoryEntry] {
        &self.items
    }

    /// Records a visit to `url`, returning `true` if history changed.
    pub fn record(&mut self, url: &str, title: &str) -> bool {
        let url = url.trim();
        if !is_recordable_url(url) {
            return false;
        }
        let clean_title = title.trim();
        let now = now_unix_secs();
        if let Some(pos) = self.items.iter().position(|h| h.url == url) {
            let mut entry = self.items.remove(pos);
            if !clean_title.is_empty() {
                entry.title = clean_title.to_owned();
            }
            // Avoid inflating visit_count when title updates shortly after URL commit.
            if now.saturating_sub(entry.last_visited) >= 2 {
                entry.visit_count = entry.visit_count.saturating_add(1);
            }
            entry.last_visited = now;
            self.items.insert(0, entry);
            return true;
        }
        self.items.insert(
            0,
            HistoryEntry {
                url: url.to_owned(),
                title: clean_title.to_owned(),
                last_visited: now,
                visit_count: 1,
            },
        );
        if self.items.len() > MAX_HISTORY_ENTRIES {
            self.items.truncate(MAX_HISTORY_ENTRIES);
        }
        true
    }

    pub fn remove(&mut self, url: &str) -> bool {
        let before = self.items.len();
        self.items.retain(|h| h.url != url);
        self.items.len() != before
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    pub fn search(&self, query: &str) -> Vec<&HistoryEntry> {
        let needle = query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return self.items.iter().collect();
        }
        self.items
            .iter()
            .filter(|h| h.title.to_ascii_lowercase().contains(&needle) || h.url.to_ascii_lowercase().contains(&needle))
            .collect()
    }
}

/// One tab stored in a saved session snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedTab {
    pub url: String,
    pub title: String,
    pub pinned: bool,
    pub muted: bool,
}

/// Per-profile saved tab session stored in `session.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionStore {
    pub tabs: Vec<SavedTab>,
    pub active_index: usize,
    /// Recently closed tab URLs (oldest first, most recently closed last) for `Ctrl+Shift+T`.
    pub closed_tabs: Vec<String>,
}

impl SessionStore {
    pub fn path(profile_dir: &Path) -> PathBuf {
        profile_dir.join("session.json")
    }

    pub fn load(path: &Path) -> Self {
        let Some(value) = read_json_or_quarantine(path) else {
            return Self::default();
        };
        let Some(obj) = value.as_object() else {
            return Self::default();
        };
        let tabs: Vec<SavedTab> = obj
            .get("tabs")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        let obj = item.as_object()?;
                        let url = obj.get("url").and_then(Value::as_str)?.trim();
                        if !is_recordable_url(url) {
                            return None;
                        }
                        let title = obj.get("title").and_then(Value::as_str).unwrap_or("").to_owned();
                        let pinned = obj.get("pinned").and_then(Value::as_bool).unwrap_or(false);
                        let muted = obj.get("muted").and_then(Value::as_bool).unwrap_or(false);
                        Some(SavedTab {
                            url: url.to_owned(),
                            title,
                            pinned,
                            muted,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let active_index = obj
            .get("active_index")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(0)
            .min(tabs.len().saturating_sub(1));
        let mut closed_tabs: Vec<String> = obj
            .get("closed_tabs")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|url| is_recordable_url(url))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if closed_tabs.len() > MAX_CLOSED_TABS {
            let overflow = closed_tabs.len() - MAX_CLOSED_TABS;
            closed_tabs.drain(..overflow);
        }
        Self {
            tabs,
            active_index,
            closed_tabs,
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let tabs: Vec<Value> = self
            .tabs
            .iter()
            .filter(|t| is_recordable_url(&t.url))
            .map(|t| {
                json!({
                    "url": t.url,
                    "title": t.title,
                    "pinned": t.pinned,
                    "muted": t.muted,
                })
            })
            .collect();
        let closed: Vec<&str> = self
            .closed_tabs
            .iter()
            .map(String::as_str)
            .filter(|url| is_recordable_url(url))
            .rev()
            .take(MAX_CLOSED_TABS)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let active = self.active_index.min(tabs.len().saturating_sub(1));
        write_json_atomic(
            path,
            &json!({
                "active_index": active,
                "tabs": tabs,
                "closed_tabs": closed,
            }),
        )
    }

    pub fn clear(path: &Path) -> Result<()> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}

/// A persisted completed or failed download record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadRecord {
    pub file_name: String,
    pub origin: String,
    /// `"completed"`, `"cancelled"`, or `"failed"`.
    pub outcome: String,
    pub received_bytes: u64,
    pub total_bytes: u64,
    pub timestamp: u64,
}

/// Per-profile download history stored in `downloads.json`, most recent first.
#[derive(Debug, Clone, Default)]
pub struct DownloadsStore {
    items: Vec<DownloadRecord>,
}

impl DownloadsStore {
    pub fn path(profile_dir: &Path) -> PathBuf {
        profile_dir.join("downloads.json")
    }

    pub fn load(path: &Path) -> Self {
        let Some(Value::Array(array)) = read_json_or_quarantine(path) else {
            return Self::default();
        };
        let mut items = Vec::with_capacity(array.len().min(MAX_DOWNLOAD_RECORDS));
        for entry in array {
            let Some(obj) = entry.as_object() else { continue };
            let Some(file_name) = obj.get("file_name").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            items.push(DownloadRecord {
                file_name: file_name.to_owned(),
                origin: obj.get("origin").and_then(Value::as_str).unwrap_or("").to_owned(),
                outcome: obj
                    .get("outcome")
                    .and_then(Value::as_str)
                    .unwrap_or("completed")
                    .to_owned(),
                received_bytes: obj.get("received_bytes").and_then(Value::as_u64).unwrap_or(0),
                total_bytes: obj.get("total_bytes").and_then(Value::as_u64).unwrap_or(0),
                timestamp: obj.get("timestamp").and_then(Value::as_u64).unwrap_or(0),
            });
            if items.len() >= MAX_DOWNLOAD_RECORDS {
                break;
            }
        }
        items.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
        Self { items }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let array: Vec<Value> = self
            .items
            .iter()
            .map(|d| {
                json!({
                    "file_name": d.file_name,
                    "origin": d.origin,
                    "outcome": d.outcome,
                    "received_bytes": d.received_bytes,
                    "total_bytes": d.total_bytes,
                    "timestamp": d.timestamp,
                })
            })
            .collect();
        write_json_atomic(path, &Value::Array(array))
    }

    pub fn items(&self) -> &[DownloadRecord] {
        &self.items
    }

    /// Returns `true` if a recent history entry already matches the terminal download snapshot (avoiding duplicate
    /// records when reconnecting to a live server that still lists previously completed downloads).
    pub fn matches_recent(&self, file_name: &str, outcome: &str, received_bytes: u64, total_bytes: u64) -> bool {
        let file_name = file_name.trim();
        self.items.iter().take(16).any(|d| {
            d.file_name == file_name
                && d.outcome == outcome
                && d.received_bytes == received_bytes
                && d.total_bytes == total_bytes
        })
    }

    pub fn record(&mut self, file_name: &str, origin: &str, outcome: &str, received_bytes: u64, total_bytes: u64) {
        let file_name = file_name.trim();
        if file_name.is_empty() {
            return;
        }
        let now = now_unix_secs();
        self.items
            .retain(|d| !(d.file_name == file_name && now.saturating_sub(d.timestamp) < 5));
        self.items.insert(
            0,
            DownloadRecord {
                file_name: file_name.to_owned(),
                origin: origin.trim().to_owned(),
                outcome: outcome.to_owned(),
                received_bytes,
                total_bytes,
                timestamp: now,
            },
        );
        if self.items.len() > MAX_DOWNLOAD_RECORDS {
            self.items.truncate(MAX_DOWNLOAD_RECORDS);
        }
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }
}

/// Extracts a normalized `scheme://host[:port]` origin for `http` and `https` URLs, stripping default ports.
/// Returns `None` for non-HTTP(S), malformed, or opaque origins so preferences are never keyed to blank/opaque pages.
pub fn canonical_origin(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    let scheme = if scheme.eq_ignore_ascii_case("https") {
        "https"
    } else if scheme.eq_ignore_ascii_case("http") {
        "http"
    } else {
        return None;
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    if host_port.is_empty()
        || host_port
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return None;
    }
    let (host, port) = if let Some(after_open) = host_port.strip_prefix('[') {
        let (addr, tail) = after_open.split_once(']')?;
        if addr.is_empty() {
            return None;
        }
        let port = if tail.is_empty() {
            None
        } else {
            let digits = tail.strip_prefix(':')?;
            if digits.is_empty() {
                return None;
            }
            Some(digits.parse::<u16>().ok()?)
        };
        (format!("[{}]", addr.to_ascii_lowercase()), port)
    } else if let Some((h, p)) = host_port.rsplit_once(':') {
        if h.is_empty() || p.is_empty() {
            return None;
        }
        (h.to_ascii_lowercase(), Some(p.parse::<u16>().ok()?))
    } else {
        (host_port.to_ascii_lowercase(), None)
    };
    let default_port = if scheme == "https" { 443 } else { 80 };
    match port {
        Some(p) if p != default_port => Some(format!("{scheme}://{host}:{p}")),
        _ => Some(format!("{scheme}://{host}")),
    }
}

/// Client-remembered decision for a website permission request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SitePermissionDecision {
    Allow,
    Deny,
}

impl SitePermissionDecision {
    fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "allow" => Some(Self::Allow),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }
}

/// Maps a known `NOW-BROWSER` permission to a stable storage key. Unknown permissions return `None` and are never
/// auto-remembered.
pub fn permission_key(permission: NowBrowserPermission) -> Option<&'static str> {
    if permission == NowBrowserPermission::CAMERA {
        Some("camera")
    } else if permission == NowBrowserPermission::MICROPHONE {
        Some("microphone")
    } else if permission == NowBrowserPermission::LOCATION {
        Some("location")
    } else if permission == NowBrowserPermission::NOTIFICATIONS {
        Some("notifications")
    } else if permission == NowBrowserPermission::AUTOMATIC_DOWNLOADS {
        Some("automatic_downloads")
    } else if permission == NowBrowserPermission::STORAGE_ACCESS {
        Some("storage_access")
    } else {
        None
    }
}

/// Maps a stored permission key back to its NOW-BROWSER permission code.
pub fn permission_from_key(key: &str) -> Option<NowBrowserPermission> {
    match key {
        "camera" => Some(NowBrowserPermission::CAMERA),
        "microphone" => Some(NowBrowserPermission::MICROPHONE),
        "location" => Some(NowBrowserPermission::LOCATION),
        "notifications" => Some(NowBrowserPermission::NOTIFICATIONS),
        "automatic_downloads" => Some(NowBrowserPermission::AUTOMATIC_DOWNLOADS),
        "storage_access" => Some(NowBrowserPermission::STORAGE_ACCESS),
        _ => None,
    }
}

pub fn permission_display_label(key: &str) -> &str {
    match key {
        "camera" => "Camera",
        "microphone" => "Microphone",
        "location" => "Location",
        "notifications" => "Notifications",
        "automatic_downloads" => "Automatic downloads",
        "storage_access" => "Cookies & site data",
        other => other,
    }
}

/// Client-side per-origin preferences (zoom percentage and remembered site permissions) persisted in `site_prefs.json`
/// so they survive ephemeral or restarted browser servers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SitePrefsStore {
    zoom: BTreeMap<String, u16>,
    zoom_last_used: BTreeMap<String, u64>,
    permissions: BTreeMap<String, BTreeMap<String, SitePermissionDecision>>,
    permissions_last_used: BTreeMap<String, u64>,
}

impl SitePrefsStore {
    pub fn path(profile_dir: &Path) -> PathBuf {
        profile_dir.join("site_prefs.json")
    }

    pub fn load(path: &Path) -> Self {
        let Some(root) = read_json_or_quarantine(path) else {
            return Self::default();
        };
        let mut store = Self::default();
        if let Some(map) = root.get("zoom").and_then(Value::as_object) {
            for (raw_origin, val) in map {
                let Some(origin) = canonical_origin(raw_origin) else {
                    continue;
                };
                let Some(percent) = val.as_u64().and_then(|v| u16::try_from(v).ok()) else {
                    continue;
                };
                let clamped = percent.clamp(MIN_ZOOM_PERCENT, MAX_ZOOM_PERCENT);
                if clamped != DEFAULT_ZOOM_PERCENT {
                    store.zoom.insert(origin, clamped);
                }
            }
        }
        if let Some(map) = root.get("zoom_last_used").and_then(Value::as_object) {
            for (raw_origin, val) in map {
                if let Some(origin) = canonical_origin(raw_origin)
                    && store.zoom.contains_key(&origin)
                    && let Some(ts) = val.as_u64()
                {
                    store.zoom_last_used.insert(origin, ts);
                }
            }
        }
        if let Some(map) = root.get("permissions").and_then(Value::as_object) {
            for (raw_origin, perms) in map {
                let Some(origin) = canonical_origin(raw_origin) else {
                    continue;
                };
                let Some(perms) = perms.as_object() else {
                    continue;
                };
                let mut entries = BTreeMap::new();
                for (key, val) in perms {
                    if let Some(decision) = val.as_str().and_then(SitePermissionDecision::parse) {
                        entries.insert(key.clone(), decision);
                    }
                }
                if !entries.is_empty() {
                    store.permissions.insert(origin, entries);
                }
            }
        }
        if let Some(map) = root.get("permissions_last_used").and_then(Value::as_object) {
            for (raw_origin, val) in map {
                if let Some(origin) = canonical_origin(raw_origin)
                    && store.permissions.contains_key(&origin)
                    && let Some(ts) = val.as_u64()
                {
                    store.permissions_last_used.insert(origin, ts);
                }
            }
        }
        store
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let mut zoom_obj = serde_json::Map::new();
        for (origin, &percent) in &self.zoom {
            zoom_obj.insert(origin.clone(), json!(percent));
        }
        let mut zoom_used_obj = serde_json::Map::new();
        for (origin, &ts) in &self.zoom_last_used {
            if self.zoom.contains_key(origin) {
                zoom_used_obj.insert(origin.clone(), json!(ts));
            }
        }
        let mut perms_obj = serde_json::Map::new();
        for (origin, perms) in &self.permissions {
            let mut inner = serde_json::Map::new();
            for (key, &decision) in perms {
                inner.insert(key.clone(), json!(decision.as_str()));
            }
            perms_obj.insert(origin.clone(), Value::Object(inner));
        }
        let mut perms_used_obj = serde_json::Map::new();
        for (origin, &ts) in &self.permissions_last_used {
            if self.permissions.contains_key(origin) {
                perms_used_obj.insert(origin.clone(), json!(ts));
            }
        }
        write_json_atomic(
            path,
            &json!({
                "version": 1,
                "zoom": Value::Object(zoom_obj),
                "zoom_last_used": Value::Object(zoom_used_obj),
                "permissions": Value::Object(perms_obj),
                "permissions_last_used": Value::Object(perms_used_obj),
            }),
        )
    }

    /// Returns whether any saved origin has explicitly allowed `permission_name` (e.g. `"location"`).
    pub fn has_allowed_permission(&self, permission_name: &str) -> bool {
        self.permissions
            .values()
            .any(|perms| perms.get(permission_name) == Some(&SitePermissionDecision::Allow))
    }

    /// Returns the remembered non-100% zoom percentage for `url`'s origin, if any.
    pub fn zoom_for_url(&self, url: &str) -> Option<u16> {
        let origin = canonical_origin(url)?;
        self.zoom.get(&origin).copied()
    }

    /// Records `percent` for `url`'s origin (`0` or `100` removes the override). Returns `true` if stored state changed.
    pub fn set_zoom_for_url(&mut self, url: &str, percent: u16) -> bool {
        self.set_zoom_for_url_at(url, percent, now_unix_secs())
    }

    fn set_zoom_for_url_at(&mut self, url: &str, percent: u16, timestamp: u64) -> bool {
        let Some(origin) = canonical_origin(url) else {
            return false;
        };
        if percent == 0 || percent == DEFAULT_ZOOM_PERCENT {
            self.zoom_last_used.remove(&origin);
            return self.zoom.remove(&origin).is_some();
        }
        let clamped = percent.clamp(MIN_ZOOM_PERCENT, MAX_ZOOM_PERCENT);
        if self.zoom.get(&origin) == Some(&clamped) {
            self.zoom_last_used.insert(origin, timestamp);
            return false;
        }
        if !self.zoom.contains_key(&origin) && self.zoom.len() >= MAX_SITE_PREF_ORIGINS {
            evict_lru(&mut self.zoom, &mut self.zoom_last_used);
        }
        self.zoom.insert(origin.clone(), clamped);
        self.zoom_last_used.insert(origin, timestamp);
        true
    }

    /// Returns a remembered decision for `origin` and `permissions`:
    /// - `Some(Deny)` if any requested permission is remembered as denied;
    /// - `Some(Allow)` if every requested permission is remembered as allowed;
    /// - `None` otherwise (the user must be prompted).
    pub fn permission_decision(
        &self,
        origin: &str,
        permissions: &[NowBrowserPermissionRequest],
    ) -> Option<SitePermissionDecision> {
        if permissions.is_empty() {
            return None;
        }
        let origin = canonical_origin(origin)?;
        let saved = self.permissions.get(&origin)?;
        let mut all_allowed = true;
        for req in permissions {
            let key = permission_key(req.permission)?;
            match saved.get(key) {
                Some(SitePermissionDecision::Deny) => return Some(SitePermissionDecision::Deny),
                Some(SitePermissionDecision::Allow) => {}
                None => all_allowed = false,
            }
        }
        all_allowed.then_some(SitePermissionDecision::Allow)
    }

    /// Saves `decision` for all recognized permissions in `permissions` under `origin`. Returns `true` if changed.
    pub fn record_permissions(
        &mut self,
        origin: &str,
        permissions: &[NowBrowserPermissionRequest],
        decision: SitePermissionDecision,
    ) -> bool {
        self.record_permissions_at(origin, permissions, decision, now_unix_secs())
    }

    fn record_permissions_at(
        &mut self,
        origin: &str,
        permissions: &[NowBrowserPermissionRequest],
        decision: SitePermissionDecision,
        timestamp: u64,
    ) -> bool {
        let Some(origin) = canonical_origin(origin) else {
            return false;
        };
        let keys: Vec<&'static str> = permissions
            .iter()
            .filter_map(|req| permission_key(req.permission))
            .collect();
        if keys.is_empty() {
            return false;
        }
        if !self.permissions.contains_key(&origin) && self.permissions.len() >= MAX_SITE_PREF_ORIGINS {
            evict_lru(&mut self.permissions, &mut self.permissions_last_used);
        }
        self.permissions_last_used.insert(origin.clone(), timestamp);
        let entry = self.permissions.entry(origin).or_default();
        let mut changed = false;
        for key in keys {
            if entry.insert(key.to_owned(), decision) != Some(decision) {
                changed = true;
            }
        }
        changed
    }

    pub fn permission_entries(&self) -> Vec<(String, String, SitePermissionDecision)> {
        let mut entries = Vec::new();
        for (origin, perms) in &self.permissions {
            for (key, &decision) in perms {
                entries.push((origin.clone(), key.clone(), decision));
            }
        }
        entries
    }

    pub fn remove_permission(&mut self, origin: &str, key: &str) -> bool {
        let Some(origin) = canonical_origin(origin) else {
            return false;
        };
        let Some(perms) = self.permissions.get_mut(&origin) else {
            return false;
        };
        let removed = perms.remove(key).is_some();
        if perms.is_empty() {
            self.permissions.remove(&origin);
            self.permissions_last_used.remove(&origin);
        }
        removed
    }

    pub fn zoom_entries(&self) -> Vec<(String, u16)> {
        self.zoom.iter().map(|(origin, &pct)| (origin.clone(), pct)).collect()
    }

    pub fn remove_zoom(&mut self, origin: &str) -> bool {
        let Some(origin) = canonical_origin(origin) else {
            return false;
        };
        self.zoom_last_used.remove(&origin);
        self.zoom.remove(&origin).is_some()
    }

    pub fn clear(&mut self) {
        self.zoom.clear();
        self.zoom_last_used.clear();
        self.permissions.clear();
        self.permissions_last_used.clear();
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.zoom.is_empty() && self.permissions.is_empty()
    }
}

fn evict_lru<V>(map: &mut BTreeMap<String, V>, last_used: &mut BTreeMap<String, u64>) {
    let victim = map
        .keys()
        .min_by_key(|origin| (last_used.get(*origin).copied().unwrap_or(0), (*origin).as_str()))
        .cloned();
    if let Some(origin) = victim {
        map.remove(&origin);
        last_used.remove(&origin);
    }
}

/// Whether local CEF profile files in `profile_dir` belong to the active browser server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClearScope {
    /// Local profile: CEF cache/cookies live in `profile_dir` alongside client JSON stores.
    LocalProfile,
    /// Connected to a remote/ephemeral server: only client-side JSON stores exist locally.
    ClientOnly,
}

/// Which categories of browsing data to clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClearDataOptions {
    pub history: bool,
    pub downloads: bool,
    pub session: bool,
    pub site_prefs: bool,
    pub cache_and_cookies: bool,
}

/// Outcome of a clear-browsing-data operation, including any locked-file or remote-scope notices.
#[derive(Debug, Clone, Default)]
pub struct ClearDataReport {
    pub history_cleared: bool,
    pub downloads_cleared: bool,
    pub session_cleared: bool,
    pub site_prefs_cleared: bool,
    pub cache_removed_items: usize,
    pub locked_items: usize,
    pub remote_cache_skipped: bool,
}

impl ClearDataReport {
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.history_cleared {
            parts.push("browsing history".to_owned());
        }
        if self.downloads_cleared {
            parts.push("download history".to_owned());
        }
        if self.session_cleared {
            parts.push("saved session".to_owned());
        }
        if self.site_prefs_cleared {
            parts.push("site permissions and zoom".to_owned());
        }
        if self.cache_removed_items > 0 {
            parts.push(format!("{} cache/cookie item(s)", self.cache_removed_items));
        }
        if parts.is_empty() && self.locked_items == 0 && !self.remote_cache_skipped {
            return "Nothing selected to clear.".to_owned();
        }
        let mut message = if parts.is_empty() {
            String::new()
        } else {
            format!("Cleared {}.", parts.join(", "))
        };
        if self.remote_cache_skipped {
            if !message.is_empty() {
                message.push(' ');
            }
            message.push_str("Cookies, cache, and site storage live on the remote server and cannot be cleared here.");
        }
        if self.locked_items > 0 {
            if !message.is_empty() {
                message.push(' ');
            }
            message.push_str(&format!(
                "{} file(s) are in use by the running browser process; close this profile and clear again to wipe active cookies.",
                self.locked_items
            ));
        }
        message
    }
}

/// Clears selected browsing data from `profile_dir`, preserving client JSON stores and active local-server lock/host
/// metadata (`ironrdp-browser.lock` and `ironrdp-browser.host.json`).
pub fn clear_profile_data(
    profile_dir: &Path,
    scope: ClearScope,
    options: ClearDataOptions,
    history: &mut HistoryStore,
    downloads: &mut DownloadsStore,
    site_prefs: &mut SitePrefsStore,
) -> Result<ClearDataReport> {
    let mut report = ClearDataReport::default();
    if options.history {
        history.clear();
        history.save(&HistoryStore::path(profile_dir))?;
        report.history_cleared = true;
    }
    if options.downloads {
        downloads.clear();
        downloads.save(&DownloadsStore::path(profile_dir))?;
        report.downloads_cleared = true;
    }
    if options.session {
        SessionStore::clear(&SessionStore::path(profile_dir))?;
        report.session_cleared = true;
    }
    if options.site_prefs {
        site_prefs.clear();
        site_prefs.save(&SitePrefsStore::path(profile_dir))?;
        report.site_prefs_cleared = true;
    }
    if options.cache_and_cookies {
        match scope {
            ClearScope::ClientOnly => {
                report.remote_cache_skipped = true;
            }
            ClearScope::LocalProfile => {
                let preserve = [
                    "settings.json",
                    "bookmarks.json",
                    "history.json",
                    "downloads.json",
                    "session.json",
                    "site_prefs.json",
                    "server.json",
                    launch::LOCK_FILE,
                    launch::HOST_FILE,
                    launch::CONTAINER_HOST_FILE,
                    launch::CONTAINER_VOLUME_FILE,
                ];
                if let Ok(entries) = fs::read_dir(profile_dir) {
                    for entry in entries.flatten() {
                        let name = entry.file_name();
                        let name_str = name.to_string_lossy();
                        if preserve.iter().any(|keep| name_str.eq_ignore_ascii_case(keep)) {
                            continue;
                        }
                        let path = entry.path();
                        let outcome = if path.is_dir() {
                            fs::remove_dir_all(&path)
                        } else {
                            fs::remove_file(&path)
                        };
                        match outcome {
                            Ok(()) => report.cache_removed_items += 1,
                            Err(_) => report.locked_items += 1,
                        }
                    }
                }
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bookmarks_upsert_search_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = BookmarksStore::path(dir.path());
        let mut store = BookmarksStore::default();
        store.upsert("https://rust-lang.org/", "Rust", "");
        assert!(store.is_bookmarked("https://rust-lang.org/"));
        store.upsert("https://devolutions.net/", "Devolutions", "");
        store.save(&path).unwrap();

        let mut loaded = BookmarksStore::load(&path);
        assert_eq!(loaded.items().len(), 2);
        assert_eq!(loaded.search("devo").len(), 1);
        loaded.upsert("https://devolutions.net/", "Devolutions", "Work");
        assert_eq!(loaded.folders(), vec!["Work"]);
        assert_eq!(loaded.search("work").len(), 1);
        assert!(loaded.remove("https://rust-lang.org/"));
        assert!(!loaded.is_bookmarked("https://rust-lang.org/"));
    }

    #[test]
    fn downloads_store_records_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = DownloadsStore::path(dir.path());
        let mut store = DownloadsStore::default();
        store.record("report.pdf", "https://example.com", "completed", 1024, 1024);
        store.save(&path).unwrap();
        let loaded = DownloadsStore::load(&path);
        assert_eq!(loaded.items().len(), 1);
        assert_eq!(loaded.items()[0].file_name, "report.pdf");
    }

    #[test]
    fn history_deduplicates_skips_about_blank_and_orders_recent_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = HistoryStore::path(dir.path());
        let mut store = HistoryStore::default();
        assert!(!store.record("about:blank", "New Tab"));
        assert!(store.record("https://a.example/", "Alpha"));
        assert!(store.record("https://b.example/", "Beta"));
        assert!(store.record("https://a.example/", "Alpha Updated"));
        assert_eq!(store.items()[0].url, "https://a.example/");
        assert_eq!(store.items()[0].title, "Alpha Updated");
        assert_eq!(store.items().len(), 2);
        store.save(&path).unwrap();

        let loaded = HistoryStore::load(&path);
        assert_eq!(loaded.items().len(), 2);
        assert_eq!(loaded.search("beta").len(), 1);
    }

    #[test]
    fn session_store_round_trips_and_filters_blank_tabs() {
        let dir = tempfile::tempdir().unwrap();
        let path = SessionStore::path(dir.path());
        let session = SessionStore {
            tabs: vec![
                SavedTab {
                    url: "https://one.example/".to_owned(),
                    title: "One".to_owned(),
                    pinned: true,
                    muted: false,
                },
                SavedTab {
                    url: "about:blank".to_owned(),
                    title: String::new(),
                    pinned: false,
                    muted: false,
                },
                SavedTab {
                    url: "https://two.example/".to_owned(),
                    title: "Two".to_owned(),
                    pinned: false,
                    muted: true,
                },
            ],
            active_index: 5,
            closed_tabs: vec!["https://closed.example/".to_owned(), "about:blank".to_owned()],
        };
        session.save(&path).unwrap();
        let loaded = SessionStore::load(&path);
        assert_eq!(loaded.tabs.len(), 2);
        assert!(loaded.tabs[0].pinned);
        assert!(!loaded.tabs[0].muted);
        assert!(!loaded.tabs[1].pinned);
        assert!(loaded.tabs[1].muted);
        assert_eq!(loaded.active_index, 1);
        assert_eq!(loaded.closed_tabs, vec!["https://closed.example/"]);
    }

    #[test]
    fn site_prefs_evicts_least_recently_used_origin() {
        let mut store = SitePrefsStore::default();
        // Insert an alphabetically-early origin with a NEWER timestamp than the others.
        assert!(store.set_zoom_for_url_at("https://aaa.example/", 125, 10_000));
        for idx in 1..MAX_SITE_PREF_ORIGINS {
            let url = format!("https://z-{idx:04}.example/");
            assert!(store.set_zoom_for_url_at(&url, 110, idx as u64));
        }
        // Adding one more origin must evict `z-0001` (timestamp 1), NOT `aaa.example` (timestamp 10_000).
        assert!(store.set_zoom_for_url_at("https://newest.example/", 150, 20_000));
        assert_eq!(store.zoom_for_url("https://aaa.example/"), Some(125));
        assert_eq!(store.zoom_for_url("https://z-0001.example/"), None);
        assert_eq!(store.zoom_for_url("https://newest.example/"), Some(150));
    }

    #[test]
    fn canonical_origin_normalizes_http_and_rejects_opaque() {
        assert_eq!(
            canonical_origin("https://Example.COM:443/path?q=1"),
            Some("https://example.com".to_owned())
        );
        assert_eq!(
            canonical_origin("http://LOCALHOST:80/foo"),
            Some("http://localhost".to_owned())
        );
        assert_eq!(
            canonical_origin("http://localhost:8080/foo"),
            Some("http://localhost:8080".to_owned())
        );
        assert_eq!(
            canonical_origin("https://[::1]:443/app"),
            Some("https://[::1]".to_owned())
        );
        assert_eq!(
            canonical_origin("https://[::1]:8443/app"),
            Some("https://[::1]:8443".to_owned())
        );
        for opaque in [
            "",
            "about:blank",
            "data:text/html,hi",
            "file:///etc/hosts",
            "null",
            "https://",
        ] {
            assert_eq!(canonical_origin(opaque), None, "input {opaque:?}");
        }
    }

    #[test]
    fn site_prefs_round_trips_zoom_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = SitePrefsStore::path(dir.path());
        let mut store = SitePrefsStore::default();

        assert!(store.set_zoom_for_url("https://App.Example.com:443/dash", 125));
        assert!(!store.set_zoom_for_url("https://app.example.com/other", 125));
        assert_eq!(store.zoom_for_url("https://app.example.com/settings"), Some(125));
        assert!(!store.set_zoom_for_url("about:blank", 150));

        let loc = NowBrowserPermissionRequest {
            permission: NowBrowserPermission::LOCATION,
            optional: false,
            label: "know your location".to_owned(),
            detail: String::new(),
        };
        let notif = NowBrowserPermissionRequest {
            permission: NowBrowserPermission::NOTIFICATIONS,
            optional: false,
            label: "show notifications".to_owned(),
            detail: String::new(),
        };
        assert!(store.record_permissions(
            "https://app.example.com",
            std::slice::from_ref(&loc),
            SitePermissionDecision::Allow
        ));
        assert_eq!(
            store.permission_decision("https://app.example.com:443/page", std::slice::from_ref(&loc)),
            Some(SitePermissionDecision::Allow)
        );
        assert_eq!(
            store.permission_decision("https://app.example.com", &[loc.clone(), notif.clone()]),
            None,
            "missing permission must still prompt"
        );
        assert!(store.record_permissions(
            "https://app.example.com",
            std::slice::from_ref(&notif),
            SitePermissionDecision::Deny
        ));
        assert_eq!(
            store.permission_decision("https://app.example.com", &[loc.clone(), notif.clone()]),
            Some(SitePermissionDecision::Deny),
            "any denied permission in a bundle denies the request"
        );
        store.save(&path).unwrap();

        let mut loaded = SitePrefsStore::load(&path);
        assert_eq!(loaded.zoom_for_url("https://app.example.com/"), Some(125));
        assert_eq!(
            loaded.permission_decision("https://app.example.com", &[loc]),
            Some(SitePermissionDecision::Allow)
        );
        assert!(loaded.set_zoom_for_url("https://app.example.com/", 100));
        assert_eq!(loaded.zoom_for_url("https://app.example.com/"), None);
    }

    #[test]
    fn site_prefs_manages_camera_microphone_permissions_and_zoom_entries() {
        assert_eq!(permission_key(NowBrowserPermission::CAMERA), Some("camera"));
        assert_eq!(permission_key(NowBrowserPermission::MICROPHONE), Some("microphone"));
        assert_eq!(permission_display_label("camera"), "Camera");
        assert_eq!(permission_display_label("microphone"), "Microphone");
        assert_eq!(permission_display_label("custom"), "custom");

        let mut store = SitePrefsStore::default();
        let cam = NowBrowserPermissionRequest {
            permission: NowBrowserPermission::CAMERA,
            optional: false,
            label: "use your camera".to_owned(),
            detail: String::new(),
        };
        let mic = NowBrowserPermissionRequest {
            permission: NowBrowserPermission::MICROPHONE,
            optional: false,
            label: "use your microphone".to_owned(),
            detail: String::new(),
        };
        assert!(store.record_permissions("https://meet.example.com", &[cam, mic], SitePermissionDecision::Allow));
        assert!(store.set_zoom_for_url("https://docs.example.com", 125));
        assert_eq!(
            store.permission_entries(),
            vec![
                (
                    "https://meet.example.com".to_owned(),
                    "camera".to_owned(),
                    SitePermissionDecision::Allow
                ),
                (
                    "https://meet.example.com".to_owned(),
                    "microphone".to_owned(),
                    SitePermissionDecision::Allow
                ),
            ]
        );
        assert_eq!(store.zoom_entries(), vec![("https://docs.example.com".to_owned(), 125)]);
        assert!(store.remove_permission("https://meet.example.com", "camera"));
        assert_eq!(store.permission_entries().len(), 1);
        assert!(store.remove_permission("https://meet.example.com", "microphone"));
        assert!(store.permission_entries().is_empty());
        assert!(store.remove_zoom("https://docs.example.com"));
        assert!(store.zoom_entries().is_empty());
    }

    #[test]
    fn clear_profile_data_preserves_settings_bookmarks_and_server_metadata() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("settings.json"), b"{}").unwrap();
        fs::write(dir.path().join("bookmarks.json"), b"[]").unwrap();
        fs::write(dir.path().join("server.json"), b"{}").unwrap();
        fs::write(dir.path().join(launch::LOCK_FILE), b"").unwrap();
        fs::write(dir.path().join(launch::HOST_FILE), br#"{"artifacts":"C:/run"}"#).unwrap();
        fs::write(
            dir.path().join(launch::CONTAINER_VOLUME_FILE),
            b"devolutions-browser-profile-test",
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("cache")).unwrap();
        fs::write(dir.path().join("cache").join("data"), b"abc").unwrap();
        fs::write(dir.path().join("Cookies"), b"cookie").unwrap();

        let mut history = HistoryStore::default();
        history.record("https://example.com/", "Example");
        history.save(&HistoryStore::path(dir.path())).unwrap();
        SessionStore {
            tabs: vec![SavedTab {
                url: "https://example.com/".to_owned(),
                title: "Example".to_owned(),
                pinned: false,
                muted: false,
            }],
            active_index: 0,
            closed_tabs: Vec::new(),
        }
        .save(&SessionStore::path(dir.path()))
        .unwrap();

        let mut downloads = DownloadsStore::default();
        downloads.record("a.zip", "https://example.com", "completed", 100, 100);
        downloads.save(&DownloadsStore::path(dir.path())).unwrap();

        let mut site_prefs = SitePrefsStore::default();
        site_prefs.set_zoom_for_url("https://example.com/", 125);
        site_prefs.save(&SitePrefsStore::path(dir.path())).unwrap();

        let report = clear_profile_data(
            dir.path(),
            ClearScope::LocalProfile,
            ClearDataOptions {
                history: true,
                downloads: true,
                session: true,
                site_prefs: true,
                cache_and_cookies: true,
            },
            &mut history,
            &mut downloads,
            &mut site_prefs,
        )
        .unwrap();
        assert!(report.history_cleared);
        assert!(report.downloads_cleared);
        assert!(report.session_cleared);
        assert!(report.site_prefs_cleared);
        assert_eq!(report.cache_removed_items, 2);
        assert_eq!(report.locked_items, 0);
        assert!(history.items().is_empty());
        assert!(site_prefs.is_empty());
        assert!(dir.path().join("settings.json").exists());
        assert!(dir.path().join("bookmarks.json").exists());
        assert!(dir.path().join("server.json").exists());
        assert!(dir.path().join("site_prefs.json").exists());
        assert!(dir.path().join(launch::LOCK_FILE).exists());
        assert!(dir.path().join(launch::HOST_FILE).exists());
        assert!(dir.path().join(launch::CONTAINER_VOLUME_FILE).exists());
        assert!(!dir.path().join("cache").exists());
        assert!(!dir.path().join("Cookies").exists());
        assert!(!SessionStore::path(dir.path()).exists());
    }

    #[test]
    fn clear_profile_data_client_only_leaves_local_cef_files_untouched() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Cookies"), b"local-cef").unwrap();
        let mut history = HistoryStore::default();
        history.record("https://example.com/", "Example");
        let mut downloads = DownloadsStore::default();
        let mut site_prefs = SitePrefsStore::default();
        site_prefs.set_zoom_for_url("https://example.com/", 150);

        let report = clear_profile_data(
            dir.path(),
            ClearScope::ClientOnly,
            ClearDataOptions {
                history: true,
                downloads: false,
                session: false,
                site_prefs: true,
                cache_and_cookies: true,
            },
            &mut history,
            &mut downloads,
            &mut site_prefs,
        )
        .unwrap();
        assert!(report.history_cleared);
        assert!(report.site_prefs_cleared);
        assert!(report.remote_cache_skipped);
        assert_eq!(report.cache_removed_items, 0);
        assert!(
            dir.path().join("Cookies").exists(),
            "client-only scope must not delete local CEF files"
        );
        assert!(report.summary().contains("remote server"));
    }
}
