#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

//! Devolutions Browser: a desktop browser window whose pages run in an IronRDP browser server.
//!
//! By default the window opens a profile on this machine: it joins the server already using the profile, or starts
//! one over a named pipe only this user can open. `--connect` reaches a server elsewhere instead.

mod chrome;
#[cfg(windows)]
mod clip;
mod credentials;
#[cfg(windows)]
mod devices;
mod favicons;
mod keymap;
mod launch;
mod now;
mod omnibox;
mod overlays;
mod panels;
mod picker;
mod prompts;
mod session;
mod settings;
mod storage;
mod ui;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use clap::builder::BoolishValueParser;
use clap::{ArgAction, Parser};

const VERSION: &str = env!("DEVOLUTIONS_BROWSER_BUILD_VERSION");

#[derive(Parser)]
#[command(
    about = "Devolutions Browser: a browser window for pages that run in an IronRDP browser server",
    version = VERSION
)]
struct Args {
    /// The local profile to open: its bookmarks, history, settings, saved tabs, site permissions and zoom persist
    /// across runs, including when connected to a remote `--connect` server (unless `--guest` is set).
    #[arg(long, default_value = "Default", env = "DEVOLUTIONS_BROWSER_PROFILE")]
    profile: String,
    /// Open an ephemeral Guest window whose history, bookmarks, settings and session are not written to disk (and for
    /// a local server, whose cookies and cache are discarded on exit).
    #[arg(long)]
    guest: bool,
    /// List the profiles on this machine and exit.
    #[arg(long)]
    list_profiles: bool,
    /// The directory profiles and server runs are kept in. Defaults to `Devolutions\Browser` in the user's local data
    /// directory.
    #[arg(long, value_name = "DIR", env = "DEVOLUTIONS_BROWSER_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// The browser server executable for local profiles. Defaults to the bundled server.
    #[arg(long, value_name = "FILE", env = "DEVOLUTIONS_BROWSER_SERVER")]
    server_bin: Option<PathBuf>,
    /// Launch the Linux browser server inside an OCI container (Docker/Podman) instead of spawning a local subprocess.
    /// Defaults to the `devolutions-browser` image when given without a value.
    #[arg(
        long,
        value_name = "IMAGE",
        num_args = 0..=1,
        default_missing_value = launch::DEFAULT_CONTAINER_IMAGE,
        env = "DEVOLUTIONS_BROWSER_CONTAINER",
        conflicts_with_all = ["server_bin", "connect"]
    )]
    container: Option<String>,
    /// Container runtime executable used with `--container` (for example `docker` or `podman`).
    #[arg(
        long,
        value_name = "PROGRAM",
        default_value = launch::DEFAULT_CONTAINER_RUNTIME,
        env = "DEVOLUTIONS_BROWSER_CONTAINER_RUNTIME"
    )]
    container_runtime: String,
    /// Let this website use the camera and microphone without asking, or every website with `*`; repeat it for more.
    /// Applies when the profile's browser server starts; with `--connect`, the remote server decides.
    #[arg(long = "allow-media", value_name = "ORIGIN", conflicts_with = "connect")]
    allow_media: Vec<String>,
    /// Let this website read the device's location from Windows location services without asking, or every website
    /// with `*`; repeat it for more. Applies when the profile's browser server starts; the location is only read
    /// while this is given.
    #[arg(long = "allow-location", value_name = "ORIGIN", conflicts_with = "connect")]
    allow_location: Vec<String>,
    /// Connect to a browser server at this address (HOST:PORT) instead of opening a local profile.
    #[arg(long, value_name = "HOST:PORT")]
    connect: Option<String>,
    /// Artifact directory (or `--artifacts-root` directory) of a `--connect` server, used to locate `server.pem` and
    /// `server.password` automatically.
    #[arg(long, value_name = "DIR", requires = "connect")]
    artifacts_dir: Option<PathBuf>,
    /// The user name to log on to a --connect server with. Defaults to `browser` when `--artifacts-dir` is given.
    #[arg(long, value_name = "NAME", requires = "connect")]
    username: Option<String>,
    /// A file holding the password for --connect. Defaults to `server.password` inside `--artifacts-dir`.
    #[arg(long, value_name = "FILE", requires = "connect")]
    password_file: Option<PathBuf>,
    /// The PEM certificate the --connect server presents (its `server.pem`), pinned instead of trusted. Defaults to
    /// `server.pem` inside `--artifacts-dir`.
    #[arg(long, value_name = "FILE", requires = "connect")]
    certificate: Option<PathBuf>,
    /// Share local device location over MS-RDPEL with a `--connect` remote server. Also enabled automatically when
    /// the local profile has a saved `"location"` allow preference.
    #[arg(long, env = "DEVOLUTIONS_BROWSER_SHARE_LOCATION", value_parser = BoolishValueParser::new(), default_value_t = false, num_args = 0..=1, require_equals = true, default_missing_value = "true", action = ArgAction::Set)]
    share_location: bool,
    /// Redirect full local drives and printers (in addition to the restricted `DL` download sink). Defaults to `true`
    /// for local subprocess profiles and `false` for `--connect` remote servers and `--container` runs to keep
    /// disposable containers off local files.
    #[arg(long, env = "DEVOLUTIONS_BROWSER_REDIRECT_DRIVES", value_parser = BoolishValueParser::new(), num_args = 0..=1, require_equals = true, default_missing_value = "true", action = ArgAction::Set)]
    redirect_drives: Option<bool>,
    /// Draw the tabs and toolbar in this window when the server agrees over the NOW-BROWSER channel, leaving the
    /// remote desktop to the page. On by default; `--client-chrome=false` leaves them to the server, as any RDP client
    /// without the channel sees them.
    #[arg(long, env = "DEVOLUTIONS_BROWSER_CLIENT_CHROME", value_parser = BoolishValueParser::new(), default_value_t = true, num_args = 0..=1, require_equals = true, default_missing_value = "true", action = ArgAction::Set)]
    client_chrome: bool,
    /// Show the questions pages ask (JavaScript dialogs and permission requests) in this window when the server hands
    /// them over the NOW-BROWSER channel. On by default; `--client-prompts=false` leaves them to the server's bottom
    /// bar.
    #[arg(long, env = "DEVOLUTIONS_BROWSER_CLIENT_PROMPTS", value_parser = BoolishValueParser::new(), default_value_t = true, num_args = 0..=1, require_equals = true, default_missing_value = "true", action = ArgAction::Set)]
    client_prompts: bool,
}

