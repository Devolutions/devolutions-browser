//! Per-profile browser settings and application-wide window state.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use serde_json::{Value, json};

pub const DEFAULT_HOMEPAGE: &str = "https://www.google.com/";
pub const DEFAULT_IDLE_TIMEOUT_SECONDS: u64 = 120;
pub const MIN_IDLE_TIMEOUT_SECONDS: u64 = 10;
pub const MAX_IDLE_TIMEOUT_SECONDS: u64 = 86_400;

/// Search engine used when the user enters a non-URL query in the address bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchEngine {
    #[default]
    Google,
    DuckDuckGo,
    Bing,
    Brave,
    Custom,
}

impl SearchEngine {
    pub const ALL: [Self; 5] = [Self::Google, Self::DuckDuckGo, Self::Bing, Self::Brave, Self::Custom];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Google => "google",
            Self::DuckDuckGo => "duckduckgo",
            Self::Bing => "bing",
            Self::Brave => "brave",
            Self::Custom => "custom",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Google => "Google",
            Self::DuckDuckGo => "DuckDuckGo",
            Self::Bing => "Bing",
            Self::Brave => "Brave Search",
            Self::Custom => "Custom",
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id {
            "duckduckgo" => Self::DuckDuckGo,
            "bing" => Self::Bing,
            "brave" => Self::Brave,
            "custom" => Self::Custom,
            _ => Self::Google,
        }
    }

    pub const fn template(self) -> &'static str {
        match self {
            Self::Google => "https://www.google.com/search?q={query}",
            Self::DuckDuckGo => "https://duckduckgo.com/?q={query}",
            Self::Bing => "https://www.bing.com/search?q={query}",
            Self::Brave => "https://search.brave.com/search?q={query}",
            Self::Custom => "https://www.google.com/search?q={query}",
        }
    }

    pub const fn index(self) -> usize {
        match self {
            Self::Google => 0,
            Self::DuckDuckGo => 1,
            Self::Bing => 2,
            Self::Brave => 3,
            Self::Custom => 4,
        }
    }

    pub fn from_index(index: usize) -> Self {
        Self::ALL.get(index).copied().unwrap_or_default()
    }
}

/// Visual appearance theme preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeMode {
    /// Follow the operating system's light or dark preference.
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub const fn id(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "System default",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::System,
        }
    }

    pub const fn index(self) -> usize {
        match self {
            Self::System => 0,
            Self::Light => 1,
            Self::Dark => 2,
        }
    }

    pub fn from_index(index: usize) -> Self {
        Self::ALL.get(index).copied().unwrap_or_default()
    }
}

/// What tabs open when launching a profile whose server was not already running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StartupBehavior {
    /// Open the New Tab page (or custom new tab URL when configured).
    #[default]
    NewTab,
    /// Reopen the tabs from the previous session (or the New Tab page if none were saved).
    RestoreTabs,
    /// Open the configured homepage.
    Homepage,
}

impl StartupBehavior {
    pub const ALL: [Self; 3] = [Self::NewTab, Self::RestoreTabs, Self::Homepage];

    pub const fn id(self) -> &'static str {
        match self {
            Self::NewTab => "new_tab",
            Self::RestoreTabs => "restore",
            Self::Homepage => "homepage",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::NewTab => "Open the New Tab page",
            Self::RestoreTabs => "Continue where I left off",
            Self::Homepage => "Open homepage",
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id {
            "restore" => Self::RestoreTabs,
            "homepage" => Self::Homepage,
            "new_tab" | "blank" => Self::NewTab,
            _ => Self::NewTab,
        }
    }

    pub const fn index(self) -> usize {
        match self {
            Self::NewTab => 0,
            Self::RestoreTabs => 1,
            Self::Homepage => 2,
        }
    }

    pub fn from_index(index: usize) -> Self {
        Self::ALL.get(index).copied().unwrap_or_default()
    }
}

/// Persistent per-profile browser settings stored in `settings.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub homepage: String,
    pub new_tab_url: String,
    pub search_engine: SearchEngine,
    pub custom_search_url: String,
    pub startup: StartupBehavior,
    pub theme: ThemeMode,
    pub show_bookmarks_bar: bool,
    pub show_home_button: bool,
    pub proxy_server: String,
    pub proxy_bypass_list: String,
    pub idle_timeout_seconds: u64,
    pub allow_media: Vec<String>,
    pub allow_location: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            homepage: DEFAULT_HOMEPAGE.to_owned(),
            new_tab_url: String::new(),
            search_engine: SearchEngine::Google,
            custom_search_url: String::new(),
            startup: StartupBehavior::NewTab,
            theme: ThemeMode::System,
            show_bookmarks_bar: false,
            show_home_button: false,
            proxy_server: String::new(),
            proxy_bypass_list: String::new(),
            idle_timeout_seconds: DEFAULT_IDLE_TIMEOUT_SECONDS,
            allow_media: Vec::new(),
            allow_location: Vec::new(),
        }
    }
}

