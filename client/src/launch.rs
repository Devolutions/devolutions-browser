//! Finding or starting the browser server that owns a profile on this machine.
//!
//! Each profile is a directory the server keeps its browser data in, and one server at a time can use it. The server
//! holds `ironrdp-browser.lock` in the profile while it runs and names its artifact directory in
//! `ironrdp-browser.host.json`; the artifact directory holds the endpoint to connect to and the credentials to log
//! on with, readable only by the user who started it. A client either finds that server or starts one, which then
//! outlives the window for a while so that reopening it brings back the same pages.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context as _;

/// The lock and host files the server keeps in a profile it uses.
pub(crate) const LOCK_FILE: &str = "ironrdp-browser.lock";
pub(crate) const HOST_FILE: &str = "ironrdp-browser.host.json";
/// Host-side metadata tracking a running containerized server for a profile.
pub(crate) const CONTAINER_HOST_FILE: &str = "container.host.json";
/// Persisted Docker/Podman named volume associated with a profile so renames preserve container state.
pub(crate) const CONTAINER_VOLUME_FILE: &str = "container.volume";
/// Default OCI image name for `--container`.
pub const DEFAULT_CONTAINER_IMAGE: &str = "devolutions-browser";
/// Default OCI runtime executable for `--container`.
pub const DEFAULT_CONTAINER_RUNTIME: &str = "docker";
/// TCP port the containerized server listens on inside the container.
const CONTAINER_PORT: u16 = 3399;
/// Mount point inside the container for the current run's artifacts directory.
const CONTAINER_RUN_DIR: &str = "/var/lib/devolutions-browser/run";
/// Mount point inside the container for a persistent browser profile.
const CONTAINER_PROFILE_DIR: &str = "/var/lib/devolutions-browser/profile";
/// Container-internal ephemeral profile directory used for Guest sessions (stays on native Linux storage).
const CONTAINER_GUEST_PROFILE_DIR: &str = "/tmp/devolutions-browser-guest-profile";
/// Embedded Chromium-compatible Docker seccomp profile allowing unprivileged user namespaces.
const SECCOMP_PROFILE: &str = include_str!("../../container/seccomp.json");
const SECCOMP_FILE: &str = "seccomp.json";
/// How many recent inactive server run directories are kept for log inspection.
const KEEP_RECENT_RUNS: usize = 5;
/// Minimum age before an inactive `run-*` directory is pruned, protecting recently spawned guest servers.
const STALE_RUN_MIN_AGE: Duration = Duration::from_secs(120);
/// The user name the server accepts with its generated password.
pub const USERNAME: &str = "browser";
/// How long a server started for a window keeps its pages after the last window closes.
const IDLE_SECONDS: u32 = 120;
/// How long CEF gets to start before the client gives up.
const START_TIMEOUT: Duration = Duration::from_secs(60);

/// Configuration for launching `devolutions-browser-server` inside a Linux OCI container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerConfig {
    pub runtime: String,
    pub image: String,
}

