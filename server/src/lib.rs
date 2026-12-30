#[cfg(feature = "runtime-core")]
mod audio;
#[cfg(feature = "runtime-core")]
mod camera;
pub mod chrome;
#[cfg(feature = "runtime-core")]
pub mod clipboard;
#[cfg(feature = "runtime-core")]
mod cursor;
pub mod damage;
pub mod download;
pub mod files;
pub mod model;
pub mod origin;
pub mod platform;
pub mod print;
pub mod prompt;
pub mod save;
pub mod upload;

#[cfg(feature = "runtime-core")]
mod app;
#[cfg(feature = "runtime-core")]
mod credentials;
#[cfg(feature = "device-simulator")]
mod device_simulator;
#[cfg(feature = "runtime-core")]
mod dvc_picker;
#[cfg(feature = "runtime-core")]
mod dvc_transfer;
#[cfg(feature = "runtime-core")]
mod egfx;
#[cfg(feature = "runtime-core")]
mod frames;
#[cfg(feature = "runtime-core")]
mod input;
#[cfg(feature = "runtime-core")]
mod local;
#[cfg(feature = "runtime-core")]
mod location;
#[cfg(feature = "runtime-core")]
mod lottie;
#[cfg(feature = "runtime-core")]
mod native;
#[cfg(feature = "runtime-core")]
mod page_bridge;
#[cfg(feature = "runtime-core")]
mod patched_runtime;
#[cfg(feature = "runtime-core")]
mod pointer;
#[cfg(feature = "runtime-core")]
mod private_clipboard;
#[cfg(feature = "runtime-core")]
mod prompt_channel;
#[cfg(feature = "runtime-core")]
mod pump;
#[cfg(feature = "runtime-core")]
mod rdp;
#[cfg(feature = "runtime-core")]
mod remote_devices;
#[cfg(feature = "runtime-core")]
mod sound;
#[cfg(feature = "runtime-core")]
mod stats;
#[cfg(feature = "runtime-core")]
mod webauthn;

/// Takes the logon password out of the environment so browser child processes do not inherit it.
///
/// # Safety
///
/// No other thread may read or write the environment while this runs.
#[cfg(feature = "runtime-core")]
pub unsafe fn take_env_password() {
    // SAFETY: forwarded to the caller.
    unsafe { app::take_env_password() }
}

/// Runs the server using the Chromium (CEF) backend on non-Windows platforms.
#[cfg(all(feature = "chromium", not(windows)))]
pub fn run() -> anyhow::Result<()> {
    let args = cef::args::Args::new();
    app::run(native::LaunchContext::chromium(
        args.as_main_args(),
        std::ptr::null_mut(),
    ))
}

/// Runs the server using the Sanderling (Servo) backend.
#[cfg(feature = "sanderling")]
pub fn run_sanderling() -> anyhow::Result<()> {
    if sanderling::embed::run_content_process_if_requested() {
        return Ok(());
    }
    app::run(native::LaunchContext::sanderling())
}

/// Runs the server using the Untitled Browser backend.
#[cfg(feature = "untitled")]
pub fn run_untitled() -> anyhow::Result<()> {
    app::run(native::LaunchContext::untitled())
}

/// Runs the server when compiled without Chromium (preferring Sanderling if both Sanderling and Untitled are enabled).
#[cfg(all(feature = "sanderling", not(feature = "chromium")))]
pub fn run() -> anyhow::Result<()> {
    run_sanderling()
}

/// Runs the server when compiled exclusively with the Untitled Browser backend.
#[cfg(all(feature = "untitled", not(feature = "chromium"), not(feature = "sanderling")))]
pub fn run() -> anyhow::Result<()> {
    run_untitled()
}

#[cfg(all(feature = "chromium", windows))]
#[unsafe(export_name = "RunConsoleMain")]
// UNTESTED: Windows must enter through bootstrapc.exe with its sandbox context intact.
// The bootstrap owns sandbox initialization; verify renderer sandboxing and orderly shutdown on Windows.
unsafe extern "C" fn run_console_main(
    _argc: std::ffi::c_int,
    _argv: *mut *mut std::ffi::c_char,
    sandbox_info: *mut std::ffi::c_void,
    _version_info: *mut std::ffi::c_void,
) -> i32 {
    if sandbox_info.is_null() {
        eprintln!("Windows CEF requires sandbox information from the bootstrap executable");
        return 1;
    }
    // SAFETY: `RunConsoleMain` is single-threaded before `cef::execute_process` or Tokio starts,
    // and runs in both the Windows browser process and every child subprocess.
    unsafe {
        std::env::set_var("TZ", "UTC");
        std::env::set_var("CEF_ISOLATE_TIMEZONE", "1");
        app::take_env_password();
    }
    let args = cef::args::Args::new();
    let _ = cef::api_hash(cef::sys::CEF_API_VERSION_LAST, 0);
    let code = cef::execute_process(Some(args.as_main_args()), None::<&mut cef::App>, sandbox_info.cast());
    if 0 <= code {
        return code;
    }
    match app::run(native::LaunchContext::chromium(
        args.as_main_args(),
        sandbox_info.cast(),
    )) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{error:#}");
            1
        }
    }
}
