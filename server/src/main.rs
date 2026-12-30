#[cfg(all(feature = "sanderling", not(feature = "chromium")))]
fn main() -> anyhow::Result<()> {
    if sanderling::embed::run_content_process_if_requested() {
        return Ok(());
    }
    // SAFETY: `main` runs single-threaded before Tokio or Servo starts.
    unsafe {
        std::env::set_var("TZ", "UTC");
        ironrdp_browser::take_env_password();
    }
    ironrdp_browser::run()
}

#[cfg(all(feature = "chromium", not(windows)))]
fn main() -> anyhow::Result<()> {
    #[cfg(feature = "sanderling")]
    if sanderling::embed::run_content_process_if_requested() {
        return Ok(());
    }
    // SAFETY: `main` runs single-threaded before Tokio, CEF, or any framework threads start.
    // Pinning `TZ=UTC` ensures ICU's host-timezone fallback in the browser and every child
    // renderer, OOPIF, and worker process is `UTC`, never the container host's local timezone.
    unsafe {
        std::env::set_var("TZ", "UTC");
        std::env::set_var("CEF_ISOLATE_TIMEZONE", "1");
        ironrdp_browser::take_env_password();
    }
    #[cfg(feature = "sanderling")]
    if std::env::args().any(|arg| arg == "--engine=sanderling") {
        return ironrdp_browser::run_sanderling();
    }
    ironrdp_browser::run()
}

#[cfg(all(windows, feature = "chromium", feature = "sanderling"))]
fn main() -> anyhow::Result<()> {
    if sanderling::embed::run_content_process_if_requested() {
        return Ok(());
    }
    // SAFETY: `main` runs single-threaded before Tokio or Servo starts.
    unsafe {
        std::env::set_var("TZ", "UTC");
        ironrdp_browser::take_env_password();
    }
    ironrdp_browser::run_sanderling()
}

#[cfg(all(windows, feature = "chromium", not(feature = "sanderling")))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("run the packaged devolutions-browser-server.exe; Windows CEF requires the sandbox bootstrap")
}