/// How a local browser window launches or joins its browser server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerTarget {
    /// Launch a local server binary directly (`None` resolves the bundled binary).
    Subprocess(Option<PathBuf>),
    /// Launch `devolutions-browser-server` inside a Linux container.
    Container(ContainerConfig),
}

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

    /// Whether a browser server (local subprocess or container) is currently running for `name`.
    pub fn is_profile_running(&self, name: &str) -> bool {
        self.profile(name).ok().is_some_and(|dir| {
            running_server(&dir).ok().flatten().is_some() || running_container(&dir).ok().flatten().is_some()
        })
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
            running_server(&old_dir)?.is_none() && running_container(&old_dir)?.is_none(),
            "profile \"{old}\" is currently running; close its windows first"
        );
        std::fs::rename(&old_dir, &new_dir).with_context(|| format!("failed to rename profile \"{old}\" to \"{new}\""))
    }

    /// Deletes an inactive profile directory named `name`.
    pub fn delete_profile(&self, name: &str) -> anyhow::Result<()> {
        let dir = self.profile(name)?;
        anyhow::ensure!(dir.exists(), "profile \"{name}\" does not exist");
        anyhow::ensure!(
            running_server(&dir)?.is_none() && running_container(&dir)?.is_none(),
            "profile \"{name}\" is currently running; close its windows first"
        );
        let volume = std::fs::read_to_string(dir.join(CONTAINER_VOLUME_FILE))
            .ok()
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty());
        let runtime = std::fs::read_to_string(dir.join(CONTAINER_HOST_FILE))
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|value| value["runtime"].as_str().map(str::to_owned))
            .unwrap_or_else(|| DEFAULT_CONTAINER_RUNTIME.to_owned());
        std::fs::remove_dir_all(&dir).with_context(|| format!("failed to delete profile \"{name}\""))?;
        if let Some(volume) = volume {
            let _ = runtime_command(&runtime)
                .args(["volume", "rm", "-f", &volume])
                .stdin(Stdio::null())
                .output();
        }
        Ok(())
    }

    /// Launches a new Devolutions Browser window for `profile` (or an ephemeral Guest window when `guest` is true).
    pub fn spawn_window(&self, profile: Option<&str>, guest: bool, server: &ServerTarget) -> anyhow::Result<()> {
        let exe = std::env::current_exe().context("cannot locate this program")?;
        let mut command = Command::new(exe);
        command.arg("--data-dir").arg(&self.root);
        if guest {
            command.arg("--guest");
        } else if let Some(name) = profile {
            anyhow::ensure!(valid_profile_name(name), "invalid profile name");
            command.arg("--profile").arg(name);
        }
        match server {
            ServerTarget::Subprocess(Some(bin)) => {
                command.arg("--server-bin").arg(bin);
            }
            ServerTarget::Subprocess(None) => {}
            ServerTarget::Container(config) => {
                command.arg("--container").arg(&config.image);
                if config.runtime != DEFAULT_CONTAINER_RUNTIME {
                    command.arg("--container-runtime").arg(&config.runtime);
                }
            }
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
    pub prompt_media: bool,
    pub prompt_location: bool,
    pub proxy_server: String,
    pub proxy_bypass_list: String,
    pub idle_timeout_seconds: u64,
    pub initial_url: Option<String>,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            policy: DevicePolicy::default(),
            prompt_media: true,
            prompt_location: true,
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

/// Finds the containerized server using `profile`, or starts a new container for it, and waits until it accepts
/// connections. A running container keeps the options it started with.
pub fn container_local_host(
    config: &ContainerConfig,
    profile: &Path,
    runs: &Path,
    root: &Path,
    size: (u16, u16),
    options: &LaunchOptions,
) -> anyhow::Result<Host> {
    if let Some(running) = running_container(profile)? {
        tracing::info!(
            container = %running.container,
            artifacts = %running.artifacts.display(),
            "Joining the containerized server already using this profile"
        );
        let endpoint = container_published_addr(&running.runtime, &running.container).unwrap_or(running.endpoint);
        let mut host = wait_for_container_host(&running.runtime, &running.container, &running.artifacts, endpoint)?;
        host.joined_existing = true;
        return Ok(host);
    }
    spawn_container(config, Some(profile), runs, root, size, options)
}

/// Starts an ephemeral Guest server inside a Linux container (no persistent profile mounted).
pub fn container_guest_host(
    config: &ContainerConfig,
    runs: &Path,
    root: &Path,
    size: (u16, u16),
    options: &LaunchOptions,
) -> anyhow::Result<Host> {
    let mut guest_opts = options.clone();
    guest_opts.idle_timeout_seconds = guest_opts.idle_timeout_seconds.min(5);
    spawn_container(config, None, runs, root, size, &guest_opts)
}

/// Resolves an artifacts directory passed to `--connect --artifacts-dir`: accepts either a single run directory
/// (containing `server.pem`) or an `--artifacts-root` directory containing `run-*` subdirectories, selecting the
/// newest ready run directory.
pub fn resolve_artifacts_dir(dir: &Path) -> anyhow::Result<PathBuf> {
    if dir.join("server.pem").is_file() {
        return Ok(dir.to_path_buf());
    }
    let entries = std::fs::read_dir(dir).with_context(|| format!("failed to read {}", dir.display()))?;
    let mut runs: Vec<(SystemTime, String, PathBuf)> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !name.starts_with("run-") {
                return None;
            }
            let path = entry.path();
            if !path.join("server.pem").is_file() {
                return None;
            }
            let modified = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            Some((modified, name, path))
        })
        .collect();
    runs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    runs.into_iter().next().map(|(_, _, path)| path).with_context(|| {
        format!(
            "no server.pem found in {} or any run-* subdirectory beneath it",
            dir.display()
        )
    })
}

