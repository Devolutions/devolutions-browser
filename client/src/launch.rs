//! Finding or starting the browser server that owns a profile on this machine.
//!
//! Each profile is a directory the server keeps its browser data in, and one server at a time can use it. The server
//! holds `ironrdp-browser.lock` in the profile while it runs and names its artifact directory in
//! `ironrdp-browser.host.json`; the artifact directory holds the endpoint to connect to and the credentials to log
//! on with, readable only by the user who started it. A client either finds that server or starts one, which then
//! outlives the window for a while so that reopening it brings back the same pages.

use std::collections::HashSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context as _;

/// The lock and host files the server keeps in a profile it uses.
pub(crate) const LOCK_FILE: &str = "ironrdp-browser.lock";
pub(crate) const HOST_FILE: &str = "ironrdp-browser.host.json";
/// How many recent inactive server run directories are kept for log inspection.
const KEEP_RECENT_RUNS: usize = 5;
/// Minimum age before an inactive `run-*` directory is pruned, protecting recently spawned guest servers.
const STALE_RUN_MIN_AGE: Duration = Duration::from_secs(120);
/// The user name the server accepts with its generated password.
const USERNAME: &str = "browser";
/// How long a server started for a window keeps its pages after the last window closes.
const IDLE_SECONDS: u32 = 120;
/// How long CEF gets to start before the client gives up.
const START_TIMEOUT: Duration = Duration::from_secs(60);

/// Where a client reaches a running server and how it logs on.
#[derive(Debug, Clone)]
pub struct Host {
    pub endpoint: Endpoint,
    pub username: String,
    pub password: String,
    /// The DER leaf certificate the server presents, pinned instead of trusted.
    pub certificate: Vec<u8>,
    /// The server's artifact directory, holding its log.
    pub artifacts: PathBuf,
    /// `true` when joining an already-running server that already holds live tabs.
    pub joined_existing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// A named pipe only this user can open.
    Pipe(String),
    /// A TCP address, loopback for a local server.
    Tcp(String),
}

/// The directories profiles and server runs live in.
#[derive(Debug, Clone)]
pub struct Layout {
    pub root: PathBuf,
    pub profiles: PathBuf,
    pub runs: PathBuf,
}

impl Layout {
    pub fn new(root: Option<PathBuf>) -> anyhow::Result<Self> {
        let root = match root {
            Some(root) => root,
            None => dirs::data_local_dir()
                .context("no local data directory for this user")?
                .join("Devolutions")
                .join("Browser"),
        };
        Ok(Self {
            profiles: root.join("Profiles"),
            runs: root.join("Runs"),
            root,
        })
    }

    pub fn profile(&self, name: &str) -> anyhow::Result<PathBuf> {
        anyhow::ensure!(
            valid_profile_name(name),
            "profile names use letters, digits, spaces, '-' and '_'"
        );
        Ok(self.profiles.join(name))
    }