impl Settings {
    /// Path to `settings.json` inside `profile_dir`.
    pub fn path(profile_dir: &Path) -> PathBuf {
        profile_dir.join("settings.json")
    }

    /// Loads settings from `path`, falling back to defaults if missing or unreadable.
    pub fn load(path: &Path) -> Self {
        let Some(value) = read_json_or_quarantine(path) else {
            return Self::default();
        };
        Self::from_json(&value)
    }

    /// Saves settings atomically to `path`.
    pub fn save(&self, path: &Path) -> Result<()> {
        write_json_atomic(path, &self.to_json())
    }

    /// Effective homepage URL, falling back to [`DEFAULT_HOMEPAGE`] when blank.
    pub fn effective_homepage(&self) -> &str {
        let trimmed = self.homepage.trim();
        if trimmed.is_empty() { DEFAULT_HOMEPAGE } else { trimmed }
    }

    /// Effective URL for newly opened tabs (`None` means `about:blank`).
    pub fn effective_new_tab_url(&self) -> Option<&str> {
        let trimmed = self.new_tab_url.trim();
        (!trimmed.is_empty() && trimmed != "about:blank").then_some(trimmed)
    }

    /// Active search URL template containing `{query}` or `%s`.
    pub fn search_template(&self) -> &str {
        if self.search_engine == SearchEngine::Custom {
            let trimmed = self.custom_search_url.trim();
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                return trimmed;
            }
        }
        self.search_engine.template()
    }

    /// Builds a search URL for the already percent-encoded `encoded_query`.
    pub fn format_search_url(&self, encoded_query: &str) -> String {
        let template = self.search_template();
        if template.contains("{query}") {
            template.replace("{query}", encoded_query)
        } else if template.contains("%s") {
            template.replace("%s", encoded_query)
        } else {
            format!("{template}{encoded_query}")
        }
    }

    fn from_json(value: &Value) -> Self {
        let defaults = Self::default();
        let Some(obj) = value.as_object() else {
            return defaults;
        };
        let str_field = |key: &str, default: String| -> String {
            obj.get(key).and_then(Value::as_str).map_or(default, str::to_owned)
        };
        let bool_field =
            |key: &str, default: bool| -> bool { obj.get(key).and_then(Value::as_bool).unwrap_or(default) };
        let list_field = |key: &str| -> Vec<String> {
            obj.get(key)
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        let idle = obj
            .get("idle_timeout_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(defaults.idle_timeout_seconds)
            .clamp(MIN_IDLE_TIMEOUT_SECONDS, MAX_IDLE_TIMEOUT_SECONDS);
        Self {
            homepage: str_field("homepage", defaults.homepage),
            new_tab_url: str_field("new_tab_url", defaults.new_tab_url),
            search_engine: obj
                .get("search_engine")
                .and_then(Value::as_str)
                .map_or(defaults.search_engine, SearchEngine::from_id),
            custom_search_url: str_field("custom_search_url", defaults.custom_search_url),
            startup: obj
                .get("startup")
                .and_then(Value::as_str)
                .map_or(defaults.startup, StartupBehavior::from_id),
            theme: obj
                .get("theme")
                .and_then(Value::as_str)
                .map_or(defaults.theme, ThemeMode::from_id),
            show_bookmarks_bar: bool_field("show_bookmarks_bar", defaults.show_bookmarks_bar),
            show_home_button: bool_field("show_home_button", defaults.show_home_button),
            proxy_server: str_field("proxy_server", defaults.proxy_server),
            proxy_bypass_list: str_field("proxy_bypass_list", defaults.proxy_bypass_list),
            idle_timeout_seconds: idle,
            allow_media: list_field("allow_media"),
            allow_location: list_field("allow_location"),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "homepage": self.homepage,
            "new_tab_url": self.new_tab_url,
            "search_engine": self.search_engine.id(),
            "custom_search_url": self.custom_search_url,
            "startup": self.startup.id(),
            "theme": self.theme.id(),
            "show_bookmarks_bar": self.show_bookmarks_bar,
            "show_home_button": self.show_home_button,
            "proxy_server": self.proxy_server,
            "proxy_bypass_list": self.proxy_bypass_list,
            "idle_timeout_seconds": self.idle_timeout_seconds.clamp(MIN_IDLE_TIMEOUT_SECONDS, MAX_IDLE_TIMEOUT_SECONDS),
            "allow_media": self.allow_media,
            "allow_location": self.allow_location,
        })
    }
}