fn default_drive_access(is_remote: bool, is_container: bool, explicit: Option<bool>) -> session::DriveAccess {
    if explicit.unwrap_or(!(is_remote || is_container)) {
        session::DriveAccess::AllDrives
    } else {
        session::DriveAccess::DownloadSinkOnly
    }
}

fn main() -> anyhow::Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt().with_env_filter(filter).init();
    let args = Args::parse();
    let layout = launch::Layout::new(args.data_dir.clone())?;
    if args.list_profiles {
        for name in layout.profiles() {
            println!("{name}");
        }
        return Ok(());
    }

    let window_bounds = settings::WindowBounds::load(&settings::WindowBounds::path(&layout.root));
    let server_target = match &args.container {
        Some(image) => launch::ServerTarget::Container(launch::ContainerConfig {
            runtime: args.container_runtime.clone(),
            image: image.clone(),
        }),
        None => launch::ServerTarget::Subprocess(args.server_bin.clone()),
    };

    let (title, profile_ctx, share_location, drive_access, connect): (
        String,
        ui::ProfileContext,
        bool,
        session::DriveAccess,
        ui::Connect,
    ) = match &args.connect {
        Some(addr) => {
            let spec = RemoteHostSpec::from_args(&args, addr)?;
            // Validate credentials and certificate upfront so CLI errors surface immediately, while re-reading from
            // disk on every reconnect so rotated container credentials/certificates work without restarting.
            let _ = spec.load()?;
            let (title, profile_name, profile_dir) = if args.guest {
                (
                    format!("Guest @ {addr} - Devolutions Browser"),
                    "Guest".to_owned(),
                    None,
                )
            } else {
                let profile = layout.profile(&args.profile)?;
                let title = if args.profile.eq_ignore_ascii_case("Default") {
                    format!("{addr} - Devolutions Browser")
                } else {
                    format!("{} ({addr}) - Devolutions Browser", args.profile)
                };
                (title, args.profile.clone(), Some(profile))
            };
            let saved_location = profile_dir.as_deref().is_some_and(|dir| {
                storage::SitePrefsStore::load(&storage::SitePrefsStore::path(dir)).has_allowed_permission("location")
            });
            let share_location = args.share_location || saved_location;
            let drive_access = default_drive_access(true, args.container.is_some(), args.redirect_drives);
            let ctx = ui::ProfileContext {
                layout: layout.clone(),
                profile_name,
                profile_dir,
                guest: args.guest,
                remote_addr: Some(addr.clone()),
                server_target,
                window_bounds,
            };
            (title, ctx, share_location, drive_access, Arc::new(move |_| spec.load()))
        }
        None if args.guest => {
            let runs = layout.runs.clone();
            let root = layout.root.clone();
            let cli_media = args.allow_media.clone();
            let cli_location = args.allow_location.clone();
            let share_location = args.share_location || !cli_location.is_empty();
            let drive_access = default_drive_access(false, args.container.is_some(), args.redirect_drives);
            let ctx = ui::ProfileContext {
                layout: layout.clone(),
                profile_name: "Guest".to_owned(),
                profile_dir: None,
                guest: true,
                remote_addr: None,
                server_target: server_target.clone(),
                window_bounds,
            };
            let connect: ui::Connect = match server_target {
                launch::ServerTarget::Container(config) => Arc::new(move |size| {
                    let options = launch::LaunchOptions {
                        policy: launch::DevicePolicy {
                            media: cli_media.clone(),
                            location: cli_location.clone(),
                        },
                        initial_url: None,
                        ..launch::LaunchOptions::default()
                    };
                    launch::container_guest_host(&config, &runs, &root, size, &options)
                }),
                launch::ServerTarget::Subprocess(custom_bin) => {
                    let server_bin = match custom_bin {
                        Some(path) => path,
                        None => default_server_bin()?,
                    };
                    Arc::new(move |size| {
                        let options = launch::LaunchOptions {
                            policy: launch::DevicePolicy {
                                media: cli_media.clone(),
                                location: cli_location.clone(),
                            },
                            initial_url: None,
                            ..launch::LaunchOptions::default()
                        };
                        launch::guest_host(&server_bin, &runs, size, &options)
                    })
                }
            };
            (
                "Guest - Devolutions Browser".to_owned(),
                ctx,
                share_location,
                drive_access,
                connect,
            )
        }
        None => {
            let profile = layout.profile(&args.profile)?;
            let initial_settings = settings::Settings::load(&settings::Settings::path(&profile));
            let runs = layout.runs.clone();
            let root = layout.root.clone();
            let cli_media = args.allow_media.clone();
            let cli_location = args.allow_location.clone();
            let saved_location = storage::SitePrefsStore::load(&storage::SitePrefsStore::path(&profile))
                .has_allowed_permission("location");
            let share_location = args.share_location
                || !cli_location.is_empty()
                || !initial_settings.allow_location.is_empty()
                || saved_location;
            let drive_access = default_drive_access(false, args.container.is_some(), args.redirect_drives);
            let profile_for_connect = profile.clone();
            let ctx = ui::ProfileContext {
                layout: layout.clone(),
                profile_name: args.profile.clone(),
                profile_dir: Some(profile),
                guest: false,
                remote_addr: None,
                server_target: server_target.clone(),
                window_bounds,
            };
            let resolved_bin = match &server_target {
                launch::ServerTarget::Subprocess(Some(path)) => Some(path.clone()),
                launch::ServerTarget::Subprocess(None) => Some(default_server_bin()?),
                launch::ServerTarget::Container(_) => None,
            };
            let connect: ui::Connect = Arc::new(move |size| {
                let current = settings::Settings::load(&settings::Settings::path(&profile_for_connect));
                let mut media = current.allow_media.clone();
                media.extend(cli_media.iter().cloned());
                let mut location = current.allow_location.clone();
                location.extend(cli_location.iter().cloned());
                let initial_url = match current.startup {
                    settings::StartupBehavior::NewTab => current.effective_new_tab_url().map(str::to_owned),
                    settings::StartupBehavior::Homepage => Some(current.effective_homepage().to_owned()),
                    settings::StartupBehavior::RestoreTabs => {
                        storage::SessionStore::load(&storage::SessionStore::path(&profile_for_connect))
                            .tabs
                            .first()
                            .map(|tab| tab.url.clone())
                            .or_else(|| current.effective_new_tab_url().map(str::to_owned))
                    }
                };
                let options = launch::LaunchOptions {
                    policy: launch::DevicePolicy { media, location },
                    proxy_server: current.proxy_server.clone(),
                    proxy_bypass_list: current.proxy_bypass_list.clone(),
                    idle_timeout_seconds: current.idle_timeout_seconds,
                    initial_url,
                    ..launch::LaunchOptions::default()
                };
                match &server_target {
                    launch::ServerTarget::Container(config) => {
                        launch::container_local_host(config, &profile_for_connect, &runs, &root, size, &options)
                    }
                    launch::ServerTarget::Subprocess(_) => {
                        let server_bin = resolved_bin.as_deref().expect("resolved local server binary");
                        launch::local_host(server_bin, &profile_for_connect, &runs, size, &options)
                    }
                }
            });
            let window_title = if args.profile.eq_ignore_ascii_case("Default") {
                "Devolutions Browser".to_owned()
            } else {
                format!("{} - Devolutions Browser", args.profile)
            };
            (window_title, ctx, share_location, drive_access, connect)
        }
    };

    let options = ui::Options {
        share_location,
        drive_access,
        client_chrome: args.client_chrome,
        client_prompts: args.client_prompts,
    };
    let icon = window_icon(&layout.root);
    rustolonia::App::load_from_env()?
        .with_application_name("Devolutions Browser")?
        .run(move |scope| ui::build(scope, &title, icon.as_deref(), options, profile_ctx, connect))?;
    Ok(())
}

