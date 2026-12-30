#[cfg(any(
    feature = "sanderling",
    feature = "untitled",
    all(feature = "chromium", not(windows))
))]
fn requested_engine() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if let Some(val) = arg.strip_prefix("--engine=") {
            return Some(val.to_ascii_lowercase());
        }
        if arg == "--engine" {
            return args.next().map(|val| val.to_ascii_lowercase());
        }
    }
    std::env::var("IRONRDP_BROWSER_ENGINE")
        .ok()
        .map(|val| val.trim().to_ascii_lowercase())
        .filter(|val| !val.is_empty())
}

#[cfg(all(windows, feature = "chromium", not(feature = "sanderling"), not(feature = "untitled")))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("run the packaged devolutions-browser-server.exe; Windows CEF requires the sandbox bootstrap")
}

#[cfg(not(all(windows, feature = "chromium", not(feature = "sanderling"), not(feature = "untitled"))))]
fn main() -> anyhow::Result<()> {
    #[cfg(feature = "sanderling")]
    if sanderling::embed::run_content_process_if_requested() {
        return Ok(());
    }
    // SAFETY: `main` runs single-threaded before Tokio, CEF, Servo, or Untitled Browser threads start.
    // Pinning `TZ=UTC` ensures host-timezone fallbacks stay UTC across all browser processes.
    unsafe {
        std::env::set_var("TZ", "UTC");
        #[cfg(feature = "chromium")]
        std::env::set_var("CEF_ISOLATE_TIMEZONE", "1");
        ironrdp_browser::take_env_password();
    }

    match requested_engine().as_deref() {
        #[cfg(feature = "untitled")]
        Some("untitled") => return ironrdp_browser::run_untitled(),
        #[cfg(feature = "sanderling")]
        Some("sanderling") => return ironrdp_browser::run_sanderling(),
        #[cfg(all(feature = "chromium", not(windows)))]
        Some("chromium") => return ironrdp_browser::run(),
        #[cfg(all(feature = "chromium", windows))]
        Some("chromium") => {
            anyhow::bail!("run the packaged devolutions-browser-server.exe; Windows CEF requires the sandbox bootstrap")
        }
        Some(other) => anyhow::bail!("unsupported or disabled browser engine `{other}`"),
        None => {}
    }

    #[cfg(all(feature = "chromium", not(windows)))]
    {
        ironrdp_browser::run()
    }
    #[cfg(all(feature = "sanderling", any(windows, not(feature = "chromium"))))]
    {
        ironrdp_browser::run_sanderling()
    }
    #[cfg(all(feature = "untitled", not(feature = "sanderling"), any(windows, not(feature = "chromium"))))]
    {
        ironrdp_browser::run_untitled()
    }
}