#[derive(Debug, Clone)]
struct RunningContainer {
    container: String,
    runtime: String,
    artifacts: PathBuf,
    endpoint: String,
}

fn running_container(profile: &Path) -> anyhow::Result<Option<RunningContainer>> {
    let host_path = profile.join(CONTAINER_HOST_FILE);
    let Ok(raw) = std::fs::read_to_string(&host_path) else {
        return Ok(None);
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        let _ = std::fs::remove_file(&host_path);
        return Ok(None);
    };
    let (Some(container), Some(runtime), Some(artifacts), Some(endpoint)) = (
        value["container"].as_str(),
        value["runtime"].as_str(),
        value["artifacts"].as_str(),
        value["endpoint"].as_str(),
    ) else {
        let _ = std::fs::remove_file(&host_path);
        return Ok(None);
    };
    if container_is_running(runtime, container) {
        Ok(Some(RunningContainer {
            container: container.to_owned(),
            runtime: runtime.to_owned(),
            artifacts: PathBuf::from(artifacts),
            endpoint: endpoint.to_owned(),
        }))
    } else {
        let _ = std::fs::remove_file(&host_path);
        Ok(None)
    }
}

fn write_container_host(profile: &Path, info: &RunningContainer) -> anyhow::Result<()> {
    let record = serde_json::json!({
        "container": info.container,
        "runtime": info.runtime,
        "artifacts": info.artifacts,
        "endpoint": info.endpoint,
    });
    let path = profile.join(CONTAINER_HOST_FILE);
    std::fs::write(&path, record.to_string()).with_context(|| format!("failed to write {}", path.display()))
}

fn ensure_seccomp_profile(root: &Path) -> anyhow::Result<PathBuf> {
    let path = root.join(SECCOMP_FILE);
    if std::fs::read_to_string(&path).ok().as_deref() != Some(SECCOMP_PROFILE) {
        std::fs::create_dir_all(root).with_context(|| format!("failed to create {}", root.display()))?;
        std::fs::write(&path, SECCOMP_PROFILE)
            .with_context(|| format!("failed to write seccomp profile {}", path.display()))?;
    }
    host_mount_path(&path)
}

/// Converts `path` into an absolute host path suitable for container bind mounts and `--security-opt`, without
/// Windows `\\?\` verbatim prefixes that Docker rejects.
fn host_mount_path(path: &Path) -> anyhow::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .context("failed to read current working directory")?
            .join(path)
    };
    #[cfg(windows)]
    {
        if let Some(raw) = absolute.to_str() {
            if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
                return Ok(PathBuf::from(format!(r"\\{unc}")));
            }
            if let Some(stripped) = raw.strip_prefix(r"\\?\") {
                return Ok(PathBuf::from(stripped));
            }
        }
    }
    Ok(absolute)
}