    /// The profiles that exist, sorted by name.
    pub fn profiles(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.profiles)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| valid_profile_name(name))
            .collect();
        names.sort_unstable();
        names
    }

    /// Whether a browser server currently holds the lock for `name`.
    pub fn is_profile_running(&self, name: &str) -> bool {
        self.profile(name)
            .ok()
            .and_then(|dir| running_server(&dir).ok())
            .flatten()
            .is_some()
    }

    /// Creates a new profile directory named `name`.
    pub fn create_profile(&self, name: &str) -> anyhow::Result<PathBuf> {
        let dir = self.profile(name)?;
        anyhow::ensure!(!dir.exists(), "profile \"{name}\" already exists");
        std::fs::create_dir_all(&dir).with_context(|| format!("failed to create profile {}", dir.display()))?;
        Ok(dir)
    }

    /// Renames an inactive profile `old` to `new`.
    pub fn rename_profile(&self, old: &str, new: &str) -> anyhow::Result<()> {
        let old_dir = self.profile(old)?;
        let new_dir = self.profile(new)?;
        anyhow::ensure!(old_dir.exists(), "profile \"{old}\" does not exist");
        anyhow::ensure!(!new_dir.exists(), "profile \"{new}\" already exists");
        anyhow::ensure!(
            running_server(&old_dir)?.is_none(),
            "profile \"{old}\" is currently running; close its windows first"
        );
        std::fs::rename(&old_dir, &new_dir).with_context(|| format!("failed to rename profile \"{old}\" to \"{new}\""))
    }

    /// Deletes an inactive profile directory named `name`.
    pub fn delete_profile(&self, name: &str) -> anyhow::Result<()> {
        let dir = self.profile(name)?;
        anyhow::ensure!(dir.exists(), "profile \"{name}\" does not exist");
        anyhow::ensure!(
            running_server(&dir)?.is_none(),
            "profile \"{name}\" is currently running; close its windows first"
        );
        std::fs::remove_dir_all(&dir).with_context(|| format!("failed to delete profile \"{name}\""))
    }

    /// Launches a new Devolutions Browser window for `profile` (or an ephemeral Guest window when `guest` is true).
    pub fn spawn_window(&self, profile: Option<&str>, guest: bool, server_bin: Option<&Path>) -> anyhow::Result<()> {
        let exe = std::env::current_exe().context("cannot locate this program")?;
        let mut command = Command::new(exe);
        command.arg("--data-dir").arg(&self.root);
        if guest {
            command.arg("--guest");
        } else if let Some(name) = profile {
            anyhow::ensure!(valid_profile_name(name), "invalid profile name");
            command.arg("--profile").arg(name);
        }
        if let Some(bin) = server_bin {
            command.arg("--server-bin").arg(bin);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("failed to open new browser window")?;
        Ok(())
    }
}

/// A name that is one plain path component on every platform.
pub fn valid_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.trim() == name
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
}

/// The artifact directory of the server using `profile`, if one is running.
fn running_server(profile: &Path) -> anyhow::Result<Option<PathBuf>> {
    let Ok(file) = OpenOptions::new().write(true).open(profile.join(LOCK_FILE)) else {
        return Ok(None);
    };
    match file.try_lock() {
        // Nobody holds it: no server, and the lock is let go when `file` drops.
        Ok(()) => Ok(None),
        Err(TryLockError::WouldBlock) => {
            let host =
                std::fs::read_to_string(profile.join(HOST_FILE)).context("profile is locked without a host file")?;
            let host: serde_json::Value = serde_json::from_str(&host).context("malformed host file")?;
            let artifacts = host["artifacts"]
                .as_str()
                .context("host file names no artifact directory")?;
            Ok(Some(PathBuf::from(artifacts)))
        }
        Err(TryLockError::Error(error)) => Err(error).context("failed to check the profile lock"),
    }
}

/// The websites a local server lets use redirected devices; each gets them without a prompt.
#[derive(Clone, Debug, Default)]
pub struct DevicePolicy {
    /// Origins that may use the camera and microphone, or `*` for every website.
    pub media: Vec<String>,
    /// Origins that may read the location, or `*` for every website.
    pub location: Vec<String>,
}

/// Options passed to a newly launched local browser server.
#[derive(Clone, Debug)]
pub struct LaunchOptions {
    pub policy: DevicePolicy,
    pub proxy_server: String,
    pub proxy_bypass_list: String,
    pub idle_timeout_seconds: u64,
    pub initial_url: Option<String>,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            policy: DevicePolicy::default(),
            proxy_server: String::new(),
            proxy_bypass_list: String::new(),
            idle_timeout_seconds: u64::from(IDLE_SECONDS),
            initial_url: None,
        }
    }
}

/// Finds the server using `profile`, or starts `server_bin` on it with `options`, and waits until it accepts
/// connections. A server already using the profile keeps the options it started with.
pub fn local_host(
    server_bin: &Path,
    profile: &Path,
    runs: &Path,
    size: (u16, u16),
    options: &LaunchOptions,
) -> anyhow::Result<Host> {
    if let Some(artifacts) = running_server(profile)? {
        tracing::info!(artifacts = %artifacts.display(), "Joining the server already using this profile");
        let mut host = wait_for_host(&artifacts, None)?;
        host.joined_existing = true;
        return Ok(host);
    }
    spawn_server(server_bin, Some(profile), runs, size, options)
}