/// The application icon, rendered from `assets/icon.svg`.
const ICON: &[u8] = include_bytes!("../assets/icon.ico");

/// Writes the window icon into the data directory, where the window can load it by path; the window keeps the
/// toolkit's default icon if that fails.
fn window_icon(root: &std::path::Path) -> Option<PathBuf> {
    let path = root.join("icon.ico");
    if std::fs::read(&path).ok().as_deref() == Some(ICON) {
        return Some(path);
    }
    let written = std::fs::create_dir_all(root).and_then(|()| std::fs::write(&path, ICON));
    match written {
        Ok(()) => Some(path),
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "Failed to write the window icon");
            None
        }
    }
}

#[derive(Clone)]
struct RemoteHostSpec {
    addr: String,
    username: String,
    artifacts_dir: Option<PathBuf>,
    password_file: Option<PathBuf>,
    certificate: Option<PathBuf>,
}

impl RemoteHostSpec {
    fn from_args(args: &Args, addr: &str) -> anyhow::Result<Self> {
        let has_artifacts = args.artifacts_dir.is_some();
        let username = match (&args.username, has_artifacts) {
            (Some(name), _) => name.clone(),
            (None, true) => launch::USERNAME.to_owned(),
            (None, false) => anyhow::bail!("--username or --artifacts-dir is required with --connect"),
        };
        if args.password_file.is_none() && !has_artifacts {
            anyhow::bail!("--password-file or --artifacts-dir is required with --connect");
        }
        if args.certificate.is_none() && !has_artifacts {
            anyhow::bail!("--certificate or --artifacts-dir is required with --connect");
        }
        Ok(Self {
            addr: addr.to_owned(),
            username,
            artifacts_dir: args.artifacts_dir.clone(),
            password_file: args.password_file.clone(),
            certificate: args.certificate.clone(),
        })
    }