fn profile_slug(profile: &Path) -> String {
    let raw = profile.file_name().and_then(|name| name.to_str()).unwrap_or("default");
    let slug: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(24)
        .collect();
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "default".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Stable Docker/Podman named volume for a persistent profile's Linux CEF data.
///
/// Keeping Chromium's profile on a named volume (native Linux filesystem) avoids slow or broken SQLite/Unix-socket
/// behavior over Windows/macOS host bind mounts.
fn container_profile_volume(profile: &Path) -> String {
    let slug = profile_slug(profile);
    // FNV-1a 64-bit hash of the canonical profile path prevents collisions between distinct `--data-dir` roots
    // or profiles whose sanitized slugs match (for example `Work 1` vs `Work-1`).
    let normalized = normalized_path(profile);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in normalized.to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("devolutions-browser-profile-{slug}-{hash:016x}")
}

fn resolve_or_create_profile_volume(profile: &Path) -> anyhow::Result<String> {
    let path = profile.join(CONTAINER_VOLUME_FILE);
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let trimmed = existing.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }
    let volume = container_profile_volume(profile);
    std::fs::write(&path, &volume).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(volume)
}

fn container_name(profile: Option<&Path>, suffix: &str) -> String {
    match profile {
        Some(dir) => format!("devolutions-browser-{}-{suffix}", profile_slug(dir)),
        None => format!("devolutions-browser-guest-{suffix}"),
    }
}

fn runtime_command(runtime: &str) -> Command {
    let mut command = Command::new(runtime);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

fn container_is_running(runtime: &str, name: &str) -> bool {
    runtime_command(runtime)
        .args(["inspect", "--format", "{{.State.Running}}", name])
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|output| output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "true")
}

fn container_published_addr(runtime: &str, name: &str) -> anyhow::Result<String> {
    let output = runtime_command(runtime)
        .args(["port", name, &format!("{CONTAINER_PORT}/tcp")])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("failed to query published port via `{runtime} port`"))?;
    anyhow::ensure!(
        output.status.success(),
        "`{runtime} port {name} {CONTAINER_PORT}/tcp` failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_published_port(&stdout).with_context(|| {
        format!(
            "unexpected `{runtime} port` output for container {name}: {}",
            stdout.trim()
        )
    })
}

fn parse_published_port(output: &str) -> Option<String> {
    let mut fallback = None;
    for line in output.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some(port) = line.strip_prefix("127.0.0.1:")
            && port.parse::<u16>().is_ok()
        {
            return Some(format!("127.0.0.1:{port}"));
        }
        if fallback.is_none()
            && let Some((_, port)) = line.rsplit_once(':')
            && port.parse::<u16>().is_ok()
        {
            fallback = Some(format!("127.0.0.1:{port}"));
        }
    }
    fallback
}

fn build_container_run_args(
    name: &str,
    image: &str,
    seccomp: &Path,
    artifacts: &Path,
    profile_volume: Option<&str>,
    size: (u16, u16),
    options: &LaunchOptions,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "run".into(),
        "-d".into(),
        "--rm".into(),
        "--init".into(),
        "--name".into(),
        name.into(),
        "--shm-size=1g".into(),
        "--cap-drop=ALL".into(),
        "--security-opt".into(),
        "no-new-privileges:true".into(),
        "--pids-limit=512".into(),
        "--security-opt".into(),
        {
            let mut opt = OsString::from("seccomp=");
            opt.push(seccomp);
            opt
        },
        "-p".into(),
        format!("127.0.0.1:0:{CONTAINER_PORT}").into(),
        "-v".into(),
        {
            let mut mount = OsString::from(artifacts);
            mount.push(format!(":{CONTAINER_RUN_DIR}"));
            mount
        },
    ];
    if let Some(volume) = profile_volume {
        args.push("-v".into());
        args.push(format!("{volume}:{CONTAINER_PROFILE_DIR}").into());
    }
    args.push(image.into());
    args.push(format!("--bind-addr=0.0.0.0:{CONTAINER_PORT}").into());
    args.push(format!("--artifacts={CONTAINER_RUN_DIR}").into());
    let container_profile_dir = if profile_volume.is_some() {
        CONTAINER_PROFILE_DIR
    } else {
        CONTAINER_GUEST_PROFILE_DIR
    };
    args.push(format!("--profile-dir={container_profile_dir}").into());
    args.push(format!("--idle-timeout-seconds={}", options.idle_timeout_seconds).into());
    args.push(format!("--width={}", size.0).into());
    args.push(format!("--height={}", size.1).into());
    if let Some(url) = options.initial_url.as_deref().filter(|u| !u.trim().is_empty()) {
        args.push(format!("--url={url}").into());
    }
    if !options.proxy_server.trim().is_empty() {
        args.push(format!("--proxy-server={}", options.proxy_server.trim()).into());
        if !options.proxy_bypass_list.trim().is_empty() {
            args.push(format!("--proxy-bypass-list={}", options.proxy_bypass_list.trim()).into());
        }
    }
    for origin in &options.policy.media {
        args.push(format!("--allow-media={origin}").into());
    }
    for origin in &options.policy.location {
        args.push(format!("--allow-location={origin}").into());
    }
    if options.prompt_media {
        args.push("--prompt-media=true".into());
    }
    if options.prompt_location {
        args.push("--prompt-location=true".into());
    }
    args
}

