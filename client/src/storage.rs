//! Per-profile persistent storage: bookmarks, browsing history, saved tab sessions, and clear-data helpers.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde_json::{Value, json};

use crate::settings::write_json_atomic;

const MAX_BOOKMARKS: usize = 2_000;
const MAX_HISTORY_ENTRIES: usize = 5_000;
const MAX_DOWNLOAD_RECORDS: usize = 500;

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
        let Ok(bytes) = fs::read(path) else {
            return Self::default();
        };
        let Ok(Value::Array(array)) = serde_json::from_slice::<Value>(&bytes) else {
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
        let Ok(bytes) = fs::read(path) else {
            return Self::default();
        };
        let Ok(Value::Array(array)) = serde_json::from_slice::<Value>(&bytes) else {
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
}

/// Per-profile saved tab session stored in `session.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionStore {
    pub tabs: Vec<SavedTab>,
    pub active_index: usize,
}

impl SessionStore {
    pub fn path(profile_dir: &Path) -> PathBuf {
        profile_dir.join("session.json")
    }

    pub fn load(path: &Path) -> Self {
        let Ok(bytes) = fs::read(path) else {
            return Self::default();
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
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
                        Some(SavedTab {
                            url: url.to_owned(),
                            title,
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
        Self { tabs, active_index }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let tabs: Vec<Value> = self
            .tabs
            .iter()
            .filter(|t| is_recordable_url(&t.url))
            .map(|t| json!({ "url": t.url, "title": t.title }))
            .collect();
        let active = self.active_index.min(tabs.len().saturating_sub(1));
        write_json_atomic(
            path,
            &json!({
                "active_index": active,
                "tabs": tabs,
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
        let Ok(bytes) = fs::read(path) else {
            return Self::default();
        };
        let Ok(Value::Array(array)) = serde_json::from_slice::<Value>(&bytes) else {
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

/// Which categories of browsing data to clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClearDataOptions {
    pub history: bool,
    pub downloads: bool,
    pub session: bool,
    pub cache_and_cookies: bool,
}

/// Outcome of a clear-browsing-data operation, including any locked-file notices.
#[derive(Debug, Clone, Default)]
pub struct ClearDataReport {
    pub history_cleared: bool,
    pub downloads_cleared: bool,
    pub session_cleared: bool,
    pub cache_removed_items: usize,
    pub locked_items: usize,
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
        if self.cache_removed_items > 0 {
            parts.push(format!("{} cache/cookie item(s)", self.cache_removed_items));
        }
        if parts.is_empty() && self.locked_items == 0 {
            return "Nothing selected to clear.".to_owned();
        }
        let mut message = if parts.is_empty() {
            String::new()
        } else {
            format!("Cleared {}.", parts.join(", "))
        };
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

/// Clears selected browsing data from `profile_dir`, preserving `settings.json`, `bookmarks.json`, and `server.json`.
pub fn clear_profile_data(
    profile_dir: &Path,
    options: ClearDataOptions,
    history: &mut HistoryStore,
    downloads: &mut DownloadsStore,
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
    if options.cache_and_cookies {
        let preserve = [
            "settings.json",
            "bookmarks.json",
            "history.json",
            "downloads.json",
            "session.json",
            "server.json",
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
                },
                SavedTab {
                    url: "about:blank".to_owned(),
                    title: String::new(),
                },
                SavedTab {
                    url: "https://two.example/".to_owned(),
                    title: "Two".to_owned(),
                },
            ],
            active_index: 5,
        };
        session.save(&path).unwrap();
        let loaded = SessionStore::load(&path);
        assert_eq!(loaded.tabs.len(), 2);
        assert_eq!(loaded.active_index, 1);
    }

    #[test]
    fn clear_profile_data_preserves_settings_and_bookmarks() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("settings.json"), b"{}").unwrap();
        fs::write(dir.path().join("bookmarks.json"), b"[]").unwrap();
        fs::write(dir.path().join("server.json"), b"{}").unwrap();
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
            }],
            active_index: 0,
        }
        .save(&SessionStore::path(dir.path()))
        .unwrap();

        let mut downloads = DownloadsStore::default();
        downloads.record("a.zip", "https://example.com", "completed", 100, 100);
        downloads.save(&DownloadsStore::path(dir.path())).unwrap();

        let report = clear_profile_data(
            dir.path(),
            ClearDataOptions {
                history: true,
                downloads: true,
                session: true,
                cache_and_cookies: true,
            },
            &mut history,
            &mut downloads,
        )
        .unwrap();
        assert!(report.history_cleared);
        assert!(report.downloads_cleared);
        assert!(report.session_cleared);
        assert_eq!(report.cache_removed_items, 2);
        assert!(history.items().is_empty());
        assert!(dir.path().join("settings.json").exists());
        assert!(dir.path().join("bookmarks.json").exists());
        assert!(dir.path().join("server.json").exists());
        assert!(!dir.path().join("cache").exists());
        assert!(!dir.path().join("Cookies").exists());
        assert!(!SessionStore::path(dir.path()).exists());
    }
}