/// Persisted main window size and maximized state in `app.json`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowBounds {
    pub width: f64,
    pub height: f64,
    pub maximized: bool,
}

impl Default for WindowBounds {
    fn default() -> Self {
        Self {
            width: 1280.0,
            height: 800.0,
            maximized: false,
        }
    }
}

impl WindowBounds {
    pub const MIN_WIDTH: f64 = 640.0;
    pub const MAX_WIDTH: f64 = 3840.0;
    pub const MIN_HEIGHT: f64 = 400.0;
    pub const MAX_HEIGHT: f64 = 2160.0;

    pub fn path(data_root: &Path) -> PathBuf {
        data_root.join("app.json")
    }

    pub fn clamped(self) -> Self {
        let width = if self.width.is_finite() {
            self.width.clamp(Self::MIN_WIDTH, Self::MAX_WIDTH)
        } else {
            Self::default().width
        };
        let height = if self.height.is_finite() {
            self.height.clamp(Self::MIN_HEIGHT, Self::MAX_HEIGHT)
        } else {
            Self::default().height
        };
        Self {
            width,
            height,
            maximized: self.maximized,
        }
    }

    pub fn load(path: &Path) -> Self {
        let Some(value) = read_json_or_quarantine(path) else {
            return Self::default();
        };
        let Some(obj) = value.as_object() else {
            return Self::default();
        };
        let defaults = Self::default();
        Self {
            width: obj.get("width").and_then(Value::as_f64).unwrap_or(defaults.width),
            height: obj.get("height").and_then(Value::as_f64).unwrap_or(defaults.height),
            maximized: obj
                .get("maximized")
                .and_then(Value::as_bool)
                .unwrap_or(defaults.maximized),
        }
        .clamped()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let bounds = self.clamped();
        let mut root = fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        root.insert("width".to_owned(), json!(bounds.width.round()));
        root.insert("height".to_owned(), json!(bounds.height.round()));
        root.insert("maximized".to_owned(), json!(bounds.maximized));
        write_json_atomic(path, &Value::Object(root))
    }
}

/// Parses a comma- or newline-separated list of origins into trimmed non-empty strings.
pub fn parse_origin_list(text: &str) -> Vec<String> {
    text.split([',', '\n', ';'])
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Reads and parses JSON from `path`.
///
/// If the file exists on disk but contains corrupt JSON, renames it to a sibling `*.corrupt.<ts>` backup so user
/// data is not silently wiped by the next save, then returns `None`.
pub fn read_json_or_quarantine(path: &Path) -> Option<Value> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            tracing::warn!(%err, path = %path.display(), "Failed to read profile JSON file");
            return None;
        }
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(value) => Some(value),
        Err(err) => {
            let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
            let mut backup_name = path.file_name().map_or_else(|| "corrupt".into(), ToOwned::to_owned);
            backup_name.push(format!(".corrupt.{stamp}"));
            let backup = path.with_file_name(backup_name);
            match fs::rename(path, &backup) {
                Ok(()) => tracing::warn!(
                    %err,
                    path = %path.display(),
                    backup = %backup.display(),
                    "Quarantined corrupt profile JSON file"
                ),
                Err(rename_err) => tracing::warn!(
                    %err,
                    %rename_err,
                    path = %path.display(),
                    "Corrupt profile JSON file could not be quarantined"
                ),
            }
            None
        }
    }
}

/// Atomically replaces `dst` with `src`, using `MoveFileExW` on Windows so there is never a delete-then-rename gap.
fn replace_file_atomic(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        use windows::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW};
        use windows::core::PCWSTR;

        let wide_src: Vec<u16> = src.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let wide_dst: Vec<u16> = dst.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        // SAFETY: Both paths are NUL-terminated UTF-16 buffers valid for the synchronous Win32 call.
        unsafe {
            MoveFileExW(
                PCWSTR(wide_src.as_ptr()),
                PCWSTR(wide_dst.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        }
        .map_err(|err| std::io::Error::from_raw_os_error(err.code().0))
    }
    #[cfg(not(windows))]
    {
        fs::rename(src, dst)
    }
}