fn spawn_container(
    config: &ContainerConfig,
    profile: Option<&Path>,
    runs: &Path,
    root: &Path,
    size: (u16, u16),
    options: &LaunchOptions,
) -> anyhow::Result<Host> {
    std::fs::create_dir_all(runs).with_context(|| format!("failed to create {}", runs.display()))?;
    let profiles_root = runs.parent().map(|parent| parent.join("Profiles"));
    prune_stale_runs(runs, profiles_root.as_deref());
    let suffix = random_suffix()?;
    let artifacts = runs.join(format!("run-{suffix}"));
    std::fs::create_dir(&artifacts).with_context(|| format!("failed to create {}", artifacts.display()))?;
    let host_artifacts = host_mount_path(&artifacts)?;
    let seccomp = ensure_seccomp_profile(root)?;
    let profile_volume = match profile {
        Some(dir) => {
            std::fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
            Some(resolve_or_create_profile_volume(dir)?)
        }
        None => None,
    };
    let name = container_name(profile, &suffix);
    let args = build_container_run_args(
        &name,
        &config.image,
        &seccomp,
        &host_artifacts,
        profile_volume.as_deref(),
        size,
        options,
    );
    let output = runtime_command(&config.runtime)
        .args(&args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| {
            format!(
                "failed to invoke `{}` to start container image `{}`",
                config.runtime, config.image
            )
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let lower = stderr.to_ascii_lowercase();
        let hint = if lower.contains("unable to find image")
            || lower.contains("no such image")
            || lower.contains("pull access denied")
        {
            format!(
                " (package the `{}` image first with `./container/build.sh` or `./container/build.ps1`; see container/README.md)",
                config.image
            )
        } else {
            String::new()
        };
        anyhow::bail!(
            "`{} run` failed for image `{}`{hint}: {stderr}",
            config.runtime,
            config.image
        );
    }
    let mut log_child = if let Ok(log) = File::create(artifacts.join("server.log"))
        && let Ok(stderr_log) = log.try_clone()
    {
        runtime_command(&config.runtime)
            .args(["logs", "-f", &name])
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(stderr_log)
            .spawn()
            .ok()
    } else {
        None
    };
    let startup = (|| -> anyhow::Result<Host> {
        let endpoint = container_published_addr(&config.runtime, &name)?;
        tracing::info!(
            container = %name,
            image = %config.image,
            %endpoint,
            guest = profile.is_none(),
            artifacts = %artifacts.display(),
            "Started a containerized browser server"
        );
        let host = wait_for_container_host(&config.runtime, &name, &artifacts, endpoint.clone())?;
        if let Some(profile) = profile {
            write_container_host(
                profile,
                &RunningContainer {
                    container: name.clone(),
                    runtime: config.runtime.clone(),
                    artifacts: artifacts.clone(),
                    endpoint,
                },
            )?;
        }
        Ok(host)
    })();
    match startup {
        Ok(host) => {
            if let Some(mut child) = log_child.take() {
                let _ = std::thread::Builder::new()
                    .name("container-logs-reaper".to_owned())
                    .spawn(move || {
                        let _ = child.wait();
                    });
            }
            Ok(host)
        }
        Err(error) => {
            if let Some(mut child) = log_child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            let _ = runtime_command(&config.runtime)
                .args(["rm", "-f", &name])
                .stdin(Stdio::null())
                .output();
            Err(error)
        }
    }
}

fn wait_for_container_host(runtime: &str, name: &str, artifacts: &Path, endpoint: String) -> anyhow::Result<Host> {
    let started = Instant::now();
    let mut last_inspect = Instant::now();
    loop {
        if artifacts.join("server.addr").is_file()
            && artifacts.join("server.password").is_file()
            && artifacts.join("server.pem").is_file()
        {
            break;
        }
        if last_inspect.elapsed() >= Duration::from_millis(500) {
            last_inspect = Instant::now();
            if !container_is_running(runtime, name) {
                let log_path = artifacts.join("server.log");
                let log_tail = std::fs::read_to_string(&log_path)
                    .ok()
                    .map(|text| {
                        text.lines()
                            .rev()
                            .take(8)
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .filter(|text| !text.trim().is_empty());
                match log_tail {
                    Some(tail) => anyhow::bail!(
                        "container `{name}` exited before accepting connections (see {}):\n{tail}",
                        log_path.display()
                    ),
                    None => anyhow::bail!(
                        "container `{name}` exited before accepting connections; see {}",
                        log_path.display()
                    ),
                }
            }
        }
        anyhow::ensure!(
            started.elapsed() < START_TIMEOUT,
            "container `{name}` did not start within {} seconds; see {}",
            START_TIMEOUT.as_secs(),
            artifacts.join("server.log").display()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let password = std::fs::read_to_string(artifacts.join("server.password"))
        .context("failed to read the server's password")?
        .trim()
        .to_owned();
    let certificate = std::fs::read_to_string(artifacts.join("server.pem")).context("failed to read server.pem")?;
    Ok(Host {
        endpoint: Endpoint::Tcp(endpoint),
        username: USERNAME.to_owned(),
        password,
        certificate: leaf_certificate(&certificate)?,
        artifacts: artifacts.to_owned(),
        joined_existing: false,
    })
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
    if options.prompt_media {
        command.arg("--prompt-media=true");
    }
    if options.prompt_location {
        command.arg("--prompt-location=true");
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
            if let Ok(Some(container)) = running_container(&dir) {
                active.insert(normalized_path(&container.artifacts));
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

    #[test]
    fn parse_published_port_extracts_loopback_address() {
        assert_eq!(
            parse_published_port("127.0.0.1:49152\n"),
            Some("127.0.0.1:49152".to_owned())
        );
        assert_eq!(
            parse_published_port("[::1]:49153\n127.0.0.1:49152\n"),
            Some("127.0.0.1:49152".to_owned())
        );
        assert_eq!(
            parse_published_port("0.0.0.0:3399\n"),
            Some("127.0.0.1:3399".to_owned())
        );
        assert_eq!(parse_published_port(""), None);
        assert_eq!(parse_published_port("not-a-port"), None);
    }

    #[test]
    fn container_run_args_configure_sandbox_mounts_and_options() {
        let options = LaunchOptions {
            policy: DevicePolicy {
                media: vec!["https://meet.example.com".to_owned()],
                location: vec!["https://maps.example.com".to_owned()],
            },
            proxy_server: "http://proxy:3128".to_owned(),
            proxy_bypass_list: "localhost".to_owned(),
            idle_timeout_seconds: 120,
            initial_url: Some("https://example.com".to_owned()),
            ..LaunchOptions::default()
        };
        let args: Vec<String> = build_container_run_args(
            "devolutions-browser-work-0102",
            "devolutions-browser",
            Path::new("/data/seccomp.json"),
            Path::new("/data/Runs/run-0102"),
            Some("devolutions-browser-profile-work-0123456789abcdef"),
            (1280, 800),
            &options,
        )
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

        assert!(args.contains(&"--cap-drop=ALL".to_owned()));
        assert!(args.contains(&"no-new-privileges:true".to_owned()));
        assert!(args.contains(&"--pids-limit=512".to_owned()));
        assert!(args.contains(&"--shm-size=1g".to_owned()));
        assert!(args.contains(&"--init".to_owned()));
        assert!(args.contains(&"seccomp=/data/seccomp.json".to_owned()));
        assert!(args.contains(&"127.0.0.1:0:3399".to_owned()));
        assert!(args.contains(&"/data/Runs/run-0102:/var/lib/devolutions-browser/run".to_owned()));
        assert!(args.contains(
            &"devolutions-browser-profile-work-0123456789abcdef:/var/lib/devolutions-browser/profile".to_owned()
        ));
        assert!(args.contains(&"--bind-addr=0.0.0.0:3399".to_owned()));
        assert!(args.contains(&"--profile-dir=/var/lib/devolutions-browser/profile".to_owned()));
        assert!(args.contains(&"--url=https://example.com".to_owned()));
        assert!(args.contains(&"--proxy-server=http://proxy:3128".to_owned()));
        assert!(args.contains(&"--proxy-bypass-list=localhost".to_owned()));
        assert!(args.contains(&"--allow-media=https://meet.example.com".to_owned()));
        assert!(args.contains(&"--allow-location=https://maps.example.com".to_owned()));
        assert!(args.contains(&"--prompt-media=true".to_owned()));
        assert!(args.contains(&"--prompt-location=true".to_owned()));

        let guest_args: Vec<String> = build_container_run_args(
            "devolutions-browser-guest-0102",
            "devolutions-browser",
            Path::new("/data/seccomp.json"),
            Path::new("/data/Runs/run-0102"),
            None,
            (1280, 800),
            &LaunchOptions::default(),
        )
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
        assert!(guest_args.contains(&"--profile-dir=/tmp/devolutions-browser-guest-profile".to_owned()));
    }

    #[test]
    fn resolve_artifacts_dir_accepts_direct_run_or_artifacts_root() {
        let dir = tempfile::tempdir().expect("artifacts");
        let direct = dir.path().join("direct");
        std::fs::create_dir(&direct).unwrap();
        std::fs::write(direct.join("server.pem"), "pem").unwrap();
        assert_eq!(resolve_artifacts_dir(&direct).expect("direct run"), direct);

        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let older = root.join("run-1000-aaaa");
        let newer = root.join("run-2000-bbbb");
        std::fs::create_dir(&older).unwrap();
        std::fs::create_dir(&newer).unwrap();
        std::fs::write(older.join("server.pem"), "old").unwrap();
        std::fs::write(newer.join("server.pem"), "new").unwrap();
        assert_eq!(resolve_artifacts_dir(&root).expect("latest run"), newer);

        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert!(resolve_artifacts_dir(&empty).is_err());
    }

    #[test]
    fn container_name_sanitizes_profile_and_guest() {
        assert_eq!(container_name(None, "abcd"), "devolutions-browser-guest-abcd");
        assert_eq!(
            container_name(Some(Path::new("/p/Work 2")), "abcd"),
            "devolutions-browser-work-2-abcd"
        );
    }

    #[test]
    fn resolve_or_create_profile_volume_persists_across_rename() {
        let dir = tempfile::tempdir().expect("root");
        let layout = Layout::new(Some(dir.path().to_path_buf())).expect("layout");
        let old_dir = layout.create_profile("Alpha").expect("create Alpha");
        let original = resolve_or_create_profile_volume(&old_dir).expect("create volume");
        layout.rename_profile("Alpha", "Beta").expect("rename");
        let new_dir = layout.profile("Beta").expect("Beta path");
        let resolved = resolve_or_create_profile_volume(&new_dir).expect("read persisted volume");
        assert_eq!(resolved, original);
    }
}