/// Starts an ephemeral Guest server (no `--profile-dir`), so cookies, cache and history are discarded on exit.
pub fn guest_host(server_bin: &Path, runs: &Path, size: (u16, u16), options: &LaunchOptions) -> anyhow::Result<Host> {
    let mut guest_opts = options.clone();
    guest_opts.idle_timeout_seconds = guest_opts.idle_timeout_seconds.min(5);
    spawn_server(server_bin, None, runs, size, &guest_opts)
}

fn spawn_server(
    server_bin: &Path,
    profile: Option<&Path>,
    runs: &Path,
    size: (u16, u16),
    options: &LaunchOptions,
) -> anyhow::Result<Host> {
    std::fs::create_dir_all(runs).with_context(|| format!("failed to create {}", runs.display()))?;
    let profiles_root = runs.parent().map(|root| root.join("Profiles"));
    prune_stale_runs(runs, profiles_root.as_deref());
    let suffix = random_suffix()?;
    let artifacts = runs.join(format!("run-{suffix}"));
    std::fs::create_dir(&artifacts).with_context(|| format!("failed to create {}", artifacts.display()))?;
    let log = File::create(artifacts.join("server.log")).context("failed to create the server log")?;
    let mut command = Command::new(server_bin);
    if let Some(profile) = profile {
        std::fs::create_dir_all(profile).with_context(|| format!("failed to create {}", profile.display()))?;
        command.arg("--profile-dir").arg(profile);
    }
    command
        .arg("--artifacts")
        .arg(&artifacts)
        .arg(format!("--idle-timeout-seconds={}", options.idle_timeout_seconds))
        .arg(format!("--width={}", size.0))
        .arg(format!("--height={}", size.1))
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    if let Some(url) = options.initial_url.as_deref().filter(|u| !u.trim().is_empty()) {
        command.arg(format!("--url={url}"));
    }
    if !options.proxy_server.trim().is_empty() {
        command.arg(format!("--proxy-server={}", options.proxy_server.trim()));
        if !options.proxy_bypass_list.trim().is_empty() {
            command.arg(format!("--proxy-bypass-list={}", options.proxy_bypass_list.trim()));
        }
    }
    for origin in &options.policy.media {
        command.arg(format!("--allow-media={origin}"));
    }
    for origin in &options.policy.location {
        command.arg(format!("--allow-location={origin}"));
    }
    if cfg!(windows) {
        command.arg("--do-not-de-elevate");
        command.arg(format!("--local-pipe=devolutions-browser-{suffix}"));
    } else {
        // The client crates have no Unix socket transport yet, so a local server listens on a loopback port that
        // the system picks; NLA with the generated password still keeps other local users out.
        command.arg("--bind-addr=127.0.0.1:0");
    }
    // The bundled Windows server uses CEF's console bootstrap (`bootstrapc.exe`); hide its console window when the
    // desktop client spawns it in the background.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let child = command
        .spawn()
        .with_context(|| format!("failed to start {}", server_bin.display()))?;
    tracing::info!(
        pid = child.id(),
        guest = profile.is_none(),
        artifacts = %artifacts.display(),
        "Started a browser server"
    );
    wait_for_host(&artifacts, Some(child))
}