    fn load(&self) -> anyhow::Result<launch::Host> {
        let resolved_artifacts = match &self.artifacts_dir {
            Some(dir) => Some(launch::resolve_artifacts_dir(dir)?),
            None => None,
        };
        let password_file = match (&self.password_file, &resolved_artifacts) {
            (Some(path), _) => path.clone(),
            (None, Some(dir)) => dir.join("server.password"),
            (None, None) => anyhow::bail!("--password-file or --artifacts-dir is required with --connect"),
        };
        let certificate = match (&self.certificate, &resolved_artifacts) {
            (Some(path), _) => path.clone(),
            (None, Some(dir)) => dir.join("server.pem"),
            (None, None) => anyhow::bail!("--certificate or --artifacts-dir is required with --connect"),
        };
        let pem = std::fs::read_to_string(&certificate)
            .with_context(|| format!("failed to read {}", certificate.display()))?;
        let password = std::fs::read_to_string(&password_file)
            .with_context(|| format!("failed to read {}", password_file.display()))?
            .trim()
            .to_owned();
        Ok(launch::Host {
            endpoint: launch::Endpoint::Tcp(self.addr.clone()),
            username: self.username.clone(),
            password,
            certificate: launch::leaf_certificate(&pem)?,
            artifacts: resolved_artifacts.unwrap_or_default(),
            joined_existing: false,
        })
    }
}