/// Writes `value` as pretty JSON to `path` via a unique sibling temporary file so partial or concurrent writes
/// never corrupt storage.
pub fn write_json_atomic(path: &Path, value: &Value) -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(value).context("serialize JSON")?;
    let seq = NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut temp_name = path.file_name().map_or_else(|| "tmp".into(), ToOwned::to_owned);
    temp_name.push(format!(".tmp.{}.{seq}", std::process::id()));
    let temp = path.with_file_name(temp_name);
    let write_result = (|| -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temp)
            .with_context(|| format!("create {}", temp.display()))?;
        file.write_all(&bytes)
            .with_context(|| format!("write {}", temp.display()))?;
        file.sync_all().with_context(|| format!("sync {}", temp.display()))?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }
    if let Err(err) = replace_file_atomic(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(err).with_context(|| format!("replace {}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_clamp_idle_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let path = Settings::path(dir.path());
        let saved = Settings {
            homepage: "https://devolutions.net/".to_owned(),
            new_tab_url: "https://start.devolutions.net/".to_owned(),
            search_engine: SearchEngine::Custom,
            custom_search_url: "https://kagi.com/search?q={query}".to_owned(),
            startup: StartupBehavior::Homepage,
            theme: ThemeMode::Dark,
            show_bookmarks_bar: true,
            show_home_button: true,
            proxy_server: "http://proxy.corp:8080".to_owned(),
            proxy_bypass_list: "localhost,*.corp".to_owned(),
            idle_timeout_seconds: 5,
            allow_media: vec!["https://meet.example.com".to_owned()],
            allow_location: vec!["*".to_owned()],
        };
        saved.save(&path).unwrap();
        let loaded = Settings::load(&path);
        assert_eq!(loaded.homepage, saved.homepage);
        assert_eq!(loaded.new_tab_url, saved.new_tab_url);
        assert_eq!(loaded.search_engine, SearchEngine::Custom);
        assert_eq!(loaded.format_search_url("rust"), "https://kagi.com/search?q=rust");
        assert_eq!(loaded.startup, StartupBehavior::Homepage);
        assert_eq!(loaded.theme, ThemeMode::Dark);
        assert!(loaded.show_bookmarks_bar);
        assert!(!Settings::default().show_bookmarks_bar);
        assert!(!Settings::default().show_home_button);
        assert_eq!(Settings::default().startup, StartupBehavior::NewTab);
        assert_eq!(Settings::default().theme, ThemeMode::System);
        assert!(loaded.show_home_button);
        assert_eq!(loaded.proxy_server, "http://proxy.corp:8080");
        assert_eq!(loaded.proxy_bypass_list, "localhost,*.corp");
        assert_eq!(loaded.idle_timeout_seconds, MIN_IDLE_TIMEOUT_SECONDS);
        assert_eq!(loaded.allow_media, vec!["https://meet.example.com"]);
        assert_eq!(loaded.allow_location, vec!["*"]);
    }

    #[test]
    fn missing_or_corrupt_settings_fall_back_to_defaults_and_quarantine_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = Settings::path(dir.path());
        assert_eq!(Settings::load(&path), Settings::default());
        fs::write(&path, b"{not valid json").unwrap();
        assert_eq!(Settings::load(&path), Settings::default());
        assert!(!path.exists(), "corrupt file should be moved aside");
        let backups: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("settings.json.corrupt.")
            })
            .collect();
        assert_eq!(backups.len(), 1, "corrupt settings should be quarantined");
    }

    #[test]
    fn window_bounds_round_trip_and_clamp() {
        let dir = tempfile::tempdir().unwrap();
        let path = WindowBounds::path(dir.path());
        let bounds = WindowBounds {
            width: 100.0,
            height: 9999.0,
            maximized: true,
        };
        bounds.save(&path).unwrap();
        let loaded = WindowBounds::load(&path);
        assert_eq!(loaded.width, WindowBounds::MIN_WIDTH);
        assert_eq!(loaded.height, WindowBounds::MAX_HEIGHT);
        assert!(loaded.maximized);
    }

    #[test]
    fn write_json_atomic_replaces_cleanly_without_leaving_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        for idx in 0..8 {
            write_json_atomic(&path, &json!({ "seq": idx })).unwrap();
        }
        let parsed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(parsed["seq"], json!(7));
        let entries: Vec<_> = fs::read_dir(dir.path()).unwrap().flatten().collect();
        assert_eq!(entries.len(), 1, "no temporary files should remain after atomic writes");
    }
}