/// Waits for the server writing to `artifacts` to accept connections, then reads how to log on.
fn wait_for_host(artifacts: &Path, mut child: Option<std::process::Child>) -> anyhow::Result<Host> {
    let started = Instant::now();
    let endpoint = loop {
        if let Ok(pipe) = std::fs::read_to_string(artifacts.join("server.pipe")) {
            break Endpoint::Pipe(pipe.trim().to_owned());
        }
        if let Ok(addr) = std::fs::read_to_string(artifacts.join("server.addr")) {
            break Endpoint::Tcp(addr.trim().to_owned());
        }
        if let Some(child) = child.as_mut()
            && let Some(status) = child.try_wait()?
        {
            anyhow::bail!(
                "the browser server exited ({status}) before accepting connections; see {}",
                artifacts.join("server.log").display()
            );
        }
        anyhow::ensure!(
            started.elapsed() < START_TIMEOUT,
            "the browser server did not start within {} seconds; see {}",
            START_TIMEOUT.as_secs(),
            artifacts.join("server.log").display()
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    let password = std::fs::read_to_string(artifacts.join("server.password"))
        .context("failed to read the server's password")?
        .trim()
        .to_owned();
    let certificate = std::fs::read_to_string(artifacts.join("server.pem")).context("failed to read server.pem")?;
    Ok(Host {
        endpoint,
        username: USERNAME.to_owned(),
        password,
        certificate: leaf_certificate(&certificate)?,
        artifacts: artifacts.to_owned(),
        joined_existing: false,
    })
}

/// The DER bytes of the first certificate in `pem`.
pub fn leaf_certificate(pem: &str) -> anyhow::Result<Vec<u8>> {
    let block = pem::parse_many(pem)?
        .into_iter()
        .find(|block| block.tag() == "CERTIFICATE")
        .context("no certificate in the PEM file")?;
    Ok(block.into_contents())
}

fn random_suffix() -> anyhow::Result<String> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("no random source: {error}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Removes old inactive `run-*` artifact directories under `runs` while preserving active profile runs and the most
/// recent logs for debugging.
pub fn prune_stale_runs(runs: &Path, profiles_root: Option<&Path>) {
    let mut active = HashSet::new();
    if let Some(profiles_root) = profiles_root
        && let Ok(entries) = std::fs::read_dir(profiles_root)
    {
        for entry in entries.flatten() {
            let dir = entry.path();
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            if let Ok(Some(artifacts)) = running_server(&dir) {
                active.insert(normalized_path(&artifacts));
            }
        }
    }
    let removed = prune_stale_runs_with_policy(runs, &active, KEEP_RECENT_RUNS, STALE_RUN_MIN_AGE, SystemTime::now());
    if removed > 0 {
        tracing::debug!(removed, "Pruned stale browser server run directories");
    }
}

fn normalized_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn prune_stale_runs_with_policy(
    runs: &Path,
    active: &HashSet<PathBuf>,
    keep_recent: usize,
    min_age: Duration,
    now: SystemTime,
) -> usize {
    let Ok(entries) = std::fs::read_dir(runs) else {
        return 0;
    };
    let mut candidates: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter(|entry| entry.file_name().to_str().is_some_and(|name| name.starts_with("run-")))
        .filter_map(|entry| {
            let path = entry.path();
            if active.contains(&normalized_path(&path)) {
                return None;
            }
            let modified = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            Some((modified, path))
        })
        .collect();
    candidates.sort_by(|a, b| b.0.cmp(&a.0));

    let mut removed = 0;
    for (modified, path) in candidates.into_iter().skip(keep_recent) {
        if now.duration_since(modified).is_ok_and(|age| age < min_age) {
            continue;
        }
        // Remove the log file first: on Windows a live server holding stdout/stderr open on `server.log` prevents
        // deletion, so we avoid partially stripping an active Guest run.
        let log = path.join("server.log");
        if log.exists() && std::fs::remove_file(&log).is_err() {
            continue;
        }
        if std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: a profile name becomes one directory under Profiles, so it must not escape it or differ by platform
    // mutant: names with separators or dots accepted, reaching outside the profiles directory
    #[test]
    fn profile_names_stay_inside_the_profiles_directory() {
        for name in ["Default", "Work 2", "banking_eu", "é-profil"] {
            assert!(valid_profile_name(name), "{name}");
        }
        for name in ["", "..", "a/b", r"a\b", " lead", "trail ", "c:", "x.y"] {
            assert!(!valid_profile_name(name), "{name}");
        }
    }

    // oracle: the server holds the lock while it runs and names its artifact directory in the host file
    // mutant: an unlocked profile with a stale host file treated as running, or a locked one as free
    #[test]
    fn a_locked_profile_names_its_server() {
        let profile = tempfile::tempdir().expect("profile");
        assert_eq!(running_server(profile.path()).expect("no lock file"), None);

        std::fs::write(profile.path().join(HOST_FILE), r#"{"artifacts":"C:/stale"}"#).expect("host file");
        let lock = File::create(profile.path().join(LOCK_FILE)).expect("lock file");
        assert_eq!(running_server(profile.path()).expect("unlocked"), None);

        lock.lock().expect("lock");
        assert_eq!(
            running_server(profile.path()).expect("locked"),
            Some(PathBuf::from("C:/stale"))
        );
    }

    // oracle: the server writes its leaf certificate first in server.pem, and the client pins its DER bytes
    // mutant: the PEM text compared instead, or another block taken
    #[test]
    fn the_pinned_certificate_is_the_first_one() {
        let pem = "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nBAUG\n-----END CERTIFICATE-----\n";
        assert_eq!(leaf_certificate(pem).expect("leaf"), vec![1, 2, 3]);
        assert!(leaf_certificate("no pem").is_err());
    }

    #[test]
    fn profile_crud_rejects_running_and_invalid_profiles() {
        let dir = tempfile::tempdir().expect("root");
        let layout = Layout::new(Some(dir.path().to_path_buf())).expect("layout");

        let work = layout.create_profile("Work").expect("create Work");
        assert!(work.is_dir());
        assert!(layout.create_profile("Work").is_err(), "duplicate rejected");
        assert!(layout.create_profile("../escape").is_err(), "traversal rejected");

        layout.rename_profile("Work", "Work 2").expect("rename");
        assert_eq!(layout.profiles(), vec!["Work 2"]);

        let locked_dir = layout.profile("Work 2").unwrap();
        std::fs::write(locked_dir.join(HOST_FILE), r#"{"artifacts":"C:/run"}"#).unwrap();
        let lock = File::create(locked_dir.join(LOCK_FILE)).unwrap();
        lock.lock().unwrap();
        assert!(layout.is_profile_running("Work 2"));
        assert!(layout.rename_profile("Work 2", "Work 3").is_err());
        assert!(layout.delete_profile("Work 2").is_err());
        drop(lock);

        assert!(!layout.is_profile_running("Work 2"));
        layout.delete_profile("Work 2").expect("delete inactive");
        assert!(layout.profiles().is_empty());
    }

    #[test]
    fn prune_stale_runs_keeps_active_and_recent_directories() {
        let dir = tempfile::tempdir().expect("runs");
        let runs = dir.path();

        let active_dir = runs.join("run-active");
        std::fs::create_dir(&active_dir).unwrap();
        std::fs::write(active_dir.join("server.log"), b"live").unwrap();

        let mut inactive = Vec::new();
        for idx in 0..4 {
            let p = runs.join(format!("run-old-{idx}"));
            std::fs::create_dir(&p).unwrap();
            std::fs::write(p.join("server.log"), b"old").unwrap();
            inactive.push(p);
        }
        let unrelated = runs.join("keep-me");
        std::fs::create_dir(&unrelated).unwrap();

        let mut active = HashSet::new();
        active.insert(normalized_path(&active_dir));
        let future = SystemTime::now() + Duration::from_secs(600);
        let removed = prune_stale_runs_with_policy(runs, &active, 2, Duration::from_secs(120), future);

        assert_eq!(removed, 2, "should keep 2 newest inactive runs and delete 2 older ones");
        assert!(active_dir.exists(), "active run directory must never be pruned");
        assert!(unrelated.exists(), "non-run-* directory must never be pruned");
        let remaining_inactive = inactive.iter().filter(|p| p.exists()).count();
        assert_eq!(remaining_inactive, 2);
    }
}