fn default_server_bin() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe().context("cannot locate this program")?;
    let dir = exe.parent().context("this program has no directory")?;
    #[cfg(target_os = "macos")]
    {
        let bundled = dir.join("../Helpers/devolutions-browser-server.app/Contents/MacOS/devolutions-browser-server");
        if bundled.is_file() {
            return Ok(bundled);
        }
    }
    Ok(dir.join(format!("devolutions-browser-server{}", std::env::consts::EXE_SUFFIX)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_accepts_named_profile_and_guest_flag() {
        let with_profile = Args::try_parse_from([
            "devolutions-browser",
            "--connect",
            "127.0.0.1:3389",
            "--username",
            "browser",
            "--password-file",
            "pass.txt",
            "--certificate",
            "server.pem",
            "--profile",
            "Work",
        ])
        .expect("--connect with --profile should parse");
        assert_eq!(with_profile.connect.as_deref(), Some("127.0.0.1:3389"));
        assert_eq!(with_profile.profile, "Work");
        assert!(!with_profile.guest);

        let guest_remote = Args::try_parse_from([
            "devolutions-browser",
            "--connect",
            "127.0.0.1:3389",
            "--username",
            "browser",
            "--password-file",
            "pass.txt",
            "--certificate",
            "server.pem",
            "--guest",
        ])
        .expect("--connect with --guest should parse");
        assert_eq!(guest_remote.connect.as_deref(), Some("127.0.0.1:3389"));
        assert!(guest_remote.guest);
        assert_eq!(guest_remote.profile, "Default");

        let default_remote = Args::try_parse_from([
            "devolutions-browser",
            "--connect",
            "127.0.0.1:3389",
            "--username",
            "browser",
            "--password-file",
            "pass.txt",
            "--certificate",
            "server.pem",
        ])
        .expect("--connect with default profile should parse");
        assert_eq!(default_remote.profile, "Default");
        assert!(!default_remote.guest);
        assert!(!default_remote.share_location);
        assert_eq!(default_remote.redirect_drives, None);

        let remote_with_opts = Args::try_parse_from([
            "devolutions-browser",
            "--connect",
            "127.0.0.1:3389",
            "--username",
            "browser",
            "--password-file",
            "pass.txt",
            "--certificate",
            "server.pem",
            "--share-location",
            "--redirect-drives",
        ])
        .expect("--connect with --share-location and --redirect-drives should parse");
        assert!(remote_with_opts.share_location);
        assert_eq!(remote_with_opts.redirect_drives, Some(true));
    }

    #[test]
    fn remote_host_spec_reloads_rotated_password_and_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let pass = dir.path().join("pass.txt");
        let cert = dir.path().join("server.pem");
        std::fs::write(&pass, "first-secret\n").unwrap();
        std::fs::write(&cert, "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n").unwrap();

        let spec = RemoteHostSpec {
            addr: "127.0.0.1:3399".to_owned(),
            username: "browser".to_owned(),
            artifacts_dir: None,
            password_file: Some(pass.clone()),
            certificate: Some(cert.clone()),
        };
        let first = spec.load().unwrap();
        assert_eq!(first.password, "first-secret");
        assert_eq!(first.certificate, vec![1, 2, 3]);

        std::fs::write(&pass, "rotated-secret\n").unwrap();
        std::fs::write(&cert, "-----BEGIN CERTIFICATE-----\nBAUG\n-----END CERTIFICATE-----\n").unwrap();
        let second = spec.load().unwrap();
        assert_eq!(second.password, "rotated-secret");
        assert_eq!(second.certificate, vec![4, 5, 6]);
    }

    #[test]
    fn version_flag_reports_build_version() {
        let error = Args::try_parse_from(["devolutions-browser", "--version"])
            .err()
            .expect("--version should exit with DisplayVersion");
        assert_eq!(error.kind(), clap::error::ErrorKind::DisplayVersion);
        assert!(error.to_string().contains(VERSION));
    }

    #[test]
    fn container_flag_parses_default_and_custom_images_and_rejects_conflicts() {
        let default_img = Args::try_parse_from(["devolutions-browser", "--container", "--guest"])
            .expect("--container with default image should parse");
        assert_eq!(default_img.container.as_deref(), Some(launch::DEFAULT_CONTAINER_IMAGE));
        assert_eq!(default_img.container_runtime, launch::DEFAULT_CONTAINER_RUNTIME);
        assert!(default_img.guest);

        let custom_img = Args::try_parse_from([
            "devolutions-browser",
            "--container=ghcr.io/devolutions/browser:1.0",
            "--container-runtime",
            "podman",
            "--profile",
            "Work",
        ])
        .expect("--container with custom image and runtime should parse");
        assert_eq!(custom_img.container.as_deref(), Some("ghcr.io/devolutions/browser:1.0"));
        assert_eq!(custom_img.container_runtime, "podman");
        assert_eq!(custom_img.profile, "Work");

        assert!(
            Args::try_parse_from([
                "devolutions-browser",
                "--container",
                "--server-bin",
                "devolutions-browser-server",
            ])
            .is_err(),
            "--container must conflict with --server-bin"
        );
        assert!(
            Args::try_parse_from(["devolutions-browser", "--container", "--connect", "127.0.0.1:3399",]).is_err(),
            "--container must conflict with --connect"
        );
    }

    #[test]
    fn connect_supports_artifacts_dir() {
        let dir = tempfile::tempdir().expect("artifacts dir");
        std::fs::write(dir.path().join("server.password"), "secret-pass\n").unwrap();
        std::fs::write(
            dir.path().join("server.pem"),
            "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n",
        )
        .unwrap();

        let args = Args::try_parse_from([
            "devolutions-browser",
            "--connect",
            "127.0.0.1:3399",
            "--artifacts-dir",
            dir.path().to_str().expect("utf8 path"),
        ])
        .expect("--connect --artifacts-dir should parse");
        let spec = RemoteHostSpec::from_args(&args, "127.0.0.1:3399").expect("RemoteHostSpec from artifacts-dir");
        let host = spec.load().expect("load host from artifacts-dir");
        assert_eq!(host.endpoint, launch::Endpoint::Tcp("127.0.0.1:3399".to_owned()));
        assert_eq!(host.username, launch::USERNAME);
        assert_eq!(host.password, "secret-pass");
        assert_eq!(host.certificate, vec![1, 2, 3]);
        assert_eq!(host.artifacts, dir.path());
    }

    #[test]
    fn default_drive_access_restricts_remote_and_container_sessions() {
        assert_eq!(
            default_drive_access(false, false, None),
            session::DriveAccess::AllDrives
        );
        assert_eq!(
            default_drive_access(false, true, None),
            session::DriveAccess::DownloadSinkOnly
        );
        assert_eq!(
            default_drive_access(true, false, None),
            session::DriveAccess::DownloadSinkOnly
        );
        assert_eq!(
            default_drive_access(false, true, Some(true)),
            session::DriveAccess::AllDrives
        );
        assert_eq!(
            default_drive_access(false, false, Some(false)),
            session::DriveAccess::DownloadSinkOnly
        );
    }
}
